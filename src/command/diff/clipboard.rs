use similar::{ChangeTag, TextDiff};

use super::types::{DiffLine, FileDiff};

/// Copy source text, not the tab-expanded and whitespace-trimmed display rows.
pub fn hunk_reference(file: &FileDiff, row: Option<&DiffLine>) -> String {
    let Some(row) = row else {
        return file.filename.clone();
    };
    let old_line = row.old_line.as_ref().map(|(n, _)| *n);
    let new_line = row.new_line.as_ref().map(|(n, _)| *n);
    let Some(line) = new_line.or(old_line) else {
        return file.filename.clone();
    };
    let reference = format!("{}:{line}", file.filename);
    if file.is_binary {
        return file.filename.clone();
    }

    let diff = TextDiff::from_lines(&file.old_content, &file.new_content);
    for hunk in diff.unified_diff().context_radius(3).iter_hunks() {
        let contains_row = hunk.iter_changes().any(|change| {
            change.tag() != ChangeTag::Equal
                && (new_line.is_some_and(|n| change.new_index() == Some(n - 1))
                    || old_line.is_some_and(|n| change.old_index() == Some(n - 1)))
        });
        if contains_row {
            return format!("{reference}\n\n{hunk}");
        }
    }
    reference
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::diff::diff_algo::{compute_side_by_side, find_hunk_starts};
    use crate::command::diff::types::FileStatus;

    fn copy(old: &str, new: &str, hunk: usize) -> String {
        let file = FileDiff {
            filename: "src/example.rs".into(),
            old_content: old.into(),
            new_content: new.into(),
            status: FileStatus::Modified,
            is_binary: false,
        };
        let rows = compute_side_by_side(old, new, 4);
        let hunks = find_hunk_starts(&rows);
        hunk_reference(&file, hunks.get(hunk).and_then(|&i| rows.get(i)))
    }

    #[test]
    fn copies_location_and_unified_hunk_preserving_whitespace() {
        assert_eq!(
            copy("context\n\told  \nend\n", "context\n\tnew  \nend\n", 0),
            "src/example.rs:2\n\n@@ -1,3 +1,3 @@\n context\n-\told  \n+\tnew  \n end\n"
        );
    }

    #[test]
    fn copies_only_the_focused_hunk() {
        let context = "a\nb\nc\nd\ne\nf\ng\nh\n";
        let text = copy(
            &format!("old first\n{context}old last\n"),
            &format!("new first\n{context}new last\n"),
            1,
        );
        assert!(text.starts_with("src/example.rs:10\n"));
        assert!(text.contains("-old last\n+new last\n"));
        assert!(!text.contains("first"));
    }

    #[test]
    fn supports_added_deleted_and_missing_newline_files() {
        assert_eq!(
            copy("", "added\n", 0),
            "src/example.rs:1\n\n@@ -0,0 +1 @@\n+added\n"
        );
        assert_eq!(
            copy("deleted\n", "", 0),
            "src/example.rs:1\n\n@@ -1 +0,0 @@\n-deleted\n"
        );
        assert!(copy("old", "new", 0).contains("\\ No newline at end of file"));
    }

    #[test]
    fn no_hunk_copies_filename() {
        assert_eq!(copy("same\n", "same\n", 0), "src/example.rs");
    }
}
