//! Per-user Telnet and serial profiles. Never store login data or reconnect on startup.
use crate::{
    app::{App, DockKind, Focus},
    modes::Mode,
};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use robotou_core::{
    i18n::tr,
    session::{atomic_write, AtomicWrite},
    t,
};
use robotou_term::session::device::{self, Endpoint};
use std::{
    fs, io,
    path::{Path, PathBuf},
};
mod form;
use form::Form;
#[cfg(test)]
mod tests;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    name: String,
    endpoint: Endpoint,
}
impl Profile {
    fn tab(&self) -> String {
        format!(
            "{} · {}",
            if matches!(self.endpoint, Endpoint::Telnet { .. }) {
                "Telnet"
            } else {
                "Serial"
            },
            self.name
        )
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && name.chars().count() <= 80
        && !name.chars().any(char::is_control)
}

fn load(path: &Path) -> Result<Vec<Profile>, String> {
    let bytes = match fs::read(path) {
        Ok(v) => v,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.to_string()),
    };
    let invalid = || t!("Invalid terminal profiles. Check terminal-connections.json.");
    let list: Vec<Profile> = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let mut names = std::collections::HashSet::new();
    if !list
        .iter()
        .all(|p| valid_name(&p.name) && p.endpoint.valid() && names.insert(p.name.to_lowercase()))
    {
        return Err(invalid());
    }
    Ok(list)
}

#[derive(Debug)]
enum Page {
    List,
    Actions(usize),
    Edit(Form),
    Remove(usize),
    Close(usize),
}

#[derive(Debug)]
pub(crate) struct Picker {
    path: PathBuf,
    profiles: Vec<Profile>,
    tabs: Vec<(String, bool)>,
    page: Page,
    pub(crate) selected: usize,
    error: Option<String>,
}

enum Action {
    Stay,
    Exit,
    Open(Profile),
    Close(String),
    Refresh,
}

