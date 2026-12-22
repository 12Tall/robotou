//! Selection actions shared by the file menu, keys and the command palette.
pub(crate) mod paste;
use std::any::Any;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

use anyhow::{bail, ensure, Context, Result};
use robotou_core::clipboard::{copied_note, Clipboard};
use robotou_core::scoped_fs::{is_git_metadata, validate_name, EndpointPlatform, ScopedPath};
use robotou_core::workspace_fs::RelPath;
use robotou_core::{t, Confirm, Ctx, MenuItem, PaneId};
use robotou_editor::EditorPane;
use robotou_files::FilesPane;

use crate::app::App;
use crate::context_menu::ContextMenu;
use crate::modes::Mode;
use crate::transfer::app::relay::{Host, Source};

/// Never feed a cached remote path to a local file operation. Moves are valid only
/// within their originating session and generation, even if a new root has the same name.
pub(crate) enum FileClipboard {
    Local(Vec<String>),
    Remote(Source),
    Cut(Cut),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cut {
    slot: u64,
    generation: u64,
    root: PathBuf,
    host: Option<Host>,
    sources: Vec<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CopyPlan {
    source: Host,
    paths: Vec<RelPath>,
    target: Host,
    into: RelPath,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MovePlan {
    cut: Cut,
    into: PathBuf,
}

/// A first save is scoped to the exact untitled tab and local destination shown
/// in the confirmation, not whichever editor happens to have focus on Enter.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct NewFile {
    pane: PaneId,
    buffer: u64,
    version: u64,
    generation: u64,
    path: PathBuf,
}

pub(crate) struct Properties {
    generation: u64,
    reply: Receiver<Result<Vec<String>, String>>,
}

fn path_text(
    root: &Path,
    path: &Path,
    host: Option<(&str, &str, bool)>,
    kind: &str,
) -> Result<String> {
    let rel = path.strip_prefix(root)?;
    let utf8 = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .context("path is not UTF-8")
    };
    let relative = if host.is_some() {
        robotou_core::workspace_fs::RelPath::from_local(root, path)?
            .as_str()
            .to_owned()
    } else {
        utf8(rel)?
    };
    let absolute = match host {
        Some((_, remote, windows)) => {
            let remote = if windows {
                remote.replace('\\', "/")
            } else {
                remote.to_owned()
            };
            if relative.is_empty() {
                remote
            } else {
                format!("{}/{}", remote.trim_end_matches('/'), relative)
            }
        }
        None => utf8(path)?,
    };
    let windows = host.map_or(cfg!(windows), |(_, _, windows)| windows);
    let name = absolute
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    Ok(match kind {
        "absolute" => absolute,
        "relative" => {
            if relative.is_empty() {
                ".".into()
            } else {
                relative
            }
        }
        "name" | "stem" => {
            let leaf = if host.is_some() {
                Path::new(name)
            } else {
                path
            };
            let part = if kind == "name" {
                leaf.file_name()
            } else {
                leaf.file_stem()
            };
            part.and_then(|value| value.to_str())
                .context(t!("select a file"))?
                .to_owned()
        }
        "parent"
            if host.is_some()
                && windows
                && absolute.as_bytes().get(1..3) == Some(b":/")
                && !absolute[3..].contains('/') =>
        {
            absolute[..3].to_string()
        }
        "parent" if host.is_some() => absolute
            .trim_end_matches('/')
            .rsplit_once('/')
            .map(|(parent, _)| parent)
            .filter(|p| !p.is_empty())
            .unwrap_or("/")
            .to_owned(),
        "parent" => utf8(path.parent().unwrap_or(path))?,
        "shell" if windows => format!("'{}'", absolute.replace('\'', "''")),
        "shell" => format!("'{}'", absolute.replace('\'', "'\\''")),
        "ssh" => format!(
            "{}:{absolute}",
            host.context(t!("not connected to the host; ssh status says why"))?
                .0
        ),
        _ => bail!("unknown path format: {kind}"),
    })
}

fn local_properties(path: &Path) -> std::io::Result<Vec<String>> {
    let meta = std::fs::symlink_metadata(path)?;
    let mut rows = vec![format!("{}: {} B", t!("Size"), meta.len())];
    if meta.is_symlink() {
        rows.push(format!("→ {}", std::fs::read_link(path)?.display()));
    }
    if let Ok(time) = meta.modified() {
        rows.push(format!("{}: {}", t!("Modified"), time_text(time)));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        rows.push(format!(
            "{}: {:04o}   UID:GID {}:{}",
            t!("Permissions"),
            meta.mode() & 0o7777,
            meta.uid(),
            meta.gid()
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        rows.push(format!(
            "{}: {:x}",
            t!("Attributes"),
            meta.file_attributes()
        ));
    }
    Ok(rows)
}

fn time_text(time: std::time::SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(time)
        .format("%Y-%m-%d %H:%M:%S UTC")
        .to_string()
}

impl App {
    fn untitled_editor(&self) -> Result<(PaneId, &robotou_editor::buffer::Buffer)> {
        ensure!(
            self.remote.workspace.is_none()
                && !self.remote.opening_outstanding()
                && self.session_place.is_none()
                && self.session_reopen.is_none(),
            t!("Save untitled files in a local workspace only.")
        );
        let pane = self.focused_id();
        let buf = self
            .panes
            .get(&pane)
            .and_then(|p| (p.as_ref() as &dyn Any).downcast_ref::<EditorPane>())
            .and_then(EditorPane::untitled_tab)
            .context(t!("Select an untitled editor tab first."))?;
        Ok((pane, buf))
    }

    fn untitled_target(&self, name: &str) -> Result<NewFile> {
        let (pane, buf) = self.untitled_editor()?;
        let root = self.files_root();
        let platform = if cfg!(windows) {
            EndpointPlatform::Windows
        } else {
            EndpointPlatform::Unix
        };
        ensure!(
            root.is_absolute()
                && validate_name(name, platform).is_ok()
                && !name.chars().any(char::is_control)
                && !name.contains('\\')
                && !is_git_metadata(name, platform),
            t!("Enter a filename, not a path.")
        );
        let path = root.join(name);
        ensure!(
            !self.transfer_reserves_local_path(&path) && !self.replace_writes_path(&path),
            t!("file publication is finishing; try editing again")
        );
        ensure!(
            matches!(path.symlink_metadata(), Err(err) if err.kind() == std::io::ErrorKind::NotFound)
                && !self
                    .panes
                    .values()
                    .flat_map(|p| p.open_file_paths())
                    .any(|open| robotou_core::same_file(&open, &path)),
            t!("Choose a new filename. The destination is already in use or inaccessible.")
        );
        Ok(NewFile {
            pane,
            buffer: buf.identity(),
            version: buf.version(),
            generation: self.workspace_generation,
            path,
        })
    }

    pub(crate) fn save_new_file(&mut self, args: &[String]) -> Result<()> {
        if args.is_empty() {
            // Validate the editor and workspace without probing a placeholder filename.
            self.untitled_editor()?;
            self.prefill_cmdline(&["editor save-new ".into()]);
            return Ok(());
        }
        let target = self.untitled_target(&args.join(" "))?;
        self.ask_then(
            Confirm {
                title: t!("Save untitled file…"),
                message: t!("Create this file in the workspace root?"),
                items: vec![target.path.display().to_string()],
                yes: t!("Save file"),
                command: "editor.save_new".into(),
                args: Vec::new(),
            },
            crate::confirm::Then::SaveNew(target),
        );
        Ok(())
    }

    pub(crate) fn confirm_new_file(&mut self, approved: NewFile) -> Result<()> {
        let name = approved
            .path
            .file_name()
            .and_then(|s| s.to_str())
            .context(t!("Enter a filename, not a path."))?;
        ensure!(
            self.untitled_target(name)? == approved,
            t!("Drafts or destinations changed. Review again.")
        );
        let guard = self
            .local_publication_gate
            .admit(&approved.path)
            .context(t!("file publication is finishing; try editing again"))?;
        let editor = self
            .panes
            .get_mut(&approved.pane)
            .and_then(|p| (p.as_mut() as &mut dyn Any).downcast_mut::<EditorPane>())
            .context(t!("Select an untitled editor tab first."))?;
        let mut ctx = Ctx::new();
        editor
            .save_untitled(approved.path, &mut ctx)
            .map_err(anyhow::Error::msg)?;
        drop(guard);
        self.process_pane_requests(approved.pane, ctx.take_requests());
        self.refresh_replace_open_epochs();
        Ok(())
    }

    pub(crate) fn can_paste_files(&self) -> bool {
        match &self.desk.clipboard {
            Some(FileClipboard::Local(_)) => true,
            Some(FileClipboard::Remote(source)) => {
                !self.remote.opening_outstanding()
                    && !self.transfer_running()
                    && self
                        .transfer_host()
                        .is_some_and(|target| source.accepts(&target))
            }
            Some(FileClipboard::Cut(cut)) => {
                cut.slot == self.desk.id
                    && cut.generation == self.workspace_generation
                    && cut.root == self.files_root()
                    && !self.remote.opening_outstanding()
                    && cut.host == self.transfer_host()
            }
            None => false,
        }
    }

    fn clipboard_pane(&mut self) -> Result<&mut FilesPane> {
        self.panes
            .get_mut(&self.docks.files)
            .and_then(|pane| (pane.as_mut() as &mut dyn Any).downcast_mut::<FilesPane>())
            .context(t!("Not available now"))
    }

    fn paste_folder(&self) -> Result<&Path> {
        (self.panes[&self.docks.files].as_ref() as &dyn Any)
            .downcast_ref::<FilesPane>()
            .and_then(FilesPane::paste_folder)
            .context(t!("Select a destination folder."))
    }

    fn remote_copy_plan(&self) -> Result<CopyPlan> {
        let Some(FileClipboard::Remote(source)) = &self.desk.clipboard else {
            bail!(t!("Not available now"))
        };
        ensure!(
            self.can_paste_files(),
            t!("Select another live remote workspace, or use Download for a local copy.")
        );
        let target = self.transfer_host().context(t!("Not available now"))?;
        let into = RelPath::from_local(&self.files_root(), self.paste_folder()?)?;
        Ok(CopyPlan {
            source: source.host.clone(),
            paths: source.paths.clone(),
            target,
            into,
        })
    }

    fn paste_remote(&mut self) -> Result<()> {
        let plan = self.remote_copy_plan()?;
        self.ask_then(Confirm {
            title: t!("Copy between hosts?"),
            message: t!("Copy to {folder} through this machine? The source files will stay on the host.", folder = plan.target.label(plan.into.as_str())),
            items: plan.paths.iter().map(|p| plan.source.label(p.as_str())).collect(),
            yes: t!("Copy"), command: "files.paste".into(), args: Vec::new(),
        }, crate::confirm::Then::CopyRemote(Box::new(plan)));
        Ok(())
    }

    pub(crate) fn confirm_remote_copy(&mut self, plan: CopyPlan) -> Result<()> {
        ensure!(
            self.remote_copy_plan()? == plan,
            t!("the selected entries changed; open the prompt again")
        );
        let Some(FileClipboard::Remote(source)) = &self.desk.clipboard else {
            bail!(t!("Not available now"))
        };
        let source = source.clone();
        let request = self
            .clipboard_pane()?
            .prepare_remote_copy(plan.paths, plan.into)
            .map_err(anyhow::Error::msg)?;
        self.start_relay(request, source, plan.target);
        Ok(())
    }

    fn cut_plan(&self) -> Result<MovePlan> {
        let Some(FileClipboard::Cut(cut)) = &self.desk.clipboard else {
            bail!(t!("Not available now"))
        };
        ensure!(self.can_paste_files(), t!("Not available now"));
        let into = self.paste_folder()?;
        let platform = if cut.host.as_ref().map_or(cfg!(windows), |host| host.windows) {
            EndpointPlatform::Windows
        } else {
            EndpointPlatform::Unix
        };
        let scoped = |path: &Path| -> Result<ScopedPath> {
            let rel = ScopedPath::parse(path.strip_prefix(&cut.root)?, platform)?;
            ensure!(
                !rel.components().any(|name| is_git_metadata(name, platform)),
                t!("Not available now")
            );
            Ok(rel)
        };
        let destination = scoped(into)?;
        let mut targets = HashSet::new();
        for path in &cut.sources {
            let source = scoped(path)?;
            let name = source
                .file_name()
                .context(t!("select a file or a folder"))?;
            let target =
                destination.join_name(name.as_ref(), platform, ScopedPath::DEFAULT_MAX_BYTES)?;
            ensure!(
                !source.is_ancestor_of(&target, platform),
                t!("a folder cannot go into itself")
            );
            ensure!(
                source.collision_key(platform) != target.collision_key(platform),
                t!("An entry is already in that folder. Choose another destination.")
            );
            ensure!(
                targets.insert(target.collision_key(platform)),
                t!("Two entries would have the same destination. Move them separately.")
            );
            let to = into.join(name);
            for item in [path, &to] {
                ensure!(
                    !self.transfer_reserves_local_path(item),
                    t!("wait for the transfer to finish")
                );
                ensure!(
                    !self.replace_writes_path(item),
                    t!("file publication is finishing; try editing again")
                );
            }
        }
        Ok(MovePlan {
            cut: cut.clone(),
            into: into.to_owned(),
        })
    }

    fn paste_cut(&mut self) -> Result<()> {
        let plan = self.cut_plan()?;
        if plan.cut.sources.len() == 1 {
            return self.run_cut(plan);
        }
        let host = plan
            .cut
            .host
            .as_ref()
            .map(|host| (host.destination.as_str(), host.root.as_str(), host.windows));
        let display = |p: &Path| -> Result<String> {
            let text = path_text(
                &plan.cut.root,
                p,
                host,
                if host.is_some() { "ssh" } else { "absolute" },
            )?;
            Ok(if text.chars().any(char::is_control) {
                text.escape_debug().to_string()
            } else {
                text
            })
        };
        let items = plan
            .cut
            .sources
            .iter()
            .map(|p| display(p))
            .collect::<Result<Vec<_>>>()?;
        self.ask_then(
            Confirm {
                title: t!("Move {count} entries?", count = items.len()),
                message: t!(
                    "Move into {folder}? Existing entries will not be replaced.",
                    folder = display(&plan.into)?
                ),
                items,
                yes: t!("Move"),
                command: "files.paste".into(),
                args: Vec::new(),
            },
            crate::confirm::Then::MoveCut(Box::new(plan)),
        );
        Ok(())
    }

    pub(crate) fn confirm_cut(&mut self, approved: MovePlan) -> Result<()> {
        ensure!(
            self.cut_plan()? == approved,
            t!("Move selection changed. Paste again.")
        );
        self.run_cut(approved)
    }

    fn run_cut(&mut self, plan: MovePlan) -> Result<()> {
        let mut ctx = Ctx::new();
        self.clipboard_pane()?
            .paste_cut(plan.cut.sources, plan.into, &mut ctx)
            .map_err(anyhow::Error::msg)?;
        self.desk.clipboard = None;
        self.process_pane_requests(self.docks.files, ctx.take_requests());
        Ok(())
    }

    pub(crate) fn file_clipboard(&mut self, id: &str) -> Result<()> {
        if id == "files.paste" {
            if self.paste_desktop()? {
                return Ok(());
            }
            match &self.desk.clipboard {
                Some(FileClipboard::Local(sources)) => {
                    return self.execute("files.upload_many", sources.clone())
                }
                Some(FileClipboard::Remote(_)) => return self.paste_remote(),
                Some(FileClipboard::Cut(_)) => return self.paste_cut(),
                None => bail!(t!(
                    "Copy local files or folders, or paste absolute paths one per line."
                )),
            }
        }
        let paths = self.panes[&self.docks.files].file_selection();
        let root = self.files_root();
        let count = paths.len();
        if paths.is_empty() || paths.iter().any(|p| p == &root || !p.starts_with(&root)) {
            bail!(t!("select a file or a folder"));
        }
        self.desk.clipboard = Some(if id == "files.cut" {
            ensure!(!self.remote.opening_outstanding(), t!("Not available now"));
            self.clipboard_pane()?
                .clear_cut_marks()
                .map_err(anyhow::Error::msg)?;
            FileClipboard::Cut(Cut {
                slot: self.desk.id,
                generation: self.workspace_generation,
                host: self.transfer_host(),
                root,
                sources: paths,
            })
        } else if id == "files.copy" {
            ensure!(!self.remote.opening_outstanding(), t!("Not available now"));
            if let Some(host) = self.transfer_host() {
                let sources = paths
                    .iter()
                    .map(|p| RelPath::from_local(&root, p))
                    .collect::<Result<Vec<_>, _>>()?;
                FileClipboard::Remote(self.remote_source(host, sources))
            } else {
                let sources = paths
                    .iter()
                    .map(|p| path_text(&root, p, None, "absolute"))
                    .collect::<Result<Vec<_>>>()?;
                FileClipboard::Local(sources)
            }
        } else {
            bail!(t!("Not available now"));
        });
        paste::remember_desktop();
        self.notify(format!(
            "{}: {}",
            if id == "files.cut" {
                t!("Cut")
            } else {
                t!("Copy")
            },
            count
        ));
        Ok(())
    }

    pub(crate) fn path_menu(&mut self, at: (u16, u16)) {
        let mut formats = vec![
            ("a", "Absolute path", "absolute"),
            ("r", "Workspace-relative path", "relative"),
            ("n", "File name", "name"),
            ("s", "Name without extension", "stem"),
            ("d", "Parent directory", "parent"),
            ("q", "Shell-quoted path", "shell"),
        ];
        if self.remote.workspace.is_some() {
            formats.push(("h", "SSH path", "ssh"));
        }
        self.mode = Mode::Context(ContextMenu {
            at,
            question: Some(t!("Copy path")),
            items: formats
                .into_iter()
                .map(|(key, label, kind)| MenuItem {
                    key: key.into(),
                    label: label.into(),
                    command: format!("files.copy_path {kind}").as_str().into(),
                })
                .collect(),
            ..Default::default()
        });
    }

    pub(crate) fn file_action(&mut self, id: &str, args: &[String]) -> Result<()> {
        let paths = self.panes[&self.docks.files].file_selection();
        let path = paths.first().context(t!("select a file"))?;
        let root = self.files_root();
        let ws = self.remote.workspace.as_ref();
        let host = ws.map(|ws| (ws.destination.as_str(), ws.root.as_str(), ws.windows));
        if id == "files.copy_path" {
            let kind = args.first().map_or("absolute", String::as_str);
            let text = paths
                .iter()
                .map(|p| path_text(&root, p, host, kind))
                .collect::<Result<Vec<_>>>()?
                .join("\n");
            self.notify(copied_note(Clipboard::new().set(&text)));
            return Ok(());
        }
        if paths.len() != 1 {
            bail!(t!("select a file"));
        }
        let display = path_text(&root, path, host, "absolute")?;
        let remote = ws.map(|ws| (ws.file_ops.read_files(), ws.windows));
        let (send, reply) = mpsc::channel();
        let path: PathBuf = path.clone();
        std::thread::spawn(move || {
            let result = if let Some((files, windows)) = remote {
                let platform = if windows {
                    EndpointPlatform::Windows
                } else {
                    EndpointPlatform::Unix
                };
                path.strip_prefix(&root)
                    .map_err(|e| e.to_string())
                    .and_then(|rel| ScopedPath::parse(rel, platform).map_err(|e| e.to_string()))
                    .and_then(|path| files.properties(&path))
                    .map(|meta| {
                        let mut rows = vec![format!("{}: {} B", t!("Size"), meta.size)];
                        if let Some(time) = meta.mtime {
                            rows.push(format!(
                                "{}: {}",
                                t!("Modified"),
                                time_text(
                                    std::time::UNIX_EPOCH
                                        + std::time::Duration::from_secs(time.into())
                                )
                            ));
                        }
                        rows
                    })
            } else {
                local_properties(&path).map_err(|e| e.to_string())
            };
            let _ = send.send(result);
        });
        self.pending_properties = Some(Properties {
            generation: self.workspace_generation,
            reply,
        });
        self.mode = Mode::Context(ContextMenu {
            question: Some(t!("Properties")),
            at: (self.screen.width / 5, self.screen.height / 3),
            items: vec![
                MenuItem {
                    key: "c".into(),
                    label: display,
                    command: "files.copy_path".into(),
                },
                MenuItem {
                    key: String::new(),
                    label: "…".into(),
                    command: "".into(),
                },
            ],
            ..Default::default()
        });
        Ok(())
    }

    pub(crate) fn poll_properties(&mut self) -> bool {
        let Some(pending) = self.pending_properties.take() else {
            return false;
        };
        let Mode::Context(menu) = &mut self.mode else {
            return false;
        };
        if pending.generation != self.workspace_generation
            || menu.question != Some(t!("Properties"))
        {
            return false;
        }
        let rows = match pending.reply.try_recv() {
            Ok(Ok(rows)) => rows,
            Ok(Err(error)) => vec![error],
            Err(mpsc::TryRecvError::Empty) => {
                self.pending_properties = Some(pending);
                return false;
            }
            Err(mpsc::TryRecvError::Disconnected) => vec![t!("Not available now")],
        };
        menu.items.truncate(1);
        menu.items.extend(rows.into_iter().map(|label| MenuItem {
            key: String::new(),
            label,
            command: "".into(),
        }));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robotou_core::{Pane, PaneEvent};

    #[test]
    fn batch_cut_rejects_ambiguous_targets_and_moving_into_a_child() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for folder in ["src/child", "other", "target"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        let mut app = App::new_with_root(root);
        for (sources, folder, reason) in [
            (["src/item", "other/item"], "target", "same destination"),
            (["src", "other"], "src/child", "into itself"),
        ] {
            let pane = app.clipboard_pane().unwrap();
            pane.reveal(root.join(folder));
            assert!(pane.wait_idle(std::time::Duration::from_secs(10)));
            app.desk.clipboard = Some(FileClipboard::Cut(Cut {
                slot: app.desk.id,
                generation: app.workspace_generation,
                root: root.to_owned(),
                host: None,
                sources: sources.map(|s| root.join(s)).to_vec(),
            }));
            let err = app.file_clipboard("files.paste").unwrap_err();
            assert!(err.to_string().contains(reason), "{err}");
            assert!(app.can_paste_files());
        }
    }

    #[test]
    fn untitled_first_save_checks_the_buffer_root_and_destination_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new_with_root(dir.path());
        let mut editor = EditorPane::new();
        editor.handle_event(&PaneEvent::NewSubTab, &mut Ctx::new());
        editor.insert_text("my draft");
        app.open_in_stack(Box::new(editor));
        for name in [
            "",
            "..",
            "../other",
            "/tmp/x",
            "a/b",
            "a\\b",
            ".git",
            "tab\there",
        ] {
            assert!(app.untitled_target(name).is_err(), "{name:?}");
        }
        let name = "new file.txt";
        let path = dir.path().join(name);
        let approved = app.untitled_target(name).unwrap();
        app.workspace_generation += 1;
        assert!(app.confirm_new_file(approved).is_err());
        let approved = app.untitled_target(name).unwrap();
        app.execute("subtab.new", vec![]).unwrap();
        assert!(app.confirm_new_file(approved).is_err());
        app.execute("subtab.prev", vec![]).unwrap();
        let approved = app.untitled_target(name).unwrap();
        app.handle_paste("!");
        assert!(app.confirm_new_file(approved).is_err());
        let approved = app.untitled_target(name).unwrap();
        app.session_place = Some(("host".into(), "/srv".into()));
        assert!(app.confirm_new_file(approved).is_err());
        app.session_place = None;
        assert!(!path.exists());
        let approved = app.untitled_target(name).unwrap();
        std::fs::write(&path, "external").unwrap();
        assert!(app.confirm_new_file(approved).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "external");
        let (_, tab) = app.untitled_editor().unwrap();
        assert!(tab.dirty());
        assert_eq!(tab.rope.to_string(), "my draft!");
        std::fs::remove_file(&path).unwrap();
        app.run_cmdline("editor save-new 'new file.txt'");
        assert!(crate::confirm::asked(&app).contains(name));
        app.answer_confirm(false);
        assert!(!path.exists());
        app.run_cmdline("editor save-new 'new file.txt'");
        app.answer_confirm(true);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "my draft!");
        assert!(app.unsaved_files().is_empty());
        assert!(app.untitled_editor().is_err());
    }

    #[test]
    fn host_paths_are_not_cache_paths() {
        let root = Path::new("cache");
        let path = root.join("src/it's 一.rs");
        let format =
            |kind| path_text(root, &path, Some(("dev@box", "/srv/", false)), kind).unwrap();
        assert_eq!(format("ssh"), "dev@box:/srv/src/it's 一.rs");
        assert_eq!(format("relative"), "src/it's 一.rs");
        assert_eq!(format("shell"), "'/srv/src/it'\\''s 一.rs'");
        assert_eq!(format("stem"), "it's 一");
        assert_eq!(format("parent"), "/srv/src");
        let win = Some(("user@box", r"C:\", true));
        assert_eq!(
            path_text(root, &root.join("file"), win, "parent").unwrap(),
            "C:/"
        );
        assert_eq!(
            path_text(root, &path, win, "shell").unwrap(),
            "'C:/src/it''s 一.rs'"
        );
    }
}
