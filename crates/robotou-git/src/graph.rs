//! Lane layout of the log graph. Each commit is drawn on a lane; lanes are assigned from the
//! parent hashes, first parent keeping the lane. A lane is two cells wide: the lane cell, then
//! the gap to the next lane, which holds `─` where a branch or merge runs across.

use std::collections::HashMap;

use ratatui::style::Color;

use crate::repo::Commit;

/// Colours used by named branches and anonymous topology lanes. Indexed colours keep the graph
/// consistent in terminals while the GUI receives the same semantic colour.
const LANE_COLOURS: [Color; 8] = [
    Color::Indexed(75),
    Color::Indexed(80),
    Color::Indexed(176),
    Color::Indexed(114),
    Color::Indexed(179),
    Color::Indexed(203),
    Color::Indexed(141),
    Color::Indexed(109),
];

/// A stable colour for a branch name, shared by history labels and the status bar.
pub fn branch_color(name: &str) -> Color {
    // FNV-1a is deliberately local rather than DefaultHasher, whose result is not a UI contract.
    let hash = name.as_bytes().iter().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
    });
    LANE_COLOURS[hash as usize % LANE_COLOURS.len()]
}

/// One drawn row of the graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphRow {
    /// Cells of the row, e.g. `│ * ╮`. Trailing spaces are removed.
    pub cells: String,
    /// Foreground colour for each character in `cells`, including spaces.
    pub colors: Vec<Color>,
    pub node: robotou_core::graphics::CommitNode,
}

#[derive(Debug, Clone)]
struct Lane {
    hash: String,
    color: Color,
}

/// Lanes still waiting for a commit: the hash and colour each lane will draw next.
type Lanes = Vec<Option<Lane>>;

/// Index of the first free lane, opening a new one when all are taken.
fn free_lane(lanes: &mut Lanes) -> usize {
    match lanes.iter().position(Option::is_none) {
        Some(index) => index,
        None => {
            lanes.push(None);
            lanes.len() - 1
        }
    }
}

/// Lays out `commits` (newest first, as `git log` prints them) into one row each.
pub fn layout_graph(commits: &[Commit]) -> Vec<GraphRow> {
    let named_colors: HashMap<&str, Color> = commits
        .iter()
        .filter_map(|commit| {
            branch_name(commit).map(|name| (commit.hash.as_str(), branch_color(name)))
        })
        .collect();
    let mut lanes: Lanes = Vec::new();
    let mut rows = Vec::with_capacity(commits.len());
    for commit in commits {
        let waiting: Vec<usize> = lanes
            .iter()
            .enumerate()
            .filter(|(_, lane)| {
                lane.as_ref()
                    .is_some_and(|lane| lane.hash.as_str() == commit.hash.as_str())
            })
            .map(|(index, _)| index)
            .collect();
        let col = match waiting.first() {
            Some(&index) => index,
            None => free_lane(&mut lanes),
        };
        let inherited = lanes
            .get(col)
            .and_then(Option::as_ref)
            .map(|lane| lane.color);
        let node_color = named_colors
            .get(commit.hash.as_str())
            .copied()
            .map(|color| distinct_color(&lanes, col, color, inherited))
            .or(inherited)
            .unwrap_or_else(|| free_color(&lanes));

        // Other lanes that were waiting for this commit end here, joining `col`.
        let mut links: Vec<(usize, Color)> = waiting
            .iter()
            .skip(1)
            .filter_map(|&index| lanes[index].as_ref().map(|lane| (index, lane.color)))
            .collect();
        for &(index, _) in &links {
            lanes[index] = None;
        }
        let width_before = lanes.len();
        let mut opened: Vec<(usize, Color)> = Vec::new();
        match commit.parents.split_first() {
            None => lanes[col] = None,
            Some((first, rest)) => {
                match lanes.iter().position(|lane| {
                    lane.as_ref()
                        .is_some_and(|lane| lane.hash.as_str() == first.as_str())
                }) {
                    Some(other) if other != col => {
                        lanes[col] = None;
                        let color = lanes[other]
                            .as_ref()
                            .map(|lane| lane.color)
                            .unwrap_or(node_color);
                        links.push((other, color));
                    }
                    _ => {
                        lanes[col] = Some(Lane {
                            hash: first.clone(),
                            color: node_color,
                        });
                    }
                }
                for parent in rest {
                    match lanes.iter().position(|lane| {
                        lane.as_ref()
                            .is_some_and(|lane| lane.hash.as_str() == parent.as_str())
                    }) {
                        Some(other) => {
                            let color = lanes[other]
                                .as_ref()
                                .map(|lane| lane.color)
                                .unwrap_or(node_color);
                            links.push((other, color));
                        }
                        None => {
                            let color = named_colors
                                .get(parent.as_str())
                                .copied()
                                .map(|color| distinct_color(&lanes, lanes.len(), color, None))
                                .unwrap_or_else(|| free_color(&lanes));
                            let index = free_lane(&mut lanes);
                            lanes[index] = Some(Lane {
                                hash: parent.clone(),
                                color,
                            });
                            opened.push((index, color));
                        }
                    }
                }
            }
        }
        let width = width_before.max(lanes.len()).max(col + 1);
        let mut row = draw_row(&lanes, width, col, node_color, &links, &opened);
        row.node.above = !waiting.is_empty();
        row.node.head = commit.refs.iter().any(|name| name == "HEAD");
        rows.push(row);
        while lanes.last().is_some_and(Option::is_none) {
            lanes.pop();
        }
    }
    rows
}

