//! Workspace state: tabs (each with its own split tree and dock visibility) and dock sizes.

use serde::{Deserialize, Serialize};

use crate::layout::Layout;
use crate::pane::PaneId;

/// Which docked panels a tab shows. Visibility is per tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockVisibility {
    /// Project file tree (left, top).
    pub files: bool,
    /// Git panel (left, under files).
    pub git: bool,
    /// The db panel (left, under git).
    pub db: bool,
    /// The mail panel (left, at the bottom).
    pub mail: bool,
    /// Terminal (bottom of the centre column).
    pub terminal: bool,
    /// Agent (right).
    pub agent: bool,
}

impl Default for DockVisibility {
    fn default() -> Self {
        // Files and the editor only; git, the terminal and the agent are a key or a click on
        // the tab bar away.
        DockVisibility {
            files: true,
            git: false,
            db: false,
            mail: false,
            terminal: false,
            agent: false,
        }
    }
}

/// The default tabs, in order.
pub const DEFAULT_TABS: [&str; 4] = ["code", "web", "otp", "settings"];

/// Tabs older sessions may hold that robotou no longer has: dropped when a session loads.
/// (The mail tab became the mail panel: a session that had it shows the panel.)
pub const RETIRED_TABS: [&str; 2] = ["office", "mail"];

/// One workspace tab: a name, a centre split tree and the docks it shows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tab {
    /// Name shown in the tab bar and used by `tab`.
    pub name: String,
    /// Hidden tabs are skipped by tab switching and numbering.
    #[serde(default)]
    pub hidden: bool,
    /// Centre split tree.
    pub layout: Layout,
    /// Focused pane; always a leaf of `layout`.
    pub focus: PaneId,
    /// Docks shown on this tab.
    #[serde(default)]
    pub docks: DockVisibility,
}

impl Tab {
    /// A visible tab with a single pane, which is focused.
    pub fn new(name: &str, pane: PaneId) -> Self {
        Tab {
            name: name.to_string(),
            hidden: false,
            layout: Layout::leaf(pane),
            focus: pane,
            docks: DockVisibility::default(),
        }
    }
}

/// Sizes of the dock panels, shared by all tabs.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DockSizes {
    /// Width of the left column (files and git).
    pub left_width: u16,
    /// Width of the agent dock on the right.
    pub right_width: u16,
    /// Height of the terminal dock at the bottom of the centre column.
    pub bottom_height: u16,
    /// Share of the left column given to the files panel; git gets the rest.
    pub left_split: f32,
}

impl Default for DockSizes {
    fn default() -> Self {
        DockSizes {
            left_width: 28,
            right_width: 40,
            bottom_height: 12,
            left_split: 0.5,
        }
    }
}

/// Where a workspace's files and commands live. See ADR 0001.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkspaceTarget {
    /// This machine. The root is the files tree's root, as it has always been.
    #[default]
    Local,
    /// A host reached with the system `ssh`. Nothing can open one yet (M7.1 builds the
    /// connection); a session saved with this target is never shown as a local workspace.
    Ssh {
        /// The `ssh` destination: a host alias from the SSH config, or `user@host`.
        host: String,
        /// The project root on that host, an absolute POSIX path.
        root: String,
    },
}

impl WorkspaceTarget {
    /// Whether this is the local machine.
    pub fn is_local(&self) -> bool {
        matches!(self, WorkspaceTarget::Local)
    }

    /// A short label for messages, e.g. `local` or `ssh deb@dev:/home/deb/project`.
    pub fn label(&self) -> String {
        match self {
            WorkspaceTarget::Local => "local".to_string(),
            WorkspaceTarget::Ssh { host, root } => format!("ssh {host}:{root}"),
        }
    }
}

/// The whole workspace: where it lives, tabs, the active tab index, dock sizes and the pane id
/// counter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    /// All tabs, hidden ones included.
    pub tabs: Vec<Tab>,
    /// Index into `tabs` of the active tab.
    pub active: usize,
    /// Dock sizes.
    pub docks: DockSizes,
    /// Next value handed out by [`Workspace::alloc_pane_id`].
    pub next_pane: u64,
    /// Where the workspace's files and commands live.
    #[serde(default)]
    pub target: WorkspaceTarget,
}

