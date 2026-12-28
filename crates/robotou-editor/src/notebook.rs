//! A cell view of the editor's own nbformat 4 buffer. The JSON remains the
//! single source of truth for undo, dirty tracking, conflicts and remote saves.
use super::*;
use robotou_core::i18n::tr;
use serde_json::json;
mod engine;
use engine::Engine;
#[cfg(unix)]
mod jx;
mod kernel;
mod view;

pub(crate) struct Notebook {
    doc: Value,
    version: u64,
    selected: usize,
    pub(super) raw: bool,
    pub(super) editor: Option<EditorPane>,
    kernel: Option<kernel::Kernel>,
    choosing: Option<usize>,
    running: Option<usize>,
    pending: Option<(String, Vec<String>)>,
    all: bool,
    advance: bool,
    layout: view::Layout,
}

impl std::fmt::Debug for Notebook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Notebook")
            .field("selected", &self.selected)
            .finish_non_exhaustive()
    }
}

fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter_map(Value::as_str).collect(),
        _ => String::new(),
    }
}

const ACTIONS: &[(&str, &str, &str)] = &[
    ("r", "Run cell", "notebook.run"),
    ("a", "Run all cells", "notebook.all"),
    ("x", "Stop and reset kernel", "notebook.stop"),
    ("l", "Choose notebook kernel", "notebook.kernel"),
    ("Enter", "Edit cell", "notebook.edit"),
    ("n", "Insert code cell", "notebook.code"),
    ("m", "Insert Markdown cell", "notebook.markdown"),
    ("Delete", "Delete cell", "notebook.delete"),
    ("c", "Clear cell output", "notebook.clear"),
    ("s", "Notebook JSON", "notebook.source"),
    ("Ctrl+S", "save", "editor.save"),
];

impl Notebook {
    pub(crate) fn open(path: Option<&Path>, source: &str) -> Option<Box<Self>> {
        if !path?.extension()?.eq_ignore_ascii_case("ipynb") {
            return None;
        }
        let doc = Self::parse(source)?;
        Some(Box::new(Self {
            doc,
            version: 0,
            selected: 0,
            raw: false,
            editor: None,
            kernel: None,
            choosing: None,
            running: None,
            pending: None,
            all: false,
            advance: false,
            layout: Default::default(),
        }))
    }

    fn parse(source: &str) -> Option<Value> {
        if source.trim().is_empty() {
            // A new file stays clean until its first actual cell change.
            return Some(json!({"nbformat":4,"nbformat_minor":5,"metadata":{
                "kernelspec":{"display_name":"Python 3","language":"python","name":"python3"}
            },"cells":[]}));
        }
        let doc: Value = serde_json::from_str(source.trim_start_matches('\u{feff}')).ok()?;
        if (!doc["metadata"].is_null() && !doc["metadata"].is_object())
            || doc["nbformat"] != 4
            || !doc["cells"].as_array()?.iter().all(|cell| {
                cell["cell_type"].is_string()
                    && (cell["source"].is_string()
                        || cell["source"]
                            .as_array()
                            .is_some_and(|parts| parts.iter().all(Value::is_string)))
            })
        {
            return None;
        }
        Some(doc)
    }

    fn cells(&self) -> &[Value] {
        self.doc["cells"].as_array().unwrap()
    }
    fn cell(&self) -> &Value {
        &self.doc["cells"][self.selected]
    }
    fn select(&mut self, index: usize) {
        self.selected = index.min(self.cells().len().saturating_sub(1));
        self.layout.reveal = true;
    }
    fn stop(&mut self) {
        self.running = None;
        self.choosing = None;
        self.pending = None;
        self.kernel = None;
    }
    fn refresh(&mut self, buf: &Buffer) {
        if self.version == buf.version() || self.raw {
            return;
        }
        self.stop();
        self.editor = None;
        if let Some(doc) = Self::parse(&buf.rope.to_string()) {
            self.doc = doc;
            self.version = buf.version();
            self.layout = Default::default();
            self.select(self.selected);
        } else {
            self.raw = true;
        }
    }

