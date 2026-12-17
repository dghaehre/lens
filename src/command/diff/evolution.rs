//! Evolog changes which pair of trees feeds the normal diff viewer.
//! The live review and its annotation store stay intact until we return.
use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Paragraph},
};

use super::{
    loader::file_diff,
    state::{AppState, PendingKey},
    theme,
    types::FocusedPanel,
};
use crate::vcs::{EvolutionEntry, VcsBackend};

pub struct Evolution {
    entries: Vec<EvolutionEntry>,
    selected: usize,
    full: bool,
    original: AppState,
    pub refresh_pending: bool,
}

impl Evolution {
    pub fn open(state: &mut AppState, backend: &dyn VcsBackend) -> Result<(), String> {
        let target = state
            .current_commit()
            .map(|c| c.commit_id.as_str())
            .or_else(|| {
                state
                    .diff_reference
                    .as_deref()
                    .and_then(crate::commit_reference::split_endpoint_range)
                    .map(|(_, tip)| tip)
            })
            .unwrap_or("@");
        let id = backend.resolve_ref(target).map_err(|e| e.to_string())?;
        let entries = backend.evolution(&id).map_err(|e| e.to_string())?;
        let first = entries
            .first()
            .ok_or("No recorded versions for this change")?;
        let review = Self::review(state, first, false, backend)?;
        let original = std::mem::replace(state, review);
        state.evolution = Some(Box::new(Self {
            entries,
            selected: 0,
            full: false,
            original,
            refresh_pending: false,
        }));
        Ok(())
    }

    fn review(
        state: &AppState,
        entry: &EvolutionEntry,
        full: bool,
        backend: &dyn VcsBackend,
    ) -> Result<AppState, String> {
        let files = backend
            .evolution_files(entry, full)
            .map_err(|e| e.to_string())?;
        let focus = state
            .file_diffs
            .get(state.current_file)
            .map(|f| f.filename.as_str())
            .filter(|name| files.iter().any(|f| f.filename == *name));
        let diffs = files
            .into_iter()
            .map(|f| file_diff(f.filename, f.before, f.after))
            .collect();
        let mut review = AppState::new(diffs, focus);
        review.settings = state.settings.clone();
        review.is_jj = true;
        review.focused_panel = FocusedPanel::Evolog;
        review.diff_reference = Some(entry.change_id.clone());
        Ok(review)
    }

    // Load before switching so an unavailable version leaves the current diff intact.
    pub fn select(
        state: &mut AppState,
        index: usize,
        full: bool,
        backend: &dyn VcsBackend,
    ) -> Result<(), String> {
        let Some(view) = &state.evolution else {
            return Ok(());
        };
        if view.selected == index && view.full == full {
            return Ok(());
        }
        let mut next = Self::review(state, &view.entries[index], full, backend)?;
        next.focused_panel = state.focused_panel;
        next.show_sidebar = state.show_sidebar;
        let mut view = state.evolution.take().unwrap();
        view.selected = index;
        view.full = full;
        next.evolution = Some(view);
        *state = next;
        Ok(())
    }

    /// Only the timeline owns version keys. In the patch, let the ordinary
    /// review bindings handle scrolling, search, sidebar and file navigation.
    pub fn handle_key(
        state: &mut AppState,
        key: KeyEvent,
        backend: &dyn VcsBackend,
    ) -> Result<bool, String> {
        let Some(view) = state.evolution.as_ref() else {
            return Ok(false);
        };
        if key.code == KeyCode::Char('p') && key.modifiers.is_empty() {
            Self::select(state, view.selected, !view.full, backend)?;
            return Ok(true);
        }
        if state.focused_panel != FocusedPanel::Evolog {
            if key.code == KeyCode::Char('E')
                || (key.code == KeyCode::Esc
                    && !state.selection.is_active()
                    && !state.search_state.has_query())
            {
                state.focused_panel = FocusedPanel::Evolog;
                state.show_sidebar = true;
                state.pending_key = PendingKey::None;
                return Ok(true);
            }
            return Ok(false);
        }
        let last = view.entries.len() - 1;
        let mut pending = PendingKey::None;
        let index = match key.code {
            KeyCode::Char('h' | 'j') | KeyCode::Left | KeyCode::Down => {
                (view.selected + 1).min(last)
            }
            KeyCode::Char('l' | 'k') | KeyCode::Right | KeyCode::Up => {
                view.selected.saturating_sub(1)
            }
            KeyCode::Char('g') if state.pending_key == PendingKey::G => 0,
            KeyCode::Char('g') => {
                pending = PendingKey::G;
                last
            }
            KeyCode::Char('G') => last,
            KeyCode::Enter => {
                state.focused_panel = FocusedPanel::DiffView;
                return Ok(true);
            }
            _ => return Ok(false),
        };
        Self::select(state, index, view.full, backend)?;
        // Selecting a version creates a fresh review, so retain the first g afterwards.
        state.pending_key = pending;
        Ok(true)
    }

