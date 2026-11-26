//! Lane layout of the log graph. Each commit is drawn on a lane; lanes are assigned from the
//! parent hashes, first parent keeping the lane. A lane is two cells wide: the lane cell, then
//! the gap to the next lane, which holds `─` where a branch or merge runs across.

use crate::repo::Commit;

/// One drawn row of the graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphRow {
    /// Cells of the row, e.g. `│ * ╮`. Trailing spaces are removed.
    pub cells: String,
}

/// Lanes still waiting for a commit: the hash each lane will draw next.
type Lanes = Vec<Option<String>>;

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
    let mut lanes: Lanes = Vec::new();
    let mut rows = Vec::with_capacity(commits.len());
    for commit in commits {
        let waiting: Vec<usize> = lanes
            .iter()
            .enumerate()
            .filter(|(_, lane)| lane.as_deref() == Some(commit.hash.as_str()))
            .map(|(index, _)| index)
            .collect();
        let col = match waiting.first() {
            Some(&index) => index,
            None => free_lane(&mut lanes),
        };
        // Other lanes that were waiting for this commit end here, joining `col`.
        let mut links: Vec<usize> = waiting.iter().skip(1).copied().collect();
        for &index in &links {
            lanes[index] = None;
        }
        let width_before = lanes.len();
        let mut opened: Vec<usize> = Vec::new();
        match commit.parents.split_first() {
            None => lanes[col] = None,
            Some((first, rest)) => {
                match lanes
                    .iter()
                    .position(|l| l.as_deref() == Some(first.as_str()))
                {
                    Some(other) if other != col => {
                        lanes[col] = None;
                        links.push(other);
                    }
                    _ => lanes[col] = Some(first.clone()),
                }
                for parent in rest {
                    match lanes
                        .iter()
                        .position(|l| l.as_deref() == Some(parent.as_str()))
                    {
                        Some(other) => links.push(other),
                        None => {
                            let index = free_lane(&mut lanes);
                            lanes[index] = Some(parent.clone());
                            opened.push(index);
                        }
                    }
                }
            }
        }
        let width = width_before.max(lanes.len()).max(col + 1);
        rows.push(GraphRow {
            cells: draw_row(&lanes, width, col, &links, &opened),
        });
        while lanes.last() == Some(&None) {
            lanes.pop();
        }
    }
    rows
}

/// Draws one row: the commit at `col`, joined lanes in `links` and new lanes in `opened`.
fn draw_row(lanes: &Lanes, width: usize, col: usize, links: &[usize], opened: &[usize]) -> String {
    let active = |k: usize| lanes.get(k).is_some_and(Option::is_some);
    let mut cells = vec![' '; 2 * width - 1];
    for k in 0..width {
        cells[2 * k] = if k == col {
            '*'
        } else if opened.contains(&k) {
            if k > col {
                '╮'
            } else {
                '╭'
            }
        } else if links.contains(&k) {
            match (active(k), k > col) {
                (true, true) => '┤',
                (true, false) => '├',
                (false, true) => '╯',
                (false, false) => '╰',
            }
        } else if active(k) {
            '│'
        } else {
            ' '
        };
    }
    for &k in links.iter().chain(opened) {
        let (lo, hi) = (col.min(k), col.max(k));
        for gap in lo..hi {
            cells[2 * gap + 1] = '─';
        }
    }
    let text: String = cells.into_iter().collect();
    text.trim_end().to_string()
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
