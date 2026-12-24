//! Small, local-only planner add-ons. No external process, workspace path or session payload.
mod actions;
mod almanac;
#[cfg(feature = "desktop")]
pub(crate) use almanac::day_info;
mod china_schedule;
mod form;
mod link;
mod lunar_years;
mod month;
mod paste;
mod picker;
mod selection;
mod solar_terms;
pub use picker::Field;
use picker::{Pick, Picker};
mod view;
mod week;

use anyhow::{ensure, Context, Result};
use chrono::NaiveDate;
use ratatui::{
    buffer::Buffer,
    crossterm::event::{
        KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    layout::Rect,
};
use robotou_addon_api::{
    AddonDescriptor, AddonId, AddonLifecycle, AddonRegistration, DataRootDescriptor, DataRootId,
    LauncherDescriptor, LauncherId, LauncherLayout, Registry, ViewDescriptor, ViewId,
};
use robotou_core::{i18n::tr, Ctx, Handled, Pane, PaneKind, ScrollbarRegion};
use rusqlite::Connection;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

#[derive(Default)]
struct Owner(OnceLock<PathBuf>);
impl AddonLifecycle for Owner {
    fn set_data_root(&self, _: &DataRootId, path: &Path) -> Result<(), String> {
        if self.0.get_or_init(|| path.to_owned()) != path {
            return Err("profile changed".into());
        }
        Ok(())
    }
    fn start(&self) -> Result<(), String> {
        Ok(())
    }
}
pub fn register<B: Board>(registry: &mut Registry) {
    register_panel(
        registry,
        PanelSpec {
            id: B::ID,
            title: B::TITLE,
            icon: B::ICON,
            open: B::OPEN,
            command: B::COMMAND,
            new_title: B::NEW_TITLE,
            new_slash: B::NEW_SLASH,
            new: B::NEW,
        },
        |root| Box::new(Planner::<B>::new(root)),
    );
}

pub(crate) struct PanelSpec {
    pub id: &'static str,
    pub title: &'static str,
    pub icon: &'static str,
    pub open: &'static str,
    pub command: &'static str,
    pub new_title: &'static str,
    pub new_slash: &'static str,
    pub new: &'static str,
}
pub(crate) fn register_panel(
    registry: &mut Registry,
    spec: PanelSpec,
    factory: impl Fn(Option<PathBuf>) -> Box<dyn Pane> + Send + Sync + 'static,
) {
    let owner = Arc::new(Owner::default());
    let source = owner.clone();
    let panel = ViewId::new("panel").unwrap();
    registry
        .register(AddonRegistration {
            lifecycle: owner,
            descriptor: AddonDescriptor {
                id: AddonId::new(spec.id).unwrap(),
                title: spec.title,
                icon: spec.icon,
                command_namespace: spec.id,
                views: vec![ViewDescriptor {
                    id: panel.clone(),
                    factory: Arc::new(move |_| {
                        let pane: Box<dyn Pane> = factory(source.0.get().cloned());
                        Box::new(pane)
                    }),
                }],
                launchers: vec![LauncherDescriptor {
                    id: LauncherId::new(spec.id).unwrap(),
                    title: spec.title,
                    description: spec.open,
                    command: spec.command,
                    slash: Some(spec.id),
                    aliases: vec![spec.id],
                    layout: LauncherLayout {
                        panel: panel.clone(),
                        main: panel,
                        activate_command: Some("planner.refresh"),
                    },
                }],
                commands: vec![robotou_addon_api::CommandDescriptor {
                    id: spec.new,
                    title: spec.new_title,
                    args: None,
                    slash: Some(spec.new_slash),
                    target: robotou_addon_api::CommandTarget::NewItem {
                        launcher: LauncherId::new(spec.id).unwrap(),
                    },
                    validator: None,
                }],
                keys: vec![],
                settings: vec![],
                data_roots: vec![DataRootDescriptor {
                    id: DataRootId::new("private").unwrap(),
                    directory: spec.id,
                    vault_file: None,
                }],
            },
        })
        .expect("unique personal add-on");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key(pub i64, pub i64);
#[derive(Clone, Copy)]
pub enum Schedule {
    // Linked records belong to the Todo database, never to Row::key.
    Due(Option<Key>),
    Event {
        start: chrono::NaiveDateTime,
        last: chrono::NaiveDateTime,
        all_day: bool,
        recurring: bool,
        color: Option<ratatui::style::Color>,
    },
}

/// UTF-8 boundaries recorded while the task label is assembled. Task names can
/// contain dates, spaces and formatting marks, so never parse the label back.
pub struct TaskColumns {
    pub priority: i64,
    pub due: std::ops::Range<usize>,
    pub title: std::ops::Range<usize>,
    pub done: bool,
    pub late: bool,
}
pub struct Row {
    pub task: Option<TaskColumns>,
    pub key: Option<Key>,
    pub label: String,
    pub date: Option<NaiveDate>,
    pub schedule: Option<Schedule>,
    pub draft: String,
}
pub enum Form {
    Main,
    LinkedTask(Option<Key>),
    Timing,
    Snooze,
    Child,
    Details(Vec<String>),
    ChildNote,
}
impl Form {
    fn fields<B: Board>(&self) -> &'static [Field] {
        match self {
            Self::Details(_) => &[Field::List, Field::Note],
            Self::ChildNote => &[Field::Note],
            Self::LinkedTask(_) => crate::todo::Tasks::FIELDS,
            Self::Timing => &[Field::Due, Field::Clock, Field::Repeat, Field::TaskAlert],
            Self::Snooze => &[Field::Snooze],
            _ => B::FIELDS,
        }
    }
}
pub enum Action {
    Ignore,
    Jump(NaiveDate),
    Edit(Form, String),
    Refresh { reset_selection: bool },
}

pub trait Board: Default + 'static {
    const ID: &'static str;
    const TITLE: &'static str;
    const ICON: &'static str;
    const OPEN: &'static str;
    const COMMAND: &'static str;
    const NEW: &'static str;
    const NEW_TITLE: &'static str;
    const NEW_SLASH: &'static str;
    const SCHEMA: &'static str;
    const TABS: &'static [&'static str];
    const CONTROLS: &'static [(KeyCode, &'static str)];
    const FIELDS: &'static [Field];
    const BATCH: bool = false;
    fn completed_view(&self) -> bool {
        false
    }
    fn reveal_link(&mut self, db: &Connection, source: i64, id: i64) -> Result<()>;
    fn view(&self) -> usize;
    fn filter(&mut self) -> Option<&mut String> {
        None
    }
    fn filtered(&self) -> bool {
        false
    }
    fn task_anchor(&self) -> Option<NaiveDate> {
        None
    }
    fn grid_date(&self) -> Option<NaiveDate> {
        None
    }
    fn focus_date(&mut self, _date: NaiveDate) {}
    fn header(&self) -> String;
    fn rows(&self, db: &Connection, root: &Path) -> Result<Vec<Row>>;
    fn validate_new(text: &str) -> Result<()>;
    fn save(&self, db: &Connection, key: Option<Key>, text: &str) -> Result<()>;
    fn save_form(&self, db: &Connection, key: Option<Key>, text: &str, _: &Form) -> Result<()> {
        self.save(db, key, text)
    }
    fn delete(&self, db: &Connection, key: Key) -> Result<()>;
    // Route view and board-specific keys even when storage is unavailable.
    // Only a selected writable row carries a connection for mutations.
    fn action(&mut self, code: KeyCode, selected: Option<(&Connection, Key)>) -> Result<Action>;
    fn all_day(&self, _date: Option<NaiveDate>) -> Option<String> {
        None
    }
    fn initial(&self, date: Option<NaiveDate>, hour: Option<u32>) -> Draft;
}
#[derive(Debug)]
struct Stale;

