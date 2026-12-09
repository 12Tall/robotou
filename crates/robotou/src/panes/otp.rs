//! The OTP tab: 2FA codes from an encrypted vault (`<data dir>/otp/codes.json`).
//!
//! The vault is an Ente Auth encrypted export (see `robotou_otp::ente`), so Ente can import it
//! with the same passphrase, and robotou imports Ente's exports, plain or encrypted. The
//! passphrase (shared with the mail tab) is asked once per run, or not at all once remembered
//! in the system's credential store (see `crate::remember`); the vault locks again after
//! [`AUTO_LOCK`] without a key press here (and opens by itself when shown, if remembered), or
//! with `L` (then it is asked until robotou restarts). Deriving the key takes about a second, so it runs on a thread.
//!
//! Keys: ↑↓ choose, Enter/c copy the code, / filter, a add (an otpauth:// URI), i import a file,
//! d delete (asks), n next code of a counter (HOTP) entry, L lock.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use robotou_core::clipboard::Clipboard;
use robotou_core::i18n::tr;
use robotou_core::suggest::{Action as SuggestAction, SuggestionList};
use robotou_core::t;
use robotou_core::{Ctx, Handled, Pane, PaneKind};
use robotou_otp::{
    Cost, Entry, ImportFile, Keyring, Kind, Recall, Unlocked, UriError, Vault, VaultError,
};
use zeroize::Zeroizing;

use super::list::{enter, render_rows, render_text, rows_from, set_first, ListCursor, ListMouse};

/// How long the vault stays open without a key press in this tab.
pub const AUTO_LOCK: Duration = Duration::from_secs(10 * 60);

/// Passphrases shorter than this are refused for a new vault.
const MIN_PASSPHRASE: usize = 8;

/// The vault file under the data dir.
pub fn vault_path() -> Option<PathBuf> {
    robotou_core::config::data_dir().map(|d| d.join("otp").join("codes.json"))
}

type Opened = Result<(Vault, Vec<(usize, UriError)>), VaultError>;
type Imported = Result<robotou_otp::vault::Decoded, VaultError>;

/// A line of typed text; `secret` ones are drawn as dots and wiped when dropped.
#[derive(Default)]
struct Input {
    text: Zeroizing<String>,
    secret: bool,
}

impl Input {
    fn secret() -> Self {
        Self {
            text: Zeroizing::new(String::new()),
            secret: true,
        }
    }

    /// Edits for a printable key, Backspace and Ctrl+U. False for other keys.
    fn key(&mut self, key: &KeyEvent) -> bool {
        match key.code {
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.text.clear();
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.text.push(c);
            }
            KeyCode::Backspace => {
                self.text.pop();
            }
            _ => return false,
        }
        true
    }

    fn paste(&mut self, text: &str) {
        // One line: a pasted URI often ends in a newline.
        self.text.push_str(text.trim_end_matches(['\r', '\n']));
    }

    fn shown(&self) -> String {
        if self.secret {
            "•".repeat(self.text.chars().count())
        } else {
            self.text.to_string()
        }
    }
}

/// What the open vault is asking for.
enum Prompt {
    Filter,
    Add(Input),
    /// The local file to import and its shared suggestion list.
    ImportPath(Input, SuggestionList),
    ImportPassword(ImportFile, Input),
    /// Delete the entry at this vault index? `y` deletes.
    Delete(usize),
}

struct Open {
    vault: Vault,
    cursor: ListCursor,
    filter: String,
    prompt: Option<Prompt>,
    importing: Option<Receiver<Imported>>,
}

enum State {
    /// No vault file yet: choose a passphrase, then type it again.
    Create {
        first: Input,
        again: Option<Input>,
    },
    /// Type the passphrase.
    Locked(Input),
    /// Deriving the key.
    /// Deriving the key; with the passphrase typed, kept for the other vault.
    Unlocking(Receiver<Opened>, Option<Zeroizing<String>>),
    Open(Box<Open>),
    /// No data dir: nowhere to keep a vault.
    NoPlace,
}