impl Picker {
    fn open(path: PathBuf, tabs: Vec<(String, bool)>) -> Result<Self, String> {
        let profiles = load(&path)?;
        Ok(Self {
            path,
            profiles,
            tabs,
            page: Page::List,
            selected: 0,
            error: None,
        })
    }
    fn store(&mut self, profiles: Vec<Profile>) -> Result<(), String> {
        let io = |e: io::Error| e.to_string();
        fs::create_dir_all(self.path.parent().unwrap()).map_err(io)?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.path.with_extension("lock"))
            .map_err(io)?;
        lock.try_lock()
            .map_err(|_| t!("Terminal profiles are busy. Try again."))?;
        if load(&self.path)? != self.profiles {
            return Err(t!("Profiles changed elsewhere. Cancel and press F5."));
        }
        let data = serde_json::to_vec_pretty(&profiles).map_err(|e| e.to_string())?;
        atomic_write(&self.path, &data, AtomicWrite::Replace).map_err(io)?;
        self.profiles = profiles;
        Ok(())
    }
    fn list(&mut self, index: usize) {
        self.page = Page::List;
        self.choose(index);
    }
    fn edit(&mut self, f: Form) {
        self.page = Page::Edit(f);
        self.selected = 0;
    }
    fn has_tab(&self, i: usize) -> bool {
        self.tabs
            .iter()
            .any(|(name, _)| *name == self.profiles[i].tab())
    }
    pub(crate) fn header(&self) -> String {
        if let Some(err) = &self.error {
            return err.clone();
        }
        match &self.page {
            Page::List => tr("Local connections · Telnet is unencrypted").into(),
            Page::Actions(i) => self.profiles[*i].endpoint.description(),
            Page::Remove(i) => t!(
                "Delete saved profile {name}?",
                name = self.profiles[*i].name
            ),
            Page::Close(i) => t!("Close terminal {name}?", name = self.profiles[*i].name),
            Page::Edit(f) => f.header(self.selected),
        }
    }
    pub(crate) fn rows(&self) -> Vec<String> {
        match &self.page {
            Page::List => {
                let mut list = vec![
                    format!("＋ {}", tr("New Telnet session")),
                    format!("＋ {}", tr("New serial session")),
                ];
                for p in &self.profiles {
                    let state = match self.tabs.iter().find(|(name, _)| *name == p.tab()) {
                        Some((_, true)) => "● ",
                        Some(_) => "○ ",
                        None => "",
                    };
                    list.push(format!("{state}{}   {}", p.name, p.endpoint.description()));
                }
                list
            }
            Page::Actions(i) => {
                let mut list = vec![
                    tr("Connect / show terminal").into(),
                    tr("Edit profile").into(),
                    tr("Delete profile").into(),
                ];
                if self.has_tab(*i) {
                    list.push(tr("Close terminal").into())
                }
                list
            }
            Page::Remove(_) => vec![tr("Cancel").into(), tr("Delete profile").into()],
            Page::Close(_) => vec![tr("Cancel").into(), tr("Close terminal").into()],
            Page::Edit(f) => f.rows(self.selected),
        }
    }
    pub(crate) fn keys(&self) -> Vec<(&'static str, &'static str)> {
        match &self.page {
            Page::List => vec![
                ("Enter", "open"),
                ("n", "new"),
                ("F2", "Edit profile"),
                ("Delete", "Delete profile"),
                ("x", "Close terminal"),
                ("F5", "refresh"),
                ("Esc", "close"),
            ],
            Page::Edit(f) => f.keys(),
            _ => vec![("Enter", "confirm"), ("↑↓", "choose"), ("Esc", "cancel")],
        }
    }
    pub(crate) fn choose(&mut self, index: usize) {
        if let Page::Edit(f) = &mut self.page {
            f.focus_changed();
        }
        self.selected = index.min(self.rows().len().saturating_sub(1));
        self.error = None;
    }
    pub(crate) fn paste(&mut self, text: &str) {
        if let Page::Edit(f) = &mut self.page {
            f.insert(self.selected, text);
            self.error = None;
        }
    }
    fn actions(&mut self, i: usize) {
        self.page = Page::Actions(i);
        self.selected = 0;
    }
    fn profile_action(&mut self, i: usize, which: usize) -> Result<Action, String> {
        match which {
            0 => return Ok(Action::Open(self.profiles[i].clone())),
            1 | 2 if self.has_tab(i) => {
                return Err(t!(
                    "Close this terminal before editing or deleting its profile."
                ))
            }
            1 => self.edit(Form::existing(i, &self.profiles[i])),
            2 => {
                self.page = Page::Remove(i);
                self.selected = 0;
            }
            3 if self.has_tab(i) => {
                self.page = Page::Close(i);
                self.selected = 0;
            }
            _ => (),
        }
        Ok(Action::Stay)
    }
    fn save(&mut self, connect: bool) -> Result<Action, String> {
        let Page::Edit(f) = &mut self.page else {
            return Ok(Action::Stay);
        };
        f.focus_changed();
        let p = f.profile().map_err(|(field, why)| {
            self.selected = field;
            why
        })?;
        let i = f.original.unwrap_or(self.profiles.len());
        if self
            .profiles
            .iter()
            .enumerate()
            .any(|(n, old)| n != i && old.name.to_lowercase() == p.name.to_lowercase())
        {
            self.selected = 0;
            return Err(t!("Choose a unique profile name."));
        }
        let mut next = self.profiles.clone();
        if i == next.len() {
            next.push(p.clone());
        } else {
            next[i] = p.clone();
        }
        self.store(next)?;
        self.list(i + 2);
        Ok(if connect {
            Action::Open(p)
        } else {
            Action::Stay
        })
    }
    fn input(&mut self, key: KeyEvent, click: bool) -> Result<Action, String> {
        use KeyCode::*;
        self.error = None;
        if let Page::Edit(f) = &mut self.page {
            match f.input(&mut self.selected, key, click)? {
                form::ResultKey::Stay => (),
                form::ResultKey::Back => {
                    let row = f.original.map_or(usize::from(f.serial), |n| n + 2);
                    self.list(row);
                }
                form::ResultKey::Save(connect) => return self.save(connect),
            }
            return Ok(Action::Stay);
        }
        match key.code {
            Up | BackTab => self.choose(self.selected.saturating_sub(1)),
            Down | Tab => self.choose(self.selected + 1),
            Home => self.choose(0),
            End => self.choose(usize::MAX),
            Esc => match self.page {
                Page::List => return Ok(Action::Exit),
                Page::Actions(i) | Page::Remove(i) | Page::Close(i) => self.list(i + 2),
                _ => (),
            },
            _ => match self.page {
                Page::List => match key.code {
                    Char('n') => self.edit(Form::new(self.selected == 1)),
                    F(5) => return Ok(Action::Refresh),
                    Enter if self.selected < 2 => self.edit(Form::new(self.selected == 1)),
                    Enter if click => self.actions(self.selected - 2),
                    Enter => return self.profile_action(self.selected - 2, 0),
                    F(2) | Delete | Char('x') | Right if self.selected >= 2 => {
                        let i = self.selected - 2;
                        if key.code == Right {
                            self.actions(i)
                        } else {
                            return self.profile_action(
                                i,
                                match key.code {
                                    F(2) => 1,
                                    Delete => 2,
                                    _ => 3,
                                },
                            );
                        }
                    }
                    _ => (),
                },
                Page::Actions(i) if key.code == Enter => {
                    return self.profile_action(i, self.selected)
                }
                Page::Remove(i) if key.code == Enter => {
                    if self.selected == 1 {
                        let mut next = self.profiles.clone();
                        next.remove(i);
                        self.store(next)?;
                    }
                    self.list(i + 2);
                }
                Page::Close(i) if key.code == Enter => {
                    let close = self.selected == 1;
                    self.list(i + 2);
                    if close {
                        return Ok(Action::Close(self.profiles[i].tab()));
                    }
                }
                _ => (),
            },
        }
        Ok(Action::Stay)
    }
}