impl std::fmt::Display for Stale {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(tr("Changed elsewhere; reload before editing"))
    }
}
impl std::error::Error for Stale {}

pub fn changed(n: usize) -> Result<()> {
    ensure!(n == 1, Stale);
    Ok(())
}

pub fn open(root: &Path, schema: &str) -> Result<Connection> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(root)?;
    let file = root.join("local.sqlite3");
    let db = Connection::open_with_flags(
        file,
        rusqlite::OpenFlags::SQLITE_OPEN_CREATE
            | rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(std::time::Duration::from_millis(100))?;
    db.execute_batch("PRAGMA trusted_schema=OFF;")?;
    // Replace the old deadline trigger atomically, only on the first open
    // of a pre-upgrade task store. Polling for reminders must stay read-only.
    if schema == crate::todo::Tasks::SCHEMA && db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='trigger' AND name='task_reschedule')",
        [], |r| r.get::<_, bool>(0))? {
        let tx = db.unchecked_transaction()?;
        tx.execute_batch("DROP TRIGGER IF EXISTS task_reschedule;")?;
        tx.execute_batch(schema)?;
        tx.commit()?;
        return Ok(db);
    }
    db.execute_batch(schema)?;
    Ok(db)
}

#[cfg(test)]
pub fn exercise<B: Board>(suffix: &str) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut draft = Draft::new("长标题".into());
    assert_eq!(draft.prompt(7), "> 标题▏");
    draft.edit(KeyCode::Home)?;
    draft.insert("A")?;
    draft.edit(KeyCode::End)?;
    assert_eq!(draft.left, "A长标题");
    assert!(draft.insert("x\ny").is_err());
    let mut registry = Registry::default();
    register::<B>(&mut registry);
    registry.set_data_root_base(temp.path());
    let id = AddonId::new(B::ID).unwrap();
    assert!(!registry.is_enabled(&id));
    registry.enable(&id)?;
    let factory = registry.descriptor(&id).unwrap().views[0].factory.clone();
    let mut p = *factory(&serde_json::Value::Null)
        .downcast::<Box<dyn Pane>>()
        .unwrap();
    let mut ctx = Ctx::new();
    assert_eq!(
        p.handle_key(KeyCode::Char('n').into(), &mut ctx),
        Handled::Yes
    );
    assert!(p.wants_esc());
    assert_eq!(p.popup_paste(suffix, &mut ctx), Handled::Yes);
    assert_eq!(p.popup_key(KeyCode::Esc.into(), &mut ctx), Handled::Yes);
    assert!(!p.wants_esc());
    let mut pane = Planner::<B>::new(Some(temp.path().join(B::ID)));
    assert!(pane.rows.iter().all(|r| r.key.is_none()));
    pane.apply(KeyCode::Char('n'))?;
    pane.popup_paste(suffix, &mut ctx);
    // Insert and remove a multibyte character before the last letter.
    pane.apply(KeyCode::Left)?;
    pane.apply(KeyCode::Char('測'))?;
    pane.apply(KeyCode::Right)?;
    pane.apply(KeyCode::Left)?;
    pane.apply(KeyCode::Left)?;
    pane.apply(KeyCode::Delete)?;
    pane.apply(KeyCode::Enter)?;
    assert!(!pane.rows.iter().any(|row| row.label.contains('測')));
    let key = pane
        .rows
        .iter()
        .position(|r| r.label.contains("Example"))
        .unwrap();
    pane.selected = key;
    pane.apply(KeyCode::Delete)?;
    pane.apply(KeyCode::Esc)?;
    assert!(pane.save_state().is_null());
    assert_eq!(pane.handle_key(KeyCode::Esc.into(), &mut ctx), Handled::No);
    drop(pane);
    drop(p);
    registry.disable(&id, true)?;
    assert!(!registry.is_enabled(&id));
    registry.enable(&id)?;
    let mut pane = Planner::<B>::new(Some(temp.path().join(B::ID)));
    assert!(pane.rows.iter().any(|row| row.label.contains("Example")));
    for area in [Rect::new(0, 0, 1, 1), Rect::new(0, 0, 80, 10)] {
        pane.render(area, &mut Buffer::empty(area), true, &mut Vec::new());
    }
    let mut app = crate::app::App::new_default();
    assert!(!crate::addons::is_enabled(B::ID));
    app.execute(B::COMMAND, Vec::new())?;
    assert!(matches!(app.mode, crate::modes::Mode::Confirm(_)));
    app.handle_key(KeyCode::Esc.into());
    assert!(!crate::addons::is_enabled(B::ID));
    crate::addons::set_runtime_enabled(B::ID, true).map_err(anyhow::Error::msg)?;
    let pid = app.ws.alloc_pane_id();
    app.panes.insert(pid, Box::new(pane));
    app.execute(B::COMMAND, Vec::new())?;
    assert_eq!(app.modal, Some(crate::app::Launcher::Addon(B::ID)));
    assert_eq!(app.focused_id(), pid);
    app.handle_key(KeyCode::Char('n').into());
    assert!(app.panes[&pid].wants_esc());
    app.handle_key(KeyCode::Esc.into());
    assert!(app.modal.is_some());
    app.handle_key(KeyCode::Esc.into());
    assert!(app.modal.is_none());
    app.execute(B::COMMAND, Vec::new())?;
    app.execute(
        "addons.configure",
        vec![format!("[addons.{}]\nenabled = false", B::ID)],
    )?;
    assert!(app.modal.is_none());
    assert!(!crate::addons::is_enabled(B::ID));
    assert!(crate::addons::is_enabled("otp"));
    Ok(())
}

// Both halves end at a UTF-8 boundary. Neither editing nor scrolling uses
// byte offsets as screen columns.
pub struct Draft {
    memo_source: Option<i64>,
    destination: Option<crate::calendar::destination::Destination>,
    form: Form,
    left: String,
    right: String,
    suggested_due: Option<NaiveDate>,
}

