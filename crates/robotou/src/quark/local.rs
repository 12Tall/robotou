//! Client paths never go through the SSH workspace or its file picker.
use super::*;
use robotou_core::cmdline::expand_home;
use std::{fs, path::Path};

pub(super) struct Local {
    download: Option<Entry>,
    dir: PathBuf,
    names: Vec<String>,
    input: String,
    confirm: Option<PathBuf>,
    pub selected: usize,
}

impl Local {
    fn new(download: Option<Entry>) -> Self {
        Self {
            download,
            dir: expand_home("~"),
            names: Vec::new(),
            input: String::new(),
            confirm: None,
            selected: 0,
        }
    }

    pub fn header(&self) -> String {
        if let Some(file) = &self.confirm {
            return file.display().to_string();
        }
        if !self.input.is_empty() {
            return self.input.clone();
        }
        let action = if self.download.is_some() {
            tr("Download to this machine")
        } else {
            tr("Upload from this machine")
        };
        format!("{action} · {}", self.dir.display())
    }

    pub fn rows(&self, folder: &Folder) -> Vec<String> {
        if self.confirm.is_some() {
            let action = if self.download.is_some() {
                tr("Download to this machine")
            } else {
                tr("Upload")
            };
            return vec![
                action.into(),
                tr("Cancel").into(),
                format!("quark:/{}", folder_path(folder)),
                tr("Existing files are kept.").into(),
            ];
        }
        let mut rows = vec![if let Some(item) = &self.download {
            format!("{}  {}", tr("Download here"), item.name)
        } else {
            tr("Type or paste a local path").into()
        }];
        if !self.input.is_empty() {
            rows[0] = tr("Open path").into();
        }
        rows.push("../".into());
        rows.extend(self.names.iter().cloned());
        rows
    }

    pub fn choose(&mut self, index: usize) {
        self.selected = index.min(if self.confirm.is_some() {
            1
        } else {
            self.names.len() + 1
        });
    }

    pub fn paste(&mut self, text: &str) {
        if self.confirm.is_none()
            && !text.chars().any(char::is_control)
            && self.input.len() + text.len() <= 4096
        {
            self.input.push_str(text);
            self.selected = 0;
        }
    }

    pub fn listed(&mut self, path: PathBuf, entries: Option<Vec<String>>) {
        if let Some(names) = entries {
            self.dir = path;
            self.names = names;
            self.input.clear();
            self.selected = 0;
        } else {
            self.confirm = Some(path);
            self.selected = 0;
        }
    }

    pub fn confirming(&self) -> bool {
        self.confirm.is_some()
    }
}

impl Picker {
    pub(super) fn local_action(&mut self, c: char) {
        if c == 'u' {
            self.open_local(None);
        } else if let Some(&index) = self.matches.get(self.selected) {
            if drive::normal_name(&self.entries[index].name) {
                self.open_local(Some(self.entries[index].clone()));
            } else {
                self.error = Some(Error::Name);
            }
        }
    }

    fn open_local(&mut self, download: Option<Entry>) {
        let local = Local::new(download);
        let task = Task::LocalList(local.dir.clone(), local.download.is_some());
        self.local = Some(local);
        self.start(task);
    }

    pub(super) fn local_key(&mut self, key: KeyEvent) {
        let local = self.local.as_mut().unwrap();
        let once = key.kind == KeyEventKind::Press;
        if self.worker.is_some() {
            if once && key.code == KeyCode::Esc {
                self.worker = None;
                self.progress = None;
                if local.confirm.take().is_some() {
                    self.error = Some(Error::Interrupted);
                } else if local.names.is_empty() {
                    self.local = None;
                }
            }
            return;
        }
        if self.error.is_some() {
            if once && key.code == KeyCode::Esc {
                self.error = None;
                local.confirm = None;
            }
            return;
        }
        match key.code {
            KeyCode::Esc if once => {
                if local.confirm.take().is_none() {
                    if local.input.is_empty() {
                        self.local = None;
                    } else {
                        local.input.clear();
                    }
                }
            }
            KeyCode::Home => local.choose(0),
            KeyCode::End => local.choose(usize::MAX),
            KeyCode::Up | KeyCode::BackTab => local.choose(local.selected.saturating_sub(1)),
            KeyCode::Down | KeyCode::Tab => local.choose(local.selected + 1),
            _ if once
                && (key.code == KeyCode::Enter || robotou_core::keymap::control(&key, 's')) =>
            {
                if let Some(path) = local.confirm.as_ref() {
                    if local.selected == 1 {
                        local.confirm = None;
                        local.selected = 0;
                        return;
                    }
                    let task = match &local.download {
                        Some(item) => Task::Download(item.clone(), path.clone()),
                        None => {
                            if path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .is_some_and(|name| {
                                    self.entries
                                        .iter()
                                        .any(|e| e.name.to_lowercase() == name.to_lowercase())
                                })
                            {
                                self.error = Some(Error::Exists);
                                return;
                            }
                            Task::Upload(self.folder.clone(), path.clone())
                        }
                    };
                    self.start(task);
                    return;
                }
                let path = match local.selected {
                    0 if !local.input.is_empty() => local.dir.join(expand_home(&local.input)),
                    0 => {
                        if let Some(item) = &local.download {
                            local.confirm = Some(local.dir.join(&item.name));
                        }
                        return;
                    }
                    1 => local.dir.parent().unwrap_or(&local.dir).to_owned(),
                    i => local.dir.join(&local.names[i - 2]),
                };
                let folders = local.download.is_some();
                self.start(Task::LocalList(path, folders));
            }
            _ if local.confirm.is_some() => (),
            KeyCode::Backspace if !local.input.is_empty() => {
                local.input.pop();
            }
            KeyCode::Backspace if once => {
                if let Some(parent) = local.dir.parent() {
                    let task = Task::LocalList(parent.to_owned(), local.download.is_some());
                    self.start(task);
                }
            }
            KeyCode::F(5) if once => {
                let task = Task::LocalList(local.dir.clone(), local.download.is_some());
                self.start(task);
            }
            _ if robotou_core::keymap::control(&key, 'u') => local.input.clear(),
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                local.paste(&c.to_string())
            }
            _ => (),
        }
    }
}

