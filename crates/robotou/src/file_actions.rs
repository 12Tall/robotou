//! Selection actions shared by the file menu, keys and the command palette.
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};

use anyhow::{bail, Context, Result};
use robotou_core::clipboard::{copied_note, Clipboard};
use robotou_core::scoped_fs::{EndpointPlatform, ScopedPath};
use robotou_core::{t, MenuItem};

use crate::app::App;
use crate::context_menu::ContextMenu;
use crate::modes::Mode;

/// Never feed a cached remote path to a local file operation. Moves are valid only
/// within their originating session and generation, even if a new root has the same name.
pub(crate) enum FileClipboard {
    Local(Vec<String>),
    Cut {
        slot: u64,
        generation: u64,
        source: PathBuf,
    },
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
    pub(crate) fn can_paste_files(&self) -> bool {
        match &self.desk.clipboard {
            Some(FileClipboard::Local(_)) => true,
            Some(FileClipboard::Cut {
                slot, generation, ..
            }) => *slot == self.desk.id && *generation == self.workspace_generation,
            None => false,
        }
    }

    pub(crate) fn file_clipboard(&mut self, id: &str) -> Result<()> {
        use robotou_core::workspace_fs::RelPath;
        let paths = self.panes[&self.docks.files].file_selection();
        let path = paths.first().context(t!("select a file or a folder"))?;
        let root = self.files_root();
        if id == "files.paste" {
            if !self.can_paste_files() {
                bail!(t!("Not available now"));
            }
            match &self.desk.clipboard {
                Some(FileClipboard::Local(sources)) => {
                    return self.execute("files.upload_many", sources.clone())
                }
                Some(FileClipboard::Cut { source, .. }) => {
                    if paths.len() != 1 || path.starts_with(source) {
                        bail!(t!("select a file or a folder"));
                    }
                    let from = RelPath::from_local(&root, source)?.to_string();
                    let into = RelPath::from_local(&root, path)?.to_string();
                    // The move command trims input and parses a separator. Never reinterpret
                    // an unusual leaf name as an option or move a different path instead.
                    if from.trim() != from
                        || into.trim() != into
                        || matches!(from.as_str(), "--into" | "--to")
                    {
                        bail!(t!("Not available now"));
                    }
                    self.execute(
                        "files.move",
                        vec![
                            from,
                            "--into".into(),
                            if into.is_empty() { ".".into() } else { into },
                        ],
                    )?;
                    self.desk.clipboard = None;
                    return Ok(());
                }
                None => unreachable!(),
            }
        }
        if paths.iter().any(|p| p == &root || !p.starts_with(&root)) {
            bail!(t!("select a file or a folder"));
        }
        self.desk.clipboard = Some(if id == "files.cut" && paths.len() == 1 {
            FileClipboard::Cut {
                slot: self.desk.id,
                generation: self.workspace_generation,
                source: path.clone(),
            }
        } else if id == "files.copy" && self.remote.workspace.is_none() {
            let sources = paths
                .iter()
                .map(|p| path_text(&root, p, None, "absolute"))
                .collect::<Result<Vec<_>>>()?;
            FileClipboard::Local(sources)
        } else {
            bail!(t!("Not available now"));
        });
        self.notify(format!(
            "{}: {}",
            if id == "files.cut" {
                t!("Cut")
            } else {
                t!("Copy")
            },
            paths.len()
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