impl Draft {
    pub fn new(left: String) -> Self {
        Self {
            memo_source: None,
            destination: None,
            form: Form::Main,
            left,
            right: String::new(),
            suggested_due: None,
        }
    }
    pub fn task(date: NaiveDate) -> Self {
        Self {
            right: format!(" | {date}"),
            suggested_due: Some(date),
            ..Self::new(String::new())
        }
    }
    pub(crate) fn insert(&mut self, s: &str) -> Result<()> {
        // An explicit pipe-separated entry supersedes only an untouched default.
        let override_due = s.contains('|')
            && self
                .suggested_due
                .is_some_and(|date| !self.left.contains('|') && self.right == format!(" | {date}"));
        let retained = if override_due { 0 } else { self.right.len() };
        ensure!(
            s.len() + self.left.len() + retained <= 2048 && !s.chars().any(char::is_control),
            "{}",
            tr("Use one short line")
        );
        if override_due {
            self.right.clear();
        }
        if s.contains('|') || self.left.contains('|') {
            self.suggested_due = None;
        }
        self.left.push_str(s);
        Ok(())
    }
    pub(crate) fn edit(&mut self, code: KeyCode) -> Result<()> {
        match code {
            KeyCode::Left => {
                if let Some(c) = self.left.pop() {
                    self.right.insert(0, c)
                }
            }
            KeyCode::Right if !self.right.is_empty() => self.left.push(self.right.remove(0)),
            KeyCode::Home => self.right.insert_str(0, &std::mem::take(&mut self.left)),
            KeyCode::End => self.left.push_str(&std::mem::take(&mut self.right)),
            KeyCode::Backspace => {
                self.left.pop();
            }
            KeyCode::Delete if !self.right.is_empty() => {
                self.right.remove(0);
            }
            KeyCode::Char(c) => self.insert(&c.to_string())?,
            _ => {}
        }
        Ok(())
    }
    pub(crate) fn value(&self) -> String {
        format!("{}{}", self.left, self.right)
    }

    pub(crate) fn prompt(&self, width: u16) -> String {
        use unicode_width::UnicodeWidthChar;
        let mut remaining = usize::from(width.saturating_sub(3));
        let mut first = self.left.len();
        for (at, c) in self.left.char_indices().rev() {
            let Some(rest) = remaining.checked_sub(c.width().unwrap_or(0)) else {
                break;
            };
            first = at;
            remaining = rest;
        }
        format!("> {}▏{}", &self.left[first..], self.right)
    }
}

enum Mode {
    Browse,
    Paste(paste::Preview),
    Actions(actions::Menu),
    Edit(Option<Key>, Draft),
    // No original key: a retry must never overwrite or resurrect the source.
    Conflict(Draft),
    Filter(Draft),
    Delete(Key),
}
#[cfg(feature = "desktop")]
pub(crate) fn day_planner(root: PathBuf, date: NaiveDate) -> Box<dyn Pane> {
    let mut planner = Planner::<crate::calendar::Calendar>::new(Some(root));
    planner.board = crate::calendar::Calendar::day(date);
    planner.day_popup = true;
    planner.refresh();
    Box::new(planner)
}
struct Planner<B> {
    day_popup: bool,
    calendar: Option<crate::calendar::destination::Overview>,
    board: B,
    root: Option<PathBuf>,
    db: Option<Connection>,
    rows: Vec<Row>,
    selected: usize,
    marked: std::collections::BTreeMap<i64, Key>,
    toggled_tasks: usize,
    mode: Mode,
    sync_panel: Option<crate::calendar::SyncPanel>,
    typing_value: bool,
    suggestions: robotou_core::suggest::SuggestionList,
    picker: Option<Picker>,
    message: String,
    grid: Vec<view::Day>,
    slot: Option<week::Slot>,
    last_check: Option<(u16, u16, std::time::Instant)>,
    hits: Vec<(Rect, view::Hit)>,
}
impl<B: Board> Planner<B> {
    fn new(root: Option<PathBuf>) -> Self {
        let mut pane = Self {
            day_popup: false,
            calendar: None,
            board: B::default(),
            root,
            db: None,
            rows: vec![],
            selected: 0,
            marked: Default::default(),
            toggled_tasks: 0,
            mode: Mode::Browse,
            sync_panel: None,
            typing_value: false,
            suggestions: Default::default(),
            picker: None,
            message: String::new(),
            grid: vec![],
            slot: None,
            last_check: None,
            hits: vec![],
        };
        pane.refresh();
        pane
    }
    fn memo_source(&self) -> Option<i64> {
        if !matches!(self.mode, Mode::Browse)
            || !self.marked.is_empty()
            || self.picker.is_some()
            || self.sync_panel.is_some()
            || !crate::addons::is_enabled("memo")
        {
            return None;
        }
        let key = self.rows.get(self.selected)?.key?;
        self.db
            .as_ref()?
            .query_row(
                "SELECT memo FROM memo_sources WHERE item=?",
                [key.0],
                |row| row.get(0),
            )
            .ok()
    }

    // The shared planner keeps each store’s sync settings and draft.
    fn sibling(&self) -> Option<(&'static str, &'static str)> {
        if self.day_popup || !self.marked.is_empty() {
            return None;
        }
        use crate::{calendar::Calendar, todo::Tasks};
        match B::ID {
            Calendar::ID if crate::addons::is_enabled(Tasks::ID) => {
                Some((Tasks::TITLE, Tasks::COMMAND))
            }
            Tasks::ID if crate::addons::is_enabled(Calendar::ID) => {
                Some((Calendar::TITLE, Calendar::COMMAND))
            }
            _ => None,
        }
    }