impl Workspace {
    /// Builds a workspace from tabs. Active is the first tab; an empty list gives the
    /// default tabs. The pane id counter starts above the largest id in use.
    pub fn new(tabs: Vec<Tab>) -> Self {
        if tabs.is_empty() {
            return Workspace::default_tabs();
        }
        let max = tabs
            .iter()
            .flat_map(|t| t.layout.pane_ids())
            .map(|p| p.0)
            .max()
            .unwrap_or(0);
        Workspace {
            tabs,
            active: 0,
            docks: DockSizes::default(),
            next_pane: max + 1,
            target: WorkspaceTarget::Local,
        }
    }

    /// The default tabs: code, sql, web, otp, mail and settings. Each holds one pane
    /// with a fresh id; the caller maps ids to pane kinds.
    pub fn default_tabs() -> Self {
        let mut ws = Workspace {
            tabs: Vec::new(),
            active: 0,
            docks: DockSizes::default(),
            next_pane: 1,
            target: WorkspaceTarget::Local,
        };
        for name in DEFAULT_TABS {
            let pane = ws.alloc_pane_id();
            ws.tabs.push(Tab::new(name, pane));
        }
        ws
    }

    /// Moves every pane of the tab `from` into the focused stack of the tab `into`, after its
    /// tabs, and removes `from` (an older session's SQL tab becomes console tabs of the code
    /// tab). `into` keeps showing what it showed. Returns false when either tab is missing.
    pub fn fold_tab_into(&mut self, from: &str, into: &str) -> bool {
        let Some(at) = self
            .tabs
            .iter()
            .position(|t| t.name.eq_ignore_ascii_case(from))
        else {
            return false;
        };
        if !self.tabs.iter().any(|t| t.name.eq_ignore_ascii_case(into)) || self.tabs.len() < 2 {
            return false;
        }
        let moved = self.tabs.remove(at).layout.pane_ids();
        if self.active > at || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        let Some(target) = self
            .tabs
            .iter_mut()
            .find(|t| t.name.eq_ignore_ascii_case(into))
        else {
            return false;
        };
        let shown = target.focus;
        let mut last = shown;
        for id in moved {
            target.layout.stack_onto(last, id);
            last = id;
        }
        target.layout.show(shown);
        true
    }

    /// Drops the tabs of [`RETIRED_TABS`] an older session holds, keeping the active tab when it
    /// stays (else the first visible one). Never drops every tab.
    pub fn drop_retired_tabs(&mut self) {
        let retired = |t: &Tab| RETIRED_TABS.iter().any(|n| t.name.eq_ignore_ascii_case(n));
        if self.tabs.iter().all(retired) || !self.tabs.iter().any(retired) {
            return;
        }
        let active_retired = retired(&self.tabs[self.active]);
        let kept_up_to_active = self.tabs[..=self.active]
            .iter()
            .filter(|t| !retired(t))
            .count();
        self.tabs.retain(|t| !retired(t));
        self.active = if active_retired {
            self.visible_indices().first().copied().unwrap_or(0)
        } else {
            kept_up_to_active - 1
        };
    }

    /// Adds the default tab `name` when an older session lacks it, in its default place
    /// (before the first default tab that follows it and is here), keeping the active tab.
    /// Returns the new tab's pane id, for the caller to give a pane.
    pub fn ensure_default_tab(&mut self, name: &str) -> Option<PaneId> {
        if self.tabs.iter().any(|t| t.name.eq_ignore_ascii_case(name)) {
            return None;
        }
        let order = DEFAULT_TABS.iter().position(|n| *n == name)?;
        let at = self
            .tabs
            .iter()
            .position(|t| {
                DEFAULT_TABS
                    .iter()
                    .position(|n| t.name.eq_ignore_ascii_case(n))
                    .is_some_and(|p| p > order)
            })
            .unwrap_or(self.tabs.len());
        let pane = self.alloc_pane_id();
        let mut tab = Tab::new(name, pane);
        tab.docks = DockVisibility {
            files: false,
            git: false,
            db: false,
            mail: false,
            terminal: false,
            agent: false,
        };
        self.tabs.insert(at, tab);
        if self.active >= at {
            self.active += 1;
        }
        Some(pane)
    }

    /// Returns a fresh pane id.
    pub fn alloc_pane_id(&mut self) -> PaneId {
        let id = PaneId(self.next_pane);
        self.next_pane += 1;
        id
    }

    /// The active tab.
    pub fn active_tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    /// The active tab, mutably.
    pub fn active_tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    /// Indices of the tabs that are not hidden, in order.
    pub fn visible_indices(&self) -> Vec<usize> {
        self.tabs
            .iter()
            .enumerate()
            .filter(|(_, t)| !t.hidden)
            .map(|(i, _)| i)
            .collect()
    }

