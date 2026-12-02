//! The project file tree pane. The root is the working directory at first start and is kept
//! in the session. Keys move the selection, expand and collapse directories, and open files
//! through [`Ctx::open_file`].

pub mod icons;
pub mod tree;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use ratatui::buffer::Buffer as Screen;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use robotou_core::workspace_fs::{FileSystemBackend, LocalBackend};
use robotou_core::{CommandId, Ctx, Handled, MenuItem, Pane, PaneEvent, PaneKind};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use tree::{Row, Tree};

/// Session form of the tree: root, expanded directories and selection, relative to the root.
#[derive(Debug, Default, Serialize, Deserialize)]
struct SavedState {
    #[serde(default)]
    root: String,
    #[serde(default)]
    expanded: Vec<String>,
    #[serde(default)]
    selected: String,
}

/// The files pane: a lazily read directory tree with a selection.
pub struct FilesPane {
    tree: Tree,
    /// Full path of the selected entry.
    selected: PathBuf,
    /// Index of the first visible row.
    top: usize,
    /// Rows shown at the last render, used by PgUp and PgDn.
    page_height: usize,
    /// Git status letter of each changed file, by full path.
    git_status: HashMap<PathBuf, char>,
    /// Every directory above a changed file, tinted as containing changes.
    git_dirty_dirs: HashSet<PathBuf>,
    /// A saved selection to restore once its row has been read.
    restore_selection: Option<PathBuf>,
}

/// Lists the files under `root`, relative to it and sorted, for the go-to-file popup. Stops
/// after `cap` entries have been visited, and skips `.git` and git-ignored paths. This walks the
/// disk, so the app calls it off the UI thread.
pub fn project_files(root: &Path, cap: usize) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = LocalBackend::new(root)
        .list_files(cap)
        .unwrap_or_default()
        .iter()
        .map(|rel| rel.to_local(Path::new("")))
        .collect();
    files.sort();
    files
}

fn current_root() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

impl FilesPane {
    /// A pane showing the tree under `root`, with the root expanded and its first entry
    /// selected.
    pub fn new(root: &Path) -> Self {
        FilesPane::with_tree(root, Tree::new(root))
    }

    /// A pane whose listings come from `backend` (a remote host's, say). The rows are named by
    /// local paths under `root`, which `backend` maps to its own files.
    pub fn with_backend(
        root: &Path,
        backend: std::sync::Arc<dyn robotou_core::workspace_fs::FileSystemBackend>,
    ) -> Self {
        FilesPane::with_tree(root, Tree::with_backend(root, backend))
    }

    fn with_tree(root: &Path, tree: Tree) -> Self {
        FilesPane {
            selected: root.to_path_buf(),
            tree,
            top: 0,
            page_height: 1,
            git_status: HashMap::new(),
            git_dirty_dirs: HashSet::new(),
            restore_selection: None,
        }
    }

    /// Replaces the git status shown on the tree: status letter by full path. Files are coloured
    /// by letter; folders above a changed file are tinted blue.
    pub fn set_git_status(&mut self, map: HashMap<PathBuf, char>) {
        self.git_dirty_dirs = map
            .keys()
            .flat_map(|path| path.ancestors().skip(1).map(Path::to_path_buf))
            .collect();
        self.git_status = map;
    }

    /// Colour of a row's name: by git status letter for a changed file; folders bold blue,
    /// dotfiles and dot-folders dimmed, other files plain.
    fn row_style(&self, row: &Row) -> Style {
        if row.is_dir && row.name.starts_with('.') {
            return Style::default().fg(Color::Indexed(245));
        }
        if row.is_dir {
            return Style::default()
                .fg(Color::Indexed(110))
                .add_modifier(Modifier::BOLD);
        }
        let colour = match self.git_status.get(&row.path) {
            Some('M') => Color::Blue,
            Some('A') => Color::Green,
            Some('?' | 'D' | 'U') => Color::Red,
            Some('R' | 'C') => Color::Cyan,
            Some('!') => Color::DarkGray,
            _ if row.name.starts_with('.') => Color::Indexed(245),
            _ => return Style::default(),
        };
        Style::default().fg(colour)
    }