pub(super) fn list(path: PathBuf, folders: bool, stop: &AtomicBool) -> Result<Response> {
    let meta = fs::symlink_metadata(&path).map_err(|_| Error::Local)?;
    if !folders && meta.is_file() {
        if meta.len() > drive::MAX_COPY {
            return Err(Error::Limit);
        }
        if !path
            .file_name()
            .and_then(|v| v.to_str())
            .is_some_and(mount::writable_name)
        {
            return Err(Error::Name);
        }
        return Ok(Response::LocalList(path, None));
    }
    if !meta.is_dir() {
        return Err(Error::Local);
    }
    let dir = path.canonicalize().map_err(|_| Error::Local)?;
    let mut names = Vec::new();
    for item in fs::read_dir(&dir).map_err(|_| Error::Local)? {
        if stop.load(Ordering::Acquire) {
            return Err(Error::Interrupted);
        }
        let item = item.map_err(|_| Error::Local)?;
        let Ok(name) = item.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.') || name.chars().any(char::is_control) {
            continue;
        }
        let kind = item.file_type().map_err(|_| Error::Local)?;
        if kind.is_dir() {
            names.push(format!("{name}/"));
        } else if !folders && kind.is_file() {
            names.push(name);
        }
        if names.len() > drive::MAX_ROWS {
            return Err(Error::Limit);
        }
    }
    names.sort_by(|a, b| {
        b.ends_with('/')
            .cmp(&a.ends_with('/'))
            .then_with(|| a.cmp(b))
    });
    Ok(Response::LocalList(dir, Some(names)))
}

pub(super) fn download(
    drive: &dyn Drive,
    item: Entry,
    path: &Path,
    stop: &AtomicBool,
) -> Result<()> {
    #[cfg(unix)]
    use rustix::fs::{renameat_with, RenameFlags, CWD};
    if !drive::normal_name(&item.name) || path.file_name() != Some(item.name.as_ref()) {
        return Err(Error::Name);
    }
    let dir = path.parent().ok_or(Error::Local)?;
    if path.try_exists().map_err(|_| Error::Local)? {
        return Err(Error::Exists);
    }
    // Same filesystem, private staging, and atomic no-replace even for a directory tree.
    let mut builder = tempfile::Builder::new();
    builder.prefix("robotou-download-");
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    let temp = builder.tempdir_in(dir).map_err(|_| Error::Local)?;
    let staged = drive::stage_in(drive, item, stop, temp)?;
    if stop.load(Ordering::Acquire) {
        return Err(Error::Interrupted);
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileW(src: *const u16, dst: *const u16) -> i32;
        }
        let wide = |p: &Path| {
            p.as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<_>>()
        };
        let (src, dst) = (wide(&staged.source), wide(path));
        // SAFETY: both paths remain NUL-terminated and live through this call.
        if unsafe { MoveFileW(src.as_ptr(), dst.as_ptr()) } != 0 {
            return Ok(());
        }
        return Err(
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::AlreadyExists {
                Error::Exists
            } else {
                Error::Local
            },
        );
    }
    #[cfg(unix)]
    renameat_with(CWD, &staged.source, CWD, path, RenameFlags::NOREPLACE).map_err(|e| {
        if e == rustix::io::Errno::EXIST {
            Error::Exists
        } else {
            Error::Local
        }
    })
}
