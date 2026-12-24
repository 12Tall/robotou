//! A bounded, workspace-owned history picker. Rows reference frozen snapshots,
//! so another device publishing while the menu is open cannot change a choice.
use super::*;
use crate::context_menu::ContextMenu;
use robotou_core::MenuItem;
use robotou_server::workspace_layout::Revision;

impl Phase {
    pub(super) fn files(snapshot: Snapshot, historical: bool) -> Self {
        let queue = snapshot
            .paths()
            .expect("validated by client")
            .into_iter()
            .map(str::to_owned)
            .collect();
        Self::Files {
            snapshot,
            historical,
            queue,
            waiting: false,
            ready: HashMap::new(),
        }
    }
}

fn positions<'a>(view: &'a View, files: &mut Vec<&'a Position>) {
    match view {
        View::Split { a, b, .. } => {
            positions(a, files);
            positions(b, files);
        }
        View::Leaf { groups, .. } => files.extend(groups.iter().flat_map(|g| g.files.iter())),
    }
}

impl App {
    pub(crate) fn request_layout_history(&mut self) -> anyhow::Result<()> {
        let ws = self.layout_workspace()?;
        let Some(link) = ws.host_link() else {
            anyhow::bail!(t!(
                "Workspace layouts require an updated host server. Run remote server install."
            ))
        };
        let root = robotou_remote::server_files::host_root(&ws.root);
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("layout-history".into())
            .spawn(move || {
                let _ = tx.send(link.with_once(|client| client.workspace_layout_history(&root)));
            })?;
        let job = Job {
            focus: self.focused_id(),
            started: Instant::now(),
            phase: Phase::History(rx),
        };
        let ws = self.remote.workspace.as_mut().unwrap();
        ws.layout_history.clear();
        ws.layout_job = Some(job);
        self.notify(t!("Contacting the host for the editor layout…"));
        Ok(())
    }

    pub(super) fn show_layout_history(&mut self, entries: Vec<Revision>, focus: PaneId) {
        if entries.is_empty() {
            self.notify(t!(
                "No saved layout for this project. Save one from the other device first."
            ));
            return;
        }
        if self.focused_id() != focus || self.modal.is_some() || !matches!(self.mode, Mode::Normal)
        {
            self.suggest_in_background(t!("Open editor layout history again when ready."));
            return;
        }
        let mut menu = ContextMenu {
            question: Some(t!("Editor layout history · newest first")),
            at: (1, 1),
            ..Default::default()
        };
        let generation = self.workspace_generation;
        menu.items.push(MenuItem {
            key: String::new(),
            label: t!("Keep current layout · pause sharing"),
            command: format!("remote.layout_pick {generation} keep")
                .as_str()
                .into(),
        });
        for (index, entry) in entries.iter().enumerate() {
            let mut files = Vec::new();
            positions(&entry.snapshot.view, &mut files);
            let time = i64::try_from(entry.saved_at)
                .ok()
                .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
                .map(|dt| {
                    dt.with_timezone(&chrono::Local)
                        .format("%m-%d %H:%M:%S")
                        .to_string()
                })
                .unwrap_or_default();
            let first = files[0];
            let name = first.path.rsplit('/').next().unwrap_or_default();
            menu.items.push(MenuItem {
                key: String::new(),
                label: format!(
                    "{}  {}  ×{}  {}:{}",
                    index + 1,
                    time,
                    files.len(),
                    name,
                    first.line.saturating_add(1)
                ),
                command: format!("remote.layout_pick {generation} {index}")
                    .as_str()
                    .into(),
            });
        }
        self.remote.workspace.as_mut().unwrap().layout_history = entries;
        self.mode = Mode::Context(menu);
    }