    /// The git badge at the right of a row: the file's status letter in its colour, or `●` on a
    /// folder that holds changes.
    fn badge(&self, row: &Row) -> Option<(&'static str, Color)> {
        if row.is_dir {
            return self
                .git_dirty_dirs
                .contains(&row.path)
                .then_some(("●", Color::Indexed(179)));
        }
        Some(match self.git_status.get(&row.path)? {
            'M' => ("M", Color::Blue),
            'A' => ("A", Color::Green),
            '?' => ("U", Color::Red),
            'D' => ("D", Color::Red),
            'U' => ("!", Color::Red),
            'R' => ("R", Color::Cyan),
            'C' => ("C", Color::Cyan),
            _ => return None,
        })
    }

    /// Rebuilds the pane from a saved state. A root that no longer exists falls back to the
    /// working directory.
    pub fn from_state(state: &Value) -> Self {
        let saved: SavedState = serde_json::from_value(state.clone()).unwrap_or_default();
        let root = PathBuf::from(&saved.root);
        let root = if saved.root.is_empty() || !root.is_dir() {
            current_root()
        } else {
            root
        };
        let mut pane = FilesPane::new(&root);
        for rel in &saved.expanded {
            pane.tree.set_expanded(&root.join(rel), true);
        }
        if !saved.selected.is_empty() {
            pane.restore_selection = Some(root.join(&saved.selected));
        }
        pane
    }

    /// The root directory of the tree.
    pub fn root(&self) -> &Path {
        self.tree.root_path()
    }

    /// Re-reads the directories that were read, keeping what is expanded. The listings arrive
    /// on later ticks; a selected entry that is gone then falls back to the root.
    pub fn refresh(&mut self) {
        self.tree.refresh();
    }

    /// Applies listings until nothing is loading or `timeout` passes; returns whether the tree
    /// settled. For callers that need the tree complete, such as tests; the UI polls on its tick.
    pub fn wait_idle(&mut self, timeout: std::time::Duration) -> bool {
        let start = std::time::Instant::now();
        loop {
            let changed = self.poll_tree();
            if !changed && !self.tree.is_loading() {
                return true;
            }
            if start.elapsed() >= timeout {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// Applies directory listings that have arrived. Returns true when the tree changed.
    fn poll_tree(&mut self) -> bool {
        if !self.tree.poll() {
            return false;
        }
        let rows = self.tree.rows();
        if let Some(path) = &self.restore_selection {
            if rows.iter().any(|r| &r.path == path) {
                self.selected = path.clone();
                self.restore_selection = None;
            }
        }
        if !self.tree.is_loading() {
            self.restore_selection = None;
            if !rows.iter().any(|r| r.path == self.selected) {
                self.selected = self.root().to_path_buf();
            }
        }
        true
    }

    fn index_in(&self, rows: &[Row]) -> usize {
        rows.iter()
            .position(|r| r.path == self.selected)
            .unwrap_or(0)
    }

    fn select(&mut self, rows: &[Row], index: isize) {
        let index = index.clamp(0, rows.len() as isize - 1) as usize;
        self.selected = rows[index].path.clone();
    }

    /// Rows the wheel moves the view by.
    const WHEEL_ROWS: isize = 3;

    /// Click: select the row; a second click on a selected folder opens or folds it; a double
    /// click on a file opens it. Wheel: moves the view, and the selection follows only when it
    /// leaves the view.
    fn mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        let rows = self.tree.rows();
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(row) = rows.get(self.top + ev.row as usize).cloned() else {
                    return Handled::No;
                };
                let was_selected = row.path == self.selected;
                self.selected = row.path.clone();
                if row.is_dir {
                    if was_selected {
                        self.tree.set_expanded(&row.path, !row.expanded);
                    }
                } else if ctx.double_click() {
                    ctx.open_file(row.path);
                }
            }
            MouseEventKind::ScrollUp => self.wheel(&rows, -Self::WHEEL_ROWS),
            MouseEventKind::ScrollDown => self.wheel(&rows, Self::WHEEL_ROWS),
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn wheel(&mut self, rows: &[Row], delta: isize) {
        let Some(last) = rows.len().checked_sub(1) else {
            return;
        };
        let height = self.page_height.max(1);
        self.top = (self.top as isize + delta).clamp(0, last as isize) as usize;
        let index = self.index_in(rows);
        if index < self.top {
            self.selected = rows[self.top].path.clone();
        } else if index >= self.top + height {
            self.selected = rows[(self.top + height - 1).min(last)].path.clone();
        }
    }

    fn key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Handled::No;
        }
        let rows = self.tree.rows();
        let index = self.index_in(&rows);
        let current = &rows[index];
        let page = self.page_height.max(1) as isize;
        let here = index as isize;
        match key.code {
            KeyCode::Up => self.select(&rows, here - 1),
            KeyCode::Down => self.select(&rows, here + 1),
            KeyCode::PageUp => self.select(&rows, here - page),
            KeyCode::PageDown => self.select(&rows, here + page),
            KeyCode::Home => self.select(&rows, 0),
            KeyCode::End => self.select(&rows, rows.len() as isize - 1),
            KeyCode::Right => {
                if current.is_dir && !current.expanded {
                    self.tree.set_expanded(&current.path, true);
                } else if current.is_dir {
                    self.select(&rows, here + 1);
                }
            }
            KeyCode::Left => {
                if current.is_dir && current.expanded {
                    self.tree.set_expanded(&current.path, false);
                } else if let Some(parent) = rows[..index]
                    .iter()
                    .rposition(|r| r.depth + 1 == current.depth)
                {
                    self.selected = rows[parent].path.clone();
                }
            }
            KeyCode::Enter => {
                if current.is_dir {
                    let expanded = current.expanded;
                    self.tree.set_expanded(&current.path, !expanded);
                } else {
                    ctx.open_file(current.path.clone());
                }
            }
            KeyCode::F(4) => {
                if !current.is_dir {
                    ctx.open_file(current.path.clone());
                }
            }
            KeyCode::F(5) | KeyCode::Char('r') => self.refresh(),
            _ => return Handled::No,
        }
        Handled::Yes
    }
}

