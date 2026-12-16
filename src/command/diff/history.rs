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

use super::theme;
use ratatui::prelude::*;

pub fn split_sidebar(area: Rect, evolog_visible: bool) -> (Rect, Rect) {
    let height = if evolog_visible && area.height >= 12 {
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
pub fn render_junctions(frame: &mut Frame, width: u16, has_header: bool, visible: bool) {
    let area = frame.area();
    let content = Rect::new(
        area.x,
        area.y + u16::from(has_header),
        width,
        area.height.saturating_sub(1 + u16::from(has_header)),
    );
    if width == 0 || content.height == 0 {
        return;
    }
    let (files, evolog) = split_sidebar(content, visible);
    let mut junctions = vec![(content.y, '┬'), (content.bottom() - 1, '┴')];
    if evolog.height > 0 {
        junctions.extend([(files.bottom() - 1, '┤'), (evolog.y, '┤')]);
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn layout_preserves_files_and_has_disjoint_mouse_regions() {
        for height in 0..80 {
            let area = Rect::new(0, 1, 30, height);
            for visible in [false, true] {
                let (files, evolog) = split_sidebar(area, visible);
                assert_eq!(files.height + evolog.height, height);
                assert_eq!(files.bottom(), evolog.y);
                assert_eq!(evolog.bottom(), area.bottom());
                if height < 12 || !visible {
                    assert_eq!(evolog.height, 0);
                } else {
                    assert!(files.height >= 6);
                    assert!(evolog.height >= 6);
                }
                for y in evolog.y..evolog.bottom() {
                    assert!(!files.contains(Position::new(2, y)));
                }
            }
        }
    }
}
