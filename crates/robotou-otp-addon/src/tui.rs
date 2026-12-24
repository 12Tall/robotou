//! The OTP tab: 2FA codes from an encrypted vault (`<data dir>/otp/codes.json`).
//!
//! The vault is an Ente Auth encrypted export (see `robotou_otp::ente`), so Ente can import it
//! with the same passphrase, and robotou imports Ente's exports, plain or encrypted. The
//! passphrase (shared with the mail tab) is asked once per run, or not at all once remembered
//! in the system credential store. L locks only OTP, leaving mail and sync running.
//! Deriving the key takes about a second, so it runs on a thread.
//!
//! Use arrows to select, Ctrl+C or double-click to copy, Tab to change groups,
//! Ctrl+F to filter, n to add and L to lock. Entry actions live in the menu.

mod desktop;
mod export;
mod qr;
use qr::Scan;
pub use qr::Screenshot;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use robotou_core::clipboard::Clipboard;
use robotou_core::i18n::tr;
use robotou_core::suggest::{Action as SuggestAction, SuggestionList};
use robotou_core::t;
use robotou_core::{Ctx, Handled, Pane, PaneKind};
use robotou_otp::{
    normalize_tags, Cost, Entry, ImportFile, Keyring, Kind, Recall, Unlocked, UriError, Vault,
    VaultError,
};
use zeroize::Zeroizing;

use robotou_core::list::{render_rows, render_text, set_first, ListCursor, ListMouse};

#[cfg(test)]
const FORMER_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Passphrases shorter than this are refused for a new vault.
const MIN_PASSPHRASE: usize = 8;

/// The vault file under the data dir.
pub fn vault_path() -> Option<PathBuf> {
    robotou_vault::otp_vault_path()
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

    fn with_text(text: &str) -> Self {
        Self {
            text: Zeroizing::new(text.to_string()),
            secret: false,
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
        // One line: a pasted URI often ends in a newline; collapse embedded line breaks too.
        let trimmed = text.trim_end_matches(['\r', '\n']);
        let clean = trimmed.replace("\r\n", " ").replace(['\r', '\n'], " ");
        self.text.push_str(&clean);
    }

    fn shown(&self) -> String {
        if self.secret {
            "•".repeat(self.text.chars().count())
        } else {
            sanitize_single_line(&self.text)
        }
    }
}

/// Replaces line breaks with `↵` and other control characters with spaces so a single-line
/// ratatui `Line` and its caret never receive raw CR/LF or control bytes.
fn sanitize_single_line(text: &str) -> String {
    text.replace("\r\n", "↵")
        .replace(['\n', '\r'], "↵")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Active tag group filter for the open vault.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum TagFilter {
    #[default]
    All,
    Tag(String),
    Untagged,
}

impl TagFilter {
    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::All, Self::All) | (Self::Untagged, Self::Untagged) => true,
            (Self::Tag(a), Self::Tag(b)) => a.to_lowercase() == b.to_lowercase(),
            _ => false,
        }
    }
}

/// What to do after manual vault passphrase verification succeeds for a note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoteGoal {
    Reveal,
    Edit,
}

/// Revealed note for a single selected entry; wiped immediately on drop.
struct RevealedNote {
    entry_index: usize,
    text: Zeroizing<String>,
}

/// Result of background manual passphrase verification for note access.
struct NoteVerifyResult {
    entry_index: usize,
    goal: NoteGoal,
    result: Result<(), VaultError>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NoteActionHit {
    Badge {
        row_index: usize,
        entry_index: usize,
    },
    Copy,
    Edit,
    Hide,
}

struct TagChipHit {
    row: usize,
    col_start: u16,
    col_end: u16,
    filter: TagFilter,
}

struct NoteHit {
    row: usize,
    col_start: u16,
    col_end: u16,
    action: NoteActionHit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupFocus {
    Available,
    NewGroup,
    Add,
    Save,
    Cancel,
}

impl GroupFocus {
    const ALL: [Self; 5] = [
        Self::Available,
        Self::NewGroup,
        Self::Add,
        Self::Save,
        Self::Cancel,
    ];
}

enum GroupPersistConflict {
    Missing,
    Changed(usize),
}

struct GroupEditor {
    entry_index: usize,
    original_entry: Entry,
    original: Vec<String>,
    candidates: Vec<String>,
    input: Input,
    focus: GroupFocus,
    groups: ListCursor,
    confirm_cancel: bool,
    error: Option<String>,
    notice: Option<String>,
}

impl GroupEditor {
    fn dirty(&self) -> bool {
        self.candidates != self.original
    }

    fn has_unsaved_input(&self) -> bool {
        self.dirty() || !self.input.text.is_empty()
    }

    fn move_focus(&mut self, forward: bool, has_groups: bool) {
        let current = GroupFocus::ALL
            .iter()
            .position(|focus| *focus == self.focus)
            .unwrap_or(0);
        let mut next = current;
        loop {
            next = if forward {
                (next + 1) % GroupFocus::ALL.len()
            } else {
                (next + GroupFocus::ALL.len() - 1) % GroupFocus::ALL.len()
            };
            let focus = GroupFocus::ALL[next];
            if has_groups || focus != GroupFocus::Available {
                self.focus = focus;
                break;
            }
        }
    }
}

#[derive(Clone)]
enum GroupAction {
    OpenEditor,
    CopyCode,
    ViewNote,
    EditNote,
    Toggle(String),
    Remove(String),
    FocusInput,
    Add,
    Save,
    Cancel,
    Discard,
    KeepEditing,
}

struct GroupHit {
    header: bool,
    row: usize,
    col_start: u16,
    col_end: u16,
    action: GroupAction,
}

struct Layout {
    /// Pinned header lines drawn at the top of the pane (message, tag bar, active prompt).
    header: Vec<Line<'static>>,
    /// Clickable tag filter chips inside `header` (`row` relative to `header` top).
    tag_chips: Vec<TagChipHit>,
    /// Scrollable body lines (entries + inline revealed note in `Open`, or full text otherwise).
    body: Vec<Line<'static>>,
    /// Line index inside `body` of the selected entry.
    selected_line: Option<usize>,
    /// Line index inside `body` of each visible entry (in visible order).
    entry_rows: Vec<usize>,
    /// Last line index inside `body` of the revealed note panel, if any.
    revealed_end_line: Option<usize>,
    /// Clickable note controls inside `body` (`row` relative to `body` top before scrolling).
    note_hits: Vec<NoteHit>,
    /// Entry actions and group editor controls, in the header or scrollable body.
    group_hits: Vec<GroupHit>,
    /// Selected available-group row while the group form has that list focused.
    group_selected_line: Option<usize>,
    /// Body rows occupied by available groups, in available-group order.
    group_rows: Vec<usize>,
}

/// What the open vault is asking for.
enum Prompt {
    Filter,
    Add(Input),
    Scan(Scan),
    /// The local file to import and its shared suggestion list.
    ImportPath(Input, SuggestionList),
    ImportPassword(ImportFile, Input),
    /// Delete the entry at this vault index? `y` deletes.
    Delete(usize),
    Export(Vec<usize>),
    /// Ask the user to type the vault passphrase manually before revealing/editing a note.
    NotePassphrase {
        entry_index: usize,
        goal: NoteGoal,
        input: Input,
    },
    /// Edit the note of an entry (only entered after manual passphrase verification).
    EditNote {
        entry_index: usize,
        input: Input,
    },
    /// Edit one entry's group memberships without changing the official vault value until save.
    EditGroups(GroupEditor),
    Badge(String, Input),
}

struct Open {
    selection: export::Selection,
    vault: Vault,
    cursor: ListCursor,
    filter: String,
    tag_filter: TagFilter,
    prompt: Option<Prompt>,
    importing: Option<Receiver<Imported>>,
    verifying: Option<Receiver<NoteVerifyResult>>,
    revealed: Option<RevealedNote>,
}

impl Open {
    fn clear_revealed(&mut self) {
        self.revealed = None;
    }

    fn sync_revealed(&mut self) {
        if self
            .revealed
            .as_ref()
            .is_some_and(|rev| OtpPane::selected(self) != Some(rev.entry_index))
        {
            self.revealed = None;
        }
    }

    fn set_tag_filter(&mut self, filter: TagFilter) {
        if !self.tag_filter.matches(&filter) {
            self.selection = Default::default();
            self.tag_filter = filter;
            self.cursor.selected = 0;
            self.cursor.top = 0;
            self.clear_revealed();
        }
    }

    fn normalize_tag_filter(&mut self) {
        match &self.tag_filter {
            TagFilter::All => {}
            TagFilter::Tag(tag) => {
                let want = tag.to_lowercase();
                let exists = self
                    .vault
                    .entries
                    .iter()
                    .any(|e| e.tags().iter().any(|t| t.to_lowercase() == want));
                if !exists {
                    self.tag_filter = TagFilter::All;
                }
            }
            TagFilter::Untagged => {
                let exists = self.vault.entries.iter().any(|e| e.tags().is_empty());
                if !exists {
                    self.tag_filter = TagFilter::All;
                }
            }
        }
    }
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

#[derive(Default)]
struct VaultAvailability {
    generation: u64,
    sibling: Option<PathBuf>,
    own_exists: bool,
    sibling_exists: bool,
}

fn registered_sibling(owner: Option<&Path>) -> Vec<PathBuf> {
    robotou_vault::registered_vaults(owner)
}

fn registry_generation() -> u64 {
    robotou_vault::registry_generation()
}

fn path_exists(path: &Path) -> bool {
    path.exists()
}

/// The OTP tab.
pub struct OtpPane {
    pending_image: Option<(Instant, Screenshot)>,
    card: desktop::Card,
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
    /// An explicitly injected sibling vault; normal panes discover enabled siblings live.
    sibling: Option<PathBuf>,
    discover_sibling: bool,
    availability: VaultAvailability,
    sibling_lookup: fn(Option<&Path>) -> Vec<PathBuf>,
    availability_generation: fn() -> u64,
    path_exists: fn(&Path) -> bool,
    /// The second last drawn, so the tick redraws once a second.
    sidebar: (u16, usize),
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
        Self::at(vault_path())
    }

    pub(crate) fn at(path: Option<PathBuf>) -> Self {
        let mut pane = Self::with(path, Cost::MODERATE, Clipboard::new());
        pane.keyring = Keyring::shared();
        pane.discover_sibling = true;
        pane.state = pane.start();
        pane
    }

    /// Shares the passphrase through `keyring` with the vault at `sibling`.
    #[doc(hidden)]
    pub fn sharing(mut self, keyring: Arc<Keyring>, sibling: Option<PathBuf>) -> Self {
        self.keyring = keyring;
        self.sibling = sibling;
        self.discover_sibling = false;
        self.state = self.start();
        self
    }

    /// A pane on the vault at `path`, deriving keys at `cost`.
    pub fn with(path: Option<PathBuf>, cost: Cost, clipboard: Clipboard) -> Self {
        let mut pane = Self {
            card: desktop::Card::default(),
            path,
            cost,
            state: State::NoPlace,
            content: robotou_core::scrollbar::ScrollContent::new(),
            clipboard,
            message: None,
            last_key: Instant::now(),
            keyring: Keyring::new(),
            seen: 0,
            pending_image: None,
            sibling: None,
            discover_sibling: false,
            availability: VaultAvailability::default(),
            sibling_lookup: registered_sibling,
            availability_generation: registry_generation,
            path_exists,
            sidebar: (0, 0),
            drawn_second: 0,
            now: unix_now,
        };
        pane.state = pane.start();
        pane
    }

    fn sibling(&self) -> Option<PathBuf> {
        if self.discover_sibling {
            (self.sibling_lookup)(self.path.as_deref())
                .into_iter()
                .next()
        } else {
            self.sibling.clone()
        }
    }

    fn refresh_availability(&mut self) {
        let generation = (self.availability_generation)();
        let sibling = (self.sibling_lookup)(self.path.as_deref())
            .into_iter()
            .next();
        let own_exists = self
            .path
            .as_deref()
            .is_some_and(|path| (self.path_exists)(path));
        let mut availability = VaultAvailability {
            generation,
            sibling,
            own_exists,
            sibling_exists: false,
        };
        availability.sibling_exists = availability
            .sibling
            .as_deref()
            .is_some_and(|path| (self.path_exists)(path));
        self.availability = availability;
    }

    fn state_for_availability(own_exists: bool, sibling_exists: bool, has_path: bool) -> State {
        match (has_path, own_exists || sibling_exists) {
            (false, _) => State::NoPlace,
            (true, true) => State::Locked(Input::secret()),
            (true, false) => State::Create {
                first: Input::secret(),
                again: None,
            },
        }
    }

    /// Locked, or a new vault to make when neither vault exists yet.
    fn start(&mut self) -> State {
        if self.discover_sibling {
            self.refresh_availability();
            return Self::state_for_availability(
                self.availability.own_exists,
                self.availability.sibling_exists,
                self.path.is_some(),
            );
        }
        let sibling_exists = self
            .sibling
            .as_deref()
            .is_some_and(|path| (self.path_exists)(path));
        let own_exists = self
            .path
            .as_deref()
            .is_some_and(|path| (self.path_exists)(path));
        Self::state_for_availability(own_exists, sibling_exists, self.path.is_some())
    }

