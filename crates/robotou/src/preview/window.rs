//! Optional desktop companion. Only the owning App can supply file contents.
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{hosts::ReadFile, FILE_LIMIT};
use robotou_core::{i18n, t};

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

#[cfg(windows)]
fn unavailable() -> String {
    t!("Window preview needs a Windows desktop and Microsoft Edge WebView2 Runtime. Try Preview file as text.")
}

#[cfg(not(windows))]
fn unavailable() -> String {
    t!("Window preview needs a Linux desktop, Python 3, GTK 3, Pillow and WebKitGTK 4.1. Try Preview file as text.")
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
    cancel: Option<Arc<AtomicBool>>,
}

impl Follow {
    fn changed(&mut self, selected: Option<PathBuf>, now: Instant) {
        if selected == self.selected {
            return;
        }
        self.cancel_read();
        self.due = selected
            .as_ref()
            .filter(|path| media(path).is_ok())
            .map(|_| now + Duration::from_millis(150));
        self.selected = selected;
    }

    fn cancel_read(&mut self) {
        if let Some(token) = self.cancel.take() {
            token.store(true, Ordering::Release);
        }
    }

    fn ready(&mut self, now: Instant, busy: bool) -> Option<PathBuf> {
        if busy || now < self.due? {
            return None;
        }
        self.due = None;
        self.selected.clone()
    }
}

struct Request {
    path: PathBuf,
    read: ReadFile,
    mime: &'static str,
    buffer: Option<String>,
    cancel: Option<Arc<AtomicBool>>,
}