/// The OTP tab.
pub struct OtpPane {
    path: Option<PathBuf>,
    cost: Cost,
    state: State,
    content: robotou_core::scrollbar::ScrollContent,
    clipboard: Clipboard,
    /// The last thing that happened, and whether it was a problem.
    message: Option<(String, bool)>,
    last_key: Instant,
    /// The passphrase shared with the mail tab, and the generation of it last followed.
    keyring: Arc<Keyring>,
    seen: u64,
    /// The mail vault: when it exists, its passphrase is this vault's too.
    sibling: Option<PathBuf>,
    /// The second last drawn, so the tick redraws once a second.
    drawn_second: u64,
    now: fn() -> u64,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl OtpPane {
    pub fn new() -> Self {
        Self::with(vault_path(), Cost::MODERATE, Clipboard::new())
            .sharing(Keyring::shared(), super::mail::vault_path())
    }

    /// Shares the passphrase through `keyring` with the vault at `sibling`.
    pub fn sharing(mut self, keyring: Arc<Keyring>, sibling: Option<PathBuf>) -> Self {
        self.keyring = keyring;
        self.sibling = sibling;
        self.state = self.start();
        self
    }

    /// A pane on the vault at `path`, deriving keys at `cost`.
    pub fn with(path: Option<PathBuf>, cost: Cost, clipboard: Clipboard) -> Self {
        let mut pane = Self {
            path,
            cost,
            state: State::NoPlace,
            content: robotou_core::scrollbar::ScrollContent::new(),
            clipboard,
            message: None,
            last_key: Instant::now(),
            keyring: Keyring::new(),
            seen: 0,
            sibling: None,
            drawn_second: 0,
            now: unix_now,
        };
        pane.state = pane.start();
        pane
    }

    /// Locked, or a new vault to make when neither vault exists yet.
    fn start(&self) -> State {
        let sibling = self.sibling.as_ref().is_some_and(|p| p.exists());
        match &self.path {
            None => State::NoPlace,
            Some(p) if p.exists() || sibling => State::Locked(Input::secret()),
            Some(_) => State::Create {
                first: Input::secret(),
                again: None,
            },
        }
    }

    /// Whether a field or the filter is being typed: pasted text goes there.
    fn takes_text(&self) -> bool {
        match &self.state {
            State::Locked(_) | State::Create { .. } => true,
            State::Open(open) => matches!(
                open.prompt,
                Some(
                    Prompt::Add(_)
                        | Prompt::ImportPath(..)
                        | Prompt::ImportPassword(..)
                        | Prompt::Filter
                )
            ),
            _ => false,
        }
    }

    /// Pastes `text` into the field or the filter being typed; nothing otherwise.
    fn paste(&mut self, text: &str) {
        let input = match &mut self.state {
            State::Locked(input) => Some(input),
            State::Create { first, again } => Some(again.as_mut().unwrap_or(first)),
            State::Open(open) => match &mut open.prompt {
                Some(Prompt::Add(i))
                | Some(Prompt::ImportPath(i, _))
                | Some(Prompt::ImportPassword(_, i)) => Some(i),
                Some(Prompt::Filter) => {
                    open.filter.push_str(text.trim());
                    None
                }
                _ => None,
            },
            _ => None,
        };
        if let Some(input) = input {
            input.paste(text);
        }
    }

    fn say(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), false));
    }

    fn warn(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), true));
    }

    /// Forgets the vault and its key, the mail tab's too.
    pub fn lock(&mut self) {
        self.seen = self.keyring.lock();
        self.lock_here();
    }

    fn lock_here(&mut self) {
        if matches!(self.state, State::Open(_) | State::Unlocking(..)) {
            self.state = self.start();
            self.say(t!("locked"));
        }
    }

    /// Locked on the user's word (`L`, the lock command): the remembered passphrase does not
    /// open it again in this run.
    fn lock_on_purpose(&mut self) {
        self.seen = self.keyring.hold();
        self.lock_here();
    }

    /// The vaults the shared key opens: this one and the other tab's.
    fn vaults(&self) -> Vec<PathBuf> {
        self.path.iter().chain(&self.sibling).cloned().collect()
    }

    /// Follows the other tab: locks when it locked, opens when it unlocked.
    fn follow_keyring(&mut self) -> bool {
        let (unlocked, generation) = self.keyring.get();
        if generation == self.seen {
            return false;
        }
        self.seen = generation;
        match unlocked {
            None => self.lock_here(),
            Some(u) if matches!(self.state, State::Locked(_) | State::Create { .. }) => {
                self.open_by_key(u)
            }
            Some(_) => return false,
        }
        true
    }

    /// Opens with the key the other tab unlocked: no passphrase asked.
    fn open_by_key(&mut self, unlocked: Unlocked) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let result = if path.exists() {
                Vault::open_unlocked(&path, &unlocked)
            } else {
                Vault::create_with_key(&path, unlocked.key).map(|v| (v, Vec::new()))
            };
            let _ = tx.send(result);
        });
        self.state = State::Unlocking(rx, None);
    }

    fn open_mut(&mut self) -> Option<&mut Open> {
        match &mut self.state {
            State::Open(open) => Some(open),
            _ => None,
        }
    }

    /// Indices into the vault's entries that the filter lets through, in vault order.
    fn visible(open: &Open) -> Vec<usize> {
        let needle = open.filter.to_lowercase();
        open.vault
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| needle.is_empty() || e.label().to_lowercase().contains(&needle))
            .map(|(i, _)| i)
            .collect()
    }

    fn selected(open: &Open) -> Option<usize> {
        Self::visible(open).get(open.cursor.selected).copied()
    }

    fn save(&mut self) {
        let Some(open) = self.open_mut() else { return };
        if let Err(e) = open.vault.save() {
            self.warn(t!("not saved: {e}", e));
        }
    }

    fn copy_selected(&mut self) {
        let now = (self.now)();
        let Some(open) = self.open_mut() else { return };
        let Some(i) = Self::selected(open) else {
            return;
        };
        let entry = &open.vault.entries[i];
        let code = Zeroizing::new(entry.params.code(now));
        let label = entry.label();
        self.clipboard.set(&code);
        self.say(t!("copied the code of {label}", label));
    }

    fn next_counter(&mut self) {
        let Some(open) = self.open_mut() else { return };
        let Some(i) = Self::selected(open) else {
            return;
        };
        let entry = &mut open.vault.entries[i];
        if entry.params.kind != Kind::Hotp {
            self.warn(t!(
                "n is for counter (HOTP) codes; this one changes with time"
            ));
            return;
        }
        entry.params.counter += 1;
        let counter = entry.params.counter;
        self.save();
        self.say(t!("counter now {counter}", counter));
    }

    fn unlock(&mut self, passphrase: Zeroizing<String>, create: bool) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let cost = self.cost;
        let sibling = self.sibling.clone();
        let (tx, rx) = channel();
        let typed = passphrase.clone();
        std::thread::spawn(move || {
            let result = match sibling {
                _ if create => Vault::create(&path, &passphrase, cost).map(|v| (v, Vec::new())),
                _ if path.exists() => Vault::open(&path, &passphrase),
                // Only the mail vault so far: this one takes its passphrase.
                Some(sibling) => robotou_otp::vault::key_of(&sibling, &passphrase)
                    .and_then(|key| Vault::create_with_key(&path, key))
                    .map(|v| (v, Vec::new())),
                None => Vault::open(&path, &passphrase),
            };
            let _ = tx.send(result);
        });
        self.state = State::Unlocking(rx, Some(typed));
        self.message = None;
    }

    fn start_import(&mut self, file: ImportFile, password: Zeroizing<String>) {
        let Some(open) = self.open_mut() else { return };
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let _ = tx.send(file.entries(&password));
        });
        open.importing = Some(rx);
        self.say(t!("importing…"));
    }

    /// Adds what one line holds: an `otpauth://` URI, a Google Authenticator export, or a setup
    /// key typed by hand, alone or after a name (`GitHub:me JBSW Y3DP EHPK 3PXP`).
    fn add_line(&mut self, text: &str) {
        let text = text.trim();
        let setup_key = Entry::from_setup_key(text, "").or_else(|| {
            let (name, key) = text.split_once(char::is_whitespace)?;
            Entry::from_setup_key(key, name)
        });
        let entries = match setup_key {
            Some(entry) => vec![entry],
            None => match robotou_otp::parse_any(text) {
                Ok(entries) => entries,
                Err(e) => return self.warn(t!("not added: {e}", e)),
            },
        };
        let total = entries.len();
        let label = entries[0].label();
        let Some(open) = self.open_mut() else { return };
        let new = open.vault.merge(entries);
        if new == 0 {
            self.warn(t!("{label} is already here", label));
            return;
        }
        open.filter.clear();
        open.cursor.selected = open.vault.entries.len() - 1;
        self.save();
        if total == 1 {
            self.say(t!("added {label}", label));
        } else {
            self.say(t!("imported {new} new of {total} codes", new, total));
        }
    }

    fn imported(&mut self, result: Imported) {
        match result {
            Ok((entries, errors)) => {
                let total = entries.len();
                let Some(open) = self.open_mut() else { return };
                let new = open.vault.merge(entries);
                if new > 0 {
                    self.save();
                }
                let mut text = t!("imported {new} new of {total} codes", new, total);
                if total > new {
                    text.push_str(&format!(" ({})", t!("{n} already here", n = total - new)));
                }
                if let Some((line, e)) = errors.first() {
                    text.push_str(&t!(
                        "; skipped {count} lines (line {line}: {e})",
                        count = errors.len(),
                        line,
                        e
                    ));
                    self.warn(text);
                } else {
                    self.say(text);
                }
            }
            Err(e) => self.warn(t!("import failed: {e}", e)),
        }
    }

    /// Keys while a prompt of the open vault is up.
    fn prompt_key(&mut self, key: &KeyEvent) {
        let Some(open) = self.open_mut() else { return };
        let Some(prompt) = open.prompt.take() else {
            return;
        };
        let enter = key.code == KeyCode::Enter;
        let esc = key.code == KeyCode::Esc;
        match prompt {
            Prompt::Filter => {
                match key.code {
                    KeyCode::Esc => open.filter.clear(),
                    KeyCode::Enter | KeyCode::Up | KeyCode::Down => {
                        open.cursor.handle_key(key, Self::visible(open).len());
                    }
                    KeyCode::Backspace => {
                        open.filter.pop();
                        open.cursor.selected = 0;
                        open.prompt = Some(Prompt::Filter);
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        open.filter.push(c);
                        open.cursor.selected = 0;
                        open.prompt = Some(Prompt::Filter);
                    }
                    _ => open.prompt = Some(Prompt::Filter),
                }
                if matches!(key.code, KeyCode::Up | KeyCode::Down) {
                    open.prompt = Some(Prompt::Filter);
                }
            }
            Prompt::Add(mut input) => {
                if enter {
                    let text = input.text.clone();
                    self.add_line(&text);
                } else if !esc {
                    input.key(key);
                    open.prompt = Some(Prompt::Add(input));
                }
            }
            Prompt::ImportPath(mut input, mut suggestions) => {
                if key.code == KeyCode::Char(' ') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    refresh_import_path(&input, &mut suggestions, false);
                    open.prompt = Some(Prompt::ImportPath(input, suggestions));
                } else {
                    match suggestions.key(key) {
                        SuggestAction::Accept(candidate) => {
                            input.text = Zeroizing::new(candidate.value);
                            refresh_import_path(&input, &mut suggestions, candidate.folder);
                            open.prompt = Some(Prompt::ImportPath(input, suggestions));
                        }
                        SuggestAction::Consumed => {
                            open.prompt = Some(Prompt::ImportPath(input, suggestions));
                        }
                        SuggestAction::Ignored if enter => {
                            let path = expand_home(input.text.trim());
                            match ImportFile::read(&path) {
                                Ok(file @ ImportFile::Encrypted(_)) => {
                                    open.prompt =
                                        Some(Prompt::ImportPassword(file, Input::secret()));
                                }
                                Ok(file) => self.start_import(file, Zeroizing::new(String::new())),
                                Err(e) => self.warn(format!("{e}")),
                            }
                        }
                        SuggestAction::Ignored if !esc => {
                            if input.key(key) {
                                refresh_import_path(&input, &mut suggestions, false);
                            }
                            open.prompt = Some(Prompt::ImportPath(input, suggestions));
                        }
                        SuggestAction::Ignored => {}
                    }
                }
            }
            Prompt::ImportPassword(file, mut input) => {
                if enter {
                    let password = input.text.clone();
                    self.start_import(file, password);
                } else if !esc {
                    input.key(key);
                    open.prompt = Some(Prompt::ImportPassword(file, input));
                }
            }
            Prompt::Delete(i) => {
                if key.code == KeyCode::Char('y') && i < open.vault.entries.len() {
                    let gone = open.vault.entries.remove(i);
                    open.cursor.clamp(Self::visible(open).len());
                    self.save();
                    self.say(t!("deleted {label}", label = gone.label()));
                } else {
                    self.say(t!("kept"));
                }
            }
        }
    }

    fn open_key(&mut self, key: &KeyEvent) -> Handled {
        let Some(open) = self.open_mut() else {
            return Handled::No;
        };
        if open.prompt.is_some() {
            self.prompt_key(key);
            return Handled::Yes;
        }
        let count = Self::visible(open).len();
        if open.cursor.handle_key(key, count) {
            return Handled::Yes;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Handled::No;
        }
        match key.code {
            KeyCode::Enter | KeyCode::Char('c') => self.copy_selected(),
            KeyCode::Char('/') => open.prompt = Some(Prompt::Filter),
            KeyCode::Char('a') => open.prompt = Some(Prompt::Add(Input::default())),
            KeyCode::Char('i') => {
                open.prompt = Some(Prompt::ImportPath(
                    Input::default(),
                    SuggestionList::default(),
                ))
            }
            KeyCode::Char('d') => {
                if let Some(i) = Self::selected(open) {
                    open.prompt = Some(Prompt::Delete(i));
                }
            }
            KeyCode::Char('n') => self.next_counter(),
            KeyCode::Char('L') => self.lock_on_purpose(),
            KeyCode::Esc if !open.filter.is_empty() => {
                open.filter.clear();
                open.cursor.selected = 0;
            }
            _ => return Handled::No,
        }
        Handled::Yes
    }

    /// The lines of the tab and the line of the selected entry.
    fn lines(&self) -> (Vec<Line<'static>>, Option<usize>) {
        let dim = Style::default().fg(Color::DarkGray);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let mut lines = Vec::new();
        let mut selected_line = None;
        let ask = |lines: &mut Vec<Line<'static>>, q: &str, input: &Input| {
            lines.push(Line::from(vec![
                Span::styled(format!("{q} "), bold),
                Span::raw(input.shown()),
                robotou_core::caret::bar(dim),
            ]));
        };
        match &self.state {
            State::NoPlace => {
                lines.push(Line::raw(tr(
                    "No data folder (set HOME or ROBOTOU_HOME), so there is nowhere to keep codes.",
                )));
            }
            State::Create { first, again } => {
                lines.push(Line::styled(tr("New 2FA vault"), bold));
                lines.push(Line::styled(
                    tr("Codes are kept encrypted with this passphrase (Argon2id + XChaCha20). It cannot be recovered."),
                    dim,
                ));
                lines.push(Line::styled(
                    tr("The vault is an Ente Auth encrypted export: Ente imports it with the same passphrase."),
                    dim,
                ));
                lines.push(Line::styled(
                    tr("One passphrase for the 2FA and mail vaults: unlocking either unlocks both."),
                    dim,
                ));
                lines.push(Line::raw(""));
                match again {
                    None => ask(&mut lines, tr("Choose a passphrase:"), first),
                    Some(again) => ask(&mut lines, tr("Type it again:"), again),
                }
            }
            State::Locked(input) => {
                lines.push(Line::styled(tr("2FA vault — locked"), bold));
                if let Some(path) = &self.path {
                    lines.push(Line::styled(path.display().to_string(), dim));
                }
                lines.push(Line::raw(""));
                if self.keyring.recall_state() == Recall::Running {
                    lines.push(Line::styled(
                        tr("Opening with the remembered passphrase…"),
                        dim,
                    ));
                } else {
                    ask(&mut lines, tr("Passphrase:"), input);
                }
            }
            State::Unlocking(..) => lines.push(Line::styled(tr("Unlocking…"), bold)),
            State::Open(open) => {
                let now = (self.now)();
                match &open.prompt {
                    Some(Prompt::Filter) => {
                        lines.push(Line::from(vec![
                            Span::styled("/", bold),
                            Span::raw(open.filter.clone()),
                            robotou_core::caret::bar(dim),
                            Span::styled(format!("  {}", tr("Enter keeps it, Esc clears it")), dim),
                        ]));
                    }
                    Some(Prompt::Add(input)) => {
                        ask(&mut lines, tr("Add (otpauth:// URI or setup key):"), input);
                    }
                    Some(Prompt::ImportPath(input, _)) => {
                        ask(
                            &mut lines,
                            tr("Import file (Ente export, plain or encrypted; otpauth:// list):"),
                            input,
                        );
                    }
                    Some(Prompt::ImportPassword(_, input)) => {
                        ask(&mut lines, tr("Password of the encrypted export:"), input);
                    }
                    Some(Prompt::Delete(i)) => {
                        let ask = Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD);
                        lines.push(Line::styled(
                            tr("Delete this code? y deletes it, other keys keep it"),
                            ask,
                        ));
                        if let Some(e) = open.vault.entries.get(*i) {
                            lines.push(Line::styled(format!("  {}", e.label()), ask));
                        }
                    }
                    None if !open.filter.is_empty() => {
                        lines.push(Line::styled(
                            t!("filter: {filter}", filter = open.filter),
                            dim,
                        ));
                    }
                    None => {}
                }
                let visible = Self::visible(open);
                if open.vault.entries.is_empty() {
                    lines.push(Line::styled(
                        tr("No codes yet: i imports an Ente export or otpauth:// list, a adds one URI."),
                        dim,
                    ));
                } else if visible.is_empty() {
                    lines.push(Line::styled(tr("No code matches the filter."), dim));
                }
                let width = visible
                    .iter()
                    .map(|&i| robotou_core::cells::width(&open.vault.entries[i].label()))
                    .max()
                    .unwrap_or(0)
                    .min(40);
                for (row, &i) in visible.iter().enumerate() {
                    if row == open.cursor.selected {
                        selected_line = Some(lines.len());
                    }
                    lines.push(entry_line(&open.vault.entries[i], now, width));
                }
            }
        }
        if let Some((text, problem)) = &self.message {
            let style = if *problem {
                Style::default().fg(Color::Red)
            } else {
                Style::default().fg(Color::Green)
            };
            lines.insert(0, Line::styled(text.clone(), style));
            selected_line = selected_line.map(|l| l + 1);
        }
        (lines, selected_line)
    }

    #[cfg(test)]
    fn set_clock(&mut self, now: fn() -> u64) {
        self.now = now;
    }

    /// Waits for the key derivation or an import to finish (tests).
    #[cfg(test)]
    fn settle(&mut self) {
        for _ in 0..500 {
            self.tick();
            let busy = match &self.state {
                State::Unlocking(..) => true,
                State::Open(open) => open.importing.is_some(),
                _ => false,
            };
            if !busy {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the OTP pane did not settle");
    }
}

impl Default for OtpPane {
    fn default() -> Self {
        Self::new()
    }
}

fn refresh_import_path(input: &Input, suggestions: &mut SuggestionList, after_folder: bool) {
    let cwd = std::env::current_dir().unwrap_or_default();
    if after_folder {
        suggestions.path_after_folder(&input.text, &cwd, false);
    } else {
        suggestions.path(&input.text, &cwd, false);
    }
}

/// `~/x` is the home folder's `x`.
fn expand_home(text: &str) -> PathBuf {
    match text.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(rest))
            .unwrap_or_else(|| PathBuf::from(text)),
        None => PathBuf::from(text),
    }
}

