//! Thin wrapper around the `gh` CLI for PR discovery and the GraphQL/REST
//! calls the annotation `GithubStore` needs.
//!
//! Lives in `vcs/` because it is the GitHub-side counterpart to `git.rs`:
//! pure I/O against a remote VCS, with no Annotation knowledge. Tests stub
//! `GhClient` so they can exercise the JSON-parsing layer without shelling
//! out.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::process::{Command, Stdio};

use serde::Deserialize;

/// Error returned by [`GhClient::run`] and the higher-level helpers in this
/// module. Variants encode the cases callers want to handle differently
/// (missing CLI vs. auth vs. no-PR), so the UI can show a useful toast
/// instead of a wrapped string.
#[derive(Debug, Clone)]
pub enum GhError {
    /// `gh` is not on `$PATH`.
    NotInstalled,
    /// `gh` reported "you are not logged in" (or similar). The original
    /// stderr is preserved for display.
    NotAuthenticated(String),
    NoPrForRevision,
    /// The current branch has no associated PR.
    NoPrForBranch,
    /// Any other non-zero exit from `gh`. Holds the trimmed stderr.
    GhFailure(String),
    /// JSON returned by `gh` did not match the expected shape.
    ParseError(String),
}

impl std::fmt::Display for GhError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInstalled => write!(
                f,
                "`gh` CLI not found on PATH (install from https://cli.github.com)"
            ),
            Self::NotAuthenticated(msg) => write!(f, "gh not authenticated: {}", msg),
            Self::NoPrForRevision => {
                write!(f, "no pull request found for the reviewed jj revision")
            }
            Self::NoPrForBranch => write!(f, "no pull request found for the current branch"),
            Self::GhFailure(msg) => write!(f, "gh: {}", msg),
            Self::ParseError(msg) => write!(f, "could not parse gh response: {}", msg),
        }
    }
}

impl std::error::Error for GhError {}

/// Abstracts the `gh` CLI so unit tests can substitute a fake.
///
/// Implementors run `gh <args...>` and return stdout (UTF-8 lossy), or a
/// classified [`GhError`] on failure.
///
/// `run_with_stdin` is the same contract but pipes the supplied bytes into
/// `gh`'s stdin. Use it for `gh api -f body=@-` payloads where the body
/// may contain newlines or shell metacharacters that aren't safe to stuff
/// into argv. The default implementation just calls `run` and ignores
/// stdin — fine for test fakes that don't exercise body content.
pub trait GhClient: Send + Sync {
    fn run(&self, args: &[&str]) -> Result<String, GhError>;
    fn run_with_stdin(&self, args: &[&str], _stdin: &str) -> Result<String, GhError> {
        self.run(args)
    }
}

/// Default [`GhClient`] that shells out to a real `gh` binary.
#[derive(Default)]
pub struct RealGhClient;

impl GhClient for RealGhClient {
    fn run(&self, args: &[&str]) -> Result<String, GhError> {
        let output = match Command::new("gh").args(args).output() {
            Ok(o) => o,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(GhError::NotInstalled)
            }
            Err(e) => return Err(GhError::GhFailure(e.to_string())),
        };
        classify(output.status.success(), &output.stdout, &output.stderr)
    }

    fn run_with_stdin(&self, args: &[&str], stdin: &str) -> Result<String, GhError> {
        let mut child = match Command::new("gh")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(GhError::NotInstalled)
            }
            Err(e) => return Err(GhError::GhFailure(e.to_string())),
        };
        // Closing stdin signals EOF to gh; do that immediately so it doesn't
        // wait forever for more input.
        if let Some(mut stdin_pipe) = child.stdin.take() {
            stdin_pipe
                .write_all(stdin.as_bytes())
                .map_err(|e| GhError::GhFailure(format!("write stdin: {}", e)))?;
        }
        let output = child
            .wait_with_output()
            .map_err(|e| GhError::GhFailure(e.to_string()))?;
        classify(output.status.success(), &output.stdout, &output.stderr)
    }
}