    fn select(&mut self, index: usize) {
        self.slot = None;
        self.selected = index.min(self.rows.len().saturating_sub(1));
        // Only month/week can move their anchor without changing the period.
        if self.board.grid_date().is_some() {
            if let Some(date) = self.rows.get(self.selected).and_then(|r| r.date) {
                self.board.focus_date(date);
            }
        }
    }
    fn refresh(&mut self) {
        self.toggled_tasks = 0;
        self.suggestions.close();
        self.slot = None;
        self.marked.clear();
        self.hits.clear();
        self.grid.clear();
        self.calendar = None;
        let mut read = || -> Result<Vec<Row>> {
            let root = self.root.as_deref().context("No local profile")?;
            if self.db.is_none() {
                self.db = Some(open(root, B::SCHEMA)?);
            }
            let db = self.db.as_ref().unwrap();
            if B::ID == "calendar" {
                let tx = db.unchecked_transaction()?;
                let rows = self.board.rows(&tx, root)?;
                self.calendar = Some(crate::calendar::destination::Overview::load(&tx, root)?);
                tx.commit()?;
                Ok(rows)
            } else {
                self.board.rows(db, root)
            }
        };
        match read() {
            Ok(rows) => {
                self.rows = rows;
                self.selected = self.selected.min(self.rows.len().saturating_sub(1));
                if let Some(date) = self.board.grid_date() {
                    self.grid = view::days(&self.rows);
                    if self.rows.get(self.selected).and_then(|r| r.date) != Some(date) {
                        if let Some(day) = self.grid.iter().find(|d| d.date == date) {
                            self.selected = day.index;
                        }
                    }
                }
                self.message.clear();
            }
            Err(e) => {
                self.rows.clear();
                self.message = e.to_string();
            }
        }
    }
    fn refresh_following(&mut self, id: Option<i64>) {
        self.refresh();
        if let Some(id) = id {
            if let Some(i) = self
                .rows
                .iter()
                .position(|r| r.key.is_some_and(|key| key.0 == id))
            {
                self.select(i);
            }
        }
    }
    fn pick(&mut self, action: Pick) -> Result<Handled> {
        if matches!(action, Pick::Key(KeyCode::Esc)) {
            self.picker = None;
        } else if let Some(picker) = &mut self.picker {
            if let Some(value) = picker.change(action) {
                match &mut self.mode {
                    Mode::Edit(_, draft) => draft.replace_field(picker.index, &value)?,
                    Mode::Browse => {
                        // The standalone date picker navigates, never edits the row.
                        self.board.focus_date(value.parse()?);
                        self.selected = 0;
                        self.refresh();
                    }
                    _ => unreachable!("picker outside a form or calendar"),
                }
                self.picker = None;
            }
        }
        if self.picker.is_none() {
            self.typing_value = false;
            self.hits.clear();
        }
        if matches!(self.mode, Mode::Edit(..)) {
            self.message.clear();
        }
        Ok(Handled::Yes)
    }
    fn apply(&mut self, code: KeyCode) -> Result<Handled> {
        self.toggled_tasks = 0;
        if self.suggestions.is_open() {
            let action = self.suggestions.key(&code.into());
            if self.complete_action(action) {
                return Ok(Handled::Yes);
            }
            self.suggestions.close();
        }
        if matches!(self.mode, Mode::Paste(_)) {
            return self.preview_key(code);
        }
        if self.picker.is_some() {
            return self.pick(Pick::Key(if code == KeyCode::Char(' ') {
                KeyCode::Enter
            } else {
                code
            }));
        }
        let code = if let Mode::Actions(menu) = &mut self.mode {
            if matches!(code, KeyCode::Esc | KeyCode::Char('o')) {
                self.mode = Mode::Browse;
                self.hits.clear();
                return Ok(Handled::Yes);
            }
            let Some(chosen) = menu.choose(code) else {
                return Ok(Handled::Yes);
            };
            self.mode = Mode::Browse;
            self.hits.clear();
            chosen
        } else {
            code
        };
        if !matches!(self.mode, Mode::Edit(..)) {
            self.typing_value = false;
        }
        if matches!(self.mode, Mode::Conflict(_)) {
            if code == KeyCode::F(4) {
                if let Mode::Conflict(draft) = std::mem::replace(&mut self.mode, Mode::Browse) {
                    self.mode = Mode::Edit(None, draft);
                    self.refresh();
                    if let (Mode::Edit(_, draft), Some(calendar)) = (&mut self.mode, &self.calendar)
                    {
                        let mut copy = calendar.choice(None);
                        copy.outlook = false;
                        draft.destination = Some(copy);
                    }
                    if self.message.is_empty() {
                        self.message = tr("New copy · Enter saves").to_owned();
                    }
                }
            } else if code == KeyCode::Esc {
                self.mode = Mode::Browse;
                self.refresh();
            }
            return Ok(Handled::Yes);
        }
        if code == KeyCode::Esc {
            if matches!(self.mode, Mode::Browse) {
                self.slot = None;
            }
            self.marked.clear();
            self.mode = Mode::Browse;
            self.message.clear();
            return Ok(Handled::Yes);
        }
        if B::BATCH
            && matches!(self.mode, Mode::Browse)
            && (!self.marked.is_empty() || matches!(code, KeyCode::Char(' ' | 'a')))
        {
            self.selection_key(code)?;
            return Ok(Handled::Yes);
        }
        if let Mode::Edit(_, text) = &mut self.mode {
            if code != KeyCode::Enter {
                let fields = text.form.fields::<B>();
                if text.destination_key(code, fields)? {
                    self.message.clear();
                    self.typing_value = false;
                    return Ok(Handled::Yes);
                }
                match code {
                    KeyCode::F(2) | KeyCode::Char(' ')
                        if code == KeyCode::F(2)
                            || fields.get(text.field()).is_some_and(|f| {
                                f.selectable()
                                    && !matches!(f, Field::List | Field::Tags)
                                    && !(self.typing_value
                                        && matches!(
                                            f,
                                            Field::Start | Field::End | Field::TaskAlert
                                        ))
                            }) =>
                    {
                        let index = text.field();
                        if let Some(&field) = fields.get(index) {
                            self.picker = Picker::new(field, index, text, &self.rows);
                        }
                    }
                    KeyCode::Tab | KeyCode::Down | KeyCode::BackTab | KeyCode::Up => {
                        let by = if matches!(code, KeyCode::Tab | KeyCode::Down) {
                            1
                        } else {
                            -1
                        };
                        text.move_field(by, fields)?;
                        self.typing_value = false;
                    }
                    _ => {
                        text.edit(code)?;
                        self.typing_value = !matches!(code, KeyCode::Char('|'));
                        if matches!(
                            code,
                            KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete
                        ) {
                            self.complete_field(false);
                        }
                    }
                }
                self.message.clear();
                return Ok(Handled::Yes);
            }
        }
        if matches!(self.mode, Mode::Browse) && matches!(code, KeyCode::F(5) | KeyCode::Char('S')) {
            self.refresh();
            if self.db.is_some() {
                let mut panel = crate::calendar::SyncPanel::for_module(
                    self.root.clone().context("No local profile")?,
                    B::ID,
                );
                if code == KeyCode::F(5) {
                    panel.quick()?;
                }
                self.sync_panel = Some(panel);
                self.hits.clear();
            }
            return Ok(Handled::Yes);
        }
        if matches!(self.mode, Mode::Browse) && self.db.is_some() && self.linked_action(code)? {
            return Ok(Handled::Yes);
        }
        let row = self.active_index().and_then(|index| self.rows.get(index));
        let key = row.and_then(|r| r.key);
        let mut follow = None;
        match (&mut self.mode, self.db.as_ref()) {
            (Mode::Filter(query), _) => {
                if code != KeyCode::Enter {
                    query.edit(code)?;
                    self.message.clear();
                    return Ok(Handled::Yes);
                }
                if let Some(filter) = self.board.filter() {
                    *filter = format!("{}{}", query.left, query.right).trim().to_owned();
                    self.selected = 0;
                }
            }
            (Mode::Edit(id, text), Some(db)) => {
                text.check_fields(text.form.fields::<B>())?;
                let line = format!("{}{}", text.left, text.right);
                match text.form {
                    Form::LinkedTask(key) => link::save(self.root.as_deref(), key, line.trim())?,
                    _ => {
                        if text.destination.is_some() || text.memo_source.is_some() {
                            let tx = db.unchecked_transaction()?;
                            self.board.save_form(&tx, *id, line.trim(), &text.form)?;
                            let event_id = id.map_or_else(|| tx.last_insert_rowid(), |key| key.0);
                            if let Some(destination) = text.destination {
                                destination.apply(&tx, event_id)?;
                            }
                            if let Some(source) = text.memo_source {
                                ensure!(id.is_none(), Stale);
                                tx.execute(
                                    "INSERT INTO memo_sources(item,memo) VALUES(?,?)",
                                    [event_id, source],
                                )?;
                            }
                            tx.commit()?;
                            if id.is_none() {
                                follow = Some(event_id);
                            }
                        } else {
                            self.board.save_form(db, *id, line.trim(), &text.form)?;
                        }
                        // Newly inserted tasks or slot events may sort after other rows
                        // on the same day. Follow the inserted ID, not the old cursor.
                        if B::BATCH || (self.slot.is_some() && id.is_none()) {
                            follow = Some(match (*id, &text.form) {
                                (None, _) | (_, Form::Child) => {
                                    follow.unwrap_or_else(|| db.last_insert_rowid())
                                }
                                (Some(k), _) => k.0,
                            });
                        }
                    }
                }
            }
            (Mode::Delete(id), Some(db)) if code == KeyCode::Char('y') => {
                self.board.delete(db, *id)?
            }
            (Mode::Delete(_) | Mode::Conflict(_) | Mode::Actions(_) | Mode::Paste(_), _)
            | (Mode::Edit(..), None) => return Ok(Handled::Yes),
            (Mode::Browse, db) => {
                let code = match code {
                    KeyCode::Enter if self.slot.is_some_and(|s| !s.occupied) => KeyCode::Char('n'),
                    other => other,
                };
                match code {
                    KeyCode::PageUp | KeyCode::PageDown => {
                        if !self.step_band(code == KeyCode::PageDown) {
                            return Ok(Handled::No);
                        }
                    }
                    KeyCode::Up => self.select(self.selected.saturating_sub(1)),
                    KeyCode::Down => self.select(self.selected + 1),
                    KeyCode::Char('o') => {
                        self.mode = Mode::Actions(self.menu());
                        self.hits.clear();
                    }
                    KeyCode::Char('f') if self.board.filter().is_some() => {
                        self.mode = Mode::Filter(Draft::new(String::new()));
                    }
                    KeyCode::Char('a') => {
                        if db.is_some() {
                            let Some(text) = self.board.all_day(row.and_then(|r| r.date)) else {
                                return Ok(Handled::No);
                            };
                            self.mode = Mode::Edit(None, Draft::new(text));
                        }
                    }
                    KeyCode::Char('n') => {
                        if db.is_none() {
                            return Ok(Handled::Yes);
                        }
                        self.mode = Mode::Edit(
                            None,
                            self.board
                                .initial(row.and_then(|r| r.date), self.slot.map(|slot| slot.hour)),
                        )
                    }
                    KeyCode::Enter => {
                        if let Some(r) = row.filter(|r| r.key.is_some()) {
                            self.mode =
                                Mode::Edit(r.key, Draft::editing(r.draft.clone(), B::FIELDS)?)
                        }
                    }
                    KeyCode::Delete => {
                        if let Some(k) = key {
                            self.mode = Mode::Delete(k)
                        }
                    }
                    other => {
                        if self.day_popup && matches!(other, KeyCode::Char('1'..='4')) {
                            return Ok(Handled::Yes);
                        }
                        if matches!(other, KeyCode::Char('1'..='3')) {
                            if let Some(date) = row.and_then(|r| r.date) {
                                self.board.focus_date(date);
                            }
                        }
                        let old_view = self.board.view();
                        match self.board.action(other, db.zip(key))? {
                            Action::Ignore => return Ok(Handled::No),
                            Action::Jump(day) => {
                                self.picker = Some(Picker::jump(day));
                                self.hits.clear();
                                return Ok(Handled::Yes);
                            }
                            Action::Edit(form, value) => {
                                let mut draft = Draft {
                                    form,
                                    ..Draft::new(value)
                                };
                                if matches!(draft.form, Form::Timing | Form::Details(_)) {
                                    draft.goto_field(0)?;
                                }
                                if matches!(draft.form, Form::Snooze) {
                                    self.picker = Picker::new(Field::Snooze, 0, &draft, &self.rows);
                                }
                                self.mode = Mode::Edit(key, draft);
                                self.message.clear();
                                self.hits.clear();
                                return Ok(Handled::Yes);
                            }
                            Action::Refresh { reset_selection } => {
                                if reset_selection {
                                    self.selected = 0;
                                }
                            }
                        }
                        if db.is_some() {
                            if B::BATCH && old_view == self.board.view() {
                                follow = key.map(|k| k.0);
                            }
                            self.refresh_following(follow);
                            if B::BATCH && other == KeyCode::Char('D') && key.is_some() {
                                self.toggled_tasks = 1;
                            }
                        }
                        return Ok(Handled::Yes);
                    }
                }
                if let (Mode::Edit(key, draft), Some(calendar)) = (&mut self.mode, &self.calendar) {
                    if matches!(draft.form, Form::Main) {
                        draft.destination = Some(calendar.choice(*key));
                    }
                }
                // Preserve the storage error until an explicit reload succeeds.
                if self.db.is_some() {
                    self.message.clear();
                }
                return Ok(Handled::Yes);
            }
        }
        self.mode = Mode::Browse;
        self.refresh_following(follow);
        Ok(Handled::Yes)
    }
    // Only complete edit forms can become independent records. Never reinterpret
    // a failed timing, detail or subtask edit as an insert.
    fn keep_conflicting_draft(&mut self) -> bool {
        let Mode::Edit(id, draft) = &mut self.mode else {
            return false;
        };
        match (&mut draft.form, *id) {
            (Form::Main, Some(_)) => {}
            (Form::LinkedTask(key), None) if key.is_some() => *key = None,
            _ => return false,
        }
        let draft = std::mem::replace(draft, Draft::new(String::new()));
        self.mode = Mode::Conflict(draft);
        self.hits.clear();
        self.message.clear();
        true
    }
    fn close_sync(&mut self) {
        self.sync_panel = None;
        self.refresh();
    }
    fn input(&mut self, key: KeyEvent) -> Handled {
        let key = robotou_core::suggest::form_key(key);
        if key.code == KeyCode::Esc && !self.wants_esc() {
            return Handled::No;
        }
        if key.kind == KeyEventKind::Release {
            return Handled::Yes;
        }
        if key.kind == KeyEventKind::Repeat
            && !matches!(
                key.code,
                KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Backspace
                    | KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Delete
            )
        {
            return Handled::Yes;
        }
        if let Some(panel) = &mut self.sync_panel {
            if panel.key(key) {
                self.close_sync();
            }
            return Handled::Yes;
        }
        // Keep Ctrl shortcuts out of text fields. Toolbar actions carry
        // the same command codes as the overflow menu.
        if B::BATCH
            && self.picker.is_none()
            && matches!(self.mode, Mode::Browse | Mode::Actions(_))
            && matches!(key.code, KeyCode::Char('a' | 'f'))
        {
            if key.modifiers == KeyModifiers::CONTROL {
                return self.dispatch_action(key.code);
            }
            return Handled::No;
        }
        if self.picker.is_none()
            && matches!(self.mode, Mode::Browse | Mode::Actions(_))
            && matches!(key.code, KeyCode::Char(c) if !matches!(c,'n'|'1'..='7'|' '))
        {
            return Handled::No;
        }
        // Some terminals encode the AltGr field separator as Ctrl+Alt+|.
        // Do not capture other application shortcuts.
        let chord = KeyModifiers::CONTROL | KeyModifiers::ALT;
        let separator = matches!(self.mode, Mode::Edit(..))
            && key.code == KeyCode::Char('|')
            && key.modifiers.contains(chord);
        let save = robotou_core::suggest::save_key(&key)
            && matches!(self.mode, Mode::Edit(..) | Mode::Paste(_));
        if self.picker.is_none()
            && key.code == KeyCode::Char(' ')
            && key.modifiers == KeyModifiers::CONTROL
        {
            if let Mode::Edit(_, draft) = &self.mode {
                if draft.destination.is_some_and(|d| d.focused) {
                    return self.dispatch_action(KeyCode::F(2));
                }
                match draft.form.fields::<B>().get(draft.field()) {
                    Some(Field::Tags | Field::List) => self.complete_field(true),
                    Some(field) if field.selectable() => {
                        return self.dispatch_action(KeyCode::F(2))
                    }
                    _ => return Handled::No,
                }
                return Handled::Yes;
            }
        }
        if key.code == KeyCode::Enter
            && key.modifiers == KeyModifiers::SHIFT
            && matches!(self.mode, Mode::Edit(..))
        {
            // Never let a disabled Save and add fall through to a normal save.
            return self.save_and_continue();
        }
        if save {
            self.suggestions.close();
        }
        // Bulk creation requires the explicit Save action, even after a paste
        // that ended with a newline.
        if matches!(self.mode, Mode::Paste(_)) && key.code == KeyCode::Enter {
            return Handled::Yes;
        }
        if key.modifiers.intersects(chord) && !separator && !save {
            return Handled::No;
        }
        if save && self.picker.is_some() {
            if let Err(err) = self.pick(Pick::Key(KeyCode::Enter)) {
                self.message = err.to_string();
                return Handled::Yes;
            }
        }
        self.dispatch_action(if save { KeyCode::Enter } else { key.code })
    }
    fn dispatch_action(&mut self, code: KeyCode) -> Handled {
        let result = self.apply(code);
        match result {
            Ok(handled) => handled,
            Err(e) => {
                if !e.is::<Stale>() || !self.keep_conflicting_draft() {
                    self.message = e.to_string();
                }
                Handled::Yes
            }
        }
    }
}
impl<B: Board> Pane for Planner<B> {
    fn kind(&self) -> PaneKind {
        PaneKind::Addon {
            addon: AddonId::new(B::ID).unwrap(),
            view: ViewId::new("panel").unwrap(),
        }
    }
    fn title(&self) -> String {
        tr(B::TITLE).to_string()
    }
    fn hints(&self) -> Vec<(String, String)> {
        use crate::hintbar::{choice_hints, completion_hints, pairs};
        if self.sync_panel.is_some() {
            return vec![];
        }
        if self.suggestions.is_open() {
            return completion_hints();
        }
        if self.picker.is_some() {
            return choice_hints();
        }
        match &self.mode {
            Mode::Edit(_, draft) => {
                let mut hints = pairs(&[("Ctrl+S", "save"), ("Tab", "next field")]);
                if draft.destination.is_some_and(|d| d.focused) {
                    hints.push(("Space".into(), "Calendar".into()));
                    return hints;
                }
                match draft.form.fields::<B>().get(draft.field()) {
                    Some(Field::List | Field::Tags) => {
                        hints.push(("Ctrl+Space".into(), "suggestions".into()))
                    }
                    Some(field) if field.selectable() => hints.push(("F2".into(), "choose".into())),
                    _ => {}
                }
                if self.can_add_another() {
                    hints.push(("Shift+Enter".into(), "save and add".into()));
                }
                hints
            }
            Mode::Paste(_) => pairs(&[("Ctrl+S", "save all"), ("↑↓", "scroll")]),
            Mode::Filter(_) => pairs(&[("Enter", "apply")]),
            Mode::Actions(_) => choice_hints(),
            Mode::Conflict(_) => pairs(&[("F4", "copy")]),
            Mode::Delete(_) => vec![],
            Mode::Browse if !self.marked.is_empty() => {
                pairs(&[("Space", "mark"), ("Ctrl+A", "select all")])
            }
            Mode::Browse if self.slot.is_some() => pairs(&[("Enter", "open")]),
            Mode::Browse if B::BATCH => {
                pairs(&[("n", "new"), ("Ctrl+F", "filter"), ("F5", "sync")])
            }
            Mode::Browse => pairs(&[("n", "new"), ("F5", "sync")]),
        }
    }
    fn wants_esc(&self) -> bool {
        self.sync_panel.is_some()
            || self.slot.is_some()
            || self.picker.is_some()
            || !matches!(self.mode, Mode::Browse)
            || !self.marked.is_empty()
    }
    fn popup_key(&mut self, key: KeyEvent, _: &mut Ctx) -> Handled {
        if self.wants_esc() {
            self.input(key)
        } else {
            Handled::No
        }
    }
    fn handle_key(&mut self, key: KeyEvent, _: &mut Ctx) -> Handled {
        self.input(key)
    }
    fn popup_paste(&mut self, s: &str, _: &mut Ctx) -> Handled {
        if let Some(panel) = &mut self.sync_panel {
            panel.paste(s);
            return Handled::Yes;
        }
        if self.picker.is_some() || matches!(self.mode, Mode::Conflict(_) | Mode::Actions(_)) {
            return Handled::Yes;
        }
        self.suggestions.close();
        if self.try_preview(s) {
            return Handled::Yes;
        }
        let s = if matches!(self.mode, Mode::Edit(..)) {
            s.trim_end_matches(['\r', '\n'])
        } else {
            s
        };
        if let Mode::Edit(_, text) | Mode::Filter(text) = &mut self.mode {
            if text.destination.is_some_and(|d| d.focused) {
                return Handled::Yes;
            }
            self.typing_value = true;
            self.message = text
                .insert(s)
                .err()
                .map(|e| e.to_string())
                .unwrap_or_default();
            if self.message.is_empty() {
                self.complete_field(false);
            }
            return Handled::Yes;
        }
        Handled::No
    }
    fn menu(&self) -> Vec<robotou_core::MenuItem> {
        if !matches!(self.mode, Mode::Browse) || self.picker.is_some() || self.sync_panel.is_some()
        {
            return vec![];
        }
        let (label, command) = if self.marked.is_empty() {
            ("More", "planner.more")
        } else {
            (self.toggle_command().1, "planner.toggle_marked")
        };
        std::iter::once((label, command))
            .chain(self.sibling())
            .chain(
                self.memo_source()
                    .map(|_| ("Open source memo", "planner.source_memo")),
            )
            .map(|(label, command)| robotou_core::MenuItem {
                key: String::new(),
                label: robotou_core::i18n::tr(label).into(),
                command: command.into(),
            })
            .collect()
    }
    fn run_command(&mut self, id: &str, args: &[String], ctx: &mut Ctx) -> bool {
        if matches!(
            (B::ID, id),
            ("calendar", "personal.open_event") | ("todo", "personal.open_task")
        ) {
            if !matches!(self.mode, Mode::Browse)
                || self.picker.is_some()
                || self.sync_panel.is_some()
                || !self.marked.is_empty()
            {
                self.message = tr("Finish the current form before opening a linked item.").into();
                return true;
            }
            let found = (|| -> Result<i64> {
                let [source, item] = args else {
                    anyhow::bail!("Invalid link")
                };
                let item = item.parse()?;
                self.board.reveal_link(
                    self.db.as_ref().context("No local profile")?,
                    source.parse()?,
                    item,
                )?;
                Ok(item)
            })();
            if let Ok(item) = found {
                self.refresh_following(Some(item));
                if self
                    .rows
                    .get(self.selected)
                    .and_then(|r| r.key)
                    .is_some_and(|k| k.0 == item)
                {
                    return true;
                }
            }
            self.message = tr("Linked item unavailable").into();
            return true;
        }
        if id == "planner.source_memo" {
            if let Some(source) = self.memo_source() {
                ctx.run(
                    if B::ID == "calendar" {
                        "personal.event_source"
                    } else {
                        "personal.task_source"
                    },
                    vec![source.to_string()],
                );
            }
            return true;
        }
        let from_memo = matches!(
            (B::ID, id),
            ("calendar", "personal.memo_event") | ("todo", "personal.memo_task")
        ) && (1..=2).contains(&args.len());
        if matches!(id, "planner.more" | "planner.toggle_marked")
            && Pane::menu(self)
                .iter()
                .any(|item| item.command.as_str() == id)
        {
            self.dispatch_action(if id == "planner.more" {
                KeyCode::Char('o')
            } else {
                self.toggle_command().0
            });
            return true;
        }
        let setup = id == "sync.calendar_setup" && B::ID == "calendar";
        if id == B::NEW || setup || from_memo {
            if matches!(self.mode, Mode::Browse)
                && self.sync_panel.is_none()
                && self.picker.is_none()
                && self.marked.is_empty()
            {
                if setup {
                    self.dispatch_action(KeyCode::Char('S'));
                    if let Some(panel) = &mut self.sync_panel {
                        panel.setup();
                    }
                } else {
                    self.dispatch_action(KeyCode::Char('n'));
                    if from_memo {
                        if let Mode::Edit(None, draft) = &mut self.mode {
                            draft.memo_source =
                                args.get(1).and_then(|s| s.parse().ok()).filter(|n| *n > 0);
                            // A pipe in a memo title must never populate another form field.
                            if let Err(error) = draft.insert(&args[0].replace('|', "｜")) {
                                self.message = error.to_string();
                            }
                        }
                    }
                }
            } else if from_memo {
                self.message = tr("Finish the current form before creating another draft.").into();
            }
            return true;
        }
        if id != "planner.refresh" {
            return false;
        }
        if matches!(self.mode, Mode::Browse) && self.picker.is_none() && self.marked.is_empty() {
            self.refresh()
        }
        true
    }
    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        if let Some(panel) = &mut self.sync_panel {
            if !ctx.double_click() && panel.mouse(ev) {
                self.close_sync();
            }
            return Handled::Yes;
        }
        if self.suggestions.is_open() {
            let action = self.suggestions.mouse(&ev);
            if self.complete_action(action) {
                return Handled::Yes;
            }
            if matches!(ev.kind, MouseEventKind::Down(MouseButton::Left)) {
                self.suggestions.close();
            }
        }
        let hit = self
            .hits
            .iter()
            .find(|(rect, _)| rect.contains((ev.column, ev.row).into()))
            .map(|(_, hit)| *hit);
        if self.picker.is_some() {
            let action = match (ev.kind, hit) {
                (MouseEventKind::Down(MouseButton::Left), Some(view::Hit::Pick(action))) => action,
                (MouseEventKind::ScrollUp, _) => Pick::Key(KeyCode::Up),
                (MouseEventKind::ScrollDown, _) => Pick::Key(KeyCode::Down),
                _ => return Handled::Yes,
            };
            if let Err(error) = self.pick(action) {
                self.message = error.to_string();
            }
            return Handled::Yes;
        }
        if let (MouseEventKind::Down(MouseButton::Left), Some(view::Hit::Dialog(key))) =
            (ev.kind, hit)
        {
            if matches!(self.mode, Mode::Actions(_)) && key != KeyCode::Esc {
                // A click identifies its row directly. Enter would activate the keyboard cursor.
                self.mode = Mode::Browse;
                self.hits.clear();
                return self.dispatch_action(key);
            }
            if self.wants_esc() {
                return self.dispatch_action(key);
            }
        }
        if matches!(self.mode, Mode::Actions(_) | Mode::Paste(_)) {
            return match ev.kind {
                MouseEventKind::ScrollUp => self.input(KeyCode::Up.into()),
                MouseEventKind::ScrollDown => self.input(KeyCode::Down.into()),
                _ => Handled::Yes,
            };
        }
        if matches!(
            (ev.kind, hit),
            (
                MouseEventKind::Down(MouseButton::Left),
                Some(view::Hit::SaveAnother)
            )
        ) {
            return self.save_and_continue();
        }
        if let Mode::Edit(_, text) = &mut self.mode {
            if let (
                MouseEventKind::Down(MouseButton::Left),
                Some(view::Hit::Destination(outlook)),
            ) = (ev.kind, hit)
            {
                if let Some(dest) = text.destination.as_mut().filter(|d| d.selectable) {
                    dest.focused = true;
                    dest.outlook = outlook;
                    self.message.clear();
                }
                return Handled::Yes;
            }
            if let (MouseEventKind::Down(MouseButton::Left), Some(view::Hit::QuickDate(date))) =
                (ev.kind, hit)
            {
                self.message = text
                    .set_date(text.form.fields::<B>(), date)
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_default();
                self.hits.clear();
                return Handled::Yes;
            }
            if let (MouseEventKind::Down(MouseButton::Left), Some(view::Hit::Field(index))) =
                (ev.kind, hit)
            {
                if let Some(dest) = &mut text.destination {
                    dest.focused = false;
                }
                let Some(&field) = text.form.fields::<B>().get(index) else {
                    return Handled::Yes;
                };
                if matches!(field, Field::List | Field::Tags) {
                    if let Err(error) = text.goto_field(index) {
                        self.message = error.to_string();
                    } else {
                        self.complete_field(true);
                    }
                    return Handled::Yes;
                }
                self.picker = Picker::new(field, index, text, &self.rows);
                if self.picker.is_none() {
                    if let Err(error) = text.goto_field(index) {
                        self.message = error.to_string();
                    }
                }
            }
            return Handled::Yes;
        }
        if !matches!(self.mode, Mode::Browse) {
            return Handled::Yes;
        }
        if matches!(ev.kind, MouseEventKind::Down(MouseButton::Left)) {
            // Completing an item can move another task or event under the cursor.
            if self.last_check.is_some_and(|(x, y, at)| {
                (x, y) == (ev.column, ev.row)
                    && (ctx.double_click()
                        || ctx.triple_click()
                        || at.elapsed() < std::time::Duration::from_millis(350))
            }) {
                return Handled::Yes;
            }
            self.last_check = None;
        }
        match ev.kind {
            MouseEventKind::ScrollUp => self.input(KeyCode::Up.into()),
            MouseEventKind::ScrollDown => self.input(KeyCode::Down.into()),
            MouseEventKind::Down(MouseButton::Left) => match hit {
                Some(view::Hit::Key(code)) => self.dispatch_action(code),
                Some(view::Hit::ClearFilter) => {
                    if let Some(query) = self.board.filter() {
                        query.clear();
                        self.selected = 0;
                        self.refresh();
                    }
                    Handled::Yes
                }
                Some(view::Hit::Sibling) => {
                    if let Some((_, command)) = self.sibling() {
                        if !ctx.double_click() && !ctx.triple_click() {
                            ctx.run(command, vec![]);
                        }
                    }
                    Handled::Yes
                }
                Some(view::Hit::Complete(index, key)) => {
                    if !self.day_popup
                        && self.marked.is_empty()
                        && !ctx.double_click()
                        && !ctx.triple_click()
                        && self.rows.get(index).and_then(Row::task_key) == Some(key)
                    {
                        self.last_check = Some((ev.column, ev.row, std::time::Instant::now()));
                        self.select(index);
                        return self.dispatch_action(KeyCode::Char('D'));
                    }
                    Handled::Yes
                }
                Some(view::Hit::Row(index)) => {
                    self.select(index);
                    if B::BATCH && ev.column < 2 {
                        return self.input(KeyCode::Char(' ').into());
                    }
                    if ctx.double_click() {
                        return self.input(KeyCode::Enter.into());
                    }
                    Handled::Yes
                }
                Some(view::Hit::Band(band)) => {
                    self.select_band(band);
                    if ctx.double_click() {
                        return self.input(KeyCode::Enter.into());
                    }
                    Handled::Yes
                }
                Some(view::Hit::Day(index)) => {
                    self.select(index);
                    if ctx.double_click() {
                        return self.input(KeyCode::Char('3').into());
                    }
                    Handled::Yes
                }
                Some(
                    view::Hit::Field(_)
                    | view::Hit::Destination(_)
                    | view::Hit::SaveAnother
                    | view::Hit::QuickDate(_)
                    | view::Hit::Pick(_)
                    | view::Hit::Dialog(_),
                )
                | None => Handled::No,
            },
            _ => Handled::No,
        }
    }
    fn render(&mut self, area: Rect, buf: &mut Buffer, _: bool, _: &mut Vec<ScrollbarRegion>) {
        if let Some(panel) = &mut self.sync_panel {
            panel.draw(area, buf);
        } else {
            self.draw(area, buf);
        }
    }
    fn tick_ctx(&mut self, ctx: &mut Ctx) -> bool {
        if self
            .sync_panel
            .as_ref()
            .is_some_and(|panel| panel.wants_settings())
        {
            self.close_sync();
            ctx.run("settings.show", vec![format!("sync.{}", B::ID)]);
            return true;
        }
        self.tick()
    }
    fn tick(&mut self) -> bool {
        let Some(panel) = &mut self.sync_panel else {
            return false;
        };
        if !panel.tick() {
            return false;
        }
        if let Some(result) = panel.quick_result() {
            self.close_sync();
            if self.message.is_empty() {
                self.message = result;
            }
        }
        true
    }
}