/// The code split in two halves, as authenticator apps show it: `123 456`.
fn grouped(code: &str) -> String {
    if code.len() < 6 {
        return code.to_string();
    }
    let (a, b) = code.split_at(code.len() / 2);
    format!("{a} {b}")
}

/// One entry: the code, the seconds left (red near the end), then the name.
fn entry_line(entry: &Entry, now: u64, width: usize) -> Line<'static> {
    let dim = Style::default().fg(Color::DarkGray);
    let code = Zeroizing::new(entry.params.code(now));
    let left = match entry.params.remaining(now) {
        Some(s) if s <= 5 => Span::styled(format!("{s:>3}s"), Style::default().fg(Color::Red)),
        Some(s) => Span::styled(format!("{s:>3}s"), dim),
        None => Span::styled(format!(" #{}", entry.params.counter), dim),
    };
    let label = robotou_core::cells::cut(&entry.label(), width);
    Line::from(vec![
        Span::raw("  "),
        Span::styled(
            format!("{:<11}", grouped(&code)),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        left,
        Span::raw("  "),
        Span::raw(label),
    ])
}

impl Pane for OtpPane {
    fn kind(&self) -> PaneKind {
        PaneKind::Otp
    }

    fn title(&self) -> String {
        match &self.state {
            State::Open(open) => t!("2FA codes ({n})", n = open.vault.entries.len()),
            _ => t!("2FA codes (locked)"),
        }
    }