    // Reuse the editor's publication guard, history and explicit save policy.
    fn commit(&mut self, buf: &mut Buffer, ctx: &mut Ctx) -> bool {
        let mut source = serde_json::to_string_pretty(&self.doc).unwrap();
        source.push('\n');
        let fits = source.len() as u64 <= buffer::MAX_FILE_BYTES;
        if !fits || buf.read_only || buf.replace_text(&source).is_err() {
            ctx.alert(if !fits {
                t!("Notebook exceeds the editor size limit.")
            } else {
                t!("Notebook change refused. Try again.")
            });
            self.doc = Self::parse(&buf.rope.to_string()).unwrap();
            self.editor = None;
            self.stop();
            self.select(self.selected);
            return false;
        }
        self.version = buf.version();
        self.layout.invalidate();
        true
    }

    pub(super) fn edit(
        &mut self,
        buf: &mut Buffer,
        ctx: &mut Ctx,
        action: impl FnOnce(&mut EditorPane, &mut Ctx),
    ) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        let version = editor.buffers[0].version();
        action(editor, ctx);
        if editor.buffers[0].version() != version {
            self.doc["cells"][self.selected]["source"] =
                Value::String(editor.buffers[0].rope.to_string());
            self.commit(buf, ctx);
        }
    }

    fn insert(&mut self, code: bool, buf: &mut Buffer, ctx: &mut Ctx) {
        let index = (self.selected + 1).min(self.cells().len());
        let mut cell = if code {
            json!({"cell_type":"code","source":"","metadata":{},"outputs":[],"execution_count":null})
        } else {
            json!({"cell_type":"markdown","source":"","metadata":{}})
        };
        if self.doc["nbformat_minor"].as_u64().unwrap_or_default() >= 5 {
            let mut serial = buf.edit_epoch();
            loop {
                let id = format!("rt-{:x}-{serial:x}", buf.identity());
                if !self.cells().iter().any(|c| c["id"] == id) {
                    cell["id"] = id.into();
                    break;
                }
                serial += 1;
            }
        }
        self.doc["cells"]
            .as_array_mut()
            .unwrap()
            .insert(index, cell);
        if self.commit(buf, ctx) {
            self.select(index);
            self.begin_edit();
        }
    }

    fn begin_edit(&mut self) {
        if self.cells().is_empty() {
            return;
        }
        let name = match self.cell()["cell_type"].as_str() {
            Some("code") if self.engine() == Some(Engine::Python) => "cell.py",
            Some("code") if self.engine().is_some() => "cell.js",
            Some("markdown") => "cell.md",
            _ => "cell.txt",
        };
        self.editor = Some(EditorPane::draft(name, &text(&self.cell()["source"])));
    }
    fn engine(&self) -> Option<Engine> {
        Engine::detect(&self.doc["metadata"])
    }

    fn start(&mut self, index: usize, buf: &Buffer) -> Result<(), String> {
        let dir = buf
            .path
            .as_deref()
            .and_then(Path::parent)
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if self.kernel.is_none() {
            self.kernel = Some(kernel::Kernel::start(
                dir,
                self.engine().ok_or_else(|| t!("Choose notebook kernel"))?,
            )?);
        }
        let source = text(&self.cells()[index]["source"]);
        self.kernel.as_mut().unwrap().run(source, dir)?;
        self.running = Some(index);
        self.select(index);
        Ok(())
    }

    pub(super) fn tick(&mut self, buf: &mut Buffer, ctx: &mut Ctx) -> bool {
        let Some(index) = self.running else {
            return false;
        };
        let result = match self.kernel.as_ref().unwrap().poll() {
            Ok(Some(value)) => value,
            Ok(None) => return false,
            Err(err) => {
                self.stop();
                ctx.alert(err);
                return true;
            }
        };
        self.running = None;
        if result["reset"] == true {
            self.stop();
        }
        let failed = result["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["output_type"] == "error");
        let cell = &mut self.doc["cells"][index];
        cell["outputs"] = result["outputs"].clone();
        cell["execution_count"] = result["execution_count"].clone();
        if self.commit(buf, ctx) && !failed {
            if self.all {
                if let Some(next) = self.next_code(index + 1) {
                    if let Err(err) = self.start(next, buf) {
                        self.stop();
                        ctx.alert(err);
                    }
                }
            } else if self.advance {
                self.select(index + 1);
            }
        }
        true
    }

    fn next_code(&self, from: usize) -> Option<usize> {
        (from..self.cells().len()).find(|&i| self.cells()[i]["cell_type"] == "code")
    }

    fn command(&mut self, id: &str, args: &[String], buf: &mut Buffer, ctx: &mut Ctx) {
        if id == "notebook.stop" {
            self.stop();
            ctx.notify(t!("Kernel stopped."));
            return;
        }
        if self.running.is_some() {
            ctx.notify(t!("A cell is running. Stop it first."));
            return;
        }
        self.choosing = None;
        if id == "notebook.source" {
            self.editor = None;
            self.raw = !self.raw;
            if !self.raw {
                self.refresh(buf);
                if self.raw {
                    ctx.notify(t!("Invalid nbformat 4 notebook. Check the JSON."));
                }
            }
            return;
        }
        if id == "notebook.done" {
            self.editor = None;
            return;
        }
        if self.raw || buf.read_only {
            return;
        }
        self.editor = None;
        if id == "notebook.kernel" {
            self.choosing = Some(
                Engine::ALL
                    .iter()
                    .position(|e| Some(*e) == self.engine())
                    .unwrap_or(0),
            );
            return;
        }
        if let Some(engine) = Engine::ALL.into_iter().find(|e| e.choice() == id) {
            if Some(engine) != self.engine() {
                self.stop();
                engine.apply(&mut self.doc);
                self.commit(buf, ctx);
            }
            return;
        }
        match id {
            "notebook.edit" => self.begin_edit(),
            "notebook.code" | "notebook.markdown" => self.insert(id == "notebook.code", buf, ctx),
            "notebook.clear" if self.cell()["cell_type"] == "code" => {
                let cell = &mut self.doc["cells"][self.selected];
                cell["outputs"] = json!([]);
                cell["execution_count"] = Value::Null;
                self.commit(buf, ctx);
            }
            "notebook.delete" | "notebook.run" | "notebook.all" | "notebook.next" => {
                let delete = id == "notebook.delete";
                let all = id == "notebook.all";
                let index = if all {
                    self.next_code(0)
                } else if !self.cells().is_empty() && (delete || self.cell()["cell_type"] == "code")
                {
                    Some(self.selected)
                } else {
                    None
                };
                let Some(index) = index else {
                    if id == "notebook.next" {
                        self.select(self.selected + 1);
                    } else {
                        ctx.notify(t!("Select a code cell first."));
                    }
                    return;
                };
                if !delete && (buf.remote_copy || self.engine().is_none()) {
                    ctx.notify(if buf.remote_copy {
                        t!("Execution requires a local notebook.")
                    } else {
                        t!("Unsupported kernel. Choose a notebook kernel first.")
                    });
                    return;
                }
                let kernel = self.engine().map_or("", Engine::title);
                let path = buf
                    .path
                    .as_deref()
                    .unwrap_or(Path::new("."))
                    .display()
                    .to_string();
                let token = vec![
                    buf.identity().to_string(),
                    buf.version().to_string(),
                    index.to_string(),
                    path.clone(),
                ];
                if args.is_empty() {
                    self.pending = Some((id.to_owned(), token.clone()));
                    ctx.confirm(robotou_core::Confirm {
                        title: if delete { t!("Delete cell?") } else if all { t!("Run all cells?") } else { t!("Run cell?") },
                        message: if delete { t!("Remove the source and outputs of this cell.") }
                            else { t!("{kernel} runs locally with your permissions. Only run code you trust.", kernel) },
                        items: vec![path, if all { t!("All code cells in order") } else { format!("#{}",index+1) }],
                        yes: if delete {t!("Delete cell")} else {t!("Run {kernel}",kernel)},
                        command: id.into(), args: token,
                    });
                } else if self
                    .pending
                    .take()
                    .is_some_and(|(command, snapshot)| command == id && snapshot == token)
                    && args.strip_suffix(&[robotou_core::CONFIRMED.to_owned()])
                        == Some(token.as_slice())
                {
                    if delete {
                        self.doc["cells"].as_array_mut().unwrap().remove(index);
                        self.select(index);
                        self.commit(buf, ctx);
                    } else {
                        self.all = all;
                        self.advance = id == "notebook.next";
                        if let Err(err) = self.start(index, buf) {
                            self.stop();
                            ctx.alert(err);
                        }
                    }
                } else {
                    ctx.notify(t!("Notebook changed. Try again."));
                }
            }
            _ => {}
        }
    }
}

