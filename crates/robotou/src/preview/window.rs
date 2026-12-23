//! Editor previews. File selection follows one reusable preview tab.
use super::hosts::ReadFile;
#[cfg(any(windows, test))]
use super::FILE_LIMIT;
use robotou_core::{t, PaneId};
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
#[cfg(any(windows, test))]
mod document;
#[cfg(windows)]
mod win32;
#[cfg(windows)]
pub(crate) use win32::run as run_windows;

// WebView2 also forwards keys typed in its PDF page number field.
// Leave ordinary typing and AltGr alone, including the keypad variants.
#[cfg(any(windows, test))]
fn zoom_shortcut(key: u32, ctrl: bool, alt: bool) -> Option<isize> {
    if !ctrl || alt {
        return None;
    }
    match key {
        0x6b | 0xbb => Some(1),  // VK_ADD, VK_OEM_PLUS
        0x6d | 0xbd => Some(-1), // VK_SUBTRACT, VK_OEM_MINUS
        0x30 | 0x60 => Some(0),  // VK_0, VK_NUMPAD0
        _ => None,
    }
}

fn media(path: &Path) -> Result<&'static str, String> {
    if let Some(mime) = robotou_core::links::preview_image_mime(path) {
        return Ok(mime);
    }
    match path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "html" | "htm" => Ok("text/html"),
        "pdf" => Ok("application/pdf"),
        _ => Err(t!(
            "Window preview supports HTML, PNG, JPEG, GIF, WebP, BMP and PDF."
        )),
    }
}

#[derive(Default)]
struct Follow {
    selected: Option<PathBuf>,
    due: Option<Instant>,
    last_poll: Option<Instant>,
}

impl Follow {
    fn changed(&mut self, selected: Option<PathBuf>, now: Instant) {
        if selected == self.selected {
            return;
        }
        self.due = selected
            .as_ref()
            .filter(|path| media(path).is_ok() || crate::app::App::desktop_document(path))
            .map(|_| now + Duration::from_millis(150));
        self.selected = selected;
    }

    fn ready(&mut self, now: Instant, busy: bool) -> Option<PathBuf> {
        if busy || now < self.due? {
            return None;
        }
        self.due = None;
        self.selected.clone()
    }
}

pub(crate) struct Window {
    path: PathBuf,
    pane: PaneId,
    follow: Option<Follow>,
}

// The host can use a different path syntax than the desktop. Convert only
// workspace paths to the names understood by the scoped preview reader.
fn host_image_path(
    root: &str,
    windows: bool,
    printed: &str,
) -> Option<robotou_core::workspace_fs::RelPath> {
    use robotou_core::workspace_fs::RelPath;
    let root = robotou_remote::server_files::host_root(root);
    let normalized;
    let path = if windows {
        normalized = printed.replace('\\', "/");
        &normalized[..]
    } else {
        printed
    };
    let absolute = path.starts_with('/') || (windows && path.as_bytes().get(1) == Some(&b':'));
    let relative = if absolute {
        let root = root.trim_end_matches('/');
        let prefix = path.get(..root.len())?;
        if !(prefix == root || (windows && prefix.eq_ignore_ascii_case(root))) {
            return None;
        }
        path[root.len()..].strip_prefix('/')?
    } else {
        path.strip_prefix("./").unwrap_or(path)
    };
    RelPath::parse(relative).ok().filter(|p| !p.is_root())
}