    /// The number shown for tab `index` in the tab bar (1-based, hidden tabs skipped), or
    /// `None` if the tab is hidden or missing.
    pub fn tab_number(&self, index: usize) -> Option<usize> {
        self.visible_indices()
            .iter()
            .position(|&i| i == index)
            .map(|p| p + 1)
    }

    /// Moves the tab at `from` to the place `to` (a tab dragged onto another); the same tab stays
    /// active. Returns false when either is out of range.
    pub fn move_tab(&mut self, from: usize, to: usize) -> bool {
        if from >= self.tabs.len() || to >= self.tabs.len() {
            return false;
        }
        let active = self.active;
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.active = if active == from {
            to
        } else if from < active && to >= active {
            active - 1
        } else if from > active && to <= active {
            active + 1
        } else {
            active
        };
        true
    }

    /// Activates the next visible tab, wrapping around. Returns true if the active tab changed.
    pub fn next_tab(&mut self) -> bool {
        let vis = self.visible_indices();
        let target = vis
            .iter()
            .copied()
            .find(|&i| i > self.active)
            .or_else(|| vis.first().copied());
        self.activate(target)
    }

    /// Activates the previous visible tab, wrapping around. Returns true if the active tab changed.
    pub fn prev_tab(&mut self) -> bool {
        let vis = self.visible_indices();
        let target = vis
            .iter()
            .rev()
            .copied()
            .find(|&i| i < self.active)
            .or_else(|| vis.last().copied());
        self.activate(target)
    }

    fn activate(&mut self, target: Option<usize>) -> bool {
        match target {
            Some(i) if i != self.active => {
                self.active = i;
                true
            }
            _ => false,
        }
    }

    /// Activates the tab with this name (case-insensitive). A hidden tab is shown first.
    /// Returns false if no tab has that name.
    pub fn select_tab_named(&mut self, name: &str) -> bool {
        match self
            .tabs
            .iter()
            .position(|t| t.name.eq_ignore_ascii_case(name))
        {
            Some(i) => {
                self.tabs[i].hidden = false;
                self.active = i;
                true
            }
            None => false,
        }
    }

    /// Every pane id that appears in any tab, in tab order.
    pub fn pane_ids(&self) -> Vec<PaneId> {
        self.tabs.iter().flat_map(|t| t.layout.pane_ids()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_tabs_have_spec_names() {
        let ws = Workspace::default_tabs();
        let names: Vec<&str> = ws.tabs.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["code", "web", "otp", "settings"]);
        assert!(ws.tabs.iter().all(|t| !t.hidden));
        assert_eq!(ws.active, 0);
        assert_eq!(ws.pane_ids().len(), 4);
    }

    #[test]
    fn an_older_sessions_office_tab_is_dropped() {
        let mut ws = Workspace::default_tabs();
        ws.tabs.insert(2, Tab::new("office", PaneId(90)));
        ws.tabs.push(Tab::new("Office", PaneId(91)));
        // The mail tab became the mail panel: it goes too.
        ws.tabs.insert(5, Tab::new("mail", PaneId(92)));
        ws.active = 3; // otp, after the first office
        ws.drop_retired_tabs();
        let names: Vec<&str> = ws.tabs.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["code", "web", "otp", "settings"]);
        assert_eq!(ws.active_tab().name, "otp", "the active tab stays");

        let mut on_office = Workspace::default_tabs();
        on_office.tabs.push(Tab::new("office", PaneId(90)));
        on_office.active = 4;
        on_office.drop_retired_tabs();
        assert_eq!(on_office.active_tab().name, "code");

        let mut only = Workspace::new(vec![Tab::new("office", PaneId(1))]);
        only.drop_retired_tabs();
        assert_eq!(only.tabs.len(), 1, "never every tab");
    }

    #[test]
    fn next_and_prev_skip_hidden_tabs_and_wrap() {
        let mut ws = Workspace::default_tabs();
        let mut hidden = Tab::new("extra", PaneId(90));
        hidden.hidden = true;
        ws.tabs.push(hidden);
        assert_eq!(ws.active_tab().name, "code");
        assert!(ws.next_tab());
        assert_eq!(ws.active_tab().name, "web");
        assert!(ws.next_tab());
        assert!(ws.next_tab());
        assert_eq!(ws.active_tab().name, "settings");
        // extra is hidden, so next wraps to code.
        assert!(ws.next_tab());
        assert_eq!(ws.active_tab().name, "code");
        // prev from code skips hidden extra and lands on settings.
        assert!(ws.prev_tab());
        assert_eq!(ws.active_tab().name, "settings");
    }