    fn set_scrollbar(&mut self, part: robotou_core::ScrollbarPart, first: usize) {
        if part != robotou_core::ScrollbarPart::Otp {
            return;
        }
        let (_, selected_line) = self.lines();
        let Some(selected_line) = selected_line else {
            return;
        };
        let Some(open) = self.open_mut() else {
            return;
        };
        let base = selected_line.saturating_sub(open.cursor.selected);
        let rows = rows_from(base, Self::visible(open).len());
        set_first(&mut open.cursor, first, &rows);
    }

    fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        // Shown locked: open with the remembered passphrase, if there is one.
        if matches!(self.state, State::Locked(_)) {
            self.keyring.recall(self.vaults());
        }
        self.drawn_second = (self.now)();
        let (lines, selected) = self.lines();
        let total = lines.len();
        let first = match &self.state {
            State::Open(open) => open.cursor.top,
            _ => 0,
        };
        let position = robotou_core::ScrollPosition::new(total, area.height as usize, first);
        let content = robotou_core::scrollbar::content_area(area, position.total > position.shown);
        match (selected, self.open_mut()) {
            (Some(row), Some(open)) => render_rows(content, buf, lines, row, &mut open.cursor),
            _ => render_text(content, buf, lines),
        }
        let cursor = robotou_core::caret::position(buf, content);
        if let (Some(cursor), Some(open)) = (cursor, self.open_mut()) {
            if let Some(Prompt::ImportPath(_, suggestions)) = &mut open.prompt {
                suggestions.render(
                    content,
                    Rect::new(content.x, cursor.y, content.width, 1),
                    (content.x, content.y),
                    buf,
                );
            }
        }
        if selected.is_some() {
            let first = match &self.state {
                State::Open(open) => open.cursor.top,
                _ => 0,
            };
            if let Some(region) = robotou_core::scrollbar::draw(
                area,
                robotou_core::ScrollPosition::new(total, area.height as usize, first),
                robotou_core::ScrollbarPart::Otp,
                self.content.get(),
                focused,
                buf,
            ) {
                scrollbars.push(region);
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent, _ctx: &mut Ctx) -> Handled {
        self.content.changed();
        self.last_key = Instant::now();
        self.keyring.touch();
        // Ctrl+V or Ctrl+Shift+V that the terminal sends as a key, not as pasted text.
        if matches!(key.code, KeyCode::Char('v' | 'V'))
            && key.modifiers.contains(KeyModifiers::CONTROL)
            && self.takes_text()
        {
            match self.clipboard.get() {
                Some(text) => self.paste(&text),
                None => self.warn(t!("the clipboard is empty")),
            }
            return Handled::Yes;
        }
        let enter = key.code == KeyCode::Enter;
        match &mut self.state {
            State::NoPlace => Handled::No,
            // Typing ahead while the key is derived must not reach the app's shortcuts.
            State::Unlocking(..) => Handled::Yes,
            State::Open(_) => self.open_key(&key),
            State::Locked(input) => {
                if enter && !input.text.is_empty() {
                    let pass = input.text.clone();
                    self.unlock(pass, false);
                } else if !input.key(&key) {
                    return Handled::No;
                }
                Handled::Yes
            }
            State::Create { first, again } => {
                if !enter {
                    let target = again.as_mut().unwrap_or(first);
                    return if target.key(&key) {
                        Handled::Yes
                    } else if key.code == KeyCode::Esc && again.is_some() {
                        *again = None;
                        first.text.clear();
                        Handled::Yes
                    } else {
                        Handled::No
                    };
                }
                match again {
                    None if first.text.chars().count() < MIN_PASSPHRASE => {
                        self.warn(t!("use at least {n} characters", n = MIN_PASSPHRASE));
                    }
                    None => *again = Some(Input::secret()),
                    Some(a) if a.text != first.text => {
                        *again = None;
                        first.text.clear();
                        self.warn(t!("they differ; choose it again"));
                    }
                    Some(_) => {
                        let pass = first.text.clone();
                        self.unlock(pass, true);
                    }
                }
                Handled::Yes
            }
        }
    }

    /// The codes take clicks and the wheel while no prompt is open; a double click copies.
    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        if let Some(open) = self.open_mut() {
            if let Some(Prompt::ImportPath(input, suggestions)) = &mut open.prompt {
                match suggestions.mouse(&ev) {
                    SuggestAction::Accept(candidate) => {
                        input.text = Zeroizing::new(candidate.value);
                        refresh_import_path(input, suggestions, candidate.folder);
                        return Handled::Yes;
                    }
                    SuggestAction::Consumed => return Handled::Yes,
                    SuggestAction::Ignored => {}
                }
            }
        }
        let (_, selected_line) = self.lines();
        let Some(open) = self.open_mut() else {
            return Handled::No;
        };
        let (Some(line), None) = (selected_line, &open.prompt) else {
            return Handled::No;
        };
        // The codes are drawn one per row, the selected one at `line`.
        let rows = rows_from(line - open.cursor.selected, Self::visible(open).len());
        match open.cursor.mouse(&ev, ctx.double_click(), &rows) {
            Some(ListMouse::Activate) => self.handle_key(enter(), ctx),
            Some(ListMouse::Moved) => {
                self.last_key = Instant::now();
                self.keyring.touch();
                Handled::Yes
            }
            None => Handled::No,
        }
    }

