use super::{
    state::AppState,
    types::{FocusedPanel, SidebarItem},
};
use crate::vcs::VcsBackend;
use std::process::Command;

/// Diff rows can contain gaps on the new side. At a deletion, open the
/// following surviving line, or the last line for a deletion at EOF.
fn edit_line(state: &mut AppState) -> Option<usize> {
    state.ensure_cache();
    let row = if state.selection.is_active() {
        state.selection.head.line
    } else if let Some(m) = state
        .search_state
        .current_match_index()
        .and_then(|i| state.search_state.matches.get(i))
    {
        m.line_index
    } else {
        *state.hunks_ref().get(state.focused_hunk?)?
    };
    let rows = state.side_by_side_ref();
    let row = row.min(rows.len());
    rows[row..]
        .iter()
        .chain(rows[..row].iter().rev())
        .find_map(|line| line.new_line.as_ref().map(|(n, _)| *n))
}

pub(super) fn command(
    state: &mut AppState,
    backend: &dyn VcsBackend,
    change: bool,
) -> Result<Command, String> {
    if state.focused_panel == FocusedPanel::Sidebar {
        let Some(SidebarItem::File { file_index, .. }) =
            state.sidebar_item_at_visible(state.sidebar_selected)
        else {
            return Err("Select a file to edit.".into());
        };
        if *file_index != state.current_file {
            state.select_file(*file_index);
            state.update_search_matches();
        }
    }
    let line = edit_line(state);
    let filename = &state.file_diffs[state.current_file].filename;
    let raw = std::env::var("EDITOR").unwrap_or_else(|_| "vim".to_owned());
    let mut editor = shlex::split(&raw)
        .filter(|args| !args.is_empty())
        .ok_or("Invalid $EDITOR command")?;
    if let Some(line) = line {
        editor.push(format!("+{line}"));
    }
    if change {
        let target = match state.current_commit() {
            Some(commit) => &commit.commit_id,
            None if state.diff_reference.is_none() => "@",
            None => return Err("Select a single jj change with b before editing it.".into()),
        };
        return backend
            .change_editor(target, filename, &editor)
            .map_err(|e| e.to_string());
    }
    let mut command = Command::new(&editor[0]);
    command
        .args(&editor[1..])
        .arg(backend.working_root().join(filename));
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::diff::{loader::file_diff, types::DiffPanelFocus};

    #[test]
    fn selected_line_overrides_the_start_of_the_hunk() {
        let diff = file_diff("f".into(), "same\na\nb\n".into(), "same\nc\nd\n".into());
        let mut state = AppState::new(vec![diff], None);
        assert_eq!(edit_line(&mut state), Some(2));
        state
            .start_hunk_line_selection(0, DiffPanelFocus::New)
            .unwrap();
        state.move_hunk_line_selection(1).unwrap();
        assert_eq!(edit_line(&mut state), Some(3));
    }

    #[test]
    fn deleted_rows_map_to_surviving_lines() {
        let diff = file_diff(
            "f".into(),
            "one\nremoved\ntwo\nremoved\n".into(),
            "one\ntwo\n".into(),
        );
        let mut state = AppState::new(vec![diff], None);
        assert_eq!(edit_line(&mut state), Some(2));
        state.focused_hunk = Some(1);
        assert_eq!(edit_line(&mut state), Some(2));
    }
}