    pub fn close(state: &mut AppState) -> bool {
        let view = state.evolution.take().unwrap();
        *state = view.original;
        view.refresh_pending
    }

    pub fn empty_message(&self) -> &'static str {
        if self.full {
            "No file changes in this version."
        } else {
            "No changes in this step. Press p to see the full change."
        }
    }

    pub fn render_header(&self, frame: &mut Frame, area: Rect, focus: FocusedPanel) {
        let t = &theme::get().ui;
        let item = &self.entries[self.selected];
        let count = self.entries.len();
        let (mode, toggle) = if self.full {
            ("Full change", "step")
        } else {
            ("Step patch", "full")
        };
        let base = Style::default().bg(t.bg).fg(t.text_primary);
        let line = Line::from(vec![
            Span::styled(
                format!(" Evolog {}/{} ", count - self.selected, count),
                base.fg(t.highlight).bg(t.footer_branch_bg).bold(),
            ),
            Span::styled(format!(" {mode} "), base.bold()),
            Span::styled(
                if focus == FocusedPanel::Evolog {
                    format!(" Enter diff  h/l  g oldest  gg newest  p {toggle}  Esc  ")
                } else {
                    format!(" E timeline  p {toggle}  Tab sidebar  ")
                },
                base.fg(t.text_secondary),
            ),
            Span::styled(
                format!(
                    "{:.8}  {}  {}",
                    item.commit_id, item.timestamp, item.summary
                ),
                base.fg(t.text_muted),
            ),
        ]);
        frame.render_widget(Paragraph::new(line).style(base), area);
    }

    fn visible(&self, area: Rect) -> std::ops::Range<usize> {
        let rows = area.height.saturating_sub(2) as usize;
        let first = self
            .selected
            .saturating_sub(rows / 2)
            .min(self.entries.len().saturating_sub(rows));
        first..(first + rows).min(self.entries.len())
    }

    pub fn mouse_target(&self, area: Rect, mouse: MouseEvent) -> Option<(usize, bool)> {
        let index = match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if mouse.row > area.y => self
                .visible(area)
                .nth(usize::from(mouse.row - area.y - 1))?,
            MouseEventKind::ScrollDown => (self.selected + 1).min(self.entries.len() - 1),
            MouseEventKind::ScrollUp => self.selected.saturating_sub(1),
            _ => return None,
        };
        Some((index, self.full))
    }

    pub fn render_sidebar(&self, frame: &mut Frame, area: Rect, focus: FocusedPanel) {
        if area.is_empty() {
            return;
        }
        let t = &theme::get().ui;
        let block = Block::default()
            .title(" Evolog [E] ")
            .borders(Borders::TOP | Borders::BOTTOM | Borders::LEFT)
            .border_style(Style::default().fg(if focus == FocusedPanel::Evolog {
                t.border_focused
            } else {
                t.border_unfocused
            }));
        let mut lines = Vec::new();
        for i in self.visible(area) {
            let item = &self.entries[i];
            let active = i == self.selected;
            let marker = if active { "›" } else { " " };
            let style = if active && focus != FocusedPanel::Evolog {
                Style::default().fg(t.highlight).bold()
            } else if active {
                Style::default()
                    .fg(t.selection_fg)
                    .bg(t.selection_bg)
                    .bold()
            } else {
                Style::default().fg(t.text_secondary)
            };
            let time = item.timestamp.split_once(' ').map_or("", |(_, time)| time);
            let action = match item.operation.as_str() {
                "snapshot working copy" => "snapshot",
                op if op.starts_with("describe commit ") => "describe",
                op => op,
            };
            lines.push(Line::styled(
                format!("{marker} {:.7}  {time}  {action}", item.commit_id),
                style,
            ));
        }
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .style(Style::default().bg(t.bg)),
            area,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::diff::render::render_empty_state;
    use crate::vcs::JjBackend;
    use crossterm::event::KeyModifiers;
    use ratatui::backend::TestBackend;
    use std::{fs, process::Command};

    #[test]
    fn evolution_uses_normal_hunks_and_restores_stacked_review() {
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
                .current_dir(dir.path())
                .args(args)
                .env("JJ_USER", "lens test")
                .env("JJ_EMAIL", "lens@test")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        jj(&["--config", "git.colocate=false", "git", "init"]);
        let path = dir.path().join("file.rs");
        fs::write(&path, "fn base() {}\n").unwrap();
        jj(&["commit", "-m", "base"]);
        fs::write(&path, "fn first() {}\n").unwrap();
        jj(&["describe", "-m", "first"]);
        fs::write(&path, "fn second() {}\n").unwrap();
        jj(&["status"]);
        jj(&["new"]);
        let backend = JjBackend::new(dir.path()).unwrap();
        let mut state = AppState::new(vec![], None);
        state.init_stacked_mode(backend.get_commits_for_revset("@-").unwrap());
        state.scroll = 17;
        let original = state.current_commit().unwrap().commit_id.clone();
        Evolution::open(&mut state, &backend).unwrap();
        assert_eq!(state.file_diffs[0].old_content, "fn first() {}\n");
        assert_eq!(state.file_diffs[0].new_content, "fn second() {}\n");
        assert_eq!(state.get_hunks().len(), 1);
        let press = |state: &mut AppState, code| {
            Evolution::handle_key(state, KeyEvent::new(code, KeyModifiers::NONE), &backend).unwrap()
        };
        assert!(state.focused_panel == FocusedPanel::Evolog);
        assert!(!press(&mut state, KeyCode::Tab));
        assert!(!Evolution::handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL),
            &backend
        )
        .unwrap());
        assert!(press(&mut state, KeyCode::Enter));
        assert!(state.focused_panel == FocusedPanel::DiffView);
        for code in [
            KeyCode::Char('h'),
            KeyCode::Char('l'),
            KeyCode::Char('g'),
            KeyCode::Tab,
        ] {
            assert!(!press(&mut state, code));
        }
        state.show_sidebar = false;
        assert!(press(&mut state, KeyCode::Char('p')));
        assert_eq!(state.file_diffs[0].old_content, "fn base() {}\n");
        assert!(!state.show_sidebar && state.focused_panel == FocusedPanel::DiffView);
        assert!(press(&mut state, KeyCode::Char('p')));
        assert_eq!(state.file_diffs[0].old_content, "fn first() {}\n");
        state.scroll = 4;
        assert!(press(&mut state, KeyCode::Char('E')));
        assert!(state.show_sidebar && state.focused_panel == FocusedPanel::Evolog);
        assert_eq!(state.scroll, 4);
        assert!(press(&mut state, KeyCode::Enter));
        assert!(press(&mut state, KeyCode::Esc));
        assert!(!press(&mut state, KeyCode::Esc));
        let navigate = |state: &mut AppState, code| assert!(press(state, code));
        let view = state.evolution.as_ref().unwrap();
        let panel = Rect::new(0, 12, 35, 6);
        let mut click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: 14,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(view.mouse_target(panel, click), Some((1, false)));
        click.row = panel.bottom() - 1;
        assert_eq!(view.mouse_target(panel, click), None);
        navigate(&mut state, KeyCode::Char('h'));
        assert_eq!(state.file_diffs[0].filename, "JJ-COMMIT-DESCRIPTION");
        navigate(&mut state, KeyCode::Char('p'));
        assert_eq!(state.file_diffs[0].old_content, "fn base() {}\n");
        assert_eq!(state.file_diffs[0].new_content, "fn first() {}\n");
        navigate(&mut state, KeyCode::Char('l'));
        assert_eq!(state.file_diffs[0].new_content, "fn second() {}\n");
        navigate(&mut state, KeyCode::Char('g'));
        assert!(state.file_diffs.is_empty());
        for (w, h) in [(1, 1), (60, 10), (120, 28)] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| render_empty_state(f, false, &state)).unwrap();
            if w == 120 {
                let text: String = term
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|c| c.symbol())
                    .collect();
                assert!(text.contains("Evolog [E]"));
                assert!(text.contains("No file changes"));
            }
        }
        navigate(&mut state, KeyCode::Char('g'));
        assert_eq!(state.file_diffs[0].new_content, "fn second() {}\n");
        assert!(!Evolution::close(&mut state));
        assert!(state.evolution.is_none());
        assert_eq!(state.scroll, 17);
        assert_eq!(state.current_commit().unwrap().commit_id, original);
    }
}