    fn tick(&mut self) -> bool {
        let mut dirty = self.follow_keyring();
        if let Some(open) = self.open_mut() {
            if let Some(Prompt::ImportPath(input, suggestions)) = &mut open.prompt {
                dirty |= suggestions.poll(&input.text);
            }
        }
        if let State::Unlocking(rx, typed) = &self.state {
            match rx.try_recv() {
                Ok(Ok((mut vault, errors))) => {
                    if let Some(typed) = typed.clone() {
                        // The mail tab unlocked meanwhile, or this vault had a passphrase of
                        // its own: from now on it is sealed with the shared key.
                        let (shared, generation) = self.keyring.join(vault.key(), typed);
                        self.seen = generation;
                        if let Some(key) = shared {
                            if let Err(e) = vault.rekey(key) {
                                self.warn(e.to_string());
                            }
                        }
                    }
                    self.keyring.touch();
                    let count = vault.entries.len();
                    self.state = State::Open(Box::new(Open {
                        vault,
                        cursor: ListCursor::default(),
                        filter: String::new(),
                        prompt: None,
                        importing: None,
                    }));
                    self.last_key = Instant::now();
                    match errors.first() {
                        Some((line, e)) => self.warn(t!("{count} codes; {errors} unreadable lines dropped at the next save (line {line}: {e})", count, errors = errors.len(), line, e)),
                        None => self.say(t!("unlocked: {count} codes", count)),
                    }
                }
                Ok(Err(e)) => {
                    let by_key = typed.is_none();
                    self.state = self.start();
                    if by_key
                        && matches!(e, VaultError::Ente(robotou_otp::ente::Error::WrongPassword))
                    {
                        self.warn(t!("this vault has a passphrase of its own: type it once, and from then on the mail tab's opens it"));
                    } else {
                        self.warn(e.to_string());
                    }
                }
                Err(TryRecvError::Empty) => return dirty,
                Err(TryRecvError::Disconnected) => {
                    self.state = self.start();
                    self.warn(t!("unlocking stopped unexpectedly"));
                }
            }
            return true;
        }
        if let Some(open) = self.open_mut() {
            if let Some(rx) = &open.importing {
                match rx.try_recv() {
                    Ok(result) => {
                        open.importing = None;
                        self.imported(result);
                        dirty = true;
                    }
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => {
                        open.importing = None;
                        self.warn(t!("import stopped unexpectedly"));
                        dirty = true;
                    }
                }
            }
        }
        if matches!(self.state, State::Open(_)) {
            if self.keyring.idle() >= AUTO_LOCK {
                self.lock();
                return true;
            }
            // Codes and their seconds change every second.
            dirty |= (self.now)() != self.drawn_second;
        }
        dirty
    }

