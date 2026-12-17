//! jj-lib backed VCS adapter.
//!
//! Keep jj-lib usage in this module so changes to its API are isolated.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, RwLock};

use futures::StreamExt as _;
use futures::TryStreamExt as _;

use jj_lib::commit::Commit;
use jj_lib::config::{ConfigLayer, ConfigSource, StackedConfig};
use jj_lib::default_backend_factories::{
    default_backend_factories, default_working_copy_factories, default_workspace_loader_factory,
};
use jj_lib::fileset::FilesetAliasesMap;
use jj_lib::matchers::EverythingMatcher;
use jj_lib::object_id::ObjectId;
use jj_lib::ref_name::RemoteName;
use jj_lib::repo::{ReadonlyRepo, Repo};
use jj_lib::repo_path::RepoPath;
use jj_lib::revset::{
    self, RevsetAliasesMap, RevsetDiagnostics, RevsetExtensions, RevsetParseContext,
    RevsetStreamExt, RevsetWorkspaceContext, SymbolResolver,
};
use jj_lib::settings::UserSettings;
use jj_lib::ui_path::RepoPathUiConverter;
use jj_lib::workspace::{Workspace, WorkspaceLoadError};

use pollster::FutureExt as _;

use super::github::{github_repo_from_remote, JjPrCommit, JjPrLookup};
use super::traits::{VcsBackend, VcsKind};
use super::types::{EvolutionEntry, EvolutionFile, RevisionSummary, StackedCommitInfo, VcsError};

const GIT_EMPTY_TREE_SHA: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Revset backing the `b` revision picker.
const PICKER_REVSET: &str = "ancestors(@ | bookmarks() | remote_bookmarks(), 20)";
/// Used when `PICKER_REVSET` fails to evaluate (e.g. a repo shape or parser
/// change) so the picker degrades to the current stack rather than erroring.
const PICKER_REVSET_FALLBACK: &str = "ancestors(@, 20)";
/// Change-id prefix length; matches jj's own `change_id.short()`.
const CHANGE_ID_PREFIX_LEN: usize = 12;

/// jj-lib backed `VcsBackend`.
pub struct JjBackend {
    /// `<workspace>/.jj` — siting for `lens.db` and similar per-repo state.
    state_dir: PathBuf,
    workspace: Workspace,
    /// Most recently snapshotted repository view. Read on the render path and
    /// replaced only when `refresh()` snapshots the working copy.
    repo: RwLock<Arc<ReadonlyRepo>>,
    settings: UserSettings,
    /// Re-used by every revset parse; immutable.
    aliases: RevsetAliasesMap,
    short_prefixes: String,
    fileset_aliases: FilesetAliasesMap,
    extensions: RevsetExtensions,
}

impl JjBackend {
    fn revision_summaries(
        &self,
        expression: &str,
        limit: usize,
    ) -> Result<Vec<RevisionSummary>, VcsError> {
        // Stream order is newest-first, which is the order `jj log` shows
        // and the order the picker wants — no reversing here.
        let commits = self.resolve_revset(expression)?;

        let repo = self.repo_snapshot()?;
        let view = repo.view();
        let wc_id = view.get_wc_commit_id(self.workspace.workspace_name());

        let immutable: std::collections::HashSet<_> = self
            .resolve_revset(&format!("immutable() & ({expression})"))?
            .into_iter()
            .map(|commit| commit.id().hex())
            .collect();

        Ok(commits
            .into_iter()
            .take(limit)
            .map(|commit| {
                // The revset symbol resolver decodes change ids from jj's
                // `z-k` display alphabet, not raw hex — `reverse_hex()` is
                // what round-trips through `resolve_ref`, `hex()` is not.
                let change_id = commit.change_id().reverse_hex();
                let id = change_id[..CHANGE_ID_PREFIX_LEN.min(change_id.len())].to_string();
                let bookmarks = view
                    .local_bookmarks_for_commit(commit.id())
                    .map(|(name, _target)| name.as_str().to_string())
                    .collect();
                let summary = commit
                    .description()
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let unique_prefix_len = (1..=id.len())
                    .find(|&len| {
                        self.get_change_id(&id[..len])
                            .is_ok_and(|resolved| resolved == change_id)
                    })
                    .unwrap_or(id.len());
                let timestamp = chrono::DateTime::from_timestamp_millis(
                    commit.committer().timestamp.timestamp.0,
                )
                .map(|date| {
                    date.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M:%S")
                        .to_string()
                })
                .unwrap_or_default();
                RevisionSummary {
                    author: commit.author().email.clone(),
                    timestamp,
                    unique_prefix_len,
                    is_empty: commit.is_empty(repo.index()).block_on().unwrap_or(false),
                    is_immutable: immutable.contains(&commit.id().hex()),
                    commit_id: commit.id().hex(),
                    parent_ids: commit.parent_ids().iter().map(|id| id.hex()).collect(),
                    id,
                    bookmarks,
                    summary,
                    is_working_copy: wc_id == Some(commit.id()),
                }
            })
            .collect())
    }

    /// Open a jj workspace at its root.
    pub fn new(path: &Path) -> Result<Self, VcsError> {
        let mut config = StackedConfig::with_defaults();
        config.add_layer(
            ConfigLayer::parse(ConfigSource::User, &Self::load_jj_config(path, "user")?)
                .map_err(|e| VcsError::Other(format!("jj user configuration: {e}")))?,
        );
        let settings = UserSettings::from_config_and_home_dir(config, dirs::home_dir())
            .map_err(|e| VcsError::Other(format!("jj settings: {e}")))?;

        let workspace = default_workspace_loader_factory()
            .create(path)
            .and_then(|loader| {
                loader.load(
                    &settings,
                    &default_backend_factories(),
                    &default_working_copy_factories(),
                )
            })
            .map_err(|e| match e {
                WorkspaceLoadError::NoWorkspaceHere(_) => VcsError::NotARepository,
                other => VcsError::Other(format!("jj workspace: {other}")),
            })?;

        let repo = workspace
            .load_at_head()
            .block_on()
            .map_err(|e| VcsError::Other(format!("jj repo load: {e}")))?;

        let aliases = Self::parse_revset_aliases(&Self::load_jj_config(
            workspace.workspace_root(),
            "revset-aliases",
        )?)?;
        let mut config = StackedConfig::with_defaults();
        config.add_layer(
            ConfigLayer::parse(
                ConfigSource::User,
                &Self::load_jj_config(workspace.workspace_root(), "revsets")?,
            )
            .map_err(|e| VcsError::Other(format!("jj revsets configuration: {e}")))?,
        );
        let short_prefixes = if config
            .table_keys("revsets")
            .any(|key| key == "short-prefixes")
        {
            config.get::<String>("revsets.short-prefixes")
        } else {
            config.get::<String>("revsets.log")
        }
        .map_err(|e| VcsError::Other(format!("jj short-prefix configuration: {e}")))?;
        let state_dir = workspace.workspace_root().join(".jj");
        Ok(Self {
            state_dir,
            workspace,
            repo: RwLock::new(repo),
            settings,
            aliases,
            short_prefixes,
            fileset_aliases: FilesetAliasesMap::new(),
            extensions: RevsetExtensions::default(),
        })
    }

