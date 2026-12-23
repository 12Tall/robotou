//! The changes list as rows: two sections (Staged and Changes), each either a folder tree with
//! single-child folder chains joined (`crates/robotou-core/src/`) or a flat list. Folded folders
//! hide their rows. Nothing here draws; the pane turns the rows into lines.

use std::collections::{BTreeMap, HashSet};

use crate::repo::Change;

/// Which list an entry belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Section {
    /// Changes in the index.
    Staged,
    /// Changes in the working tree, and untracked files.
    Changes,
}

impl Section {
    /// Lower-case name used in row keys.
    pub fn name(self) -> &'static str {
        match self {
            Section::Staged => "staged",
            Section::Changes => "changes",
        }
    }

    /// Heading shown above the section.
    pub fn title(self) -> &'static str {
        match self {
            Section::Staged => "Staged",
            Section::Changes => "Changes",
        }
    }
}

/// One file of a section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Path relative to the repository root, `/`-separated.
    pub path: String,
    /// Status letter of this section.
    pub letter: char,
}

/// The entries of one section, sorted by path.
pub fn entries(changes: &[Change], section: Section) -> Vec<Entry> {
    let mut out: Vec<Entry> = changes
        .iter()
        .filter_map(|change| {
            let letter = match section {
                Section::Staged => change.staged,
                Section::Changes => change.unstaged,
            }?;
            Some(Entry {
                path: change.path.to_string_lossy().replace('\\', "/"),
                letter,
            })
        })
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// The entries of `list` inside the folder `folder` (all of them when `folder` is empty).
pub fn entries_under(list: &[Entry], folder: &str) -> Vec<Entry> {
    let prefix = format!("{folder}/");
    list.iter()
        .filter(|e| folder.is_empty() || e.path.starts_with(&prefix))
        .cloned()
        .collect()
}

/// What a row is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowKind {
    /// A section heading.
    Header,
    /// A folder; `collapsed` hides the rows below it.
    Folder {
        /// Whether the folder is folded.
        collapsed: bool,
    },
    /// A file.
    File,
}

/// One visible line of the changes list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// Heading, folder or file.
    pub kind: RowKind,
    /// The section the row belongs to.
    pub section: Section,
    /// Folder or file path (`/`-separated); empty for a heading.
    pub path: String,
    /// Text shown after the indent and marker.
    pub label: String,
    /// Status letter for files, `' '` otherwise.
    pub letter: char,
    /// Nesting level; 0 at the top.
    pub depth: usize,
    /// Number of entries in the section, for headings.
    pub count: usize,
    /// Identity of the row across rebuilds, e.g. `D:staged:src/ui`.
    pub key: String,
}

impl Row {
    /// Section labels are parents even though they share the root indentation.
    pub(crate) fn level(&self) -> usize {
        self.depth + usize::from(self.kind != RowKind::Header)
    }
}

/// Key of a folder row; also the form stored for folded folders.
pub fn folder_key(section: Section, path: &str) -> String {
    format!("D:{}:{path}", section.name())
}

#[derive(Default)]
struct Dir {
    /// Full path of the directory; empty for the root.
    path: String,
    dirs: BTreeMap<String, Dir>,
    files: Vec<Entry>,
}

impl Dir {
    fn build(entries: &[Entry]) -> Dir {
        let mut root = Dir::default();
        for entry in entries {
            let parts: Vec<&str> = entry.path.split('/').collect();
            let mut dir = &mut root;
            let mut prefix = String::new();
            for part in &parts[..parts.len() - 1] {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(part);
                dir = dir.dirs.entry((*part).to_string()).or_insert_with(|| Dir {
                    path: prefix.clone(),
                    ..Dir::default()
                });
            }
            dir.files.push(entry.clone());
        }
        root
    }
}

/// Rows for one section as a tree: folders first, then files, at each level.
fn push_tree(
    dir: &Dir,
    section: Section,
    depth: usize,
    collapsed: &HashSet<String>,
    rows: &mut Vec<Row>,
) {
    for (name, child) in &dir.dirs {
        // A folder whose only content is one folder is joined with it: `robotou-core/src`.
        let mut label = name.clone();
        let mut node = child;
        while node.files.is_empty() && node.dirs.len() == 1 {
            let (next_name, next) = node.dirs.iter().next().expect("one child");
            label.push('/');
            label.push_str(next_name);
            node = next;
        }
        let key = folder_key(section, &node.path);
        let folded = collapsed.contains(&key);
        rows.push(Row {
            kind: RowKind::Folder { collapsed: folded },
            section,
            path: node.path.clone(),
            label,
            letter: ' ',
            depth,
            count: 0,
            key,
        });
        if !folded {
            push_tree(node, section, depth + 1, collapsed, rows);
        }
    }
    for entry in &dir.files {
        let name = entry.path.rsplit('/').next().unwrap_or(&entry.path);
        rows.push(file_row(section, entry, name, depth));
    }
}

fn file_row(section: Section, entry: &Entry, label: &str, depth: usize) -> Row {
    Row {
        kind: RowKind::File,
        section,
        path: entry.path.clone(),
        label: label.to_string(),
        letter: entry.letter,
        depth,
        count: 0,
        key: format!("F:{}:{}", section.name(), entry.path),
    }
}

/// One list as a folder tree, without a heading (a commit's files, say).
pub fn tree_rows(list: &[Entry], section: Section, collapsed: &HashSet<String>) -> Vec<Row> {
    let mut rows = Vec::new();
    push_tree(&Dir::build(list), section, 0, collapsed, &mut rows);
    rows
}