#[cfg(test)]
mod interactions;

#[cfg(test)]
pub(crate) fn test_planner<B: Board>(root: Option<PathBuf>) -> Box<dyn Pane> {
    Box::new(Planner::<B>::new(root))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(crate) fn unavailable<B: Board>(specific: KeyCode, foreign: KeyCode) {
        let mut p = Planner::<B>::new(None);
        assert!(p.db.is_none());
        let error = p.message.clone();
        assert!(!error.is_empty());
        for key in [
            KeyCode::Down,
            KeyCode::Up,
            KeyCode::Enter,
            KeyCode::Char('1'),
            KeyCode::Char('n'),
            KeyCode::Delete,
        ] {
            assert_eq!(p.input(key.into()), Handled::Yes, "{key:?}");
            assert_eq!(p.message, error);
            assert!(matches!(p.mode, Mode::Browse));
        }
        assert_eq!(p.dispatch_action(specific), Handled::Yes);
        assert_eq!(p.message, error);
        for key in [
            KeyCode::Esc,
            KeyCode::Tab,
            KeyCode::F(1),
            KeyCode::Char('?'),
            foreign,
        ] {
            assert_eq!(p.input(key.into()), Handled::No, "{key:?}");
        }
    }

    pub(crate) fn browse<B: Board>(root: &Path) {
        let mut p = Planner::<B>::new(Some(root.to_path_buf()));
        p.message = "must survive an unrelated key".into();
        for key in [KeyCode::Tab, KeyCode::F(1), KeyCode::Char('?')] {
            let handled = p.input(key.into());
            assert_eq!(handled, Handled::No);
            assert!(!p.message.is_empty(), "unexpected refresh");
        }
        assert_eq!(p.input(KeyCode::Char('2').into()), Handled::Yes);
        assert!(p.message.is_empty());
    }

    pub(crate) fn separator<B: Board>(root: &Path) {
        let mut p = Planner::<B>::new(Some(root.to_path_buf()));
        p.apply(KeyCode::Char('n')).unwrap();
        let event = KeyEvent::new(
            KeyCode::Char('|'),
            KeyModifiers::ALT | KeyModifiers::CONTROL,
        );
        assert_eq!(p.popup_key(event, &mut Ctx::new()), Handled::Yes);
        assert!(matches!(p.mode, Mode::Edit(_, ref draft) if draft.left.ends_with('|')));
        let ctrl = KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL);
        assert_eq!(p.popup_key(ctrl, &mut Ctx::new()), Handled::No);
    }
}
