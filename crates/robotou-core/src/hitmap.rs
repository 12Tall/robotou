//! Screen rectangles registered while drawing, so that a mouse position can be mapped to what
//! is under it: a pane, a tab label, a dock toggle or a divider.

use ratatui::layout::Rect;

use crate::layout::SplitDir;
use crate::pane::PaneId;

/// Identifies a divider the user can drag: a split of the centre layout, or an edge of a dock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DividerId {
    /// A split of the active tab's centre layout. `path` is the way from the root (`false` =
    /// first child, `true` = second child).
    Split {
        /// Child path from the root of the tab's layout.
        path: Vec<bool>,
        /// Direction of the split.
        dir: SplitDir,
    },
    /// Right edge of the left column (files and git).
    LeftWidth,
    /// Left edge of the agent dock.
    RightWidth,
    /// Top edge of the terminal dock.
    BottomHeight,
    /// Top of Git when it spans the project tree and editor.
    GitHeight,
    /// Between the files and git panels in the left column.
    LeftSplit,
}

/// What a registered rectangle stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hit {
    /// A pane's block (its border included). Clicks inside the border go to the pane.
    Pane(PaneId),
    /// A tab label in the tab bar, by index into the workspace tabs.
    Tab(usize),
    /// A dock toggle label, by the dock's short name (`files`, `git`, `term`, `agent`).
    DockToggle(&'static str),
    /// A divider between two panes or docks.
    Divider(DividerId),
    /// The main menu (≡) at the left of the tab bar.
    MainMenu,
    /// A menu word of the top row (File, Edit, …), by its index.
    Menu(usize),
    /// A tab of a stack of panes in the main area: the pane it shows.
    StackTab(PaneId),
    /// The `×` of such a tab.
    StackClose(PaneId),
    /// A button of a pane's toolbar: the pane and the button's place.
    Tool(PaneId, usize),
    /// A built-in launcher of the top row: opens or closes its box.
    Launcher(&'static str),
    /// A registered add-on launcher. Both IDs are opaque to generic mouse/tooltip code.
    AddonLauncher {
        addon: String,
        launcher: String,
    },
    /// Actions owned by the currently open add-on.
    AddonAction(String),
    AddonScroll(bool),
    /// Around an open box: a click there closes it.
    Backdrop,
}

/// Rectangles in the order they were drawn. Later entries are on top of earlier ones.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HitMap {
    /// Every registered rectangle with what it stands for.
    pub entries: Vec<(Rect, Hit)>,
}

impl HitMap {
    /// An empty map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Forgets every entry.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Registers `rect` as `hit`. Entries pushed later win over earlier ones.
    pub fn push(&mut self, rect: Rect, hit: Hit) {
        self.entries.push((rect, hit));
    }

    /// What is at cell `(x, y)`: the topmost entry, i.e. the last one pushed that contains it.
    pub fn hit(&self, x: u16, y: u16) -> Option<&Hit> {
        self.entries
            .iter()
            .rev()
            .find(|(rect, _)| contains(*rect, x, y))
            .map(|(_, hit)| hit)
    }
}

/// True when the cell `(x, y)` lies inside `rect`. An empty rectangle contains nothing.
pub fn contains(rect: Rect, x: u16, y: u16) -> bool {
    x >= rect.x
        && y >= rect.y
        && u32::from(x) < u32::from(rect.x) + u32::from(rect.width)
        && u32::from(y) < u32::from(rect.y) + u32::from(rect.height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topmost_entry_wins_where_rectangles_overlap() {
        let mut map = HitMap::new();
        map.push(Rect::new(0, 0, 10, 10), Hit::Pane(PaneId(1)));
        map.push(Rect::new(4, 0, 2, 10), Hit::Divider(DividerId::LeftWidth));
        assert_eq!(map.hit(5, 3), Some(&Hit::Divider(DividerId::LeftWidth)));
        assert_eq!(map.hit(1, 3), Some(&Hit::Pane(PaneId(1))));
        assert_eq!(map.hit(10, 3), None, "right edge is exclusive");
        assert_eq!(map.hit(3, 10), None, "bottom edge is exclusive");
    }

    #[test]
    fn empty_rectangles_hit_nothing_and_clear_forgets_all() {
        let mut map = HitMap::new();
        map.push(Rect::new(2, 2, 0, 5), Hit::Tab(0));
        assert_eq!(map.hit(2, 3), None);
        map.push(Rect::new(0, 0, 5, 5), Hit::DockToggle("git"));
        assert_eq!(map.hit(1, 1), Some(&Hit::DockToggle("git")));
        map.clear();
        assert_eq!(map.hit(1, 1), None);
        assert!(map.entries.is_empty());
    }
}
