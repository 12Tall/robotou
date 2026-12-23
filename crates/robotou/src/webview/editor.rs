//! Only the parent owns the database and the selected row/revision. The
//! editor can request saves of that note only. Nothing goes through argv.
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

fn line(reader: &mut impl BufRead) -> Result<String> {
    // Worst case: each byte of a valid body is a six-byte JSON escape.
    let mut data = String::new();
    reader.take(7 << 20).read_line(&mut data)?;
    ensure!(data.ends_with('\n'));
    Ok(data)
}

fn persist(db: &Connection, key: &mut Option<Key>, note: &Note) -> Result<()> {
    let id = memo::save(db, *key, &note.title, &note.body)?;
    *key = Some(Key(id, key.map_or(1, |old| old.1 + 1)));
    Ok(())
}

pub(crate) fn spawn(root: &Path, mut key: Option<Key>) -> Result<Child> {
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
    let mut command = Command::new(std::env::current_exe()?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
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
        let start = serde_json::json!({"zh":zh,"title":title,"body":body});
        if writeln!(input, "{start}").is_err() {
            return;
        }
        while let Ok(data) = line(&mut output) {
            let Ok(note) = serde_json::from_str::<Note>(&data) else {
                break;
            };
            let answer = match persist(&db, &mut key, &note) {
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
            };
            if writeln!(input, "{}", serde_json::json!(answer)).is_err() {
                break;
            }
        }
    });
    Ok(child)
}

pub(super) fn save_request(note: &str) -> Result<(bool, String)> {
    // Re-encode the request so an IPC message always occupies one line.
    let note: Note = serde_json::from_str(note)?;
    writeln!(io::stdout().lock(), "{}", serde_json::to_string(&note)?)?;
    Ok(serde_json::from_str(&line(&mut io::stdin().lock())?)?)
}

pub(crate) fn run() -> Result<()> {
    let mut data: serde_json::Value = serde_json::from_str(&line(&mut io::stdin().lock())?)?;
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
    let mut bundle = String::new();
    flate2::read::GzDecoder::new(&include_bytes!("../memo/editor/app.js.gz")[..])
        .read_to_string(&mut bundle)?;
    data["markdownCss"] = include_str!("../preview/markdown.css").into();
    let start = format!("{bundle}\n;window.startMemo({data});");
    #[cfg(target_os = "linux")]
    return linux(&title, zh, &start);
    #[cfg(any(windows, target_os = "macos"))]
    return super::portable::editor(&title, zh, start);
}

pub(super) const PAGE: &str = r#"<!doctype html><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'"><body style="background:#10161f"></body>"#;

#[cfg(target_os = "linux")]
fn linux(title: &str, zh: bool, start: &str) -> Result<()> {
    let start = start.to_owned();
    gtk::init()?;
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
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
            if message.body() == "close" {
                window.close();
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
    wry.load_html(PAGE)?;
    gtk::main();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