/// Shared exit-code → `Result` mapping used by both `run` and
/// `run_with_stdin`. Classifies `gh`'s stderr into the auth / no-PR /
/// generic-failure variants so callers can switch on them.
fn classify(success: bool, stdout: &[u8], stderr: &[u8]) -> Result<String, GhError> {
    if success {
        return Ok(String::from_utf8_lossy(stdout).to_string());
    }
    let stderr = String::from_utf8_lossy(stderr).trim().to_string();
    let lower = stderr.to_lowercase();
    if lower.contains("not logged into") || lower.contains("authentication required") {
        return Err(GhError::NotAuthenticated(stderr));
    }
    if lower.contains("no pull requests found") || lower.contains("no pull request") {
        return Err(GhError::NoPrForBranch);
    }
    Err(GhError::GhFailure(stderr))
}

/// Everything the GitHub-backed annotation store needs to know about a PR.
/// `*_oid` are the commit SHAs at the time the PR was last looked up; we use
/// them both for accurate line anchoring (Phase 2 writes) and for the
/// "checkout drift" check that flips the store into read-only mode.
///
/// Several fields (`url`, `node_id`, `base_ref`/`head_ref`, `*_oid`) are
/// only consumed by Phase 2 mutations; the `dead_code` allow keeps them in
/// place without warnings.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct PrInfo {
    pub number: u64,
    pub url: String,
    /// GraphQL node id (`PR_…`). Needed by Phase-2 mutations.
    pub node_id: String,
    pub repo_owner: String,
    pub repo_name: String,
    pub base_ref: String,
    pub head_ref: String,
    pub base_oid: String,
    pub head_oid: String,
    /// PR title as displayed on GitHub.
    pub title: String,
    /// PR description body. May be empty.
    pub body: String,
    /// `OPEN` / `CLOSED` / `MERGED`. Surfaced raw so the renderer can map
    /// to its own badge colours.
    pub state: String,
    pub is_draft: bool,
    /// `MERGEABLE` / `CONFLICTING` / `UNKNOWN`.
    pub mergeable: String,
    /// `APPROVED` / `CHANGES_REQUESTED` / `REVIEW_REQUIRED`, or empty when
    /// no review has been posted.
    pub review_decision: String,
    /// Per-check rollup. Empty when the PR has no associated checks (or
    /// when `gh` returned nothing).
    pub checks: Vec<PrCheck>,
    /// PR author. `login` is always set; `name`/`is_bot` may be missing
    /// for legacy GHES instances.
    pub author: PrUser,
    /// Non-annotation conversation — i.e. comments that don't anchor to a
    /// file/line. Combines:
    ///   - issue-level PR comments (the "Conversation" tab on github.com)
    ///   - review-submission bodies (the summary text a reviewer leaves
    ///     alongside the approve/request-changes button)
    /// Sorted chronologically (oldest first) so the modal reads top-down
    /// like the GitHub UI.
    pub comments: Vec<PrComment>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct PrUser {
    pub login: String,
    /// Display name when available — falls back to login at render time.
    pub name: String,
    pub is_bot: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct PrComment {
    pub author: PrUser,
    /// Markdown body. Empty bodies are filtered out before the comment
    /// lands here so the modal doesn't show empty entries.
    pub body: String,
    /// `YYYY-MM-DD` extracted from the gh-returned ISO timestamp. Kept as
    /// a String so the renderer doesn't need to depend on a date crate.
    pub date: String,
    /// `None` for issue-level comments. For review submissions, one of
    /// `APPROVED` / `CHANGES_REQUESTED` / `COMMENTED` / `DISMISSED` so the
    /// renderer can badge them.
    pub review_state: Option<String>,
}

/// One row from `statusCheckRollup`. The shape varies by provider:
/// GitHub Actions emits `CheckRun` (uses `status` + `conclusion`); legacy
/// status APIs emit `StatusContext` (uses `state`). We capture all three
/// so [`PrCheckSummary::from_checks`] can normalise downstream.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct PrCheck {
    pub name: String,
    /// `COMPLETED` / `IN_PROGRESS` / `QUEUED` / `PENDING` / `WAITING` (CheckRun).
    pub status: Option<String>,
    /// `SUCCESS` / `FAILURE` / `SKIPPED` / `CANCELLED` / `NEUTRAL` /
    /// `TIMED_OUT` / `ACTION_REQUIRED` / `STALE` / `STARTUP_FAILURE` (CheckRun).
    pub conclusion: Option<String>,
    /// `SUCCESS` / `FAILURE` / `PENDING` / `ERROR` (StatusContext).
    pub state: Option<String>,
}

