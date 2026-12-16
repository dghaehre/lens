/// Keep columns stable until their pending parent is visited. Multiple columns
/// targeting the same ancestor join on that ancestor's row.
pub(super) fn revision_graph_row(
    lanes: &mut Vec<Option<String>>,
    id: &str,
    parents: &[String],
    working_copy: bool,
) -> String {
    let column = lanes
        .iter()
        .position(|lane| lane.as_deref() == Some(id))
        .unwrap_or_else(|| {
            let column = lanes
                .iter()
                .position(Option::is_none)
                .unwrap_or(lanes.len());
            if column == lanes.len() {
                lanes.push(None);
            }
            lanes[column] = Some(id.to_string());
            column
        });
    let mut joined = vec![column];
    for (index, lane) in lanes.iter_mut().enumerate() {
        if lane.as_deref() == Some(id) {
            if index != column {
                joined.push(index);
            }
            *lane = None;
        }
    }
    for (index, parent) in parents.iter().enumerate() {
        // The first parent continues vertically. Other parents branch into
        // separate columns, joining existing ancestry when it is visited.
        let target = if index == 0 {
            column
        } else {
            lanes
                .iter()
                .position(Option::is_none)
                .unwrap_or(lanes.len())
        };
        if target == lanes.len() {
            lanes.push(None);
        }
        lanes[target] = Some(parent.clone());
        joined.push(target);
    }
    let left = *joined.iter().min().unwrap();
    let right = *joined.iter().max().unwrap();
    let mut graph = String::new();
    for (index, lane) in lanes.iter().enumerate() {
        graph.push(if index == column {
            if working_copy {
                '@'
            } else {
                '○'
            }
        } else if joined.contains(&index) {
            if lane.is_some() {
                '┬'
            } else {
                '┘'
            }
        } else if index >= left && index <= right {
            if lane.is_some() {
                '┼'
            } else {
                '─'
            }
        } else if lane.is_some() {
            '│'
        } else {
            ' '
        });
        graph.push(if index >= left && index < right {
            '─'
        } else {
            ' '
        });
    }
    while lanes.last() == Some(&None) {
        lanes.pop();
    }
    graph
}

use std::collections::HashSet;

use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Paragraph},
};

use super::theme;
use crate::vcs::{RevisionSummary, VcsBackend};

#[derive(Default)]
pub struct History {
    pub revisions: Vec<RevisionSummary>,
    pub selected: String,
    pub base: Option<String>,
    pub range: Option<HashSet<String>>,
    pub error: Option<String>,
}

impl History {
    pub fn load(backend: &dyn VcsBackend, commit: Option<&str>, reference: Option<&str>) -> Self {
        match Self::try_load(backend, commit, reference) {
            Ok(history) => history,
            Err(error) => Self {
                error: Some(error),
                ..Self::default()
            },
        }
    }

    fn try_load(
        backend: &dyn VcsBackend,
        commit: Option<&str>,
        reference: Option<&str>,
    ) -> Result<Self, String> {
        let resolve = |reference: &str| backend.resolve_ref(reference).map_err(|e| e.to_string());
        let mut history = Self::default();
        if let Some(commit) = commit {
            history.selected = resolve(commit)?;
        } else if let Some((from, to)) =
            reference.and_then(crate::commit_reference::split_endpoint_range)
        {
            let from = resolve(from)?;
            let to = resolve(to)?;
            history.range = Some(
                backend
                    .get_commits_in_range(&from, &to)
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .map(|commit| commit.commit_id)
                    .collect(),
            );
            history.base = Some(from);
            history.selected = to;
        } else {
            history.selected = resolve("@")?;
            history.base = reference.map(resolve).transpose()?;
        }
        let mut targets = vec![history.selected.clone()];
        if let Some(base) = &history.base {
            targets.push(base.clone());
        }
        history.revisions = backend
            .list_history_revisions(&targets)
            .map_err(|e| e.to_string())?;
        Ok(history)
    }
}

/// Shared by rendering and input hit-testing. Small terminals keep room for
/// files; hiding the history restores the entire file explorer height.
pub fn split_sidebar(area: Rect, history_visible: bool) -> (Rect, Rect) {
    let height = if history_visible && area.height >= 12 {
        (area.height / 3).max(6)
    } else {
        0
    };
    (
        Rect {
            height: area.height - height,
            ..area
        },
        Rect {
            y: area.y + area.height - height,
            height,
            ..area
        },
    )
}

