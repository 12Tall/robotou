//! The mail tab: IMAP and SMTP accounts, read and written as text. Like the OTP tab it belongs to
//! the user, not to a workspace, so it is the same on every host.
//!
//! The accounts and their passwords or tokens are kept in a sealed vault
//! (`<data dir>/mail/accounts.json`, see `robotou_mail::vault`) with the 2FA tab's passphrase,
//! asked once per run or remembered (see `crate::remember`); the tab locks again after
//! [`AUTO_LOCK`] without a key press here (not while a message is being written), or with `L`. Each account's network work runs on its own
//! thread (`robotou_mail::Worker`).
//!
//! Keys in the list: ↑↓ choose, Enter read, c write, r reply, R reply to all, f forward,
//! d delete, u read/unread, s star, g refresh, M more, F folders, Tab next account,
//! A add an account, X remove it, L lock.

mod fields;

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use robotou_core::clipboard::Clipboard;
use robotou_core::i18n::{pad, tr};
use robotou_core::t;
use robotou_core::{Ctx, Handled, Pane, PaneKind};
use robotou_mail::account::{self, Account, Auth};
use robotou_mail::imap::{Folder, Role};
use robotou_mail::message::{self, Message, Summary};
use robotou_mail::net::{Security, Server};
use robotou_mail::oauth::{self, OAuthError, Provider, SignIn, Tokens};
use robotou_mail::{Draft, MailError, Reply, Request, Vault, VaultError, Worker};
use robotou_otp::{Cost, Keyring, Recall, Unlocked};
use unicode_width::UnicodeWidthStr;
use zeroize::Zeroizing;

use self::fields::{Field, Form, FormField};
use super::list::{enter, render_rows, rows_from, ListCursor, ListMouse, WHEEL_STEP};

/// How long the tab stays open without a key press in it.
pub const AUTO_LOCK: Duration = Duration::from_secs(10 * 60);

/// Passphrases shorter than this are refused for a new vault.
const MIN_PASSPHRASE: usize = 8;

/// Messages fetched at first, and added by M.
const PAGE: u32 = 50;

/// How long a browser sign-in may take.
const SIGN_IN_WAIT: Duration = Duration::from_secs(5 * 60);

/// The vault file under the data dir.
pub fn vault_path() -> Option<PathBuf> {
    robotou_core::config::data_dir().map(|d| d.join("mail").join("accounts.json"))
}

/// Opens `url` in the system's browser; false when there is no way to.
fn open_in_system_browser(url: &str) -> bool {
    use std::process::{Command, Stdio};
    let mut command = if cfg!(target_os = "windows") {
        let mut c = Command::new("rundll32");
        c.args(["url.dll,FileProtocolHandler", url]);
        c
    } else {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

// Form labels and choices: English, translated where drawn (see `texts`).
const ADDRESS: &str = "Address";
const NAME: &str = "Your name";
const SIGN_IN: &str = "Sign in with";
const PASSWORD: &str = "Password";
const CLIENT_ID: &str = "Client ID";
const CLIENT_SECRET: &str = "Client secret";
const LOGIN: &str = "User name";
const IMAP_HOST: &str = "IMAP server";
const IMAP_PORT: &str = "IMAP port";
const IMAP_SECURITY: &str = "IMAP security";
const SMTP_HOST: &str = "SMTP server";
const SMTP_PORT: &str = "SMTP port";
const SMTP_SECURITY: &str = "SMTP security";
const TO: &str = "To";
const CC: &str = "Cc";
const BCC: &str = "Bcc";
const SUBJECT: &str = "Subject";
const BODY: &str = "Message";
const BY_PASSWORD: &str = "password";
const MICROSOFT: &str = "Microsoft";
const GOOGLE: &str = "Google";
const TLS: &str = "TLS";
const STARTTLS: &str = "STARTTLS";
const PLAIN: &str = "plain (this machine only)";

/// Text the tab draws through `tr` without a literal at the call: form labels and choices.
#[cfg(test)]
pub fn texts() -> Vec<&'static str> {
    vec![
        ADDRESS,
        NAME,
        SIGN_IN,
        PASSWORD,
        CLIENT_ID,
        CLIENT_SECRET,
        LOGIN,
        IMAP_HOST,
        IMAP_PORT,
        IMAP_SECURITY,
        SMTP_HOST,
        SMTP_PORT,
        SMTP_SECURITY,
        TO,
        CC,
        BCC,
        SUBJECT,
        BODY,
        BY_PASSWORD,
        PLAIN,
        // The headers of a message read.
        "From",
        "Date",
        // What each provider signs in with (`account::Preset::note`).
        "app password or Google sign-in",
        "Microsoft sign-in only: passwords are refused",
        "app-specific password",
        "app password",
        "authorization code from QQ Mail settings",
        "authorization code from the mailbox settings",
        // Hints of the views past the first.
        "read",
        "write",
        "reply",
        "reply all",
        "forward",
        "read/unread",
        "star",
        "folders",
        "next account",
        "add account",
        "save attachment",
        "next field",
        "copy address",
        "use the pasted address",
        "yes",
    ]
}

fn security_name(s: Security) -> &'static str {
    match s {
        Security::Tls => TLS,
        Security::StartTls => STARTTLS,
        Security::Plain => PLAIN,
    }
}

fn security_of(name: &str) -> Security {
    match name {
        STARTTLS => Security::StartTls,
        PLAIN => Security::Plain,
        _ => Security::Tls,
    }
}

/// What to do once a message being fetched arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Then {
    Read,
    Reply,
    ReplyAll,
    Forward,
}

impl Then {
    fn name(self) -> &'static str {
        match self {
            Then::Read => "read",
            Then::Reply => "reply",
            Then::ReplyAll => "reply_all",
            Then::Forward => "forward",
        }
    }

    fn named(name: &str) -> Option<Self> {
        [Then::Read, Then::Reply, Then::ReplyAll, Then::Forward]
            .into_iter()
            .find(|t| t.name() == name)
    }
}

/// What a mail pane is: the panel of the left column, or one of the tabs it opens. Each holds
/// its own copy of the vault, opened with the key the keyring shares, and threads for only the
/// accounts it shows.
#[derive(Clone, Debug, PartialEq)]
enum Part {
    /// Every account in one pane, listing, reading and writing in place: the tab that adds an
    /// account (which then shows its inbox).
    Whole,
    /// The mail panel: accounts and their folders.
    Panel,
    /// One account's folder: its messages.
    Folder { account: String, folder: String },
    /// One message.
    Message {
        account: String,
        folder: String,
        uid: u32,
    },
    /// A message being written: new, or answering the message `uid` of `folder`.
    Compose {
        account: String,
        answer: Option<(String, u32, Then)>,
    },
}

impl Part {
    /// The one account a tab shows; the panel and the whole pane show them all.
    fn account(&self) -> Option<&str> {
        match self {
            Part::Whole | Part::Panel => None,
            Part::Folder { account, .. }
            | Part::Message { account, .. }
            | Part::Compose { account, .. } => Some(account),
        }
    }
}

/// Counts the vault's saves, by any mail pane: the others then read it again.
static VAULT_SAVES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A change to the accounts, made to the vault as it is on disk.
enum Change {
    /// Adds the account, or replaces the one with its address.
    Put(Box<Account>),
    /// Removes the account with this address.
    Remove(String),
}

/// A row of the mail panel.
#[derive(Clone, Debug, PartialEq)]
enum Node {
    Account(usize),
    Folder(usize, String),
    Add,
}

/// One account, its thread and what the tab shows of it.
struct Mailbox {
    worker: Worker,
    folders: Vec<Folder>,
    /// The folder shown (its server name).
    folder: String,
    messages: Vec<Summary>,
    total: u32,
    /// How many of the newest messages are asked for.
    count: u32,
    cursor: ListCursor,
    loading: bool,
    /// The message being fetched, and what then.
    opening: Option<(u32, Then)>,
}

impl Mailbox {
    fn start(account: Account) -> Self {
        Self::open_on(account, "INBOX", true, true)
    }

    /// A thread for `account` on `folder`, asking for its folders and the folder's messages.
    fn open_on(account: Account, folder: &str, folders: bool, list: bool) -> Self {
        let worker = Worker::spawn(account);
        let mut b = Self {
            worker,
            folders: Vec::new(),
            folder: folder.into(),
            messages: Vec::new(),
            total: 0,
            count: PAGE,
            cursor: ListCursor::default(),
            loading: false,
            opening: None,
        };
        if folders {
            b.worker.send(Request::Folders);
        }
        if list {
            b.refresh();
        }
        b
    }

    /// The thread a pane of `part` needs for `account`.
    fn for_part(part: &Part, account: Account) -> Self {
        match part {
            Part::Whole => Self::start(account),
            Part::Panel => Self::open_on(account, "INBOX", true, false),
            Part::Folder { folder, .. } => Self::open_on(account, folder, true, true),
            Part::Message { folder, .. } => Self::open_on(account, folder, false, false),
            Part::Compose { answer, .. } => {
                let folder = answer.as_ref().map_or("INBOX", |(f, _, _)| f.as_str());
                Self::open_on(account, folder, false, false)
            }
        }
    }

    fn refresh(&mut self) {
        self.loading = true;
        self.worker.send(Request::List {
            folder: self.folder.clone(),
            count: self.count,
        });
    }

    fn folder_with(&self, role: Role) -> Option<String> {
        self.folders
            .iter()
            .find(|f| f.role == Some(role))
            .map(|f| f.name.clone())
    }

    fn shown_folder(&self) -> String {
        self.folders
            .iter()
            .find(|f| f.name == self.folder)
            .map_or_else(|| self.folder.clone(), |f| f.shown.clone())
    }

    fn selected(&self) -> Option<&Summary> {
        self.messages.get(self.cursor.selected)
    }
}

/// A message read.
struct Reading {
    account: usize,
    folder: String,
    uid: u32,
    raw: Vec<u8>,
    message: Box<Message>,
    scroll: usize,
    /// Saving an attachment: its number and the path being typed.
    save: Option<(usize, Field)>,
}

/// A message being written.
struct Compose {
    account: usize,
    form: Form,
    sending: bool,
    /// The message answered: In-Reply-To and References.
    in_reply_to: Option<String>,
    references: Vec<String>,
    /// The message read before, to go back to.
    back: Option<Box<Reading>>,
}