/// Bucketed counts derived from a list of checks. The renderer uses this
/// to draw a one-line "✓ N · × M · … K" summary.
#[derive(Debug, Default, Clone, Copy)]
pub struct PrCheckSummary {
    pub passed: usize,
    pub failed: usize,
    pub pending: usize,
    pub skipped: usize,
    pub total: usize,
}

impl PrCheckSummary {
    pub fn from_checks(checks: &[PrCheck]) -> Self {
        let mut s = Self::default();
        for c in checks {
            s.total += 1;
            // Prefer `conclusion` (CheckRun) over `state` (StatusContext).
            let outcome = c.conclusion.as_deref().or(c.state.as_deref()).unwrap_or("");
            let status = c.status.as_deref().unwrap_or("");
            match outcome.to_ascii_uppercase().as_str() {
                "SUCCESS" => s.passed += 1,
                "FAILURE" | "TIMED_OUT" | "STARTUP_FAILURE" | "ACTION_REQUIRED" | "ERROR" => {
                    s.failed += 1
                }
                "SKIPPED" | "NEUTRAL" | "CANCELLED" | "STALE" => s.skipped += 1,
                "PENDING" | "" => {
                    // No outcome yet — bucket by status if we have it.
                    if status.eq_ignore_ascii_case("COMPLETED") {
                        // Completed but no conclusion field → treat as
                        // skipped so it doesn't masquerade as pending.
                        s.skipped += 1;
                    } else {
                        s.pending += 1;
                    }
                }
                _ => s.skipped += 1,
            }
        }
        s
    }
}

impl PrInfo {
    pub fn slug(&self) -> String {
        format!("{}/{}#{}", self.repo_owner, self.repo_name, self.number)
    }
}

#[derive(Deserialize)]
struct PrViewJson {
    id: String,
    number: u64,
    url: String,
    title: String,
    #[serde(default)]
    body: String,
    #[serde(rename = "baseRefName")]
    base_ref_name: String,
    #[serde(rename = "headRefName")]
    head_ref_name: String,
    #[serde(rename = "baseRefOid")]
    base_ref_oid: String,
    #[serde(rename = "headRefOid")]
    head_ref_oid: String,
    #[serde(default)]
    state: String,
    #[serde(default, rename = "isDraft")]
    is_draft: bool,
    #[serde(default)]
    mergeable: String,
    #[serde(default, rename = "reviewDecision")]
    review_decision: String,
    #[serde(default, rename = "statusCheckRollup")]
    status_check_rollup: Vec<PrCheckJson>,
    #[serde(default)]
    author: PrUserJson,
    #[serde(default)]
    comments: Vec<PrCommentJson>,
    #[serde(default)]
    reviews: Vec<PrReviewJson>,
}

#[derive(Deserialize, Default)]
struct PrCheckJson {
    #[serde(default)]
    name: String,
    /// CheckRun checks expose `context` instead of `name`.
    #[serde(default)]
    context: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    state: Option<String>,
}

#[derive(Deserialize, Default)]
struct PrUserJson {
    #[serde(default)]
    login: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    is_bot: bool,
}

#[derive(Deserialize, Default)]
struct PrCommentJson {
    #[serde(default)]
    author: PrUserJson,
    #[serde(default)]
    body: String,
    #[serde(default, rename = "createdAt")]
    created_at: String,
}

#[derive(Deserialize, Default)]
struct PrReviewJson {
    #[serde(default)]
    author: PrUserJson,
    #[serde(default)]
    body: String,
    #[serde(default)]
    state: String,
    #[serde(default, rename = "submittedAt")]
    submitted_at: String,
}

pub struct JjPrCommit {
    pub oid: String,
    pub bookmarks: Vec<String>,
}

pub struct JjPrLookup {
    pub repositories: Vec<String>,
    pub commits: Vec<JjPrCommit>,
}