/// Join both sidebar sections to the diff's shared vertical border.
pub fn render_junctions(frame: &mut Frame, width: u16, stacked: bool, visible: bool) {
    let area = frame.area();
    let content = Rect::new(
        area.x,
        area.y + u16::from(stacked),
        width,
        area.height.saturating_sub(1 + u16::from(stacked)),
    );
    if width == 0 || content.height == 0 {
        return;
    }
    let (files, history) = split_sidebar(content, visible);
    let mut junctions = vec![(content.y, '┬'), (content.bottom() - 1, '┴')];
    if history.height > 0 {
        junctions.extend([(files.bottom() - 1, '┤'), (history.y, '┤')]);
    }
    for (y, symbol) in junctions {
        if let Some(cell) = frame
            .buffer_mut()
            .cell_mut(Position::new(area.x + width, y))
        {
            cell.set_char(symbol)
                .set_fg(theme::get().ui.border_unfocused);
        }
    }
}

fn review_background() -> Color {
    // Neutral gray like jjui's blended selection, brighter than diff context
    // without replacing the graph and description foreground colors.
    match theme::get().mode {
        theme::ThemeMode::Dark => Color::Rgb(80, 81, 84),
        theme::ThemeMode::Light => Color::Rgb(220, 220, 220),
    }
}