impl Buffer {
    pub(super) fn with_book<T>(
        &mut self,
        action: impl FnOnce(&mut Notebook, &mut Self) -> T,
    ) -> Option<T> {
        let mut book = self.notebook.take()?;
        book.refresh(self);
        let result = action(&mut book, self);
        self.notebook = Some(book);
        Some(result)
    }
}

impl EditorPane {
    pub(super) fn book(&self) -> Option<&Notebook> {
        self.active_buffer()?.notebook.as_deref()
    }
    pub(super) fn notebook_menu(&self) -> Option<Vec<MenuItem>> {
        let book = self.book()?;
        if book.raw || book.editor.is_some() {
            return None;
        }
        Some(
            ACTIONS
                .iter()
                .map(|&(key, label, cmd)| MenuItem {
                    key: key.to_owned(),
                    label: label.to_owned(),
                    command: cmd.into(),
                })
                .collect(),
        )
    }
    pub(super) fn notebook_hints(&self) -> Option<Vec<(String, String)>> {
        let b = self.book()?;
        let keys = if b.choosing.is_some() {
            vec![
                ("←→", "Choose notebook kernel"),
                ("Enter", "Confirm kernel"),
                ("Esc", "cancel"),
            ]
        } else if b.raw {
            vec![("Esc", "Notebook view")]
        } else if b.editor.is_some() {
            vec![
                ("Esc", "Finish cell"),
                ("Ctrl+S", "save"),
                ("Shift+Enter", "Run cell and advance"),
            ]
        } else if b.running.is_some() {
            vec![("x", "Stop and reset kernel")]
        } else {
            ACTIONS.iter().map(|&(k, l, _)| (k, l)).collect()
        };
        Some(
            keys.into_iter()
                .map(|(k, l)| (k.to_owned(), l.to_owned()))
                .collect(),
        )
    }
    pub(super) fn notebook_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Option<Handled> {
        let b = self.book()?;
        use KeyCode::*;
        if let Some(index) = b.choosing {
            let len = Engine::ALL.len();
            let choice = match key.code {
                Left | Up | BackTab => Some((index + len - 1) % len),
                Right | Down | Tab => Some((index + 1) % len),
                Esc => None,
                Enter => {
                    self.notebook_command(Engine::ALL[index].choice(), &[], ctx);
                    return Some(Handled::Yes);
                }
                _ => Some(index),
            };
            self.buffers[self.active]
                .notebook
                .as_mut()
                .unwrap()
                .choosing = choice;
            return Some(Handled::Yes);
        }
        if b.raw {
            if key.code != Esc {
                return None;
            }
            self.notebook_command("notebook.source", &[], ctx);
            return Some(Handled::Yes);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == Char('s') {
            return None;
        }
        if key.modifiers == KeyModifiers::SHIFT && key.code == Enter {
            self.notebook_command("notebook.next", &[], ctx);
        } else if b.editor.is_some() {
            self.buffers[self.active].with_book(|b, buf| {
                if key.code == Esc {
                    b.editor = None;
                } else {
                    b.edit(buf, ctx, |ed, ctx| {
                        ed.handle_key(key, ctx);
                    });
                }
            });
        } else if key.modifiers.contains(KeyModifiers::CONTROL) {
            if matches!(key.code, Char('z' | 'Z')) && b.running.is_none() {
                return None;
            }
            if key.code == Char('c') {
                self.notebook_command("editor.copy", &[], ctx);
            }
        } else {
            let cmd = match key.code {
                Char('l') => "notebook.kernel",
                Char('r') => "notebook.run",
                Char('a') => "notebook.all",
                Char('x') => "notebook.stop",
                Esc if b.running.is_some() => "notebook.stop",
                Enter => "notebook.edit",
                Char('n') => "notebook.code",
                Char('m') => "notebook.markdown",
                Delete => "notebook.delete",
                Char('c') => "notebook.clear",
                Char('s') => "notebook.source",
                _ => {
                    self.buffers[self.active].with_book(|b, _| match key.code {
                        Up | BackTab | Char('k') => b.select(b.selected.saturating_sub(1)),
                        Down | Tab | Char('j') => b.select(b.selected + 1),
                        Home => b.select(0),
                        End => b.select(usize::MAX),
                        PageUp | PageDown => b.layout.page(key.code == PageUp),
                        _ => {}
                    });
                    return Some(Handled::Yes);
                }
            };
            if key.kind != ratatui::crossterm::event::KeyEventKind::Repeat {
                self.notebook_command(cmd, &[], ctx);
            }
        }
        Some(Handled::Yes)
    }

    pub(super) fn notebook_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> bool {
        if self.book().is_none_or(|b| b.raw) {
            return false;
        }
        self.buffers[self.active].with_book(|b, buf| {
            if ev.row == 0 {
                if ev.kind == MouseEventKind::Down(MouseButton::Left) {
                    if let Some(cmd) = b.layout.button(ev.column) {
                        b.command(cmd, &[], buf, ctx);
                    }
                }
            } else if b.choosing.is_some() {
                if matches!(ev.kind, MouseEventKind::Down(_)) {
                    b.choosing = None;
                }
            } else if let Some(edit) = &mut b.editor {
                edit.handle_mouse(
                    MouseEvent {
                        row: ev.row - 1,
                        ..ev
                    },
                    ctx,
                );
            } else {
                match ev.kind {
                    MouseEventKind::Down(_) => {
                        if let Some(i) = b.layout.hit(ev.row) {
                            b.selected = i;
                            if ctx.double_click() {
                                b.command("notebook.edit", &[], buf, ctx);
                            }
                        }
                    }
                    MouseEventKind::ScrollDown => b.layout.scroll(3),
                    MouseEventKind::ScrollUp => b.layout.scroll(-3),
                    _ => {}
                }
            }
        });
        true
    }

    pub(super) fn notebook_command(&mut self, id: &str, args: &[String], ctx: &mut Ctx) -> bool {
        let Some(book) = self.book() else {
            return false;
        };
        if id.starts_with("notebook.") {
            if id == "notebook.source" {
                self.close_popups();
            }
            self.buffers[self.active].with_book(|b, buf| b.command(id, args, buf, ctx));
            return true;
        }
        if book.raw {
            return false;
        }
        match id {
            "editor.copy" if book.editor.is_none() => {
                let value = text(&book.cell()["source"]);
                self.clipboard.set(&value);
            }
            "editor.undo" | "editor.redo" if book.editor.is_none() => {
                return book.running.is_some()
            }
            "editor.insert_text"
            | "editor.cut"
            | "editor.copy"
            | "editor.paste"
            | "editor.select_all"
            | "editor.toggle_comment"
            | "editor.duplicate_line"
            | "editor.undo"
            | "editor.redo"
            | "editor.find"
            | "editor.find_next"
            | "editor.find_prev"
            | "editor.replace"
            | "editor.goto_line" => {
                self.buffers[self.active].with_book(|b, buf| {
                    b.edit(buf, ctx, |ed, ctx| {
                        ed.run_command(id, args, ctx);
                    })
                });
                if self.book().is_some_and(|b| !b.raw && b.editor.is_none())
                    && matches!(id, "editor.find" | "editor.replace" | "editor.goto_line")
                {
                    self.notebook_command("notebook.source", &[], ctx);
                    return false;
                }
            }
            "editor.open_url"
            | "editor.cursor_next_match"
            | "editor.cursor_remove_last"
            | "editor.cursor_all_matches"
            | "editor.cursor_above"
            | "editor.cursor_below" => {}
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests;
