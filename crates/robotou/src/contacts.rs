//! Local address book, independent of accounts and the mail recipient cache.
mod edit;
mod store;
mod view;
use crate::information::Photo;
use crate::personal::{self, Draft};
use anyhow::{Context, Result};
use edit::Form;
use ratatui::{
    buffer::Buffer,
    crossterm::event::{
        KeyCode as K, KeyEvent, KeyEventKind, KeyModifiers as M, MouseButton, MouseEvent,
        MouseEventKind as Mouse,
    },
    layout::Rect,
};
use robotou_addon_api::{AddonId, Registry, ViewId};
use robotou_core::{i18n::tr, suggest, t, Ctx, Handled, Pane, PaneKind, ScrollbarRegion};
use rusqlite::Connection;
use std::path::PathBuf;
use store::{Person, AVATAR, COMPANY, LABELS};

pub fn register(r: &mut Registry) {
    personal::register_panel(
        r,
        personal::PanelSpec {
            id: "contacts",
            title: "Address book",
            icon: "☷",
            open: "Open address book",
            command: "contacts.open",
            new: "contacts.new",
            new_title: "New contact",
            new_slash: "contacts new",
        },
        |root| Box::new(Book::new(root)),
    );
}
#[derive(Default)]
enum Mode {
    #[default]
    Browse,
    Search(Draft),
    Delete(personal::Key),
    Edit(Box<Form>),
}
#[derive(Clone, Copy)]
enum Hit {
    Row(usize),
    Field(usize),
    Key(KeyEvent),
}
#[derive(Default)]
struct Book {
    root: Option<PathBuf>,
    db: Option<Connection>,
    people: Vec<Person>,
    defaults: std::collections::HashMap<String, i64>,
    visible: Vec<usize>,
    filter: String,
    selected: usize,
    photo: Option<Photo>,
    qr: Option<qrcode::QrCode>,
    mode: Mode,
    note: String,
    hits: Vec<(Rect, Hit)>,
    detail: Rect,
    offset: usize,
    max: usize,
}
impl Book {
    fn new(root: Option<PathBuf>) -> Self {
        let mut b = Self {
            root,
            ..Default::default()
        };
        if let Err(e) = b.refresh(0) {
            b.note = e.to_string();
        }
        b
    }
    fn current(&self) -> Option<&Person> {
        self.people.get(*self.visible.get(self.selected)?)
    }
    fn refresh(&mut self, id: i64) -> Result<()> {
        if self.db.is_none() {
            self.db = Some(personal::open(
                self.root
                    .as_deref()
                    .context(tr("Address book unavailable"))?,
                store::SCHEMA,
            )?);
        }
        self.people = store::load(self.db.as_ref().unwrap())?;
        self.defaults = store::defaults(self.db.as_ref().unwrap())?;
        let query = self.filter.to_lowercase();
        self.visible = self
            .people
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                p.fields.iter().any(|s| s.to_lowercase().contains(&query))
                    || p.extras.iter().any(|(k, v)| {
                        k.to_lowercase().contains(&query) || v.to_lowercase().contains(&query)
                    })
            })
            .map(|(i, _)| i)
            .collect();
        self.choose(
            self.visible
                .iter()
                .position(|i| self.people[*i].id() == id)
                .unwrap_or(self.selected),
        );
        Ok(())
    }
    fn choose(&mut self, i: usize) {
        self.selected = i.min(self.visible.len().saturating_sub(1));
        self.offset = 0;
        self.qr = self
            .current()
            .and_then(|p| qrcode::QrCode::new(p.vcard().as_bytes()).ok());
        self.photo = self
            .current()
            .and_then(|p| store::avatar(self.db.as_ref()?, p.id()).ok().flatten())
            .map(Photo::new);
    }
    fn sender_choice(&self) -> Option<(&'static str, &'static str)> {
        if !matches!(self.mode, Mode::Browse) {
            return None;
        }
        let p = self.current()?;
        let address = p.fields[2].trim();
        if address.is_empty() {
            return None;
        }
        if self.defaults.get(&address.to_ascii_lowercase()) == Some(&p.id()) {
            Some(("Clear preferred sender contact", "contacts.clear_sender"))
        } else if self.people.iter().any(|other| {
            other.id() != p.id() && other.fields[2].trim().eq_ignore_ascii_case(address)
        }) {
            Some((
                "Prefer this contact for this email address",
                "contacts.prefer_sender",
            ))
        } else {
            None
        }
    }
    fn open_sender(&mut self, address: &str) -> Result<()> {
        if !matches!(self.mode, Mode::Browse) {
            self.note = tr("Finish the open contact form first.").into();
            return Ok(());
        }
        self.filter.clear();
        self.refresh(0)?;
        self.note.clear();
        let matches: Vec<_> = self
            .people
            .iter()
            .enumerate()
            .filter(|(_, p)| p.fields[2].trim().eq_ignore_ascii_case(address))
            .map(|(i, _)| i)
            .collect();
        if let Some(preferred) = self.defaults.get(&address.to_ascii_lowercase()) {
            if let Some(&index) = matches.iter().find(|&&i| self.people[i].id() == *preferred) {
                self.choose(index);
                return Ok(());
            }
        }
        match matches.as_slice() {
            [] => {
                let mut person = Person::default();
                person.fields[2] = address.to_owned();
                self.mode = Mode::Edit(Box::new(Form::new(person, &self.people)));
                self.note = tr("Review the sender before saving a new contact.").into();
            }
            [index] => self.choose(*index),
            _ => {
                self.filter = address.to_owned();
                self.visible = matches;
                self.choose(0);
                self.note = tr("Several contacts share this address. Select one.").into();
            }
        }
        Ok(())
    }
    fn input(&mut self, key: KeyEvent) -> Result<Handled> {
        let key = suggest::form_key(key);
        let code = key.code;
        if key.kind == KeyEventKind::Release
            || (key.kind == KeyEventKind::Repeat
                && !matches!(
                    code,
                    K::Up | K::Down | K::Left | K::Right | K::Backspace | K::Delete | K::Char(_)
                ))
        {
            return Ok(Handled::Yes);
        }
        if key.kind == KeyEventKind::Repeat && key.modifiers.intersects(M::CONTROL | M::ALT) {
            return Ok(Handled::Yes);
        }
        if key.kind == KeyEventKind::Repeat && matches!(&self.mode, Mode::Edit(f) if f.discard) {
            return Ok(Handled::Yes);
        }
        if key.kind == KeyEventKind::Repeat
            && !matches!(self.mode, Mode::Edit(_) | Mode::Search(_))
            && !matches!(code, K::Up | K::Down)
        {
            return Ok(Handled::Yes);
        }
        let ctrl = key.modifiers == M::CONTROL;
        if key.modifiers.intersects(M::ALT | M::CONTROL)
            && !(ctrl && matches!(code, K::Char('f' | 's' | ' ') | K::Delete))
        {
            return Ok(Handled::No);
        }
        self.note.clear();
        let target = self.current().and_then(|p| p.key);
        let id = self.current().map_or(0, Person::id);
        match &mut self.mode {
            Mode::Browse => match code {
                K::Char('f') if ctrl => self.mode = Mode::Search(Draft::new(self.filter.clone())),
                K::Esc if !self.filter.is_empty() => {
                    self.filter.clear();
                    self.refresh(id)?;
                }
                K::Up => self.choose(self.selected.saturating_sub(1)),
                K::Down => self.choose(self.selected + 1),
                K::PageDown => self.offset = (self.offset + 5).min(self.max),
                K::PageUp => self.offset = self.offset.saturating_sub(5),
                K::Char('n') => {
                    self.mode = Mode::Edit(Box::new(Form::new(Person::default(), &self.people)))
                }
                K::F(2) | K::Enter if id != 0 => {
                    self.mode = Mode::Edit(Box::new(Form::new(
                        self.current().unwrap().clone(),
                        &self.people,
                    )))
                }
                K::F(5) => self.refresh(id)?,
                K::Delete if !ctrl => {
                    if let Some(key) = target {
                        self.mode = Mode::Delete(key);
                    }
                }
                _ => return Ok(Handled::No),
            },
            Mode::Search(d) => match code {
                K::Esc => self.mode = Mode::Browse,
                K::Enter => {
                    self.filter = d.value();
                    self.selected = 0;
                    self.mode = Mode::Browse;
                    self.refresh(0)?;
                }
                _ if !ctrl => d.edit(code)?,
                _ => (),
            },
            Mode::Delete(target) => match code {
                K::Esc | K::Char('n') => self.mode = Mode::Browse,
                K::Char('y') => {
                    store::delete(
                        self.db.as_ref().context(tr("Address book unavailable"))?,
                        *target,
                    )?;
                    self.mode = Mode::Browse;
                    self.refresh(0)?;
                }
                _ => (),
            },
            Mode::Edit(form) => {
                if form.discard {
                    match code {
                        K::Char('y') if key.kind == KeyEventKind::Press => self.mode = Mode::Browse,
                        K::Esc | K::Char('n') => form.discard = false,
                        _ => (),
                    }
                } else if suggest::save_key(&key) {
                    if form.choices.is_open() {
                        form.choices.close();
                        return Ok(Handled::Yes);
                    }
                    let id = form.save(
                        self.db.as_ref().context(tr("Address book unavailable"))?,
                        &self.people,
                    )?;
                    self.mode = Mode::Browse;
                    self.filter.clear();
                    self.refresh(id)?;
                } else if ctrl {
                    match code {
                        K::Char(' ') => form.suggest(&self.people, true),
                        K::Delete if key.kind == KeyEventKind::Press => form.remove(),
                        _ => (),
                    }
                } else if code == K::Esc && !form.choices.is_open() {
                    if form.changed(&self.people) {
                        form.discard = true;
                    } else {
                        self.mode = Mode::Browse;
                    }
                } else {
                    form.key(key, &self.people)?;
                }
            }
        }
        Ok(Handled::Yes)
    }
    fn press(&mut self, k: KeyEvent) -> Handled {
        self.hits.clear();
        self.input(k).unwrap_or_else(|e| {
            self.note = e.to_string();
            Handled::Yes
        })
    }
}
impl Pane for Book {
    fn kind(&self) -> PaneKind {
        PaneKind::Addon {
            addon: AddonId::new("contacts").unwrap(),
            view: ViewId::new("panel").unwrap(),
        }
    }
    fn title(&self) -> String {
        t!("Address book")
    }
    fn unsaved_files(&self) -> Vec<String> {
        if matches!(&self.mode, Mode::Edit(f) if f.changed(&self.people)) {
            vec![t!("Address book")]
        } else {
            Vec::new()
        }
    }
    fn wants_esc(&self) -> bool {
        !matches!(self.mode, Mode::Browse) || !self.filter.is_empty()
    }
    fn hints(&self) -> Vec<(String, String)> {
        match &self.mode {
            Mode::Browse if self.visible.is_empty() => {
                let mut items = vec![("n", "New contact"), ("Ctrl+F", "Find"), ("F5", "refresh")];
                if !self.filter.is_empty() {
                    items.push(("Esc", "Clear filter"));
                }
                items
            }
            Mode::Browse => {
                let mut items = vec![
                    ("n", "New contact"),
                    ("Enter", "Edit"),
                    ("Ctrl+F", "Find"),
                    ("Delete", "Delete"),
                    ("F5", "refresh"),
                ];
                if !self.filter.is_empty() {
                    items.push(("Esc", "Clear filter"));
                }
                items
            }
            Mode::Edit(f) if f.discard => vec![("y", "Discard"), ("Esc", "cancel")],
            Mode::Edit(f) if f.choices.is_open() => {
                vec![("↑↓", "Select"), ("Tab", "apply"), ("Esc", "Close")]
            }
            Mode::Edit(f) if f.dropdown() => vec![
                ("Ctrl+S", "Save"),
                ("Tab", "Next"),
                ("Ctrl+Space", "Suggestions"),
                ("Esc", "cancel"),
            ],
            Mode::Edit(_) => vec![("Ctrl+S", "Save"), ("Tab", "Next"), ("Esc", "cancel")],
            Mode::Delete(_) => vec![("y", "Delete"), ("Esc", "cancel")],
            Mode::Search(_) => vec![("Enter", "Find"), ("Esc", "cancel")],
        }
        .into_iter()
        .map(|(k, v)| (k.to_string(), tr(v).into()))
        .collect()
    }
    fn menu(&self) -> Vec<robotou_core::MenuItem> {
        let items: &[(&str, &str)] = match &self.mode {
            Mode::Browse
                if crate::addons::is_enabled("mail")
                    && self
                        .current()
                        .is_some_and(|p| !p.fields[2].trim().is_empty()) =>
            {
                &[("Write email to contact", "contacts.email")]
            }
            Mode::Edit(f) if !f.discard && !f.choices.is_open() => &[
                ("Add field", "contacts.field"),
                ("Add relationship", "contacts.relationship"),
                ("Remove pair", "contacts.remove"),
            ],
            _ => &[],
        };
        items
            .iter()
            .copied()
            .chain(self.sender_choice())
            .map(|(label, id)| robotou_core::MenuItem {
                key: String::new(),
                label: tr(label).into(),
                command: id.into(),
            })
            .collect()
    }
    fn run_command(&mut self, id: &str, args: &[String], ctx: &mut Ctx) -> bool {
        if matches!(id, "contacts.prefer_sender" | "contacts.clear_sender") {
            if self.sender_choice().is_some_and(|(_, action)| action == id) {
                if let (Some(db), Some(p)) = (&self.db, self.current()) {
                    let key = p.id();
                    let clear = id == "contacts.clear_sender";
                    self.note = match store::prefer(db, p, clear).and_then(|()| self.refresh(key)) {
                        Ok(()) if clear => tr("Preferred contact cleared").into(),
                        Ok(()) => tr("Preferred contact saved").into(),
                        Err(e) => e.to_string(),
                    }
                }
            }
            return true;
        }
        if id == "personal.sender_contact" {
            let [address] = args else {
                return false;
            };
            if let Err(err) = self.open_sender(address) {
                self.note = err.to_string();
            }
            return true;
        }
        if id == "contacts.email" && matches!(self.mode, Mode::Browse) {
            if let Some(person) = self.current() {
                let address = person.fields[2].trim();
                let valid = address.split_once('@').is_some_and(|(user, domain)| {
                    !user.is_empty() && !domain.is_empty() && !domain.contains('@')
                }) && !address.contains([',', ';', '<', '>', ':'])
                    && !address.chars().any(|c| c.is_whitespace() || c.is_control());
                if valid {
                    ctx.run("personal.contact_mail", vec![address.to_owned()]);
                } else {
                    self.note = tr("Enter one email address for this contact.").into();
                }
            }
            return true;
        }
        let action = match (&self.mode, id) {
            (Mode::Edit(_), "contacts.field") => Some(K::F(3).into()),
            (Mode::Edit(_), "contacts.relationship") => Some(K::F(4).into()),
            (Mode::Edit(_), "contacts.remove") => Some(KeyEvent::new(K::Delete, M::CONTROL)),
            _ => None,
        };
        if let Some(key) = action {
            self.press(key);
            return true;
        }
        if !matches!(id, "contacts.new" | "planner.refresh") {
            return false;
        }
        if matches!(self.mode, Mode::Browse) {
            self.press(K::F(5).into());
            if id == "contacts.new" {
                self.press(K::Char('n').into());
            }
        }
        true
    }
    fn handle_key(&mut self, k: KeyEvent, _: &mut Ctx) -> Handled {
        if matches!(k.code, K::F(3 | 4)) || (k.code == K::Delete && k.modifiers == M::CONTROL) {
            return Handled::No;
        }
        self.press(k)
    }
    fn popup_key(&mut self, k: KeyEvent, ctx: &mut Ctx) -> Handled {
        if !matches!(self.mode, Mode::Browse) || (self.wants_esc() && k.code == K::Esc) {
            self.handle_key(k, ctx)
        } else {
            Handled::No
        }
    }
    fn popup_paste(&mut self, text: &str, _: &mut Ctx) -> Handled {
        let d = match &mut self.mode {
            Mode::Edit(f) if f.discard => return Handled::Yes,
            Mode::Edit(f) => {
                f.choices.close();
                &mut f.fields[f.at]
            }
            Mode::Search(d) => d,
            _ => return Handled::No,
        };
        self.note = d
            .insert(text.trim())
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        Handled::Yes
    }
    fn tick(&mut self) -> bool {
        if let Mode::Edit(f) = &mut self.mode {
            if f.at == AVATAR {
                return f.choices.poll(&f.fields[AVATAR].value());
            }
        }
        false
    }
    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        if let Mode::Edit(f) = &mut self.mode {
            if f.choices.is_open() {
                let action = f.choices.mouse(&ev);
                if f.apply(action) {
                    return Handled::Yes;
                }
            }
        }
        match ev.kind {
            Mouse::ScrollUp | Mouse::ScrollDown if !matches!(self.mode, Mode::Browse) => {
                Handled::Yes
            }
            Mouse::ScrollUp | Mouse::ScrollDown
                if self.detail.contains((ev.column, ev.row).into()) =>
            {
                self.offset = if ev.kind == Mouse::ScrollUp {
                    self.offset.saturating_sub(3)
                } else {
                    (self.offset + 3).min(self.max)
                };
                Handled::Yes
            }
            Mouse::ScrollUp => self.press(K::Up.into()),
            Mouse::ScrollDown => self.press(K::Down.into()),
            Mouse::Down(MouseButton::Left) => {
                if let Some((_, hit)) = self
                    .hits
                    .iter()
                    .copied()
                    .find(|(r, _)| r.contains((ev.column, ev.row).into()))
                {
                    match hit {
                        Hit::Key(k) => return self.press(k),
                        Hit::Row(i) => {
                            self.choose(i);
                            if ctx.double_click() {
                                return self.press(K::Enter.into());
                            }
                        }
                        Hit::Field(i) => {
                            if let Mode::Edit(f) = &mut self.mode {
                                f.focus(i);
                                if f.dropdown() {
                                    f.suggest(&self.people, true)
                                }
                            }
                        }
                    }
                }
                Handled::Yes
            }
            _ => Handled::No,
        }
    }
    fn render(&mut self, area: Rect, buf: &mut Buffer, _: bool, _: &mut Vec<ScrollbarRegion>) {
        self.draw(area, buf)
    }
}

#[cfg(test)]
mod tests;