    #[cfg(test)]
    fn with_availability_hooks(
        mut self,
        generation: fn() -> u64,
        lookup: fn(Option<&Path>) -> Vec<PathBuf>,
        exists: fn(&Path) -> bool,
    ) -> Self {
        self.discover_sibling = true;
        self.availability_generation = generation;
        self.sibling_lookup = lookup;
        self.path_exists = exists;
        self.state = self.start();
        self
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
                        | Prompt::Badge(..)
                        | Prompt::Filter
                        | Prompt::NotePassphrase { .. }
                        | Prompt::EditNote { .. }
                        | Prompt::EditGroups(GroupEditor {
                            focus: GroupFocus::NewGroup,
                            ..
                        })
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
                Some(Prompt::Badge(_, i))
                | Some(Prompt::Add(i))
                | Some(Prompt::ImportPath(i, _))
                | Some(Prompt::ImportPassword(_, i))
                | Some(Prompt::NotePassphrase { input: i, .. })
                | Some(Prompt::EditNote { input: i, .. }) => Some(i),
                Some(Prompt::EditGroups(editor)) if editor.focus == GroupFocus::NewGroup => {
                    Some(&mut editor.input)
                }
                Some(Prompt::Filter) => {
                    open.filter.push_str(text.trim());
                    open.cursor.selected = 0;
                    open.sync_revealed();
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
    #[doc(hidden)]
    pub fn lock(&mut self) {
        self.seen = self.keyring.lock();
        self.lock_here();
    }

    fn lock_here(&mut self) {
        self.pending_image = None;
        if matches!(self.state, State::Open(_) | State::Unlocking(..)) {
            self.state = self.start();
            self.say(t!("locked"));
        }
    }

    fn expire_otp_here(&mut self) {
        self.keyring.require_otp_reauthentication();
        self.lock_here();
    }

    /// Locked on the user's word (`L`, the lock command): the remembered passphrase does not
    /// open it again in this run.
    fn lock_on_purpose(&mut self) {
        self.expire_otp_here();
    }

    /// The vaults the shared key opens: this one and the other tab's.
    fn vaults(&self) -> Vec<PathBuf> {
        self.path.iter().cloned().chain(self.sibling()).collect()
    }

    /// Follows the other tab: locks when it locked, opens when it unlocked.
    fn follow_keyring(&mut self) -> bool {
        // OTP-only revocation deliberately leaves Mail's key generation intact.
        // Do not cancel a new, explicitly typed authentication.
        if matches!(self.state, State::Open(_) | State::Unlocking(_, None))
            && self.keyring.otp_reauthentication_required()
        {
            self.lock_here();
            return true;
        }
        let (unlocked, generation) = self.keyring.get();
        if generation == self.seen {
            return false;
        }
        let cancelled = self.open_mut().is_some_and(|open| {
            open.prompt
                .take_if(|p| matches!(p, Prompt::Scan(_)))
                .is_some()
        });
        self.seen = generation;
        match unlocked {
            None => self.lock_here(),
            Some(_) if self.keyring.otp_reauthentication_required() => self.lock_here(),
            Some(u) if matches!(self.state, State::Locked(_) | State::Create { .. }) => {
                self.open_by_key(u)
            }
            Some(_) if cancelled => self.say(t!("cancelled")),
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

    /// Indices into the vault's entries that the active tag group and text filter let through,
    /// in vault order. Text search matches issuer, account, and tags — never hidden notes.
    fn visible(open: &Open) -> Vec<usize> {
        let needle = open.filter.to_lowercase();
        open.vault
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| match &open.tag_filter {
                TagFilter::All => true,
                TagFilter::Untagged => e.tags().is_empty(),
                TagFilter::Tag(tag) => {
                    let want = tag.to_lowercase();
                    e.tags().iter().any(|t| t.to_lowercase() == want)
                }
            })
            .filter(|(_, e)| {
                if needle.is_empty() {
                    return true;
                }
                if e.label().to_lowercase().contains(&needle) {
                    return true;
                }
                e.tags().iter().any(|t| {
                    let lower = t.to_lowercase();
                    lower.contains(&needle) || format!("#{lower}").contains(&needle)
                })
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn selected(open: &Open) -> Option<usize> {
        Self::visible(open).get(open.cursor.selected).copied()
    }

    fn save(&mut self) -> bool {
        let Some(open) = self.open_mut() else {
            return false;
        };
        if let Err(e) = open.vault.save() {
            self.warn(t!("not saved: {e}", e));
            return false;
        }
        true
    }

    /// Available tag filter groups: `[All]`, each distinct tag sorted alphabetically, and
    /// `[Untagged]` when untagged entries exist.
    fn tag_groups(entries: &[Entry]) -> Vec<(TagFilter, String, usize)> {
        if entries.is_empty() {
            return Vec::new();
        }
        let mut groups = vec![(TagFilter::All, tr("All").to_string(), entries.len())];
        let mut by_lower: BTreeMap<String, (String, usize)> = BTreeMap::new();
        let mut untagged = 0usize;
        for entry in entries {
            let tags = entry.tags();
            if tags.is_empty() {
                untagged += 1;
            } else {
                for tag in tags {
                    let key = tag.to_lowercase();
                    by_lower
                        .entry(key)
                        .and_modify(|(_, count)| *count += 1)
                        .or_insert((tag, 1));
                }
            }
        }
        for (_, (display, count)) in by_lower {
            groups.push((TagFilter::Tag(display.clone()), display, count));
        }
        if untagged > 0 {
            groups.push((TagFilter::Untagged, tr("Untagged").to_string(), untagged));
        }
        groups
    }

    /// Official vault groups, plus any newly added candidates, without splitting structured names.
    fn editor_groups(entries: &[Entry], candidates: &[String]) -> Vec<(String, usize)> {
        let mut by_lower: BTreeMap<String, (String, usize)> = BTreeMap::new();
        for entry in entries {
            for tag in entry.tags() {
                let key = tag.to_lowercase();
                by_lower
                    .entry(key)
                    .and_modify(|(_, count)| *count += 1)
                    .or_insert((tag, 1));
            }
        }
        for tag in candidates {
            by_lower
                .entry(tag.to_lowercase())
                .or_insert((tag.clone(), 0));
        }
        by_lower.into_values().collect()
    }

    fn toggle_candidate(editor: &mut GroupEditor, name: &str) {
        let want = name.to_lowercase();
        if editor
            .candidates
            .iter()
            .any(|tag| tag.to_lowercase() == want)
        {
            editor.candidates.retain(|tag| tag.to_lowercase() != want);
        } else {
            editor.candidates.push(name.to_string());
        }
        editor.confirm_cancel = false;
        editor.notice = None;
    }

    fn add_group_input(editor: &mut GroupEditor) {
        let parsed = normalize_tags(
            editor
                .input
                .text
                .split([',', '，'])
                .map(|raw| raw.trim().trim_start_matches('#').trim().to_string()),
        );
        if parsed.is_empty() {
            editor.notice = Some(t!("Type a group name, then add it"));
            editor.focus = GroupFocus::NewGroup;
            return;
        }
        let before = editor.candidates.len();
        for tag in parsed {
            if !editor
                .candidates
                .iter()
                .any(|current| current.to_lowercase() == tag.to_lowercase())
            {
                editor.candidates.push(tag);
            }
        }
        editor.input.text.clear();
        editor.confirm_cancel = false;
        editor.notice = Some(if editor.candidates.len() == before {
            t!("Those groups are already selected")
        } else {
            t!("Added to the candidate groups; save to persist")
        });
        editor.focus = GroupFocus::NewGroup;
    }

    fn cancel_group_editor(&mut self, force: bool) {
        let Some(open) = self.open_mut() else { return };
        let Some(Prompt::EditGroups(editor)) = &mut open.prompt else {
            return;
        };
        if editor.has_unsaved_input() && !force {
            editor.confirm_cancel = true;
            editor.notice = None;
            return;
        }
        open.prompt = None;
        self.say(t!("Group editing cancelled; nothing was saved"));
    }

    fn save_group_editor(&mut self) {
        // Admission is the generation ordering point. Filesystem work deliberately runs after the
        // shared keyring guard is released; the vault's own cross-process lock covers read/modify/write.
        let keyring = Arc::clone(&self.keyring);
        let generation = self.seen;
        let (unlocked, current_generation) = keyring.get();
        if current_generation != generation || unlocked.is_none() {
            self.follow_keyring();
            return;
        }
        let unlocked = unlocked.expect("checked above");
        let admitted = keyring.with_generation(generation, true, || {
            let open = self.open_mut()?;
            let Some(Prompt::EditGroups(mut editor)) = open.prompt.take() else {
                return None;
            };
            if !editor.input.text.is_empty() {
                editor.notice = Some(t!("Add the typed groups or clear the field before saving"));
                editor.error = None;
                editor.focus = GroupFocus::NewGroup;
                open.prompt = Some(Prompt::EditGroups(editor));
                return None;
            }
            if !editor.dirty() {
                editor.notice = Some(t!("No group changes to save"));
                editor.focus = GroupFocus::Save;
                open.prompt = Some(Prompt::EditGroups(editor));
                return None;
            }
            let Some(current) = open.vault.entries.get(editor.entry_index) else {
                editor.error = Some(t!(
                    "This entry is no longer available; cancel and try again"
                ));
                open.prompt = Some(Prompt::EditGroups(editor));
                return None;
            };
            if current != &editor.original_entry {
                editor.error = Some(t!("This entry changed while editing; cancel and try again"));
                open.prompt = Some(Prompt::EditGroups(editor));
                return None;
            }
            Some(editor)
        });
        let Some(admitted) = admitted else {
            self.follow_keyring();
            return;
        };
        let Some(mut editor) = admitted else { return };

        let original = editor.original_entry.clone();
        let candidates = editor.candidates.clone();
        let save_result = match self.open_mut() {
            Some(open) => open.vault.update_latest(&unlocked, |entries| {
                let matches = entries
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| {
                        entry.issuer == original.issuer
                            && entry.account == original.account
                            && entry.params.kind == original.params.kind
                            && entry.params.secret == original.params.secret
                    })
                    .map(|(index, _)| index)
                    .collect::<Vec<_>>();
                let [entry_index] = matches.as_slice() else {
                    return Err(if matches.is_empty() {
                        GroupPersistConflict::Missing
                    } else {
                        GroupPersistConflict::Changed(matches[0])
                    });
                };
                if entries[*entry_index] != original {
                    return Err(GroupPersistConflict::Changed(*entry_index));
                }
                let badges = Self::badges(entries);
                entries[*entry_index].set_tags(&candidates);
                for tag in candidates {
                    if let Some(mark) = badges.get(&tag.to_lowercase()) {
                        entries[*entry_index].set_group_badge(&tag, mark);
                    }
                }
                Ok(*entry_index)
            }),
            None => return,
        };
        let entry_index = match save_result {
            Ok(Ok(entry_index)) => entry_index,
            Ok(Err(conflict)) => {
                editor.error = Some(match conflict {
                    GroupPersistConflict::Missing => {
                        t!("This entry is no longer available; cancel and try again")
                    }
                    GroupPersistConflict::Changed(entry_index) => {
                        editor.entry_index = entry_index;
                        t!("This entry changed while editing; cancel and try again")
                    }
                });
                editor.focus = GroupFocus::Save;
                if let Some(open) = self.open_mut() {
                    open.prompt = Some(Prompt::EditGroups(editor));
                }
                return;
            }
            Err(error) => {
                if !self.keyring.is_generation_unlocked(generation) {
                    self.follow_keyring();
                    return;
                }
                let message = t!("Changes are not saved. You can retry: {error}", error);
                editor.error = Some(message.clone());
                editor.focus = GroupFocus::Save;
                if let Some(open) = self.open_mut() {
                    open.prompt = Some(Prompt::EditGroups(editor));
                }
                self.warn(message);
                return;
            }
        };
        if !self.keyring.is_generation_unlocked(generation) {
            // Persistence was admitted and may already be committed; a later lock invalidates the
            // editor UI, not the completed atomic replacement.
            self.follow_keyring();
            return;
        }

        let Some(open) = self.open_mut() else { return };
        let label = open.vault.entries[entry_index].label();
        let old_filter = open.tag_filter.clone();
        open.normalize_tag_filter();
        let group_disappeared = old_filter != TagFilter::All && open.tag_filter == TagFilter::All;
        let visible = Self::visible(open);
        let still_visible = visible.iter().position(|&idx| idx == entry_index);
        if let Some(position) = still_visible {
            open.cursor.selected = position;
        } else {
            open.cursor.clamp(visible.len());
        }
        open.sync_revealed();
        if group_disappeared {
            self.say(t!("Groups saved; the empty group disappeared, showing All"));
        } else if still_visible.is_none() {
            self.say(t!("Groups saved; entry is outside the current filter"));
        } else {
            self.say(t!("Groups saved for {label}", label));
        }
    }

    fn badges(entries: &[Entry]) -> std::collections::BTreeMap<String, String> {
        entries
            .iter()
            .flat_map(Entry::group_badges)
            .filter(|(_, v)| Self::valid_badge(v) && !v.is_empty())
            .collect()
    }

    fn valid_badge(value: &str) -> bool {
        value.len() <= 64
            && !value.chars().any(char::is_control)
            && (value.is_empty() || (1..=8).contains(&robotou_core::cells::width(value)))
    }

    fn edit_badge(open: &mut Open) {
        let TagFilter::Tag(group) = &open.tag_filter else {
            return;
        };
        let current = Self::badges(&open.vault.entries)
            .remove(&group.to_lowercase())
            .unwrap_or_default();
        open.prompt = Some(Prompt::Badge(group.clone(), Input::with_text(&current)));
        open.clear_revealed();
    }

    fn draw_groups(&mut self, area: Rect, buf: &mut Buffer) -> Rect {
        let State::Open(open) = &self.state else {
            return area;
        };
        if open.prompt.is_some()
            || open.verifying.is_some()
            || area.width < 36
            || area.height < 4
            || open.vault.entries.is_empty()
        {
            return area;
        }
        let groups = Self::tag_groups(&open.vault.entries);
        let width = if area.width < 62 {
            5
        } else {
            (area.width / 4).clamp(15, 24)
        };
        let selected = groups
            .iter()
            .position(|g| g.0.matches(&open.tag_filter))
            .unwrap_or_default();
        let capacity = usize::from(area.height - 1);
        let first = selected
            .saturating_sub(capacity / 2)
            .min(groups.len().saturating_sub(capacity));
        self.sidebar = (width, first);
        let badges = Self::badges(&open.vault.entries);
        let edge = area.x + width - 1;
        let dim = Style::default().fg(Color::DarkGray);
        for y in area.y..area.bottom() {
            buf.set_string(edge, y, "│", dim);
        }
        let title = if width == 5 { " #" } else { tr("Groups") };
        buf.set_string(area.x + 1, area.y, title, Style::default().fg(Color::Cyan));
        for (offset, (filter, label, count)) in groups.iter().skip(first).take(capacity).enumerate()
        {
            let y = area.y + 1 + offset as u16;
            let active = first + offset == selected;
            let style = if active {
                Style::default().fg(Color::White).bg(Color::DarkGray)
            } else {
                Style::default().fg(Color::Gray)
            };
            buf.set_style(Rect::new(area.x, y, width - 1, 1), style);
            if active {
                buf.set_string(area.x, y, "▌", style.fg(Color::Cyan));
            }
            let name = label.to_lowercase();
            let icon = match filter {
                TagFilter::All => Some(("▦", Color::Cyan)),
                TagFilter::Untagged => Some(("◇", Color::Gray)),
                _ => match name.as_str() {
                    "work" | "office" | "工作" | "公司" => Some(("▣", Color::LightBlue)),
                    "cloud" | "云" | "云服务" => Some(("☁", Color::Cyan)),
                    "mail" | "email" | "邮箱" => Some(("✉", Color::LightYellow)),
                    "personal" | "home" | "个人" | "家庭" => Some(("⌂", Color::LightGreen)),
                    "bank" | "banking" | "银行" | "金融" => Some(("⛁", Color::Yellow)),
                    _ => None,
                },
            };
            let mut indent = 4;
            if let Some(custom) = badges
                .get(&name)
                .filter(|_| matches!(filter, TagFilter::Tag(_)))
            {
                let label = robotou_core::cells::cut(custom, if width == 5 { 3 } else { 8 });
                indent = 4.max(robotou_core::cells::width(&label) as u16 + 2);
                buf.set_string(area.x + 1, y, label, style.fg(Color::Cyan));
            } else if let Some((symbol, color)) = icon {
                buf.set_string(area.x + 1, y, symbol, style.fg(color));
                robotou_core::graphics::icon(area.x + 1, y, symbol, color);
            } else {
                let colors = [
                    Color::LightRed,
                    Color::LightMagenta,
                    Color::LightBlue,
                    Color::LightGreen,
                    Color::LightYellow,
                    Color::LightCyan,
                ];
                let hash = name
                    .bytes()
                    .fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(u32::from(b)));
                let badge = robotou_core::cells::cut(
                    &name.to_uppercase().chars().take(2).collect::<String>(),
                    2,
                );
                buf.set_string(
                    area.x + 1,
                    y,
                    badge,
                    style.fg(colors[hash as usize % colors.len()]),
                );
            }
            if width > 5 {
                let num = count.to_string();
                let text = robotou_core::cells::cut(
                    label,
                    (width as usize).saturating_sub(indent as usize + 3 + num.len()),
                );
                buf.set_string(area.x + indent, y, text, style);
                buf.set_string(edge - 1 - num.len() as u16, y, num, style.fg(Color::Cyan));
            }
        }
        Rect::new(area.x + width, area.y, area.width - width, area.height)
    }

    fn cycle_tag_filter(open: &mut Open, forward: bool) {
        let groups = Self::tag_groups(&open.vault.entries);
        if groups.len() <= 1 {
            return;
        }
        let current = groups
            .iter()
            .position(|(filter, _, _)| filter.matches(&open.tag_filter))
            .unwrap_or(0);
        let next = if forward {
            (current + 1) % groups.len()
        } else {
            (current + groups.len() - 1) % groups.len()
        };
        open.set_tag_filter(groups[next].0.clone());
    }

    fn toggle_or_ask_note(&mut self) {
        let Some(open) = self.open_mut() else { return };
        let Some(entry_index) = Self::selected(open) else {
            return;
        };
        if open
            .revealed
            .as_ref()
            .is_some_and(|r| r.entry_index == entry_index)
        {
            open.clear_revealed();
            return;
        }
        open.clear_revealed();
        open.prompt = Some(Prompt::NotePassphrase {
            entry_index,
            goal: NoteGoal::Reveal,
            input: Input::secret(),
        });
    }

    fn start_edit_note(&mut self) {
        let Some(open) = self.open_mut() else { return };
        let Some(entry_index) = Self::selected(open) else {
            return;
        };
        if open
            .revealed
            .as_ref()
            .is_some_and(|r| r.entry_index == entry_index)
        {
            let current = open.vault.entries[entry_index]
                .note()
                .unwrap_or_else(|| Zeroizing::new(String::new()));
            open.prompt = Some(Prompt::EditNote {
                entry_index,
                input: Input::with_text(&current),
            });
        } else {
            open.clear_revealed();
            open.prompt = Some(Prompt::NotePassphrase {
                entry_index,
                goal: NoteGoal::Edit,
                input: Input::secret(),
            });
        }
    }

    /// Runs manual vault passphrase verification on a background thread (never consulting OS keyring).
    fn start_note_verify(
        &mut self,
        entry_index: usize,
        goal: NoteGoal,
        passphrase: Zeroizing<String>,
    ) {
        let Some(open) = self.open_mut() else { return };
        let seal = open.vault.key().clone();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let result = seal
                .verify_passphrase(&passphrase)
                .map_err(VaultError::from);
            let _ = tx.send(NoteVerifyResult {
                entry_index,
                goal,
                result,
            });
        });
        open.verifying = Some(rx);
        self.say(t!("verifying passphrase…"));
    }

    fn finish_note_verify(&mut self, outcome: NoteVerifyResult) {
        match outcome.result {
            Ok(()) => {
                let Some(open) = self.open_mut() else { return };
                if Self::selected(open) != Some(outcome.entry_index)
                    || outcome.entry_index >= open.vault.entries.len()
                {
                    open.clear_revealed();
                    return;
                }
                let note = open.vault.entries[outcome.entry_index]
                    .note()
                    .unwrap_or_else(|| Zeroizing::new(String::new()));
                open.revealed = Some(RevealedNote {
                    entry_index: outcome.entry_index,
                    text: note.clone(),
                });
                if outcome.goal == NoteGoal::Edit {
                    open.prompt = Some(Prompt::EditNote {
                        entry_index: outcome.entry_index,
                        input: Input::with_text(&note),
                    });
                }
                self.message = None;
            }
            Err(e) => {
                if let Some(open) = self.open_mut() {
                    open.clear_revealed();
                }
                self.warn(e.to_string());
            }
        }
    }

    fn copy_revealed_note(&mut self) {
        let Some(open) = self.open_mut() else { return };
        let Some(selected) = Self::selected(open) else {
            return;
        };
        let Some(rev) = open.revealed.as_ref().filter(|r| r.entry_index == selected) else {
            return;
        };
        if rev.text.trim().is_empty() {
            self.warn(t!("this entry has no note"));
            return;
        }
        let note = rev.text.clone();
        let label = open.vault.entries[selected].label();
        self.clipboard.set(&note);
        self.say(t!("copied the note of {label}", label));
    }

    fn start_edit_groups(&mut self) {
        let keyring = Arc::clone(&self.keyring);
        let generation = self.seen;
        let admitted = keyring.with_generation(generation, true, || {
            let Some(open) = self.open_mut() else {
                return false;
            };
            let Some(entry_index) = Self::selected(open) else {
                return false;
            };
            open.clear_revealed();
            let original_entry = open.vault.entries[entry_index].clone();
            let current = original_entry.tags();
            let focus = if Self::editor_groups(&open.vault.entries, &current).is_empty() {
                GroupFocus::NewGroup
            } else {
                GroupFocus::Available
            };
            open.prompt = Some(Prompt::EditGroups(GroupEditor {
                entry_index,
                original_entry,
                original: current.clone(),
                candidates: current,
                input: Input::default(),
                focus,
                groups: ListCursor::default(),
                confirm_cancel: false,
                error: None,
                notice: None,
            }));
            true
        });
        match admitted {
            None => {
                self.follow_keyring();
            }
            Some(false) => self.warn(t!("Select an entry first")),
            Some(true) => self.message = None,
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
        let sibling = self.sibling();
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
        open.tag_filter = TagFilter::All;
        open.clear_revealed();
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
            Prompt::Badge(group, mut input) => {
                if esc {
                    return;
                }
                let value = input.text.trim();
                if !enter && !robotou_core::keymap::control(key, 's') {
                    input.key(key);
                    open.prompt = Some(Prompt::Badge(group, input));
                } else if !Self::valid_badge(value) {
                    open.prompt = Some(Prompt::Badge(group, input));
                    self.warn(t!("Use an icon or up to 8 display columns."));
                } else {
                    let mut previous = Vec::new();
                    for (i, entry) in open.vault.entries.iter_mut().enumerate() {
                        if entry
                            .tags()
                            .iter()
                            .any(|t| t.to_lowercase() == group.to_lowercase())
                        {
                            previous.push((i, entry.clone()));
                            entry.set_group_badge(&group, value);
                        }
                    }
                    if let Err(e) = open.vault.save() {
                        for (i, entry) in previous {
                            open.vault.entries[i] = entry;
                        }
                        open.prompt = Some(Prompt::Badge(group, input));
                        self.warn(t!("not saved: {e}", e));
                    } else {
                        self.say(t!("Group badge saved"));
                    }
                }
            }
            Prompt::Filter => {
                match key.code {
                    KeyCode::Esc => {
                        open.filter.clear();
                        open.cursor.selected = 0;
                        open.sync_revealed();
                    }
                    KeyCode::Enter | KeyCode::Up | KeyCode::Down => {
                        open.cursor.handle_key(key, Self::visible(open).len());
                        open.sync_revealed();
                    }
                    KeyCode::Backspace => {
                        open.filter.pop();
                        open.cursor.selected = 0;
                        open.sync_revealed();
                        open.selection = Default::default();
                        open.prompt = Some(Prompt::Filter);
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        open.filter.push(c);
                        open.cursor.selected = 0;
                        open.sync_revealed();
                        open.selection = Default::default();
                        open.prompt = Some(Prompt::Filter);
                    }
                    _ => open.prompt = Some(Prompt::Filter),
                }
                if matches!(key.code, KeyCode::Up | KeyCode::Down) {
                    open.selection = Default::default();
                    open.prompt = Some(Prompt::Filter);
                }
            }
            Prompt::Scan(scan) => self.scan_key(scan, key),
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
                            if candidate.folder {
                                refresh_import_path(&input, &mut suggestions, true);
                            }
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
            Prompt::Export(ids) => {
                if enter || key.code == KeyCode::Char('y') {
                    self.finish_export(&ids);
                } else if !esc {
                    open.prompt = Some(Prompt::Export(ids));
                }
            }
            Prompt::Delete(i) => {
                if key.code == KeyCode::Char('y') && i < open.vault.entries.len() {
                    open.clear_revealed();
                    open.selection = Default::default();
                    let gone = open.vault.entries.remove(i);
                    open.normalize_tag_filter();
                    open.cursor.clamp(Self::visible(open).len());
                    self.save();
                    self.say(t!("deleted {label}", label = gone.label()));
                } else {
                    self.say(t!("kept"));
                }
            }
            Prompt::NotePassphrase {
                entry_index,
                goal,
                mut input,
            } => {
                if enter {
                    if input.text.is_empty() {
                        self.warn(t!("enter the vault passphrase"));
                        if let Some(open) = self.open_mut() {
                            open.prompt = Some(Prompt::NotePassphrase {
                                entry_index,
                                goal,
                                input,
                            });
                        }
                    } else {
                        let passphrase = input.text.clone();
                        self.start_note_verify(entry_index, goal, passphrase);
                    }
                } else if !esc {
                    input.key(key);
                    open.prompt = Some(Prompt::NotePassphrase {
                        entry_index,
                        goal,
                        input,
                    });
                }
            }
            Prompt::EditNote {
                entry_index,
                mut input,
            } => {
                if enter {
                    let new_note = input.text.clone();
                    if let Some(entry) = open.vault.entries.get_mut(entry_index) {
                        entry.set_note(Some(&new_note));
                        let updated = entry.note();
                        let label = entry.label();
                        let cleared = updated.is_none();
                        match updated {
                            Some(text) => {
                                open.revealed = Some(RevealedNote { entry_index, text });
                            }
                            None => open.clear_revealed(),
                        }
                        if self.save() {
                            if cleared {
                                self.say(t!("cleared note for {label}", label));
                            } else {
                                self.say(t!("saved note for {label}", label));
                            }
                        }
                    }
                } else if !esc {
                    input.key(key);
                    open.prompt = Some(Prompt::EditNote { entry_index, input });
                }
            }
            Prompt::EditGroups(mut editor) => {
                let groups = Self::editor_groups(&open.vault.entries, &editor.candidates);
                editor.groups.clamp(groups.len());
                if editor.confirm_cancel {
                    if esc {
                        open.prompt = Some(Prompt::EditGroups(editor));
                        self.cancel_group_editor(true);
                    } else {
                        editor.confirm_cancel = false;
                        open.prompt = Some(Prompt::EditGroups(editor));
                    }
                    return;
                }
                if key.code == KeyCode::Char('s') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    open.prompt = Some(Prompt::EditGroups(editor));
                    self.save_group_editor();
                    return;
                }
                match key.code {
                    KeyCode::Esc => {
                        open.prompt = Some(Prompt::EditGroups(editor));
                        self.cancel_group_editor(false);
                    }
                    KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                        editor.move_focus(false, !groups.is_empty());
                        open.prompt = Some(Prompt::EditGroups(editor));
                    }
                    KeyCode::Tab => {
                        editor.move_focus(true, !groups.is_empty());
                        open.prompt = Some(Prompt::EditGroups(editor));
                    }
                    KeyCode::BackTab => {
                        editor.move_focus(false, !groups.is_empty());
                        open.prompt = Some(Prompt::EditGroups(editor));
                    }
                    KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::PageUp
                    | KeyCode::PageDown
                    | KeyCode::Home
                    | KeyCode::End
                        if editor.focus == GroupFocus::Available && !groups.is_empty() =>
                    {
                        editor.groups.handle_key(key, groups.len());
                        open.prompt = Some(Prompt::EditGroups(editor));
                    }
                    KeyCode::Char(' ') | KeyCode::Enter
                        if editor.focus == GroupFocus::Available && !groups.is_empty() =>
                    {
                        if let Some((name, _)) = groups.get(editor.groups.selected) {
                            Self::toggle_candidate(&mut editor, name);
                        }
                        open.prompt = Some(Prompt::EditGroups(editor));
                    }
                    KeyCode::Enter if editor.focus == GroupFocus::NewGroup => {
                        Self::add_group_input(&mut editor);
                        open.prompt = Some(Prompt::EditGroups(editor));
                    }
                    KeyCode::Enter if editor.focus == GroupFocus::Add => {
                        Self::add_group_input(&mut editor);
                        open.prompt = Some(Prompt::EditGroups(editor));
                    }
                    KeyCode::Enter if editor.focus == GroupFocus::Save => {
                        open.prompt = Some(Prompt::EditGroups(editor));
                        self.save_group_editor();
                    }
                    KeyCode::Enter if editor.focus == GroupFocus::Cancel => {
                        open.prompt = Some(Prompt::EditGroups(editor));
                        self.cancel_group_editor(false);
                    }
                    _ if editor.focus == GroupFocus::NewGroup && editor.input.key(key) => {
                        editor.confirm_cancel = false;
                        editor.notice = None;
                        open.prompt = Some(Prompt::EditGroups(editor));
                    }
                    _ => open.prompt = Some(Prompt::EditGroups(editor)),
                }
            }
        }
    }