/// A browser sign-in under way for a new account.
struct SigningIn {
    form: Form,
    url: String,
    done: Receiver<Result<Tokens, OAuthError>>,
    /// The address the browser ended on, pasted when its redirect did not come back here.
    pasted: Field,
    send_pasted: std::sync::mpsc::Sender<String>,
}

enum View {
    List,
    Folders(ListCursor),
    Read(Box<Reading>),
    Compose(Box<Compose>),
    AddAccount(Box<Form>),
    SigningIn(Box<SigningIn>),
}

/// A question a key answers: y does it.
enum Confirm {
    DeleteMessage { folder: String, uid: u32 },
    RemoveAccount(usize),
    Discard,
}

struct Open {
    vault: Vault,
    boxes: Vec<Mailbox>,
    current: usize,
    view: View,
    confirm: Option<Confirm>,
}

enum State {
    /// No vault file yet: choose a passphrase, then type it again.
    Create {
        first: Field,
        again: Option<Field>,
    },
    Locked(Field),
    /// Deriving the key; with the passphrase typed, kept for the other vault.
    Unlocking(
        Receiver<Result<Vault, VaultError>>,
        Option<Zeroizing<String>>,
    ),
    Open(Box<Open>),
    /// No data dir: nowhere to keep a vault.
    NoPlace,
}

/// The mail panel, or a folder, message or new message of it in a tab.
pub struct MailPane {
    part: Part,
    /// The tab that adds an account opens on its form.
    adding: bool,
    /// Commands for the app (open a folder or a message in a tab), sent with the next key.
    asks: Vec<(String, Vec<String>)>,
    /// [`VAULT_SAVES`] as last read.
    saves_seen: u64,
    /// The panel's rows: the accounts folded (by address), and the selected row.
    folded: std::collections::HashSet<String>,
    tree: ListCursor,
    path: Option<PathBuf>,
    cost: Cost,
    state: State,
    clipboard: Clipboard,
    message: Option<(String, bool)>,
    last_key: Instant,
    /// The passphrase shared with the 2FA tab, and the generation of it last followed.
    keyring: Arc<Keyring>,
    seen: u64,
    /// The 2FA vault: when it exists, its passphrase is this vault's too.
    sibling: Option<PathBuf>,
    open_url: fn(&str) -> bool,
    /// The token endpoints of sign-ins (replaced in tests).
    endpoints: fn(Provider) -> oauth::Endpoints,
}

impl Default for MailPane {
    fn default() -> Self {
        Self::new()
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

/// A file name that is safe to write: no folders, no leading dot.
fn safe_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let clean: String = base
        .chars()
        .map(|c| {
            if c.is_control() || ":*?\"<>|".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let clean = clean.trim_start_matches('.').trim();
    if clean.is_empty() {
        "attachment".into()
    } else {
        clean.to_string()
    }
}

impl MailPane {
    pub fn new() -> Self {
        // The app's tests never open the user's vault (nor ask the system for its passphrase).
        if cfg!(test) {
            return Self::with(None, Cost::MIN, Clipboard::internal_only());
        }
        Self::with(vault_path(), Cost::MODERATE, Clipboard::new())
            .sharing(Keyring::shared(), super::otp::vault_path())
    }

    pub fn with(path: Option<PathBuf>, cost: Cost, clipboard: Clipboard) -> Self {
        let mut pane = Self {
            part: Part::Whole,
            adding: false,
            asks: Vec::new(),
            saves_seen: VAULT_SAVES.load(std::sync::atomic::Ordering::SeqCst),
            folded: Default::default(),
            tree: ListCursor::default(),
            state: State::NoPlace,
            path,
            cost,
            clipboard,
            message: None,
            last_key: Instant::now(),
            keyring: Keyring::new(),
            seen: 0,
            sibling: None,
            open_url: open_in_system_browser,
            endpoints: Provider::endpoints,
        };
        pane.state = pane.start();
        pane
    }

    /// The mail panel of the left column.
    pub fn panel() -> Self {
        let mut pane = Self::new();
        pane.part = Part::Panel;
        pane
    }

    /// A tab, from its saved state or from what the panel asked for: `{"part": "folder",
    /// "account": …, "folder": …}`, `"message"` (with `"uid"`), `"compose"` (with `"answer":
    /// [folder, uid, "reply"]`), or `"add"`, the tab that adds an account. Anything else, and
    /// an older session's mail tab, is the whole pane.
    pub fn from_state(state: &serde_json::Value) -> Self {
        let mut pane = Self::new();
        pane.set_part(state);
        pane
    }

    fn set_part(&mut self, state: &serde_json::Value) {
        let text = |key: &str| state[key].as_str().map(str::to_string);
        let account = text("account").unwrap_or_default();
        let folder = text("folder").unwrap_or_else(|| "INBOX".into());
        let uid = state["uid"].as_u64().and_then(|u| u32::try_from(u).ok());
        self.part = match (state["part"].as_str(), uid) {
            (Some("folder"), _) if !account.is_empty() => Part::Folder { account, folder },
            (Some("message"), Some(uid)) if !account.is_empty() => Part::Message {
                account,
                folder,
                uid,
            },
            (Some("compose"), _) if !account.is_empty() => {
                let answer = &state["answer"];
                let answer = match (
                    answer[0].as_str(),
                    answer[1].as_u64().and_then(|u| u32::try_from(u).ok()),
                    answer[2].as_str().and_then(Then::named),
                ) {
                    (Some(f), Some(u), Some(t)) => Some((f.to_string(), u, t)),
                    _ => None,
                };
                Part::Compose { account, answer }
            }
            (Some("add"), _) => {
                self.adding = true;
                Part::Whole
            }
            _ => Part::Whole,
        };
    }

    /// What [`MailPane::from_state`] reads back.
    fn part_state(&self) -> serde_json::Value {
        use serde_json::json;
        match &self.part {
            Part::Whole | Part::Panel => serde_json::Value::Null,
            Part::Folder { account, folder } => {
                json!({"part": "folder", "account": account, "folder": folder})
            }
            Part::Message {
                account,
                folder,
                uid,
            } => json!({"part": "message", "account": account, "folder": folder, "uid": uid}),
            Part::Compose { account, answer } => json!({
                "part": "compose",
                "account": account,
                "answer": answer.as_ref().map(|(f, u, t)| json!([f, u, t.name()])),
            }),
        }
    }

    fn ask(&mut self, command: &str, args: Vec<String>) {
        self.asks.push((command.to_string(), args));
    }

    /// Shares the passphrase through `keyring` with the vault at `sibling`.
    pub fn sharing(mut self, keyring: Arc<Keyring>, sibling: Option<PathBuf>) -> Self {
        self.keyring = keyring;
        self.sibling = sibling;
        self.state = self.start();
        self
    }

    /// Locked, or a new vault to make when neither vault exists yet.
    fn start(&self) -> State {
        let sibling = self.sibling.as_ref().is_some_and(|p| p.exists());
        match &self.path {
            None => State::NoPlace,
            Some(p) if p.exists() || sibling => State::Locked(Field::secret()),
            Some(_) => State::Create {
                first: Field::secret(),
                again: None,
            },
        }
    }

    fn say(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), false));
    }