    fn wants_esc(&self) -> bool {
        match &self.state {
            State::Open(open) => open.prompt.is_some() || !open.filter.is_empty(),
            State::Create { again, .. } => again.is_some(),
            _ => false,
        }
    }

    fn hints(&self) -> Vec<(String, String)> {
        let pairs: &[(&str, &str)] = match &self.state {
            State::Open(open) => match open.prompt {
                Some(Prompt::Delete(_)) => &[("y", "delete"), ("other", "keep")],
                Some(Prompt::ImportPath(_, ref suggestions)) if suggestions.is_open() => &[
                    ("↑↓", "choose"),
                    ("Tab", "fill in"),
                    ("Enter", "choose"),
                    ("Esc", "close"),
                ],
                Some(Prompt::ImportPath(..)) => &[
                    ("Ctrl+Space", "complete"),
                    ("Enter", "ok"),
                    ("Esc", "cancel"),
                ],
                Some(_) => &[("Enter", "ok"), ("Esc", "cancel")],
                None => &[
                    ("Enter", "copy"),
                    ("/", "filter"),
                    ("a", "add"),
                    ("i", "import"),
                    ("d", "delete"),
                    ("n", "next (HOTP)"),
                    ("L", "lock"),
                ],
            },
            State::Locked(_) | State::Create { .. } => &[("Enter", "ok")],
            _ => &[],
        };
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn status(&self) -> Option<String> {
        match &self.state {
            State::Open(open) => Some(t!("{n} codes", n = open.vault.entries.len())),
            State::Unlocking(..) => Some(t!("unlocking")),
            _ => Some(t!("locked")),
        }
    }

    fn run_command(&mut self, id: &str, args: &[String], _ctx: &mut Ctx) -> bool {
        match id {
            "otp.paste" => {
                self.paste(args.first().map(String::as_str).unwrap_or_default());
                true
            }
            "otp.lock" => {
                self.lock_on_purpose();
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAIN: &str = concat!(
        "otpauth://totp/Example:alice@example.com?secret=JBSWY3DPEHPK3PXP&issuer=Example\n",
        "otpauth://hotp/Bank:dave?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=Bank&counter=5\n",
    );

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn typed(pane: &mut OtpPane, text: &str) {
        for c in text.chars() {
            pane.handle_key(key(KeyCode::Char(c)), &mut Ctx::new());
        }
    }

    fn enter(pane: &mut OtpPane) {
        pane.handle_key(key(KeyCode::Enter), &mut Ctx::new());
    }

    fn text(pane: &OtpPane) -> String {
        let (lines, _) = pane.lines();
        lines
            .iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn pane(dir: &std::path::Path) -> OtpPane {
        let mut p = OtpPane::with(
            Some(dir.join("otp/codes.json")),
            Cost::MIN,
            Clipboard::internal_only(),
        );
        p.set_clock(|| 1_700_000_000);
        p
    }

    /// A pane with a new vault holding `PLAIN`.
    fn unlocked(dir: &std::path::Path) -> OtpPane {
        let mut p = pane(dir);
        typed(&mut p, "long passphrase");
        enter(&mut p);
        typed(&mut p, "long passphrase");
        enter(&mut p);
        p.settle();
        let file = dir.join("plain.txt");
        std::fs::write(&file, PLAIN).unwrap();
        typed(&mut p, "i");
        p.run_command("otp.paste", &[file.display().to_string()], &mut Ctx::new());
        enter(&mut p);
        p.settle();
        p
    }

    #[test]
    fn create_needs_a_long_passphrase_typed_twice() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = pane(dir.path());
        typed(&mut p, "short");
        assert!(
            !text(&p).contains("short"),
            "the passphrase is drawn as dots"
        );
        enter(&mut p);
        assert!(text(&p).contains("at least 8"));
        typed(&mut p, " but now long");
        enter(&mut p);
        typed(&mut p, "different");
        enter(&mut p);
        assert!(text(&p).contains("they differ"));
        assert!(!dir.path().join("otp/codes.json").exists());
    }

    #[test]
    fn ctrl_v_pastes_the_clipboard_into_the_field_being_typed() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = pane(dir.path());
        let ctrl_v = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL);
        let ctrl_shift_v = KeyEvent::new(
            KeyCode::Char('V'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        );
        // The passphrase, typed twice: both times from the clipboard.
        p.clipboard.set("long passphrase\n");
        assert_eq!(p.handle_key(ctrl_v, &mut Ctx::new()), Handled::Yes);
        enter(&mut p);
        p.handle_key(ctrl_shift_v, &mut Ctx::new());
        enter(&mut p);
        p.settle();
        // A URI to add, from the clipboard.
        typed(&mut p, "a");
        p.clipboard
            .set("otpauth://totp/Pasted:me?secret=JBSWY3DPEHPK3PXP&issuer=Pasted");
        p.handle_key(ctrl_v, &mut Ctx::new());
        enter(&mut p);
        assert!(text(&p).contains("Pasted"), "{}", text(&p));
        // With nothing being typed, Ctrl+V is left to the app.
        assert_eq!(p.handle_key(ctrl_v, &mut Ctx::new()), Handled::No);
    }

    #[test]
    fn import_shows_codes_and_copy_puts_the_code_on_the_clipboard() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked(dir.path());
        let shown = text(&p);
        assert!(shown.contains("imported 2 new of 2 codes"), "{shown}");
        assert!(
            shown.contains("324 550") && shown.contains("Example (alice@example.com)"),
            "{shown}"
        );
        assert!(shown.contains("254 676") && shown.contains("#5"), "{shown}");
        enter(&mut p);
        assert_eq!(p.clipboard.get().as_deref(), Some("324550"));

        // n moves a counter code on and saves it.
        p.handle_key(key(KeyCode::Down), &mut Ctx::new());
        typed(&mut p, "n");
        assert!(text(&p).contains("#6"));

        // Locking forgets the codes; the passphrase brings them back, counter included.
        typed(&mut p, "L");
        assert!(text(&p).contains("locked") && !text(&p).contains("324 550"));
        typed(&mut p, "wrong");
        enter(&mut p);
        p.settle();
        assert!(text(&p).contains("wrong password"), "{}", text(&p));
        typed(&mut p, "long passphrase");
        enter(&mut p);
        p.settle();
        assert!(text(&p).contains("#6"), "{}", text(&p));
        let disk = std::fs::read_to_string(dir.path().join("otp/codes.json")).unwrap();
        assert!(!disk.contains("JBSWY3DP"));
    }

    #[test]
    fn importing_the_same_file_again_adds_nothing_and_filter_and_delete_work() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked(dir.path());
        typed(&mut p, "i");
        p.run_command(
            "otp.paste",
            &[dir.path().join("plain.txt").display().to_string()],
            &mut Ctx::new(),
        );
        enter(&mut p);
        p.settle();
        assert!(text(&p).contains("imported 0 new of 2 codes (2 already here)"));

        typed(&mut p, "/bank");
        enter(&mut p);
        assert!(!text(&p).contains("Example") && text(&p).contains("Bank (dave)"));
        typed(&mut p, "d");
        assert!(text(&p).contains("y deletes it"));
        typed(&mut p, "y");
        assert!(text(&p).contains("deleted Bank (dave)"));
        p.handle_key(key(KeyCode::Esc), &mut Ctx::new());
        assert!(text(&p).contains("324 550") && !text(&p).contains("254 676"));
    }

    #[test]
    fn add_one_uri_and_refuse_nonsense() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked(dir.path());
        typed(&mut p, "a");
        typed(&mut p, "not a uri");
        enter(&mut p);
        assert!(text(&p).contains("not added: not an otpauth:// URI"));
        typed(&mut p, "a");
        p.run_command(
            "otp.paste",
            &["otpauth://totp/Ex:me?secret=GEZDGNBVGY3TQOJQ\n".into()],
            &mut Ctx::new(),
        );
        enter(&mut p);
        assert!(text(&p).contains("added Ex (me)"), "{}", text(&p));
    }

