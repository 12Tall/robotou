use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use robotou_core::t;
use robotou_core::workspace_fs::FileSystemBackend;
use robotou_lsp::process::Started;

use super::pane::PreviewPane;
use super::tools::direct_spawner;

pub(super) type Spawn = Arc<dyn Fn(&[String], &Path) -> io::Result<Started> + Send + Sync>;
pub(super) type ReadFile = Arc<dyn Fn(u64) -> io::Result<Vec<u8>> + Send + Sync>;

#[derive(Clone)]
pub(super) struct Source {
    pub path: PathBuf,
    /// Path passed to programs on the machine that owns the file.
    pub tool_path: String,
    pub cwd: PathBuf,
    pub primary: Spawn,
    pub local: Spawn,
    pub read: ReadFile,
    pub size: Option<u64>,
    pub remote: bool,
    pub unsaved: bool,
}

impl Source {
    pub fn local(path: PathBuf, spawn: Spawn) -> Self {
        let read_path = path.clone();
        let cwd = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        let size = std::fs::metadata(&path).map(|metadata| metadata.len()).ok();
        Self {
            tool_path: path.to_string_lossy().into_owned(),
            path,
            cwd,
            primary: Arc::clone(&spawn),
            local: spawn,
            read: Arc::new(move |limit| read_limited(&read_path, limit)),
            size,
            remote: false,
            unsaved: false,
        }
    }
}

pub(super) fn read_limited(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let meta = std::fs::metadata(path)?;
    if meta.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("{} is over the {} MiB limit", path.display(), limit >> 20),
        ));
    }
    use std::io::Read;
    let mut data = Vec::new();
    std::fs::File::open(path)?
        .take(limit.saturating_add(1))
        .read_to_end(&mut data)?;
    if data.len() as u64 > limit {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(data)
}

impl crate::app::App {
    fn local_preview_spawn(&self) -> Spawn {
        match self.local_link.clone() {
            Some(link) => Arc::new(move |argv, cwd| {
                robotou_remote::server_process::start_here(&link, argv, cwd)
            }),
            None => direct_spawner(None),
        }
    }

    pub(super) fn preview_path(&self, args: &[String]) -> Result<PathBuf, String> {
        if !args.is_empty() {
            let path = PathBuf::from(args.join(" "));
            return Ok(if path.is_absolute() {
                path
            } else {
                self.files_root().join(path)
            });
        }
        self.panes
            .get(&self.focused_id())
            .and_then(|pane| pane.active_file().map(|(path, _)| path))
            .ok_or_else(|| t!("focus a file or give its path"))
    }

    fn preview_source(&self, path: PathBuf) -> Result<Source, String> {
        let local_spawn = self.local_preview_spawn();
        if let Some(workspace) = &self.remote.workspace {
            if let Some((local, rel)) = workspace.copies.target(&path) {
                let link = workspace
                    .host_link()
                    .ok_or_else(|| t!("no connection to the host's robotou server"))?;
                let root = workspace.root.clone();
                let windows = workspace.windows;
                let host_file = format!(
                    "{}/{}",
                    root.trim_end_matches('/'),
                    rel.as_str().trim_start_matches('/')
                );
                let tool_path = robotou_remote::server_files::host_root(&host_file);
                let host_root = root.clone();
                let primary: Spawn = Arc::new(move |argv, _| {
                    robotou_remote::server_process::start_on_host(&link, argv, &host_root, windows)
                });
                let files = workspace.file_ops.read_files();
                let read_rel = rel.clone();
                let read: ReadFile = Arc::new(move |limit| files.read_file(&read_rel, limit));
                return Ok(Source {
                    path: local,
                    tool_path,
                    cwd: PathBuf::from(&root),
                    primary,
                    local: local_spawn,
                    read,
                    size: None,
                    remote: true,
                    unsaved: false,
                });
            }
        }
        if !path.is_file() {
            return Err(t!("no such file: {path}", path = path.display()));
        }
        Ok(Source::local(path, local_spawn))
    }

    fn open_preview_source(&mut self, mut source: Source) -> Result<(), String> {
        self.focus_preview_editor(&source.path)?;
        source.unsaved = self
            .panes
            .values()
            .flat_map(|pane| pane.unsaved_texts())
            .any(|(path, _)| path == source.path);
        let path = source.path.clone();
        let preview = PreviewPane::new(source, self.preview_settings.clone());
        self.preview_editor_mut(self.focused_id())?
            .show_preview(path, Box::new(preview));
        Ok(())
    }

    pub(crate) fn preview_file_command(&mut self, args: &[String]) -> Result<(), String> {
        let path = self.preview_path(args)?;
        if self.preview_settings.rule(&path).is_none() && Self::desktop_document(&path) {
            return self.preview_document(path);
        }
        let source = self.preview_source(path)?;
        self.open_preview_source(source)?;
        Ok(())
    }

    pub(crate) fn preview_cached_file(&mut self, path: &Path) -> Result<(), String> {
        if !path.is_file() {
            return Err(t!("no such file: {path}", path = path.display()));
        }
        let source = Source::local(path.to_path_buf(), self.local_preview_spawn());
        self.open_preview_source(source)
    }

    pub(crate) fn open_outside_command(&mut self, args: &[String]) -> Result<(), String> {
        if self.outside_job.is_some() {
            return Err(t!("a desktop open is still running"));
        }
        let path = self.preview_path(args)?;
        let read = if let Some(workspace) = &self.remote.workspace {
            workspace.copies.target(&path).map(|(_, rel)| {
                let files = workspace.file_ops.read_files();
                Arc::new(move |limit| files.read_file(&rel, limit)) as ReadFile
            })
        } else {
            None
        };
        self.outside_job = Some(super::outside::open_outside(path, read));
        Ok(())
    }

    pub(crate) fn poll_outside_open(&mut self) -> bool {
        let Some(job) = &self.outside_job else {
            return false;
        };
        match job.rx.try_recv() {
            Ok(Ok((message, keep))) => {
                if let Some(copy) = keep {
                    self.outside_copies.push(copy);
                }
                self.outside_job = None;
                self.notify(message);
                true
            }
            Ok(Err(why)) => {
                self.outside_job = None;
                self.notify(why);
                true
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.outside_job = None;
                true
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => false,
        }
    }
}

#[cfg(test)]
pub(super) fn remote_source(
    path: PathBuf,
    tool_path: String,
    primary: Spawn,
    local: Spawn,
    read: ReadFile,
) -> Source {
    Source {
        path,
        tool_path,
        cwd: PathBuf::from("/host"),
        primary,
        local,
        read,
        size: None,
        remote: true,
        unsaved: false,
    }
}