pub fn render_history(frame: &mut Frame, area: Rect, history: &History) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let t = theme::get();
    let title = if history.range.is_some() {
        " History · range [H] "
    } else {
        " History [H] "
    };
    let block = Block::default()
        .title(title)
        .borders(Borders::TOP | Borders::BOTTOM | Borders::LEFT)
        .style(Style::default().bg(t.ui.bg))
        .border_style(Style::default().fg(t.ui.border_unfocused));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if let Some(error) = &history.error {
        frame.render_widget(
            Paragraph::new(format!("History unavailable: {error}"))
                .style(Style::default().fg(t.ui.text_muted)),
            inner,
        );
        return;
    }
    let mut lanes = Vec::new();
    let mut lines = Vec::new();
    let mut selected_line = 0;
    for rev in &history.revisions {
        let selected = rev.commit_id == history.selected;
        let base = history.base.as_deref() == Some(&rev.commit_id);
        let in_range = history
            .range
            .as_ref()
            .is_some_and(|range| range.contains(&rev.commit_id));
        if selected {
            selected_line = lines.len();
        }
        let mut marker = revision_graph_row(
            &mut lanes,
            &rev.commit_id,
            &rev.parent_ids,
            rev.is_working_copy,
        );
        if rev.is_immutable && !rev.is_working_copy {
            marker = marker.replace('○', "◆");
        }
        let label = if base && selected {
            " [base/tip]"
        } else if base {
            " [base]"
        } else if selected {
            if history.range.is_some() {
                " [tip]"
            } else {
                " [review]"
            }
        } else if in_range {
            " +"
        } else {
            ""
        };
        let id_len = rev.unique_prefix_len.max(6).min(rev.id.len());
        let bookmark = if rev.bookmarks.is_empty() {
            String::new()
        } else {
            format!(" {}", rev.bookmarks.join(","))
        };
        let prefix = rev.unique_prefix_len.min(id_len);
        lines.push(Line::from(vec![
            Span::styled(marker, Style::default().fg(t.ui.status_added)),
            Span::styled(
                rev.id[..prefix].to_string(),
                Style::default().fg(Color::Magenta).bold(),
            ),
            Span::styled(
                rev.id[prefix..id_len].to_string(),
                Style::default().fg(t.ui.text_muted),
            ),
            Span::styled(label, Style::default().fg(t.ui.text_muted)),
            Span::styled(bookmark, Style::default().fg(Color::Magenta)),
        ]));
        let continuation: String = lanes
            .iter()
            .map(|lane| if lane.is_some() { "│ " } else { "  " })
            .collect();
        let description = if rev.summary.is_empty() {
            "(no description set)"
        } else {
            &rev.summary
        };
        lines.push(Line::from(vec![
            Span::styled(continuation, Style::default().fg(t.ui.text_muted)),
            Span::styled(
                if rev.is_empty { "(empty) " } else { "" },
                Style::default().fg(t.ui.status_added),
            ),
            Span::styled(
                description.to_string(),
                Style::default().fg(if rev.summary.is_empty() && !rev.is_empty {
                    Color::Yellow
                } else if rev.summary.is_empty() {
                    t.ui.status_added
                } else {
                    t.ui.text_primary
                }),
            ),
        ]));
    }
    // Keep both lines of the reviewed change visible, with nearby ancestry.
    let height = inner.height as usize;
    let visible_changes = (height / 2).max(1);
    let offset = (selected_line / 2)
        .saturating_sub(visible_changes / 2)
        .min(history.revisions.len().saturating_sub(visible_changes))
        * 2;
    for (row, line) in lines
        .into_iter()
        .skip(offset)
        .take(height.min(visible_changes * 2))
        .enumerate()
    {
        let selected = (selected_line..selected_line + 2).contains(&(offset + row));
        // A paragraph per row fills the entire available width, including
        // trailing space, while preserving the picker's individual colors.
        let bg = if selected {
            review_background()
        } else {
            t.ui.bg
        };
        frame.render_widget(
            Paragraph::new(line).style(Style::default().bg(bg)),
            Rect {
                y: inner.y + row as u16,
                height: 1,
                ..inner
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcs::JjBackend;
    use ratatui::{backend::TestBackend, Terminal};
    use std::{fs, process::Command};

    fn revision(id: &str, parents: &[&str], working: bool) -> RevisionSummary {
        RevisionSummary {
            id: id.into(),
            commit_id: id.into(),
            parent_ids: parents.iter().map(|id| (*id).into()).collect(),
            summary: format!("description {id}"),
            is_working_copy: working,
            unique_prefix_len: 1,
            author: String::new(),
            timestamp: String::new(),
            bookmarks: vec![],
            is_empty: false,
            is_immutable: false,
        }
    }

    fn screen(history: &History, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| render_history(frame, frame.area(), history))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn layout_preserves_files_and_has_disjoint_mouse_regions() {
        for height in 0..80 {
            let area = Rect::new(0, 1, 30, height);
            for visible in [false, true] {
                let (files, history) = split_sidebar(area, visible);
                assert_eq!(files.height + history.height, height);
                assert_eq!(files.bottom(), history.y);
                assert_eq!(history.bottom(), area.bottom());
                if height < 12 || !visible {
                    assert_eq!(history.height, 0);
                } else {
                    assert!(files.height >= 6);
                    assert!(history.height >= 6);
                }
                for y in history.y..history.bottom() {
                    assert!(!files.contains(Position::new(2, y)));
                }
            }
        }
    }

    #[test]
    fn graph_marks_working_copy_separately_from_review_and_range() {
        let mut history = History {
            revisions: vec![
                revision("working", &["middle"], true),
                revision("middle", &["base"], false),
                revision("base", &[], false),
            ],
            selected: "middle".into(),
            ..History::default()
        };
        let output = screen(&history, 40, 12);
        assert!(output.contains("@ workin"), "{output}");
        assert!(output.contains("○ middle [review]"), "{output}");
        history.selected = "working".into();
        history.base = Some("base".into());
        history.range = Some(HashSet::from(["working".into(), "middle".into()]));
        let output = screen(&history, 40, 12);
        for text in ["range", "workin [tip]", "middle +", "base [base]"] {
            assert!(output.contains(text), "missing {text}: {output}");
        }
        // Narrow terminals must clip safely rather than wrap into adjacent panels.
        for (width, height) in [(1, 1), (8, 3), (20, 6)] {
            screen(&history, width, height);
        }
    }

    #[test]
    fn reviewed_change_is_visible_when_scrolled_beyond_initial_rows() {
        let mut revisions = Vec::new();
        for n in 0..30 {
            revisions.push(revision(&format!("change{n:02}"), &[], false));
        }
        let history = History {
            selected: "change29".into(),
            revisions,
            ..History::default()
        };
        let output = screen(&history, 40, 8);
        assert!(output.contains("review"), "{output}");
        assert!(output.contains("description change29"), "{output}");
        assert!(!output.contains("description change00"));
    }

    #[test]
    fn picker_colors_survive_subtle_full_width_review_highlight() {
        let history = History {
            revisions: vec![
                revision("working", &[], true),
                revision("parent", &[], false),
            ],
            selected: "working".into(),
            ..History::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(40, 8)).unwrap();
        terminal
            .draw(|frame| render_history(frame, frame.area(), &history))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let t = theme::get();
        for y in [1, 2] {
            for x in 1..40 {
                assert_eq!(
                    buffer[(x, y)].bg,
                    review_background(),
                    "background at {x},{y}"
                );
            }
        }
        assert_ne!(review_background(), t.ui.selection_bg);
        assert_eq!(buffer[(1, 1)].fg, t.ui.status_added);
        assert_eq!(buffer[(3, 1)].fg, Color::Magenta);
        assert_eq!(buffer[(4, 1)].fg, t.ui.text_muted);
        assert_eq!(buffer[(1, 2)].fg, t.ui.text_primary);
        assert_eq!(buffer[(39, 3)].bg, t.ui.bg);
    }

    #[test]
    fn history_starts_hidden_and_renders_safely_when_enabled() {
        use super::super::{render::render_empty_state, state::AppState};
        let mut state = AppState::new(vec![], None);
        state.history = Some(History {
            revisions: vec![revision("working", &[], true)],
            selected: "working".into(),
            ..History::default()
        });
        for (width, height) in [(120, 30), (40, 12), (8, 3), (1, 1)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal
                .draw(|frame| render_empty_state(frame, false, &state))
                .unwrap();
            if width == 120 {
                let buffer = terminal.backend().buffer();
                let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
                assert!(!text.contains("History"));
                assert!(text.contains("No changes detected"));
                state.show_history = true;
                terminal
                    .draw(|frame| render_empty_state(frame, false, &state))
                    .unwrap();
                let text: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                assert!(text.contains("History"));
                assert!(text.contains("No changes detected"));
            }
        }
        state.history = None;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| render_empty_state(frame, false, &state))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(!text.contains("History"));
    }

    #[test]
    fn real_jj_history_tracks_ranges_rewrites_and_old_changes() {
        if !Command::new("jj")
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success())
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let jj = |args: &[&str]| {
            let out = Command::new("jj")
                .args(args)
                .current_dir(dir.path())
                .env("JJ_USER", "Lens test")
                .env("JJ_EMAIL", "lens@test")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        jj(&["git", "init", "--config", "git.colocate=false"]);
        fs::write(dir.path().join("a.txt"), "base\n").unwrap();
        jj(&["commit", "-m", "base"]);
        jj(&["bookmark", "create", "base", "-r", "@-"]);
        fs::write(dir.path().join("a.txt"), "tip\n").unwrap();
        jj(&["describe", "-m", "tip"]);
        let backend = JjBackend::new(dir.path()).unwrap();
        let base = backend.resolve_ref("base").unwrap();
        let tip = backend.resolve_ref("@").unwrap();
        let history = History::load(&backend, None, Some("base..@"));
        assert!(history.error.is_none(), "{:?}", history.error);
        assert_eq!(history.selected, tip);
        assert_eq!(history.base.as_deref(), Some(base.as_str()));
        assert_eq!(history.range, Some(HashSet::from([tip.clone()])));
        let historical = History::load(&backend, Some(&base), Some("base..@"));
        assert_eq!(historical.selected, base);
        assert!(historical.range.is_none());
        assert!(historical
            .revisions
            .iter()
            .any(|rev| rev.commit_id == tip && rev.is_working_copy));
        jj(&["describe", "-m", "updated tip"]);
        backend.refresh().unwrap();
        let updated = History::load(&backend, None, Some("base..@"));
        assert_ne!(updated.selected, tip);
        assert!(updated
            .revisions
            .iter()
            .any(|rev| rev.summary == "updated tip"));
        for _ in 0..25 {
            jj(&["new"]);
        }
        // Remove the bookmark that would otherwise keep base in the picker.
        jj(&["bookmark", "delete", "base"]);
        backend.refresh().unwrap();
        assert!(!backend
            .list_revisions(50)
            .unwrap()
            .iter()
            .any(|rev| rev.commit_id == base));
        let old = History::load(&backend, Some(&base), None);
        assert!(old.error.is_none(), "{:?}", old.error);
        assert!(old.revisions.iter().any(|rev| rev.commit_id == base));
        assert!(screen(&old, 40, 8).contains("review"));
    }
}