fn branch_name(commit: &Commit) -> Option<&str> {
    commit
        .refs
        .iter()
        .map(String::as_str)
        .find(|name| *name != "HEAD" && !name.starts_with("tag: "))
}

fn free_color(lanes: &Lanes) -> Color {
    LANE_COLOURS
        .iter()
        .copied()
        .find(|color| !lanes.iter().flatten().any(|lane| lane.color == *color))
        .unwrap_or(LANE_COLOURS[0])
}

// Two different names can hash to the same swatch. Keep an already
// differentiated incoming line when its named commit comes into view.
fn distinct_color(lanes: &Lanes, col: usize, preferred: Color, incoming: Option<Color>) -> Color {
    let available = |candidate: &Color| {
        !lanes.iter().enumerate().any(|(index, lane)| {
            index != col && lane.as_ref().is_some_and(|lane| lane.color == *candidate)
        })
    };
    std::iter::once(preferred)
        .chain(incoming)
        .chain(LANE_COLOURS)
        .find(available)
        .unwrap_or(preferred)
}

/// Draws one row: the commit at `col`, joined lanes in `links` and new lanes in `opened`.
fn draw_row(
    lanes: &Lanes,
    width: usize,
    col: usize,
    node_color: Color,
    links: &[(usize, Color)],
    opened: &[(usize, Color)],
) -> GraphRow {
    let active = |k: usize| lanes.get(k).is_some_and(Option::is_some);
    let color_at = |k: usize| {
        lanes
            .get(k)
            .and_then(Option::as_ref)
            .map(|lane| lane.color)
            .unwrap_or(node_color)
    };
    let mut cells = vec![' '; 2 * width - 1];
    let mut colors = vec![node_color; cells.len()];
    for k in 0..width {
        let link = links.iter().find(|(index, _)| *index == k);
        let opened_lane = opened.iter().find(|(index, _)| *index == k);
        let (glyph, color) = if k == col {
            ('*', node_color)
        } else if let Some((_, color)) = opened_lane {
            (if k > col { '╮' } else { '╭' }, *color)
        } else if let Some((_, color)) = link {
            (
                match (active(k), k > col) {
                    (true, true) => '┤',
                    (true, false) => '├',
                    (false, true) => '╯',
                    (false, false) => '╰',
                },
                *color,
            )
        } else if active(k) {
            ('│', color_at(k))
        } else {
            (' ', node_color)
        };
        cells[2 * k] = glyph;
        colors[2 * k] = color;
    }
    for &(k, color) in links.iter().chain(opened) {
        let (lo, hi) = (col.min(k), col.max(k));
        for gap in lo..hi {
            cells[2 * gap + 1] = '─';
            colors[2 * gap + 1] = color;
        }
    }
    let len = cells
        .iter()
        .rposition(|glyph| *glyph != ' ')
        .map_or(0, |index| index + 1);
    cells.truncate(len);
    colors.truncate(len);
    GraphRow {
        node: robotou_core::graphics::CommitNode {
            below: active(col),
            left: col > 0 && cells[2 * col - 1] == '─',
            right: cells.get(2 * col + 1) == Some(&'─'),
            ..Default::default()
        },
        cells: cells.into_iter().collect(),
        colors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(hash: &str, parents: &[&str]) -> Commit {
        Commit {
            hash: hash.to_string(),
            parents: parents.iter().map(|p| p.to_string()).collect(),
            refs: Vec::new(),
            author: String::new(),
            time: 0,
            subject: String::new(),
        }
    }

    fn cells(commits: &[Commit]) -> Vec<String> {
        layout_graph(commits).into_iter().map(|r| r.cells).collect()
    }

    #[test]
    fn linear_history_stays_on_one_lane() {
        let history = [commit("c", &["b"]), commit("b", &["a"]), commit("a", &[])];
        assert_eq!(cells(&history), vec!["*", "*", "*"]);
    }

    #[test]
    fn branch_and_merge_open_and_close_lanes() {
        // M merges A and B; both descend from R.
        let history = [
            commit("m", &["a", "b"]),
            commit("a", &["r"]),
            commit("b", &["r"]),
            commit("r", &[]),
        ];
        assert_eq!(cells(&history), vec!["*─╮", "* │", "├─*", "*"]);
    }

    #[test]
    fn two_independent_branches_get_two_lanes() {
        let history = [
            commit("x1", &["x0"]),
            commit("y1", &["y0"]),
            commit("x0", &[]),
            commit("y0", &[]),
        ];
        assert_eq!(cells(&history), vec!["*", "│ *", "* │", "  *"]);
    }

    #[test]
    fn a_lane_that_joins_a_lane_further_right() {
        // M merges A and R. A's lane ends on A and joins the lane that waits for R.
        let history = [
            commit("m", &["a", "r"]),
            commit("a", &["r"]),
            commit("r", &[]),
        ];
        assert_eq!(cells(&history), vec!["*─╮", "*─┤", "  *"]);
    }

    #[test]
    fn empty_history_has_no_rows() {
        assert!(layout_graph(&[]).is_empty());
    }
}

#[cfg(test)]
mod color_tests {
    use super::*;

    fn commit(hash: &str, parents: &[&str], refs: &[&str]) -> Commit {
        Commit {
            hash: hash.to_string(),
            parents: parents.iter().map(|value| value.to_string()).collect(),
            refs: refs.iter().map(|value| value.to_string()).collect(),
            author: String::new(),
            time: 0,
            subject: String::new(),
        }
    }

    #[test]
    fn same_swatch_merge_has_distinct_lanes_and_no_dangling_edges() {
        assert_eq!(branch_color("main"), branch_color("fix/pty"));
        let rows = layout_graph(&[
            commit("m", &["a", "b"], &["HEAD", "main"]),
            commit("a", &["r"], &[]),
            commit("b", &["r"], &["fix/pty"]),
            commit("r", &[], &[]),
        ]);
        assert_ne!(rows[0].colors[0], rows[0].colors[2]);
        assert_eq!(rows[0].colors[2], rows[2].colors[2]);
        let tip = rows[0].node;
        assert!(tip.head && tip.right && tip.below && !tip.above);
        let side = rows[2].node;
        assert!(side.above && side.left && !side.below);
        assert!(rows[3].node.above && !rows[3].node.below);
    }

    #[test]
    fn branch_color_is_stable_and_head_is_not_treated_as_a_branch() {
        assert_eq!(branch_color("feature"), branch_color("feature"));
        assert_ne!(branch_color("feature"), branch_color("main"));
        assert_eq!(
            branch_name(&commit("a", &[], &["HEAD", "tag: v1", "main"])),
            Some("main")
        );
    }

    #[test]
    fn named_branch_colors_are_captured_by_their_graph_lanes() {
        let main = branch_color("main");
        let feature = branch_color("feature");
        let rows = layout_graph(&[
            commit("m", &["a", "b"], &["HEAD"]),
            commit("a", &["r"], &["main"]),
            commit("b", &["r"], &["feature"]),
            commit("r", &[], &[]),
        ]);

        assert_eq!(rows[0].cells, "*─╮");
        assert_eq!(rows[0].colors[1..], [feature, feature]);
        assert_eq!(rows[1].cells, "* │");
        assert_eq!(rows[1].colors[0], main);
        assert_eq!(rows[1].colors[2], feature);
        assert_eq!(rows[2].cells, "├─*");
        assert_eq!(rows[2].colors[0..2], [main, main]);
        assert_eq!(rows[2].colors[2], feature);
    }
}