    fn warn(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), true));
    }

    fn open_mut(&mut self) -> Option<&mut Open> {
        match &mut self.state {
            State::Open(open) => Some(open),
            _ => None,
        }
    }

    /// Forgets the vault and its key, the 2FA tab's too.
    fn lock(&mut self) {
        self.seen = self.keyring.lock();
        self.lock_here();
    }

    fn lock_here(&mut self) {
        if matches!(self.state, State::Open(_) | State::Unlocking(..)) {
            // Dropping the workers ends their threads (and signs out).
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
                Vault::create_with_key(&path, unlocked.key)
            };
            let _ = tx.send(result);
        });
        self.state = State::Unlocking(rx, None);
    }

    fn unlock(&mut self, passphrase: Zeroizing<String>, create: bool) {
        let Some(path) = self.path.clone() else {
            return;
        };
        let cost = self.cost;
        let sibling = self.sibling.clone();
        let typed = passphrase.clone();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let result = match sibling {
                _ if create => Vault::create(&path, &passphrase, cost),
                _ if path.exists() => Vault::open(&path, &passphrase),
                // Only the 2FA vault so far: this one takes its passphrase.
                Some(sibling) => robotou_otp::vault::key_of(&sibling, &passphrase)
                    .map_err(|e| match e {
                        robotou_otp::VaultError::Ente(e) => VaultError::Seal(e),
                        robotou_otp::VaultError::Io { path, source } => {
                            VaultError::Io { path, source }
                        }
                        other => VaultError::Content(other.to_string()),
                    })
                    .and_then(|key| Vault::create_with_key(&path, key)),
                None => Vault::open(&path, &passphrase),
            };
            let _ = tx.send(result);
        });
        self.state = State::Unlocking(rx, Some(typed));
        self.message = None;
    }

    /// Makes `change` to the vault as it is on disk, read again first: another mail pane may
    /// have saved since this one opened it. A pane of all the accounts then takes them as saved;
    /// a tab of one account changes only its own and never writes its copy over the others.
    fn persist(&mut self, change: Change) {
        let unlocked = self.keyring.get().0;
        let path = self.path.clone();
        let part = self.part.clone();
        let Some(open) = self.open_mut() else { return };
        let apply = |accounts: &mut Vec<Account>| match &change {
            Change::Put(a) => match accounts
                .iter()
                .position(|o| o.address.eq_ignore_ascii_case(&a.address))
            {
                Some(i) => accounts[i] = (**a).clone(),
                None => accounts.push((**a).clone()),
            },
            Change::Remove(address) => {
                accounts.retain(|o| !o.address.eq_ignore_ascii_case(address))
            }
        };
        let fresh = match (unlocked, &path) {
            (Some(u), Some(p)) if p.exists() => Vault::open_unlocked(p, &u).ok(),
            _ => None,
        };
        let result = match fresh {
            Some(mut fresh) => {
                apply(&mut fresh.accounts);
                let saved = fresh.save();
                if saved.is_ok() && part.account().is_none() {
                    follow_accounts(open, fresh, &part);
                } else {
                    apply(&mut open.vault.accounts);
                }
                saved
            }
            None if part.account().is_none() => open.vault.save(),
            None => Ok(()),
        };
        match result {
            Ok(()) => {
                self.saves_seen = VAULT_SAVES.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            }
            Err(e) => self.warn(t!("not saved: {e}", e)),
        }
    }

    /// Reads the vault again when another mail pane saved it, for the accounts added or removed
    /// there (the panel and the whole pane; a tab keeps its one account).
    fn follow_saves(&mut self) -> bool {
        let saves = VAULT_SAVES.load(std::sync::atomic::Ordering::SeqCst);
        if saves == self.saves_seen {
            return false;
        }
        // A message read or written refers to its account by place in the list: the accounts
        // change once it is closed.
        if matches!(&self.state, State::Open(o) if !matches!(o.view, View::List | View::Folders(_)))
        {
            return false;
        }
        self.saves_seen = saves;
        if self.part.account().is_some() {
            return false;
        }
        let unlocked = self.keyring.get().0;
        let (Some(u), Some(path)) = (unlocked, self.path.clone()) else {
            return false;
        };
        let part = self.part.clone();
        let Some(open) = self.open_mut() else {
            return false;
        };
        match Vault::open_unlocked(&path, &u) {
            Ok(fresh) => {
                follow_accounts(open, fresh, &part);
                true
            }
            Err(_) => false,
        }
    }

    /// What a pane does once its vault is open: a tab goes to its folder, message or draft.
    fn after_open(&mut self) {
        let part = self.part.clone();
        let adding = std::mem::take(&mut self.adding);
        let Some(open) = self.open_mut() else { return };
        if let Some(account) = part.account() {
            if open.boxes.is_empty() {
                self.warn(t!("{account} is no longer in the mail vault", account));
                return;
            }
        }
        let fetch = |open: &mut Open, uid: u32, then: Then| {
            let b = &mut open.boxes[0];
            b.opening = Some((uid, then));
            b.worker.send(Request::Read {
                folder: b.folder.clone(),
                uid,
            });
        };
        match part {
            Part::Whole if adding => open.view = View::AddAccount(Box::new(Self::account_form())),
            Part::Message { uid, .. } => {
                fetch(open, uid, Then::Read);
                self.say(t!("opening…"));
            }
            Part::Compose {
                answer: Some((_, uid, then)),
                ..
            } => {
                fetch(open, uid, then);
                self.say(t!("opening…"));
            }
            Part::Compose { answer: None, .. } => self.compose(0, Draft::default(), None),
            _ => {}
        }
    }

    /// Whether a field is being typed: pasted text goes there.
    fn takes_text(&self) -> bool {
        match &self.state {
            State::Locked(_) | State::Create { .. } => true,
            State::Open(open) => match &open.view {
                View::Compose(_) | View::AddAccount(_) | View::SigningIn(_) => true,
                View::Read(r) => r.save.is_some(),
                _ => false,
            },
            _ => false,
        }
    }

    fn paste(&mut self, text: &str) {
        match &mut self.state {
            State::Locked(f) => f.paste(text),
            State::Create { first, again } => again.as_mut().unwrap_or(first).paste(text),
            State::Open(open) => match &mut open.view {
                View::Compose(c) => c.form.paste(text),
                View::AddAccount(form) => form.paste(text),
                View::SigningIn(s) => s.pasted.paste(text),
                View::Read(r) => {
                    if let Some((_, f)) = &mut r.save {
                        f.paste(text);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    // ---- the account form ----

    fn account_form() -> Form {
        let mut form = Form {
            fields: vec![
                FormField::text(ADDRESS, Field::line("")),
                FormField::text(NAME, Field::line("")),
                FormField::choice(SIGN_IN, vec![BY_PASSWORD, MICROSOFT, GOOGLE], 0),
                FormField::text(PASSWORD, Field::secret()),
                FormField::text(CLIENT_ID, Field::line("")),
                FormField::text(CLIENT_SECRET, Field::secret()),
                FormField::text(LOGIN, Field::line("")),
                FormField::text(IMAP_HOST, Field::line("")),
                FormField::text(IMAP_PORT, Field::line("993")),
                FormField::choice(IMAP_SECURITY, vec![TLS, STARTTLS, PLAIN], 0),
                FormField::text(SMTP_HOST, Field::line("")),
                FormField::text(SMTP_PORT, Field::line("465")),
                FormField::choice(SMTP_SECURITY, vec![TLS, STARTTLS, PLAIN], 0),
            ],
            focus: 0,
        };
        Self::form_shows(&mut form);
        form
    }

    /// Shows the fields the chosen sign-in needs.
    fn form_shows(form: &mut Form) {
        let how = form.get(SIGN_IN).to_string();
        for f in &mut form.fields {
            f.hidden = match f.label {
                PASSWORD => how != BY_PASSWORD,
                CLIENT_ID => how == BY_PASSWORD,
                CLIENT_SECRET => how != GOOGLE,
                _ => false,
            };
            if f.label == CLIENT_ID {
                f.note = if how == MICROSOFT {
                    tr("empty: Thunderbird's public ID; or your own app's (see docs/usage.md)")
                } else {
                    tr("your app registration's ID (see docs/usage.md)")
                }
                .to_string();
            }
        }
    }

    /// Fills the servers in from the address, unless they were typed.
    fn fill_from_address(form: &mut Form) {
        let address = form.get(ADDRESS).trim().to_string();
        if !address.contains('@') {
            return;
        }
        if form.get(LOGIN).is_empty() {
            form.set(LOGIN, &address);
        }
        if !form.get(IMAP_HOST).is_empty() {
            return;
        }
        let (imap, smtp, oauth, note) = match account::preset(&address) {
            Some(p) => (p.imap, p.smtp, p.oauth, Some(p.note)),
            None => match account::guess(&address) {
                Some((i, s)) => (i, s, None, None),
                None => return,
            },
        };
        form.set(IMAP_HOST, &imap.host);
        form.set(IMAP_PORT, &imap.port.to_string());
        form.choose(IMAP_SECURITY, security_name(imap.security));
        form.set(SMTP_HOST, &smtp.host);
        form.set(SMTP_PORT, &smtp.port.to_string());
        form.choose(SMTP_SECURITY, security_name(smtp.security));
        if let Some(p) = oauth {
            if form.get(SIGN_IN) == BY_PASSWORD && p == Provider::Microsoft {
                form.choose(SIGN_IN, MICROSOFT);
            }
        }
        if let Some(f) = form.field_mut(SIGN_IN) {
            f.note = note.map(|n| tr(n).to_string()).unwrap_or_default();
        }
        Self::form_shows(form);
    }

    /// The servers of the form, or what is wrong with them.
    fn form_servers(form: &Form) -> Result<(Server, Server), String> {
        let server = |host: &str, port: &str, security: &str, what: &str| {
            let host = form.get(host).trim();
            if host.is_empty() {
                return Err(t!("fill in the {what} server", what));
            }
            let port: u16 = form
                .get(port)
                .trim()
                .parse()
                .map_err(|_| t!("the {what} port is not a number", what))?;
            Ok(Server::new(host, port, security_of(form.get(security))))
        };
        Ok((
            server(IMAP_HOST, IMAP_PORT, IMAP_SECURITY, "IMAP")?,
            server(SMTP_HOST, SMTP_PORT, SMTP_SECURITY, "SMTP")?,
        ))
    }

    fn form_account(form: &Form, auth: Auth) -> Result<Account, String> {
        let address = form.get(ADDRESS).trim().to_string();
        if !address.contains('@') {
            return Err(t!("fill in the address"));
        }
        let (imap, smtp) = Self::form_servers(form)?;
        let login = match form.get(LOGIN).trim() {
            "" => address.clone(),
            login => login.to_string(),
        };
        Ok(Account {
            address,
            display_name: form.get(NAME).trim().to_string(),
            login,
            imap,
            smtp,
            auth,
        })
    }

    fn provider_of(form: &Form) -> Option<Provider> {
        match form.get(SIGN_IN) {
            MICROSOFT => Some(Provider::Microsoft),
            GOOGLE => Some(Provider::Google),
            _ => None,
        }
    }

    /// Ctrl+S on the account form: adds a password account, or starts the browser sign-in.
    fn submit_account(&mut self, form: Box<Form>) {
        let mut form = form;
        Self::fill_from_address(&mut form);
        let back = |pane: &mut Self, form: Box<Form>, problem: String| {
            pane.warn(problem);
            if let Some(open) = pane.open_mut() {
                open.view = View::AddAccount(form);
            }
        };
        let Some(provider) = Self::provider_of(&form) else {
            let password = form.get(PASSWORD).to_string();
            if password.is_empty() {
                return back(self, form, t!("fill in the password"));
            }
            let auth = Auth::Password {
                password: Zeroizing::new(password),
            };
            match Self::form_account(&form, auth) {
                Ok(account) => self.add_account(account),
                Err(problem) => back(self, form, problem),
            }
            return;
        };
        if let Err(problem) = Self::form_account(
            &form,
            Auth::Password {
                password: Zeroizing::new(String::new()),
            },
        ) {
            return back(self, form, problem);
        }
        let id = match (form.get(CLIENT_ID).trim(), provider) {
            ("", Provider::Microsoft) => oauth::THUNDERBIRD_MICROSOFT.to_string(),
            (id, _) => id.to_string(),
        };
        if id.is_empty() {
            return back(
                self,
                form,
                t!(
                    "fill in the client ID of your {provider} app registration",
                    provider = provider.name()
                ),
            );
        }
        let secret = form.get(CLIENT_SECRET).to_string();
        let mut client = oauth::Client::new(provider, &id, Some(&secret));
        client.endpoints.token = (self.endpoints)(provider).token;
        client.endpoints.authorize = (self.endpoints)(provider).authorize;
        let login = match form.get(LOGIN).trim() {
            "" => form.get(ADDRESS).trim().to_string(),
            l => l.to_string(),
        };
        let sign_in = match SignIn::start(client, &login) {
            Ok(s) => s,
            Err(e) => return back(self, form, e.to_string()),
        };
        let url = sign_in.url().to_string();
        let (tx, rx) = channel();
        let (send_pasted, pasted) = channel();
        std::thread::spawn(move || {
            let _ = tx.send(sign_in.finish_or_pasted(SIGN_IN_WAIT, pasted));
        });
        // The ID used is kept with the account, for refreshing its tokens.
        form.set(CLIENT_ID, &id);
        if (self.open_url)(&url) {
            self.say(t!("finish signing in in your browser"));
        } else {
            self.warn(t!(
                "no browser could be opened: open the address below (Tab copies it)"
            ));
        }
        if let Some(open) = self.open_mut() {
            open.view = View::SigningIn(Box::new(SigningIn {
                form: *form,
                url,
                done: rx,
                pasted: Field::line(""),
                send_pasted,
            }));
        }
    }

    fn signed_in(&mut self, form: Form, result: Result<Tokens, OAuthError>) {
        let tokens = match result {
            Ok(t) => t,
            Err(e) => {
                self.warn(e.to_string());
                if let Some(open) = self.open_mut() {
                    open.view = View::AddAccount(Box::new(form));
                }
                return;
            }
        };
        let Some(refresh) = tokens.refresh else {
            self.warn(t!("the provider sent no refresh token; sign in again"));
            if let Some(open) = self.open_mut() {
                open.view = View::AddAccount(Box::new(form));
            }
            return;
        };
        let secret = form.get(CLIENT_SECRET).trim().to_string();
        let auth = Auth::OAuth2 {
            provider: Self::provider_of(&form).unwrap_or(Provider::Microsoft),
            client_id: form.get(CLIENT_ID).trim().to_string(),
            client_secret: (!secret.is_empty()).then(|| Zeroizing::new(secret)),
            refresh_token: refresh,
            access_token: tokens.access,
            expires_at: tokens.expires_at,
        };
        match Self::form_account(&form, auth) {
            Ok(account) => self.add_account(account),
            Err(problem) => self.warn(problem),
        }
    }

    fn add_account(&mut self, account: Account) {
        let Some(open) = self.open_mut() else { return };
        let address = account.address.clone();
        if let Some(i) = open
            .vault
            .accounts
            .iter()
            .position(|a| a.address.eq_ignore_ascii_case(&address))
        {
            // The same address again: its settings are replaced.
            open.vault.accounts[i] = account.clone();
            open.boxes[i] = Mailbox::start(account.clone());
            open.current = i;
        } else {
            open.vault.accounts.push(account.clone());
            open.boxes.push(Mailbox::start(account.clone()));
            open.current = open.boxes.len() - 1;
        }
        open.view = View::List;
        self.persist(Change::Put(Box::new(account)));
        if !matches!(&self.message, Some((_, true))) {
            self.say(t!("added {address}; connecting…", address));
        }
    }

    // ---- the list, reading and writing ----

    fn current(&mut self) -> Option<&mut Mailbox> {
        let open = self.open_mut()?;
        open.boxes.get_mut(open.current)
    }

    /// Fetches the selected message, then reads it or answers it.
    fn open_selected(&mut self, then: Then) {
        let Some(b) = self.current() else { return };
        let Some(uid) = b.selected().map(|m| m.uid) else {
            return;
        };
        b.opening = Some((uid, then));
        b.worker.send(Request::Read {
            folder: b.folder.clone(),
            uid,
        });
        self.say(t!("opening…"));
    }

    fn compose(&mut self, account: usize, draft: Draft, back: Option<Box<Reading>>) {
        let reply = draft.in_reply_to.is_some();
        let mut form = Form {
            fields: vec![
                FormField::text(TO, Field::line(&draft.to)),
                FormField::text(CC, Field::line(&draft.cc)),
                FormField::text(BCC, Field::line(&draft.bcc)),
                FormField::text(SUBJECT, Field::line(&draft.subject)),
                FormField::text(BODY, Field::lines(&draft.body)),
            ],
            focus: 0,
        };
        // A reply starts in the body, above the quote; a forward in To.
        if reply {
            form.focus = 4;
            if let Some(fields::FormField {
                value: fields::Value::Text(f),
                ..
            }) = form.field_mut(BODY)
            {
                f.home();
            }
        }
        if let Some(open) = self.open_mut() {
            open.view = View::Compose(Box::new(Compose {
                account,
                form,
                sending: false,
                in_reply_to: draft.in_reply_to,
                references: draft.references,
                back,
            }));
        }
    }

    fn send(&mut self) {
        let Some(open) = self.open_mut() else { return };
        let View::Compose(c) = &mut open.view else {
            return;
        };
        if c.sending {
            return;
        }
        let draft = Draft {
            to: c.form.get(TO).to_string(),
            cc: c.form.get(CC).to_string(),
            bcc: c.form.get(BCC).to_string(),
            subject: c.form.get(SUBJECT).to_string(),
            body: c.form.get(BODY).to_string(),
            in_reply_to: c.in_reply_to.clone(),
            references: c.references.clone(),
        };
        if let Err(e) = draft.recipients() {
            let e = e.to_string();
            self.warn(t!("not sent: {e}", e));
            return;
        }
        let account = c.account;
        c.sending = true;
        let Some(b) = open.boxes.get(account) else {
            return;
        };
        let sent = b.folder_with(Role::Sent);
        b.worker.send(Request::Send { draft, sent });
        self.say(t!("sending…"));
    }

    fn delete_selected(&mut self, folder: String, uid: u32) {
        let Some(b) = self.current() else { return };
        let trash = b.folder_with(Role::Trash);
        b.worker.send(Request::Delete { folder, uid, trash });
    }

    fn toggle_flag(&mut self, flag: &str) {
        let Some(b) = self.current() else { return };
        let folder = b.folder.clone();
        let Some(m) = b.messages.get_mut(b.cursor.selected) else {
            return;
        };
        let on = match flag {
            "\\Seen" => {
                m.seen = !m.seen;
                m.seen
            }
            _ => {
                m.flagged = !m.flagged;
                m.flagged
            }
        };
        let uid = m.uid;
        b.worker.send(Request::SetFlag {
            folder,
            uid,
            flag: flag.to_string(),
            on,
        });
    }

    fn save_attachment(&mut self, reading: &mut Reading) {
        let Some((n, field)) = reading.save.take() else {
            return;
        };
        let path = expand_home(field.text.trim());
        let Some(bytes) = message::attachment(&reading.raw, n) else {
            self.warn(t!("no attachment {n}", n = n + 1));
            return;
        };
        let path = if path.is_dir() {
            let name = reading
                .message
                .attachments
                .get(n)
                .map_or("attachment".into(), |a| safe_file_name(&a.name));
            path.join(name)
        } else {
            path
        };
        if path.exists() {
            let p = path.display().to_string();
            self.warn(t!("{p} exists; choose another name", p));
            reading.save = Some((n, Field::line(&p)));
            return;
        }
        let p = path.display().to_string();
        match std::fs::write(&path, bytes) {
            Ok(()) => self.say(t!("saved {p}", p)),
            Err(e) => self.warn(t!("not saved: {e}", e)),
        }
    }

    // ---- keys ----

    fn confirm_key(&mut self, confirm: Confirm, key: &KeyEvent) {
        let yes = key.code == KeyCode::Char('y');
        match confirm {
            Confirm::DeleteMessage { folder, uid } if yes => {
                self.delete_selected(folder, uid);
                if let Some(open) = self.open_mut() {
                    if matches!(open.view, View::Read(_)) {
                        open.view = View::List;
                    }
                }
                self.say(t!("deleting…"));
            }
            Confirm::RemoveAccount(i) if yes => {
                let Some(open) = self.open_mut() else { return };
                if i < open.boxes.len() {
                    let gone = open.vault.accounts.remove(i);
                    open.boxes.remove(i);
                    open.current = open.current.min(open.boxes.len().saturating_sub(1));
                    self.persist(Change::Remove(gone.address.clone()));
                    self.say(t!("removed {address}", address = gone.address));
                }
            }
            Confirm::Discard if yes => {
                let Some(open) = self.open_mut() else { return };
                if let View::Compose(c) = std::mem::replace(&mut open.view, View::List) {
                    if let Some(r) = c.back {
                        open.view = View::Read(r);
                    }
                }
                self.say(t!("discarded"));
            }
            _ => self.say(t!("kept")),
        }
    }

    fn list_key(&mut self, key: &KeyEvent) -> Handled {
        // A folder tab opens messages and drafts in tabs of their own.
        let tab = matches!(self.part, Part::Folder { .. });
        let Some(open) = self.open_mut() else {
            return Handled::No;
        };
        if open.boxes.is_empty() {
            return match key.code {
                KeyCode::Char('A') | KeyCode::Char('a') | KeyCode::Enter => {
                    open.view = View::AddAccount(Box::new(Self::account_form()));
                    Handled::Yes
                }
                KeyCode::Char('L') => {
                    self.lock_on_purpose();
                    Handled::Yes
                }
                _ => Handled::No,
            };
        }
        let current = open.current;
        let count = open.boxes[current].messages.len();
        if open.boxes[current].cursor.handle_key(key, count) {
            return Handled::Yes;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Handled::No;
        }
        let address = open
            .vault
            .accounts
            .get(current)
            .map(|a| a.address.clone())
            .unwrap_or_default();
        let b = &open.boxes[current];
        let target = b
            .selected()
            .map(|m| vec![address.clone(), b.folder.clone(), m.uid.to_string()]);
        let answer = |then: Then| {
            target.clone().map(|mut args| {
                args.push(then.name().to_string());
                args
            })
        };
        match key.code {
            KeyCode::Enter if tab => {
                if let Some(args) = target.clone() {
                    self.ask("mail.open_message", args);
                }
            }
            KeyCode::Char(c @ ('r' | 'R' | 'f')) if tab => {
                let then = match c {
                    'r' => Then::Reply,
                    'R' => Then::ReplyAll,
                    _ => Then::Forward,
                };
                if let Some(args) = answer(then) {
                    self.ask("mail.compose", args);
                }
            }
            KeyCode::Char('c') if tab => self.ask("mail.compose", vec![address]),
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Char('A' | 'X') if tab => {
                return Handled::No
            }
            KeyCode::Enter => self.open_selected(Then::Read),
            KeyCode::Char('r') => self.open_selected(Then::Reply),
            KeyCode::Char('R') => self.open_selected(Then::ReplyAll),
            KeyCode::Char('f') => self.open_selected(Then::Forward),
            KeyCode::Char('c') => self.compose(current, Draft::default(), None),
            KeyCode::Char('d') => {
                let b = &open.boxes[current];
                if let Some(m) = b.selected() {
                    open.confirm = Some(Confirm::DeleteMessage {
                        folder: b.folder.clone(),
                        uid: m.uid,
                    });
                }
            }
            KeyCode::Char('u') => self.toggle_flag("\\Seen"),
            KeyCode::Char('s') => self.toggle_flag("\\Flagged"),
            KeyCode::Char('g') => {
                let b = &mut open.boxes[current];
                b.worker.send(Request::Folders);
                b.refresh();
            }
            KeyCode::Char('M') => {
                let b = &mut open.boxes[current];
                if b.count < b.total {
                    b.count += PAGE;
                    b.refresh();
                } else {
                    self.say(t!("all messages are shown"));
                }
            }
            KeyCode::Char('F') => {
                let b = &open.boxes[current];
                let cursor = ListCursor {
                    selected: b
                        .folders
                        .iter()
                        .position(|f| f.name == b.folder)
                        .unwrap_or(0),
                    ..ListCursor::default()
                };
                open.view = View::Folders(cursor);
            }
            KeyCode::Tab => {
                open.current = (current + 1) % open.boxes.len();
            }
            KeyCode::BackTab => {
                open.current = (current + open.boxes.len() - 1) % open.boxes.len();
            }
            KeyCode::Char('A') => open.view = View::AddAccount(Box::new(Self::account_form())),
            KeyCode::Char('X') => open.confirm = Some(Confirm::RemoveAccount(current)),
            KeyCode::Char('L') => self.lock_on_purpose(),
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn read_key(&mut self, mut reading: Box<Reading>, key: &KeyEvent) -> Handled {
        if reading.save.is_some() {
            match key.code {
                KeyCode::Enter => self.save_attachment(&mut reading),
                KeyCode::Esc => reading.save = None,
                _ => {
                    if let Some((_, f)) = &mut reading.save {
                        f.key(key);
                    }
                }
            }
            if let Some(open) = self.open_mut() {
                open.view = View::Read(reading);
            }
            return Handled::Yes;
        }
        let me = self
            .open_mut()
            .and_then(|o| o.vault.accounts.get(reading.account))
            .map(|a| a.address.clone())
            .unwrap_or_default();
        let account = reading.account;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            // A message tab has nothing to go back to.
            KeyCode::Esc if matches!(self.part, Part::Message { .. }) => {
                if let Some(open) = self.open_mut() {
                    open.view = View::Read(reading);
                }
                return Handled::No;
            }
            KeyCode::Esc => {
                if let Some(open) = self.open_mut() {
                    open.view = View::List;
                }
                return Handled::Yes;
            }
            KeyCode::Up => reading.scroll = reading.scroll.saturating_sub(1),
            KeyCode::Down => reading.scroll += 1,
            KeyCode::PageUp => reading.scroll = reading.scroll.saturating_sub(20),
            KeyCode::PageDown | KeyCode::Char(' ') => reading.scroll += 20,
            KeyCode::Home => reading.scroll = 0,
            KeyCode::Char('r') if !ctrl => {
                let draft = Draft::reply(&reading.message, &me, false);
                self.compose(account, draft, Some(reading));
                return Handled::Yes;
            }
            KeyCode::Char('R') => {
                let draft = Draft::reply(&reading.message, &me, true);
                self.compose(account, draft, Some(reading));
                return Handled::Yes;
            }
            KeyCode::Char('f') => {
                let draft = Draft::forward(&reading.message);
                self.compose(account, draft, Some(reading));
                return Handled::Yes;
            }
            KeyCode::Char('d') => {
                if let Some(open) = self.open_mut() {
                    open.confirm = Some(Confirm::DeleteMessage {
                        folder: reading.folder.clone(),
                        uid: reading.uid,
                    });
                }
            }
            KeyCode::Char('S') => {
                if reading.message.attachments.is_empty() {
                    self.warn(t!("this message has no attachments"));
                } else {
                    let dir = std::env::var_os("HOME")
                        .map(|h| PathBuf::from(h).join("Downloads"))
                        .filter(|d| d.is_dir())
                        .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
                        .unwrap_or_default();
                    let name = safe_file_name(&reading.message.attachments[0].name);
                    reading.save = Some((0, Field::line(&dir.join(name).display().to_string())));
                }
            }
            KeyCode::Char(c @ '1'..='9') if reading.save.is_none() => {
                let n = c as usize - '1' as usize;
                match reading.message.attachments.get(n) {
                    Some(a) => {
                        let dir = std::env::var_os("HOME")
                            .map(|h| PathBuf::from(h).join("Downloads"))
                            .filter(|d| d.is_dir())
                            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
                            .unwrap_or_default();
                        let path = dir.join(safe_file_name(&a.name));
                        reading.save = Some((n, Field::line(&path.display().to_string())));
                    }
                    None => self.warn(t!("no attachment {n}", n = n + 1)),
                }
            }
            _ => {
                if let Some(open) = self.open_mut() {
                    open.view = View::Read(reading);
                }
                return Handled::No;
            }
        }
        if let Some(open) = self.open_mut() {
            if matches!(open.view, View::List) {
                open.view = View::Read(reading);
            }
        }
        Handled::Yes
    }

    fn open_key(&mut self, key: &KeyEvent) -> Handled {
        let panel = self.part == Part::Panel;
        let Some(open) = self.open_mut() else {
            return Handled::No;
        };
        if let Some(confirm) = open.confirm.take() {
            self.confirm_key(confirm, key);
            return Handled::Yes;
        }
        if panel && matches!(open.view, View::List) {
            return self.panel_key(key);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let submit = ctrl && matches!(key.code, KeyCode::Char('s') | KeyCode::Enter);
        match std::mem::replace(&mut open.view, View::List) {
            View::List => self.list_key(key),
            View::Folders(mut cursor) => {
                let current = open.current;
                let Some(b) = open.boxes.get_mut(current) else {
                    return Handled::Yes;
                };
                if cursor.handle_key(key, b.folders.len()) && key.code != KeyCode::Enter {
                    open.view = View::Folders(cursor);
                    return Handled::Yes;
                }
                match key.code {
                    KeyCode::Enter => {
                        if let Some(f) = b.folders.get(cursor.selected) {
                            b.folder = f.name.clone();
                            b.messages.clear();
                            b.count = PAGE;
                            b.cursor = ListCursor::default();
                            b.refresh();
                        }
                    }
                    KeyCode::Esc => {}
                    _ => open.view = View::Folders(cursor),
                }
                Handled::Yes
            }
            View::Read(reading) => self.read_key(reading, key),
            View::Compose(mut c) => {
                if submit {
                    open.view = View::Compose(c);
                    self.send();
                } else if key.code == KeyCode::Esc && c.sending {
                    // Stay until the server answers: a failed message is kept to try again.
                    open.view = View::Compose(c);
                } else if key.code == KeyCode::Esc {
                    let empty = c.form.get(BODY).trim().is_empty();
                    open.view = View::Compose(c);
                    if empty {
                        open.confirm = None;
                        if let View::Compose(c) = std::mem::replace(&mut open.view, View::List) {
                            if let Some(r) = c.back {
                                open.view = View::Read(r);
                            }
                        }
                    } else {
                        open.confirm = Some(Confirm::Discard);
                    }
                } else {
                    if !c.sending {
                        c.form.key(key);
                    }
                    open.view = View::Compose(c);
                }
                Handled::Yes
            }
            View::AddAccount(mut form) => {
                if submit {
                    self.submit_account(form);
                    return Handled::Yes;
                }
                if key.code == KeyCode::Esc {
                    return Handled::Yes;
                }
                let was = form.focused_label();
                let taken = form.key(key);
                if was == ADDRESS && form.focused_label() != ADDRESS {
                    Self::fill_from_address(&mut form);
                }
                if form.focused_label() == SIGN_IN || was == SIGN_IN {
                    Self::form_shows(&mut form);
                }
                if !taken && key.code == KeyCode::Enter {
                    // Enter moves on; on the last field it adds the account.
                    let last = form.fields.iter().rposition(|f| !f.hidden).unwrap_or(0);
                    if form.focus >= last {
                        self.submit_account(form);
                        return Handled::Yes;
                    }
                    form.key(&KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
                    if was == ADDRESS {
                        Self::fill_from_address(&mut form);
                    }
                }
                open.view = View::AddAccount(form);
                Handled::Yes
            }
            View::SigningIn(mut s) => {
                match key.code {
                    KeyCode::Esc => {
                        // The waiting thread ends on its own when the time is up.
                        open.view = View::AddAccount(Box::new(s.form));
                        self.say(t!("sign-in cancelled"));
                    }
                    KeyCode::Tab => {
                        let url = s.url.clone();
                        open.view = View::SigningIn(s);
                        self.clipboard.set(&url);
                        self.say(t!("copied the sign-in address"));
                    }
                    KeyCode::Enter if !s.pasted.text.trim().is_empty() => {
                        let _ = s.send_pasted.send(s.pasted.text.to_string());
                        s.pasted.set("");
                        open.view = View::SigningIn(s);
                        self.say(t!("signing in with the pasted address…"));
                    }
                    _ => {
                        s.pasted.key(key);
                        open.view = View::SigningIn(s);
                    }
                }
                Handled::Yes
            }
        }
    }

    // ---- the panel ----

    /// The panel's rows: each account, its folders unless folded, and the row that adds one.
    fn panel_nodes(&self) -> Vec<Node> {
        let State::Open(open) = &self.state else {
            return Vec::new();
        };
        let mut nodes = Vec::new();
        for (i, a) in open.vault.accounts.iter().enumerate() {
            nodes.push(Node::Account(i));
            if !self.folded.contains(&a.address) {
                if let Some(b) = open.boxes.get(i) {
                    nodes.extend(b.folders.iter().map(|f| Node::Folder(i, f.name.clone())));
                }
            }
        }
        nodes.push(Node::Add);
        nodes
    }

    fn panel_key(&mut self, key: &KeyEvent) -> Handled {
        let nodes = self.panel_nodes();
        self.tree.clamp(nodes.len());
        if self.tree.handle_key(key, nodes.len()) {
            return Handled::Yes;
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Handled::No;
        }
        let node = nodes.get(self.tree.selected).cloned();
        let Some(open) = self.open_mut() else {
            return Handled::No;
        };
        let account_of = |node: &Option<Node>| match node {
            Some(Node::Account(i) | Node::Folder(i, _)) => Some(*i),
            _ => None,
        };
        let address = account_of(&node)
            .and_then(|i| open.vault.accounts.get(i))
            .map(|a| a.address.clone());
        match (key.code, &node) {
            (KeyCode::Enter, Some(Node::Folder(_, folder))) => {
                let args = vec![address.unwrap_or_default(), folder.clone()];
                self.ask("mail.open_folder", args);
            }
            (KeyCode::Enter, Some(Node::Add)) | (KeyCode::Char('A'), _) => {
                self.ask("mail.add_account", Vec::new());
            }
            (KeyCode::Enter, Some(Node::Account(_))) => {
                let address = address.unwrap_or_default();
                if !self.folded.remove(&address) {
                    self.folded.insert(address);
                }
            }
            (KeyCode::Right, Some(Node::Account(_))) => {
                self.folded.remove(&address.unwrap_or_default());
            }
            (KeyCode::Left, Some(Node::Account(_))) => {
                self.folded.insert(address.unwrap_or_default());
            }
            // From a folder, left goes to its account.
            (KeyCode::Left, Some(Node::Folder(i, _))) => {
                let i = *i;
                if let Some(at) = nodes.iter().position(|n| *n == Node::Account(i)) {
                    self.tree.selected = at;
                }
            }
            (KeyCode::Char('c'), _) => match address {
                Some(address) => self.ask("mail.compose", vec![address]),
                None => self.warn(t!("choose an account first")),
            },
            (KeyCode::Char('X'), Some(Node::Account(i) | Node::Folder(i, _))) => {
                open.confirm = Some(Confirm::RemoveAccount(*i));
            }
            (KeyCode::Char('g'), _) => {
                for b in &mut open.boxes {
                    b.worker.send(Request::Folders);
                }
            }
            (KeyCode::Char('L'), _) => self.lock_on_purpose(),
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn panel_lines(&self, open: &Open, lines: &mut Vec<Line<'static>>) -> Option<usize> {
        let dim = Style::default().fg(Color::DarkGray);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let nodes = self.panel_nodes();
        let first = lines.len();
        for node in &nodes {
            lines.push(match node {
                Node::Account(i) => {
                    let address = open.vault.accounts[*i].address.clone();
                    let mark = if self.folded.contains(&address) {
                        "▸ "
                    } else {
                        "▾ "
                    };
                    let mut spans = vec![Span::raw(mark), Span::styled(address, bold)];
                    if open.boxes.get(*i).is_some_and(|b| b.folders.is_empty()) {
                        spans.push(Span::styled(format!(" {}", tr("loading…")), dim));
                    }
                    Line::from(spans)
                }
                Node::Folder(i, name) => {
                    let shown = open.boxes[*i]
                        .folders
                        .iter()
                        .find(|f| &f.name == name)
                        .map_or_else(|| name.clone(), |f| f.shown.clone());
                    Line::raw(format!("    {shown}"))
                }
                Node::Add => Line::styled(format!("+ {}", tr("add account")), dim),
            });
        }
        Some(first + self.tree.selected.min(nodes.len().saturating_sub(1)))
    }

    // ---- replies from the accounts' threads ----

    fn take_reply(&mut self, index: usize, reply: Reply) {
        let Some(open) = self.open_mut() else { return };
        let Some(b) = open.boxes.get_mut(index) else {
            return;
        };
        match reply {
            Reply::Folders(folders) => {
                if !folders.iter().any(|f| f.name == b.folder) {
                    if let Some(first) = folders.first() {
                        b.folder = first.name.clone();
                        b.refresh();
                    }
                }
                b.folders = folders;
            }
            Reply::List {
                folder,
                messages,
                total,
            } => {
                if folder == b.folder {
                    b.messages = messages;
                    b.total = total;
                    b.loading = false;
                    b.cursor.clamp(b.messages.len());
                }
            }
            Reply::Read {
                folder,
                uid,
                raw,
                message,
            } => {
                if let Some(m) = b.messages.iter_mut().find(|m| m.uid == uid) {
                    m.seen = true;
                }
                let Some((want, then)) = b.opening else {
                    return;
                };
                if want != uid {
                    return;
                }
                b.opening = None;
                // Only from the list: a message that comes late does not take over another view.
                if !matches!(open.view, View::List) {
                    return;
                }
                let me = open
                    .vault
                    .accounts
                    .get(index)
                    .map(|a| a.address.clone())
                    .unwrap_or_default();
                let reading = Box::new(Reading {
                    account: index,
                    folder,
                    uid,
                    raw,
                    message,
                    scroll: 0,
                    save: None,
                });
                self.message = None;
                match then {
                    Then::Read => {
                        if let Some(open) = self.open_mut() {
                            if matches!(open.view, View::List) {
                                open.view = View::Read(reading);
                            }
                        }
                    }
                    Then::Reply | Then::ReplyAll => {
                        let draft = Draft::reply(&reading.message, &me, then == Then::ReplyAll);
                        self.compose(index, draft, None);
                    }
                    Then::Forward => {
                        let draft = Draft::forward(&reading.message);
                        self.compose(index, draft, None);
                    }
                }
            }
            Reply::Done(Request::Delete { uid, trash, folder }) => {
                b.messages.retain(|m| m.uid != uid);
                b.total = b.total.saturating_sub(1);
                b.cursor.clamp(b.messages.len());
                let moved = trash.is_some_and(|t| t != folder);
                self.say(if moved {
                    t!("moved to the trash")
                } else {
                    t!("deleted")
                });
            }
            Reply::Done(_) => {}
            Reply::Sent { not_kept } => {
                if matches!(open.view, View::Compose(_)) {
                    if let View::Compose(c) = std::mem::replace(&mut open.view, View::List) {
                        if let Some(r) = c.back {
                            open.view = View::Read(r);
                        }
                    }
                }
                match not_kept {
                    None => self.say(t!("sent")),
                    Some(e) => self.warn(t!("sent, but no copy was kept in Sent: {e}", e)),
                }
            }
            Reply::Account(account) => {
                if let Some(slot) = open.vault.accounts.get_mut(index) {
                    *slot = (*account).clone();
                    self.persist(Change::Put(account));
                }
            }
            Reply::Failed { request, error } => {
                b.loading = false;
                if matches!(request, Request::Read { .. }) {
                    b.opening = None;
                }
                if let Request::Send { .. } = request {
                    if let View::Compose(c) = &mut open.view {
                        c.sending = false;
                    }
                    self.warn(t!("not sent: {e}", e = error));
                    return;
                }
                let e = error.to_string();
                if matches!(error, MailError::SignIn(_)) {
                    self.warn(t!("{e} (A adds the account again with a new password)", e));
                } else {
                    self.warn(e);
                }
            }
        }
    }

    // ---- drawing ----

    fn lines(&self, width: u16) -> (Vec<Line<'static>>, Option<usize>) {
        let dim = Style::default().fg(Color::DarkGray);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let mut lines = Vec::new();
        let mut selected = None;
        let ask = |lines: &mut Vec<Line<'static>>, q: &str, f: &Field| {
            let mut spans = vec![Span::styled(format!("{q} "), bold)];
            spans.extend(f.draw(true).remove(0).spans);
            lines.push(Line::from(spans));
        };
        match &self.state {
            State::NoPlace => lines.push(Line::raw(tr(
                "No data folder (set HOME or ROBOTOU_HOME), so there is nowhere to keep accounts.",
            ))),
            State::Create { first, again } => {
                lines.push(Line::styled(tr("New mail vault"), bold));
                lines.push(Line::styled(
                    tr("Accounts and their passwords or tokens are kept encrypted with this passphrase. It cannot be recovered."),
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
            State::Locked(f) => {
                lines.push(Line::styled(tr("Mail — locked"), bold));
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
                    ask(&mut lines, tr("Passphrase:"), f);
                }
            }
            State::Unlocking(..) => lines.push(Line::styled(tr("Unlocking…"), bold)),
            State::Open(open) => selected = self.open_lines(open, width, &mut lines),
        }
        if let Some((text, problem)) = &self.message {
            let color = if *problem { Color::Red } else { Color::Green };
            lines.insert(0, Line::styled(text.clone(), Style::default().fg(color)));
            selected = selected.map(|l| l + 1);
        }
        (lines, selected)
    }

    fn open_lines(&self, open: &Open, width: u16, lines: &mut Vec<Line<'static>>) -> Option<usize> {
        let dim = Style::default().fg(Color::DarkGray);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let warn = Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD);
        if let Some(confirm) = &open.confirm {
            let q = match confirm {
                Confirm::DeleteMessage { .. } => {
                    tr("Delete this message? y deletes it, other keys keep it")
                }
                Confirm::RemoveAccount(_) => {
                    tr("Remove this account and its password from the vault? y removes it")
                }
                Confirm::Discard => tr("Discard this message? y discards it"),
            };
            lines.push(Line::styled(q.to_string(), warn));
        }
        let b = open.boxes.get(open.current);
        match &open.view {
            View::AddAccount(form) => {
                lines.push(Line::styled(tr("Add a mail account"), bold));
                lines.push(Line::styled(
                    tr("Known providers fill the servers in from the address. Ctrl+S adds it."),
                    dim,
                ));
                lines.push(Line::raw(""));
                lines.extend(form.draw());
                None
            }
            View::SigningIn(s) => {
                lines.push(Line::styled(
                    t!(
                        "Signing in with {provider}…",
                        provider = s.form.get(SIGN_IN)
                    ),
                    bold,
                ));
                lines.push(Line::styled(
                    tr("Finish in the browser. If it did not open, open this address (Tab copies it):"),
                    dim,
                ));
                lines.push(Line::raw(s.url.clone()));
                lines.push(Line::raw(""));
                lines.push(Line::styled(
                    tr("If the browser ends on a page that does not load (robotou over SSH, say), paste that page's address here and press Enter:"),
                    dim,
                ));
                lines.extend(s.pasted.draw(true));
                None
            }
            View::Compose(c) => {
                let from = open
                    .vault
                    .accounts
                    .get(c.account)
                    .map(|a| a.address.clone())
                    .unwrap_or_default();
                let title = if c.sending {
                    t!("Sending from {from}…", from)
                } else {
                    t!("New message from {from}", from)
                };
                lines.push(Line::styled(title, bold));
                lines.extend(c.form.draw());
                None
            }
            View::Read(r) => {
                let m = &r.message;
                let head = |label: &str, value: String| {
                    Line::from(vec![
                        Span::styled(format!("{} ", pad(tr(label), 8)), dim),
                        Span::raw(value),
                    ])
                };
                let list = |l: &[message::Mailbox]| {
                    l.iter().map(|m| m.shown()).collect::<Vec<_>>().join(", ")
                };
                lines.push(Line::styled(m.subject.clone(), bold));
                lines.push(head("From", list(&m.from)));
                lines.push(head("To", list(&m.to)));
                if !m.cc.is_empty() {
                    lines.push(head("Cc", list(&m.cc)));
                }
                lines.push(head("Date", m.date.clone()));
                for (i, a) in m.attachments.iter().enumerate() {
                    lines.push(Line::styled(
                        format!(
                            "  [{}] {} ({}, {})",
                            i + 1,
                            a.name,
                            a.mime,
                            size_text(a.size)
                        ),
                        Style::default().fg(Color::Cyan),
                    ));
                }
                if let Some((n, f)) = &r.save {
                    let mut spans = vec![Span::styled(
                        format!("{} ", t!("Save attachment {n} to:", n = n + 1)),
                        bold,
                    )];
                    spans.extend(f.draw(true).remove(0).spans);
                    lines.push(Line::from(spans));
                }
                lines.push(Line::raw(""));
                lines.extend(
                    m.text
                        .lines()
                        .skip(r.scroll)
                        .map(|l| Line::raw(l.to_string())),
                );
                None
            }
            View::Folders(cursor) => {
                let b = b?;
                lines.push(Line::styled(tr("Folders (Enter opens one)"), bold));
                let first = lines.len();
                for f in &b.folders {
                    let mark = if f.name == b.folder { "▸ " } else { "  " };
                    lines.push(Line::raw(format!("{mark}{}", f.shown)));
                }
                (!b.folders.is_empty()).then_some(first + cursor.selected)
            }
            View::List if self.part == Part::Panel => self.panel_lines(open, lines),
            // A message or draft tab once its message is gone or sent.
            View::List if matches!(self.part, Part::Message { .. } | Part::Compose { .. }) => {
                if b.is_some_and(|b| b.opening.is_none()) {
                    lines.push(Line::styled(
                        tr("Nothing open here: Ctrl+F4 closes the tab."),
                        dim,
                    ));
                }
                None
            }
            View::List => {
                let Some(b) = b else {
                    lines.push(Line::styled(tr("No accounts yet: A adds one."), dim));
                    return None;
                };
                let me = open
                    .vault
                    .accounts
                    .get(open.current)
                    .map(|a| a.address.clone())
                    .unwrap_or_default();
                let mut head = vec![
                    Span::styled(me, bold),
                    Span::styled(" ▸ ", dim),
                    Span::styled(b.shown_folder(), bold),
                    Span::styled(
                        format!(
                            "  {}",
                            if b.loading {
                                tr("loading…").to_string()
                            } else {
                                t!(
                                    "{shown} of {total}",
                                    shown = b.messages.len(),
                                    total = b.total
                                )
                            }
                        ),
                        dim,
                    ),
                ];
                if open.boxes.len() > 1 {
                    head.push(Span::styled(
                        format!(
                            "  {}",
                            t!(
                                "account {n} of {count}",
                                n = open.current + 1,
                                count = open.boxes.len()
                            )
                        ),
                        dim,
                    ));
                }
                lines.push(Line::from(head));
                if b.messages.is_empty() && !b.loading {
                    lines.push(Line::styled(tr("No messages here."), dim));
                }
                let now = oauth::now() as i64;
                let first = lines.len();
                for m in &b.messages {
                    lines.push(summary_line(
                        m,
                        now,
                        width,
                        b.opening.map(|o| o.0) == Some(m.uid),
                    ));
                }
                (!b.messages.is_empty()).then_some(first + b.cursor.selected)
            }
        }
    }

    #[cfg(test)]
    fn settle(&mut self) {
        for _ in 0..500 {
            self.tick();
            if !matches!(self.state, State::Unlocking(..)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the mail pane did not settle");
    }
}

/// Takes the accounts of `fresh` (the vault as saved), keeping the threads of those already
/// shown and starting threads for new ones.
fn follow_accounts(open: &mut Open, fresh: Vault, part: &Part) {
    let shown = open
        .vault
        .accounts
        .get(open.current)
        .map(|a| a.address.clone());
    let mut old: Vec<(Account, Mailbox)> = open
        .vault
        .accounts
        .drain(..)
        .zip(open.boxes.drain(..))
        .collect();
    for a in &fresh.accounts {
        let b = match old
            .iter()
            .position(|(o, _)| o.address.eq_ignore_ascii_case(&a.address))
        {
            Some(i) => old.remove(i).1,
            None => Mailbox::for_part(part, a.clone()),
        };
        open.boxes.push(b);
    }
    open.current = shown
        .and_then(|s| {
            fresh
                .accounts
                .iter()
                .position(|a| a.address.eq_ignore_ascii_case(&s))
        })
        .unwrap_or(open.current)
        .min(open.boxes.len().saturating_sub(1));
    open.vault = fresh;
}

fn size_text(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{} KB", bytes / 1024)
    } else {
        t!("{bytes} bytes", bytes)
    }
}

/// `text` cut to `width` cells, with … when cut.
fn fit(text: &str, width: usize) -> String {
    if text.width() <= width {
        return pad(text, width);
    }
    let mut out = String::new();
    for c in text.chars() {
        if out.width() + unicode_width::UnicodeWidthChar::width(c).unwrap_or(0) + 1 > width {
            break;
        }
        out.push(c);
    }
    out.push('…');
    pad(&out, width)
}

/// One message in the list: unread dot, star, date, sender, subject.
fn summary_line(m: &Summary, now: i64, width: u16, opening: bool) -> Line<'static> {
    let style = if m.seen {
        Style::default()
    } else {
        Style::default().add_modifier(Modifier::BOLD)
    };
    let dim = Style::default().fg(Color::DarkGray);
    let mark = match (m.seen, opening) {
        (_, true) => Span::styled("… ", dim),
        (false, _) => Span::styled("● ", Style::default().fg(Color::Cyan)),
        (true, _) => Span::raw("  "),
    };
    let star = if m.flagged {
        Span::styled("★ ", Style::default().fg(Color::Yellow))
    } else {
        Span::raw("  ")
    };
    let date = message::short_date(m.date, now);
    let from_width = 22usize;
    let used = 4 + 12 + from_width + 2;
    let subject_width = (width as usize).saturating_sub(used).max(10);
    Line::from(vec![
        mark,
        star,
        Span::styled(format!("{} ", pad(&date, 11)), dim),
        Span::styled(fit(&m.from, from_width), style),
        Span::raw("  "),
        Span::styled(fit(&m.subject, subject_width), style),
    ])
}

impl Pane for MailPane {
    fn toolbar(&self) -> Vec<robotou_core::Tool> {
        use robotou_core::Tool;
        if self.part != Part::Panel {
            return Vec::new();
        }
        let open = matches!(self.state, State::Open(_));
        vec![
            Tool::new(
                "✎",
                "mail.write",
                "Write a message from the selected account",
            )
            .enabled(open),
            Tool::new("⟳", "mail.refresh", "Read the folders again").enabled(open),
        ]
    }

    fn kind(&self) -> PaneKind {
        if self.part == Part::Panel {
            PaneKind::MailPanel
        } else {
            PaneKind::Mail
        }
    }

    /// A message being written, under the rule by which Esc asks.
    fn unsaved_files(&self) -> Vec<String> {
        match &self.state {
            State::Open(open) => match &open.view {
                View::Compose(c) if c.sending || !c.form.get(BODY).trim().is_empty() => {
                    vec![t!("new message")]
                }
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    fn save_state(&self) -> serde_json::Value {
        let mut state = self.part_state();
        // A folder tab may have moved to another folder (F).
        if let (Part::Folder { .. }, State::Open(open)) = (&self.part, &self.state) {
            if let Some(b) = open.boxes.first() {
                state["folder"] = b.folder.clone().into();
            }
        }
        state
    }

    fn title(&self) -> String {
        let open = match &self.state {
            State::Open(open) => Some(open),
            _ => None,
        };
        match &self.part {
            Part::Panel => return "mail".into(),
            Part::Folder { account, .. } => {
                let Some(b) = open.and_then(|o| o.boxes.first()) else {
                    return t!("{account} (locked)", account);
                };
                let unread = b.messages.iter().filter(|m| !m.seen).count();
                let name = format!("{account}: {}", b.shown_folder());
                return if unread > 0 {
                    format!("{name} ({unread})")
                } else {
                    name
                };
            }
            Part::Message { .. } => {
                return match open.map(|o| &o.view) {
                    Some(View::Read(r)) if !r.message.subject.is_empty() => {
                        fit(&r.message.subject, 40).trim_end().to_string()
                    }
                    _ => t!("message"),
                };
            }
            Part::Compose { .. } => return t!("new message"),
            Part::Whole => {}
        }
        match &self.state {
            State::Open(open) => {
                let unread: usize = open
                    .boxes
                    .iter()
                    .map(|b| b.messages.iter().filter(|m| !m.seen).count())
                    .sum();
                if unread > 0 {
                    t!("Mail ({n} unread)", n = unread)
                } else {
                    t!("Mail")
                }
            }
            _ => t!("Mail (locked)"),
        }
    }

    fn render(&mut self, area: Rect, buf: &mut Buffer, _focused: bool) {
        // Shown locked: open with the remembered passphrase, if there is one.
        if matches!(self.state, State::Locked(_)) {
            self.keyring.recall(self.vaults());
        }
        let (lines, selected) = self.lines(area.width);
        let panel = self.part == Part::Panel;
        let cursor = match &mut self.state {
            State::Open(open) => {
                let current = open.current;
                match &mut open.view {
                    View::Folders(c) => Some(c),
                    View::List if panel => Some(&mut self.tree),
                    View::List => open.boxes.get_mut(current).map(|b| &mut b.cursor),
                    _ => None,
                }
            }
            _ => None,
        };
        match (selected, cursor) {
            (Some(row), Some(cursor)) => render_rows(area, buf, lines, row, cursor),
            // The panel is narrow: its passphrase and other texts wrap.
            _ if panel => Paragraph::new(lines)
                .wrap(ratatui::widgets::Wrap { trim: false })
                .render(area, buf),
            _ => Paragraph::new(lines).render(area, buf),
        }
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        let handled = self.take_key(key);
        for (command, args) in self.asks.drain(..) {
            ctx.run(command, args);
        }
        handled
    }

    /// The folder and message lists take clicks and the wheel (a double click opens, as Enter
    /// does); the wheel scrolls a message being read. Forms and questions take keys only.
    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        // Each folder or message is one row whatever the width.
        let (_, selected_line) = self.lines(80);
        if self.part == Part::Panel {
            let listing = matches!(&self.state, State::Open(o) if o.confirm.is_none() && matches!(o.view, View::List));
            let Some(line) = selected_line.filter(|_| listing) else {
                return Handled::No;
            };
            let count = self.panel_nodes().len();
            let rows = rows_from(line - self.tree.selected, count);
            return match self.tree.mouse(&ev, ctx.double_click(), &rows) {
                Some(ListMouse::Activate) => self.handle_key(enter(), ctx),
                Some(ListMouse::Moved) => {
                    self.keyring.touch();
                    Handled::Yes
                }
                None => Handled::No,
            };
        }
        self.list_mouse(ev, selected_line, ctx)
    }

    fn tick(&mut self) -> bool {
        self.tick_mail()
    }

    fn wants_esc(&self) -> bool {
        match &self.state {
            State::Open(open) if open.confirm.is_some() => true,
            State::Open(open) => match &open.view {
                View::List => false,
                // A message tab has nothing to go back to: Esc is the app's.
                View::Read(r) => r.save.is_some() || !matches!(self.part, Part::Message { .. }),
                _ => true,
            },
            State::Create { again, .. } => again.is_some(),
            _ => false,
        }
    }

    fn hints(&self) -> Vec<(String, String)> {
        self.mail_hints()
    }

    fn status(&self) -> Option<String> {
        match &self.state {
            State::Open(open) => Some(t!("{n} accounts", n = open.boxes.len())),
            State::Unlocking(..) => Some(t!("unlocking")),
            _ => Some(t!("locked")),
        }
    }

    fn run_command(&mut self, id: &str, args: &[String], ctx: &mut Ctx) -> bool {
        // The panel's toolbar: the keys that write and read the folders again.
        let panel_key = match id {
            "mail.write" => Some('c'),
            "mail.refresh" => Some('g'),
            _ => None,
        };
        if let Some(c) = panel_key.filter(|_| self.part == Part::Panel) {
            self.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE), ctx);
            return true;
        }
        match id {
            "mail.paste" => {
                self.paste(args.first().map(String::as_str).unwrap_or_default());
                true
            }
            "mail.lock" => {
                self.lock_on_purpose();
                true
            }
            _ => false,
        }
    }
}

impl MailPane {
    fn take_key(&mut self, key: KeyEvent) -> Handled {
        self.last_key = Instant::now();
        self.keyring.touch();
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
            State::Unlocking(..) => Handled::Yes,
            State::Open(_) => self.open_key(&key),
            State::Locked(f) => {
                if enter && !f.text.is_empty() {
                    let pass = f.text.clone();
                    self.unlock(pass, false);
                } else if !f.key(&key) {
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
                        first.set("");
                        Handled::Yes
                    } else {
                        Handled::No
                    };
                }
                match again {
                    None if first.text.chars().count() < MIN_PASSPHRASE => {
                        self.warn(t!("use at least {n} characters", n = MIN_PASSPHRASE));
                    }
                    None => *again = Some(Field::secret()),
                    Some(a) if a.text != first.text => {
                        *again = None;
                        first.set("");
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

    fn list_mouse(
        &mut self,
        ev: MouseEvent,
        selected_line: Option<usize>,
        ctx: &mut Ctx,
    ) -> Handled {
        let Some(open) = self.open_mut() else {
            return Handled::No;
        };
        if open.confirm.is_some() {
            return Handled::No;
        }
        let current = open.current;
        let list = match &mut open.view {
            View::Read(_) => {
                let key = match ev.kind {
                    MouseEventKind::ScrollUp => KeyCode::Up,
                    MouseEventKind::ScrollDown => KeyCode::Down,
                    _ => return Handled::No,
                };
                for _ in 0..WHEEL_STEP {
                    self.handle_key(KeyEvent::new(key, KeyModifiers::NONE), ctx);
                }
                return Handled::Yes;
            }
            View::Folders(cursor) => {
                let count = open.boxes.get(current).map_or(0, |b| b.folders.len());
                Some((cursor, count))
            }
            View::List => open.boxes.get_mut(current).map(|b| {
                let count = b.messages.len();
                (&mut b.cursor, count)
            }),
            _ => None,
        };
        let (Some((cursor, count)), Some(line)) = (list, selected_line) else {
            return Handled::No;
        };
        // The items are drawn one per row, the selected one at `line`.
        let rows = rows_from(line - cursor.selected, count);
        match cursor.mouse(&ev, ctx.double_click(), &rows) {
            Some(ListMouse::Activate) => self.handle_key(enter(), ctx),
            Some(ListMouse::Moved) => {
                self.last_key = Instant::now();
                self.keyring.touch();
                Handled::Yes
            }
            None => Handled::No,
        }
    }

    fn tick_mail(&mut self) -> bool {
        let followed = self.follow_keyring() | self.follow_saves();
        if let State::Unlocking(rx, typed) = &self.state {
            match rx.try_recv() {
                Ok(Ok(mut vault)) => {
                    if let Some(typed) = typed.clone() {
                        // The 2FA tab unlocked meanwhile, or this vault had a passphrase of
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
                    // A tab holds only its account.
                    if let Some(account) = self.part.account() {
                        vault
                            .accounts
                            .retain(|a| a.address.eq_ignore_ascii_case(account));
                    }
                    let part = self.part.clone();
                    let boxes = vault
                        .accounts
                        .iter()
                        .cloned()
                        .map(|a| Mailbox::for_part(&part, a))
                        .collect();
                    let n = vault.accounts.len();
                    self.state = State::Open(Box::new(Open {
                        vault,
                        boxes,
                        current: 0,
                        view: View::List,
                        confirm: None,
                    }));
                    self.last_key = Instant::now();
                    self.saves_seen = VAULT_SAVES.load(std::sync::atomic::Ordering::SeqCst);
                    if part.account().is_none() {
                        self.say(t!("unlocked: {n} accounts", n));
                    }
                    self.after_open();
                }
                Ok(Err(e)) => {
                    let by_key = typed.is_none();
                    self.state = self.start();
                    if by_key
                        && matches!(e, VaultError::Seal(robotou_otp::ente::Error::WrongPassword))
                    {
                        self.warn(t!("this vault has a passphrase of its own: type it once, and from then on the 2FA tab's opens it"));
                    } else {
                        self.warn(e.to_string());
                    }
                }
                Err(TryRecvError::Empty) => return followed,
                Err(TryRecvError::Disconnected) => {
                    self.state = self.start();
                    self.warn(t!("unlocking stopped unexpectedly"));
                }
            }
            return true;
        }
        let mut dirty = false;
        let Some(open) = self.open_mut() else {
            return followed;
        };
        let mut replies = Vec::new();
        for (i, b) in open.boxes.iter().enumerate() {
            while let Some(r) = b.worker.try_recv() {
                replies.push((i, r));
            }
        }
        let signed_in = match &open.view {
            View::SigningIn(s) => s.done.try_recv().ok(),
            _ => None,
        };
        let composing = matches!(open.view, View::Compose(_));
        for (i, r) in replies {
            self.take_reply(i, r);
            dirty = true;
        }
        if let Some(result) = signed_in {
            if let Some(open) = self.open_mut() {
                if let View::SigningIn(s) = std::mem::replace(&mut open.view, View::List) {
                    self.signed_in(s.form, result);
                }
            }
            dirty = true;
        }
        if composing {
            // A draft keeps both vaults open: locking would lose it.
            self.keyring.touch();
        } else if self.keyring.idle() >= AUTO_LOCK {
            self.lock();
            return true;
        }
        dirty
    }

    fn mail_hints(&self) -> Vec<(String, String)> {
        let tab = matches!(self.part, Part::Folder { .. } | Part::Message { .. });
        let pairs: &[(&str, &str)] = match &self.state {
            State::Open(open) if open.confirm.is_some() => &[("y", "yes"), ("other", "no")],
            State::Open(open) if self.part == Part::Panel && matches!(open.view, View::List) => &[
                ("Enter", "open"),
                ("→/←", "expand/collapse"),
                ("c", "write"),
                ("A", "add account"),
                ("X", "remove account"),
                ("g", "refresh"),
                ("L", "lock"),
            ],
            State::Open(open) if tab && matches!(open.view, View::List) => &[
                ("Enter", "read"),
                ("c", "write"),
                ("r", "reply"),
                ("R", "reply all"),
                ("f", "forward"),
                ("d", "delete"),
                ("u", "read/unread"),
                ("s", "star"),
                ("g", "refresh"),
                ("F", "folders"),
            ],
            State::Open(open) if tab && matches!(&open.view, View::Read(r) if r.save.is_none()) => {
                &[
                    ("r", "reply"),
                    ("R", "reply all"),
                    ("f", "forward"),
                    ("d", "delete"),
                    ("1-9", "save attachment"),
                ]
            }
            State::Open(open) => match &open.view {
                View::List if open.boxes.is_empty() => &[("A", "add account"), ("L", "lock")],
                View::List => &[
                    ("Enter", "read"),
                    ("c", "write"),
                    ("r", "reply"),
                    ("R", "reply all"),
                    ("f", "forward"),
                    ("d", "delete"),
                    ("u", "read/unread"),
                    ("s", "star"),
                    ("g", "refresh"),
                    ("F", "folders"),
                    ("Tab", "next account"),
                    ("A", "add account"),
                    ("L", "lock"),
                ],
                View::Read(r) if r.save.is_some() => &[("Enter", "save"), ("Esc", "cancel")],
                View::Read(_) => &[
                    ("r", "reply"),
                    ("R", "reply all"),
                    ("f", "forward"),
                    ("d", "delete"),
                    ("1-9", "save attachment"),
                    ("Esc", "back"),
                ],
                View::Folders(_) => &[("Enter", "open"), ("Esc", "back")],
                View::Compose(_) => &[("Tab", "next field"), ("Ctrl+S", "send"), ("Esc", "cancel")],
                View::AddAccount(_) => {
                    &[("Tab", "next field"), ("Ctrl+S", "add"), ("Esc", "cancel")]
                }
                View::SigningIn(_) => &[
                    ("Tab", "copy address"),
                    ("Enter", "use the pasted address"),
                    ("Esc", "cancel"),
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
}

#[cfg(test)]
mod tests;