    fn open_key(&mut self, key: &KeyEvent) -> Handled {
        let Some(open) = self.open_mut() else {
            return Handled::No;
        };
        if open.verifying.is_some() {
            if key.code == KeyCode::Esc {
                open.verifying = None;
                self.say(t!("cancelled"));
            }
            return Handled::Yes;
        }
        if open.prompt.is_some() {
            self.prompt_key(key);
            return Handled::Yes;
        }
        let count = Self::visible(open).len();
        if robotou_core::keymap::control(key, 'a') {
            open.selection.marked = Self::visible(open).into_iter().collect();
            open.selection.anchor = None;
            return Handled::Yes;
        }
        if key.modifiers == KeyModifiers::SHIFT && matches!(key.code, KeyCode::Up | KeyCode::Down) {
            let row = if key.code == KeyCode::Up {
                open.cursor.selected.saturating_sub(1)
            } else {
                open.cursor.selected + 1
            };
            open.select_row(row, key.modifiers, false);
            return Handled::Yes;
        }
        if open.cursor.handle_key(key, count) {
            open.sync_revealed();
            return Handled::Yes;
        }
        if robotou_core::keymap::control(key, 'c') {
            self.copy_selected();
            return Handled::Yes;
        }
        let filter = robotou_core::keymap::control(key, 'f');
        if !filter
            && key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Handled::No;
        }
        match key.code {
            KeyCode::Char(' ') => {
                open.select_row(open.cursor.selected, KeyModifiers::CONTROL, false)
            }
            KeyCode::Esc if !open.selection.marked.is_empty() => {
                open.selection = Default::default()
            }
            KeyCode::Char('v') => self.toggle_or_ask_note(),
            KeyCode::Char('e') => self.start_edit_note(),
            KeyCode::Char('y') if open.revealed.is_some() => self.copy_revealed_note(),
            KeyCode::F(2) if matches!(open.tag_filter, TagFilter::Tag(_)) => Self::edit_badge(open),
            KeyCode::Char('t') => self.start_edit_groups(),
            KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                Self::cycle_tag_filter(open, false);
            }
            KeyCode::Tab => Self::cycle_tag_filter(open, true),
            KeyCode::BackTab => Self::cycle_tag_filter(open, false),
            _ if filter => {
                open.clear_revealed();
                open.selection = Default::default();
                open.prompt = Some(Prompt::Filter);
            }
            KeyCode::Char('s') => self.start_scan(),
            KeyCode::Char('n') => {
                open.clear_revealed();
                open.prompt = Some(Prompt::Add(Input::default()));
            }
            KeyCode::Char('i') => {
                open.clear_revealed();
                open.prompt = Some(Prompt::ImportPath(
                    Input::default(),
                    SuggestionList::default(),
                ));
            }
            KeyCode::Delete => {
                if let Some(i) = Self::selected(open) {
                    open.clear_revealed();
                    open.prompt = Some(Prompt::Delete(i));
                }
            }
            KeyCode::Char('N') => self.next_counter(),
            KeyCode::Char('L') => self.lock_on_purpose(),
            KeyCode::Esc if open.revealed.is_some() => {
                open.clear_revealed();
            }
            KeyCode::Esc if !open.filter.is_empty() => {
                open.filter.clear();
                open.cursor.selected = 0;
                open.sync_revealed();
            }
            KeyCode::Esc if open.tag_filter != TagFilter::All => {
                open.set_tag_filter(TagFilter::All);
            }
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn activate_group_action(&mut self, action: GroupAction) {
        match action {
            GroupAction::OpenEditor => self.start_edit_groups(),
            GroupAction::CopyCode => self.copy_selected(),
            GroupAction::ViewNote => self.toggle_or_ask_note(),
            GroupAction::EditNote => self.start_edit_note(),
            GroupAction::Save => self.save_group_editor(),
            GroupAction::Cancel => self.cancel_group_editor(false),
            GroupAction::Discard => self.cancel_group_editor(true),
            GroupAction::KeepEditing => {
                if let Some(open) = self.open_mut() {
                    if let Some(Prompt::EditGroups(editor)) = &mut open.prompt {
                        editor.confirm_cancel = false;
                    }
                }
            }
            GroupAction::FocusInput => {
                if let Some(open) = self.open_mut() {
                    if let Some(Prompt::EditGroups(editor)) = &mut open.prompt {
                        editor.focus = GroupFocus::NewGroup;
                        editor.confirm_cancel = false;
                    }
                }
            }
            GroupAction::Add => {
                if let Some(open) = self.open_mut() {
                    if let Some(Prompt::EditGroups(editor)) = &mut open.prompt {
                        editor.focus = GroupFocus::Add;
                        Self::add_group_input(editor);
                    }
                }
            }
            GroupAction::Toggle(name) => {
                if let Some(open) = self.open_mut() {
                    let groups = match &open.prompt {
                        Some(Prompt::EditGroups(editor)) => {
                            Self::editor_groups(&open.vault.entries, &editor.candidates)
                        }
                        _ => return,
                    };
                    if let Some(Prompt::EditGroups(editor)) = &mut open.prompt {
                        if let Some(index) = groups
                            .iter()
                            .position(|(group, _)| group.to_lowercase() == name.to_lowercase())
                        {
                            editor.groups.selected = index;
                        }
                        editor.focus = GroupFocus::Available;
                        Self::toggle_candidate(editor, &name);
                    }
                }
            }
            GroupAction::Remove(name) => {
                if let Some(open) = self.open_mut() {
                    if let Some(Prompt::EditGroups(editor)) = &mut open.prompt {
                        editor
                            .candidates
                            .retain(|tag| tag.to_lowercase() != name.to_lowercase());
                        editor.confirm_cancel = false;
                        editor.notice = None;
                    }
                }
            }
        }
    }

    /// Computes the pinned header and scrollable body lines along with mouse hit regions.
    fn layout(&self) -> Layout {
        let dim = Style::default().fg(Color::DarkGray);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let mut header = Vec::new();
        let mut body = Vec::new();
        let mut selected_line = None;
        let mut entry_rows = Vec::new();
        let mut revealed_end_line = None;
        let mut tag_chips = Vec::new();
        let mut note_hits = Vec::new();
        let mut group_hits = Vec::new();
        let mut group_selected_line = None;
        let mut group_rows = Vec::new();

        let message_line = self.message.as_ref().map(|(text, problem)| {
            let style = if *problem {
                Style::default().fg(Color::Red)
            } else {
                Style::default().fg(Color::Green)
            };
            Line::styled(text.clone(), style)
        });

        let ask = |lines: &mut Vec<Line<'static>>, q: &str, input: &Input| {
            lines.push(Line::from(vec![
                Span::styled(format!("{q} "), bold),
                Span::raw(input.shown()),
                robotou_core::caret::bar(dim),
            ]));
        };
        match &self.state {
            State::NoPlace => {
                if let Some(msg) = message_line {
                    body.push(msg);
                }
                body.push(Line::raw(tr(
                    "No data folder (set HOME or ROBOTOU_HOME), so there is nowhere to keep codes.",
                )));
            }
            State::Create { first, again } => {
                if let Some(msg) = message_line {
                    body.push(msg);
                }
                body.push(Line::styled(tr("New 2FA vault"), bold));
                body.push(Line::styled(
                    tr("Codes are kept encrypted with this passphrase (Argon2id + XChaCha20). It cannot be recovered."),
                    dim,
                ));
                body.push(Line::styled(
                    tr("The vault is an Ente Auth encrypted export: Ente imports it with the same passphrase."),
                    dim,
                ));
                body.push(Line::styled(
                    tr("One passphrase for the 2FA and mail vaults: unlocking either unlocks both."),
                    dim,
                ));
                body.push(Line::raw(""));
                match again {
                    None => ask(&mut body, tr("Choose a passphrase:"), first),
                    Some(again) => ask(&mut body, tr("Type it again:"), again),
                }
            }
            State::Locked(input) => {
                if let Some(msg) = message_line {
                    body.push(msg);
                }
                body.push(Line::styled(tr("2FA vault — locked"), bold));
                if let Some(path) = self
                    .path
                    .as_ref()
                    .filter(|_| robotou_core::graphics::cell_size().is_none())
                {
                    body.push(Line::styled(path.display().to_string(), dim));
                }
                body.push(Line::raw(""));
                if self.keyring.recall_state() == Recall::Running {
                    body.push(Line::styled(
                        tr("Opening with the remembered passphrase…"),
                        dim,
                    ));
                } else {
                    ask(&mut body, tr("Passphrase:"), input);
                }
            }
            State::Unlocking(..) => {
                if let Some(msg) = message_line {
                    body.push(msg);
                }
                body.push(Line::styled(tr("Unlocking…"), bold));
            }
            State::Open(open) => {
                let now = (self.now)();
                if let Some(msg) = message_line {
                    header.push(msg);
                }
                let groups = Self::tag_groups(&open.vault.entries);
                if !groups.is_empty() && !matches!(open.prompt, Some(Prompt::EditGroups(_))) {
                    let row = header.len();
                    let badges = Self::badges(&open.vault.entries);
                    let mut spans = vec![Span::raw("  ")];
                    let mut col: u16 = 2;
                    for (idx, (filter, name, count)) in groups.into_iter().enumerate() {
                        if idx > 0 {
                            spans.push(Span::raw(" "));
                            col = col.saturating_add(1);
                        }
                        let active = filter.matches(&open.tag_filter);
                        let prefix = badges
                            .get(&name.to_lowercase())
                            .map_or("#".to_string(), |v| format!("{v} "));
                        let chip = match &filter {
                            TagFilter::Tag(_) if active => format!("[{prefix}{name} {count}]"),
                            TagFilter::Tag(_) => format!("{prefix}{name} ({count})"),
                            _ if active => format!("[{name} {count}]"),
                            _ => format!("{name} ({count})"),
                        };
                        let w = robotou_core::cells::width(&chip) as u16;
                        tag_chips.push(TagChipHit {
                            row,
                            col_start: col,
                            col_end: col.saturating_add(w),
                            filter,
                        });
                        col = col.saturating_add(w);
                        let style = if active {
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            dim
                        };
                        spans.push(Span::styled(chip, style));
                    }
                    header.push(Line::from(spans));
                }
                if open.verifying.is_some() {
                    header.push(Line::styled(tr("Verifying passphrase…"), bold));
                } else {
                    match &open.prompt {
                        Some(Prompt::Filter) => {
                            header.push(Line::from(vec![
                                Span::styled("/", bold),
                                Span::raw(sanitize_single_line(&open.filter)),
                                robotou_core::caret::bar(dim),
                                Span::styled(
                                    format!("  {}", tr("Enter keeps it, Esc clears it")),
                                    dim,
                                ),
                            ]));
                        }
                        Some(Prompt::Scan(Scan::Selecting(_))) => {
                            header.push(Line::styled(
                                tr("Select one OTP QR code on this screen. Esc cancels."),
                                bold,
                            ));
                        }
                        Some(Prompt::Scan(Scan::Next(_))) => {
                            header.push(Line::styled(
                                tr("Press Enter to review the next QR entry, or Esc to stop."),
                                bold,
                            ));
                        }
                        Some(Prompt::Scan(Scan::Review(entries))) => {
                            header.push(Line::styled(
                                t!(
                                    "QR: {n} remaining. y adds this code, n skips, Esc stops.",
                                    n = entries.len()
                                ),
                                bold,
                            ));
                            if let Some(entry) = entries.front() {
                                header
                                    .push(Line::styled(sanitize_single_line(&entry.label()), bold));
                            }
                        }
                        Some(Prompt::Add(input)) => {
                            ask(&mut header, tr("Add (otpauth:// URI or setup key):"), input);
                        }
                        Some(Prompt::ImportPath(input, _)) => {
                            ask(
                                &mut header,
                                tr(
                                    "Import file (Ente export, plain or encrypted; otpauth:// list):",
                                ),
                                input,
                            );
                        }
                        Some(Prompt::ImportPassword(_, input)) => {
                            ask(&mut header, tr("Password of the encrypted export:"), input);
                        }
                        Some(Prompt::Export(ids)) => {
                            header.push(Line::styled(
                                t!("Export {count} codes and notes?", count = ids.len()),
                                bold,
                            ));
                            header.push(Line::styled(
                                tr("Encrypted with your vault passphrase."),
                                dim,
                            ));
                            header.push(Line::styled(
                                format!("[{}]  [{}]", tr("Export"), tr("Cancel")),
                                Style::default().fg(Color::Cyan),
                            ));
                        }
                        Some(Prompt::Delete(i)) => {
                            let ask_style = Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::BOLD);
                            header.push(Line::styled(
                                tr("Delete this code? y deletes it, other keys keep it"),
                                ask_style,
                            ));
                            if let Some(e) = open.vault.entries.get(*i) {
                                header.push(Line::styled(format!("  {}", e.label()), ask_style));
                            }
                        }
                        Some(Prompt::NotePassphrase {
                            entry_index,
                            goal,
                            input,
                        }) => {
                            if let Some(e) = open.vault.entries.get(*entry_index) {
                                header.push(Line::styled(format!("  {}", e.label()), dim));
                            }
                            let heading = match goal {
                                NoteGoal::Reveal => tr("Enter vault passphrase to view note:"),
                                NoteGoal::Edit => tr("Enter vault passphrase to edit note:"),
                            };
                            ask(&mut header, heading, input);
                        }
                        Some(Prompt::Badge(group, input)) => {
                            header.push(Line::styled(format!("  {group}"), dim));
                            ask(&mut header, tr("Group icon or text (empty resets):"), input);
                        }
                        Some(Prompt::EditNote { entry_index, input }) => {
                            if let Some(e) = open.vault.entries.get(*entry_index) {
                                header.push(Line::styled(format!("  {}", e.label()), dim));
                            }
                            ask(&mut header, tr("Note (empty clears):"), input);
                        }
                        Some(Prompt::EditGroups(editor)) => {
                            let Some(entry) = open.vault.entries.get(editor.entry_index) else {
                                header.push(Line::styled(
                                    tr("This entry is no longer available; cancel and try again"),
                                    Style::default().fg(Color::Red),
                                ));
                                continue_layout_group_editor(
                                    &mut header,
                                    &mut body,
                                    &mut group_hits,
                                    &mut group_selected_line,
                                    &mut group_rows,
                                    open,
                                    editor,
                                    dim,
                                    bold,
                                );
                                return Layout {
                                    header,
                                    tag_chips,
                                    body,
                                    selected_line,
                                    entry_rows,
                                    revealed_end_line,
                                    note_hits,
                                    group_hits,
                                    group_selected_line,
                                    group_rows,
                                };
                            };
                            header.push(Line::styled(
                                format!("{} · {}", tr("Edit groups"), entry.label()),
                                bold,
                            ));
                            continue_layout_group_editor(
                                &mut header,
                                &mut body,
                                &mut group_hits,
                                &mut group_selected_line,
                                &mut group_rows,
                                open,
                                editor,
                                dim,
                                bold,
                            );
                        }
                        None if !open.filter.is_empty() => {
                            header.push(Line::styled(
                                t!("filter: {filter}", filter = open.filter),
                                dim,
                            ));
                        }
                        None => {}
                    }
                }
                if open.prompt.is_none() && open.verifying.is_none() {
                    if let Some(entry_index) = Self::selected(open) {
                        let label = open.vault.entries[entry_index].label();
                        header.push(Line::styled(
                            if open.selection.marked.is_empty() {
                                format!("{}: {label}", tr("Selected entry"))
                            } else {
                                t!(
                                    "{count} selected · Right-click to export",
                                    count = open.selection.marked.len()
                                )
                            },
                            dim,
                        ));
                        let row = header.len();
                        let buttons = [
                            (String::from(tr("Edit groups")), GroupAction::OpenEditor),
                            (
                                format!("[Ctrl+C] {}", tr("Copy code")),
                                GroupAction::CopyCode,
                            ),
                            (String::from(tr("View note")), GroupAction::ViewNote),
                            (String::from(tr("Edit note")), GroupAction::EditNote),
                        ];
                        let mut spans = vec![Span::raw("  ")];
                        let mut col = 2u16;
                        for (index, (text, action)) in buttons.into_iter().enumerate() {
                            if index > 0 {
                                spans.push(Span::raw("  "));
                                col = col.saturating_add(2);
                            }
                            let width = robotou_core::cells::width(&text) as u16;
                            group_hits.push(GroupHit {
                                header: true,
                                row,
                                col_start: col,
                                col_end: col.saturating_add(width),
                                action,
                            });
                            spans.push(Span::styled(text, Style::default().fg(Color::Cyan)));
                            col = col.saturating_add(width);
                        }
                        header.push(Line::from(spans));
                    } else {
                        header.push(Line::styled(
                            format!("{} — {}", tr("Edit groups"), tr("Select an entry first")),
                            dim,
                        ));
                    }
                }

                if !matches!(open.prompt, Some(Prompt::EditGroups(_))) {
                    let visible = Self::visible(open);
                    if open.vault.entries.is_empty() {
                        body.push(Line::styled(
                            tr("No codes yet. Press n to add a URI or choose Scan or Import from the toolbar."),
                            dim,
                        ));
                    } else if visible.is_empty() {
                        body.push(Line::styled(tr("No code matches the filter."), dim));
                    }
                    let width = visible
                        .iter()
                        .map(|&i| robotou_core::cells::width(&open.vault.entries[i].label()))
                        .max()
                        .unwrap_or(0)
                        .min(40);
                    for (row, &i) in visible.iter().enumerate() {
                        let line_row = body.len();
                        entry_rows.push(line_row);
                        if row == open.cursor.selected {
                            selected_line = Some(line_row);
                        }
                        let (mut line, mut badge_cols) =
                            entry_line(&open.vault.entries[i], now, width);
                        let checked = open.selection.marked.contains(&i);
                        line.spans.insert(
                            0,
                            Span::styled(
                                if checked { "[x] " } else { "[ ] " },
                                Style::default().fg(Color::Cyan),
                            ),
                        );
                        badge_cols =
                            badge_cols.map(|(a, b)| (a.saturating_add(4), b.saturating_add(4)));
                        body.push(line);
                        if let Some((col_start, col_end)) = badge_cols {
                            note_hits.push(NoteHit {
                                row: line_row,
                                col_start,
                                col_end,
                                action: NoteActionHit::Badge {
                                    row_index: row,
                                    entry_index: i,
                                },
                            });
                        }
                        if let Some(rev) = open
                            .revealed
                            .as_ref()
                            .filter(|rev| row == open.cursor.selected && rev.entry_index == i)
                        {
                            let accent = Style::default().fg(Color::Yellow);
                            body.push(Line::from(vec![
                                Span::raw("    "),
                                Span::styled(format!("┌─ {} ─", tr("Note (unlocked)")), accent),
                            ]));
                            if rev.text.trim().is_empty() {
                                body.push(Line::from(vec![
                                    Span::raw("    "),
                                    Span::styled("│ ", accent),
                                    Span::styled(
                                        tr("(no note · choose Edit note to add one)"),
                                        dim,
                                    ),
                                ]));
                            } else {
                                for note_line in rev.text.lines() {
                                    let safe: String = note_line
                                        .chars()
                                        .map(|c| if c.is_control() { ' ' } else { c })
                                        .collect();
                                    body.push(Line::from(vec![
                                        Span::raw("    "),
                                        Span::styled("│ ", accent),
                                        Span::raw(safe),
                                    ]));
                                }
                            }
                            let action_row = body.len();
                            let prefix = "    └─ ";
                            let copy_btn = String::from(tr("Copy note"));
                            let edit_btn = String::from(tr("Edit note"));
                            let hide_btn = format!("[Esc] {}", tr("Hide"));
                            let mut col = robotou_core::cells::width(prefix) as u16;
                            let copy_w = robotou_core::cells::width(&copy_btn) as u16;
                            note_hits.push(NoteHit {
                                row: action_row,
                                col_start: col,
                                col_end: col.saturating_add(copy_w),
                                action: NoteActionHit::Copy,
                            });
                            col = col.saturating_add(copy_w + 2);
                            let edit_w = robotou_core::cells::width(&edit_btn) as u16;
                            note_hits.push(NoteHit {
                                row: action_row,
                                col_start: col,
                                col_end: col.saturating_add(edit_w),
                                action: NoteActionHit::Edit,
                            });
                            col = col.saturating_add(edit_w + 2);
                            let hide_w = robotou_core::cells::width(&hide_btn) as u16;
                            note_hits.push(NoteHit {
                                row: action_row,
                                col_start: col,
                                col_end: col.saturating_add(hide_w),
                                action: NoteActionHit::Hide,
                            });
                            body.push(Line::from(vec![
                                Span::raw("    "),
                                Span::styled("└─ ", accent),
                                Span::styled(copy_btn, Style::default().fg(Color::Cyan)),
                                Span::raw("  "),
                                Span::styled(edit_btn, Style::default().fg(Color::Cyan)),
                                Span::raw("  "),
                                Span::styled(hide_btn, dim),
                            ]));
                            revealed_end_line = Some(action_row);
                        }
                    }
                }
            }
        }
        Layout {
            header,
            tag_chips,
            body,
            selected_line,
            entry_rows,
            revealed_end_line,
            note_hits,
            group_hits,
            group_selected_line,
            group_rows,
        }
    }

