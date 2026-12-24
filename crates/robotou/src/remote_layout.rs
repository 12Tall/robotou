//! Editor hand-off between independent SSH workspaces. The job lives on the
//! workspace, so leaving the project drops both its reply and pending layout.
mod automatic;
mod history;
use crate::app::App;
use crate::modes::Mode;
use crate::remote_file_ops::FetchPurpose;
use crate::remote_files::CopyState;
pub(crate) use automatic::Auto;
use robotou_core::workspace_fs::RelPath;
use robotou_core::{t, Layout, PaneId};
use robotou_editor::EditorPane;
use robotou_server::workspace_layout::{Group, Position, Snapshot, View};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Instant;

pub(crate) struct Job {
    focus: PaneId,
    started: Instant,
    phase: Phase,
}

enum Phase {
    History(Receiver<std::io::Result<Vec<robotou_server::workspace_layout::Revision>>>),
    Request {
        saved: Option<[u8; 32]>,
        rx: Receiver<std::io::Result<Option<Snapshot>>>,
    },
    Files {
        historical: bool,
        snapshot: Snapshot,
        queue: VecDeque<String>,
        waiting: bool,
        ready: HashMap<String, PathBuf>,
    },
}

// Dropping a missing file or a non-editor pane must not shift the selected
// entry. If that entry itself vanished, prefer the previous surviving one.
fn retained<A, B>(
    items: impl IntoIterator<Item = A>,
    active: usize,
    mut keep: impl FnMut(A) -> Option<B>,
) -> (Vec<B>, usize) {
    let mut result = Vec::new();
    let mut selected = 0;
    for (i, item) in items.into_iter().enumerate() {
        if let Some(value) = keep(item) {
            if i <= active {
                selected = result.len();
            }
            result.push(value);
        }
    }
    (result, selected)
}

fn combine<T>(a: Option<T>, b: Option<T>, split: impl FnOnce(Box<T>, Box<T>) -> T) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(split(Box::new(a), Box::new(b))),
        (one, two) => one.or(two),
    }
}

impl App {
    fn remote_view(
        &self,
        layout: &Layout,
        focus: PaneId,
        seen: &mut HashSet<String>,
    ) -> Option<View> {
        match layout {
            Layout::Split { dir, ratio, a, b } => combine(
                self.remote_view(a, focus, seen),
                self.remote_view(b, focus, seen),
                |a, b| View::Split {
                    dir: *dir,
                    ratio: (ratio * 1000.).round() as u16,
                    a,
                    b,
                },
            ),
            Layout::Leaf { pane, .. } => {
                let stack = layout.stack_of(*pane);
                let shown = stack.iter().position(|id| id == pane)?;
                let copies = &self.remote.workspace.as_ref()?.copies;
                let (groups, active) = retained(stack, shown, |id| {
                    let editor = (self.panes.get(&id)?.as_ref() as &dyn std::any::Any)
                        .downcast_ref::<EditorPane>()?;
                    let mut files = Vec::new();
                    let mut active = 0;
                    for buffer in editor.buffers() {
                        if !buffer.remote_copy || buffer.read_only {
                            continue;
                        }
                        let Some(path) = &buffer.path else { continue };
                        let (line, col) = buffer.cursor;
                        let (top, left) = buffer.scroll;
                        let current = editor
                            .active_buffer()
                            .is_some_and(|b| std::ptr::eq(b, buffer));
                        let Some(rel) = copies.rel(path) else {
                            continue;
                        };
                        let path = rel.as_str().to_owned();
                        if !copies
                            .entries
                            .get(&path)
                            .is_some_and(|e| !e.new_file && e.state == CopyState::OnHost)
                            || !seen.insert(path.clone())
                        {
                            continue;
                        }
                        if current {
                            active = files.len();
                        }
                        files.push(Position {
                            path,
                            line: line as u32,
                            col: col as u32,
                            top: top as u32,
                            left: left as u32,
                        });
                    }
                    (!files.is_empty()).then_some(Group { files, active })
                });
                (!groups.is_empty()).then_some(View::Leaf {
                    groups,
                    active,
                    focused: layout.contains(focus),
                })
            }
        }
    }