    pub(crate) fn pick_layout_history(&mut self, args: &[String]) -> anyhow::Result<()> {
        self.layout_workspace()?;
        let [generation, choice] = args else {
            anyhow::bail!(t!("Open editor layout history again when ready."))
        };
        if generation.parse().ok() != Some(self.workspace_generation) {
            anyhow::bail!(t!("Open editor layout history again when ready."));
        }
        let focus = self.focused_id();
        let ws = self.remote.workspace.as_mut().unwrap();
        let mut entries = std::mem::take(&mut ws.layout_history);
        if entries.is_empty() {
            anyhow::bail!(t!("Open editor layout history again when ready."));
        }
        if choice == "keep" {
            if let Some(auto) = &mut ws.auto_layout {
                auto.pause();
            }
            self.notify(t!(
                "Kept this layout. Save it on the host to resume sharing."
            ));
            return Ok(());
        }
        let Some(index) = choice.parse::<usize>().ok().filter(|i| *i < entries.len()) else {
            anyhow::bail!(t!("Open editor layout history again when ready."));
        };
        if let Some(auto) = &mut ws.auto_layout {
            auto.pause();
        }
        ws.layout_job = Some(Job {
            focus,
            started: Instant::now(),
            phase: Phase::files(entries.swap_remove(index).snapshot, true),
        });
        self.notify(t!(
            "Restoring a local layout. Save it on the host to resume sharing."
        ));
        Ok(())
    }

    /// Reuse existing buffers (including undo history) only after proving
    /// every open tab has exactly one destination in this saved layout.
    pub(super) fn take_matching_tabs(
        &mut self,
        index: usize,
        snapshot: &Snapshot,
    ) -> HashMap<String, robotou_editor::buffer::Buffer> {
        let ws = self.remote.workspace.as_ref().unwrap();
        let ids = self.ws.tabs[index].layout.pane_ids();
        let mut paths = HashMap::new();
        for name in snapshot.paths().expect("validated layout") {
            if !ws
                .copies
                .entries
                .get(name)
                .is_some_and(|entry| !entry.new_file && entry.state == CopyState::OnHost)
            {
                return HashMap::new();
            }
            let Ok(rel) = RelPath::parse(name) else {
                return HashMap::new();
            };
            paths.insert(rel.to_local(ws.copies.root()), name.to_owned());
        }
        let mut seen = HashSet::new();
        for id in &ids {
            let Some(editor) =
                (self.panes[id].as_ref() as &dyn std::any::Any).downcast_ref::<EditorPane>()
            else {
                return HashMap::new();
            };
            if !editor.can_regroup_remote_tabs() {
                return HashMap::new();
            }
            for buffer in editor.buffers() {
                let Some(path) = buffer.path.as_ref() else {
                    return HashMap::new();
                };
                if !paths.contains_key(path) || !seen.insert(path.clone()) {
                    return HashMap::new();
                }
            }
        }
        if seen.len() != paths.len() {
            return HashMap::new();
        }
        let mut moved = HashMap::new();
        for id in ids {
            let pane = self.panes.get_mut(&id).expect("checked above");
            let editor = (pane.as_mut() as &mut dyn std::any::Any)
                .downcast_mut::<EditorPane>()
                .unwrap();
            for buffer in editor.take_remote_tabs() {
                let name = paths.remove(buffer.path.as_ref().unwrap()).unwrap();
                moved.insert(name, buffer);
            }
        }
        moved
    }

    pub(super) fn reposition_existing(&mut self, view: &View) -> usize {
        let mut files = Vec::new();
        positions(view, &mut files);
        let ws = self.remote.workspace.as_ref().unwrap();
        let mut count = 0;
        for file in files {
            if !ws
                .copies
                .entries
                .get(&file.path)
                .is_some_and(|e| !e.new_file && e.state == CopyState::OnHost)
            {
                continue;
            }
            let Ok(relative) = RelPath::parse(&file.path) else {
                continue;
            };
            let path = relative.to_local(ws.copies.root());
            for pane in self.panes.values_mut() {
                if let Some(editor) =
                    (pane.as_mut() as &mut dyn std::any::Any).downcast_mut::<EditorPane>()
                {
                    if editor.reposition_synced_copy(
                        &path,
                        (file.line as usize, file.col as usize),
                        (file.top as usize, file.left as usize),
                    ) {
                        count += 1;
                        break;
                    }
                }
            }
        }
        count
    }
}
