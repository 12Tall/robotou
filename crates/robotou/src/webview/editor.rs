//! Only the parent owns the memo revision or editor buffer identity. Child
//! requests carry Markdown and scoped resource queries over stdio, never argv.
#[cfg(target_os = "linux")]
mod dock;
mod embedded;
use ratatui::layout::Rect;
const ACTIONS: [&str; 3] = ["subtab.new", "subtab.prev", "subtab.next"];

fn tab_keys(map: &robotou_core::keymap::Keymap) -> serde_json::Value {
    use ratatui::crossterm::event::{KeyCode, KeyModifiers as M};
    let keys: Vec<_> = ACTIONS
        .iter()
        .enumerate()
        .filter_map(|(i, cmd)| {
            let key = map
                .preferred_binding(Some("editor"), |b| b.matches_action(cmd, &[]))?
                .chord;
            if !key.mods.intersects(M::ALT | M::CONTROL) {
                return None;
            }
            let name = match key.code {
                KeyCode::Char(c) if c.is_ascii_alphanumeric() => c.to_ascii_lowercase().to_string(),
                KeyCode::Left => "arrowleft".into(),
                KeyCode::Right => "arrowright".into(),
                KeyCode::PageDown => "pagedown".into(),
                KeyCode::PageUp => "pageup".into(),
                _ => return None,
            };
            Some(serde_json::json!([
                i,
                name,
                key.mods.contains(M::ALT),
                key.mods.contains(M::CONTROL),
                key.mods.contains(M::SHIFT)
            ]))
        })
        .collect();
    keys.into()
}
impl crate::app::App {
    pub(crate) fn position_markdown(
        &mut self,
        window: &std::sync::Arc<winit::window::Window>,
        (cw, ch): (u16, u16),
        padding: u16,
    ) {
        self.markdown_window = std::sync::Arc::downgrade(window);
        #[cfg(target_os = "linux")]
        {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            self.markdown_parent =
                window
                    .window_handle()
                    .ok()
                    .and_then(|handle| match handle.as_raw() {
                        RawWindowHandle::Xlib(x) => u32::try_from(x.window).ok(),
                        RawWindowHandle::Xcb(x) => Some(x.window.get()),
                        _ => None,
                    });
        }
        if self.markdown_edits.is_empty() {
            return;
        }
        let mut edits = std::mem::take(&mut self.markdown_edits);
        let rects = self.pane_rects(self.screen);
        for edit in &mut edits {
            let pane = edit.target.pane;
            let area = rects
                .iter()
                .find(|(id, _)| *id == pane)
                .filter(|_| {
                    !self.desk.parked
                        && self.modal.is_none()
                        && matches!(self.mode, crate::modes::Mode::Normal)
                })
                .filter(|_| {
                    self.preview_editor_mut(pane)
                        .ok()
                        .and_then(|p| p.active_buffer())
                        .is_some_and(|b| b.identity() == edit.target.buffer)
                })
                .map(|(_, r)| {
                    Rect::new(
                        (r.x + 1) * cw,
                        (r.y + 2) * ch + padding,
                        r.width.saturating_sub(2) * cw,
                        r.height.saturating_sub(3) * ch,
                    )
                })
                .filter(|r| r.width > 0 && r.height > 0);
            #[cfg(target_os = "linux")]
            if let Some(dock) = &mut edit.dock {
                let _ = dock.place(area.filter(|_| self.markdown_parent == Some(dock.parent)));
            }
            if let Some(view) = &mut edit.embedded {
                view.place(area);
            }
        }
        self.markdown_edits = edits;
    }
}