    fn layout_workspace(&self) -> anyhow::Result<&crate::remote::RemoteWorkspace> {
        let Some(ws) = self.remote.workspace.as_ref() else {
            anyhow::bail!(t!("Open a remote workspace first."))
        };
        if ws.layout_job.is_some() {
            anyhow::bail!(t!("wait for the operation to finish first"))
        }
        Ok(ws)
    }

    fn current_layout(&self) -> Option<Snapshot> {
        let mut seen = HashSet::new();
        let view = self
            .ws
            .tabs
            .iter()
            .find(|tab| tab.name == "code")
            .and_then(|tab| self.remote_view(&tab.layout, tab.focus, &mut seen));
        view.map(|view| Snapshot { view })
    }

    pub(crate) fn ask_layout_save(&mut self) -> anyhow::Result<()> {
        self.layout_workspace()?;
        let Some(snapshot) = self.current_layout() else {
            anyhow::bail!(t!("Open a synced remote text file before saving a layout."))
        };
        let Ok(paths) = snapshot.paths() else {
            anyhow::bail!(t!(
                "Layout too large or unsupported. Use up to 32 files and 8 split levels."
            ))
        };
        let confirm = robotou_core::Confirm {
            title: t!("Save editor layout on host?"),
            message: t!("Replace this project's layout for this SSH account? Only paths, positions and splits are shared."),
            items: paths.into_iter().map(str::to_owned).collect(),
            yes: t!("Save"),
            command: "remote.layout_save".into(),
            args: vec![],
        };
        self.ask_then(
            confirm,
            crate::confirm::Then::SaveRemoteLayout {
                generation: self.workspace_generation,
                snapshot: Box::new(snapshot),
            },
        );
        Ok(())
    }

    pub(crate) fn share_layout(&mut self, save: Option<Snapshot>) -> anyhow::Result<()> {
        let ws = self.layout_workspace()?;
        let Some(link) = ws.host_link() else {
            anyhow::bail!(t!(
                "Workspace layouts require an updated host server. Run remote server install."
            ))
        };
        let root = robotou_remote::server_files::host_root(&ws.root);
        let saved = save.as_ref().map(Snapshot::revision);
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("workspace-layout".into())
            .spawn(move || {
                let result = link.with_once(|client| client.workspace_layout(&root, save.as_ref()));
                let _ = tx.send(result);
            })?;
        let job = Job {
            focus: self.focused_id(),
            started: Instant::now(),
            phase: Phase::Request { saved, rx },
        };
        self.remote.workspace.as_mut().unwrap().layout_job = Some(job);
        self.notify(t!("Contacting the host for the editor layout…"));
        Ok(())
    }

    // Check again when the fetch completes: a local edit may have won the race.
    pub(crate) fn layout_path_available(&self, path: &Path) -> bool {
        let Some(ws) = self.remote.workspace.as_ref() else {
            return false;
        };
        let Some(rel) = ws.copies.rel(path) else {
            return false;
        };
        #[cfg(windows)]
        if robotou_core::scoped_fs::ScopedPath::parse(
            Path::new(rel.as_str()),
            robotou_core::scoped_fs::EndpointPlatform::Windows,
        )
        .is_err()
        {
            return false;
        }
        if self.remote_replace_protected_paths().iter().any(|other| {
            other == &rel || robotou_core::same_file(path, &other.to_local(ws.copies.root()))
        }) {
            return false;
        }
        let mut at = ws.copies.root().to_path_buf();
        for part in rel.as_str().split('/') {
            at.push(part);
            match at.symlink_metadata() {
                Ok(m) if m.is_symlink() => return false,
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return false,
                _ => {}
            }
        }
        true
    }

    pub(crate) fn layout_file_ready(&mut self, path: &Path, ok: bool) {
        let Some(ws) = self.remote.workspace.as_mut() else {
            return;
        };
        if let Some(Job {
            phase: Phase::Files { waiting, ready, .. },
            ..
        }) = &mut ws.layout_job
        {
            *waiting = false;
            if ok {
                if let Some(rel) = ws.copies.rel(path) {
                    ready.insert(rel.as_str().into(), path.into());
                }
            }
        }
    }