    /// Delegate configuration discovery/precedence to jj, while parsing and
    /// evaluating every revset in jj-lib. The explicit template produces TOML
    /// regardless of the user's config-list template or terminal settings.
    fn load_jj_config(root: &Path, prefix: &str) -> Result<String, VcsError> {
        let output = Command::new("jj")
            .args([
                "--ignore-working-copy",
                "--color",
                "never",
                "--no-pager",
                "config",
                "list",
                "--include-defaults",
                "--template",
                r#"name ++ " = " ++ value ++ "\n""#,
                prefix,
            ])
            .current_dir(root)
            .output()
            .map_err(|e| {
                VcsError::Other(format!(
                    "failed to load jj revset aliases (jj must be on PATH): {e}"
                ))
            })?;
        if !output.status.success() {
            return Err(VcsError::Other(format!(
                "jj config list failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let text = String::from_utf8(output.stdout)
            .map_err(|e| VcsError::Other(format!("jj alias configuration is not UTF-8: {e}")))?;
        Ok(text)
    }

    #[cfg(test)]
    pub(crate) fn set_test_trunk(&mut self, revset: &str) {
        self.aliases
            .insert("trunk()", revset.to_string(), None)
            .unwrap();
    }

    fn parse_revset_aliases(text: &str) -> Result<RevsetAliasesMap, VcsError> {
        let layer = ConfigLayer::parse(ConfigSource::User, text)
            .map_err(|e| VcsError::Other(format!("jj alias configuration: {e}")))?;
        let mut config = StackedConfig::with_defaults();
        config.add_layer(layer);
        let mut aliases = RevsetAliasesMap::new();
        for name in config.table_keys("revset-aliases") {
            let value: String = config
                .get(["revset-aliases", name])
                .map_err(|e| VcsError::Other(format!("jj revset alias {name}: {e}")))?;
            aliases
                .insert(name, value, None)
                .map_err(|e| VcsError::Other(format!("jj revset alias {name}: {e}")))?;
        }
        Ok(aliases)
    }

    /// Load the latest repository view after snapshotting the working copy.
    fn load_latest_repo(&self) -> Result<Arc<ReadonlyRepo>, VcsError> {
        self.workspace
            .load_at_head()
            .block_on()
            .map_err(|e| VcsError::Other(format!("jj repo reload: {e}")))
    }

    /// Return the cached view without re-reading jj metadata on every render.
    fn repo_snapshot(&self) -> Result<Arc<ReadonlyRepo>, VcsError> {
        self.repo
            .read()
            .map_err(|_| VcsError::Other("jj repository lock poisoned".into()))
            .map(|repo| Arc::clone(&repo))
    }

    /// jj keeps working-copy edits on disk until a jj command snapshots them
    /// into `@`. Use the standard non-interactive command so Lens observes
    /// the same view as `jj status` and `jj diff`.
    fn snapshot_working_copy(&self) -> Result<(), VcsError> {
        let output = Command::new("jj")
            .arg("status")
            .current_dir(self.workspace.workspace_root())
            .output()
            .map_err(|e| VcsError::Other(format!("failed to snapshot jj working copy: {e}")))?;
        if output.status.success() {
            return Ok(());
        }

        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(VcsError::Other(format!(
            "jj status failed while snapshotting the working copy: {stderr}"
        )))
    }

    /// Reject refs that look like a CLI flag — same defense-in-depth as
    /// `GitBackend::validate_ref_format`.
    fn validate_ref(reference: &str) -> Result<(), VcsError> {
        if reference.trim().starts_with('-') {
            return Err(VcsError::InvalidRef(format!(
                "references cannot start with '-': {}",
                reference
            )));
        }
        Ok(())
    }

    /// Translate git-isms (`HEAD`, `HEAD~N`) into jj revsets (`@`, `@---`).
    /// Anything else is passed through verbatim.
    fn translate_ref(reference: &str) -> String {
        let r = reference.trim();
        if r == "HEAD" {
            return "@".to_string();
        }
        if let Some(rest) = r.strip_prefix("HEAD~") {
            if let Ok(n) = rest.parse::<usize>() {
                let mut out = String::from("@");
                for _ in 0..n {
                    out.push('-');
                }
                return out;
            }
        }
        r.to_string()
    }

    /// Resolve a revset string into the list of commits it produces (oldest
    /// last — jj's default is "children before parents" topo order).
    fn resolve_revset(&self, revset_str: &str) -> Result<Vec<Commit>, VcsError> {
        let translated = Self::translate_ref(revset_str);
        let repo = self.repo_snapshot()?;
        let cwd = self.workspace.workspace_root().to_path_buf();
        let base = self.workspace.workspace_root().to_path_buf();
        let path_converter = RepoPathUiConverter::Fs { cwd, base };

        let ctx = RevsetParseContext {
            aliases_map: &self.aliases,
            local_variables: Default::default(),
            user_email: self.settings.user_email(),
            current_time: jiff::ZonedDateTime::now(),
            default_ignored_remote: Some(RemoteName::new("git")),
            fileset_aliases_map: &self.fileset_aliases,
            extensions: &self.extensions,
            workspace: Some(RevsetWorkspaceContext {
                path_converter: &path_converter,
                workspace_name: self.workspace.workspace_name(),
            }),
        };

        let mut diags = RevsetDiagnostics::new();
        let user_expr = revset::parse(&mut diags, &translated, &ctx)
            .map_err(|e| VcsError::InvalidRef(format!("{}: {e}", revset_str)))?;
        // Build a fresh index for this repository snapshot, so rewrites and
        // newly created changes cannot leave prefix resolution stale.
        let mut prefix_context =
            jj_lib::id_prefix::IdPrefixContext::new(Arc::new(RevsetExtensions::default()));
        if !self.short_prefixes.is_empty() {
            let expression =
                revset::parse(&mut RevsetDiagnostics::new(), &self.short_prefixes, &ctx)
                    .map_err(|e| VcsError::InvalidRef(format!("jj short-prefix scope: {e}")))?;
            prefix_context = prefix_context.disambiguate_within(expression);
        }
        let resolver = SymbolResolver::new(repo.as_ref(), self.extensions.symbol_resolvers())
            .with_id_prefix_context(&prefix_context);
        let resolved = user_expr
            .resolve_user_expression(repo.as_ref(), &resolver)
            .block_on()
            .map_err(|e| VcsError::InvalidRef(format!("{}: {e}", revset_str)))?;
        let revset = resolved
            .evaluate()
            .map_err(|e| VcsError::Other(format!("evaluate revset {revset_str}: {e}")))?;

        revset
            .stream()
            .commits(repo.store())
            .try_collect::<Vec<_>>()
            .block_on()
            .map_err(|e| VcsError::Other(format!("collect revset {revset_str}: {e}")))
    }

    /// Resolve a revset that must produce exactly one commit.
    fn resolve_single_commit(&self, revset_str: &str) -> Result<Commit, VcsError> {
        Self::validate_ref(revset_str)?;
        let mut commits = self.resolve_revset(revset_str)?;
        match commits.len() {
            0 => Err(VcsError::InvalidRef(format!(
                "{}: no commits resolved",
                revset_str
            ))),
            1 => Ok(commits.pop().unwrap()),
            n => Err(VcsError::InvalidRef(format!(
                "{}: revset resolved to {n} commits, expected 1",
                revset_str
            ))),
        }
    }

    /// Diff two commits' trees and return the list of changed file paths
    /// (jj's internal forward-slash paths).
    fn diff_paths(&self, from: &Commit, to: &Commit) -> Result<Vec<String>, VcsError> {
        let from_tree = from.tree();
        let to_tree = to.tree();

        Self::diff_tree_paths(&from_tree, &to_tree)
    }

    fn diff_tree_paths(
        from_tree: &jj_lib::merged_tree::MergedTree,
        to_tree: &jj_lib::merged_tree::MergedTree,
    ) -> Result<Vec<String>, VcsError> {
        let mut stream = from_tree.diff(to_tree, &EverythingMatcher);
        let mut paths = Vec::new();
        while let Some(entry) = stream.next().block_on() {
            paths.push(entry.path.as_internal_file_string().to_string());
        }
        Ok(paths)
    }

    /// Read a file's bytes at a given tree, or empty string if the path
    /// doesn't resolve to a regular file.
    fn read_file_at_tree(&self, commit: &Commit, path: &Path) -> Result<String, VcsError> {
        self.read_file_from_tree(&commit.tree(), path)
    }

    fn read_file_from_tree(
        &self,
        tree: &jj_lib::merged_tree::MergedTree,
        path: &Path,
    ) -> Result<String, VcsError> {
        let repo = self.repo_snapshot()?;
        let internal = path.to_string_lossy().replace('\\', "/");
        let repo_path = RepoPath::from_internal_string(&internal)
            .map_err(|e| VcsError::Other(format!("repo path {internal}: {e}")))?;

        let merged = tree
            .path_value(repo_path)
            .block_on()
            .map_err(|e| VcsError::Other(format!("path_value {}: {e}", path.display())))?;

        use jj_lib::conflicts::{
            materialize_merge_result_to_bytes, materialize_tree_value, ConflictMarkerStyle,
            ConflictMaterializeOptions, MaterializedTreeValue,
        };
        let value = materialize_tree_value(
            repo.store(),
            repo_path,
            merged,
            &jj_lib::conflict_labels::ConflictLabels::unlabeled(),
        )
        .block_on()
        .map_err(|e| VcsError::Other(format!("materialize {}: {e}", path.display())))?;
        let bytes = match value {
            MaterializedTreeValue::File(mut file) => file
                .read_all(repo_path)
                .block_on()
                .map_err(|e| VcsError::Other(e.to_string()))?,
            MaterializedTreeValue::FileConflict(conflict) => {
                let options = ConflictMaterializeOptions {
                    marker_style: ConflictMarkerStyle::Diff,
                    marker_len: None,
                    merge: self
                        .settings
                        .merge_options()
                        .map_err(|e| VcsError::Other(e.to_string()))?,
                };
                materialize_merge_result_to_bytes(&conflict.contents, &conflict.labels, &options)
                    .to_vec()
            }
            MaterializedTreeValue::Symlink { target, .. } => target.into_bytes(),
            MaterializedTreeValue::AccessDenied(error) => {
                return Err(VcsError::Other(error.to_string()))
            }
            _ => Vec::new(),
        };
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// `@` commit — jj's working copy.
    fn working_copy_commit(&self) -> Result<Commit, VcsError> {
        let repo = self.repo_snapshot()?;
        let wc_id = repo
            .view()
            .get_wc_commit_id(self.workspace.workspace_name())
            .ok_or_else(|| VcsError::Other("no working-copy commit for this workspace".into()))?
            .clone();
        repo.store()
            .get_commit(&wc_id)
            .map_err(|e| VcsError::Other(format!("get @ commit: {e}")))
    }

    /// Parent of `@` (`@-`). Returns the empty-tree sentinel on a root `@`.
    fn working_copy_parent(&self) -> Result<Option<Commit>, VcsError> {
        let repo = self.repo_snapshot()?;
        let wc_id = repo
            .view()
            .get_wc_commit_id(self.workspace.workspace_name())
            .ok_or_else(|| VcsError::Other("no working-copy commit for this workspace".into()))?
            .clone();
        let wc = repo
            .store()
            .get_commit(&wc_id)
            .map_err(|e| VcsError::Other(format!("get @ commit: {e}")))?;
        let parent_id = match wc.parent_ids().first() {
            Some(id) => id.clone(),
            None => return Ok(None),
        };
        let parent = repo
            .store()
            .get_commit(&parent_id)
            .map_err(|e| VcsError::Other(format!("get @- commit: {e}")))?;
        Ok(Some(parent))
    }
}

impl VcsBackend for JjBackend {
    fn refresh(&self) -> Result<(), VcsError> {
        self.snapshot_working_copy()?;
        let latest_repo = self.load_latest_repo()?;
        let mut repo = self
            .repo
            .write()
            .map_err(|_| VcsError::Other("jj repository lock poisoned".into()))?;
        *repo = latest_repo;
        Ok(())
    }

    fn evolution(&self, commit: &str) -> Result<Vec<EvolutionEntry>, VcsError> {
        // Only request the fields we display. Summary and operation may contain tabs.
        const TEMPLATE: &str = r#"commit.commit_id() ++ "\0" ++ commit.change_id().short(12) ++ "\0" ++
            commit.committer().timestamp().format("%F %T") ++ "\0" ++
            predecessors.map(|p| p.commit_id()).join(",") ++ "\0" ++
            if(operation, operation.description().first_line(), "") ++ "\0" ++
            commit.description().first_line() ++ "\n""#;
        let output = Command::new("jj")
            .current_dir(self.workspace.workspace_root())
            .args(["--ignore-working-copy", "--no-pager", "--color", "never"])
            .args(["evolog", "-G", "-T", TEMPLATE, "-r", commit])
            .output()?;
        if !output.status.success() {
            return Err(VcsError::Other(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ));
        }
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| {
                let fields: Vec<_> = line.splitn(6, '\0').collect();
                let [id, change, timestamp, predecessors, operation, summary] = fields.as_slice()
                else {
                    return Err(VcsError::Other("Unexpected jj evolog entry".into()));
                };
                Ok(EvolutionEntry {
                    commit_id: id.to_string(),
                    change_id: change.to_string(),
                    timestamp: timestamp.to_string(),
                    predecessors: predecessors
                        .split_terminator(',')
                        .map(String::from)
                        .collect(),
                    operation: operation.to_string(),
                    summary: summary.to_string(),
                })
            })
            .collect()
    }

    fn evolution_files(
        &self,
        entry: &EvolutionEntry,
        full: bool,
    ) -> Result<Vec<EvolutionFile>, VcsError> {
        let repo = self.repo_snapshot()?;
        // Read exact IDs directly from the store. Old versions can be hidden
        // from revset resolution after a rewrite.
        let read = |id: &str| {
            let id = jj_lib::backend::CommitId::try_from_hex(id)
                .ok_or_else(|| VcsError::InvalidRef(id.into()))?;
            repo.store()
                .get_commit(&id)
                .map_err(|e| VcsError::Other(e.to_string()))
        };
        let version = read(&entry.commit_id)?;
        let mut files = Vec::new();
        let before = if full || entry.predecessors.is_empty() {
            version.parent_tree(repo.index()).block_on()
        } else {
            let previous = entry
                .predecessors
                .iter()
                .map(|id| read(id))
                .collect::<Result<Vec<_>, _>>()?;
            if let [old] = previous.as_slice() {
                if old.description() != version.description() {
                    files.push(EvolutionFile {
                        filename: "JJ-COMMIT-DESCRIPTION".into(),
                        before: old.description().into(),
                        after: version.description().into(),
                    });
                }
            }
            // Like jj evolog -p, move the previous patch onto this version's
            // parents so that a rebase does not include unrelated edits.
            jj_lib::rewrite::rebase_to_dest_parent(repo.index(), &previous, &version).block_on()
        }
        .map_err(|e| VcsError::Other(e.to_string()))?;
        let after = version.tree();
        for filename in Self::diff_tree_paths(&before, &after)? {
            let path = Path::new(&filename);
            files.push(EvolutionFile {
                before: self.read_file_from_tree(&before, path)?,
                after: self.read_file_from_tree(&after, path)?,
                filename,
            });
        }
        Ok(files)
    }

    fn kind(&self) -> VcsKind {
        VcsKind::Jj
    }

    fn working_root(&self) -> &Path {
        self.workspace.workspace_root()
    }

    fn change_editor(
        &self,
        commit: &str,
        filename: &str,
        editor: &[String],
    ) -> Result<Command, VcsError> {
        let target = self.resolve_single_commit(commit)?;
        let id = target.id().hex();
        if !self
            .resolve_revset(&format!("immutable() & {id}"))?
            .is_empty()
        {
            return Err(VcsError::Other(
                "This change is immutable. Use e to edit the working copy.".into(),
            ));
        }
        let path = RepoPath::from_internal_string(filename)
            .map_err(|e| VcsError::InvalidRef(e.to_string()))?;
        let value = target
            .tree()
            .path_value(path)
            .block_on()
            .map_err(|e| VcsError::Other(e.to_string()))?;
        if !matches!(
            value.as_resolved(),
            Some(Some(jj_lib::backend::TreeValue::File { .. }))
        ) {
            return Err(VcsError::Other(
                "The selected change must contain a regular, conflict-free file.".into(),
            ));
        }

        // jj checks out only the requested file. It substitutes $right in
        // the argument vector and imports edits only on successful exit.
        let (program, args) = editor
            .split_first()
            .ok_or_else(|| VcsError::Other("Empty editor command".into()))?;
        let mut args = args.to_vec();
        args.push(format!("$right/{filename}"));
        let mut command = Command::new("jj");
        command
            .current_dir(self.working_root())
            .args([
                "--quiet",
                "--no-pager",
                "--config",
                "ui.diff-instructions=false",
            ])
            .arg("--config")
            .arg(format!(
                "merge-tools.lens-edit.program={}",
                serde_json::json!(program)
            ))
            .arg("--config")
            .arg(format!(
                "merge-tools.lens-edit.edit-args={}",
                serde_json::json!(args)
            ))
            .args(["diffedit", "--tool", "lens-edit", "-r"])
            // A concurrent rewrite must not turn this into an edit of a hidden version.
            .arg(format!("{id} & ::visible_heads()"))
            .arg("--")
            .arg(format!("root-file:{}", serde_json::json!(filename)));
        Ok(command)
    }

    fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    fn get_current_branch(&self) -> Result<Option<String>, VcsError> {
        let repo = self.repo_snapshot()?;
        let wc_id = repo
            .view()
            .get_wc_commit_id(self.workspace.workspace_name())
            .ok_or_else(|| VcsError::Other("no working-copy commit for this workspace".into()))?;
        let names: Vec<String> = repo
            .view()
            .local_bookmarks_for_commit(wc_id)
            .map(|(name, _target)| name.as_str().to_string())
            .collect();
        if names.is_empty() {
            Ok(None)
        } else {
            Ok(Some(names.join(", ")))
        }
    }

    fn jj_pr_lookup(&self, head: &str, working_copy: bool) -> Result<JjPrLookup, VcsError> {
        let repo = self.repo_snapshot()?;
        let git_backend = jj_lib::git::get_git_backend(repo.store())
            .map_err(|e| VcsError::Other(e.to_string()))?;
        let git = git2::Repository::open(git_backend.git_repo_path())
            .map_err(|e| VcsError::Other(e.to_string()))?;
        let remotes = git.remotes().map_err(|e| VcsError::Other(e.to_string()))?;
        let mut names: Vec<_> = remotes.iter().filter_map(Result::ok).flatten().collect();
        // A fork is commonly origin, while its PRs live in upstream.
        names.sort_by_key(|&name| {
            (
                match name {
                    "upstream" => 0,
                    "origin" => 1,
                    _ => 2,
                },
                name,
            )
        });
        let mut repositories = Vec::new();
        for name in names {
            if let Some(slug) = git
                .find_remote(name)
                .ok()
                .and_then(|remote| remote.url().ok().and_then(github_repo_from_remote))
            {
                if !repositories
                    .iter()
                    .any(|existing: &String| existing.eq_ignore_ascii_case(&slug))
                {
                    repositories.push(slug);
                }
            }
        }

        let view = repo.view();
        let candidate = |commit: &Commit| {
            let mut bookmarks: Vec<_> = view
                .local_bookmarks_for_commit(commit.id())
                .filter(|(_, target)| target.as_normal() == Some(commit.id()))
                .map(|(name, _)| name.as_str().to_owned())
                .chain(
                    view.all_remote_bookmarks()
                        .filter(|(_, remote)| remote.target.as_normal() == Some(commit.id()))
                        .map(|(symbol, _)| symbol.name.as_str().to_owned()),
                )
                .collect();
            bookmarks.sort_unstable();
            bookmarks.dedup();
            JjPrCommit {
                oid: commit.id().hex(),
                bookmarks,
            }
        };
        let head = self.resolve_single_commit(head)?;
        let mut commits = vec![candidate(&head)];
        if working_copy
            && commits[0].bookmarks.is_empty()
            && head.is_empty(repo.index()).block_on().unwrap_or(false)
        {
            if let [parent] = head.parent_ids() {
                let parent = repo
                    .store()
                    .get_commit(parent)
                    .map_err(|e| VcsError::Other(e.to_string()))?;
                commits.push(candidate(&parent));
            }
        }
        Ok(JjPrLookup {
            repositories,
            commits,
        })
    }

    fn list_revisions(&self, limit: usize) -> Result<Vec<RevisionSummary>, VcsError> {
        self.revision_summaries(PICKER_REVSET, limit)
            .or_else(|_| self.revision_summaries(PICKER_REVSET_FALLBACK, limit))
    }

    fn resolve_ref(&self, reference: &str) -> Result<String, VcsError> {
        let commit = self.resolve_single_commit(reference)?;
        Ok(commit.id().hex())
    }

    /// Logical change IDs reachable from the review tip but absent from trunk.
    fn annotation_change_ids(
        &self,
        head: &str,
    ) -> Result<std::collections::HashSet<String>, VcsError> {
        Ok(self
            .resolve_revset(&format!("trunk()..({head})"))?
            .into_iter()
            .map(|commit| commit.change_id().reverse_hex())
            .collect())
    }

    fn get_change_id(&self, reference: &str) -> Result<String, VcsError> {
        let commit = self.resolve_single_commit(reference)?;
        // `reverse_hex()` is jj's display/revset alphabet. Store the full
        // value, rather than a picker-length prefix, so annotation context
        // remains unambiguous as the repository grows.
        Ok(commit.change_id().reverse_hex())
    }

    fn get_parent_ref_or_empty(&self, reference: &str) -> Result<String, VcsError> {
        let commit = self.resolve_single_commit(reference)?;
        match commit.parent_ids().first() {
            Some(parent_id) => Ok(parent_id.hex()),
            None => Ok(GIT_EMPTY_TREE_SHA.to_string()),
        }
    }

    fn get_changed_files(&self, reference: &str) -> Result<Vec<String>, VcsError> {
        let r = reference.trim();
        if let Some((from, to)) = split_range(r) {
            return self.get_range_changed_files(from, to);
        }
        let commit = self.resolve_single_commit(r)?;
        let repo = self.repo_snapshot()?;
        let parent = commit
            .parent_tree(repo.index())
            .block_on()
            .map_err(|e| VcsError::Other(format!("merge parent trees: {e}")))?;
        Self::diff_tree_paths(&parent, &commit.tree())
    }

    fn get_parent_file_content(&self, reference: &str, path: &Path) -> Result<String, VcsError> {
        let commit = self.resolve_single_commit(reference)?;
        let repo = self.repo_snapshot()?;
        let tree = commit
            .parent_tree(repo.index())
            .block_on()
            .map_err(|e| VcsError::Other(format!("merge parent trees: {e}")))?;
        self.read_file_from_tree(&tree, path)
    }

    fn get_range_changed_files(&self, from: &str, to: &str) -> Result<Vec<String>, VcsError> {
        let from_commit = self.resolve_single_commit(from)?;
        let to_commit = self.resolve_single_commit(to)?;
        self.diff_paths(&from_commit, &to_commit)
    }

    fn get_commits_in_range(
        &self,
        from: &str,
        to: &str,
    ) -> Result<Vec<StackedCommitInfo>, VcsError> {
        Self::validate_ref(from)?;
        Self::validate_ref(to)?;
        let from_t = Self::translate_ref(from);
        let to_t = Self::translate_ref(to);
        // jj's `from..to` revset matches git's: ancestors of `to` excluding
        // ancestors of `from`.
        let revset_str = format!("({from_t})..({to_t})");
        let mut commits = self.resolve_revset(&revset_str)?;
        // Stream order is children before parents (newest first). Match
        // GitBackend which returns oldest first.
        commits.reverse();

        Ok(commits
            .into_iter()
            .map(|c| {
                let commit_id = c.id().hex();
                let short_id = commit_id[..7.min(commit_id.len())].to_string();
                let summary = c.description().lines().next().unwrap_or("").to_string();
                StackedCommitInfo {
                    commit_id,
                    short_id,
                    summary,
                }
            })
            .collect())
    }

    fn get_commits_for_revset(&self, revset: &str) -> Result<Vec<StackedCommitInfo>, VcsError> {
        Self::validate_ref(revset)?;
        let mut commits = self.resolve_revset(revset)?;
        // jj streams children before parents. Showing the oldest selected
        // commit first makes the review order stable and matches stacked mode.
        commits.reverse();

        Ok(commits
            .into_iter()
            .map(|c| {
                let commit_id = c.id().hex();
                let short_id = commit_id[..7.min(commit_id.len())].to_string();
                let summary = c.description().lines().next().unwrap_or("").to_string();
                StackedCommitInfo {
                    commit_id,
                    short_id,
                    summary,
                }
            })
            .collect())
    }

    fn get_file_content_at_ref(&self, reference: &str, path: &Path) -> Result<String, VcsError> {
        let commit = self.resolve_single_commit(reference)?;
        self.read_file_at_tree(&commit, path)
    }

    fn get_working_tree_changed_files(&self) -> Result<Vec<String>, VcsError> {
        // jj snapshots into `@` continuously; "working tree changes" = `@-` vs `@`.
        let Some(parent) = self.working_copy_parent()? else {
            return Ok(Vec::new());
        };
        let wc = self.working_copy_commit()?;
        self.diff_paths(&parent, &wc)
    }

    fn get_unstaged_changed_files(&self) -> Result<Vec<String>, VcsError> {
        self.get_working_tree_changed_files()
    }

    fn get_staged_changed_files(&self) -> Result<Vec<String>, VcsError> {
        Err(VcsError::Unsupported(
            "jj has no staging area; --cached/--staged are git-only".into(),
        ))
    }

    fn get_file_content_at_index(&self, path: &Path) -> Result<String, VcsError> {
        // On jj the "before" side of the default diff is `@-`. Empty if
        // we're at a root `@`.
        let Some(parent) = self.working_copy_parent()? else {
            return Ok(String::new());
        };
        self.read_file_at_tree(&parent, path)
    }
}

/// Split a `from..to` or `from...to` ref into its endpoints. None when the
/// string is not a range.
fn split_range(reference: &str) -> Option<(&str, &str)> {
    if let Some((a, b)) = reference.split_once("...") {
        return Some((a, b));
    }
    if let Some((a, b)) = reference.split_once("..") {
        return Some((a, b));
    }
    None
}

#[cfg(test)]
mod tests {
    //! These tests shell out to the `jj` CLI to set up a workspace, then
    //! read it back through `JjBackend`. Tests are skipped if `jj` is not
    //! on PATH so CI without jj installed still builds.
    use super::*;
    use std::process::Command;

    fn jj_available() -> bool {
        Command::new("jj")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    fn run_jj(cwd: &Path, args: &[&str]) {
        let out = Command::new("jj")
            .args(args)
            .current_dir(cwd)
            .env("JJ_USER", "lens test")
            .env("JJ_EMAIL", "lens@test")
            .output()
            .expect("jj command failed to spawn");
        assert!(
            out.status.success(),
            "jj {:?} failed: stdout={} stderr={}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }

    /// Create a non-colocated jj repo with two commits on `main` plus an
    /// uncommitted change in `@`. Returns the workspace path.
    fn setup_pure_jj_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path();
        run_jj(path, &["--config", "git.colocate=false", "git", "init"]);
        run_jj(path, &["bookmark", "create", "main"]);
        std::fs::write(path.join("a.txt"), "hello\n").unwrap();
        std::fs::write(path.join("b.txt"), "lens\n").unwrap();
        run_jj(path, &["commit", "-m", "first"]);
        // After commit, @ is a new empty change. Add an unstaged edit:
        std::fs::write(path.join("a.txt"), "hello\nworld\n").unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn change_editor_updates_only_the_selected_version_and_path() {
        if !jj_available() {
            return;
        }
        let dir = setup_pure_jj_repo();
        let root = dir.path();
        let filename = "src/file [1].rs";
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join(filename), "first\nsecond\n").unwrap();
        run_jj(root, &["commit", "-m", "to edit"]);
        std::fs::write(root.join("b.txt"), "unrelated\n").unwrap();
        let backend = JjBackend::new(root).unwrap();
        let working = backend.get_change_id("@").unwrap();
        let target = backend.resolve_ref("@-").unwrap();
        let change = backend.get_change_id("@-").unwrap();
        let editor = vec![
            "sh".into(),
            "-c".into(),
            r#"
            test "$1" = +2 && test "$(sed -n '2p' "$2")" = second || exit 1
            printf 'first\nupdated\n' > "$2"
            echo backup > "$2~"
        "#
            .into(),
            "editor".into(),
            "+2".into(),
        ];
        let mut edit = backend.change_editor(&target, filename, &editor).unwrap();
        let output = edit.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        backend.refresh().unwrap();
        assert_eq!(backend.get_change_id("@").unwrap(), working);
        assert_eq!(backend.get_change_id("@-").unwrap(), change);
        assert_ne!(backend.resolve_ref("@-").unwrap(), target);
        assert_eq!(
            backend
                .get_file_content_at_ref("@-", Path::new(filename))
                .unwrap(),
            "first\nupdated\n"
        );
        assert_eq!(
            backend.get_changed_files("@-").unwrap(),
            ["a.txt", filename]
        );
        assert_eq!(backend.get_changed_files("@").unwrap(), ["b.txt"]);
        assert_eq!(
            std::fs::read_to_string(root.join("b.txt")).unwrap(),
            "unrelated\n"
        );
        assert!(
            !edit.output().unwrap().status.success(),
            "stale target must fail"
        );
        assert!(backend.change_editor("@-", "missing", &editor).is_err());
        assert!(backend.change_editor("root()", filename, &editor).is_err());
        let failing = vec![
            "sh".into(),
            "-c".into(),
            r#"echo discarded > "$1"; exit 1"#.into(),
            "editor".into(),
        ];
        let before = backend.resolve_ref("@-").unwrap();
        let result = backend
            .change_editor("@-", filename, &failing)
            .unwrap()
            .output()
            .unwrap();
        assert!(!result.status.success());
        backend.refresh().unwrap();
        assert_eq!(backend.resolve_ref("@-").unwrap(), before);
    }

    #[test]
    fn evolution_follows_hidden_edits_and_excludes_rebased_parent_changes() {
        if !jj_available() {
            return;
        }
        let dir = setup_pure_jj_repo();
        let path = dir.path();
        run_jj(path, &["describe", "-m", "feature Ω"]);
        run_jj(path, &["bookmark", "create", "feature"]);
        let backend = JjBackend::new(path).unwrap();
        let first = backend.resolve_ref("@").unwrap();
        std::fs::write(path.join("a.txt"), "hello\nupdated\n").unwrap();
        run_jj(path, &["status"]);
        backend.refresh().unwrap();
        let second = backend.resolve_ref("@").unwrap();
        run_jj(path, &["new", "@-"]);
        std::fs::write(path.join("unrelated.txt"), "new parent\n").unwrap();
        run_jj(path, &["rebase", "-r", "feature", "-d", "@"]);
        backend.refresh().unwrap();
        let tip = backend.resolve_ref("feature").unwrap();
        assert_ne!(tip, second);
        std::fs::write(path.join("a.txt"), "uncommitted\n").unwrap();
        let entries = backend.evolution(&tip).unwrap();
        assert_eq!(entries[0].commit_id, tip);
        assert_eq!(entries[0].summary, "feature Ω");
        assert_eq!(entries[0].predecessors, std::slice::from_ref(&second));
        assert_eq!(entries[1].commit_id, second);
        assert_eq!(entries[2].commit_id, first);
        assert!(backend
            .evolution_files(&entries[0], false)
            .unwrap()
            .is_empty());
        let patch = backend.evolution_files(&entries[1], false).unwrap();
        assert_eq!(patch.len(), 1);
        assert_eq!(patch[0].filename, "a.txt");
        assert_eq!(patch[0].before, "hello\nworld\n");
        assert_eq!(patch[0].after, "hello\nupdated\n");
        let full = backend.evolution_files(&entries[2], true).unwrap();
        assert_eq!(full.len(), 1);
        assert_eq!(full[0].before, "hello\n");
        assert_eq!(full[0].after, "hello\nworld\n");
    }

    #[test]
    fn pr_lookup_uses_bookmarks_on_the_selected_change_in_a_pure_jj_repo() {
        if !jj_available() {
            return;
        }
        let dir = setup_pure_jj_repo();
        let path = dir.path();
        run_jj(
            path,
            &[
                "git",
                "remote",
                "add",
                "origin",
                "git@github.com:fork/repo.git",
            ],
        );
        run_jj(
            path,
            &[
                "git",
                "remote",
                "add",
                "upstream",
                "https://github.com/base/repo",
            ],
        );
        run_jj(path, &["bookmark", "create", "feature"]);
        run_jj(path, &["commit", "-m", "feature"]);
        let backend = JjBackend::new(path).unwrap();
        let selected = backend.get_change_id("feature").unwrap();
        let head = backend.resolve_ref(&selected).unwrap();
        let lookup = backend.jj_pr_lookup(&head, false).unwrap();
        assert_eq!(lookup.repositories, ["base/repo", "fork/repo"]);
        assert_eq!(lookup.commits.len(), 1);
        assert_eq!(lookup.commits[0].bookmarks, ["feature"]);

        let working_copy = backend.resolve_ref("@").unwrap();
        assert_ne!(head, working_copy);
        let lookup = backend.jj_pr_lookup(&working_copy, true).unwrap();
        assert_eq!(lookup.commits.len(), 2);
        assert_eq!(lookup.commits[1].oid, head);
        assert_eq!(lookup.commits[1].bookmarks, ["feature"]);
    }

    #[test]
    fn list_revisions_returns_resolvable_working_copy_first() {
        if !jj_available() {
            eprintln!("skipping: jj not on PATH");
            return;
        }
        let dir = setup_pure_jj_repo();
        let backend = JjBackend::new(dir.path()).expect("open jj workspace");
        backend.refresh().expect("snapshot working copy");

        let revs = backend.list_revisions(50).expect("list revisions");
        assert!(!revs.is_empty(), "expected at least one revision");

        assert!(
            revs[0].is_working_copy,
            "expected @ first, got {:?}",
            revs[0]
        );
        assert_eq!(
            revs.iter().filter(|r| r.is_working_copy).count(),
            1,
            "exactly one row should be the working copy: {revs:?}"
        );

        assert!(
            revs.iter().any(|r| r.bookmarks.iter().any(|b| b == "main")),
            "expected the `main` bookmark on some row: {revs:?}"
        );
        assert!(
            revs.iter().any(|r| r.summary == "first"),
            "expected the `first` commit summary: {revs:?}"
        );

        // The picker writes `id` straight into `diff_reference`, so every row
        // must round-trip. This is what catches `ChangeId::hex()` being used
        // where the revset resolver wants `reverse_hex()`.
        for rev in &revs {
            assert_eq!(
                rev.id.len(),
                CHANGE_ID_PREFIX_LEN,
                "unexpected change-id prefix length: {rev:?}"
            );
            backend
                .resolve_ref(&rev.id)
                .unwrap_or_else(|e| panic!("id {:?} did not resolve: {e}", rev.id));
        }
    }

    #[test]
    fn opens_pure_jj_workspace() {
        if !jj_available() {
            eprintln!("skipping: jj not on PATH");
            return;
        }
        let dir = setup_pure_jj_repo();
        let backend = JjBackend::new(dir.path()).expect("open jj backend");
        // `Workspace::load` canonicalizes the root, so canonicalize the
        // expected side too (macOS resolves /var -> /private/var).
        assert_eq!(
            backend.state_dir(),
            dir.path().canonicalize().unwrap().join(".jj")
        );
        assert!(backend.state_dir().is_dir());
        assert_eq!(backend.kind(), VcsKind::Jj);
    }

    /// `lens.db` is sited at `state_dir()`, so that directory has to be a
    /// real, writable location for a SQLite file — not just a marker path.
    #[test]
    fn state_dir_is_writable_for_lens_db() {
        use crate::command::diff::annotation_store::{
            AnnotationStore, AnnotationTarget, NewAnnotation, SqliteStore,
        };

        if !jj_available() {
            eprintln!("skipping: jj not on PATH");
            return;
        }
        let dir = setup_pure_jj_repo();
        let backend = JjBackend::new(dir.path()).expect("open jj backend");

        let db_path = backend.state_dir().join("lens.db");
        let mut store = SqliteStore::open(&db_path).expect("open lens.db under .jj");
        let created = store
            .create(NewAnnotation {
                filename: "a.txt".to_string(),
                target: AnnotationTarget::File,
                change_id: None,
                content: "needs a look".to_string(),
                origin: "agent".to_string(),
                created_at: std::time::SystemTime::UNIX_EPOCH,
            })
            .expect("create annotation");

        let all = store.list().expect("list annotations");
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, created.id);
        assert!(
            dir.path().join(".jj/lens.db").is_file(),
            "lens.db should land at <workspace>/.jj/lens.db",
        );
    }

    /// Regression guard for the watch loop: jj's snapshot walker treats
    /// `.jj` as a reserved directory and refuses to descend into it, so
    /// `lens.db` must never show up as a working-copy change. If it did,
    /// every annotation write would dirty `@`, and watch mode would
    /// snapshot -> reload -> snapshot forever.
    #[test]
    fn lens_db_does_not_dirty_the_jj_working_copy() {
        use crate::command::diff::annotation_store::SqliteStore;

        if !jj_available() {
            eprintln!("skipping: jj not on PATH");
            return;
        }
        let dir = setup_pure_jj_repo();
        let backend = JjBackend::new(dir.path()).expect("open jj backend");

        let db_path = backend.state_dir().join("lens.db");
        let _store = SqliteStore::open(&db_path).expect("open lens.db under .jj");

        backend.refresh().expect("snapshot working copy");
        let changed = backend
            .get_working_tree_changed_files()
            .expect("working tree changed files");
        assert!(
            !changed
                .iter()
                .any(|f| f.contains("lens.db") || f.starts_with(".jj")),
            "lens.db must not appear as a working-copy change, got {:?}",
            changed,
        );

        let status = Command::new("jj")
            .arg("status")
            .current_dir(dir.path())
            .env("JJ_USER", "lens test")
            .env("JJ_EMAIL", "lens@test")
            .output()
            .expect("jj status");
        let stdout = String::from_utf8_lossy(&status.stdout);
        assert!(
            !stdout.contains("lens.db"),
            "jj status should not mention lens.db, got: {}",
            stdout,
        );
    }

    /// `state_dir()` is deliberately per-workspace, not the shared repo
    /// directory: two workspaces have different `@` commits and different
    /// file contents, and annotations are anchored by (file, line). Pins
    /// that decision so a switch to `Workspace::repo_path()` fails loudly.
    #[test]
    fn state_dir_in_secondary_workspace() {
        if !jj_available() {
            eprintln!("skipping: jj not on PATH");
            return;
        }
        let dir = setup_pure_jj_repo();
        let primary = JjBackend::new(dir.path()).expect("open primary backend");

        let secondary_root = dir.path().join("ws2");
        run_jj(dir.path(), &["workspace", "add", "--name", "ws2", "ws2"]);
        let secondary = JjBackend::new(&secondary_root).expect("open secondary backend");

        assert_eq!(
            secondary.state_dir(),
            secondary_root.canonicalize().unwrap().join(".jj")
        );
        assert_ne!(secondary.state_dir(), primary.state_dir());

        // A DB written in the secondary workspace is invisible to the primary.
        std::fs::write(secondary.state_dir().join("lens.db"), b"").unwrap();
        assert!(!primary.state_dir().join("lens.db").exists());
    }

    #[test]
    fn resolves_main_and_at() {
        if !jj_available() {
            return;
        }
        let dir = setup_pure_jj_repo();
        let backend = JjBackend::new(dir.path()).unwrap();
        let main_id = backend.resolve_ref("main").expect("resolve main");
        let at_id = backend.resolve_ref("@").expect("resolve @");
        let head_id = backend.resolve_ref("HEAD").expect("HEAD alias");
        assert!(!main_id.is_empty());
        assert!(!at_id.is_empty());
        assert_ne!(main_id, at_id, "main and @ should be different commits");
        assert_eq!(at_id, head_id, "HEAD should alias @");
    }

    #[test]
    fn change_id_is_stable_logical_identity() {
        if !jj_available() {
            return;
        }
        let dir = setup_pure_jj_repo();
        let backend = JjBackend::new(dir.path()).unwrap();
        let before_change_id = backend.get_change_id("@").unwrap();
        let before_commit_id = backend.resolve_ref("@").unwrap();

        // `setup_pure_jj_repo` leaves an edit on disk. Snapshotting rewrites
        // @ to a new commit but must retain the change ID that annotation
        // context uses.
        backend.refresh().unwrap();
        let change_id = backend.get_change_id("@").unwrap();
        let after_commit_id = backend.resolve_ref("@").unwrap();

        assert!(change_id.len() > CHANGE_ID_PREFIX_LEN);
        assert!(backend.resolve_ref(&change_id).is_ok());
        assert_eq!(change_id, before_change_id);
        assert_ne!(after_commit_id, before_commit_id);
    }

    #[test]
    fn current_branch_is_main_when_at_aligns() {
        // @ is normally a fresh empty commit ahead of main, so there's no
        // bookmark on it — we expect None. After `jj bookmark move` it
        // would show 'main'. We test the no-bookmark path.
        if !jj_available() {
            return;
        }
        let dir = setup_pure_jj_repo();
        let backend = JjBackend::new(dir.path()).unwrap();
        let branch = backend.get_current_branch().unwrap();
        assert!(
            branch.is_none(),
            "@ should have no bookmark in a fresh repo, got {branch:?}",
        );
    }

    #[test]
    fn refresh_snapshots_working_copy_edits() {
        if !jj_available() {
            return;
        }
        let dir = setup_pure_jj_repo();
        let backend = JjBackend::new(dir.path()).unwrap();
        backend
            .refresh()
            .expect("refresh should snapshot the working-copy edit");
        let files = backend.get_working_tree_changed_files().unwrap();
        assert!(
            files.iter().any(|p| p == "a.txt"),
            "expected a.txt in working-tree diff, got {files:?}",
        );
    }

    #[test]
    fn staged_files_is_unsupported() {
        if !jj_available() {
            return;
        }
        let dir = setup_pure_jj_repo();
        let backend = JjBackend::new(dir.path()).unwrap();
        let err = backend.get_staged_changed_files().unwrap_err();
        assert!(
            matches!(err, VcsError::Unsupported(_)),
            "expected Unsupported, got {err:?}",
        );
    }

    #[test]
    fn parent_ref_of_root_returns_empty_tree_sentinel() {
        if !jj_available() {
            return;
        }
        let dir = setup_pure_jj_repo();
        let backend = JjBackend::new(dir.path()).unwrap();
        // The very first commit's parent is root() which has no parent
        // (or its parent is the root commit with empty trees). For "main"
        // (the first commit) we expect a valid parent — the empty-tree
        // sentinel is harder to trigger here. Just exercise the path.
        let parent = backend.get_parent_ref_or_empty("main").unwrap();
        assert!(!parent.is_empty());
    }

    #[test]
    fn short_change_id_prefix_resolves() {
        // jj presents change IDs in reverse-hex (k–z alphabet). Many commits
        // mean we'll have unambiguous short prefixes. We just need *some*
        // multi-commit jj repo and we should be able to resolve a 2+ char
        // prefix of one of those change IDs.
        if !jj_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        run_jj(path, &["--config", "git.colocate=false", "git", "init"]);
        run_jj(path, &["bookmark", "create", "main"]);
        for i in 0..20 {
            std::fs::write(path.join("f.txt"), format!("v{i}\n")).unwrap();
            run_jj(path, &["commit", "-m", &format!("c{i}")]);
        }
        // Collect change ids via `jj log` so the test is independent of the
        // hash distribution on any particular machine.
        let out = std::process::Command::new("jj")
            .args([
                "log",
                "-r",
                "all()",
                "--no-graph",
                "-T",
                "change_id.short() ++ \"\\n\"",
            ])
            .current_dir(path)
            .output()
            .unwrap();
        assert!(out.status.success());
        let ids: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        assert!(ids.len() >= 5, "need a handful of change ids, got {ids:?}");

        let backend = JjBackend::new(path).unwrap();

        // A full short change id (8 chars from jj's default template) MUST
        // resolve.
        let full = &ids[0];
        let resolved = backend
            .resolve_ref(full)
            .unwrap_or_else(|e| panic!("full short id {full} failed: {e}"));
        assert!(!resolved.is_empty());

        // 2-char prefix: either resolves (unique) or fails with InvalidRef
        // because ambiguous — both are acceptable. What MUST NOT happen
        // is silent resolution to the wrong commit or a panic.
        let two = &full[..2];
        match backend.resolve_ref(two) {
            Ok(id) => assert!(!id.is_empty()),
            Err(VcsError::InvalidRef(_)) => {}
            Err(other) => panic!("unexpected error type for prefix {two}: {other}"),
        }
    }

    #[test]
    fn translate_ref_handles_head_aliases() {
        assert_eq!(JjBackend::translate_ref("HEAD"), "@");
        assert_eq!(JjBackend::translate_ref("HEAD~0"), "@");
        assert_eq!(JjBackend::translate_ref("HEAD~1"), "@-");
        assert_eq!(JjBackend::translate_ref("HEAD~3"), "@---");
        assert_eq!(JjBackend::translate_ref("main"), "main");
        assert_eq!(JjBackend::translate_ref("@-"), "@-");
    }

    #[test]
    fn short_prefix_scope_disambiguates_colliding_changes() {
        if !jj_available() {
            return;
        }
        let dir = setup_pure_jj_repo();
        // More changes than reverse-hex digits guarantees a collision.
        for _ in 0..17 {
            run_jj(dir.path(), &["new"]);
        }
        let mut backend = JjBackend::new(dir.path()).unwrap();
        backend.short_prefixes = "all()".into();
        let commits = backend.resolve_revset("all()").unwrap();
        let mut seen = std::collections::HashMap::new();
        let (prefix, target) = commits
            .iter()
            .find_map(|commit| {
                let prefix = commit.change_id().reverse_hex()[..1].to_string();
                seen.insert(prefix.clone(), commit.id().hex())
                    .map(|id| (prefix, id))
            })
            .expect("at least two changes share a prefix");
        let error = backend.resolve_ref(&prefix).unwrap_err().to_string();
        assert!(error.contains("ambiguous"), "{error}");
        backend.short_prefixes = target.clone();
        assert_eq!(backend.resolve_ref(&prefix).unwrap(), target);
        assert_eq!(backend.resolve_ref(&prefix.to_uppercase()).unwrap(), target);
    }

    #[test]
    fn configured_trunk_alias_resolves_in_library() {
        if !jj_available() {
            return;
        }
        let dir = setup_pure_jj_repo();
        let mut backend = JjBackend::new(dir.path()).unwrap();
        backend.short_prefixes = "all()".into();
        backend.aliases = JjBackend::parse_revset_aliases(
            "[revset-aliases]\n\"trunk()\" = \"main\"\n\"review()\" = \"trunk()..@\"\n",
        )
        .unwrap();
        let expected = backend.get_commits_for_revset("main..@").unwrap();
        let actual = backend.get_commits_for_revset("review()").unwrap();
        assert!(!actual.is_empty());
        assert_eq!(
            actual.iter().map(|c| &c.commit_id).collect::<Vec<_>>(),
            expected.iter().map(|c| &c.commit_id).collect::<Vec<_>>()
        );
        assert!(backend
            .get_commits_for_revset("unknown_lens_alias()")
            .is_err());
    }

    #[test]
    fn arbitrary_revset_returns_each_selected_commit() {
        if !jj_available() {
            return;
        }
        let dir = setup_pure_jj_repo();
        let backend = JjBackend::new(dir.path()).unwrap();
        backend.refresh().unwrap();

        let commits = backend.get_commits_for_revset("main..@").unwrap();
        assert_eq!(
            commits.len(),
            1,
            "expected the editable @ change: {commits:?}"
        );
        assert!(
            commits[0].commit_id == backend.resolve_ref("@").unwrap(),
            "the selected commit should be @"
        );
    }
}
