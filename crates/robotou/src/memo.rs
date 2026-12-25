//! Private Markdown notes. Only record IDs are handed to the desktop editor.
//! Never serialize note titles or bodies into workspace or terminal history.
mod browse;
mod organize;
mod preview;
mod related;
mod tree;
use crate::personal::{self, Key};
use anyhow::{ensure, Context, Result};
use ratatui::{
    buffer::Buffer,
    crossterm::event::{
        KeyCode as K, KeyEvent, KeyEventKind, KeyModifiers as M, MouseButton, MouseEvent,
        MouseEventKind,
    },
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget, Wrap},
};
use robotou_addon_api::{AddonId, Registry, ViewId};
use robotou_core::{i18n::tr, t, Ctx, Handled, Pane, PaneKind, ScrollbarRegion};
use rusqlite::{params, Connection};
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

pub fn register(registry: &mut Registry) {
    personal::register_panel(
        registry,
        personal::PanelSpec {
            id: "memo",
            title: "Memos",
            icon: "✎",
            open: "Open Markdown memos",
            command: "memo.open",
            new: "memo.new",
            new_title: "New memo",
            new_slash: "memo new",
        },
        |root| Box::new(Notebook::new(root)),
    );
}

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS memos(
    id INTEGER PRIMARY KEY AUTOINCREMENT,revision INTEGER NOT NULL DEFAULT 1,
    title TEXT NOT NULL,body TEXT NOT NULL,updated INTEGER NOT NULL DEFAULT (unixepoch()));
    CREATE TABLE IF NOT EXISTS folders(id INTEGER PRIMARY KEY AUTOINCREMENT,name TEXT NOT NULL UNIQUE);
    CREATE TABLE IF NOT EXISTS memo_folders(memo INTEGER PRIMARY KEY,folder INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS memo_tags(memo INTEGER NOT NULL,tag TEXT NOT NULL,PRIMARY KEY(memo,tag));
    CREATE TRIGGER IF NOT EXISTS memo_cleanup AFTER DELETE ON memos BEGIN
        DELETE FROM memo_folders WHERE memo=old.id;
        DELETE FROM memo_tags WHERE memo=old.id;
    END;
    CREATE TRIGGER IF NOT EXISTS folder_cleanup AFTER DELETE ON folders BEGIN
        DELETE FROM memo_folders WHERE folder=old.id;
    END;";

const MAX_BODY_BYTES: usize = 1 << 20;

pub(crate) fn validate(title: &str, body: &str) -> Result<()> {
    ensure!(
        !title.trim().is_empty() && !title.chars().any(char::is_control) && title.len() <= 1024,
        "{}",
        tr("Enter a single-line title (up to 1 KiB).")
    );
    ensure!(
        body.len() <= MAX_BODY_BYTES && !body.contains('\0'),
        "{}",
        tr("Memo body must be at most 1 MiB.")
    );
    Ok(())
}

pub(crate) fn save(db: &Connection, key: Option<Key>, title: &str, body: &str) -> Result<i64> {
    validate(title, body)?;
    if let Some(Key(id, revision)) = key {
        personal::changed(db.execute("UPDATE memos SET title=?,body=?,updated=unixepoch(),revision=revision+1 WHERE id=? AND revision=?",
            params![title.trim(),body,id,revision])?)?;
        Ok(id)
    } else {
        db.execute(
            "INSERT INTO memos(title,body) VALUES(?,?)",
            params![title.trim(), body],
        )?;
        Ok(db.last_insert_rowid())
    }
}

#[derive(Default)]
struct Input {
    left: String,
    right: String,
}
impl Input {
    fn edit(&mut self, k: K) {
        match k {
            K::Char(c) if !c.is_control() => self.left.push(c),
            K::Backspace => {
                self.left.pop();
            }
            K::Delete if !self.right.is_empty() => {
                self.right.remove(0);
            }
            K::Left => {
                if let Some(c) = self.left.pop() {
                    self.right.insert(0, c)
                }
            }
            K::Right if !self.right.is_empty() => self.left.push(self.right.remove(0)),
            K::Home | K::End | K::Up | K::Down => {
                let start = self.left.rfind('\n').map_or(0, |i| i + 1);
                let column = self.left[start..].chars().count();
                let end = self.right.find('\n').unwrap_or(self.right.len());
                let at_column = |line: &str| {
                    line.char_indices()
                        .nth(column)
                        .map_or(line.len(), |(i, _)| i)
                };
                match k {
                    K::Home => self.right.insert_str(0, &self.left.split_off(start)),
                    K::End => self.left.extend(self.right.drain(..end)),
                    K::Up if start > 0 => {
                        let prev = self.left[..start - 1]
                            .rsplit('\n')
                            .next()
                            .unwrap_or_default();
                        let target = start - 1 - prev.len() + at_column(prev);
                        self.right.insert_str(0, &self.left.split_off(target));
                    }
                    K::Down if end < self.right.len() => {
                        let next = self.right[end + 1..].split('\n').next().unwrap_or_default();
                        let target = end + 1 + at_column(next);
                        self.left.extend(self.right.drain(..target));
                    }
                    _ => (),
                }
            }
            _ => (),
        }
    }
    fn text(&self) -> String {
        format!("{}{}", self.left, self.right)
    }
    fn shown(&self) -> String {
        format!("{}▏{}", self.left, self.right)
    }
}

enum Mode {
    Related(related::Related),
    Browse,
    Find(Input),
    Delete(Key),
    Source(Option<Key>, Input),
    Organize(organize::Panel),
}
pub(crate) struct Notebook {
    rich: preview::Preview,
    root: Option<PathBuf>,
    db: Option<Connection>,
    mode: Mode,
    rows: Vec<(Key, String, String)>,
    selected: usize,
    first: usize,
    tree: tree::Tree,
    preview: Option<(Key, String)>,
    wrapped: Option<(u16, Vec<Line<'static>>)>,
    expanded: bool,
    layout: browse::Layout,
    offset: usize,
    max_offset: usize,
    filter: String,
    folder: Option<i64>,
    tag: String,
    tags: std::collections::HashMap<i64, String>,
    original: String,
    discard: bool,
    raw: bool,
    note: String,
    check: Instant,
    version: i64,
    hits: Vec<(Rect, K)>,
    editor: Option<(std::process::Child, Option<Key>)>,
}

impl Notebook {
    fn new(root: Option<PathBuf>) -> Self {
        let mut p = Self {
            root,
            db: None,
            mode: Mode::Browse,
            rows: vec![],
            selected: 0,
            first: 0,
            tree: Default::default(),
            preview: None,
            rich: Default::default(),
            wrapped: None,
            expanded: false,
            layout: Default::default(),
            offset: 0,
            max_offset: 0,
            filter: String::new(),
            folder: None,
            tag: String::new(),
            tags: Default::default(),
            original: String::new(),
            discard: false,
            raw: false,
            note: String::new(),
            check: Instant::now(),
            version: -1,
            hits: vec![],
            editor: None,
        };
        p.refresh();
        p
    }
    fn db(&self) -> Result<&Connection> {
        self.db.as_ref().context(tr("No local profile"))
    }
    fn load(&mut self) -> Result<()> {
        if self.db.is_none() {
            self.db = Some(personal::open(
                self.root.as_deref().context(tr("No local profile"))?,
                SCHEMA,
            )?);
        }
        let db = self.db()?;
        let version = db.query_row("PRAGMA data_version", [], |r| r.get(0))?;
        let folders = db
            .prepare("SELECT id,name FROM folders ORDER BY name COLLATE NOCASE,id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut parents = Vec::new();
        let mut stmt=db.prepare(
          "SELECT m.id, m.revision,m.title,strftime('%Y-%m-%d %H:%M',m.updated,'unixepoch','localtime'),
             trim(coalesce(f.name,'') || ' ' || coalesce(group_concat('#'||t.tag,' '),'')),coalesce(f.id,0)
           FROM memos m LEFT JOIN memo_folders mf ON mf.memo=m.id
           LEFT JOIN folders f ON f.id=mf.folder LEFT JOIN memo_tags t ON t.memo=m.id
           WHERE (?1='' OR instr(lower(m.title),lower(?1)) OR instr(lower(m.body),lower(?1)))
           AND (?2 IS NULL OR mf.folder=?2)
           AND (?3='' OR m.id IN (SELECT memo FROM memo_tags WHERE tag=?3))
           GROUP BY m.id ORDER BY m.updated DESC,m.id DESC")?;
        let mut rows = Vec::new();
        let mut tags = std::collections::HashMap::new();
        let mut result = stmt.query(params![self.filter, self.folder, self.tag])?;
        while let Some(r) = result.next()? {
            let key = Key(r.get(0)?, r.get(1)?);
            rows.push((key, r.get(2)?, r.get(3)?));
            tags.insert(key.0, r.get(4)?);
            parents.push(r.get(5)?);
        }
        drop(result);
        drop(stmt);
        self.tags = tags;
        self.version = version;
        let previous = self.rows.get(self.selected).map(|row| row.0 .0);
        self.tree.folders = folders;
        self.tree.parents = parents;
        self.tree.heading = None;
        self.rows = rows;
        if let Some(index) = self.rows.iter().position(|row| Some(row.0 .0) == previous) {
            self.selected = index;
        }
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
        self.rebuild_tree();
        Ok(())
    }
    fn refresh(&mut self) {
        if let Err(error) = self.load() {
            self.rows.clear();
            self.tree = Default::default();
            self.note = error.to_string();
        } else {
            self.note.clear()
        }
        self.load_preview();
        self.hits.clear();
    }
    fn open(&mut self, key: Option<Key>) -> Result<()> {
        self.db()?;
        if robotou_core::graphics::cell_size().is_some() {
            if self.editor.is_some() {
                anyhow::bail!("{}", tr("Finish editing the open memo first."));
            }
            match self.window(key) {
                Ok(child) => {
                    self.editor = Some((child, key));
                    self.note = t!("Editing in the memo window");
                    return Ok(());
                }
                Err(_) => self.note = t!("Rich editor unavailable. Editing Markdown source."),
            }
        }
        self.source(key)
    }
    fn source(&mut self, key: Option<Key>) -> Result<()> {
        let left: String = if let Some(Key(id, rev)) = key {
            self.db()?.query_row(
                "SELECT title||char(10)||body FROM memos WHERE id=? AND revision=?",
                [id, rev],
                |r| r.get(0),
            )?
        } else {
            String::new()
        };
        self.original = left.clone();
        self.discard = false;
        self.raw = true;
        self.mode = Mode::Source(
            key,
            Input {
                left,
                right: String::new(),
            },
        );
        Ok(())
    }
    #[cfg(feature = "desktop")]
    fn window(&self, key: Option<Key>) -> Result<std::process::Child> {
        crate::webview::editor::spawn(
            self.root.as_deref().context(tr("No local profile"))?,
            key,
            self.rich.workspace.clone(),
        )
    }
    #[cfg(not(feature = "desktop"))]
    fn window(&self, _: Option<Key>) -> Result<std::process::Child> {
        anyhow::bail!(
            "{}",
            tr("Rich editor unavailable. Editing Markdown source.")
        )
    }
    fn act(&mut self, k: K) -> Result<()> {
        if matches!(self.mode, Mode::Organize(_)) {
            return self.organize(k);
        }
        if self.discard {
            if !matches!(k, K::Char('y' | 'n') | K::Esc) {
                return Ok(());
            }
            if k == K::Char('y') {
                self.mode = Mode::Browse;
                self.refresh();
            }
            self.discard = false;
            self.note.clear();
            return Ok(());
        }
        match &mut self.mode {
            Mode::Browse => match k {
                K::Char('n') => self.open(None)?,
                K::Enter if self.tree.heading.is_some() => self.tree_key(k),
                K::Enter | K::F(2) if self.tree.heading.is_none() => {
                    if let Some(row) = self.rows.get(self.selected) {
                        self.open(Some(row.0))?
                    }
                }
                K::Char('f') => {
                    self.mode = Mode::Find(Input {
                        left: self.filter.clone(),
                        right: String::new(),
                    })
                }
                K::F(3) | K::F(4) => self.start_organize(k == K::F(3))?,
                K::F(5) => {
                    self.rich.clear();
                    self.refresh()
                }
                K::Char(' ') if self.preview.is_some() => self.expanded = !self.expanded,
                K::Esc if self.expanded => self.expanded = false,
                K::PageUp => self.scroll(-self.layout.page()),
                K::PageDown => self.scroll(self.layout.page()),
                K::Up | K::Down | K::Left | K::Right => self.tree_key(k),
                K::Delete if self.tree.heading.is_none() => {
                    if let Some(row) = self.rows.get(self.selected) {
                        self.mode = Mode::Delete(row.0)
                    }
                }
                K::Esc => {
                    self.filter.clear();
                    self.folder = None;
                    self.tag.clear();
                    self.refresh()
                }
                _ => (),
            },
            Mode::Find(input) => match k {
                K::Enter => {
                    self.filter = input.text();
                    self.rows.clear();
                    self.tree.closed.remove(&0);
                    self.selected = 0;
                    self.mode = Mode::Browse;
                    self.refresh()
                }
                K::Esc => self.mode = Mode::Browse,
                _ => input.edit(k),
            },
            Mode::Delete(Key(id, rev)) => match k {
                K::Char('y') => {
                    let values = [*id, *rev];
                    personal::changed(
                        self.db()?
                            .execute("DELETE FROM memos WHERE id=? AND revision=?", values)?,
                    )?;
                    self.mode = Mode::Browse;
                    self.refresh()
                }
                K::Esc | K::Char('n') => self.mode = Mode::Browse,
                _ => (),
            },
            Mode::Related(_) | Mode::Organize(_) => unreachable!(),
            Mode::Source(key, input) => match k {
                K::F(9) => self.raw = !self.raw,
                K::F(10) => {
                    let key = *key;
                    let draft = input.text();
                    let (title, body) = draft.split_once('\n').unwrap_or((&draft, ""));
                    save(self.db()?, key, title, body)?;
                    if key.is_none() {
                        self.folder = None;
                        self.tag.clear();
                    }
                    self.mode = Mode::Browse;
                    self.filter.clear();
                    self.rows.clear();
                    self.tree.closed.remove(&0);
                    self.selected = 0;
                    self.refresh()
                }
                K::Esc if self.original != input.text() => {
                    self.discard = true;
                    self.note = t!("Discard unsaved changes? y discard · Esc keep editing");
                }
                K::Esc => {
                    self.mode = Mode::Browse;
                    self.refresh()
                }
                K::Enter => input.left.push('\n'),
                _ => input.edit(k),
            },
        }
        Ok(())
    }
    fn press(&mut self, k: K) -> Handled {
        self.hits.clear();
        if let Err(e) = self.act(k) {
            self.note = e.to_string()
        }
        if matches!(self.mode, Mode::Browse) {
            self.load_preview();
        }
        Handled::Yes
    }
}

impl Pane for Notebook {
    fn kind(&self) -> PaneKind {
        PaneKind::Addon {
            addon: AddonId::new("memo").unwrap(),
            view: ViewId::new("panel").unwrap(),
        }
    }
    fn title(&self) -> String {
        t!("Memos")
    }
    fn unsaved_files(&self) -> Vec<String> {
        if matches!(&self.mode,Mode::Source(_,i) if i.text()!=self.original) {
            vec![t!("Memos")]
        } else {
            Vec::new()
        }
    }
    fn wants_esc(&self) -> bool {
        !matches!(self.mode, Mode::Browse)
            || self.rich.link().is_some()
            || self.expanded
            || !self.filter.is_empty()
            || self.folder.is_some()
            || !self.tag.is_empty()
    }
    fn tooltip(&self, column: u16, row: u16) -> Option<Vec<String>> {
        if matches!(self.mode, Mode::Browse) && self.layout.list.contains((column, row).into()) {
            return self.tree.sticky.hint((row - self.layout.list.y).into());
        }
        None
    }

    fn menu(&self) -> Vec<robotou_core::MenuItem> {
        if !matches!(self.mode, Mode::Browse) {
            return Vec::new();
        }
        [
            (
                if self.rich.link().is_some() {
                    ""
                } else {
                    "Enter"
                },
                "Edit memo",
                "memo.edit",
            ),
            ("Space", "Toggle memo preview", "memo.preview"),
            ("", "Linked tasks and events", "memo.related"),
            ("", "Create task from memo title", "memo.task"),
            ("", "Create event from memo title", "memo.event"),
            ("", "Add memo ID to Agent draft", "memo.draft"),
            ("", "Organize memo", "memo.assign"),
            ("", "Manage folders", "memo.folders"),
        ]
        .into_iter()
        .filter(|(_, _, command)| match *command {
            "memo.folders" => true,
            "memo.related" => {
                self.preview.is_some()
                    && (crate::addons::is_enabled("todo") || crate::addons::is_enabled("calendar"))
            }
            "memo.task" => self.preview.is_some() && crate::addons::is_enabled("todo"),
            "memo.event" => self.preview.is_some() && crate::addons::is_enabled("calendar"),
            _ => self.preview.is_some(),
        })
        .map(|(key, label, command)| robotou_core::MenuItem {
            key: key.into(),
            label: tr(label).into(),
            command: command.into(),
        })
        .collect()
    }
    fn hints(&self) -> Vec<(String, String)> {
        let filtered = !self.filter.is_empty() || self.folder.is_some() || !self.tag.is_empty();
        match &self.mode {
            Mode::Browse if self.rows.is_empty() => {
                let mut keys = vec![("n", "new"), ("Ctrl+F", "Find"), ("F5", "refresh")];
                if filtered {
                    keys.push(("Esc", "Clear filter"));
                }
                keys
            }
            Mode::Browse if self.tree.heading.is_some() => {
                let mut keys = vec![
                    ("Enter", "Toggle folder"),
                    ("←→", "Folders"),
                    ("n", "new"),
                    ("Ctrl+F", "Find"),
                    ("F5", "refresh"),
                ];
                if filtered {
                    keys.push(("Esc", "Clear filter"));
                }
                keys
            }
            Mode::Browse => {
                let mut keys = vec![
                    ("n", "new"),
                    (
                        "Enter",
                        if self.rich.link().is_some() {
                            "Open link"
                        } else {
                            "Edit memo"
                        },
                    ),
                    ("Space", "Toggle memo preview"),
                    ("PgUp/PgDn", "Scroll preview"),
                    ("Ctrl+F", "Find"),
                    ("F5", "refresh"),
                    ("Delete", "Delete"),
                ];
                if self.rich.has_links() {
                    keys.push(("Tab", "Select link"));
                }
                if self.rich.link().is_some() {
                    keys.push(("Esc", "Clear selection"));
                } else if self.expanded {
                    keys.push(("Esc", "List"));
                } else if filtered {
                    keys.push(("Esc", "Clear filter"));
                }
                keys
            }
            Mode::Related(_) => vec![("Enter", "Open"), ("Esc", "cancel")],
            Mode::Delete(_) => vec![("y", "Delete"), ("Esc", "cancel")],
            Mode::Organize(p) => p.hints(),
            Mode::Source(..) if self.discard => vec![("y", "Discard"), ("Esc", "cancel")],
            Mode::Source(..) => vec![
                ("Ctrl+S", "Save"),
                (
                    "Ctrl+M",
                    if self.raw {
                        "Preview"
                    } else {
                        "Markdown source"
                    },
                ),
                ("Esc", "cancel"),
            ],
            Mode::Find(_) => vec![("Enter", "apply"), ("Esc", "cancel")],
        }
        .into_iter()
        .map(|(k, l)| (k.to_string(), tr(l).into()))
        .collect()
    }
    fn handle_key(&mut self, k: KeyEvent, ctx: &mut Ctx) -> Handled {
        if k.kind == KeyEventKind::Repeat
            && (k.modifiers.intersects(M::CONTROL | M::ALT)
                || matches!(k.code, K::Esc | K::Enter | K::F(_))
                || matches!(self.mode, Mode::Delete(_))
                || self.discard)
        {
            return Handled::Yes;
        }
        if k.kind == KeyEventKind::Release {
            return Handled::No;
        }
        if k.kind == KeyEventKind::Repeat
            && matches!(&self.mode, Mode::Organize(p) if !p.is_typing())
            && !matches!(k.code, K::Up | K::Down)
        {
            return Handled::Yes;
        }
        if matches!(self.mode, Mode::Related(_)) {
            return self.related_key(k, ctx);
        }
        // F9 and F10 identify toolbar actions internally. Physical keys belong to the debugger.
        if matches!(k.code, K::F(9 | 10)) {
            return Handled::No;
        }
        if self.discard {
            if k.modifiers.is_empty() {
                return self.press(k.code);
            }
            return Handled::Yes;
        }
        if k.modifiers == M::CONTROL {
            if let Mode::Source(_, input) = &mut self.mode {
                match k.code {
                    K::Home => {
                        input.right.insert_str(0, &std::mem::take(&mut input.left));
                        return Handled::Yes;
                    }
                    K::End => {
                        input.left.push_str(&std::mem::take(&mut input.right));
                        return Handled::Yes;
                    }
                    _ => (),
                }
            }
        }
        if k.code == K::Char('m')
            && k.modifiers == M::CONTROL
            && matches!(self.mode, Mode::Source(..))
        {
            return self.press(K::F(9));
        }
        if robotou_core::suggest::save_key(&k)
            && matches!(self.mode, Mode::Source(..) | Mode::Organize(_))
        {
            return self.press(K::F(10));
        }
        if k.modifiers == M::CONTROL && k.code == K::Char('f') && matches!(self.mode, Mode::Browse)
        {
            return self.press(k.code);
        }
        if k.modifiers.intersects(M::CONTROL | M::ALT) {
            return Handled::No;
        }
        if matches!(self.mode, Mode::Browse) {
            if let Some(pane) = self.rich.active() {
                if k.code == K::Esc && pane.selected_href().is_some() {
                    pane.clear_link();
                    return Handled::Yes;
                }
                if matches!(k.code, K::PageUp | K::PageDown | K::Tab | K::BackTab)
                    || (k.code == K::Enter && pane.selected_href().is_some())
                    || (self.expanded && matches!(k.code, K::Left | K::Right | K::Up | K::Down))
                {
                    return pane.handle_key(k, ctx);
                }
            }
        }
        if matches!(self.mode, Mode::Browse)
            && !matches!(
                k.code,
                K::Up
                    | K::Down
                    | K::Enter
                    | K::Left
                    | K::Right
                    | K::Char('n' | ' ')
                    | K::PageUp
                    | K::PageDown
                    | K::Delete
                    | K::F(2 | 5)
                    | K::Esc
            )
        {
            return Handled::No;
        }
        if k.kind == KeyEventKind::Repeat
            && !matches!(k.code, K::Up | K::Down)
            && matches!(self.mode, Mode::Browse)
        {
            return Handled::Yes;
        }
        self.press(k.code)
    }
    fn popup_key(&mut self, k: KeyEvent, c: &mut Ctx) -> Handled {
        if !matches!(self.mode, Mode::Browse) || (self.wants_esc() && k.code == K::Esc) {
            self.handle_key(k, c)
        } else {
            Handled::No
        }
    }
    fn popup_paste(&mut self, s: &str, _: &mut Ctx) -> Handled {
        if self.discard {
            return Handled::Yes;
        }
        match &mut self.mode {
            Mode::Organize(panel) => panel.paste(s),
            Mode::Source(_, i) => i
                .left
                .push_str(&s.replace("\r\n", "\n").replace('\r', "\n")),
            Mode::Find(i) => i.left.extend(s.chars().filter(|c| !c.is_control())),
            _ => return Handled::No,
        }
        Handled::Yes
    }
    fn run_command(&mut self, id: &str, args: &[String], ctx: &mut Ctx) -> bool {
        if matches!(id, "personal.event_source" | "personal.task_source") {
            if !matches!(self.mode, Mode::Browse) || self.editor.is_some() {
                self.note = tr("Finish editing the open memo first.").into();
                return true;
            }
            let source = args.first().and_then(|s| s.parse::<i64>().ok());
            self.filter.clear();
            self.folder = None;
            self.tag.clear();
            self.refresh();
            if let Some(idx) = self.rows.iter().position(|r| Some(r.0 .0) == source) {
                self.selected = idx;
                self.tree.closed.remove(&self.tree.parents[idx]);
                self.tree.heading = None;
                self.rebuild_tree();
                self.load_preview();
            } else {
                self.rich.clear();
                self.preview = None;
                self.wrapped = None;
                self.tree.heading = self.tree.parents.get(self.selected).copied();
                if self.note.is_empty() {
                    self.note = tr("Source memo unavailable").into();
                }
            }
            return true;
        }
        if matches!(self.mode, Mode::Browse) && id == "memo.folders" {
            self.press(K::F(4));
            return true;
        }
        if matches!(self.mode, Mode::Browse) && self.preview.is_some() {
            match id {
                "memo.related" => {
                    self.related();
                    return true;
                }
                "memo.task" | "memo.event" => {
                    if let Some((key, title, _)) = self.rows.get(self.selected) {
                        if self.preview.as_ref().is_some_and(|(shown, _)| shown == key) {
                            ctx.run(
                                if id == "memo.task" {
                                    "personal.memo_task"
                                } else {
                                    "personal.memo_event"
                                },
                                vec![title.clone(), key.0.to_string()],
                            );
                        }
                    }
                    return true;
                }
                "memo.assign" => {
                    self.press(K::F(3));
                    return true;
                }
                "memo.edit" => {
                    self.press(K::Enter);
                    return true;
                }
                "memo.preview" => {
                    self.press(K::Char(' '));
                    return true;
                }
                "memo.draft" => {
                    self.to_agent(ctx);
                    return true;
                }
                _ => {}
            }
        }
        if !matches!(id, "planner.refresh" | "memo.new") {
            return false;
        }
        if matches!(self.mode, Mode::Browse) {
            self.refresh();
            if id == "memo.new" {
                self.press(K::Char('n'));
            }
        }
        true
    }
    fn set_preview_visible(&mut self, visible: bool) {
        if !visible {
            self.rich.clear();
        }
    }
    fn tick(&mut self) -> bool {
        let changed = if matches!(self.mode, Mode::Browse) {
            self.rich
                .tick(self.preview.as_ref().map(|(_, s)| s.as_str()))
        } else {
            self.rich.clear();
            false
        };
        if self.check > Instant::now() {
            return changed;
        }
        self.check = Instant::now() + Duration::from_millis(500);
        if let Some((child, key)) = &mut self.editor {
            if let Ok(Some(status)) = child.try_wait() {
                let key = *key;
                self.editor = None;
                if key.is_none()
                    && status.success()
                    && self.db.as_ref().is_some_and(|db| {
                        db.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
                            .ok()
                            != Some(self.version)
                    })
                {
                    self.folder = None;
                    self.tag.clear();
                    self.filter.clear();
                    self.rows.clear();
                    self.tree.closed.remove(&0);
                    self.selected = 0;
                }
                self.refresh();
                if !status.success() {
                    self.note = match self.source(key) {
                        Ok(()) => t!("Rich editor unavailable. Editing Markdown source."),
                        Err(err) => err.to_string(),
                    };
                }
                return true;
            }
        }
        if matches!(self.mode, Mode::Browse)
            && self.db.as_ref().is_some_and(|db| {
                db.query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
                    .ok()
                    != Some(self.version)
            })
        {
            self.refresh();
            return true;
        }
        changed
    }
    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        if matches!(self.mode, Mode::Related(_)) {
            return self.related_mouse(ev, ctx);
        }
        self.pointer(ev, ctx)
    }
    fn render(&mut self, area: Rect, buf: &mut Buffer, _: bool, _: &mut Vec<ScrollbarRegion>) {
        let accent = Style::default().fg(Color::LightCyan);
        let title = match self.mode {
            Mode::Source(None, _) => tr("New memo"),
            Mode::Source(Some(_), _) => tr("Edit memo"),
            _ => tr("Memos"),
        };
        let mut lines = vec![Line::styled(title, accent)];
        let actions: &[(K, &str)] = match &mut self.mode {
            Mode::Related(list) => return list.draw(area, buf),
            Mode::Browse => return self.browse(area, buf),
            Mode::Organize(p) => return p.draw(area, buf, &mut self.hits, &self.note),
            Mode::Delete(_) => &[(K::Char('y'), "Delete"), (K::Esc, "Cancel")],
            Mode::Source(..) if self.discard => &[(K::Char('y'), "Discard"), (K::Esc, "Cancel")],
            Mode::Source(..) => &[
                (K::F(10), "Save"),
                (K::Esc, "Cancel"),
                (
                    K::F(9),
                    if self.raw {
                        "Preview"
                    } else {
                        "Markdown source"
                    },
                ),
            ],
            Mode::Find(_) => &[(K::Enter, "Find"), (K::Esc, "Cancel")],
        };
        self.hits.clear();
        let mut bar = Line::default();
        for &(k, label) in actions {
            let part = Span::styled(
                if area.width < 18 {
                    tr(label).to_string()
                } else {
                    format!(" {} ", tr(label))
                },
                Style::default().bg(Color::Rgb(33, 50, 69)),
            );
            let x = bar.width() as u16;
            if x + part.width() as u16 > area.width {
                break;
            }
            self.hits.push((Rect::new(x, 1, part.width() as u16, 1), k));
            bar.push_span(part);
            bar.push_span(" ");
        }
        lines.push(bar);
        if !self.note.is_empty() {
            lines.push(Line::styled(
                self.note.clone(),
                Style::default().fg(Color::Yellow),
            ));
        }
        match &self.mode {
            Mode::Source(_, i) => {
                if area.height > 5 && self.note.is_empty() {
                    lines.push(Line::styled(
                        tr("First line is the title · Markdown below"),
                        accent,
                    ));
                }
                let width = area.width.max(1) as usize;
                let render = if self.raw {
                    robotou_agent::markdown::plain
                } else {
                    robotou_agent::markdown::render
                };
                let rows = render(&i.shown(), width, Span::raw(""));
                let head = rows
                    .iter()
                    .position(|r| r.to_string().contains('▏'))
                    .unwrap_or(0);
                let skip =
                    (head + 1).saturating_sub(usize::from(area.height).saturating_sub(lines.len()));
                lines.extend(rows.into_iter().skip(skip));
            }
            Mode::Delete(_) => {
                let title = self
                    .rows
                    .get(self.selected)
                    .map(|r| r.1.as_str())
                    .unwrap_or("");
                lines.push(Line::raw(t!("Delete memo “{title}”?", title)));
            }
            Mode::Find(i) => lines.push(Line::raw(format!("{}   {}", tr("Find"), i.shown()))),
            Mode::Related(_) | Mode::Browse | Mode::Organize(_) => unreachable!(),
        }
        if matches!(self.mode, Mode::Source(..)) {
            Paragraph::new(lines).render(area, buf);
        } else {
            // Keep toolbar hit rectangles aligned even when the title is clipped.
            let body = lines.split_off(2);
            Paragraph::new(lines).render(area, buf);
            if area.height > 2 {
                Paragraph::new(body).wrap(Wrap { trim: false }).render(
                    Rect::new(area.x, area.y + 2, area.width, area.height - 2),
                    buf,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notebook() -> Notebook {
        Notebook::new(Some(crate::test_temp::dir("memo")))
    }

    #[test]
    fn temp_db_switch_selection_and_filter_empty() {
        let mut p = notebook();
        let id1 = save(p.db().unwrap(), None, "笔记一", "secret one").unwrap();
        let id2 = save(p.db().unwrap(), None, "笔记二", "secret two").unwrap();
        assert_ne!(id1, id2);
        p.refresh();
        assert_eq!(p.rows.len(), 2);
        let prev_md = p.preview.as_ref().unwrap().1.clone();
        p.press(K::Down);
        assert_eq!(p.selected, 1);
        let (pk, md) = p.preview.as_ref().unwrap();
        let selected = p.rows[1].0;
        assert_eq!((pk.0, pk.1), (selected.0, selected.1));
        assert_ne!(md, &prev_md);
        let mut c = Ctx::new();
        p.press(K::Char('f'));
        p.popup_paste("no_such_memo_xyz", &mut c);
        p.press(K::Enter);
        assert!(p.rows.is_empty());
        assert!(p.preview.is_none());
        p.press(K::Esc);
    }

    #[test]
    fn memo_title_handoff_opens_calendar_and_todo_without_body_or_automatic_save() -> Result<()> {
        use crate::{app::App, calendar::Calendar, personal::test_planner, todo::Tasks};
        let mut app = App::new_default();
        for id in ["memo", "calendar", "todo"] {
            crate::addons::set_runtime_enabled(id, true).unwrap();
        }
        let profile = crate::test_temp::dir("memo-handoff");
        let mut book = Notebook::new(Some(profile.join("memo")));
        let original = save(book.db()?, None, "Review | followup", "secret memo text")?;
        let db = Connection::open(book.root.as_ref().unwrap().join("local.sqlite3"))?;
        book.refresh();
        let memo = app.ws.alloc_pane_id();
        app.panes.insert(memo, Box::new(book));
        for (id, cmd) in [("calendar", "memo.event"), ("todo", "memo.task")] {
            let dest = app.ws.alloc_pane_id();
            let dir = profile.join(id);
            let root = Some(dir.clone());
            let pane: Box<dyn Pane> = if id == "calendar" {
                test_planner::<Calendar>(root)
            } else {
                test_planner::<Tasks>(root)
            };
            app.panes.insert(dest, pane);
            app.execute("memo.open", vec![])?;
            assert_eq!(app.focused_id(), memo);
            assert!(app.panes[&memo]
                .menu()
                .iter()
                .any(|m| m.command.as_str() == cmd));
            app.execute(cmd, vec![])?;
            assert_eq!(app.focused_id(), dest);
            let text = crate::tests::screen(&mut app);
            assert!(
                text.contains("Review ｜ followup") && !text.contains("secret memo text"),
                "{text}"
            );
            app.handle_key(K::Esc.into());
            assert!(!app.panes[&dest].wants_esc());
            let planner_db = Connection::open(dir.join("local.sqlite3"))?;
            let count = || {
                planner_db.query_row("SELECT count(*) FROM memo_sources", [], |r| {
                    r.get::<_, i64>(0)
                })
            };
            assert_eq!(count()?, 0);
            app.close_modal();
            app.execute("memo.open", vec![])?;
            app.execute(cmd, vec![])?;
            app.handle_key(KeyEvent::new(K::Char('s'), M::CONTROL));
            assert_eq!(count()?, 1, "{}", crate::tests::screen(&mut app));
            assert!(app.panes[&dest]
                .menu()
                .iter()
                .any(|m| m.command.as_str() == "planner.source_memo"));
            db.execute(
                "UPDATE memos SET title='renamed',revision=revision+1 WHERE id=?",
                [original],
            )?;
            let other = save(&db, None, "Review | followup", "different")?;
            app.execute("planner.source_memo", vec![])?;
            assert_eq!(app.focused_id(), memo);
            let book = (app.panes.get_mut(&memo).unwrap().as_mut() as &mut dyn std::any::Any)
                .downcast_mut::<Notebook>()
                .unwrap();
            assert_eq!(book.preview.as_ref().unwrap().0 .0, original);
            db.execute("DELETE FROM memos WHERE id=?", [other])?;
            db.execute(
                "UPDATE memos SET title='Review | followup',revision=revision+1 WHERE id=?",
                [original],
            )?;
            book.refresh();
            if id == "todo" {
                planner_db.execute("UPDATE tasks SET done=1,title='completed link'", [])?;
            } else {
                planner_db.execute(
                    "UPDATE events SET spec='2038-06-02 10:00 | moved event'",
                    [],
                )?;
            }
            book.related();
            let area = Rect::new(7, 4, 12, 2);
            book.render(area, &mut Buffer::empty(area), true, &mut vec![]);
            let click = |row| MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 1,
                row,
                modifiers: M::NONE,
            };
            let mut ctx = Ctx::new();
            assert_eq!(book.handle_mouse(click(0), &mut ctx), Handled::Yes);
            assert!(matches!(book.mode, Mode::Browse));
            book.related();
            assert_eq!(book.handle_mouse(click(1), &mut ctx), Handled::Yes);
            assert!(matches!(book.mode, Mode::Browse));
            app.execute("memo.related", vec![])?;
            let expected = if id == "todo" {
                "completed link"
            } else {
                "moved event"
            };
            let text = crate::tests::screen(&mut app);
            assert!(text.contains(expected), "{text}");
            app.handle_key(K::Esc.into());
            assert_eq!(app.focused_id(), memo);
            app.execute("memo.related", vec![])?;
            app.handle_key(KeyEvent::new(K::Enter, M::CONTROL));
            assert_ne!(app.focused_id(), dest);
            app.handle_key(K::Enter.into());
            assert_eq!(app.focused_id(), dest);
            let text = crate::tests::screen(&mut app);
            assert!(text.contains(expected), "{text}");
            assert!(app.panes[&dest]
                .menu()
                .iter()
                .any(|m| m.command.as_str() == "planner.source_memo"));
            planner_db.execute(
                if id == "todo" {
                    "DELETE FROM tasks"
                } else {
                    "DELETE FROM events"
                },
                [],
            )?;
            assert_eq!(count()?, 0);
            app.close_modal();
        }
        Ok(())
    }
    #[test]
    fn removed_source_never_opens_another_memo_with_the_same_title() -> Result<()> {
        let mut book = notebook();
        let old = save(book.db()?, None, "same", "first")?;
        book.db()?.execute("DELETE FROM memos WHERE id=?", [old])?;
        let other = save(book.db()?, None, "same", "second")?;
        assert_ne!(old, other);
        book.refresh();
        let mut ctx = Ctx::new();
        assert!(book.run_command("personal.task_source", &[old.to_string()], &mut ctx));
        assert!(book.preview.is_none());
        assert_eq!(book.note, tr("Source memo unavailable"));
        book.filter = "unrelated".into();
        book.refresh();
        assert!(book.run_command("personal.event_source", &[other.to_string()], &mut ctx));
        assert_eq!(book.preview.as_ref().unwrap().0 .0, other);
        Ok(())
    }

    #[test]
    fn agent_draft_handoff() {
        let mut p = notebook();
        save(p.db().unwrap(), None, "草稿", "handoff body").unwrap();
        p.refresh();
        let mut c = Ctx::new();
        assert_eq!(p.handle_key(K::Char('a').into(), &mut c), Handled::No);
        assert!(p.run_command("memo.draft", &[], &mut c));
        let req = c.take_requests();
        assert!(
            matches!(req.as_slice(),[robotou_core::pane::Request::Run{command,args}] if command.0=="agent.memo_draft" && args==&["1"])
        );
    }

    #[test]
    fn preview_scroll_and_pointer_are_local_and_revision_aware() -> Result<()> {
        let mut p = notebook();
        let mut ctx = Ctx::new();
        save(p.db()?, None, "Older", "second row")?;
        let long = "行\n".repeat(5000);
        save(p.db()?, None, "Newer", &long)?;
        p.refresh();
        let key = p.rows[0].0;
        let preview = &p.preview.as_ref().unwrap().1;
        assert_eq!(preview, &long);
        let draw = |p: &mut Notebook, w| {
            let area = Rect::new(9, 6, w, 12);
            p.render(area, &mut Buffer::empty(area), true, &mut vec![]);
        };
        draw(&mut p, 100);
        let mouse = |column, row, kind| MouseEvent {
            kind,
            column,
            row,
            modifiers: M::NONE,
        };
        p.handle_mouse(mouse(66, 5, MouseEventKind::ScrollDown), &mut ctx);
        assert_eq!((p.offset, p.selected), (3, 0));
        p.press(K::PageDown);
        assert!(p.offset > 3);
        save(p.db()?, Some(key), "Newer", "updated")?;
        p.refresh();
        assert_eq!(p.offset, 0);
        assert!(p.wrapped.is_none());
        assert_eq!(p.preview.as_ref().unwrap().1, "updated");
        draw(&mut p, 100);
        p.handle_mouse(
            mouse(
                3,
                p.layout.list.y + 2,
                MouseEventKind::Down(MouseButton::Left),
            ),
            &mut ctx,
        );
        assert_eq!(p.preview.as_ref().unwrap().1, "second row");
        draw(&mut p, 48);
        assert!(p.wrapped.is_none());
        p.handle_mouse(
            mouse(
                3,
                p.layout.list.y + 2,
                MouseEventKind::Down(MouseButton::Left),
            ),
            &mut ctx,
        );
        assert!(p.expanded);
        draw(&mut p, 48);
        assert!(p.wrapped.is_some());
        assert!(p.wants_esc());
        p.press(K::Esc);
        assert!(!p.wants_esc());
        assert_eq!(p.selected, 1);
        Ok(())
    }

    #[test]
    fn folder_management_filters_and_keeps_contents() -> Result<()> {
        let mut b = notebook();
        let mut c = Ctx::new();
        save(b.db()?, None, "Title", "Body")?;
        b.refresh();
        b.press(K::F(3));
        b.popup_paste("Company", &mut c);
        b.press(K::Tab);
        b.popup_paste("#test, Company, test", &mut c);
        b.press(K::F(10));
        assert_eq!(b.rows.len(), 1);
        assert!(b.tags[&1].contains("#test"));
        assert_eq!(b.tree.nodes.len(), 2);
        b.press(K::Left);
        assert!(b.preview.is_none());
        b.press(K::Enter);
        assert_eq!(b.tree.nodes.len(), 1);
        b.press(K::Right);
        b.press(K::Right);
        assert_eq!(b.preview.as_ref().unwrap().1, "Body");
        b.press(K::F(4));
        b.press(K::Down);
        b.press(K::Enter);
        assert!(b.folder.is_some());
        b.press(K::F(4));
        b.press(K::Down);
        b.press(K::Delete);
        b.press(K::Char('y'));
        b.press(K::Esc);
        assert!(b.folder.is_none());
        assert_eq!(b.rows.len(), 1);
        assert_eq!(b.preview.unwrap().1, "Body");
        Ok(())
    }

    #[test]
    fn sticky_memo_heading_reveals_the_folder_without_closing_it() -> Result<()> {
        let mut p = notebook();
        for i in 0..20 {
            save(p.db()?, None, &format!("note {i}"), "body")?;
        }
        p.refresh();
        p.tree_select(15, false);
        let area = Rect::new(9, 6, 38, 10);
        p.render(area, &mut Buffer::empty(area), true, &mut vec![]);
        assert!(p.tree.sticky.pinned(0));
        p.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 3,
                row: p.layout.list.y,
                modifiers: M::NONE,
            },
            &mut Ctx::new(),
        );
        assert_eq!(p.tree.heading, Some(0));
        assert!(p.tree.closed.is_empty());
        p.render(area, &mut Buffer::empty(area), true, &mut vec![]);
        assert_eq!(p.first, 0);
        Ok(())
    }

    #[test]
    fn narrow_render_safe() {
        let mut p = notebook();
        save(p.db().unwrap(), None, "窄屏测试", "# 标题\n正文").unwrap();
        p.refresh();
        for (w, h) in [(0, 0), (1, 1), (4, 3), (10, 5), (20, 8)] {
            let area = Rect::new(0, 0, w, h);
            let mut buf = Buffer::empty(area);
            p.render(area, &mut buf, true, &mut vec![]);
        }
    }

    #[test]
    fn source_save_conflict_cancel_filter_and_delete_are_revision_checked() -> Result<()> {
        let mut p = notebook();
        let mut c = Ctx::new();
        p.source(None)?;
        let text = "推导\n## 一\n\n$E=mc^2$\n";
        p.popup_paste(text, &mut c);
        p.handle_key(KeyEvent::new(K::Char('s'), M::CONTROL), &mut c);
        assert_eq!(p.rows.len(), 1);
        let key = p.rows[0].0;
        p.source(Some(key))?;
        let db = personal::open(p.root.as_deref().unwrap(), SCHEMA)?;
        save(&db, Some(key), "改名", "新正文")?;
        p.press(K::F(10));
        assert!(matches!(&p.mode,Mode::Source(_,i) if i.text()==text));
        assert!(!p.note.is_empty());
        p.press(K::Esc);
        p.handle_key(KeyEvent::new(K::Char('f'), M::CONTROL), &mut c);
        p.popup_paste("新正文", &mut c);
        p.press(K::Enter);
        assert_eq!(p.rows[0].1, "改名");
        p.press(K::Delete);
        p.press(K::Esc);
        assert_eq!(p.rows.len(), 1);
        p.press(K::Delete);
        p.press(K::Char('y'));
        assert!(p.rows.is_empty());
        Ok(())
    }

    #[test]
    fn source_navigation_discard_and_shortcuts_keep_a_single_save_path() -> Result<()> {
        let mut p = notebook();
        let mut ctx = Ctx::new();
        p.source(None)?;
        let compact = Rect::new(2, 1, 12, 6);
        p.render(compact, &mut Buffer::empty(compact), true, &mut vec![]);
        assert!(p.hits.iter().any(|(_, key)| *key == K::Esc));
        assert!(p.hits.iter().any(|(_, key)| *key == K::F(10)));
        p.popup_paste("标题\r\nabc\r\n你好", &mut ctx);
        p.press(K::Up);
        assert!(matches!(&p.mode,Mode::Source(_,i) if i.left=="标题\nab"));
        p.press(K::Home);
        p.press(K::Down);
        p.press(K::End);
        assert!(matches!(&p.mode,Mode::Source(_,i) if i.left=="标题\nabc\n你好"));
        for key in [K::F(9), K::F(10)] {
            assert_eq!(p.handle_key(key.into(), &mut ctx), Handled::No);
        }
        assert!(p.raw && p.rows.is_empty());
        let save = KeyEvent::new(K::Char('s'), M::CONTROL);
        p.handle_key(
            KeyEvent {
                kind: KeyEventKind::Repeat,
                ..save
            },
            &mut ctx,
        );
        assert!(p.rows.is_empty());
        p.press(K::Esc);
        p.popup_paste("ignored", &mut ctx);
        p.press(K::Char('j'));
        assert!(p.discard && !p.hints().iter().any(|(k, _)| k == "Ctrl+S"));
        p.press(K::Esc);
        p.handle_key(save, &mut ctx);
        assert_eq!(p.preview.as_ref().unwrap().1, "abc\n你好");
        p.press(K::F(3));
        p.press(K::Enter);
        assert!(matches!(p.mode, Mode::Organize(_)));
        assert!(p.hints().iter().any(|(k, _)| k == "Ctrl+S"));
        p.press(K::Esc);
        for w in [3, 18, 39, 72, 112] {
            let area = Rect::new(2, 1, w, 10);
            p.render(area, &mut Buffer::empty(area), true, &mut vec![]);
            let keys = p.hints();
            assert_eq!(
                keys.iter()
                    .map(|(k, _)| k)
                    .collect::<std::collections::HashSet<_>>()
                    .len(),
                keys.len()
            );
            assert!(p.hits.iter().all(|(r, _)| r.right() <= w && r.y <= 2));
        }
        Ok(())
    }
}