impl Pane for FilesPane {
    fn tick(&mut self) -> bool {
        self.poll_tree()
    }

    fn kind(&self) -> PaneKind {
        PaneKind::Files
    }

    fn title(&self) -> String {
        "files".to_string()
    }

    fn render(&mut self, area: Rect, screen: &mut Screen, focused: bool) {
        let height = area.height.max(1) as usize;
        self.page_height = height;
        let rows = self.tree.rows();
        let index = self.index_in(&rows);
        if index < self.top {
            self.top = index;
        } else if index >= self.top + height {
            self.top = index + 1 - height;
        }
        // The selected row is a bar, so its colours stay readable: blue when focused.
        let bar = if focused {
            Style::default().bg(Color::Indexed(24))
        } else {
            Style::default().bg(Color::Indexed(237))
        };
        let guide = Style::default().fg(Color::Indexed(238));
        let fold = Style::default().fg(Color::Indexed(244));
        let width = area.width as usize;
        for (offset, row) in rows.iter().skip(self.top).take(height).enumerate() {
            let y = area.y + offset as u16;
            let selected = self.top + offset == index;
            let on = |style: Style| if selected { style.patch(bar) } else { style };
            screen.set_style(
                Rect {
                    x: area.x,
                    y,
                    width: area.width,
                    height: 1,
                },
                on(Style::default()),
            );
            let mut x = area.x;
            let mut put = |x: &mut u16, text: &str, style: Style| {
                let used = usize::from(*x - area.x);
                (*x, _) = screen.set_stringn(*x, y, text, width.saturating_sub(used), on(style));
            };
            // Indent guides, one per level.
            put(&mut x, &"│ ".repeat(row.depth), guide);
            let marker = match (row.is_dir, row.expanded) {
                (true, true) => "▾ ",
                (true, false) => "▸ ",
                (false, _) => "  ",
            };
            put(&mut x, marker, fold);
            if icons::shown() {
                let (icon, colour) = icons::icon(&row.name, row.is_dir, row.expanded);
                put(&mut x, &format!("{icon} "), Style::default().fg(colour));
            }
            put(&mut x, &row.name, self.row_style(row));
            // The git badge, at the right edge when there is room after the name.
            if let Some((badge, colour)) = self.badge(row) {
                let right = area.x + area.width.saturating_sub(2);
                if right > x {
                    screen.set_stringn(
                        right,
                        y,
                        badge,
                        1,
                        on(Style::default().fg(colour).add_modifier(Modifier::BOLD)),
                    );
                }
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        self.key(key, ctx)
    }

    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        self.mouse(ev, ctx)
    }

    fn handle_event(&mut self, ev: &PaneEvent, _ctx: &mut Ctx) {
        if let PaneEvent::GitStatus(map) = ev {
            self.set_git_status(map.as_ref().clone());
        }
    }

    fn menu(&self) -> Vec<MenuItem> {
        vec![MenuItem {
            key: "r".to_string(),
            label: "refresh".to_string(),
            command: CommandId::from("files.refresh"),
        }]
    }

    fn hints(&self) -> Vec<(String, String)> {
        [
            ("Enter", "open"),
            ("→/←", "expand/collapse"),
            ("F5", "refresh"),
        ]
        .into_iter()
        .map(|(key, label)| (key.to_string(), label.to_string()))
        .collect()
    }

    fn save_state(&self) -> Value {
        let root = self.tree.root_path();
        let relative = |path: &Path| {
            path.strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned()
        };
        let saved = SavedState {
            root: root.to_string_lossy().into_owned(),
            expanded: self
                .tree
                .expanded_paths()
                .iter()
                .map(|p| relative(p.as_path()))
                .collect(),
            selected: if self.selected == root {
                String::new()
            } else {
                relative(&self.selected)
            },
        };
        serde_json::to_value(saved).unwrap_or(Value::Null)
    }

    fn run_command(&mut self, id: &str, _args: &[String], _ctx: &mut Ctx) -> bool {
        match id {
            "files.refresh" => {
                self.refresh();
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::buffer::Buffer as Screen;
    use robotou_core::Request;

    /// A unique temp project, removed when dropped.
    struct Project(PathBuf);

    impl Project {
        fn new(tag: &str) -> Project {
            let dir = std::env::temp_dir()
                .join(format!("robotou-files-pane-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("src").join("deep")).unwrap();
            std::fs::create_dir_all(dir.join("target")).unwrap();
            std::fs::write(dir.join(".gitignore"), "target/\n").unwrap();
            std::fs::write(dir.join("README.md"), "").unwrap();
            std::fs::write(dir.join("src").join("main.rs"), "").unwrap();
            std::fs::write(dir.join("target").join("out.bin"), "").unwrap();
            Project(dir)
        }
    }

    impl Drop for Project {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Waits until the directory listings asked for so far have been applied.
    fn settle(pane: &mut FilesPane) {
        assert!(
            pane.wait_idle(std::time::Duration::from_secs(10)),
            "listings did not arrive"
        );
    }

    /// A pane whose initial listings have arrived.
    fn ready(mut pane: FilesPane) -> FilesPane {
        settle(&mut pane);
        pane
    }

    fn press(pane: &mut FilesPane, code: KeyCode) -> Vec<Request> {
        let mut ctx = Ctx::new();
        pane.handle_key(KeyEvent::new(code, KeyModifiers::NONE), &mut ctx);
        settle(pane);
        ctx.take_requests()
    }

    fn selected_name(pane: &FilesPane) -> String {
        pane.selected
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn mouse(kind: MouseEventKind, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column: 1,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn click(pane: &mut FilesPane, row: u16, double: bool) -> Vec<Request> {
        let mut ctx = Ctx::new();
        ctx.set_double_click(double);
        pane.handle_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), row),
            &mut ctx,
        );
        settle(pane);
        ctx.take_requests()
    }

    /// Index of the row named `name` in the visible tree.
    fn row_of(pane: &FilesPane, name: &str) -> u16 {
        pane.tree
            .rows()
            .iter()
            .position(|r| r.name == name)
            .expect("row") as u16
    }

    #[test]
    fn click_selects_then_a_second_click_toggles_a_folder() {
        let project = Project::new("click-dir");
        let mut pane = ready(FilesPane::new(&project.0));
        pane.render(
            Rect::new(0, 0, 30, 10),
            &mut Screen::empty(Rect::new(0, 0, 30, 10)),
            true,
        );
        let src = row_of(&pane, "src");
        click(&mut pane, src, false);
        assert_eq!(selected_name(&pane), "src");
        assert!(
            !pane.tree.rows().iter().any(|r| r.name == "main.rs"),
            "still folded"
        );
        click(&mut pane, src, false);
        assert!(
            pane.tree.rows().iter().any(|r| r.name == "main.rs"),
            "second click expands"
        );
    }

    #[test]
    fn double_click_on_a_file_opens_it() {
        let project = Project::new("click-file");
        let mut pane = ready(FilesPane::new(&project.0));
        pane.render(
            Rect::new(0, 0, 30, 10),
            &mut Screen::empty(Rect::new(0, 0, 30, 10)),
            true,
        );
        press(&mut pane, KeyCode::Down);
        press(&mut pane, KeyCode::Enter);
        let readme = row_of(&pane, "README.md");
        assert!(
            click(&mut pane, readme, false).is_empty(),
            "one click only selects"
        );
        assert_eq!(selected_name(&pane), "README.md");
        assert_eq!(
            click(&mut pane, readme, true),
            vec![Request::OpenFile(project.0.join("README.md"))]
        );
    }

    #[test]
    fn wheel_scrolls_the_view_and_keeps_the_selection_visible() {
        let project = Project::new("wheel");
        let mut pane = ready(FilesPane::new(&project.0));
        // Expand src and deep so there are more rows than the view shows.
        press(&mut pane, KeyCode::Down);
        press(&mut pane, KeyCode::Enter);
        pane.render(
            Rect::new(0, 0, 30, 2),
            &mut Screen::empty(Rect::new(0, 0, 30, 2)),
            true,
        );
        let before = selected_name(&pane);
        let mut ctx = Ctx::new();
        pane.handle_mouse(mouse(MouseEventKind::ScrollDown, 0), &mut ctx);
        assert_eq!(pane.top, 3.min(pane.tree.rows().len() - 1));
        assert_ne!(
            selected_name(&pane),
            before,
            "the selection left the view and moved"
        );
        pane.handle_mouse(mouse(MouseEventKind::ScrollUp, 0), &mut ctx);
        assert_eq!(pane.top, 0);
        assert!(ctx.is_empty());
    }

    #[test]
    fn enter_on_file_asks_to_open_it() {
        let project = Project::new("open");
        let mut pane = ready(FilesPane::new(&project.0));
        press(&mut pane, KeyCode::Down);
        assert_eq!(selected_name(&pane), "src");
        press(&mut pane, KeyCode::Enter);
        assert!(pane.tree.rows().iter().any(|r| r.name == "main.rs"));
        press(&mut pane, KeyCode::Down);
        press(&mut pane, KeyCode::Down);
        assert_eq!(selected_name(&pane), "main.rs");
        let requests = press(&mut pane, KeyCode::Enter);
        assert_eq!(
            requests,
            vec![Request::OpenFile(project.0.join("src").join("main.rs"))]
        );
        let requests = press(&mut pane, KeyCode::F(4));
        assert_eq!(requests.len(), 1);
    }

    #[test]
    fn right_expands_then_enters_and_left_goes_to_parent() {
        let project = Project::new("nav");
        let mut pane = ready(FilesPane::new(&project.0));
        press(&mut pane, KeyCode::Down);
        press(&mut pane, KeyCode::Right);
        assert!(pane.tree.rows().iter().any(|r| r.name == "deep"));
        press(&mut pane, KeyCode::Right);
        assert_eq!(
            selected_name(&pane),
            "deep",
            "second Right moves into the child"
        );
        press(&mut pane, KeyCode::Left);
        assert_eq!(
            selected_name(&pane),
            "src",
            "Left on a file or collapsed dir goes to parent"
        );
        press(&mut pane, KeyCode::Left);
        assert!(!pane.tree.rows().iter().any(|r| r.name == "deep"));
        press(&mut pane, KeyCode::Left);
        assert_eq!(
            selected_name(&pane),
            project.0.file_name().unwrap().to_string_lossy()
        );
        press(&mut pane, KeyCode::Left);
        assert_eq!(pane.selected, project.0, "root stays selected");
    }

    #[test]
    fn tree_hides_gitignored_entries_and_dotgit() {
        let project = Project::new("ignore");
        std::fs::create_dir(project.0.join(".git")).unwrap();
        let pane = ready(FilesPane::new(&project.0));
        let names: Vec<String> = pane.tree.rows().into_iter().map(|r| r.name).collect();
        assert!(!names.contains(&"target".to_string()));
        assert!(!names.contains(&".git".to_string()));
        assert!(names.contains(&".gitignore".to_string()));
    }

    #[test]
    fn project_files_lists_relative_files_only() {
        let project = Project::new("files");
        let files = project_files(&project.0, 20_000);
        assert_eq!(
            files,
            vec![
                PathBuf::from(".gitignore"),
                PathBuf::from("README.md"),
                PathBuf::from("src").join("main.rs"),
            ]
        );
    }

    #[test]
    fn refresh_key_and_command_pick_up_new_files() {
        let project = Project::new("refresh");
        let mut pane = ready(FilesPane::new(&project.0));
        std::fs::write(project.0.join("NEW.txt"), "").unwrap();
        press(&mut pane, KeyCode::Char('r'));
        assert!(pane.tree.rows().iter().any(|r| r.name == "NEW.txt"));
        std::fs::write(project.0.join("LATER.txt"), "").unwrap();
        assert!(pane.run_command("files.refresh", &[], &mut Ctx::new()));
        settle(&mut pane);
        assert!(pane.tree.rows().iter().any(|r| r.name == "LATER.txt"));
    }

    #[test]
    fn state_round_trip_keeps_root_expansion_and_selection() {
        let project = Project::new("state");
        let mut pane = ready(FilesPane::new(&project.0));
        press(&mut pane, KeyCode::Down);
        press(&mut pane, KeyCode::Right);
        press(&mut pane, KeyCode::Down);
        let state = pane.save_state();
        let back = ready(FilesPane::from_state(&state));
        assert_eq!(back.root(), project.0.as_path());
        assert_eq!(back.selected, project.0.join("src").join("deep"));
        assert!(back.tree.rows().iter().any(|r| r.name == "main.rs"));
    }

    #[test]
    fn rows_show_an_icon_before_the_name() {
        let project = Project::new("icons");
        let mut pane = ready(FilesPane::new(&project.0));
        let area = Rect::new(0, 0, 40, 6);
        let mut screen = Screen::empty(area);
        pane.render(area, &mut screen, false);
        let text: String = (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| screen[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("▸ 🗀 src"), "{text}");
        assert!(text.contains("🗎 README.md"), "{text}");
    }

    #[test]
    fn git_status_colours_files_and_tints_their_folders() {
        let project = Project::new("colours");
        let mut pane = ready(FilesPane::new(&project.0));
        press(&mut pane, KeyCode::Down);
        press(&mut pane, KeyCode::Enter);
        let main = project.0.join("src").join("main.rs");
        let readme = project.0.join("README.md");
        let mut map = HashMap::new();
        map.insert(main.clone(), 'M');
        map.insert(readme.clone(), '?');
        pane.handle_event(
            &PaneEvent::GitStatus(std::sync::Arc::new(map)),
            &mut Ctx::new(),
        );
        let area = Rect::new(0, 0, 60, 8);
        let mut screen = Screen::empty(area);
        pane.render(area, &mut screen, false);
        // The colour of `name` where it is drawn (its first letter).
        let fg_of = |name: &str| {
            (0..area.height)
                .find_map(|y| {
                    let row: Vec<&str> = (0..area.width).map(|x| screen[(x, y)].symbol()).collect();
                    let text: String = row.concat();
                    let at = text.find(&format!(" {name}"))?;
                    // Byte offset to cell: count the cells whose symbols come before it.
                    let mut bytes = 0;
                    let column = row.iter().position(|s| {
                        let here = bytes > at;
                        bytes += s.len();
                        here
                    })?;
                    Some(screen[(column as u16, y)].fg)
                })
                .expect("row is drawn")
        };
        assert_eq!(fg_of("main.rs"), Color::Blue);
        assert_eq!(fg_of("README.md"), Color::Red);
        assert_eq!(
            fg_of(".gitignore"),
            Color::Indexed(245),
            "clean dotfile, dimmed"
        );
        assert_eq!(fg_of("src"), Color::Indexed(110), "folders are blue");
        // The badge at the right edge of each row: the status letter, `●` on folders.
        let badge_of = |name: &str| {
            (0..area.height)
                .find_map(|y| {
                    let text: String = (0..area.width).map(|x| screen[(x, y)].symbol()).collect();
                    text.contains(&format!(" {name}"))
                        .then(|| screen[(area.width - 2, y)].clone())
                })
                .expect("row is drawn")
        };
        assert_eq!(badge_of("main.rs").symbol(), "M");
        assert_eq!(badge_of("main.rs").fg, Color::Blue);
        assert_eq!(badge_of("README.md").symbol(), "U");
        assert_eq!(badge_of("src").symbol(), "●", "a folder holding changes");
        assert_eq!(badge_of(".gitignore").symbol(), " ", "clean");
    }
}