pub fn github_repo_from_remote(url: &str) -> Option<String> {
    let path = [
        "https://github.com/",
        "ssh://git@github.com/",
        "git@github.com:",
    ]
    .into_iter()
    .find_map(|prefix| url.strip_prefix(prefix))?
    .trim_end_matches('/');
    let (owner, repo) = path.strip_suffix(".git").unwrap_or(path).split_once('/')?;
    [owner, repo]
        .iter()
        .all(|part| {
            !part.is_empty()
                && *part != "."
                && *part != ".."
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
        .then(|| format!("{owner}/{repo}"))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BookmarkPr {
    url: String,
    head_ref_oid: String,
}

#[derive(Deserialize)]
struct CommitPr {
    html_url: String,
    head: CommitPrHead,
}

#[derive(Deserialize)]
struct CommitPrHead {
    sha: String,
}

struct RevisionPrMatches {
    exact: bool,
    urls: BTreeSet<String>,
}

/// Look up the selected commit before trying the parent of an empty working
/// copy. A bookmark can identify a PR even when its local commit was rewritten.
pub fn resolve_pr_for_jj(gh: &dyn GhClient, lookup: &JjPrLookup) -> Result<PrInfo, GhError> {
    if lookup.repositories.is_empty() {
        return Err(GhError::GhFailure(
            "no github.com remote configured for this jj repository".into(),
        ));
    }
    let mut first_error = None;
    for commit in &lookup.commits {
        let mut bookmark_matches = BTreeSet::new();
        for repo in &lookup.repositories {
            match find_revision_pr(gh, repo, commit) {
                Ok(matches) if matches.exact => {
                    return view_unique_revision_pr(gh, matches.urls, &commit.oid);
                }
                Ok(matches) => bookmark_matches.extend(matches.urls),
                Err(e @ (GhError::NotInstalled | GhError::NotAuthenticated(_))) => return Err(e),
                Err(e) => {
                    first_error.get_or_insert(e);
                }
            }
        }
        if !bookmark_matches.is_empty() {
            return view_unique_revision_pr(gh, bookmark_matches, &commit.oid);
        }
    }
    Err(first_error.unwrap_or(GhError::NoPrForRevision))
}

fn view_unique_revision_pr(
    gh: &dyn GhClient,
    urls: BTreeSet<String>,
    oid: &str,
) -> Result<PrInfo, GhError> {
    if urls.len() > 1 {
        return Err(GhError::GhFailure(format!(
            "multiple pull requests match jj revision {oid}"
        )));
    }
    let url = urls.into_iter().next().ok_or(GhError::NoPrForRevision)?;
    view_pr(gh, Some(&url))
}

fn find_revision_pr(
    gh: &dyn GhClient,
    repo: &str,
    commit: &JjPrCommit,
) -> Result<RevisionPrMatches, GhError> {
    let mut bookmark_matches = BTreeMap::new();
    let repo_selector = format!("github.com/{repo}");
    for bookmark in &commit.bookmarks {
        let stdout = gh.run(&[
            "pr",
            "list",
            "--repo",
            &repo_selector,
            "--state",
            "open",
            "--limit",
            "100",
            "--head",
            bookmark,
            "--json",
            "url,headRefOid",
        ])?;
        let found: Vec<BookmarkPr> = serde_json::from_str(&stdout)
            .map_err(|e| GhError::ParseError(format!("gh pr list: {e}")))?;
        bookmark_matches.extend(found.into_iter().map(|pr| (pr.url, pr.head_ref_oid)));
    }

    let mut exact_matches: BTreeSet<_> = bookmark_matches
        .iter()
        .filter(|(_, oid)| **oid == commit.oid)
        .map(|(url, _)| url.clone())
        .collect();
    if exact_matches.is_empty() {
        let path = format!("repos/{repo}/commits/{}/pulls", commit.oid);
        match gh.run(&[
            "api",
            "--hostname",
            "github.com",
            "--paginate",
            "--slurp",
            &path,
        ]) {
            Ok(stdout) => {
                let pages: Vec<Vec<CommitPr>> = serde_json::from_str(&stdout)
                    .map_err(|e| GhError::ParseError(format!("gh api {path}: {e}")))?;
                // The endpoint also returns PRs that merely contain this commit.
                exact_matches.extend(
                    pages
                        .into_iter()
                        .flatten()
                        .filter(|pr| pr.head.sha == commit.oid)
                        .map(|pr| pr.html_url),
                );
            }
            Err(GhError::GhFailure(msg)) if msg.contains("HTTP 404") => {}
            Err(e) => return Err(e),
        }
    }
    let exact = !exact_matches.is_empty();
    let urls = if exact {
        exact_matches
    } else {
        bookmark_matches.into_keys().collect()
    };
    Ok(RevisionPrMatches { exact, urls })
}

/// Look up the PR associated with the current branch using `gh pr view`.
///
/// `gh pr view --json` does not expose `baseRepository` as a top-level
/// field (only `headRepository`), so we derive `repo_owner`/`repo_name` by
/// parsing the PR URL — which always points at the *base* repo where the
/// PR lives, regardless of whether the head is a fork. That keeps the
/// query schema-stable across `gh` versions too.
///
/// Errors map to a `GhError` variant the caller can switch on — typically:
/// `NotInstalled` → suggest installing `gh`; `NotAuthenticated` → suggest
/// `gh auth login`; `NoPrForBranch` → silently stay on the local source.
pub fn resolve_pr_for_current_branch(gh: &dyn GhClient) -> Result<PrInfo, GhError> {
    view_pr(gh, None)
}

pub fn view_pr(gh: &dyn GhClient, url: Option<&str>) -> Result<PrInfo, GhError> {
    let mut args = vec![
        "pr",
        "view",
        "--json",
        "id,number,url,title,body,baseRefName,headRefName,baseRefOid,headRefOid,\
         state,isDraft,mergeable,reviewDecision,statusCheckRollup,\
         author,comments,reviews",
    ];
    if let Some(url) = url {
        args.extend(["--", url]);
    }
    let stdout = gh.run(&args)?;
    let parsed: PrViewJson = serde_json::from_str(&stdout)
        .map_err(|e| GhError::ParseError(format!("gh pr view: {}", e)))?;

    let (owner, name) = parse_repo_from_pr_url(&parsed.url)?;

    let checks: Vec<PrCheck> = parsed
        .status_check_rollup
        .into_iter()
        .map(|c| PrCheck {
            // `name` is empty for StatusContext rows; fall back to `context`.
            name: if c.name.is_empty() { c.context } else { c.name },
            status: c.status,
            conclusion: c.conclusion,
            state: c.state,
        })
        .collect();

    let author = PrUser::from(parsed.author);

    // Merge issue comments and review-summary comments into a single
    // chronological list. Both feeds skip empty bodies — for reviews this
    // filters out "container" submissions that only carry inline threads.
    let mut comments: Vec<PrComment> = Vec::new();
    for c in parsed.comments {
        if c.body.trim().is_empty() {
            continue;
        }
        comments.push(PrComment {
            author: PrUser::from(c.author),
            body: c.body,
            date: date_prefix(&c.created_at),
            review_state: None,
        });
    }
    for r in parsed.reviews {
        if r.body.trim().is_empty() {
            continue;
        }
        comments.push(PrComment {
            author: PrUser::from(r.author),
            body: r.body,
            date: date_prefix(&r.submitted_at),
            review_state: if r.state.is_empty() {
                None
            } else {
                Some(r.state)
            },
        });
    }
    // ISO-8601 sorts lexicographically — and we kept just the YYYY-MM-DD
    // prefix. That's enough to read chronologically; ties keep insertion
    // order (issue comments, then reviews).
    comments.sort_by(|a, b| a.date.cmp(&b.date));

    Ok(PrInfo {
        number: parsed.number,
        url: parsed.url,
        node_id: parsed.id,
        repo_owner: owner,
        repo_name: name,
        base_ref: parsed.base_ref_name,
        head_ref: parsed.head_ref_name,
        base_oid: parsed.base_ref_oid,
        head_oid: parsed.head_ref_oid,
        title: parsed.title,
        body: parsed.body,
        state: parsed.state,
        is_draft: parsed.is_draft,
        mergeable: parsed.mergeable,
        review_decision: parsed.review_decision,
        checks,
        author,
        comments,
    })
}

/// Open an already resolved pull request in the user's browser.
pub fn open_pr_in_browser(gh: &dyn GhClient, pr: &PrInfo) -> Result<(), GhError> {
    gh.run(&["pr", "view", "--web", "--", &pr.url])?;
    Ok(())
}

/// Post an issue-level comment ("Conversation" tab) on the PR. The body
/// is piped through stdin so it can contain newlines, quotes, and shell
/// metacharacters safely. Empty bodies are rejected by `gh` itself, so
/// callers should validate before calling.
pub fn add_pr_comment(gh: &dyn GhClient, pr: &PrInfo, body: &str) -> Result<(), GhError> {
    let repo = format!("{}/{}", pr.repo_owner, pr.repo_name);
    let number = pr.number.to_string();
    gh.run_with_stdin(
        &[
            "pr",
            "comment",
            &number,
            "--repo",
            &repo,
            "--body-file",
            "-",
        ],
        body,
    )?;
    Ok(())
}

/// Submit an approving review on the PR. The body is optional — passing
/// an empty string approves without a comment. When non-empty, it's piped
/// through stdin to handle multi-line / quoted content safely.
pub fn approve_pr(gh: &dyn GhClient, pr: &PrInfo, body: &str) -> Result<(), GhError> {
    let repo = format!("{}/{}", pr.repo_owner, pr.repo_name);
    let number = pr.number.to_string();
    if body.trim().is_empty() {
        gh.run(&["pr", "review", &number, "--repo", &repo, "--approve"])?;
    } else {
        gh.run_with_stdin(
            &[
                "pr",
                "review",
                &number,
                "--repo",
                &repo,
                "--approve",
                "--body-file",
                "-",
            ],
            body,
        )?;
    }
    Ok(())
}

/// Number of inline review threads on a PR — i.e., the count of
/// annotations the user would see if they switched the annotation source
/// to GitHub. We fetch this through a focused GraphQL query so the PR
/// description modal can show "💬 N inline" without pulling every
/// comment body.
///
/// Returns the parsed count on success. Caller decides whether to surface
/// errors (the PR modal currently elides them — a missing count is fine).
pub fn count_review_threads(gh: &dyn GhClient, pr: &PrInfo) -> Result<u32, GhError> {
    let query = format!(
        r#"query {{
            repository(owner: "{owner}", name: "{name}") {{
                pullRequest(number: {num}) {{
                    reviewThreads(first: 100) {{ totalCount }}
                }}
            }}
        }}"#,
        owner = pr.repo_owner,
        name = pr.repo_name,
        num = pr.number,
    );
    let stdout = gh.run(&["api", "graphql", "-f", &format!("query={}", query)])?;
    let parsed: ReviewThreadCountResp = serde_json::from_str(&stdout)
        .map_err(|e| GhError::ParseError(format!("reviewThreads count: {}", e)))?;
    Ok(parsed
        .data
        .and_then(|d| d.repository)
        .and_then(|r| r.pull_request)
        .map(|p| p.review_threads.total_count)
        .unwrap_or(0))
}

#[derive(Deserialize)]
struct ReviewThreadCountResp {
    data: Option<ReviewThreadCountData>,
}

#[derive(Deserialize)]
struct ReviewThreadCountData {
    repository: Option<ReviewThreadCountRepo>,
}

#[derive(Deserialize)]
struct ReviewThreadCountRepo {
    #[serde(rename = "pullRequest")]
    pull_request: Option<ReviewThreadCountPr>,
}

#[derive(Deserialize)]
struct ReviewThreadCountPr {
    #[serde(rename = "reviewThreads")]
    review_threads: ReviewThreadCountField,
}

#[derive(Deserialize)]
struct ReviewThreadCountField {
    #[serde(rename = "totalCount")]
    total_count: u32,
}

impl From<PrUserJson> for PrUser {
    fn from(j: PrUserJson) -> Self {
        Self {
            login: j.login,
            name: j.name,
            is_bot: j.is_bot,
        }
    }
}

/// `2026-06-10T10:14:53Z` → `2026-06-10`. Returns the input unchanged if
/// it doesn't contain a `T` (defensive — older `gh` versions may format
/// timestamps differently).
fn date_prefix(iso: &str) -> String {
    iso.split_once('T')
        .map(|(d, _)| d.to_string())
        .unwrap_or_else(|| iso.to_string())
}

/// Extract `(owner, repo)` from a GitHub PR URL of the form
/// `https://github.com/<owner>/<repo>/pull/<n>`. Tolerates GHES hostnames
/// by matching on the literal path component after `github.com/` — for
/// non-`github.com` deployments we fall back to whatever follows the host.
fn parse_repo_from_pr_url(url: &str) -> Result<(String, String), GhError> {
    let after_host = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let path = after_host
        .split_once('/')
        .map(|(_, rest)| rest)
        .ok_or_else(|| GhError::ParseError(format!("PR url has no path: {}", url)))?;
    let mut parts = path.split('/');
    let owner = parts.next().unwrap_or("");
    let name = parts.next().unwrap_or("");
    if owner.is_empty() || name.is_empty() {
        return Err(GhError::ParseError(format!(
            "could not parse owner/repo from PR url: {}",
            url
        )));
    }
    Ok((owner.to_string(), name.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    /// Minimal fake `GhClient` for unit tests. Returns a queued response per
    /// call; panics if the queue is exhausted so missing fixtures surface
    /// loudly.
    pub struct FakeGh {
        responses: Mutex<VecDeque<Result<String, GhError>>>,
    }

    impl FakeGh {
        pub fn with(responses: Vec<Result<String, GhError>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
            }
        }
    }

    impl GhClient for FakeGh {
        fn run(&self, _args: &[&str]) -> Result<String, GhError> {
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("FakeGh: no more queued responses")
        }
    }

    #[test]
    fn jj_pr_lookup_prefers_exact_head_to_rewritten_bookmark_match() {
        let gh = FakeGh::with(vec![
            Ok(r#"[{"url":"https://github.com/upstream/repo/pull/1","headRefOid":"old"}]"#.into()),
            Ok("[[]]".into()),
            Ok(r#"[{"url":"https://github.com/fork/repo/pull/2","headRefOid":"reviewed"}]"#.into()),
            Ok(r#"{
                "id":"PR_2","number":2,"url":"https://github.com/fork/repo/pull/2","title":"PR",
                "baseRefName":"main","headRefName":"feature","baseRefOid":"base","headRefOid":"reviewed"
            }"#.into()),
        ]);
        let lookup = JjPrLookup {
            repositories: vec!["upstream/repo".into(), "fork/repo".into()],
            commits: vec![JjPrCommit {
                oid: "reviewed".into(),
                bookmarks: vec!["feature".into()],
            }],
        };
        assert_eq!(resolve_pr_for_jj(&gh, &lookup).unwrap().number, 2);
    }

    #[test]
    fn jj_pr_lookup_ignores_a_pr_that_only_contains_the_selected_commit() {
        let gh = FakeGh::with(vec![Ok(r#"[[
            {"html_url":"https://github.com/o/r/pull/1","head":{"sha":"other"}}
        ]]"#
        .into())]);
        let lookup = JjPrLookup {
            repositories: vec!["o/r".into()],
            commits: vec![JjPrCommit {
                oid: "reviewed".into(),
                bookmarks: Vec::new(),
            }],
        };
        assert!(matches!(
            resolve_pr_for_jj(&gh, &lookup),
            Err(GhError::NoPrForRevision)
        ));
    }

    #[test]
    fn jj_pr_lookup_reads_a_unique_bookmark_pr_after_a_local_rewrite() {
        let gh = FakeGh::with(vec![
            Ok(r#"[{"url":"https://github.com/o/r/pull/1","headRefOid":"pushed"}]"#.into()),
            Err(GhError::GhFailure("Not Found (HTTP 404)".into())),
            Ok(r#"{
                "id":"PR_1","number":1,"url":"https://github.com/o/r/pull/1","title":"PR",
                "baseRefName":"main","headRefName":"feature","baseRefOid":"base","headRefOid":"pushed"
            }"#.into()),
        ]);
        let lookup = JjPrLookup {
            repositories: vec!["o/r".into()],
            commits: vec![JjPrCommit {
                oid: "rewritten".into(),
                bookmarks: vec!["feature".into()],
            }],
        };
        assert_eq!(resolve_pr_for_jj(&gh, &lookup).unwrap().head_oid, "pushed");
    }

    #[test]
    fn parses_pr_view_response() {
        let body = r#"{
            "id": "PR_kwDOABCD1234",
            "number": 42,
            "url": "https://github.com/dghaehre/lens/pull/42",
            "title": "Add the thing",
            "body": "Long description\nwith multiple lines.",
            "baseRefName": "main",
            "headRefName": "feature",
            "baseRefOid": "aaaaaaa",
            "headRefOid": "bbbbbbb",
            "state": "OPEN",
            "isDraft": false,
            "mergeable": "MERGEABLE",
            "reviewDecision": "APPROVED",
            "statusCheckRollup": [
                {"name": "build", "status": "COMPLETED", "conclusion": "SUCCESS"},
                {"name": "lint", "status": "COMPLETED", "conclusion": "FAILURE"},
                {"name": "deploy", "status": "IN_PROGRESS"}
            ],
            "author": {"login": "alice", "name": "Alice A", "is_bot": false},
            "comments": [
                {"author": {"login": "bob"}, "body": "Please update README", "createdAt": "2026-06-09T12:00:00Z"},
                {"author": {"login": "noise"}, "body": "  ", "createdAt": "2026-06-09T13:00:00Z"}
            ],
            "reviews": [
                {"author": {"login": "carol"}, "body": "LGTM overall", "state": "APPROVED", "submittedAt": "2026-06-10T08:00:00Z"},
                {"author": {"login": "container"}, "body": "", "state": "COMMENTED", "submittedAt": "2026-06-10T09:00:00Z"}
            ]
        }"#;
        let gh = FakeGh::with(vec![Ok(body.to_string())]);
        let pr = resolve_pr_for_current_branch(&gh).expect("should parse");
        assert_eq!(pr.number, 42);
        assert_eq!(pr.repo_owner, "dghaehre");
        assert_eq!(pr.repo_name, "lens");
        assert_eq!(pr.head_oid, "bbbbbbb");
        assert_eq!(pr.title, "Add the thing");
        assert_eq!(pr.body, "Long description\nwith multiple lines.");
        assert_eq!(pr.state, "OPEN");
        assert!(!pr.is_draft);
        assert_eq!(pr.mergeable, "MERGEABLE");
        assert_eq!(pr.review_decision, "APPROVED");
        assert_eq!(pr.checks.len(), 3);
        let summary = PrCheckSummary::from_checks(&pr.checks);
        assert_eq!(summary.passed, 1);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.pending, 1);
        assert_eq!(pr.author.login, "alice");
        assert_eq!(pr.author.name, "Alice A");
        // 2 valid entries — empty-body comment + empty-body review are filtered.
        assert_eq!(pr.comments.len(), 2);
        assert_eq!(pr.comments[0].author.login, "bob");
        assert_eq!(pr.comments[0].date, "2026-06-09");
        assert_eq!(pr.comments[0].review_state, None);
        assert_eq!(pr.comments[1].author.login, "carol");
        assert_eq!(pr.comments[1].review_state.as_deref(), Some("APPROVED"));
        assert_eq!(pr.slug(), "dghaehre/lens#42");
    }

    #[test]
    fn parses_repo_from_fork_pr_url() {
        // PR opened from a fork still has the URL pointing at the base
        // (upstream) repo where the PR lives.
        let (owner, name) =
            parse_repo_from_pr_url("https://github.com/dghaehre/lens/pull/99").unwrap();
        assert_eq!(owner, "dghaehre");
        assert_eq!(name, "lens");
    }

    #[test]
    fn rejects_url_without_owner_repo() {
        assert!(matches!(
            parse_repo_from_pr_url("https://github.com/"),
            Err(GhError::ParseError(_))
        ));
    }

    #[test]
    fn surfaces_no_pr_error() {
        let gh = FakeGh::with(vec![Err(GhError::NoPrForBranch)]);
        match resolve_pr_for_current_branch(&gh) {
            Err(GhError::NoPrForBranch) => {}
            other => panic!("expected NoPrForBranch, got {:?}", other),
        }
    }

    #[test]
    fn parses_review_thread_count() {
        let body = r#"{
            "data": {
                "repository": {
                    "pullRequest": {
                        "reviewThreads": { "totalCount": 7 }
                    }
                }
            }
        }"#;
        let gh = FakeGh::with(vec![Ok(body.to_string())]);
        let pr = PrInfo {
            number: 1,
            url: "https://github.com/o/r/pull/1".into(),
            node_id: "PR_x".into(),
            repo_owner: "o".into(),
            repo_name: "r".into(),
            base_ref: "main".into(),
            head_ref: "feat".into(),
            base_oid: "a".into(),
            head_oid: "b".into(),
            title: String::new(),
            body: String::new(),
            state: String::new(),
            is_draft: false,
            mergeable: String::new(),
            review_decision: String::new(),
            checks: Vec::new(),
            author: Default::default(),
            comments: Vec::new(),
        };
        assert_eq!(count_review_threads(&gh, &pr).unwrap(), 7);
    }

    #[test]
    fn parse_error_on_bad_json() {
        let gh = FakeGh::with(vec![Ok("not json".to_string())]);
        match resolve_pr_for_current_branch(&gh) {
            Err(GhError::ParseError(_)) => {}
            other => panic!("expected ParseError, got {:?}", other),
        }
    }
}