impl Request {
    fn write(self, out: &mut impl Write) -> io::Result<()> {
        let cancelled = || {
            self.cancel
                .as_ref()
                .is_some_and(|token| token.load(Ordering::Acquire))
        };
        if cancelled() {
            return Ok(());
        }
        let result = match self.buffer {
            Some(text) => Ok(text.into_bytes()),
            None => (self.read)(FILE_LIMIT),
        };
        // Drop stale data or errors before the frame starts. After the header
        // the reader needs the entire payload to keep the pipe in sync.
        if cancelled() {
            return Ok(());
        }
        let data = result?;
        if data.len() as u64 > FILE_LIMIT {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let name = self.path.file_name().unwrap_or_default().to_string_lossy();
        let header = serde_json::json!({"name":name, "mime":self.mime, "size":data.len()});
        writeln!(out, "{header}")?;
        out.write_all(&data)?;
        out.flush()
    }
}

pub(crate) struct Window {
    child: Child,
    requests: Sender<Request>,
    results: Receiver<io::Result<()>>,
    busy: bool,
    follow: Option<Follow>,
}

impl Drop for Window {
    fn drop(&mut self) {
        // Revoke the window even if its file reader is blocked on a lost SSH link.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(windows)]
fn companion() -> Result<Command, String> {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    let exe = std::env::current_exe().map_err(|_| unavailable())?;
    let mut command = Command::new(&exe);
    command
        .args(["__preview_window_v1", i18n::current().code()])
        .current_dir(exe.parent().ok_or_else(unavailable)?)
        .creation_flags(CREATE_NO_WINDOW);
    Ok(command)
}

#[cfg(not(windows))]
fn companion() -> Result<Command, String> {
    if !cfg!(target_os = "linux")
        || (std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none())
    {
        return Err(unavailable());
    }
    let mut command = Command::new("/usr/bin/python3");
    command
        .args([
            "-I",
            "-u",
            "-c",
            include_str!("window.py"),
            i18n::current().code(),
        ])
        .current_dir("/");
    Ok(command)
}

impl Window {
    fn start() -> Result<Self, String> {
        let mut child = companion()?
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| unavailable())?;
        let mut stdin = child.stdin.take().expect("piped");
        let (requests, jobs) = mpsc::channel::<Request>();
        let (tx, results) = mpsc::channel();
        std::thread::spawn(move || {
            for request in jobs {
                if tx.send(request.write(&mut stdin)).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            requests,
            results,
            busy: false,
            follow: None,
        })
    }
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
        self.poll_window_job();
        if self.preview_window.as_ref().is_some_and(|w| w.busy) {
            return Err(t!("Wait for the current preview to load."));
        }
        let (path, from_files) = self.selected_preview_path(args)?;
        let cancel = from_files.then(|| Arc::new(AtomicBool::new(false)));
        self.send_preview(path.clone(), cancel.clone())?;
        self.preview_window.as_mut().unwrap().follow = from_files.then_some(Follow {
            selected: Some(path),
            cancel,
            ..Default::default()
        });
        if from_files {
            self.notify(t!("Preview follows the selected file."));
        }
        Ok(())
    }

    pub(crate) fn toggle_preview_follow(&mut self) -> Result<(), String> {
        self.poll_window_job();
        let window = self
            .preview_window
            .as_mut()
            .ok_or_else(|| t!("Open a separate preview window first."))?;
        if let Some(mut follow) = window.follow.take() {
            follow.cancel_read();
            self.notify(t!("Preview pinned to the current file."));
        } else {
            window.follow = Some(Follow::default());
            self.notify(t!("Preview follows the selected file."));
        }
        Ok(())
    }

    fn send_preview(
        &mut self,
        path: PathBuf,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<(), String> {
        let mime = media(&path)?;
        let read = self.preview_window_reader(&path)?;
        let buffer = if mime == "text/html" {
            self.panes
                .values()
                .find_map(|pane| pane.open_file_text(&path))
        } else {
            None
        };
        if self.preview_window.is_none() {
            self.preview_window = Some(Window::start()?);
        }
        let window = self.preview_window.as_mut().unwrap();
        window
            .requests
            .send(Request {
                path,
                read,
                mime,
                buffer,
                cancel,
            })
            .map_err(|_| unavailable())?;
        window.busy = true;
        Ok(())
    }

    pub(crate) fn poll_preview_window(&mut self) -> bool {
        if self.preview_window.is_none() {
            return false;
        }
        let dirty = self.poll_window_job();
        if self.focused_id() != self.docks.files
            || !matches!(self.mode, crate::modes::Mode::Normal)
            || self.modal.is_some()
        {
            return dirty;
        }
        let Some(window) = self.preview_window.as_mut() else {
            return dirty;
        };
        let Some(follow) = window.follow.as_mut() else {
            return dirty;
        };
        let now = Instant::now();
        if follow
            .last_poll
            .is_some_and(|at| now.duration_since(at) < Duration::from_millis(40))
        {
            return dirty;
        }
        follow.last_poll = Some(now);
        follow.changed(self.panes[&self.docks.files].preview_selection(), now);
        if let Some(path) = follow.ready(now, window.busy) {
            let cancel = Arc::new(AtomicBool::new(false));
            follow.cancel = Some(cancel.clone());
            if let Err(error) = self.send_preview(path, Some(cancel)) {
                self.notify(error);
                return true;
            }
        }
        dirty
    }

    fn poll_window_job(&mut self) -> bool {
        let Some(window) = &mut self.preview_window else {
            return false;
        };
        match window.child.try_wait() {
            Ok(Some(status)) if status.success() => {
                self.preview_window = None;
                return false;
            }
            Ok(None) => (),
            _ => {
                self.preview_window = None;
                self.notify(unavailable());
                return true;
            }
        }
        if let Ok(result) = window.results.try_recv() {
            window.busy = false;
            if let Err(error) = result {
                self.notify(match error.kind() {
                    io::ErrorKind::FileTooLarge => t!("Window preview is limited to 16 MiB."),
                    io::ErrorKind::BrokenPipe => unavailable(),
                    _ => t!("Cannot read this file for window preview."),
                });
                return true;
            }
        }
        false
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

    #[test]
    fn changed_selection_discards_a_slow_read_before_writing_the_header() {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut follow = Follow {
            selected: Some("old.png".into()),
            cancel: Some(cancel.clone()),
            ..Default::default()
        };
        let request = Request {
            path: "old.png".into(),
            mime: "image/png",
            read: Arc::new(|_| Ok(vec![1])),
            buffer: None,
            cancel: Some(cancel),
        };
        follow.changed(Some("new.png".into()), Instant::now());
        let mut bytes = Vec::new();
        request.write(&mut bytes).unwrap();
        assert!(bytes.is_empty());
    }

    #[test]
    fn cancelled_snapshots_and_queued_reads_never_start_a_frame() {
        for buffer in [Some("<p>old draft</p>".into()), None] {
            let request = Request {
                path: "old.html".into(),
                mime: "text/html",
                read: Arc::new(|_| panic!("cancelled job read the file")),
                buffer,
                cancel: Some(Arc::new(AtomicBool::new(true))),
            };
            let mut bytes = Vec::new();
            request.write(&mut bytes).unwrap();
            assert!(bytes.is_empty());
        }
    }

    #[test]
    fn cancelled_inflight_read_suppresses_stale_errors() {
        let cancel = Arc::new(AtomicBool::new(false));
        let request = Request {
            path: "old.pdf".into(),
            mime: "application/pdf",
            cancel: Some(cancel.clone()),
            read: Arc::new(move |_| {
                cancel.store(true, Ordering::Release);
                Err(io::ErrorKind::NotFound.into())
            }),
            buffer: None,
        };
        let mut bytes = Vec::new();
        request.write(&mut bytes).unwrap();
        assert!(bytes.is_empty());
    }

    #[test]
    fn snapshot_precedes_read_and_does_not_disclose_path() {
        let path = PathBuf::from("/host/private/file\n1.HTM");
        let read: ReadFile = Arc::new(|_| panic!("unexpected read"));
        let text = "你好\n<h1>Draft</h1>";
        let mut bytes = Vec::new();
        Request {
            mime: media(&path).unwrap(),
            path,
            read,
            buffer: Some(text.into()),
            cancel: None,
        }
        .write(&mut bytes)
        .unwrap();
        let mut parts = bytes.splitn(2, |b| *b == b'\n');
        let header: serde_json::Value = serde_json::from_slice(parts.next().unwrap()).unwrap();
        assert_eq!(
            header,
            serde_json::json!({"name":"file\n1.HTM","mime":"text/html","size":text.len()})
        );
        assert_eq!(parts.next().unwrap(), text.as_bytes());
    }

    #[test]
    fn bounded_read_rejects_oversize_before_transmission() {
        let path = PathBuf::from("photo.JPEG");
        let read: ReadFile = Arc::new(|limit| {
            assert_eq!(limit, FILE_LIMIT);
            Ok(vec![0; limit as usize + 1])
        });
        let mut bytes = Vec::new();
        let request = Request {
            mime: media(&path).unwrap(),
            path,
            read,
            buffer: None,
            cancel: None,
        };
        assert_eq!(
            request.write(&mut bytes).unwrap_err().kind(),
            io::ErrorKind::FileTooLarge
        );
        assert!(bytes.is_empty());
        assert_eq!(media(Path::new("sheet.PDF")).unwrap(), "application/pdf");
        assert!(media(Path::new("archive.zip")).is_err());
    }
}