impl App {
    fn device_tabs(&mut self) -> Vec<(String, bool)> {
        self.terminal_pane_mut()
            .map(|t| t.device_sessions())
            .unwrap_or_default()
    }
    pub(crate) fn open_devices(&mut self, id: &str, args: &[String]) -> anyhow::Result<()> {
        let path = robotou_core::config::config_dir()
            .ok_or_else(|| anyhow::anyhow!(t!("no profile directory")))?
            .join("terminal-connections.json");
        let mut picker = Picker::open(path, self.device_tabs()).map_err(anyhow::Error::msg)?;
        match id {
            "sessions.devices" if args.is_empty() => (),
            "sessions.telnet" | "sessions.serial" if args.len() <= 2 => {
                let mut f = Form::new(id == "sessions.serial");
                if let Some(address) = args.first() {
                    f.values[0] = address.clone();
                    f.values[1] = address.clone();
                }
                if let Some(value) = args.get(1) {
                    f.values[2] = value.clone();
                }
                picker.edit(f);
            }
            _ => anyhow::bail!(t!(
                "Use sessions devices, telnet [host [port]] or serial [device [baud]]."
            )),
        }
        self.mode = Mode::Devices(Box::new(picker));
        Ok(())
    }
    pub(crate) fn device_key(&mut self, key: KeyEvent, clicked: Option<usize>) {
        if key.kind != KeyEventKind::Press
            && !matches!(key.code, KeyCode::Up | KeyCode::Down | KeyCode::Backspace)
        {
            return;
        }
        let Mode::Devices(mut p) = std::mem::take(&mut self.mode) else {
            unreachable!()
        };
        if let Some(i) = clicked {
            p.choose(i);
        }
        let result = p
            .input(key, clicked.is_some())
            .and_then(|action| match action {
                Action::Stay => Ok(false),
                Action::Exit => Ok(true),
                Action::Open(profile) => {
                    let title = profile.tab();
                    let pane = self
                        .terminal_pane_mut()
                        .ok_or_else(|| t!("Terminal unavailable"))?;
                    pane.open_device(&title, profile.endpoint)?;
                    if self.focus != Focus::Dock(DockKind::Terminal) {
                        self.toggle_dock(DockKind::Terminal);
                    }
                    Ok(true)
                }
                Action::Close(name) => {
                    if let Some(pane) = self.terminal_pane_mut() {
                        if pane.device_sessions().iter().any(|(tab, _)| tab == &name) {
                            pane.close_named(&name);
                        }
                    }
                    p.tabs = self.device_tabs();
                    Ok(false)
                }
                Action::Refresh => {
                    p.profiles = load(&p.path)?;
                    p.tabs = self.device_tabs();
                    p.choose(p.selected);
                    Ok(false)
                }
            });
        if !matches!(result, Ok(true)) {
            if let Err(msg) = result {
                p.error = Some(msg)
            }
            self.mode = Mode::Devices(p);
        }
        self.overlay_scrollbar_content.changed();
    }
}