    pub(crate) fn poll_remote_layout(&mut self) -> bool {
        let Some(mut job) = self
            .remote
            .workspace
            .as_mut()
            .and_then(|w| w.layout_job.take())
        else {
            return false;
        };
        if let Phase::History(rx) = &job.phase {
            match rx.try_recv() {
                Err(TryRecvError::Empty) if job.started.elapsed().as_secs() < 30 => {
                    self.remote.workspace.as_mut().unwrap().layout_job = Some(job);
                    return false;
                }
                Err(_) => self.alert(t!("No layout reply from the host. Check your connection.")),
                Ok(Err(e)) if e.kind() == std::io::ErrorKind::Unsupported => self.alert(t!(
                    "Workspace layouts require an updated host server. Run remote server install."
                )),
                Ok(Err(e)) => self.alert(t!("Could not access the editor layout ({e})", e)),
                Ok(Ok(entries)) => self.show_layout_history(entries, job.focus),
            }
            return true;
        }
        if let Phase::Request { saved, rx } = &job.phase {
            match rx.try_recv() {
                Err(TryRecvError::Empty) if job.started.elapsed().as_secs() < 30 => {
                    self.remote.workspace.as_mut().unwrap().layout_job = Some(job);
                    return false;
                }
                Err(_) => {
                    self.alert(t!("No layout reply from the host. Check your connection."));
                    return true;
                }
                Ok(Err(e)) => {
                    let message = if e.kind() == std::io::ErrorKind::Unsupported {
                        t!("Workspace layouts require an updated host server. Run remote server install.")
                    } else {
                        t!("Could not access the editor layout ({e})", e)
                    };
                    self.alert(message);
                    return true;
                }
                Ok(Ok(_)) if saved.is_some() => {
                    self.resume_auto_layout(saved.unwrap());
                    self.notify(t!(
                        "Editor layout saved on the host. No file contents were shared."
                    ));
                    return true;
                }
                Ok(Ok(None)) => {
                    self.resume_auto_layout([0; 32]);
                    self.notify(t!(
                        "No saved layout for this project. Save one from the other device first."
                    ));
                    return true;
                }
                Ok(Ok(Some(snapshot))) => {
                    job.phase = Phase::files(snapshot, false);
                }
            }
        }
        let Phase::Files { queue, waiting, .. } = &mut job.phase else {
            unreachable!()
        };
        if *waiting {
            self.remote.workspace.as_mut().unwrap().layout_job = Some(job);
            return false;
        }
        while let Some(name) = queue.pop_front() {
            let Ok(rel) = RelPath::parse(&name) else {
                continue;
            };
            let path = rel.to_local(self.remote.workspace.as_ref().unwrap().copies.root());
            if self.layout_path_available(&path)
                && self.start_fetch(&path, rel, FetchPurpose::Layout)
            {
                *waiting = true;
                self.remote.workspace.as_mut().unwrap().layout_job = Some(job);
                return true;
            }
        }
        let Phase::Files {
            historical,
            snapshot,
            mut ready,
            ..
        } = job.phase
        else {
            unreachable!()
        };
        ready.retain(|_, p| self.layout_path_available(p));
        let total = snapshot.paths().expect("validated by client").len();
        self.apply_remote_layout(snapshot, &ready, job.focus, total, historical);
        true
    }