    /// The lines of the tab and the line of the selected entry.
    #[cfg(test)]
    fn lines(&self) -> (Vec<Line<'static>>, Option<usize>) {
        let layout = self.layout();
        let header_len = layout.header.len();
        let mut lines = layout.header;
        lines.extend(layout.body);
        (lines, layout.selected_line.map(|r| r + header_len))
    }

    #[cfg(test)]
    fn set_clock(&mut self, now: fn() -> u64) {
        self.now = now;
    }

    /// Waits for the key derivation, import, or passphrase verification to finish (tests).
    #[cfg(test)]
    fn settle(&mut self) {
        for _ in 0..500 {
            self.tick();
            let busy = match &self.state {
                State::Unlocking(..) => true,
                State::Open(open) => open.importing.is_some() || open.verifying.is_some(),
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

#[allow(clippy::too_many_arguments)]
fn continue_layout_group_editor(
    header: &mut Vec<Line<'static>>,
    body: &mut Vec<Line<'static>>,
    hits: &mut Vec<GroupHit>,
    selected_line: &mut Option<usize>,
    group_rows: &mut Vec<usize>,
    open: &Open,
    editor: &GroupEditor,
    dim: Style,
    bold: Style,
) {
    let lower = |values: &[String]| {
        values
            .iter()
            .map(|value| value.to_lowercase())
            .collect::<std::collections::HashSet<_>>()
    };
    let original = lower(&editor.original);
    let candidates = lower(&editor.candidates);
    let added = candidates.difference(&original).count();
    let removed = original.difference(&candidates).count();
    header.push(Line::styled(
        tr("One code can belong to multiple groups. This changes only this entry."),
        dim,
    ));
    header.push(Line::styled(
        if editor.dirty() {
            t!("Candidate changes: +{added}, -{removed}", added, removed)
        } else {
            t!("No group changes yet")
        },
        if editor.dirty() { bold } else { dim },
    ));

    let action_row = header.len();
    let save_text = if editor.dirty() {
        format!("[Ctrl+S] {}", tr("Save"))
    } else {
        format!("[Ctrl+S] {} ({})", tr("Save"), tr("no changes"))
    };
    let cancel_text = format!("[Esc] {}", tr("Cancel"));
    let mut action_spans = vec![Span::raw("  ")];
    let mut col = 2u16;
    for (text, action, focused, enabled) in [
        (
            save_text,
            GroupAction::Save,
            editor.focus == GroupFocus::Save,
            editor.dirty(),
        ),
        (
            cancel_text,
            GroupAction::Cancel,
            editor.focus == GroupFocus::Cancel,
            true,
        ),
    ] {
        let width = robotou_core::cells::width(&text) as u16;
        hits.push(GroupHit {
            header: true,
            row: action_row,
            col_start: col,
            col_end: col.saturating_add(width),
            action,
        });
        let style = if focused {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else if enabled {
            Style::default().fg(Color::Cyan)
        } else {
            dim
        };
        action_spans.push(Span::styled(text, style));
        action_spans.push(Span::raw("  "));
        col = col.saturating_add(width + 2);
    }
    header.push(Line::from(action_spans));

    let input_row = header.len();
    let mut input_spans = vec![Span::styled(format!("{}: ", tr("New groups")), bold)];
    let input_col = robotou_core::cells::width(&format!("{}: ", tr("New groups"))) as u16;
    input_spans.push(Span::raw(editor.input.shown()));
    if editor.focus == GroupFocus::NewGroup {
        input_spans.push(robotou_core::caret::bar(dim));
    }
    input_spans.push(Span::raw("  "));
    let add_text = format!("[Enter] {}", tr("Add to this entry"));
    let add_col = input_col
        .saturating_add(robotou_core::cells::width(&editor.input.shown()) as u16)
        .saturating_add(if editor.focus == GroupFocus::NewGroup {
            1
        } else {
            0
        })
        .saturating_add(2);
    let add_width = robotou_core::cells::width(&add_text) as u16;
    input_spans.push(Span::styled(
        add_text,
        if editor.focus == GroupFocus::Add {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Cyan)
        },
    ));
    hits.push(GroupHit {
        header: true,
        row: input_row,
        col_start: input_col,
        col_end: add_col.saturating_sub(2).max(input_col + 1),
        action: GroupAction::FocusInput,
    });
    hits.push(GroupHit {
        header: true,
        row: input_row,
        col_start: add_col,
        col_end: add_col.saturating_add(add_width),
        action: GroupAction::Add,
    });
    header.push(Line::from(input_spans));
    header.push(Line::styled(
        tr("Comma, fullwidth comma, and a leading # are conveniences for new groups only. Enter adds; Ctrl+S saves."),
        dim,
    ));

    if editor.confirm_cancel {
        let row = header.len();
        let warning = format!("{}  ", tr("Discard unsaved group changes?"));
        let discard = format!("[Esc] {}", tr("Discard changes"));
        let keep = format!("[Enter] {}", tr("Keep editing"));
        let mut spans = vec![Span::styled(
            warning.clone(),
            Style::default().fg(Color::Yellow),
        )];
        let mut col = robotou_core::cells::width(&warning) as u16;
        for (text, action) in [
            (discard, GroupAction::Discard),
            (keep, GroupAction::KeepEditing),
        ] {
            let width = robotou_core::cells::width(&text) as u16;
            hits.push(GroupHit {
                header: true,
                row,
                col_start: col,
                col_end: col.saturating_add(width),
                action,
            });
            spans.push(Span::styled(text, Style::default().fg(Color::Cyan)));
            spans.push(Span::raw("  "));
            col = col.saturating_add(width + 2);
        }
        header.push(Line::from(spans));
    }
    if let Some(error) = &editor.error {
        header.push(Line::styled(error.clone(), Style::default().fg(Color::Red)));
    }
    if let Some(notice) = &editor.notice {
        header.push(Line::styled(notice.clone(), dim));
    }

    body.push(Line::styled(
        tr("Current groups (remove from this entry):"),
        bold,
    ));
    if editor.candidates.is_empty() {
        body.push(Line::styled(
            tr("(none — saving puts this code in Untagged)"),
            dim,
        ));
    } else {
        for tag in &editor.candidates {
            let row = body.len();
            let text = format!("  [-] #{tag}");
            let width = robotou_core::cells::width(&text) as u16;
            hits.push(GroupHit {
                header: false,
                row,
                col_start: 2,
                col_end: width,
                action: GroupAction::Remove(tag.clone()),
            });
            body.push(Line::styled(text, Style::default().fg(Color::Magenta)));
        }
    }
    body.push(Line::raw(""));
    body.push(Line::styled(
        tr("Available groups (Space/Enter toggles):"),
        bold,
    ));
    let groups = OtpPane::editor_groups(&open.vault.entries, &editor.candidates);
    if groups.is_empty() {
        body.push(Line::styled(tr("No groups yet. Add one above."), dim));
    } else {
        for (index, (name, count)) in groups.into_iter().enumerate() {
            let row = body.len();
            group_rows.push(row);
            if editor.focus == GroupFocus::Available && index == editor.groups.selected {
                *selected_line = Some(row);
            }
            let checked = editor
                .candidates
                .iter()
                .any(|tag| tag.to_lowercase() == name.to_lowercase());
            let marker = if checked { "[x]" } else { "[ ]" };
            let text = format!("  {marker} #{name} ({count})");
            let width = robotou_core::cells::width(&text) as u16;
            hits.push(GroupHit {
                header: false,
                row,
                col_start: 2,
                col_end: width,
                action: GroupAction::Toggle(name),
            });
            body.push(Line::raw(text));
        }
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

/// One entry: the code, the seconds left (red near the end), the name, any tags, and a subtle
/// masked note indicator when a note exists (never showing the note's text).
/// Returns the line and the column range `[start, end)` of the note indicator if present.
fn entry_line(entry: &Entry, now: u64, width: usize) -> (Line<'static>, Option<(u16, u16)>) {
    let dim = Style::default().fg(Color::DarkGray);
    let code = Zeroizing::new(entry.params.code(now));
    let code_str = format!("{:<11}", grouped(&code));
    let (left_str, left_style) = match entry.params.remaining(now) {
        Some(s) if s <= 5 => (format!("{s:>3}s"), Style::default().fg(Color::Red)),
        Some(s) => (format!("{s:>3}s"), dim),
        None => (format!(" #{}", entry.params.counter), dim),
    };
    let tags = entry.tags();
    let has_note = entry.has_note();
    let raw_label = robotou_core::cells::cut(&entry.label(), width);
    let label = if tags.is_empty() && !has_note {
        raw_label
    } else {
        robotou_core::i18n::pad(&raw_label, width)
    };
    let mut col = (2
        + robotou_core::cells::width(&code_str)
        + robotou_core::cells::width(&left_str)
        + 2
        + robotou_core::cells::width(&label)) as u16;
    let mut spans = vec![
        Span::raw("  "),
        Span::styled(
            code_str,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(left_str, left_style),
        Span::raw("  "),
        Span::raw(label),
    ];
    if !tags.is_empty() {
        spans.push(Span::raw("  "));
        col = col.saturating_add(2);
        let tag_style = Style::default().fg(Color::Magenta);
        for (idx, tag) in tags.iter().enumerate() {
            if idx > 0 {
                spans.push(Span::raw(" "));
                col = col.saturating_add(1);
            }
            let badge = format!("#{tag}");
            col = col.saturating_add(robotou_core::cells::width(&badge) as u16);
            spans.push(Span::styled(badge, tag_style));
        }
    }
    let badge_cols = if has_note {
        spans.push(Span::raw("  "));
        col = col.saturating_add(2);
        let badge = format!("🔒 {}", tr("Note"));
        let w = robotou_core::cells::width(&badge) as u16;
        let range = (col, col.saturating_add(w));
        spans.push(Span::styled(badge, dim));
        Some(range)
    } else {
        None
    };
    (Line::from(spans), badge_cols)
}

fn render_group_editor_rows(
    area: Rect,
    buf: &mut Buffer,
    rows: Vec<Line<'static>>,
    selected_row: Option<usize>,
    cursor: &mut ListCursor,
) {
    let page = area.height.max(1) as usize;
    cursor.page = page;
    cursor.width = area.width;
    cursor.total = rows.len();
    if let Some(row) = selected_row {
        if row < cursor.top {
            cursor.top = row;
        } else if row >= cursor.top.saturating_add(page) {
            cursor.top = row + 1 - page;
        }
    }
    cursor.top = cursor.top.min(rows.len().saturating_sub(page));
    let visible = rows
        .into_iter()
        .enumerate()
        .skip(cursor.top)
        .take(page)
        .map(|(index, line)| {
            if selected_row == Some(index) {
                line.style(Style::default().add_modifier(Modifier::REVERSED))
            } else {
                line
            }
        })
        .collect::<Vec<_>>();
    Paragraph::new(visible).render(area, buf);
}

// The menu and desktop buttons share the same action dispatcher. Ordinary
// text entry and the confirmation prompts keep their own key handling.
const MENU_ACTIONS: &[(char, &str, &str)] = &[
    ('v', "otp.note", "note"),
    ('e', "otp.edit_note", "edit note"),
    ('y', "otp.copy_note", "copy note"),
    ('t', "otp.groups", "edit groups"),
    ('s', "otp.scan", "scan QR"),
    ('i', "otp.import", "import"),
    ('N', "otp.next_counter", "next (HOTP)"),
];
impl OtpPane {
    fn dispatch_input(&mut self, key: KeyEvent, _ctx: &mut Ctx) -> Handled {
        self.content.changed();
        self.last_key = Instant::now();
        if matches!(self.state, State::Open(_))
            && (self.keyring.otp_reauthentication_required()
                || !self.keyring.touch_generation(self.seen))
        {
            self.follow_keyring();
            return Handled::Yes;
        }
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
        if let Some(handled) = self.card_key(&key) {
            return handled;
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
                        self.message = None;
                        Handled::Yes
                    } else {
                        Handled::No
                    };
                }
                match again {
                    None if first.text.chars().count() < MIN_PASSPHRASE => {
                        self.warn(t!("use at least {n} characters", n = MIN_PASSPHRASE));
                    }
                    None => {
                        self.message = None;
                        *again = Some(Input::secret());
                    }
                    Some(a) if a.text.is_empty() => {}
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

    fn countdown_percent(&self) -> Option<u8> {
        let State::Open(open) = &self.state else {
            return None;
        };
        if open.prompt.is_some()
            || open.verifying.is_some()
            || open.importing.is_some()
            || self.keyring.otp_reauthentication_required()
            || !self.keyring.is_generation_unlocked(self.seen)
        {
            return None;
        }
        let params = &open.vault.entries.get(Self::selected(open)?)?.params;
        let seconds = params.remaining((self.now)())?;
        Some((u128::from(seconds) * 100 / u128::from(params.period()?)) as u8)
    }

    fn set_scrollbar(&mut self, part: robotou_core::ScrollbarPart, first: usize) {
        if part != robotou_core::ScrollbarPart::Otp {
            return;
        }
        let layout = self.layout();
        let Some(open) = self.open_mut() else {
            return;
        };
        if let Some(Prompt::EditGroups(editor)) = &mut open.prompt {
            set_first(&mut editor.groups, first, &layout.group_rows);
        } else if layout.selected_line.is_some() {
            set_first(&mut open.cursor, first, &layout.entry_rows);
            open.sync_revealed();
        }
    }

    fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        // A redraw can precede the next tick after revocation.
        if matches!(self.state, State::Open(_)) && self.keyring.otp_reauthentication_required() {
            self.lock_here();
        }
        // Shown locked: open with the remembered passphrase, if there is one.
        if matches!(self.state, State::Locked(_)) && !self.keyring.otp_reauthentication_required() {
            self.keyring.recall(self.vaults());
        }
        self.drawn_second = (self.now)();
        self.sidebar = (0, 0);
        if self.draw_card(area, buf, focused) {
            return;
        }
        let area = self.draw_groups(area, buf);
        let mut layout = self.layout();
        if self.sidebar.0 > 0 {
            if let (Some(chip), State::Open(open)) = (layout.tag_chips.first(), &self.state) {
                let name = match &open.tag_filter {
                    TagFilter::All => tr("All"),
                    TagFilter::Untagged => tr("Untagged"),
                    TagFilter::Tag(name) => name.as_str(),
                };
                layout.header[chip.row] =
                    Line::styled(format!("  {name}"), Style::default().fg(Color::Cyan));
            }
        }
        let header_height = (layout.header.len() as u16).min(area.height);
        let header_area = Rect::new(area.x, area.y, area.width, header_height);
        let body_area = Rect::new(
            area.x,
            area.y.saturating_add(header_height),
            area.width,
            area.height.saturating_sub(header_height),
        );
        if header_height > 0 {
            Paragraph::new(layout.header).render(header_area, buf);
        }
        let total = layout.body.len();
        let first = match &self.state {
            State::Open(open) => match &open.prompt {
                Some(Prompt::EditGroups(editor)) => editor.groups.top,
                _ => open.cursor.top,
            },
            _ => 0,
        };
        let position = robotou_core::ScrollPosition::new(total, body_area.height as usize, first);
        let list_content =
            robotou_core::scrollbar::content_area(body_area, position.total > position.shown);
        let editing_groups = matches!(
            &self.state,
            State::Open(open) if matches!(open.prompt, Some(Prompt::EditGroups(_)))
        );
        if body_area.height > 0 {
            if editing_groups {
                if let Some(open) = self.open_mut() {
                    if let Some(Prompt::EditGroups(editor)) = &mut open.prompt {
                        render_group_editor_rows(
                            list_content,
                            buf,
                            layout.body,
                            layout.group_selected_line,
                            &mut editor.groups,
                        );
                    }
                }
            } else {
                match (layout.selected_line, self.open_mut()) {
                    (Some(row), Some(open)) => {
                        let page = list_content.height.max(1) as usize;
                        if let Some(end) = layout
                            .revealed_end_line
                            .filter(|&end| end >= open.cursor.top + page)
                        {
                            open.cursor.top = (end + 1).saturating_sub(page).min(row);
                        }
                        render_rows(list_content, buf, layout.body, row, &mut open.cursor);
                    }
                    _ => render_text(list_content, buf, layout.body),
                }
            }
        }
        let cursor = robotou_core::caret::position(buf, area);
        if let (Some(cursor), Some(open)) = (cursor, self.open_mut()) {
            if let Some(Prompt::ImportPath(_, suggestions)) = &mut open.prompt {
                suggestions.render(
                    area,
                    Rect::new(area.x, cursor.y, area.width, 1),
                    (area.x, area.y),
                    buf,
                );
            }
        }
        if (layout.selected_line.is_some() || editing_groups) && body_area.height > 0 {
            let first = match &self.state {
                State::Open(open) => match &open.prompt {
                    Some(Prompt::EditGroups(editor)) => editor.groups.top,
                    _ => open.cursor.top,
                },
                _ => 0,
            };
            if let Some(region) = robotou_core::scrollbar::draw(
                body_area,
                robotou_core::ScrollPosition::new(total, body_area.height as usize, first),
                robotou_core::ScrollbarPart::Otp,
                self.content.get(),
                focused,
                buf,
            ) {
                scrollbars.push(region);
            }
        }
    }

    fn popup_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if matches!(
            &self.state,
            State::Open(open) if matches!(open.prompt, Some(Prompt::EditGroups(_) | Prompt::Scan(_)))
        ) {
            self.handle_key(key, ctx)
        } else {
            Handled::No
        }
    }

    fn popup_paste(&mut self, text: &str, _ctx: &mut Ctx) -> Handled {
        if matches!(self.state, State::Open(_))
            && (self.keyring.otp_reauthentication_required()
                || !self.keyring.touch_generation(self.seen))
        {
            self.follow_keyring();
            return Handled::Yes;
        }
        if self.takes_text() {
            self.keyring.touch();
            self.paste(text);
            Handled::Yes
        } else {
            Handled::No
        }
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if let KeyCode::Char(c) = key.code {
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                && MENU_ACTIONS.iter().any(|a| a.0 == c)
                && matches!(&self.state,State::Open(o) if o.prompt.is_none() && o.verifying.is_none() && o.importing.is_none())
            {
                return Handled::No;
            }
        }
        self.dispatch_input(key, ctx)
    }
    /// The codes, tag chips, and note controls take clicks while no prompt is open; a double
    /// click on an entry copies its code.
    fn handle_mouse(&mut self, mut ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        if matches!(self.state, State::Open(_))
            && (self.keyring.otp_reauthentication_required()
                || !self.keyring.is_generation_unlocked(self.seen))
        {
            self.follow_keyring();
            return Handled::Yes;
        }
        if matches!(
            ev.kind,
            MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        ) {
            self.keyring.touch_generation(self.seen);
        }
        if self.card_click(ev, ctx) {
            return Handled::Yes;
        }
        let (width, first) = self.sidebar;
        if ev.column < width {
            if let Some(open) = self
                .open_mut()
                .filter(|o| o.prompt.is_none() && o.verifying.is_none())
            {
                match ev.kind {
                    MouseEventKind::Down(button @ (MouseButton::Left | MouseButton::Right))
                        if ev.row > 0 =>
                    {
                        if let Some((filter, _, _)) =
                            Self::tag_groups(&open.vault.entries).get(first + ev.row as usize - 1)
                        {
                            open.set_tag_filter(filter.clone());
                            if button == MouseButton::Right {
                                Self::edit_badge(open);
                            }
                        }
                    }
                    MouseEventKind::ScrollUp => Self::cycle_tag_filter(open, false),
                    MouseEventKind::ScrollDown => Self::cycle_tag_filter(open, true),
                    _ => {}
                }
            }
            return Handled::Yes;
        }
        ev.column -= width;
        if let Some(open) = self.open_mut() {
            if let Some(Prompt::ImportPath(input, suggestions)) = &mut open.prompt {
                match suggestions.mouse(&ev) {
                    SuggestAction::Accept(candidate) => {
                        input.text = Zeroizing::new(candidate.value);
                        if candidate.folder {
                            refresh_import_path(input, suggestions, true);
                        }
                        return Handled::Yes;
                    }
                    SuggestAction::Consumed => return Handled::Yes,
                    SuggestAction::Ignored => {}
                }
            }
        }
        let layout = self.layout();
        if matches!(&self.state,State::Open(o) if matches!(o.prompt,Some(Prompt::Export(_)))) {
            if ev.kind == MouseEventKind::Down(MouseButton::Left)
                && !ctx.double_click()
                && usize::from(ev.row) + 1 == layout.header.len()
            {
                let end = robotou_core::cells::width(tr("Export")) + 2;
                let col = usize::from(ev.column);
                if col < end {
                    self.prompt_key(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                } else if (end + 2..end + 4 + robotou_core::cells::width(tr("Cancel")))
                    .contains(&col)
                {
                    self.prompt_key(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                }
            }
            return Handled::Yes;
        }
        let (top, editing_groups) = match &self.state {
            State::Open(open) if open.verifying.is_none() => match &open.prompt {
                None => (open.cursor.top, false),
                Some(Prompt::EditGroups(editor)) => (editor.groups.top, true),
                _ => return Handled::No,
            },
            _ => return Handled::No,
        };
        let header_rows = layout.header.len();
        let ev_row = usize::from(ev.row);
        if ev.kind == MouseEventKind::Down(MouseButton::Left) {
            let group_hit = if ev_row < header_rows {
                layout.group_hits.iter().find(|hit| {
                    hit.header
                        && hit.row == ev_row
                        && ev.column >= hit.col_start
                        && ev.column < hit.col_end
                })
            } else {
                let logical = top + ev_row - header_rows;
                layout.group_hits.iter().find(|hit| {
                    !hit.header
                        && hit.row == logical
                        && ev.column >= hit.col_start
                        && ev.column < hit.col_end
                })
            };
            if let Some(hit) = group_hit {
                let action = hit.action.clone();
                self.last_key = Instant::now();
                self.keyring.touch();
                self.activate_group_action(action);
                return Handled::Yes;
            }
            if editing_groups {
                return Handled::Yes;
            }
            if ev_row < header_rows {
                if let Some(chip) = layout.tag_chips.iter().find(|c| {
                    width == 0
                        && c.row == ev_row
                        && ev.column >= c.col_start
                        && ev.column < c.col_end
                }) {
                    let filter = chip.filter.clone();
                    if let Some(open) = self.open_mut() {
                        open.set_tag_filter(filter);
                    }
                    self.last_key = Instant::now();
                    self.keyring.touch();
                    return Handled::Yes;
                }
                return Handled::No;
            }
            let logical_body_row = top + (ev_row - header_rows);
            if let Some(hit) = layout.note_hits.iter().find(|h| {
                h.row == logical_body_row && ev.column >= h.col_start && ev.column < h.col_end
            }) {
                let action = hit.action.clone();
                self.last_key = Instant::now();
                self.keyring.touch();
                match action {
                    NoteActionHit::Badge {
                        row_index,
                        entry_index,
                    } => {
                        if let Some(open) = self.open_mut() {
                            open.cursor.selected = row_index;
                            open.sync_revealed();
                            if open
                                .revealed
                                .as_ref()
                                .is_some_and(|r| r.entry_index == entry_index)
                            {
                                open.clear_revealed();
                            } else {
                                open.clear_revealed();
                                open.prompt = Some(Prompt::NotePassphrase {
                                    entry_index,
                                    goal: NoteGoal::Reveal,
                                    input: Input::secret(),
                                });
                            }
                        }
                    }
                    NoteActionHit::Copy => self.copy_revealed_note(),
                    NoteActionHit::Edit => self.start_edit_note(),
                    NoteActionHit::Hide => {
                        if let Some(open) = self.open_mut() {
                            open.clear_revealed();
                        }
                    }
                }
                return Handled::Yes;
            }
        }
        if editing_groups {
            if matches!(
                ev.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            ) {
                if let Some(open) = self.open_mut() {
                    if let Some(Prompt::EditGroups(editor)) = &mut open.prompt {
                        let _ = editor.groups.mouse(&ev, false, &layout.group_rows);
                    }
                }
                self.last_key = Instant::now();
                self.keyring.touch();
            }
            return Handled::Yes;
        }
        if layout.selected_line.is_none() {
            return Handled::No;
        }
        let body_ev = match ev.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => ev,
            _ if ev_row >= header_rows => MouseEvent {
                row: (ev_row - header_rows) as u16,
                ..ev
            },
            _ => return Handled::No,
        };
        if matches!(
            ev.kind,
            MouseEventKind::Down(MouseButton::Left | MouseButton::Right)
        ) {
            if let Some(row) = layout
                .entry_rows
                .iter()
                .position(|&r| r == top + usize::from(body_ev.row))
            {
                let right = ev.kind == MouseEventKind::Down(MouseButton::Right);
                let mut modifiers = ev.modifiers;
                if ev.column < 3 && !modifiers.contains(KeyModifiers::SHIFT) {
                    modifiers.insert(KeyModifiers::CONTROL);
                }
                if let Some(open) = self.open_mut() {
                    open.select_row(row, modifiers, right);
                }
                if right
                    || modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::SHIFT)
                        && !ctx.double_click()
                {
                    return Handled::Yes;
                }
            }
        }
        let mouse = {
            let Some(open) = self.open_mut() else {
                return Handled::No;
            };
            let result = open
                .cursor
                .mouse(&body_ev, ctx.double_click(), &layout.entry_rows);
            if result.is_some() {
                open.sync_revealed();
            }
            result
        };
        match mouse {
            Some(ListMouse::Activate) => self.handle_key(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                ctx,
            ),
            Some(ListMouse::Moved) => {
                self.last_key = Instant::now();
                self.keyring.touch();
                Handled::Yes
            }
            None => Handled::No,
        }
    }

    fn tick(&mut self) -> bool {
        let mut dirty = false;
        if self.discover_sibling && (self.availability_generation)() != self.availability.generation
        {
            self.refresh_availability();
            let waiting_to_create = matches!(
                &self.state,
                State::Create { first, again: None } if first.text.is_empty()
            );
            let waiting_to_unlock =
                matches!(&self.state, State::Locked(input) if input.text.is_empty());
            if waiting_to_create && self.availability.sibling_exists {
                self.state = State::Locked(Input::secret());
                dirty = true;
            } else if waiting_to_unlock
                && !self.availability.own_exists
                && !self.availability.sibling_exists
            {
                self.state = State::Create {
                    first: Input::secret(),
                    again: None,
                };
                dirty = true;
            }
        }
        dirty |= self.follow_keyring();
        dirty |= self.poll_scan();
        dirty |= self.poll_screenshot();
        if let Some(open) = self.open_mut() {
            if let Some(Prompt::ImportPath(input, suggestions)) = &mut open.prompt {
                dirty |= suggestions.poll(&input.text);
            }
        }
        if let State::Unlocking(rx, typed) = &self.state {
            match rx.try_recv() {
                Ok(Ok((mut vault, errors))) => {
                    let typed_authentication = typed.clone();
                    if let Some(typed) = typed_authentication {
                        // The mail tab unlocked meanwhile, or this vault had a passphrase of
                        // its own: from now on it is sealed with the shared key.
                        let (shared, generation) = self.keyring.join(vault.key(), typed);
                        self.seen = generation;
                        if let Some(key) = shared {
                            if let Err(e) = vault.rekey(key) {
                                self.warn(e.to_string());
                            }
                        }
                        self.keyring.otp_authenticated();
                        self.keyring.touch();
                        self.last_key = Instant::now();
                    } else if !self.keyring.is_generation_unlocked(self.seen)
                        || self.keyring.otp_reauthentication_required()
                    {
                        self.expire_otp_here();
                        return true;
                    }
                    let count = vault.entries.len();
                    self.state = State::Open(Box::new(Open {
                        selection: Default::default(),
                        vault,
                        cursor: ListCursor::default(),
                        filter: String::new(),
                        tag_filter: TagFilter::All,
                        prompt: None,
                        importing: None,
                        verifying: None,
                        revealed: None,
                    }));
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
        let verified = self
            .open_mut()
            .and_then(|open| match open.verifying.as_ref()?.try_recv() {
                Ok(outcome) => {
                    open.verifying = None;
                    Some(Ok(outcome))
                }
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    open.verifying = None;
                    Some(Err(()))
                }
            });
        if let Some(res) = verified {
            match res {
                Ok(outcome) => self.finish_note_verify(outcome),
                Err(()) => self.warn(t!("verification stopped unexpectedly")),
            }
            dirty = true;
        }
        if matches!(self.state, State::Open(_)) {
            // Codes and their seconds change every second.
            dirty |= (self.now)() != self.drawn_second;
        }
        dirty
    }

    fn wants_esc(&self) -> bool {
        match &self.state {
            State::Open(open) => {
                !open.selection.marked.is_empty()
                    || open.prompt.is_some()
                    || open.verifying.is_some()
                    || open.revealed.is_some()
                    || !open.filter.is_empty()
                    || open.tag_filter != TagFilter::All
            }
            State::Create { again, .. } => again.is_some(),
            _ => false,
        }
    }

    fn esc_hint(&self) -> String {
        if matches!(self.state, State::Create { again: Some(_), .. }) {
            "back".into()
        } else {
            "cancels".into()
        }
    }

    fn hints(&self) -> Vec<(String, String)> {
        let pairs: &[(&str, &str)] = match &self.state {
            State::Open(open) => {
                if open.verifying.is_some() {
                    &[("Esc", "cancel")]
                } else {
                    match open.prompt {
                        Some(Prompt::Scan(Scan::Selecting(_))) => &[("Esc", "cancel")],
                        Some(Prompt::Scan(Scan::Next(_))) => &[("Enter", "ok"), ("Esc", "cancel")],
                        Some(Prompt::Scan(Scan::Review(_))) => {
                            &[("y", "add"), ("n", "skip code"), ("Esc", "cancel")]
                        }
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
                        Some(Prompt::Badge(..)) => &[("Ctrl+S", "save"), ("Esc", "cancel")],
                        Some(Prompt::EditGroups(_)) => &[
                            ("Tab", "next field"),
                            ("Space", "toggle group"),
                            ("Enter", "use focused action"),
                            ("Ctrl+S", "save"),
                            ("Esc", "cancel"),
                        ],
                        Some(_) => &[("Enter", "ok"), ("Esc", "cancel")],
                        None if self.desktop_screen() == Some(desktop::Screen::Empty)
                            && robotou_core::graphics::cell_size().is_some() =>
                        {
                            &[
                                ("↑↓", "choose"),
                                ("Enter", "use focused action"),
                                ("n", "add"),
                                ("L", "lock"),
                            ]
                        }
                        None if open.vault.entries.is_empty()
                            && open.importing.is_none()
                            && open.filter.is_empty() =>
                        {
                            &[("n", "add"), ("L", "lock")]
                        }
                        None if open.revealed.is_some() => &[
                            ("Esc", "hide note"),
                            ("Ctrl+C", "Copy code or double-click a row"),
                            ("F2", "group icon or text"),
                            ("Tab", "group filter"),
                            ("L", "lock"),
                        ],
                        None => &[
                            ("Space", "toggle selection"),
                            ("Ctrl+A", "select all"),
                            ("Shift+F10", "Export selected codes"),
                            ("Ctrl+C", "Copy code or double-click a row"),
                            ("F2", "group icon or text"),
                            ("Tab", "group filter"),
                            ("Ctrl+F", "filter"),
                            ("n", "add"),
                            ("Delete", "delete"),
                            ("L", "lock"),
                        ],
                    }
                }
            }
            State::Locked(_) => &[("Enter", "Unlock")],
            State::Create { again: Some(_), .. } => &[("Enter", "Create vault")],
            State::Create { .. } => &[("Enter", "continue")],
            _ => &[],
        };
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn request_leave(&mut self, _ctx: &mut Ctx) -> bool {
        self.pending_image = None;
        let Some(open) = self.open_mut() else {
            return true;
        };
        if matches!(open.prompt, Some(Prompt::Scan(_))) {
            open.prompt = None;
            return true;
        }
        let Some(Prompt::EditGroups(editor)) = &mut open.prompt else {
            return true;
        };
        if editor.has_unsaved_input() {
            editor.confirm_cancel = true;
            editor.notice = None;
        } else {
            open.prompt = None;
            self.say(t!("Group editing cancelled; nothing was saved"));
        }
        false
    }

    fn status(&self) -> Option<String> {
        match &self.state {
            State::Open(open) => Some(t!("{n} codes", n = open.vault.entries.len())),
            State::Unlocking(..) => Some(t!("unlocking")),
            _ => Some(t!("locked")),
        }
    }

    fn context_menu(&self) -> Vec<robotou_core::MenuItem> {
        let State::Open(o) = &self.state else {
            return Vec::new();
        };
        if self.keyring.otp_reauthentication_required()
            || !self.keyring.is_generation_unlocked(self.seen)
            || o.prompt.is_some()
            || o.verifying.is_some()
            || o.importing.is_some()
        {
            return Vec::new();
        }
        let item = |id: &str, label: &str| robotou_core::MenuItem {
            command: id.into(),
            key: String::new(),
            label: robotou_core::i18n::tr(label).into(),
        };
        let selected = Self::selected(o).is_some();
        let mut items = Vec::new();
        if selected {
            items.push(item("otp.export", "Export selected codes"));
        }
        for &(code, id, label) in MENU_ACTIONS {
            if (code == 'N'
                && !Self::selected(o).is_some_and(|i| o.vault.entries[i].params.kind == Kind::Hotp))
                || (!selected && !matches!(code, 's' | 'i'))
                || (code == 'y' && o.revealed.is_none())
            {
                continue;
            }
            items.push(item(id, label));
        }
        items
    }
    fn run_command(&mut self, id: &str, args: &[String], ctx: &mut Ctx) -> bool {
        if let Some(&(code, _, _)) = MENU_ACTIONS.iter().find(|a| a.1 == id) {
            if !args.is_empty() || !self.context_menu().iter().any(|i| i.command.as_str() == id) {
                return false;
            }
            return self
                .dispatch_input(KeyEvent::new(KeyCode::Char(code), KeyModifiers::NONE), ctx)
                == Handled::Yes;
        }
        match id {
            "otp.export" if args.is_empty() => self.begin_export(),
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

    static TEST_REGISTRY_GENERATION: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    static TEST_LOOKUPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static TEST_PROBES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    static TEST_FILES_EXIST: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    fn test_registry_generation() -> u64 {
        TEST_REGISTRY_GENERATION.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn test_sibling_lookup(_: Option<&Path>) -> Vec<PathBuf> {
        TEST_LOOKUPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        vec![PathBuf::from("mail/accounts.json")]
    }

    fn test_path_exists(_: &Path) -> bool {
        TEST_PROBES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        TEST_FILES_EXIST.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn hooked_pane(dir: &Path, generation: u64, files_exist: bool) -> OtpPane {
        TEST_REGISTRY_GENERATION.store(generation, std::sync::atomic::Ordering::SeqCst);
        TEST_FILES_EXIST.store(files_exist, std::sync::atomic::Ordering::SeqCst);
        pane(dir).with_availability_hooks(
            test_registry_generation,
            test_sibling_lookup,
            test_path_exists,
        )
    }

    #[test]
    fn unchanged_ticks_skip_discovery_and_live_enable_preserves_active_states() {
        let dir = tempfile::tempdir().unwrap();
        let mut untouched = hooked_pane(dir.path(), 0, false);
        TEST_LOOKUPS.store(0, std::sync::atomic::Ordering::SeqCst);
        TEST_PROBES.store(0, std::sync::atomic::Ordering::SeqCst);
        for _ in 0..100 {
            untouched.tick();
        }
        assert_eq!(TEST_LOOKUPS.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(TEST_PROBES.load(std::sync::atomic::Ordering::SeqCst), 0);

        TEST_FILES_EXIST.store(true, std::sync::atomic::Ordering::SeqCst);
        TEST_REGISTRY_GENERATION.store(1, std::sync::atomic::Ordering::SeqCst);
        assert!(untouched.tick());
        assert_eq!(TEST_LOOKUPS.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(TEST_PROBES.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(matches!(untouched.state, State::Locked(_)));

        let mid_entry_dir = tempfile::tempdir().unwrap();
        let mut mid_entry = hooked_pane(mid_entry_dir.path(), 10, false);
        typed(&mut mid_entry, "partly typed");
        TEST_REGISTRY_GENERATION.store(11, std::sync::atomic::Ordering::SeqCst);
        TEST_FILES_EXIST.store(true, std::sync::atomic::Ordering::SeqCst);
        mid_entry.tick();
        assert!(matches!(
            &mid_entry.state,
            State::Create { first, again: None } if first.text.as_str() == "partly typed"
        ));

        let open_dir = tempfile::tempdir().unwrap();
        let mut open = hooked_pane(open_dir.path(), 20, false);
        typed(&mut open, "long passphrase");
        enter(&mut open);
        typed(&mut open, "long passphrase");
        enter(&mut open);
        open.settle();
        assert!(matches!(open.state, State::Open(_)));
        TEST_REGISTRY_GENERATION.store(21, std::sync::atomic::Ordering::SeqCst);
        TEST_FILES_EXIST.store(true, std::sync::atomic::Ordering::SeqCst);
        open.tick();
        assert!(matches!(open.state, State::Open(_)));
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
        assert!(p.run_command("otp.import", &[], &mut Ctx::new()));
        p.run_command("otp.paste", &[file.display().to_string()], &mut Ctx::new());
        enter(&mut p);
        p.settle();
        p
    }

    mod scan;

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
    fn vault_setup_dismisses_stale_errors_and_ignores_duplicate_submit() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = pane(dir.path());
        enter(&mut p);
        assert!(p.message.as_ref().is_some_and(|(_, error)| *error));
        typed(&mut p, "temporary test value");
        enter(&mut p);
        enter(&mut p);
        assert!(p.message.is_none());
        assert!(matches!(p.desktop_screen(), Some(desktop::Screen::Confirm)));
        assert!(p.wants_esc());
        p.handle_key(key(KeyCode::Esc), &mut Ctx::new());
        assert!(matches!(p.desktop_screen(), Some(desktop::Screen::Create)));
        assert!(!dir.path().join("otp/codes.json").exists());
        enter(&mut p);
        assert!(p.message.is_some(), "back clears the first field");
    }

    #[test]
    fn empty_vault_actions_do_not_cover_prompts_or_lock_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = pane(dir.path());
        for _ in 0..2 {
            typed(&mut p, "temporary test value");
            enter(&mut p);
        }
        p.settle();
        assert!(matches!(p.desktop_screen(), Some(desktop::Screen::Empty)));
        assert!(!p.hints().iter().any(|(k, _)| k == "Delete"));
        for action in ["n", "i"] {
            typed(&mut p, action);
            if action == "i" {
                assert!(matches!(p.desktop_screen(), Some(desktop::Screen::Empty)));
                assert!(p.run_command("otp.import", &[], &mut Ctx::new()));
            }
            assert!(p.desktop_screen().is_none());
            p.handle_key(key(KeyCode::Esc), &mut Ctx::new());
            assert!(matches!(p.desktop_screen(), Some(desktop::Screen::Empty)));
        }
        typed(&mut p, "L");
        assert!(matches!(p.desktop_screen(), Some(desktop::Screen::Locked)));
        assert_eq!(p.status(), Some(t!("locked")));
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
        typed(&mut p, "n");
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
        p.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut Ctx::new(),
        );
        assert_eq!(p.clipboard.get().as_deref(), Some("324550"));

        // n moves a counter code on and saves it.
        p.handle_key(key(KeyCode::Down), &mut Ctx::new());
        assert!(p.run_command("otp.next_counter", &[], &mut Ctx::new()));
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
        assert!(p.run_command("otp.import", &[], &mut Ctx::new()));
        p.run_command(
            "otp.paste",
            &[dir.path().join("plain.txt").display().to_string()],
            &mut Ctx::new(),
        );
        enter(&mut p);
        p.settle();
        assert!(text(&p).contains("imported 0 new of 2 codes (2 already here)"));

        p.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
            &mut Ctx::new(),
        );
        typed(&mut p, "bank");
        enter(&mut p);
        assert!(!text(&p).contains("Example") && text(&p).contains("Bank (dave)"));
        p.handle_key(key(KeyCode::Delete), &mut Ctx::new());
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
        typed(&mut p, "n");
        typed(&mut p, "not a uri");
        enter(&mut p);
        assert!(text(&p).contains("not added: not an otpauth:// URI"));
        typed(&mut p, "n");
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
        assert!(p.run_command("otp.import", &[], &mut Ctx::new()));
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
    fn otp_only_reauthentication_locks_an_open_pane_without_a_shared_generation_change() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked(dir.path());
        let keyring = p.keyring.clone();
        assert!(matches!(p.state, State::Open(_)));
        let generation = keyring.generation();
        keyring.require_otp_reauthentication();
        p.tick();
        assert!(matches!(p.state, State::Locked(_)));
        assert!(keyring.is_generation_unlocked(generation));
        typed(&mut p, "long passphrase");
        enter(&mut p);
        p.settle();
        assert!(matches!(p.state, State::Open(_)));
        assert!(!keyring.otp_reauthentication_required());
    }

    #[test]
    fn remembered_otp_stays_open_through_idle_ticks_and_render() {
        #[derive(Default)]
        struct IdleClock(std::sync::atomic::AtomicU64);
        impl robotou_otp::keyring::KeyringClock for IdleClock {
            fn now(&self) -> Duration {
                Duration::from_millis(self.0.load(std::sync::atomic::Ordering::SeqCst))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("otp/codes.json");
        std::fs::create_dir_all(vault.parent().unwrap()).unwrap();
        robotou_otp::Vault::create(&vault, "long passphrase", Cost::MIN).unwrap();
        let clock = std::sync::Arc::new(IdleClock::default());
        let keyring = Keyring::new_with_clock(clock.clone());
        let store = std::sync::Arc::new(Remembered::default());
        robotou_otp::PassphraseStore::save(store.as_ref(), "long passphrase").unwrap();
        keyring.set_store(store);
        let mut pane = pane(dir.path()).sharing(keyring.clone(), None);
        until(&mut pane, "startup recall", |p| {
            matches!(p.state, State::Open(_))
        });

        clock.0.fetch_add(
            FORMER_TIMEOUT.as_millis() as u64,
            std::sync::atomic::Ordering::SeqCst,
        );
        pane.tick();
        shown(&mut pane);
        assert!(matches!(pane.state, State::Open(_)));
        assert!(keyring.get().0.is_some());
    }

    #[test]
    fn automatic_shared_key_open_completes_after_idle() {
        #[derive(Default)]
        struct IdleClock(std::sync::atomic::AtomicU64);
        impl robotou_otp::keyring::KeyringClock for IdleClock {
            fn now(&self) -> Duration {
                Duration::from_millis(self.0.load(std::sync::atomic::Ordering::SeqCst))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let vault_path = dir.path().join("otp/codes.json");
        std::fs::create_dir_all(vault_path.parent().unwrap()).unwrap();
        robotou_otp::Vault::create(&vault_path, "long passphrase", Cost::MIN).unwrap();
        let clock = std::sync::Arc::new(IdleClock::default());
        let keyring = Keyring::new_with_clock(clock.clone());
        let unlocked = Unlocked {
            key: robotou_otp::SealKey::new("long passphrase", Cost::MIN).unwrap(),
            passphrase: zeroize::Zeroizing::new("long passphrase".into()),
        };
        let generation = keyring.unlock(unlocked.clone());
        let result = Vault::open_unlocked(&vault_path, &unlocked);
        let (tx, rx) = channel();
        tx.send(result).unwrap();
        let mut pane = pane(dir.path()).sharing(keyring.clone(), None);
        pane.seen = generation;
        pane.state = State::Unlocking(rx, None);

        clock.0.fetch_add(
            FORMER_TIMEOUT.as_millis() as u64,
            std::sync::atomic::Ordering::SeqCst,
        );
        assert!(pane.tick());
        assert!(matches!(pane.state, State::Open(_)));
        assert!(!keyring.otp_reauthentication_required());
        assert!(keyring.idle_expired(FORMER_TIMEOUT));
    }

    #[test]
    fn otp_manual_lock_preserves_mail_session_and_resists_shared_unlock() {
        #[derive(Default)]
        struct IdleClock(std::sync::atomic::AtomicU64);
        impl robotou_otp::keyring::KeyringClock for IdleClock {
            fn now(&self) -> Duration {
                Duration::from_millis(self.0.load(std::sync::atomic::Ordering::SeqCst))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let vault = dir.path().join("otp/codes.json");
        std::fs::create_dir_all(vault.parent().unwrap()).unwrap();
        robotou_otp::Vault::create(&vault, "long passphrase", Cost::MIN).unwrap();
        let clock = std::sync::Arc::new(IdleClock::default());
        let keyring = Keyring::new_with_clock(clock.clone());
        let store = std::sync::Arc::new(Remembered::default());
        robotou_otp::PassphraseStore::save(store.as_ref(), "long passphrase").unwrap();
        keyring.set_store(store);
        let mut otp = pane(dir.path()).sharing(keyring.clone(), None);
        until(&mut otp, "startup recall", |p| {
            matches!(p.state, State::Open(_))
        });
        let generation = keyring.generation();
        let lease = keyring.activity_lease(generation).unwrap();

        clock.0.fetch_add(
            FORMER_TIMEOUT.as_millis() as u64,
            std::sync::atomic::Ordering::SeqCst,
        );
        otp.tick();
        assert!(matches!(otp.state, State::Open(_)));
        otp.run_command("otp.lock", &[], &mut Ctx::new());
        assert!(keyring.otp_reauthentication_required());
        assert!(matches!(otp.state, State::Locked(_)));
        assert!(keyring.is_generation_unlocked(generation));
        assert_ne!(keyring.recall_state(), Recall::Idle);

        drop(lease);
        assert!(keyring.idle_expired(FORMER_TIMEOUT));

        // Later Mail activity and even a shared-key unlock are not OTP authentication.
        keyring.touch();
        assert!(!keyring.idle_expired(FORMER_TIMEOUT));
        let unlocked = keyring.get().0.unwrap();
        keyring.lock();
        keyring.unlock(unlocked);
        let mut reopened = pane(dir.path()).sharing(keyring.clone(), None);
        reopened.tick();
        assert!(
            matches!(reopened.state, State::Locked(_)),
            "{}",
            text(&reopened)
        );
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

        assert!(p.run_command("otp.import", &[], &mut Ctx::new()));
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

    const WITH_NOTES_AND_TAGS: &str = concat!(
        "otpauth://totp/Example:alice@example.com?secret=JBSWY3DPEHPK3PXP&issuer=Example&codeDisplay=%7B%22note%22%3A%22ALICE_SECRET_RECOVERY%22%2C%22tags%22%3A%5B%22work%22%2C%22cloud%22%5D%7D\n",
        "otpauth://totp/GitHub:bob?secret=GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ&issuer=GitHub&codeDisplay=%7B%22note%22%3A%22BOB_PRIVATE_NOTE%22%2C%22tags%22%3A%5B%22work%22%5D%7D\n",
        "otpauth://hotp/Bank:dave?secret=MFRGGZDFMZTWQ2LK&issuer=Bank&counter=5\n",
    );

    fn unlocked_rich(dir: &std::path::Path) -> OtpPane {
        let mut p = pane(dir);
        typed(&mut p, "long passphrase");
        enter(&mut p);
        typed(&mut p, "long passphrase");
        enter(&mut p);
        p.settle();
        let file = dir.join("rich.txt");
        std::fs::write(&file, WITH_NOTES_AND_TAGS).unwrap();
        assert!(p.run_command("otp.import", &[], &mut Ctx::new()));
        p.run_command("otp.paste", &[file.display().to_string()], &mut Ctx::new());
        enter(&mut p);
        p.settle();
        p
    }

    fn click(row: u16, col: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn right_click_exports_only_marked_codes_encrypted_and_cancel_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());
        let rows = |p: &OtpPane, i: usize| {
            let layout = p.layout();
            (layout.header.len() + layout.entry_rows[i]) as u16
        };
        let mut ctx = Ctx::new();
        for i in [0, 2] {
            p.handle_mouse(click(rows(&p, i), 1), &mut ctx);
        }
        let right = |row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Right),
            ..click(row, 8)
        };
        p.handle_mouse(right(rows(&p, 0)), &mut ctx);
        assert_eq!(p.open_mut().unwrap().export_indices(), vec![0, 2]);
        let command = p.context_menu()[0].command.clone();
        assert!(p.run_command(command.as_str(), &[], &mut ctx));
        p.handle_key(key(KeyCode::Esc), &mut ctx);
        let exports = dir.path().join("otp/exports");
        assert!(!exports.exists());
        assert!(p.run_command(command.as_str(), &[], &mut ctx));
        let line = p.layout().header.len() - 1;
        p.handle_mouse(click(line as u16, 1), &mut ctx);
        let path = std::fs::read_dir(exports)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let file = ImportFile::read(&path).unwrap();
        assert!(file.entries("wrong").is_err());
        let (entries, errors) = file.entries("long passphrase").unwrap();
        assert!(errors.is_empty());
        assert_eq!(entries.len(), 2);
        for (entry, i) in entries.iter().zip([0, 2]) {
            assert!(entry.to_uri() == p.open_mut().unwrap().vault.entries[i].to_uri());
        }
        p.handle_mouse(right(rows(&p, 1)), &mut ctx);
        assert_eq!(p.open_mut().unwrap().export_indices(), vec![1]);
        p.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT), &mut ctx);
        assert_eq!(p.open_mut().unwrap().export_indices(), vec![0, 1]);
        p.handle_key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            &mut ctx,
        );
        assert_eq!(p.open_mut().unwrap().export_indices().len(), 3);
        p.run_command("otp.lock", &[], &mut ctx);
        assert!(p.context_menu().is_empty());
        assert!(!p.run_command(command.as_str(), &[], &mut ctx));
    }

    fn ctrl_s(pane: &mut OtpPane) {
        pane.handle_key(
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
            &mut Ctx::new(),
        );
    }

    fn group_index(pane: &OtpPane, wanted: &str) -> usize {
        let State::Open(open) = &pane.state else {
            panic!("vault is not open")
        };
        let Some(Prompt::EditGroups(editor)) = &open.prompt else {
            panic!("group editor is not open")
        };
        OtpPane::editor_groups(&open.vault.entries, &editor.candidates)
            .iter()
            .position(|(name, _)| name.eq_ignore_ascii_case(wanted))
            .unwrap_or_else(|| panic!("no group named {wanted}"))
    }

    fn choose_group(pane: &mut OtpPane, wanted: &str) {
        let index = group_index(pane, wanted);
        pane.handle_key(key(KeyCode::Home), &mut Ctx::new());
        for _ in 0..index {
            pane.handle_key(key(KeyCode::Down), &mut Ctx::new());
        }
    }

    fn entry_tags(pane: &OtpPane, index: usize) -> Vec<String> {
        let State::Open(open) = &pane.state else {
            panic!("vault is not open")
        };
        open.vault.entries[index].tags()
    }

    #[test]
    fn note_hidden_by_default_even_after_keyring_auto_unlock_and_gated_by_passphrase() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(Remembered::default());
        let keyring = Keyring::new();
        keyring.set_store(store.clone());

        // First run: create vault, import entries with notes & tags, remember passphrase.
        let mut first = pane(dir.path()).sharing(keyring, None);
        typed(&mut first, "long passphrase");
        enter(&mut first);
        typed(&mut first, "long passphrase");
        enter(&mut first);
        first.settle();
        let file = dir.path().join("rich.txt");
        std::fs::write(&file, WITH_NOTES_AND_TAGS).unwrap();
        assert!(first.run_command("otp.import", &[], &mut Ctx::new()));
        first.run_command("otp.paste", &[file.display().to_string()], &mut Ctx::new());
        enter(&mut first);
        first.settle();
        until(&mut first, "remembered", |_| {
            store.0.lock().unwrap().is_some()
        });

        // Second run: auto-unlocks via keyring, yet notes stay strictly hidden!
        let keyring2 = Keyring::new();
        keyring2.set_store(store.clone());
        let mut next = pane(dir.path()).sharing(keyring2, None);
        until(&mut next, "auto-unlocked", |p| {
            matches!(p.state, State::Open(_))
        });

        let view = text(&next);
        assert!(view.contains("🔒 Note"), "masked indicator shown: {view}");
        assert!(
            !view.contains("ALICE_SECRET_RECOVERY"),
            "first note must be hidden by default: {view}"
        );
        assert!(
            !view.contains("BOB_PRIVATE_NOTE"),
            "second note must be hidden by default: {view}"
        );

        // Wrong passphrase keeps note hidden.
        assert!(next.run_command("otp.note", &[], &mut Ctx::new()));
        assert!(text(&next).contains("Enter vault passphrase to view note:"));
        typed(&mut next, "wrong pass");
        assert!(
            !text(&next).contains("wrong pass"),
            "passphrase input must be masked"
        );
        enter(&mut next);
        next.settle();
        let after_wrong = text(&next);
        assert!(after_wrong.contains("wrong password"), "{after_wrong}");
        assert!(!after_wrong.contains("ALICE_SECRET_RECOVERY"));

        // Correct passphrase reveals ONLY the selected entry's note.
        assert!(next.run_command("otp.note", &[], &mut Ctx::new()));
        typed(&mut next, "long passphrase");
        assert!(!text(&next).contains("long passphrase"));
        enter(&mut next);
        next.settle();
        let revealed = text(&next);
        assert!(revealed.contains("ALICE_SECRET_RECOVERY"), "{revealed}");
        assert!(
            !revealed.contains("BOB_PRIVATE_NOTE"),
            "other entry's note must remain hidden: {revealed}"
        );
    }

    #[test]
    fn revealed_note_auto_hides_on_navigation_esc_tag_filter_and_lock() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());

        let reveal_current = |p: &mut OtpPane| {
            assert!(p.run_command("otp.note", &[], &mut Ctx::new()));
            typed(p, "long passphrase");
            enter(p);
            p.settle();
        };

        // Reveal on entry 0, then move Down -> immediately hidden.
        reveal_current(&mut p);
        assert!(text(&p).contains("ALICE_SECRET_RECOVERY"));
        p.handle_key(key(KeyCode::Down), &mut Ctx::new());
        assert!(
            !text(&p).contains("ALICE_SECRET_RECOVERY"),
            "switching entry must auto-hide note"
        );
        assert!(!text(&p).contains("BOB_PRIVATE_NOTE"));

        // Move back Up, reveal, then press Esc -> immediately hidden.
        p.handle_key(key(KeyCode::Up), &mut Ctx::new());
        reveal_current(&mut p);
        assert!(text(&p).contains("ALICE_SECRET_RECOVERY"));
        assert!(p.wants_esc());
        p.handle_key(key(KeyCode::Esc), &mut Ctx::new());
        assert!(!text(&p).contains("ALICE_SECRET_RECOVERY"));

        // Reveal, then change tag filter -> immediately hidden.
        reveal_current(&mut p);
        assert!(text(&p).contains("ALICE_SECRET_RECOVERY"));
        p.handle_key(key(KeyCode::Tab), &mut Ctx::new());
        assert!(
            !text(&p).contains("ALICE_SECRET_RECOVERY"),
            "changing tag filter must hide revealed note"
        );

        // Return to All, reveal, then lock with L -> wiped; unlocking again keeps it hidden.
        p.handle_key(key(KeyCode::Esc), &mut Ctx::new());
        reveal_current(&mut p);
        assert!(text(&p).contains("ALICE_SECRET_RECOVERY"));
        typed(&mut p, "L");
        assert!(text(&p).contains("locked"));
        assert!(!text(&p).contains("ALICE_SECRET_RECOVERY"));
        typed(&mut p, "long passphrase");
        enter(&mut p);
        p.settle();
        assert!(!text(&p).contains("ALICE_SECRET_RECOVERY"));

        // Explicit lock also clears revealed notes.
        reveal_current(&mut p);
        assert!(text(&p).contains("ALICE_SECRET_RECOVERY"));
        p.lock();
        assert!(!text(&p).contains("ALICE_SECRET_RECOVERY"));
    }

    #[test]
    fn copy_edit_add_and_clear_note_persists_to_encrypted_vault() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());

        // Reveal entry 0's note and copy it with `y`.
        assert!(p.run_command("otp.note", &[], &mut Ctx::new()));
        typed(&mut p, "long passphrase");
        enter(&mut p);
        p.settle();
        assert!(p.run_command("otp.copy_note", &[], &mut Ctx::new()));
        assert_eq!(p.clipboard.get().as_deref(), Some("ALICE_SECRET_RECOVERY"));

        // Edit revealed note directly with `e`.
        assert!(p.run_command("otp.edit_note", &[], &mut Ctx::new()));
        p.handle_key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            &mut Ctx::new(),
        );
        typed(&mut p, "NEW_RECOVERY_9999");
        enter(&mut p);
        let after_edit = text(&p);
        assert!(after_edit.contains("saved note"), "{after_edit}");
        assert!(after_edit.contains("NEW_RECOVERY_9999"), "{after_edit}");

        // Verify disk file is encrypted and never contains plaintext note.
        let disk = std::fs::read_to_string(dir.path().join("otp/codes.json")).unwrap();
        assert!(!disk.contains("NEW_RECOVERY_9999"));

        // Adding a note to entry 2 (which has no note) via `e` requires passphrase verification.
        p.handle_key(key(KeyCode::Down), &mut Ctx::new());
        p.handle_key(key(KeyCode::Down), &mut Ctx::new());
        assert!(p.run_command("otp.edit_note", &[], &mut Ctx::new()));
        assert!(text(&p).contains("Enter vault passphrase to edit note:"));
        typed(&mut p, "long passphrase");
        enter(&mut p);
        p.settle();
        assert!(text(&p).contains("Note (empty clears):"));
        typed(&mut p, "BANK_PIN_HINT");
        enter(&mut p);
        assert!(text(&p).contains("BANK_PIN_HINT"));

        // Lock and reopen: persisted notes survive and remain hidden until unlocked.
        typed(&mut p, "L");
        typed(&mut p, "long passphrase");
        enter(&mut p);
        p.settle();
        assert!(!text(&p).contains("NEW_RECOVERY_9999"));
        assert!(!text(&p).contains("BANK_PIN_HINT"));

        assert!(p.run_command("otp.note", &[], &mut Ctx::new()));
        typed(&mut p, "long passphrase");
        enter(&mut p);
        p.settle();
        assert!(text(&p).contains("NEW_RECOVERY_9999"));

        // Clearing the note removes it from the vault.
        assert!(p.run_command("otp.edit_note", &[], &mut Ctx::new()));
        p.handle_key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            &mut Ctx::new(),
        );
        enter(&mut p);
        assert!(text(&p).contains("cleared note"));
        assert!(!text(&p).contains("NEW_RECOVERY_9999"));
    }

    #[test]
    fn countdown_only_reports_visible_timed_codes() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked(dir.path());
        p.open_mut().unwrap().cursor.selected = 0;
        p.set_clock(|| 0);
        assert_eq!(p.countdown_percent(), Some(100));
        p.set_clock(|| 1);
        assert!(p.countdown_percent().unwrap() < 100);
        p.open_mut().unwrap().cursor.selected = 1;
        assert_eq!(p.countdown_percent(), None);
        p.open_mut().unwrap().cursor.selected = 0;
        p.expire_otp_here();
        assert_eq!(p.countdown_percent(), None);
    }

    #[test]
    fn double_click_copies_only_the_clicked_code_and_never_advances_hotp() {
        let dir = tempfile::tempdir().unwrap();
        let mut pane = unlocked(dir.path());
        let mut double = Ctx::new();
        double.set_double_click(true);
        let row = pane.layout().header.len() as u16;
        let mut event = click(row + 1, 3);
        pane.clipboard.set("unchanged");
        pane.handle_mouse(event, &mut Ctx::new());
        assert_eq!(pane.clipboard.get().as_deref(), Some("unchanged"));
        pane.handle_mouse(event, &mut double);
        assert_eq!(pane.clipboard.get().as_deref(), Some("254676"));
        assert!(text(&pane).contains("#5"));

        pane.clipboard.set("unchanged");
        event.kind = MouseEventKind::Down(MouseButton::Right);
        pane.handle_mouse(event, &mut double);
        pane.handle_mouse(click(row + 5, 3), &mut double);
        assert_eq!(pane.clipboard.get().as_deref(), Some("unchanged"));

        let row = pane.layout().header.len() as u16;
        pane.open_mut().unwrap().cursor.top = 1;
        pane.handle_mouse(click(row, 2), &mut double);
        assert_eq!(pane.clipboard.get().as_deref(), Some("254676"));
        pane.clipboard.set("unchanged");
        typed(&mut pane, "n");
        pane.handle_mouse(click(row, 2), &mut double);
        pane.handle_key(key(KeyCode::Esc), &mut Ctx::new());
        pane.lock();
        pane.handle_mouse(click(row, 2), &mut double);
        assert_eq!(pane.clipboard.get().as_deref(), Some("unchanged"));
    }

    #[test]
    fn mixed_case_group_badge_is_visible_in_both_sidebar_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());
        let first = &mut p.open_mut().unwrap().vault.entries[0];
        first.set_tags(["Work"]);
        first.set_group_badge("work", "XY");
        for width in [45, 96] {
            let screen = render_screen(&mut p, width, 16);
            assert!(
                screen
                    .lines()
                    .any(|line| line.chars().take(4).collect::<String>().contains("XY")),
                "{screen}"
            );
        }
    }

    #[test]
    fn group_badges_keep_tag_identity_and_reset_for_all_members() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());
        let mut ctx = Ctx::new();
        for code in [KeyCode::Tab, KeyCode::Tab, KeyCode::F(2)] {
            p.handle_key(key(code), &mut ctx);
        }
        typed(&mut p, "研发");
        ctrl_s(&mut p);
        assert!(text(&p).contains("研发 work"));
        let entries = &p.open_mut().unwrap().vault.entries;
        for entry in &entries[..2] {
            let restored = Entry::parse(&entry.to_uri()).unwrap();
            assert_eq!(restored.group_badges(), [("work".into(), "研发".into())]);
        }
        p.handle_key(key(KeyCode::F(2)), &mut ctx);
        typed(&mut p, "☀");
        p.handle_key(key(KeyCode::Esc), &mut ctx);
        assert!(text(&p).contains("研发 work"));
        p.handle_key(key(KeyCode::F(2)), &mut ctx);
        p.handle_key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            &mut ctx,
        );
        ctrl_s(&mut p);
        assert!(text(&p).contains("[#work 2]"));
    }