    #[test]
    fn encrypted_ente_export_asks_for_its_password() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked(dir.path());
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../robotou-otp/tests/fixtures/ente-encrypted.json");
        typed(&mut p, "i");
        p.run_command(
            "otp.paste",
            &[fixture.display().to_string()],
            &mut Ctx::new(),
        );
        enter(&mut p);
        assert!(text(&p).contains("Password of the encrypted export"));
        typed(&mut p, "correct horse");
        enter(&mut p);
        p.settle();
        let shown = text(&p);
        assert!(
            shown.contains("imported 2 new of 4 codes (2 already here)"),
            "{shown}"
        );
        assert!(
            shown.contains("Steam (carol)") && shown.contains("2KM2P"),
            "{shown}"
        );
    }

    /// Ticks `pane` until it is no longer unlocking.
    fn settled(pane: &mut dyn Pane) -> String {
        for _ in 0..500 {
            pane.tick();
            let status = pane.status().unwrap_or_default();
            if status != "unlocking" {
                return status;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("still unlocking");
    }

    /// The passphrase in memory, as the system's credential store keeps it.
    #[derive(Default)]
    struct Remembered(std::sync::Mutex<Option<String>>);

    impl robotou_otp::PassphraseStore for Remembered {
        fn load(&self) -> Result<Option<Zeroizing<String>>, String> {
            Ok(self.0.lock().unwrap().clone().map(Zeroizing::new))
        }
        fn save(&self, passphrase: &str) -> Result<(), String> {
            *self.0.lock().unwrap() = Some(passphrase.into());
            Ok(())
        }
        fn forget(&self) -> Result<(), String> {
            *self.0.lock().unwrap() = None;
            Ok(())
        }
    }

    fn shown(p: &mut OtpPane) -> String {
        let area = Rect::new(0, 0, 80, 20);
        let mut buf = Buffer::empty(area);
        p.render(area, &mut buf, true, &mut Vec::new());
        text(p)
    }

    /// Ticks and draws until `want` holds (the remembered passphrase opens on a thread).
    fn until(p: &mut OtpPane, what: &str, want: impl Fn(&OtpPane) -> bool) {
        for _ in 0..500 {
            shown(p);
            p.tick();
            if want(p) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("{what}: {}", text(p));
    }

    #[test]
    fn a_remembered_passphrase_opens_the_tab_without_asking() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(Remembered::default());
        // First run: typed once, and remembered.
        let keyring = Keyring::new();
        keyring.set_store(store.clone());
        let mut first = pane(dir.path()).sharing(keyring, None);
        typed(&mut first, "long passphrase");
        enter(&mut first);
        typed(&mut first, "long passphrase");
        enter(&mut first);
        first.settle();
        until(&mut first, "remembered", |_| {
            store.0.lock().unwrap().is_some()
        });

        // Next run: shown, it opens by itself.
        let keyring = Keyring::new();
        keyring.set_store(store.clone());
        let mut next = pane(dir.path()).sharing(keyring.clone(), None);
        until(&mut next, "opened", |p| matches!(p.state, State::Open(_)));

        // Locked on purpose: it stays locked and asks.
        next.run_command("otp.lock", &[], &mut Ctx::new());
        for _ in 0..20 {
            shown(&mut next);
            next.tick();
        }
        assert!(matches!(next.state, State::Locked(_)), "{}", text(&next));
        assert!(text(&next).contains("Passphrase:"), "{}", text(&next));
    }

    #[test]
    fn one_passphrase_unlocks_and_locks_both_tabs() {
        let dir = tempfile::tempdir().unwrap();
        let (codes, accounts) = (
            dir.path().join("otp/codes.json"),
            dir.path().join("mail/vault"),
        );
        let keyring = Keyring::new();
        let mut otp = pane(dir.path()).sharing(keyring.clone(), Some(accounts.clone()));
        let mut mail = super::super::mail::MailPane::with(
            Some(accounts.clone()),
            Cost::MIN,
            Clipboard::internal_only(),
        )
        .sharing(keyring.clone(), Some(codes.clone()));
        // A new 2FA vault: the mail tab opens with its key, and makes its vault with it.
        typed(&mut otp, "long passphrase");
        enter(&mut otp);
        typed(&mut otp, "long passphrase");
        enter(&mut otp);
        assert_eq!(settled(&mut otp), "0 codes");
        assert_eq!(settled(&mut mail), "0 accounts");
        assert!(accounts.exists());
        // Locking one locks both.
        otp.lock();
        mail.tick();
        assert_eq!(mail.status().as_deref(), Some("locked"));
        // Unlocking the mail tab with the same passphrase opens the 2FA tab too.
        for c in "long passphrase".chars() {
            mail.handle_key(key(KeyCode::Char(c)), &mut Ctx::new());
        }
        mail.handle_key(key(KeyCode::Enter), &mut Ctx::new());
        assert_eq!(settled(&mut mail), "0 accounts");
        otp.tick();
        assert_eq!(settled(&mut otp), "0 codes");
    }

    #[test]
    fn shared_import_suggestions_take_a_row_and_a_second_tab_does_not_enter_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked(dir.path());
        let exports = dir.path().join("exports");
        std::fs::create_dir(&exports).unwrap();
        std::fs::write(
            exports.join("ente-a.txt"),
            "otpauth://totp/A:a?secret=JBSWY3DPEHPK3PXP\n",
        )
        .unwrap();
        std::fs::write(
            exports.join("ente-b.txt"),
            "otpauth://totp/Bee:b?secret=GEZDGNBVGY3TQOJQ\n",
        )
        .unwrap();
        let tab = || key(KeyCode::Tab);
        let field = |p: &OtpPane| match &p.state {
            State::Open(open) => match &open.prompt {
                Some(Prompt::ImportPath(input, _)) => input.text.to_string(),
                _ => panic!("no import prompt"),
            },
            _ => panic!("not open"),
        };
        let list_open = |p: &OtpPane| {
            matches!(
                &p.state,
                State::Open(open)
                    if matches!(&open.prompt, Some(Prompt::ImportPath(_, list)) if list.is_open())
            )
        };
        let wait_list = |p: &mut OtpPane| {
            for _ in 0..500 {
                p.tick();
                if list_open(p) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            panic!("no path suggestions: {}", text(p));
        };

        typed(&mut p, "i");
        typed(&mut p, &format!("{}/exp", dir.path().display()));
        wait_list(&mut p);
        p.handle_key(tab(), &mut Ctx::new());
        let base = format!("{}/exports/", dir.path().display());
        assert_eq!(field(&p), base, "Tab takes the highlighted folder");
        wait_list(&mut p);
        p.handle_key(tab(), &mut Ctx::new());
        assert_eq!(field(&p), base, "the folder's children start unhighlighted");

        typed(&mut p, "ente-a");
        wait_list(&mut p);
        p.handle_key(tab(), &mut Ctx::new());
        assert_eq!(field(&p), format!("{base}ente-a.txt"));
        enter(&mut p);
        p.settle();
        assert!(text(&p).contains("A (a)"), "{}", text(&p));
    }
}