    fn restore_view(
        &mut self,
        view: View,
        ready: &HashMap<String, PathBuf>,
        moved: &mut HashMap<String, robotou_editor::buffer::Buffer>,
        focus: &mut Option<PaneId>,
        count: &mut usize,
    ) -> Option<Layout> {
        match view {
            View::Split { dir, ratio, a, b } => combine(
                self.restore_view(*a, ready, moved, focus, count),
                self.restore_view(*b, ready, moved, focus, count),
                |a, b| Layout::Split {
                    dir,
                    ratio: ratio as f32 / 1000.,
                    a,
                    b,
                },
            ),
            View::Leaf {
                groups,
                active,
                focused,
            } => {
                let (mut stack, shown) = retained(groups, active, |group| {
                    let mut editor = EditorPane::new();
                    let (opened, selected) = retained(group.files, group.active, |file| {
                        if let Some(buffer) = moved.remove(&file.path) {
                            editor.insert_remote_tab(
                                buffer,
                                (file.line as usize, file.col as usize),
                                (file.top as usize, file.left as usize),
                            );
                            return Some(());
                        }
                        let path = ready.get(&file.path)?;
                        editor
                            .restore_remote_position(
                                path,
                                (file.line as usize, file.col as usize),
                                (file.top as usize, file.left as usize),
                            )
                            .then_some(())
                    });
                    if opened.is_empty() {
                        return None;
                    }
                    *count += opened.len();
                    editor.select_restored_file(selected);
                    let id = self.ws.alloc_pane_id();
                    self.insert_pane(id, Box::new(editor));
                    Some(id)
                });
                let pane = *stack.get(shown)?;
                if focused || focus.is_none() {
                    *focus = Some(pane);
                }
                if stack.len() == 1 {
                    stack.clear();
                }
                Some(Layout::Leaf { pane, stack })
            }
        }
    }

    fn apply_remote_layout(
        &mut self,
        snapshot: Snapshot,
        ready: &HashMap<String, PathBuf>,
        original: PaneId,
        total: usize,
        historical: bool,
    ) {
        let Some(index) = self.ws.tabs.iter().position(|t| t.name == "code") else {
            return;
        };
        let mut count = 0;
        let mut moved = HashMap::new();
        if historical
            && self.focused_id() == original
            && self.modal.is_none()
            && matches!(self.mode, Mode::Normal)
        {
            if ready.is_empty() && self.unsaved_files().is_empty() {
                moved = self.take_matching_tabs(index, &snapshot);
            }
            if moved.is_empty() {
                count = self.reposition_existing(&snapshot.view);
            }
        }
        let revision = snapshot.revision();
        let mut focus = None;
        let Some(layout) =
            self.restore_view(snapshot.view, ready, &mut moved, &mut focus, &mut count)
        else {
            if count > 0 {
                self.notify(t!(
                    "Restored {count} of {total} files. Existing tabs were kept.",
                    count,
                    total
                ));
                return;
            }
            self.notify(t!(
                "No files restored. Files already open, unavailable or unsent are skipped."
            ));
            return;
        };
        if count == total && !historical {
            self.resume_auto_layout(revision);
        }
        let target = focus.expect("each restored leaf has an editor");
        let old = &self.ws.tabs[index].layout;
        // Local session persistence can leave a whole tree of empty editors.
        // Reuse that space instead of adding another split after every restart.
        let previous = old.pane_ids();
        let empty = previous.iter().all(|id| {
            self.panes
                .get(id)
                .and_then(|p| (p.as_ref() as &dyn std::any::Any).downcast_ref::<EditorPane>())
                .is_some_and(EditorPane::empty_for_layout)
        });
        let activate = self.focused_id() == original
            && self.modal.is_none()
            && matches!(self.mode, Mode::Normal)
            && self.unsaved_files().is_empty();
        if empty {
            for id in previous {
                self.panes.remove(&id);
                if self.last_editor == Some(id) {
                    self.last_editor = Some(target);
                }
            }
            self.ws.tabs[index].layout = layout;
            self.ws.tabs[index].focus = target;
        } else {
            self.ws.tabs[index].layout = Layout::Split {
                dir: robotou_core::SplitDir::Right,
                ratio: 0.5,
                a: Box::new(old.clone()),
                b: Box::new(layout),
            };
        }
        if activate {
            self.ws.active = index;
            self.after_tab_change();
            self.focus_pane(target);
        }
        self.notify(t!(
            "Restored {count} of {total} files. Existing tabs were kept.",
            count,
            total
        ));
    }
}