    #[test]
    fn tag_grouping_filtering_keyboard_and_mouse_and_note_clicks() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());
        shown(&mut p);

        let initial = text(&p);
        assert!(initial.contains("[All 3]"), "{initial}");
        assert!(initial.contains("#cloud (1)"), "{initial}");
        assert!(initial.contains("#work (2)"), "{initial}");
        assert!(initial.contains("Untagged (1)"), "{initial}");
        assert!(initial.contains("#work #cloud"), "{initial}");

        // Keyboard cycling: Tab -> #cloud -> #work -> Untagged -> All.
        p.handle_key(key(KeyCode::Tab), &mut Ctx::new());
        let cloud = text(&p);
        assert!(cloud.contains("[#cloud 1]"), "{cloud}");
        assert!(cloud.contains("Example (alice@example.com)"));
        assert!(!cloud.contains("GitHub (bob)"));
        assert!(!cloud.contains("Bank (dave)"));

        p.handle_key(key(KeyCode::Tab), &mut Ctx::new());
        let work = text(&p);
        assert!(work.contains("[#work 2]"), "{work}");
        assert!(work.contains("Example (alice@example.com)"));
        assert!(work.contains("GitHub (bob)"));
        assert!(!work.contains("Bank (dave)"));

        p.handle_key(key(KeyCode::Tab), &mut Ctx::new());
        let untagged = text(&p);
        assert!(untagged.contains("[Untagged 1]"), "{untagged}");
        assert!(untagged.contains("Bank (dave)"));
        assert!(!untagged.contains("Example"));

        // Shift+Tab (BackTab) moves back to #work.
        p.handle_key(
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
            &mut Ctx::new(),
        );
        assert!(text(&p).contains("[#work 2]"));

        let screen = render_screen(&mut p, 80, 20);
        assert!(
            screen.contains("Groups") && screen.contains("☁"),
            "{screen}"
        );
        assert_eq!(p.handle_mouse(click(4, 2), &mut Ctx::new()), Handled::Yes);
        assert!(text(&p).contains("[Untagged 1]"));
        p.handle_mouse(click(1, 2), &mut Ctx::new());
        assert!(text(&p).contains("[All 3]"));

        // Mouse click on `🔒 Note` badge of entry 1 (GitHub) opens passphrase prompt for entry 1.
        let layout = p.layout();
        let bob_badge = layout
            .note_hits
            .iter()
            .find(|h| {
                matches!(
                    h.action,
                    NoteActionHit::Badge {
                        row_index: 1,
                        entry_index: 1
                    }
                )
            })
            .expect("Bob note badge");
        p.handle_mouse(
            click(
                (layout.header.len() + bob_badge.row) as u16,
                bob_badge.col_start + p.sidebar.0,
            ),
            &mut Ctx::new(),
        );
        assert!(text(&p).contains("Enter vault passphrase to view note:"));
        typed(&mut p, "long passphrase");
        enter(&mut p);
        p.settle();
        assert!(text(&p).contains("BOB_PRIVATE_NOTE"));

        // Click `[y] Copy note`, then `[Esc] Hide`.
        let layout = p.layout();
        let copy_hit = layout
            .note_hits
            .iter()
            .find(|h| h.action == NoteActionHit::Copy)
            .expect("Copy button");
        p.handle_mouse(
            click(
                (layout.header.len() + copy_hit.row) as u16,
                copy_hit.col_start + p.sidebar.0,
            ),
            &mut Ctx::new(),
        );
        assert_eq!(p.clipboard.get().as_deref(), Some("BOB_PRIVATE_NOTE"));

        let layout = p.layout();
        let hide_hit = layout
            .note_hits
            .iter()
            .find(|h| h.action == NoteActionHit::Hide)
            .expect("Hide button");
        p.handle_mouse(
            click(
                (layout.header.len() + hide_hit.row) as u16,
                hide_hit.col_start + p.sidebar.0,
            ),
            &mut Ctx::new(),
        );
        assert!(!text(&p).contains("BOB_PRIVATE_NOTE"));
    }

    #[test]
    fn search_matches_issuer_account_and_tags_and_never_leaks_hidden_notes() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());

        // Searching hidden note text returns zero matches.
        p.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
            &mut Ctx::new(),
        );
        typed(&mut p, "ALICE_SECRET");
        enter(&mut p);
        let no_leak = text(&p);
        assert!(no_leak.contains("No code matches the filter."), "{no_leak}");
        assert!(!no_leak.contains("Example (alice@example.com)"));

        // Clear filter, search by tag name (`cloud`) and `#tag` (`#cloud`).
        p.handle_key(key(KeyCode::Esc), &mut Ctx::new());
        p.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
            &mut Ctx::new(),
        );
        typed(&mut p, "cloud");
        enter(&mut p);
        let by_tag = text(&p);
        assert!(by_tag.contains("Example (alice@example.com)"), "{by_tag}");
        assert!(!by_tag.contains("GitHub (bob)"));
        assert!(!by_tag.contains("Bank (dave)"));

        p.handle_key(key(KeyCode::Esc), &mut Ctx::new());
        p.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
            &mut Ctx::new(),
        );
        typed(&mut p, "#work");
        enter(&mut p);
        let by_hash = text(&p);
        assert!(by_hash.contains("Example (alice@example.com)"));
        assert!(by_hash.contains("GitHub (bob)"));
        assert!(!by_hash.contains("Bank (dave)"));
    }

    #[test]
    fn group_form_adds_toggles_removes_saves_cancels_and_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());

        // Select ungrouped Bank and open the real form. Tab moves from available groups to input.
        p.handle_key(key(KeyCode::Down), &mut Ctx::new());
        p.handle_key(key(KeyCode::Down), &mut Ctx::new());
        assert!(p.run_command("otp.groups", &[], &mut Ctx::new()));
        let form = text(&p);
        assert!(form.contains("Edit groups · Bank (dave)"), "{form}");
        assert!(form.contains("Available groups"), "{form}");
        assert!(form.contains("Save") && form.contains("Cancel"), "{form}");
        p.handle_key(key(KeyCode::Tab), &mut Ctx::new());

        // `t` is ordinary text in the input. New names accept comma/fullwidth comma/#,
        // normalize duplicates, and Enter only adds candidates.
        typed(&mut p, " Finance, #ops，中文, finance, team");
        enter(&mut p);
        assert_eq!(entry_tags(&p, 2), Vec::<String>::new());
        let candidates = text(&p);
        assert!(candidates.contains("#Finance"), "{candidates}");
        assert!(candidates.contains("#ops"), "{candidates}");
        assert!(candidates.contains("#中文"), "{candidates}");
        assert!(candidates.contains("#team"), "{candidates}");

        // Ctrl+S is the only persistent keyboard save from the add field.
        ctrl_s(&mut p);
        assert_eq!(entry_tags(&p, 2), vec!["Finance", "ops", "中文", "team"]);
        let updated = text(&p);
        assert!(
            updated.contains("Groups saved for Bank (dave)"),
            "{updated}"
        );
        assert!(!updated.contains("Untagged"), "{updated}");

        // Reopen from disk, then remove one membership through the available-group list.
        typed(&mut p, "L");
        typed(&mut p, "long passphrase");
        enter(&mut p);
        p.settle();
        assert_eq!(entry_tags(&p, 2), vec!["Finance", "ops", "中文", "team"]);
        p.handle_key(key(KeyCode::Down), &mut Ctx::new());
        p.handle_key(key(KeyCode::Down), &mut Ctx::new());
        assert!(p.run_command("otp.groups", &[], &mut Ctx::new()));
        choose_group(&mut p, "ops");
        p.handle_key(key(KeyCode::Char(' ')), &mut Ctx::new());
        ctrl_s(&mut p);
        assert_eq!(entry_tags(&p, 2), vec!["Finance", "中文", "team"]);

        // A dirty Esc asks explicitly; a second Esc discards candidates without changing disk.
        assert!(p.run_command("otp.groups", &[], &mut Ctx::new()));
        p.handle_key(key(KeyCode::Tab), &mut Ctx::new());
        typed(&mut p, "cancelled");
        enter(&mut p);
        p.handle_key(key(KeyCode::Esc), &mut Ctx::new());
        assert!(text(&p).contains("Discard unsaved group changes?"));
        p.handle_key(key(KeyCode::Esc), &mut Ctx::new());
        assert_eq!(entry_tags(&p, 2), vec!["Finance", "中文", "team"]);
        assert!(text(&p).contains("nothing was saved"));
    }

    #[test]
    fn group_save_requires_pending_text_to_be_added_or_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());
        assert!(p.run_command("otp.groups", &[], &mut Ctx::new()));
        choose_group(&mut p, "cloud");
        p.handle_key(key(KeyCode::Char(' ')), &mut Ctx::new());
        p.handle_key(key(KeyCode::Tab), &mut Ctx::new());
        typed(&mut p, "pending-team");

        ctrl_s(&mut p);
        assert_eq!(entry_tags(&p, 0), vec!["work", "cloud"]);
        let blocked = text(&p);
        assert!(
            blocked.contains("pending-team"),
            "pending input is preserved: {blocked}"
        );
        assert!(
            blocked.contains("Add the typed groups or clear the field before saving"),
            "save explains the required resolution: {blocked}"
        );

        p.handle_key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            &mut Ctx::new(),
        );
        ctrl_s(&mut p);
        assert_eq!(entry_tags(&p, 0), vec!["work"]);

        assert!(p.run_command("otp.groups", &[], &mut Ctx::new()));
        p.handle_key(key(KeyCode::Tab), &mut Ctx::new());
        typed(&mut p, "clean-pending");
        ctrl_s(&mut p);
        assert!(text(&p).contains("clean-pending"));
        p.handle_key(key(KeyCode::Esc), &mut Ctx::new());
        assert!(text(&p).contains("Discard unsaved group changes?"));
        p.handle_key(key(KeyCode::Enter), &mut Ctx::new());
        assert!(
            text(&p).contains("clean-pending"),
            "cancel can keep editing"
        );
    }

    #[cfg(unix)]
    #[test]
    fn group_save_final_rename_failure_keeps_official_tags_and_retryable_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());
        p.handle_key(key(KeyCode::Down), &mut Ctx::new());
        p.handle_key(key(KeyCode::Down), &mut Ctx::new());
        assert!(p.run_command("otp.groups", &[], &mut Ctx::new()));
        p.handle_key(key(KeyCode::Tab), &mut Ctx::new());
        typed(&mut p, "retry-team");
        enter(&mut p);
        assert!(entry_tags(&p, 2).is_empty());

        // Keep the existing lock and temporary files writable, but remove directory write
        // permission. Reading/decrypting the vault and writing/syncing the temporary file then
        // succeed; only the final atomic rename is refused.
        use std::os::unix::fs::PermissionsExt as _;
        let vault = dir.path().join("otp/codes.json");
        let parent = vault.parent().unwrap();
        let tmp = vault.with_extension("tmp");
        std::fs::write(&tmp, "synthetic old temporary content").unwrap();
        let original_mode = std::fs::metadata(parent).unwrap().permissions().mode();
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o500)).unwrap();
        ctrl_s(&mut p);
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(original_mode)).unwrap();
        assert!(entry_tags(&p, 2).is_empty(), "official memory stays old");
        let failed = text(&p);
        assert!(failed.contains("Changes are not saved"), "{failed}");
        assert!(
            failed.contains("#retry-team"),
            "candidate remains: {failed}"
        );
        let State::Open(open) = &p.state else {
            panic!()
        };
        let Some(Prompt::EditGroups(editor)) = &open.prompt else {
            panic!("failure must remain in the editor")
        };
        assert_eq!(editor.focus, GroupFocus::Save);
        assert!(editor.error.is_some());

        // Retry the same candidate after restoring commit permission.
        let _ = std::fs::remove_file(&tmp);
        ctrl_s(&mut p);
        assert_eq!(entry_tags(&p, 2), vec!["retry-team"]);
        assert!(text(&p).contains("Groups saved for Bank (dave)"));
    }

    #[test]
    fn group_save_refuses_to_overwrite_an_external_vault_change() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());
        assert!(p.run_command("otp.groups", &[], &mut Ctx::new()));
        p.handle_key(key(KeyCode::Tab), &mut Ctx::new());
        typed(&mut p, "local-candidate");
        enter(&mut p);

        let path = dir.path().join("otp/codes.json");
        let (mut external, errors) = Vault::open(&path, "long passphrase").unwrap();
        assert!(errors.is_empty());
        external.entries[0].set_note(Some("EXTERNAL_NOTE_VERSION"));
        external.save().unwrap();

        ctrl_s(&mut p);
        let view = text(&p);
        let (persisted, errors) = Vault::open(&path, "long passphrase").unwrap();
        assert!(errors.is_empty());
        assert_eq!(
            persisted.entries[0].note().map(|note| note.to_string()),
            Some("EXTERNAL_NOTE_VERSION".to_string()),
            "group save overwrote an independently persisted note; UI was: {view}"
        );
        assert_eq!(persisted.entries[0].tags(), vec!["work", "cloud"]);
        assert!(
            view.contains("changed while editing"),
            "an external vault version change must be rejected: {view}"
        );
        assert!(
            view.contains("#local-candidate"),
            "candidate remains: {view}"
        );
    }

    #[test]
    fn group_save_preserves_external_changes_to_other_entries() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());
        assert!(p.run_command("otp.groups", &[], &mut Ctx::new()));
        p.handle_key(key(KeyCode::Tab), &mut Ctx::new());
        typed(&mut p, "local-candidate");
        enter(&mut p);

        let path = dir.path().join("otp/codes.json");
        let (mut external, errors) = Vault::open(&path, "long passphrase").unwrap();
        assert!(errors.is_empty());
        external.entries[1].set_note(Some("EXTERNAL_OTHER_ENTRY_NOTE"));
        external.save().unwrap();

        ctrl_s(&mut p);
        let view = text(&p);
        assert!(view.contains("Groups saved for Example"), "{view}");
        let (persisted, errors) = Vault::open(&path, "long passphrase").unwrap();
        assert!(errors.is_empty());
        assert_eq!(
            persisted.entries[1].note().map(|note| note.to_string()),
            Some("EXTERNAL_OTHER_ENTRY_NOTE".to_string())
        );
        assert_eq!(
            persisted.entries[0].tags(),
            vec!["work", "cloud", "local-candidate"]
        );
    }

    #[test]
    fn structured_comma_group_and_unknown_codedisplay_fields_survive_edit() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());
        let before = {
            let State::Open(open) = &mut p.state else {
                panic!()
            };
            let entry = &mut open.vault.entries[0];
            entry.set_tags(["legacy,team", "work"]);
            let raw = entry
                .extra
                .iter_mut()
                .find(|(key, _)| key == "codeDisplay")
                .unwrap();
            let mut value: serde_json::Value = serde_json::from_str(&raw.1).unwrap();
            value["pinned"] = serde_json::Value::Bool(true);
            raw.1 = serde_json::to_string(&value).unwrap();
            let before = entry.clone();
            open.vault.save().unwrap();
            before
        };

        assert!(p.run_command("otp.groups", &[], &mut Ctx::new()));
        let form = text(&p);
        assert!(form.contains("#legacy,team"), "structured tag: {form}");
        p.handle_key(key(KeyCode::Tab), &mut Ctx::new());
        typed(&mut p, "新規，WORK,#新規");
        enter(&mut p);
        ctrl_s(&mut p);

        let State::Open(open) = &p.state else {
            panic!()
        };
        let after = &open.vault.entries[0];
        assert_eq!(after.tags(), vec!["legacy,team", "work", "新規"]);
        assert_eq!(after.issuer, before.issuer);
        assert_eq!(after.account, before.account);
        assert_eq!(after.params, before.params);
        assert_eq!(after.note(), before.note());
        let raw = after
            .extra
            .iter()
            .find(|(key, _)| key == "codeDisplay")
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw.1).unwrap();
        assert_eq!(value["pinned"], serde_json::Value::Bool(true));
    }

    #[test]
    fn group_saves_preserve_filters_and_report_when_entries_or_groups_leave() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());
        p.handle_key(key(KeyCode::Tab), &mut Ctx::new()); // cloud
        p.handle_key(key(KeyCode::Tab), &mut Ctx::new()); // work
        assert!(text(&p).contains("[#work 2]"));

        // Removing Example from work keeps the filter and selects the remaining visible entry.
        assert!(p.run_command("otp.groups", &[], &mut Ctx::new()));
        choose_group(&mut p, "work");
        p.handle_key(key(KeyCode::Char(' ')), &mut Ctx::new());
        ctrl_s(&mut p);
        let one_left = text(&p);
        assert!(one_left.contains("[#work 1]"), "{one_left}");
        assert!(one_left.contains("GitHub (bob)"), "{one_left}");
        assert!(
            one_left.contains("outside the current filter"),
            "{one_left}"
        );
        assert!(
            p.clipboard.get().is_none(),
            "selection changes never copy a code"
        );

        // Removing the last member makes the empty filter group disappear and returns to All.
        assert!(p.run_command("otp.groups", &[], &mut Ctx::new()));
        choose_group(&mut p, "work");
        p.handle_key(key(KeyCode::Char(' ')), &mut Ctx::new());
        ctrl_s(&mut p);
        let gone = text(&p);
        assert!(gone.contains("[All 3]"), "{gone}");
        assert!(!gone.contains("#work ("), "{gone}");
        assert!(gone.contains("empty group disappeared"), "{gone}");
    }

    #[test]
    fn shared_lock_drops_group_candidates_and_never_reveals_notes() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());
        assert!(p.run_command("otp.groups", &[], &mut Ctx::new()));
        p.handle_key(key(KeyCode::Tab), &mut Ctx::new());
        typed(&mut p, "not-saved");
        enter(&mut p);
        assert!(text(&p).contains("#not-saved"));
        p.lock();
        assert!(text(&p).contains("locked"));
        assert!(!text(&p).contains("not-saved"));
        assert!(!text(&p).contains("ALICE_SECRET_RECOVERY"));

        typed(&mut p, "long passphrase");
        enter(&mut p);
        p.settle();
        assert_eq!(entry_tags(&p, 0), vec!["work", "cloud"]);
        assert!(!text(&p).contains("ALICE_SECRET_RECOVERY"));
    }

    #[test]
    fn generation_lock_prevents_a_new_stale_group_editor_from_being_admitted() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());
        p.keyring.hold();
        p.start_edit_groups();
        assert!(text(&p).contains("locked"));
        assert!(!text(&p).contains("Edit groups ·"));
    }

    #[test]
    fn web_generation_lock_prevents_a_stale_group_editor_from_starting_save() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());
        assert!(p.run_command("otp.groups", &[], &mut Ctx::new()));
        p.handle_key(key(KeyCode::Tab), &mut Ctx::new());
        typed(&mut p, "stale-web-lock");
        enter(&mut p);
        assert!(text(&p).contains("#stale-web-lock"));

        p.keyring.hold();
        p.save_group_editor();
        assert!(text(&p).contains("locked"));
        assert!(!text(&p).contains("stale-web-lock"));

        typed(&mut p, "long passphrase");
        enter(&mut p);
        p.settle();
        assert_eq!(entry_tags(&p, 0), vec!["work", "cloud"]);
    }

    #[test]
    fn visible_group_action_and_editor_controls_have_mouse_hit_regions_at_small_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());
        let compact = render_screen(&mut p, 42, 9);
        assert!(compact.contains("Edit groups"), "{compact}");

        let layout = p.layout();
        let edit = layout
            .group_hits
            .iter()
            .find(|hit| matches!(hit.action, GroupAction::OpenEditor))
            .expect("visible Edit groups mouse target");
        assert_eq!(
            p.handle_mouse(
                click(edit.row as u16, edit.col_start + p.sidebar.0),
                &mut Ctx::new()
            ),
            Handled::Yes
        );
        let compact_form = render_screen(&mut p, 42, 9);
        assert!(compact_form.contains("Save"), "{compact_form}");
        assert!(compact_form.contains("Cancel"), "{compact_form}");

        // Click the existing cloud checkbox, then click Save.
        let layout = p.layout();
        let cloud = layout
            .group_hits
            .iter()
            .find(|hit| matches!(&hit.action, GroupAction::Toggle(name) if name == "cloud"))
            .expect("cloud checkbox");
        let top = match &p.state {
            State::Open(open) => match &open.prompt {
                Some(Prompt::EditGroups(editor)) => editor.groups.top,
                _ => 0,
            },
            _ => 0,
        };
        p.handle_mouse(
            click(
                (layout.header.len() + cloud.row.saturating_sub(top)) as u16,
                cloud.col_start,
            ),
            &mut Ctx::new(),
        );
        let layout = p.layout();
        let save = layout
            .group_hits
            .iter()
            .find(|hit| matches!(hit.action, GroupAction::Save))
            .expect("Save button");
        p.handle_mouse(click(save.row as u16, save.col_start), &mut Ctx::new());
        assert_eq!(entry_tags(&p, 0), vec!["work"]);

        // Remove chip, new-input/Add, Cancel, and explicit Discard are mouse reachable too.
        let layout = p.layout();
        let edit = layout
            .group_hits
            .iter()
            .find(|hit| matches!(hit.action, GroupAction::OpenEditor))
            .unwrap();
        p.handle_mouse(click(edit.row as u16, edit.col_start), &mut Ctx::new());
        let layout = p.layout();
        let remove = layout
            .group_hits
            .iter()
            .find(|hit| matches!(&hit.action, GroupAction::Remove(name) if name == "work"))
            .unwrap();
        p.handle_mouse(
            click((layout.header.len() + remove.row) as u16, remove.col_start),
            &mut Ctx::new(),
        );
        let layout = p.layout();
        let input = layout
            .group_hits
            .iter()
            .find(|hit| matches!(hit.action, GroupAction::FocusInput))
            .unwrap();
        p.handle_mouse(click(input.row as u16, input.col_start), &mut Ctx::new());
        typed(&mut p, "mouse-new");
        let layout = p.layout();
        let add = layout
            .group_hits
            .iter()
            .find(|hit| matches!(hit.action, GroupAction::Add))
            .unwrap();
        p.handle_mouse(click(add.row as u16, add.col_start), &mut Ctx::new());
        let layout = p.layout();
        let cancel = layout
            .group_hits
            .iter()
            .find(|hit| matches!(hit.action, GroupAction::Cancel))
            .unwrap();
        p.handle_mouse(click(cancel.row as u16, cancel.col_start), &mut Ctx::new());
        let layout = p.layout();
        let discard = layout
            .group_hits
            .iter()
            .find(|hit| matches!(hit.action, GroupAction::Discard))
            .unwrap();
        p.handle_mouse(
            click(discard.row as u16, discard.col_start),
            &mut Ctx::new(),
        );
        assert_eq!(entry_tags(&p, 0), vec!["work"]);

        // With no match, the action stays visible but explains why it is disabled.
        p.handle_key(
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
            &mut Ctx::new(),
        );
        typed(&mut p, "does-not-exist");
        enter(&mut p);
        let empty = text(&p);
        assert!(empty.contains("Edit groups") && empty.contains("Select an entry first"));
        assert!(!p.run_command("otp.groups", &[], &mut Ctx::new()));
        assert!(text(&p).contains("Select an entry first"));
    }

    fn render_screen(p: &mut OtpPane, width: u16, height: u16) -> String {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        p.render(area, &mut buf, true, &mut Vec::new());
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn editing_tags_from_actions_immediately_clears_revealed_note() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = unlocked_rich(dir.path());

        // Reveal entry 0's note.
        assert!(p.run_command("otp.note", &[], &mut Ctx::new()));
        typed(&mut p, "long passphrase");
        enter(&mut p);
        p.settle();
        assert!(text(&p).contains("ALICE_SECRET_RECOVERY"));

        // Choosing Edit groups must immediately clear/hide the revealed note.
        assert!(p.run_command("otp.groups", &[], &mut Ctx::new()));
        let view = text(&p);
        assert!(view.contains("Edit groups · Example"), "{view}");
        assert!(
            !view.contains("ALICE_SECRET_RECOVERY"),
            "t must immediately clear revealed note: {view}"
        );

        // Cancelling tag edit keeps the note hidden.
        p.handle_key(key(KeyCode::Esc), &mut Ctx::new());
        assert!(!text(&p).contains("ALICE_SECRET_RECOVERY"));
    }

    #[test]
    fn pinned_header_keeps_prompts_tag_bar_and_errors_visible_when_scrolled() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = pane(dir.path());
        typed(&mut p, "long passphrase");
        enter(&mut p);
        typed(&mut p, "long passphrase");
        enter(&mut p);
        p.settle();

        // Populate 25 entries, with tags and a note on entry #20 (0-based index 19 -> Service20).
        let mut lines = String::new();
        for n in 1..=25 {
            let tag = if n % 5 == 0 { "ops" } else { "dev" };
            lines.push_str(&format!(
                "otpauth://totp/Service{n:02}:user{n}@ex.com?secret=JBSWY3DPEHPK3PXP&issuer=Service{n:02}&codeDisplay=%7B%22note%22%3A%22NOTE_{n:02}%22%2C%22tags%22%3A%5B%22{tag}%22%5D%7D\n"
            ));
        }
        let file = dir.path().join("many.txt");
        std::fs::write(&file, lines).unwrap();
        assert!(p.run_command("otp.import", &[], &mut Ctx::new()));
        p.run_command("otp.paste", &[file.display().to_string()], &mut Ctx::new());
        enter(&mut p);
        p.settle();

        // Navigate down to entry #20 in a 10-row viewport.
        render_screen(&mut p, 80, 10);
        for _ in 0..19 {
            p.handle_key(key(KeyCode::Down), &mut Ctx::new());
        }
        let scrolled = render_screen(&mut p, 80, 10);
        assert!(
            scrolled.contains("▌▦  All") && scrolled.contains("25 │"),
            "tag bar pinned while scrolled: {scrolled}"
        );
        assert!(
            scrolled.contains("Service20"),
            "entry #20 visible in scrollable body: {scrolled}"
        );

        // Choosing View note keeps the passphrase prompt visible in the 10-row viewport.
        assert!(p.run_command("otp.note", &[], &mut Ctx::new()));
        let prompt_v = render_screen(&mut p, 80, 10);
        assert!(
            prompt_v.contains("Enter vault passphrase to view note:"),
            "v prompt must stay visible when scrolled: {prompt_v}"
        );
        assert!(prompt_v.contains("Service20"), "{prompt_v}");

        // Wrong password error banner stays visible in the 10-row viewport.
        typed(&mut p, "wrong");
        enter(&mut p);
        p.settle();
        let err_screen = render_screen(&mut p, 80, 10);
        assert!(
            err_screen.contains("wrong password"),
            "error banner must stay visible when scrolled: {err_screen}"
        );

        // Choosing Edit note keeps the edit-note passphrase prompt visible.
        assert!(p.run_command("otp.edit_note", &[], &mut Ctx::new()));
        let prompt_e = render_screen(&mut p, 80, 10);
        assert!(
            prompt_e.contains("Enter vault passphrase to edit note:"),
            "e prompt must stay visible when scrolled: {prompt_e}"
        );
        p.handle_key(key(KeyCode::Esc), &mut Ctx::new());

        // Choosing Edit groups keeps Save/Cancel and the group editor visible.
        assert!(p.run_command("otp.groups", &[], &mut Ctx::new()));
        let prompt_t = render_screen(&mut p, 80, 10);
        assert!(
            prompt_t.contains("Edit groups") && prompt_t.contains("Save"),
            "t form must stay visible when scrolled: {prompt_t}"
        );
        p.handle_key(key(KeyCode::Esc), &mut Ctx::new());

        // The group sidebar remains clickable while the entry list scrolls.
        render_screen(&mut p, 80, 10);
        assert_eq!(p.handle_mouse(click(3, 2), &mut Ctx::new()), Handled::Yes);
        let filtered = render_screen(&mut p, 80, 10);
        assert!(
            filtered.contains("▌OP ops") && filtered.contains("5 │"),
            "{filtered}"
        );
        assert!(
            filtered.contains("Service05") && !filtered.contains("Service19"),
            "{filtered}"
        );
    }

    #[test]
    fn multiline_note_edit_sanitizes_control_chars_on_display_and_paste() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = pane(dir.path());
        typed(&mut p, "long passphrase");
        enter(&mut p);
        typed(&mut p, "long passphrase");
        enter(&mut p);
        p.settle();

        let uri = "otpauth://totp/Multi:me?secret=JBSWY3DPEHPK3PXP&issuer=Multi&codeDisplay=%7B%22note%22%3A%22first%20line%5Cnsecond%20line%5Cr%5Cnthird%20line%22%7D";
        typed(&mut p, "n");
        p.run_command("otp.paste", &[uri.to_string()], &mut Ctx::new());
        enter(&mut p);

        // Reveal and enter EditNote on the multiline note.
        assert!(p.run_command("otp.edit_note", &[], &mut Ctx::new()));
        typed(&mut p, "long passphrase");
        enter(&mut p);
        p.settle();

        let layout = p.layout();
        let prompt_line = layout
            .header
            .iter()
            .map(ToString::to_string)
            .find(|l| l.contains("Note (empty clears):"))
            .expect("EditNote prompt line");
        assert!(
            prompt_line.contains("first line↵second line↵third line"),
            "newlines displayed as ↵: {prompt_line:?}"
        );
        assert!(
            !prompt_line.chars().any(|c| c.is_control()),
            "rendered line must not contain raw control chars: {prompt_line:?}"
        );

        let screen = render_screen(&mut p, 100, 10);
        assert!(
            screen.contains("first line↵second line↵third line"),
            "{screen}"
        );

        // Pasting multiline text into a single-line input collapses embedded CR/LF.
        p.run_command("otp.paste", &["\textra\r\nmore\n".into()], &mut Ctx::new());
        let after_paste = p
            .layout()
            .header
            .iter()
            .map(ToString::to_string)
            .find(|l| l.contains("Note (empty clears):"))
            .expect("EditNote prompt line");
        assert!(
            !after_paste.chars().any(|c| c.is_control()),
            "pasted text must not emit raw control chars: {after_paste:?}"
        );
        assert!(after_paste.contains("extra more"), "{after_paste:?}");
    }
}