impl crate::app::App {
    pub(crate) fn preview_window_reader(&mut self, path: &Path) -> Result<ReadFile, String> {
        if self.remote.workspace.is_some() {
            let generation = self.file_web.issue_document().id.0;
            let (permit, relative, platform) =
                self.issue_file_web_preview_permit(generation, path)?;
            let scoped =
                robotou_core::scoped_fs::ScopedPath::parse(Path::new(relative.as_str()), platform)
                    .map_err(|_| t!("Cannot read this file for window preview."))?;
            return Ok(Arc::new(move |limit| {
                permit
                    .read(&scoped, limit)
                    .map(|read| read.bytes)
                    .map_err(io::Error::other)
            }));
        }
        let path = path.to_owned();
        Ok(Arc::new(move |limit| {
            if !path.is_file() {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            super::hosts::read_limited(&path, limit)
        }))
    }

    pub(super) fn window_input_path(&self, path: PathBuf) -> Result<PathBuf, String> {
        if let Some(workspace) = &self.remote.workspace {
            if robotou_core::links::preview_image_mime(&path).is_some()
                && workspace.copies.rel(&path).is_none()
            {
                return host_image_path(
                    &workspace.root,
                    workspace.windows,
                    &path.to_string_lossy(),
                )
                .map(|relative| relative.to_local(workspace.copies.root()))
                .ok_or_else(|| t!("Image path is outside the remote workspace."));
            }
        }
        Ok(if path.is_absolute() {
            path
        } else {
            self.files_root().join(path)
        })
    }

    pub(crate) fn selected_preview_path(&self, args: &[String]) -> Result<(PathBuf, bool), String> {
        let from_files = args.is_empty() && self.focused_id() == self.docks.files;
        let path = if from_files {
            self.panes[&self.docks.files]
                .preview_selection()
                .ok_or_else(|| t!("select a file"))?
        } else if args.is_empty() && self.focused_id() == self.docks.terminal {
            self.panes[&self.docks.terminal]
                .preview_selection()
                .ok_or_else(|| t!("Select an image path in the terminal or provide a path."))?
        } else if !args.is_empty() {
            PathBuf::from(args.join(" "))
        } else {
            self.preview_path(args)?
        };
        let path = if !from_files && (!args.is_empty() || self.focused_id() == self.docks.terminal)
        {
            self.window_input_path(path)?
        } else {
            path
        };
        Ok((path, from_files))
    }
    pub(crate) fn preview_window_command(&mut self, args: &[String]) -> Result<(), String> {
        let (path, from_files) = self.selected_preview_path(args)?;
        self.open_editor_preview(path.clone())?;
        self.preview_window = Some(Window {
            path: path.clone(),
            pane: self.focused_id(),
            follow: from_files.then_some(Follow {
                selected: Some(path),
                ..Default::default()
            }),
        });
        if from_files {
            self.focus_pane(self.docks.files);
            self.notify(t!("Preview follows the selected file."));
        }
        Ok(())
    }
    fn open_editor_preview(&mut self, path: PathBuf) -> Result<(), String> {
        if Self::desktop_document(&path) {
            return self.preview_document(path);
        }
        self.preview_file_command(&[path.to_string_lossy().into_owned()])
    }
    pub(crate) fn toggle_preview_follow(&mut self) -> Result<(), String> {
        let Some(window) = self.preview_window.as_mut() else {
            return self.preview_window_command(&[]);
        };
        if window.follow.take().is_some() {
            self.notify(t!("Preview pinned to the current file."));
        } else {
            window.follow = Some(Follow::default());
            self.notify(t!("Preview follows the selected file."));
        }
        Ok(())
    }

    pub(crate) fn poll_preview_window(&mut self) -> bool {
        let Some(window) = self.preview_window.as_mut() else {
            return false;
        };
        let id = window.pane;
        if !self
            .panes
            .get(&id)
            .is_some_and(|p| p.preview_selection().as_ref() == Some(&window.path))
        {
            self.preview_window = None;
            return false;
        }
        if self.focused_id() != self.docks.files
            || !matches!(self.mode, crate::modes::Mode::Normal)
            || self.modal.is_some()
            || !self.ws.active_tab().layout.contains(id)
        {
            return false;
        }
        let Some(follow) = self.preview_window.as_mut().and_then(|w| w.follow.as_mut()) else {
            return false;
        };
        let now = Instant::now();
        if follow
            .last_poll
            .is_some_and(|at| now.duration_since(at) < Duration::from_millis(40))
        {
            return false;
        }
        follow.last_poll = Some(now);
        follow.changed(self.panes[&self.docks.files].preview_selection(), now);
        let Some(path) = follow.ready(now, false) else {
            return false;
        };
        if let Err(error) = self.open_editor_preview(path.clone()) {
            self.notify(error);
        } else {
            let pane = self.focused_id();
            if let Some(window) = self.preview_window.as_mut() {
                window.pane = pane;
                let old = std::mem::replace(&mut window.path, path);
                if old != window.path {
                    if let Ok(editor) = self.preview_editor_mut(id) {
                        editor.release_preview(&old);
                    }
                }
            }
        }
        self.focus_pane(self.docks.files);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_image_paths_are_relative_to_the_correct_host_root() {
        for (root, windows, path) in [
            ("/srv/web", false, "/srv/web/out/a.png"),
            ("/srv/web", false, "./out/a.png"),
            ("/C:/Repo", true, r"c:\repo\out\a.png"),
            ("/C:/Repo", true, r"out\a.png"),
        ] {
            assert_eq!(
                host_image_path(root, windows, path).unwrap().as_str(),
                "out/a.png"
            );
        }
        for path in [
            "/srv/web2/a.png",
            "/srv/web/../a.png",
            "../out/a.png",
            "/tmp/a.png",
        ] {
            assert!(host_image_path("/srv/web", false, path).is_none());
        }
        assert!(host_image_path("/C:/Repo", true, r"D:\Repo\a.png").is_none());
    }

    #[test]
    fn windows_zoom_leaves_pdf_page_input_and_altgr_alone() {
        for (keys, delta) in [([0x30, 0x60], 0), ([0x6b, 0xbb], 1), ([0x6d, 0xbd], -1)] {
            for key in keys {
                assert_eq!(zoom_shortcut(key, true, false), Some(delta));
                assert_eq!(zoom_shortcut(key, false, false), None);
                assert_eq!(zoom_shortcut(key, true, true), None);
            }
        }
        assert_eq!(zoom_shortcut(0x31, true, false), None);
    }

    #[test]
    fn follow_debounces_and_coalesces_while_busy() {
        let now = Instant::now();
        let later = |ms| now + Duration::from_millis(ms);
        let mut follow = Follow::default();
        follow.changed(Some("a.png".into()), now);
        follow.changed(Some("b.pdf".into()), later(80));
        assert_eq!(follow.ready(later(229), false), None);
        assert_eq!(follow.ready(later(230), true), None);
        follow.changed(Some("c.html".into()), later(240));
        assert_eq!(follow.ready(later(390), false), Some("c.html".into()));
        follow.changed(Some("c.html".into()), later(420));
        assert_eq!(follow.ready(later(600), false), None);
        follow.changed(Some("notes.txt".into()), later(610));
        assert_eq!(follow.ready(later(900), false), None);
        follow.changed(Some("d.png".into()), later(910));
        follow.changed(None, later(930));
        assert_eq!(follow.ready(later(1200), false), None);
    }
}
