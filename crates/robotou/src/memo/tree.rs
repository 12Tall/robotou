//! A view of the existing folders and notes. Folder rows never become note IDs.
use super::*;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Node {
    Folder(i64),
    Memo(usize),
}

#[derive(Default)]
pub(super) struct Tree {
    pub folders: Vec<(i64, String)>,
    pub parents: Vec<i64>,
    pub nodes: Vec<Node>,
    pub sticky: robotou_core::StickyRows,
    pub heading: Option<i64>,
    pub closed: std::collections::HashSet<i64>,
}

impl Notebook {
    pub(super) fn rebuild_tree(&mut self) {
        let t = &mut self.tree;
        t.nodes.clear();
        let mut groups = std::collections::HashMap::<i64, Vec<Node>>::new();
        for (index, &id) in t.parents.iter().enumerate() {
            groups.entry(id).or_default().push(Node::Memo(index));
        }
        for &id in t
            .folders
            .iter()
            .map(|(id, _)| id)
            .chain(std::iter::once(&0))
        {
            let notes = groups.remove(&id).unwrap_or_default();
            if notes.is_empty()
                && (id == 0
                    || !self.filter.is_empty()
                    || !self.tag.is_empty()
                    || self.folder.is_some())
            {
                continue;
            }
            t.nodes.push(Node::Folder(id));
            if !t.closed.contains(&id) {
                t.nodes.extend(notes);
            }
        }
        if !t.nodes.contains(&Node::Memo(self.selected)) || t.heading.is_some() {
            t.heading = t
                .parents
                .get(self.selected)
                .copied()
                .filter(|id| t.nodes.contains(&Node::Folder(*id)))
                .or_else(|| {
                    t.nodes.first().and_then(|node| match node {
                        Node::Folder(id) => Some(*id),
                        _ => None,
                    })
                });
        }
    }

    pub(super) fn cursor(&self) -> usize {
        let current = self
            .tree
            .heading
            .map(Node::Folder)
            .unwrap_or(Node::Memo(self.selected));
        self.tree
            .nodes
            .iter()
            .position(|n| *n == current)
            .unwrap_or(0)
    }

    pub(super) fn tree_select(&mut self, index: usize, toggle: bool) {
        match self.tree.nodes.get(index).copied() {
            Some(Node::Memo(i)) => {
                self.tree.heading = None;
                self.selected = i;
                self.load_preview();
            }
            Some(Node::Folder(id)) => {
                self.expanded = false;
                self.tree.heading = Some(id);
                if toggle {
                    if !self.tree.closed.remove(&id) {
                        self.tree.closed.insert(id);
                    }
                    self.rebuild_tree();
                    self.tree.heading = Some(id);
                }
                self.load_preview();
            }
            None => {}
        }
    }

    pub(super) fn tree_key(&mut self, k: K) {
        let pos = self.cursor();
        match k {
            K::Up => self.tree_select(pos.saturating_sub(1), false),
            K::Down => self.tree_select(pos + 1, false),
            K::Enter => self.tree_select(pos, true),
            K::Left => {
                if let Some(id) = self.tree.heading {
                    if !self.tree.closed.contains(&id) {
                        self.tree_select(pos, true);
                    }
                } else if let Some(&id) = self.tree.parents.get(self.selected) {
                    self.tree.heading = Some(id);
                    self.load_preview();
                }
            }
            K::Right => {
                if let Some(id) = self.tree.heading {
                    if self.tree.closed.contains(&id) {
                        self.tree_select(pos, true);
                    } else if matches!(self.tree.nodes.get(pos + 1), Some(Node::Memo(_))) {
                        self.tree_select(pos + 1, false);
                    }
                }
            }
            _ => {}
        }
    }
}