    #[test]
    fn numbering_skips_hidden_tabs() {
        let mut ws = Workspace::default_tabs();
        let mut hidden = Tab::new("extra", PaneId(90));
        hidden.hidden = true;
        ws.tabs.push(hidden);
        assert_eq!(ws.tab_number(0), Some(1));
        assert_eq!(ws.tab_number(3), Some(4));
        assert_eq!(ws.tab_number(4), None);
        ws.tabs[4].hidden = false;
        assert_eq!(ws.tab_number(4), Some(5));
    }

    #[test]
    fn an_older_session_gets_the_otp_tab_in_its_place() {
        let mut ws = Workspace::default_tabs();
        assert_eq!(ws.ensure_default_tab("otp"), None, "already there");
        ws.tabs.retain(|t| t.name != "otp");
        ws.active = 2; // settings
        let id = ws.ensure_default_tab("otp").unwrap();
        let names: Vec<&str> = ws.tabs.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["code", "web", "otp", "settings"]);
        assert_eq!(ws.active_tab().name, "settings", "the active tab stays");
        assert_eq!(ws.tabs[2].layout.pane_ids(), [id]);
        assert!(!ws.tabs[2].docks.files);
        assert_eq!(ws.ensure_default_tab("mail"), None, "a panel now");
        assert_eq!(ws.ensure_default_tab("nope"), None);
    }

    #[test]
    fn an_older_sessions_sql_tab_becomes_console_tabs_of_the_code_tab() {
        let mut ws = Workspace::default_tabs();
        let code = ws.tabs[0].focus;
        let mut sql = Tab::new("sql", PaneId(90));
        sql.layout
            .split(PaneId(90), crate::layout::SplitDir::Right, PaneId(91));
        ws.tabs.insert(1, sql);
        ws.active = 2; // web
        assert!(ws.fold_tab_into("sql", "code"));
        let names: Vec<&str> = ws.tabs.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["code", "web", "otp", "settings"]);
        assert_eq!(ws.active_tab().name, "web", "the active tab stays");
        // The code tab still shows its editor; the SQL panes are its next tabs, in order.
        assert_eq!(
            ws.tabs[0].layout.stack_of(code),
            [code, PaneId(90), PaneId(91)]
        );
        assert_eq!(ws.tabs[0].focus, code);
        assert!(!ws.fold_tab_into("sql", "code"), "no SQL tab left");
    }

    #[test]
    fn a_tab_moves_to_another_place_and_the_same_tab_stays_active() {
        let mut ws = Workspace::default_tabs();
        ws.active = 1; // web
        assert!(ws.move_tab(1, 3));
        let names: Vec<&str> = ws.tabs.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["code", "otp", "settings", "web"]);
        assert_eq!(ws.active_tab().name, "web");
        ws.active = 0;
        assert!(ws.move_tab(3, 0));
        assert_eq!(ws.tabs[0].name, "web");
        assert_eq!(
            ws.active_tab().name,
            "code",
            "the active tab moved right by one"
        );
        assert!(!ws.move_tab(0, 9));
    }

    #[test]
    fn single_visible_tab_does_not_change() {
        let mut ws = Workspace::new(vec![Tab::new("only", PaneId(1))]);
        assert!(!ws.next_tab());
        assert!(!ws.prev_tab());
    }

    #[test]
    fn select_by_name_unhides_and_activates() {
        let mut ws = Workspace::default_tabs();
        ws.tabs[2].hidden = true;
        assert!(ws.select_tab_named("WEB"));
        assert_eq!(ws.active_tab().name, "web");
        assert!(!ws.active_tab().hidden);
        assert!(!ws.select_tab_named("nope"));
    }

    #[test]
    fn alloc_ids_are_unique_and_above_existing() {
        let mut ws = Workspace::new(vec![Tab::new("a", PaneId(7))]);
        let first = ws.alloc_pane_id();
        let second = ws.alloc_pane_id();
        assert_eq!(first, PaneId(8));
        assert_eq!(second, PaneId(9));
    }

    #[test]
    fn docks_are_per_tab() {
        let mut ws = Workspace::default_tabs();
        assert!(
            ws.tabs[0].docks.files && !ws.tabs[0].docks.terminal,
            "files only at first"
        );
        ws.tabs[1].docks.terminal = true;
        assert!(!ws.tabs[0].docks.terminal);
        assert!(ws.tabs[1].docks.terminal);
    }
}