use super::*;
use crate::{memo, personal::Key};
#[cfg(target_os = "linux")]
use gtk::{gio, glib};
#[cfg(target_os = "linux")]
use javascriptcore::ValueExt;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use std::{cell::Cell, rc::Rc};
use std::{
    io::{self, BufRead, BufReader, Write},
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};
#[cfg(target_os = "linux")]
use webkit2gtk::LoadEvent;
#[cfg(target_os = "linux")]
use wry::WebViewBuilderExtUnix;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Note {
    title: String,
    body: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase", deny_unknown_fields)]
enum ResourceQuery {
    Images(Vec<String>),
    Browse {},
}

struct Picker {
    files: std::sync::Arc<dyn robotou_core::workspace_fs::FileSystemBackend>,
    base: PathBuf,
}
impl Picker {
    // Only list on explicit request, using the same ignore rules as Files.
    // The child supplies neither a root nor a directory to traverse.
    fn paths(self) -> Vec<String> {
        let mut budget = 512 * 1024;
        robotou_files::project_files(self.files.as_ref(), 4096)
            .into_iter()
            .filter_map(|p| {
                let rel = p
                    .strip_prefix(&self.base)
                    .ok()?
                    .to_str()?
                    .replace('\\', "/");
                if rel.len() > 2048 || rel.chars().any(char::is_control) || rel.len() > budget {
                    return None;
                }
                budget -= rel.len();
                Some(rel)
            })
            .collect()
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum EditorRequest {
    Save(Note),
    Resource(ResourceQuery),
}

// One request and its reply at a time, so replies cannot be mixed up.
fn exchange(request: &impl Serialize) -> Result<String> {
    static PIPE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _turn = PIPE.lock().unwrap_or_else(|e| e.into_inner());
    writeln!(io::stdout().lock(), "{}", serde_json::to_string(request)?)?;
    line(&mut io::stdin().lock())
}

/// Returns false for other messages. `done` runs on a worker thread.
pub(super) fn resource_request(message: &str, done: impl FnOnce(String) + Send + 'static) -> bool {
    if message.len() > 256 * 1024 {
        return false;
    }
    let Ok(query) = serde_json::from_str::<ResourceQuery>(message) else {
        return false;
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    static READING: AtomicBool = AtomicBool::new(false);
    static LISTING: AtomicBool = AtomicBool::new(false);
    let (pending, callback) = match query {
        ResourceQuery::Images(_) => (&READING, "memoImages"),
        ResourceQuery::Browse {} => (&LISTING, "memoPaths"),
    };
    if pending.swap(true, Ordering::AcqRel) {
        return true;
    }
    std::thread::spawn(move || {
        let found = exchange(&query)
            .ok()
            .and_then(|data| serde_json::from_str::<serde_json::Value>(&data).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        pending.store(false, Ordering::Release);
        done(format!("window.{callback}({found})"));
    });
    true
}

fn line(reader: &mut impl BufRead) -> Result<String> {
    // Worst case: each byte of a valid body is a six-byte JSON escape.
    let mut data = String::new();
    reader.take(10 << 20).read_line(&mut data)?;
    ensure!(data.ends_with('\n'));
    Ok(data)
}

fn persist(db: &Connection, key: &mut Option<Key>, note: &Note) -> Result<()> {
    let id = memo::save(db, *key, &note.title, &note.body)?;
    *key = Some(Key(id, key.map_or(1, |old| old.1 + 1)));
    Ok(())
}

pub(crate) fn spawn(
    root: &Path,
    mut key: Option<Key>,
    workspace: Option<std::path::PathBuf>,
) -> Result<Child> {
    let db = Connection::open_with_flags(
        root.join("local.sqlite3"),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(Duration::from_millis(200))?;
    db.execute_batch("PRAGMA trusted_schema=OFF;")?;
    let (title, body): (String, String) = if let Some(Key(id, rev)) = key {
        db.query_row(
            "SELECT title,body FROM memos WHERE id=? AND revision=?",
            [id, rev],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
    } else {
        Default::default()
    };
    let zh = robotou_core::i18n::current().code() == "zh-CN";
    launch(
        title,
        body,
        false,
        #[cfg(target_os = "linux")]
        None,
        workspace.as_deref().map(|root| Picker {
            files: robotou_files::local_files(root),
            base: PathBuf::new(),
        }),
        crate::preview::linked::memo_images(workspace),
        move |note| match persist(&db, &mut key, &note) {
            Ok(()) => (true, if zh { "已保存" } else { "Saved" }.to_owned()),
            Err(e) if e.is::<rusqlite::Error>() => (
                false,
                if zh {
                    "保存失败，内容仍在。"
                } else {
                    "Could not save."
                }
                .to_owned(),
            ),
            Err(e) => (false, e.to_string()),
        },
    )
}
fn launch(
    title: String,
    body: String,
    file: bool,
    #[cfg(target_os = "linux")] socket: Option<dock::Bridge>,
    mut picker: Option<Picker>,
    mut images: crate::preview::linked::EditorImages,
    mut apply: impl FnMut(Note) -> (bool, String) + Send + 'static,
) -> Result<Child> {
    let zh = robotou_core::i18n::current().code() == "zh-CN";
    let mut command = Command::new(std::env::current_exe()?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    #[cfg(target_os = "linux")]
    if let Some(bridge) = &socket {
        command
            .env("GDK_BACKEND", "x11")
            .env("ROBOTOU_EDITOR_SOCKET", bridge.socket.to_string());
    } else {
        command.env_remove("ROBOTOU_EDITOR_SOCKET");
    }
    let mut child = command
        .arg("__memo_v1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    std::thread::spawn(move || {
        let start = serde_json::json!({"zh":zh,"title":title,"body":body,"file":file,"browse":picker.is_some(),"images":images(crate::preview::linked::document_images(&body))});
        #[cfg(target_os = "linux")]
        let start = if let Some(bridge) = &socket {
            let mut start = start;
            start["tabKeys"] = bridge.keys.clone();
            start
        } else {
            start
        };
        if writeln!(input, "{start}").is_err() {
            return;
        }
        while let Ok(data) = line(&mut output) {
            #[cfg(target_os = "linux")]
            if let Some(index) = data
                .trim_end()
                .strip_prefix("tab:")
                .and_then(|n| n.parse::<usize>().ok())
            {
                if let Some(bridge) = &socket {
                    let _ = bridge.nav.try_send(index);
                }
                continue;
            }
            let answer = match serde_json::from_str::<EditorRequest>(&data) {
                Ok(EditorRequest::Save(note)) => serde_json::json!(apply(note)),
                Ok(EditorRequest::Resource(ResourceQuery::Images(urls))) => {
                    serde_json::json!(images(urls))
                }
                Ok(EditorRequest::Resource(ResourceQuery::Browse {})) => {
                    serde_json::json!(picker.take().map(Picker::paths).unwrap_or_default())
                }
                Err(_) => break,
            };
            if writeln!(input, "{answer}").is_err() {
                break;
            }
        }
    });
    Ok(child)
}

pub(super) fn save_request(note: &str) -> Result<(bool, String)> {
    // Re-encode the request so an IPC message always occupies one line.
    let note: Note = serde_json::from_str(note)?;
    Ok(serde_json::from_str(&exchange(&note)?)?)
}

fn script(mut data: serde_json::Value) -> Result<String> {
    let mut bundle = String::new();
    flate2::read::GzDecoder::new(&include_bytes!("../memo/editor/app.js.gz")[..])
        .read_to_string(&mut bundle)?;
    data["markdownCss"] = include_str!("../preview/markdown.css").into();
    let start = format!("{bundle}\n;window.startMemo({data});");
    Ok(start)
}
pub(crate) fn run() -> Result<()> {
    let data: serde_json::Value = serde_json::from_str(&line(&mut io::stdin().lock())?)?;
    let zh = data["zh"] == true;
    let title = data["title"].as_str().context("missing title")?;
    let title = if !title.is_empty() {
        title
    } else if zh {
        "新建备忘录"
    } else {
        "New memo"
    };
    let title = title.to_owned();
    let start = script(data)?;
    #[cfg(target_os = "linux")]
    return linux(&title, zh, &start);
    #[cfg(any(windows, target_os = "macos"))]
    return super::portable::editor(&title, zh, start);
}

pub(super) const PAGE: &str = r#"<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src data:; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'"><body style="background:#10161f"></body>"#;

#[cfg(target_os = "linux")]
fn linux(title: &str, zh: bool, start: &str) -> Result<()> {
    let start = start.to_owned();
    gtk::init()?;
    let socket = std::env::var("ROBOTOU_EDITOR_SOCKET")
        .ok()
        .and_then(|s| s.parse::<u32>().ok());
    let window = match socket {
        Some(id) => gtk::Plug::new(id as i32).upcast::<gtk::Window>(),
        None => gtk::Window::new(gtk::WindowType::Toplevel),
    };
    window.set_title(&format!("{title} · Robotou"));
    window.set_default_size(900, 640);
    window.set_position(gtk::WindowPosition::Center);
    let target = window.downgrade();
    let wry = builder(WebViewBuilder::new())
        .with_navigation_handler(|url| url == "about:blank")
        .with_ipc_handler(move |message| {
            let Some(window) = target.upgrade() else {
                return;
            };
            if socket.is_some() && matches!(message.body().as_str(), "tab:0" | "tab:1" | "tab:2") {
                let _ = writeln!(io::stdout().lock(), "{}", message.body());
                return;
            }
            if socket.is_some() && message.body() == "discard" {
                gtk::main_quit();
                return;
            }
            if socket.is_some() && message.body() == "close" {
                if let Some(web) = window
                    .child()
                    .and_then(|child| child.downcast::<webkit2gtk::WebView>().ok())
                {
                    web.evaluate_javascript(
                        "window.requestMemoClose()",
                        None,
                        None,
                        gio::Cancellable::NONE,
                        |_| {},
                    );
                }
                return;
            }
            if message.body() == "close" {
                window.close();
                return;
            }
            let (tx, rx) = mpsc::channel();
            if resource_request(message.body(), move |script| {
                let _ = tx.send(script);
            }) {
                let target = target.clone();
                glib::timeout_add_local(Duration::from_millis(30), move || {
                    let script = match rx.try_recv() {
                        Ok(script) => script,
                        Err(mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                        Err(_) => return glib::ControlFlow::Break,
                    };
                    if let Some(web) = target
                        .upgrade()
                        .and_then(|window| window.child())
                        .and_then(|child| child.downcast::<webkit2gtk::WebView>().ok())
                    {
                        web.evaluate_javascript(
                            &script,
                            None,
                            None,
                            gio::Cancellable::NONE,
                            |_| {},
                        );
                    }
                    glib::ControlFlow::Break
                });
                return;
            }
            let response = save_request(message.body()).unwrap_or_else(|_| {
                (
                    false,
                    if zh {
                        "无法保存，请复制草稿。"
                    } else {
                        "Save failed. Copy your draft."
                    }
                    .into(),
                )
            });
            if response.0 {
                if let Ok(note) = serde_json::from_str::<Note>(message.body()) {
                    window.set_title(&format!("{} · Robotou", note.title.trim()));
                }
            }
            if let Some(web) = window
                .child()
                .and_then(|child| child.downcast::<webkit2gtk::WebView>().ok())
            {
                web.evaluate_javascript(
                    &format!("window.savedMemo(...{})", serde_json::json!(response)),
                    None,
                    None,
                    gio::Cancellable::NONE,
                    |_| {},
                );
            }
        })
        .build_gtk(&window)?;
    let web = configure(&wry, true)?;
    let started = Cell::new(false);
    web.connect_load_changed(move |web, event| {
        if event == LoadEvent::Finished && !started.replace(true) {
            web.evaluate_javascript(&start, None, None, gio::Cancellable::NONE, |result| {
                if result.is_err() {
                    std::process::exit(1);
                }
            });
        }
    });
    let closing = Rc::new(Cell::new(false));
    let focus_web = web.clone();
    window.connect_delete_event(move |window, _| {
        if closing.replace(true) {
            return glib::Propagation::Stop;
        }
        let closing = closing.clone();
        let window = window.clone();
        web.evaluate_javascript(
            "!!window.memoDirty",
            None,
            None,
            gio::Cancellable::NONE,
            move |value| {
                let dirty = value.map(|x| x.to_boolean()).unwrap_or(true);
                if dirty {
                    let dialog = gtk::MessageDialog::new(
                        Some(&window),
                        gtk::DialogFlags::MODAL,
                        gtk::MessageType::Question,
                        gtk::ButtonsType::None,
                        if zh {
                            "放弃尚未保存的更改？"
                        } else {
                            "Discard unsaved changes?"
                        },
                    );
                    dialog.add_button(
                        if zh { "继续编辑" } else { "Keep editing" },
                        gtk::ResponseType::Cancel,
                    );
                    dialog.add_button(
                        if zh { "放弃修改" } else { "Discard" },
                        gtk::ResponseType::Yes,
                    );
                    dialog.set_default_response(gtk::ResponseType::Cancel);
                    let discard = dialog.run() == gtk::ResponseType::Yes;
                    dialog.close();
                    if !discard {
                        closing.set(false);
                        return;
                    }
                }
                gtk::main_quit();
            },
        );
        glib::Propagation::Stop
    });
    window.show_all();
    if socket.is_some() {
        focus_web.grab_focus();
    }
    wry.load_html(PAGE)?;
    gtk::main();
    Ok(())
}

use robotou_core::{t, Pane};
use std::{path::PathBuf, sync::mpsc};
type Reply = (bool, String);
pub(crate) struct MarkdownEdit {
    #[cfg(target_os = "linux")]
    dock: Option<dock::Dock>,
    child: Option<Child>,
    embedded: Option<embedded::Embedded>,
    target: MarkdownTarget,
    requests: mpsc::Receiver<(String, std::time::Instant, mpsc::Sender<Reply>)>,
}
#[cfg(target_os = "linux")]
impl Drop for MarkdownEdit {
    fn drop(&mut self) {
        let Some(child) = self.child.as_mut() else {
            return;
        };
        if self.dock.is_some() && matches!(child.try_wait(), Ok(None)) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
struct MarkdownTarget {
    pane: robotou_core::PaneId,
    path: PathBuf,
    buffer: u64,
    epoch: u64,
}
impl crate::app::App {
    pub(crate) fn edit_markdown(&mut self, path: PathBuf) -> Result<()> {
        ensure!(
            crate::preview::is_markdown(&path),
            t!("Choose a Markdown file")
        );
        if self.remote.workspace.is_some() {
            return self
                .fetch_markdown_for_edit(&path)
                .map_err(anyhow::Error::msg);
        }
        self.edit_cached_markdown(path)
    }
    pub(crate) fn edit_cached_markdown(&mut self, path: PathBuf) -> Result<()> {
        let remote = self.remote.workspace.is_some();
        self.focus_preview_editor(&path)
            .map_err(anyhow::Error::msg)?;
        self.preview_editor_mut(self.focused_id())
            .map_err(anyhow::Error::msg)?
            .release_preview(&path);
        self.show_in_editor(
            if remote {
                "editor.open_remote_copy"
            } else {
                "editor.open_path"
            },
            vec![path.to_string_lossy().into_owned()],
        );
        let pane = self.focused_id();
        let path = self.remote_copy_path(&path).unwrap_or(path);
        let buf = self
            .preview_editor_mut(pane)
            .map_err(anyhow::Error::msg)?
            .active_buffer()
            .context(t!("Choose a Markdown file"))?;
        ensure!(
            buf.path.as_deref() == Some(path.as_path()) && !buf.read_only,
            t!("Choose a writable Markdown file")
        );
        ensure!(
            buf.rope.len_bytes() <= 1 << 20,
            t!("Visual editing supports up to 1 MiB")
        );
        let (buffer, epoch, body) = (buf.identity(), buf.edit_epoch(), buf.rope.to_string());
        ensure!(
            !self
                .markdown_edits
                .iter()
                .any(|e| e.target.buffer == buffer && e.target.pane == pane),
            t!("Visual editor already open")
        );
        let images = self.editor_images(&path).map_err(anyhow::Error::msg)?;
        let (tx, requests) = mpsc::channel();
        let title = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let picker = path
            .parent()
            .and_then(|parent| parent.strip_prefix(self.files_root()).ok())
            .map(|base| Picker {
                files: self.listed_files(),
                base: base.to_owned(),
            });
        #[cfg(target_os = "linux")]
        let dock = self
            .markdown_parent
            .and_then(|parent| dock::Dock::new(parent).ok());
        let parent = self.markdown_window.upgrade();
        #[cfg(target_os = "linux")]
        let parent = parent.filter(|_| self.markdown_parent.is_none());
        let (child, embedded) = if let Some(parent) = parent {
            let view = embedded::Embedded::new(
                &parent,
                title,
                body,
                picker,
                images,
                tab_keys(&self.keymap),
            )?;
            (None, Some(view))
        } else {
            let child = launch(
                title,
                body,
                true,
                #[cfg(target_os = "linux")]
                dock.as_ref().map(|d| d.bridge(&self.keymap)),
                picker,
                images,
                move |note| {
                    let (out, rx) = mpsc::channel();
                    let _ = tx.send((note.body, std::time::Instant::now(), out));
                    rx.recv_timeout(Duration::from_secs(6)).unwrap_or_else(|_| {
                        (false, t!("Return to the original workspace and try again"))
                    })
                },
            )?;
            (Some(child), None)
        };
        #[cfg(target_os = "linux")]
        let attached = dock.is_some() || embedded.is_some();
        #[cfg(not(target_os = "linux"))]
        let attached = embedded.is_some();
        if attached {
            self.preview_editor_mut(pane)
                .map_err(anyhow::Error::msg)?
                .set_visual_edit(buffer, true);
        }
        self.markdown_edits.push(MarkdownEdit {
            #[cfg(target_os = "linux")]
            dock,
            child,
            embedded,
            target: MarkdownTarget {
                pane,
                path,
                buffer,
                epoch,
            },
            requests,
        });
        Ok(())
    }
    pub(crate) fn poll_markdown_edits(&mut self) -> bool {
        let mut edits = std::mem::take(&mut self.markdown_edits);
        let mut dirty = false;
        let mut navigation = None;
        edits.retain_mut(|edit| {
            #[cfg(target_os = "linux")]
            if let Some(dock) = &mut edit.dock {
                if self.desk.parked {
                    let _ = dock.place(None);
                }
                let _ = dock.poll();
                if let Some(action) = dock.navigation() {
                    if !self.desk.parked
                        && self.focused_id() == edit.target.pane
                        && self.modal.is_none()
                        && matches!(self.mode, crate::modes::Mode::Normal)
                        && self
                            .preview_editor_mut(edit.target.pane)
                            .ok()
                            .and_then(|p| p.active_buffer())
                            .is_some_and(|b| b.identity() == edit.target.buffer)
                    {
                        navigation = Some(action);
                    }
                }
            }
            if let Ok((text, sent, reply)) = edit.requests.try_recv() {
                let result = if sent.elapsed() > Duration::from_secs(5) {
                    (false, t!("Return to the original workspace and try again"))
                } else if text.len() > 1 << 20 {
                    (false, t!("Visual editing supports up to 1 MiB"))
                } else {
                    dirty = true;
                    self.markdown_reply(&mut edit.target, &text)
                };
                let _ = reply.send(result);
            }
            let running = if let Some(view) = &mut edit.embedded {
                if self.desk.parked {
                    view.place(None);
                }
                let active = !self.desk.parked
                    && self.modal.is_none()
                    && self.focused_id() == edit.target.pane
                    && matches!(self.mode, crate::modes::Mode::Normal)
                    && self
                        .preview_editor_mut(edit.target.pane)
                        .ok()
                        .and_then(|p| p.active_buffer())
                        .is_some_and(|b| b.identity() == edit.target.buffer);
                view.poll(active, &mut navigation, &mut dirty, |body| {
                    self.markdown_reply(&mut edit.target, body)
                })
            } else {
                edit.child
                    .as_mut()
                    .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
            };
            #[cfg(target_os = "linux")]
            let attached = edit.dock.is_some() || edit.embedded.is_some();
            #[cfg(not(target_os = "linux"))]
            let attached = edit.embedded.is_some();
            if !running && attached {
                if let Ok(editor) = self.preview_editor_mut(edit.target.pane) {
                    editor.set_visual_edit(edit.target.buffer, false);
                }
            }
            dirty |= !running;
            running
        });
        self.markdown_edits = edits;
        if let Some(action) = navigation {
            self.run_command(action, Vec::new());
            return true;
        }
        dirty
    }
    fn markdown_reply(&mut self, target: &mut MarkdownTarget, body: &str) -> Reply {
        match self.save_markdown(target, body) {
            Ok(true) => (
                true,
                t!("Saved to the workspace copy. Check SSH sync in the main window."),
            ),
            Ok(false) => (true, t!("Saved")),
            Err(message) => (false, message),
        }
    }
    // The normal editor owns encoding, optimistic disk checks and the
    // FileSaved event that queues SSH synchronization. Never force an overwrite.
    fn save_markdown(
        &mut self,
        edit: &mut MarkdownTarget,
        text: &str,
    ) -> std::result::Result<bool, String> {
        self.apply_markdown(edit, text)?;
        let editor = self.preview_editor_mut(edit.pane)?;
        let buffer = editor
            .active_buffer()
            .filter(|b| {
                b.identity() == edit.buffer
                    && b.edit_epoch() == edit.epoch
                    && b.path.as_ref() == Some(&edit.path)
            })
            .ok_or_else(|| {
                t!("Original editor changed or inactive. Check the source before applying.")
            })?;
        let remote = buffer.remote_copy;
        if !buffer.dirty() {
            return Ok(remote);
        }
        let mut ctx = robotou_core::Ctx::new();
        editor.run_command("editor.save", &[], &mut ctx);
        let requests = ctx.take_requests();
        let saved = requests
            .iter()
            .any(|r| matches!(r,robotou_core::pane::Request::FileSaved(p) if p==&edit.path));
        self.process_pane_requests(edit.pane, requests);
        if !saved {
            return Err(t!(
                "Save failed. Check the main editor for conflicts. Your draft is still open."
            ));
        }
        Ok(remote)
    }

    fn apply_markdown(
        &mut self,
        edit: &mut MarkdownTarget,
        text: &str,
    ) -> std::result::Result<(), String> {
        let editor = self.preview_editor_mut(edit.pane)?;
        let valid = editor.active_buffer().is_some_and(|b| {
            b.identity() == edit.buffer
                && b.edit_epoch() == edit.epoch
                && b.path.as_ref() == Some(&edit.path)
        });
        if !valid || editor.preview_selection().is_some() {
            return Err(t!(
                "Original editor changed or inactive. Check the source before applying."
            ));
        }
        let mut ctx = robotou_core::Ctx::new();
        editor
            .apply_peer_text(&edit.path, edit.epoch, text, &mut ctx)
            .ok_or_else(|| t!("Choose a Markdown file"))??;
        edit.epoch = editor.active_buffer().unwrap().edit_epoch();
        self.process_pane_requests(edit.pane, ctx.take_requests());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn visual_edits_only_apply_to_original_unmodified_local_or_remote_buffer() {
        let dir = tempfile::tempdir().unwrap();
        for remote in [false, true] {
            let path = dir.path().join("test.md");
            std::fs::write(&path, "original").unwrap();
            let mut app = crate::app::App::new_with_root(dir.path());
            app.show_in_editor(
                if remote {
                    "editor.open_remote_copy"
                } else {
                    "editor.open_path"
                },
                vec![path.to_string_lossy().into_owned()],
            );
            let pane = app.focused_id();
            let b = app
                .preview_editor_mut(pane)
                .unwrap()
                .active_buffer()
                .unwrap();
            assert_eq!(b.remote_copy, remote);
            let mut target = MarkdownTarget {
                pane,
                path: path.clone(),
                buffer: b.identity(),
                epoch: b.edit_epoch(),
            };
            let stale = target.epoch;
            app.apply_markdown(&mut target, "![a](photo.png)").unwrap();
            app.apply_markdown(&mut target, "[file](doc.md)").unwrap();
            target.epoch = stale;
            assert!(app.apply_markdown(&mut target, "stale").is_err());
            let b = app
                .preview_editor_mut(pane)
                .unwrap()
                .active_buffer()
                .unwrap();
            assert_eq!(b.rope.to_string(), "[file](doc.md)");
            assert_eq!(b.remote_copy, remote);
            assert_eq!(std::fs::read_to_string(path).unwrap(), "original");
        }
    }
    #[test]
    fn picker_scopes_paths_and_rejects_caller_chosen_roots() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("docs/sub")).unwrap();
        for path in ["docs/sub/图 1.png", "docs/notes.md", "outside.md"] {
            std::fs::write(dir.path().join(path), "fixture").unwrap();
        }
        let picker = Picker {
            files: robotou_files::local_files(dir.path()),
            base: "docs".into(),
        };
        assert_eq!(picker.paths(), ["notes.md", "sub/图 1.png"]);
        assert!(serde_json::from_str::<EditorRequest>(r#"{"browse":{"base":".."}}"#).is_err());
        assert!(serde_json::from_str::<EditorRequest>(r#"{"browse":{}}"#).is_ok());
        assert!(serde_json::from_str::<EditorRequest>(r#"{"images":["sub/a.jpg"]}"#).is_ok());
        let mut offline = crate::preview::linked::memo_images(None);
        assert!(offline(vec!["sub/图 1.png".into()]).is_empty());
    }

    #[test]
    fn single_save_checks_disk_and_keeps_the_draft_on_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("single.md");
        std::fs::write(&path, "base").unwrap();
        let mut app = crate::app::App::new_with_root(dir.path());
        app.show_in_editor(
            "editor.open_path",
            vec![path.to_string_lossy().into_owned()],
        );
        let pane = app.focused_id();
        let b = app
            .preview_editor_mut(pane)
            .unwrap()
            .active_buffer()
            .unwrap();
        let mut edit = MarkdownTarget {
            pane,
            path: path.clone(),
            buffer: b.identity(),
            epoch: b.edit_epoch(),
        };
        assert!(!app.save_markdown(&mut edit, "first").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
        std::fs::write(&path, "changed elsewhere").unwrap();
        assert!(app.save_markdown(&mut edit, "second").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "changed elsewhere");
        let b = app
            .preview_editor_mut(pane)
            .unwrap()
            .active_buffer()
            .unwrap();
        assert!(b.dirty());
        assert_eq!(b.rope.to_string(), "second");
    }
    #[test]
    fn version_advances_only_on_success_and_editor_cannot_choose_a_row() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(memo::SCHEMA).unwrap();
        let mut key = None;
        let mut note = Note {
            title: "work".into(),
            body: "original".into(),
        };
        persist(&db, &mut key, &note).unwrap();
        let id = key.unwrap().0;
        note.title.clear();
        assert!(persist(&db, &mut key, &note).is_err());
        note.title = "updated".into();
        persist(&db, &mut key, &note).unwrap();
        db.execute(
            "UPDATE memos SET body='another edit', revision=3 WHERE id=?",
            [id],
        )
        .unwrap();
        assert!(persist(&db, &mut key, &note).is_err());
        assert_eq!(key.unwrap().1, 2);
        assert_eq!(
            db.query_row("SELECT body FROM memos WHERE id=?", [id], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "another edit"
        );
        assert!(serde_json::from_str::<Note>(r#"{"title":"other","body":"","id":2}"#).is_err());
        assert!(line(&mut &b"partial"[..]).is_err());
    }
}