/// The rows of both sections. `collapsed` holds folder keys (see [`folder_key`]).
pub fn build_rows(
    staged: &[Entry],
    unstaged: &[Entry],
    flat: bool,
    collapsed: &HashSet<String>,
) -> Vec<Row> {
    let mut rows = Vec::new();
    for (section, list) in [(Section::Staged, staged), (Section::Changes, unstaged)] {
        rows.push(Row {
            kind: RowKind::Header,
            section,
            path: String::new(),
            label: section.title().to_string(),
            letter: ' ',
            depth: 0,
            count: list.len(),
            key: format!("H:{}", section.name()),
        });
        if flat {
            rows.extend(list.iter().map(|e| file_row(section, e, &e.path, 0)));
        } else {
            push_tree(&Dir::build(list), section, 0, collapsed, &mut rows);
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn change(path: &str, staged: Option<char>, unstaged: Option<char>) -> Change {
        Change {
            path: PathBuf::from(path),
            staged,
            unstaged,
            orig_path: None,
        }
    }

    fn sample() -> Vec<Entry> {
        [
            ("README.md", 'M'),
            ("crates/robotou-core/src/pane.rs", 'M'),
            ("crates/robotou-core/src/theme.rs", 'A'),
            ("crates/robotou-files/src/lib.rs", '?'),
        ]
        .into_iter()
        .map(|(path, letter)| Entry {
            path: path.to_string(),
            letter,
        })
        .collect()
    }

    fn labels(rows: &[Row]) -> Vec<(usize, String)> {
        rows.iter().map(|r| (r.depth, r.label.clone())).collect()
    }

    #[test]
    fn entries_split_by_section_and_skip_clean_sides() {
        let changes = vec![
            change("a.rs", Some('M'), None),
            change("b.rs", None, Some('?')),
            change("c.rs", Some('A'), Some('M')),
        ];
        let staged = entries(&changes, Section::Staged);
        let unstaged = entries(&changes, Section::Changes);
        assert_eq!(
            staged
                .iter()
                .map(|e| (e.path.as_str(), e.letter))
                .collect::<Vec<_>>(),
            vec![("a.rs", 'M'), ("c.rs", 'A')]
        );
        assert_eq!(
            unstaged
                .iter()
                .map(|e| (e.path.as_str(), e.letter))
                .collect::<Vec<_>>(),
            vec![("b.rs", '?'), ("c.rs", 'M')]
        );
    }

    #[test]
    fn tree_joins_single_child_chains_and_puts_folders_first() {
        let rows = build_rows(&[], &sample(), false, &HashSet::new());
        let changes: Vec<Row> = rows
            .into_iter()
            .skip_while(|r| r.kind != RowKind::Header || r.section != Section::Changes)
            .collect();
        assert_eq!(
            labels(&changes),
            vec![
                (0, "Changes".to_string()),
                (0, "crates".to_string()),
                (1, "robotou-core/src".to_string()),
                (2, "pane.rs".to_string()),
                (2, "theme.rs".to_string()),
                (1, "robotou-files/src".to_string()),
                (2, "lib.rs".to_string()),
                (0, "README.md".to_string()),
            ]
        );
        assert_eq!(changes[2].path, "crates/robotou-core/src");
        assert_eq!(changes[3].path, "crates/robotou-core/src/pane.rs");
        assert_eq!(changes[3].letter, 'M');
    }

    #[test]
    fn folded_folder_hides_its_rows_and_keeps_its_key() {
        let mut collapsed = HashSet::new();
        collapsed.insert(folder_key(Section::Changes, "crates/robotou-core/src"));
        let rows = build_rows(&[], &sample(), false, &collapsed);
        let folder = rows
            .iter()
            .find(|r| r.label == "robotou-core/src")
            .expect("chain row");
        assert_eq!(folder.kind, RowKind::Folder { collapsed: true });
        assert!(!rows.iter().any(|r| r.label == "pane.rs"));
        assert!(rows.iter().any(|r| r.label == "lib.rs"), "siblings stay");
    }

    #[test]
    fn flat_mode_lists_full_paths_under_each_heading() {
        let rows = build_rows(&[], &sample(), true, &HashSet::new());
        let files: Vec<&str> = rows
            .iter()
            .filter(|r| r.kind == RowKind::File)
            .map(|r| r.label.as_str())
            .collect();
        assert_eq!(
            files,
            vec![
                "README.md",
                "crates/robotou-core/src/pane.rs",
                "crates/robotou-core/src/theme.rs",
                "crates/robotou-files/src/lib.rs",
            ]
        );
        assert!(rows.iter().all(|r| r.depth == 0));
    }

    #[test]
    fn headings_count_their_entries_even_when_empty() {
        let rows = build_rows(&[], &sample(), false, &HashSet::new());
        assert_eq!(rows[0].kind, RowKind::Header);
        assert_eq!(rows[0].label, "Staged");
        assert_eq!(rows[0].count, 0);
        assert_eq!(rows[1].label, "Changes");
        assert_eq!(rows[1].count, 4);
    }

    #[test]
    fn entries_under_a_folder_match_whole_segments() {
        let list = sample();
        let under = entries_under(&list, "crates/robotou-core");
        assert_eq!(under.len(), 2);
        assert!(entries_under(&list, "crates/robotou").is_empty());
        assert_eq!(entries_under(&list, "").len(), 4);
    }
}
