//! The mail tab: IMAP and SMTP accounts, read and written as text. Like the OTP tab it belongs to
//! the user, not to a workspace, so it is the same on every host.
//!
//! The accounts and their passwords or tokens are kept in a sealed vault
//! (`<data dir>/mail/accounts.json`, see `robotou_mail::vault`) with the 2FA tab's passphrase,
//! remembered through robotou-vault. Mail remains available while idle and when OTP locks.
//! Each account's network work runs on its own thread.
//!
//! Keys in the list: ↑↓ choose, Enter read, c write, r reply, R reply to all, f forward,
//! d delete, u read/unread, s star, g refresh, M more, F folders, Tab next account,
//! A add an account, X remove it, L lock. In the desktop reader, h switches to text
//! and o opens a separate local preview tab.

mod agent_panel;
mod body;
mod contacts;
mod desktop;
mod export;
mod fields;
mod offline;
mod outgoing;
mod recovery;
mod setup;
mod workspace;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use robotou_core::clipboard::Clipboard;
use robotou_core::i18n::{pad, tr};
use robotou_core::marking::Marking;
use robotou_core::t;
use robotou_core::{Ctx, Handled, Pane, PaneKind};
use robotou_mail::account::{self, Account, Auth};
use robotou_mail::imap::{Folder, Role};
use robotou_mail::message::{self, Message, Summary};
use robotou_mail::net::{Security, Server};
use robotou_mail::oauth::{self, OAuthError, Provider, SignIn, Tokens};
use robotou_mail::{
    ComposeError, Draft, MailError, Reply, Request, SearchFilter, Vault, VaultError, Worker,
};
use robotou_otp::{Cost, Keyring, Recall, Unlocked};
use unicode_width::UnicodeWidthStr;
use zeroize::Zeroizing;

use self::agent_panel::{AgentPanelAction, MailAgentPanel};
use self::fields::{Field, Form, FormField};
use robotou_core::list::{
    enter, render_rows, render_text, rows_from, set_first, ListCursor, ListMouse, WHEEL_STEP,
};

#[cfg(test)]
const FORMER_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Passphrases shorter than this are refused for a new vault.
const MIN_PASSPHRASE: usize = 8;

/// Messages fetched at first, and added by M.
const PAGE: u32 = 50;

/// How long a browser sign-in may take.
const SIGN_IN_WAIT: Duration = Duration::from_secs(5 * 60);

/// The vault file under the data dir.
pub fn vault_path() -> Option<PathBuf> {
    robotou_vault::mail_vault_path()
}

// Form labels and choices: English, translated where drawn (see `texts`).
const ADDRESS: &str = "Address";
const NAME: &str = "Your name";
const SIGN_IN: &str = "Sign in with";
const PASSWORD: &str = "Password";
const CLIENT_ID: &str = "Client ID";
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
const ATTACHMENTS: &str = "Attachments";
const BODY: &str = "Message";
const BY_PASSWORD: &str = "password";
const MICROSOFT: &str = "Microsoft";
const TLS: &str = "TLS";
const STARTTLS: &str = "STARTTLS";
const PLAIN: &str = "plain (this machine only)";

/// Text the tab draws through `tr` without a literal at the call: form labels and choices.
#[doc(hidden)]
pub fn texts() -> Vec<&'static str> {
    vec![
        ADDRESS,
        NAME,
        SIGN_IN,
        PASSWORD,
        CLIENT_ID,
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
        ATTACHMENTS,
        BODY,
        BY_PASSWORD,
        PLAIN,
        // The headers of a message read.
        "From",
        "Date",
        // What each provider signs in with (`account::Preset::note`).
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
        "export message",
        "Export message to:",
        "browser",
        "next field",
        "copy address",
        "use the pasted address",
        "yes",
        "new folder",
        "rename folder",
        "delete folder",
        "empty folder",
        "Search:",
        "query:",
        "unread",
        "starred",
        "attachments",
        "Filtered:",
        "New folder:",
        "Rename folder to:",
        "search",
        "filters",
        "threads",
        "save draft",
        "next region",
        "Message list",
        "Reader",
        "Composer",
        "Reader and composer",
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

fn mail_error_text(error: &MailError) -> String {
    match error {
        MailError::MailboxChanged => t!("the mailbox changed; refresh it and try again"),
        _ => error.to_string(),
    }
}

fn request_batch_id(request: &Request) -> Option<u64> {
    match request {
        Request::Delete { batch, .. }
        | Request::Move { batch, .. }
        | Request::SetFlag { batch, .. } => *batch,
        _ => None,
    }
}

fn request_action_kind(request: &Request) -> Option<&'static str> {
    match request {
        Request::Send { .. } => Some("send message"),
        Request::SaveDraft { .. } => Some("save draft"),
        Request::Delete { .. } => Some("delete messages"),
        Request::Move { .. } => Some("move messages"),
        Request::SetFlag { .. } => Some("change message flags"),
        Request::CreateFolder { .. } => Some("create folder"),
        Request::RenameFolder { .. } => Some("rename folder"),
        Request::DeleteFolder { .. } => Some("delete folder"),
        Request::EmptyFolder { .. } => Some("empty folder"),
        _ => None,
    }
}

/// What to do once a message being fetched arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Then {
    Read,
    Categories,
    Reply,
    ReplyAll,
    Forward,
}

impl Then {
    fn name(self) -> &'static str {
        match self {
            Then::Read => "read",
            Then::Categories => "categories",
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

/// What a mail pane is. Each holds its own copy of the vault, opened with the key the keyring
/// shares, and a thread per account.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Part {
    /// The mail tab: every account, listing, reading and writing in place.
    Whole,
    /// The mail panel: accounts and their folders. What is chosen there the mail pane beside it shows.
    Panel,
}

/// Where the mail tab is sent, by the panel or a command.
#[derive(Clone, Debug, PartialEq)]
pub enum Go {
    /// Resolve the sender when the vault opens.
    New,
    Contact(String),
    Folder {
        account: String,
        folder: String,
    },
    Message {
        account: String,
        folder: String,
        uid: u32,
        then: Then,
    },
    /// A new message.
    Compose {
        account: String,
    },
    AddAccount,
}

impl Go {
    /// `mail.open_folder <account> <folder>`, `mail.open_message <account> <folder> <uid>`,
    /// `mail.compose <account> [<folder> <uid> reply|reply_all|forward]` and `mail.add_account`.
    pub fn parse(id: &str, args: &[String]) -> Result<Self, String> {
        let message = |account: &String, folder: &String, uid: &String, then| {
            Ok(Go::Message {
                account: account.clone(),
                folder: folder.clone(),
                uid: uid
                    .parse()
                    .map_err(|_| t!("not a message number: {text}", text = uid))?,
                then,
            })
        };
        match (id, args) {
            ("mail.new", []) => return Ok(Go::New),
            ("mail.open_folder", [account, folder]) => {
                return Ok(Go::Folder {
                    account: account.clone(),
                    folder: folder.clone(),
                })
            }
            ("mail.open_message", [account, folder, uid]) => {
                return message(account, folder, uid, Then::Read)
            }
            ("mail.compose", [account]) => {
                return Ok(Go::Compose {
                    account: account.clone(),
                })
            }
            ("mail.compose", [account, folder, uid, then]) => {
                if let Some(then) = Then::named(then) {
                    return message(account, folder, uid, then);
                }
            }
            ("mail.add_account", []) => return Ok(Go::AddAccount),
            _ => {}
        }
        Err(t!(
            "usage: mail open_folder <account> <folder>, mail open_message <account> <folder> <uid>, mail compose <account>"
        ))
    }
}

/// Counts the vault's saves, by any mail pane: the others then read it again.
static VAULT_SAVES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A change to the accounts, made to the vault as it is on disk.
enum Change {
    /// Adds the account, or replaces the one with its address.
    Put(Box<Account>),
    /// New tokens for the account; nothing when it was removed meanwhile.
    Renew(Box<Account>),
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
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MailKey {
    folder: String,
    uid_validity: u32,
    uid: u32,
}

struct Mailbox {
    owner: robotou_mail::offline::Owner,
    // Non-interactive placeholders. Never put stale UIDs in the live cursor or marking.
    cached: Vec<String>,
    startup: Option<robotou_mail::offline::Answer>,
    worker: Worker,
    folders: Vec<Folder>,
    /// The folder shown (its server name).
    folder: String,
    messages: Vec<Summary>,
    total: u32,
    uid_validity: u32,
    /// The Drafts folder's own `UIDVALIDITY` (distinct from the currently viewed folder).
    drafts_uid_validity: Option<u32>,
    marks: Marking<MailKey>,
    // At most one older-page request per view; never reuse its id across
    // folder changes, search transitions or UIDVALIDITY resets.
    page_serial: u64,
    older_pending: Option<u64>,
    older_more: bool,
    older_failed: bool,
    cursor: ListCursor,
    /// Selection changes reveal the selected card; explicit wheel/scrollbar movement does not.
    follow_selection: bool,
    loading: bool,
    /// The message being fetched, and what then.
    opening: Option<(u32, Then)>,
    search_filter: SearchFilter,
    search_active: bool,
    search_truncated: bool,
    search_approximate: bool,
    search_input: Option<String>,
    threaded: bool,
    last_bg_refresh: Instant,
    inbox: Inbox,
    sync: robotou_mail::sync::Snapshot,
}

/// An empty, successfully selected INBOX is a baseline too. A larger
/// page, a search, a flag change or a UID gap is not a delivery.
#[derive(Default)]
struct Inbox {
    high: Option<(u32, u32)>,
    unread: Option<u32>,
}

impl Inbox {
    fn observe(
        &mut self,
        worker: &Worker,
        epoch: u32,
        rows: &[Summary],
        total: u32,
        unread: Option<u32>,
    ) -> usize {
        self.unread = unread;
        if epoch == 0 || (total > 0 && rows.is_empty()) {
            self.high = None;
            return 0;
        }
        let old = self.high.filter(|(v, _)| *v == epoch).map(|(_, uid)| uid);
        let highest = rows.iter().map(|m| m.uid).max().unwrap_or(0);
        self.high = Some((epoch, highest.max(old.unwrap_or(0))));
        let floor = worker.arrival_floor(epoch, highest);
        old.map_or(0, |mark| {
            let mark = mark.max(floor);
            rows.iter()
                .filter(|m| !m.seen && m.uid > mark)
                .map(|m| m.uid)
                .collect::<HashSet<_>>()
                .len()
        })
    }
}

impl Mailbox {
    /// A thread for `account` on `folder`, asking for its folders and the folder's messages.
    fn open_on(account: Account, folder: &str, folders: bool, list: bool) -> Self {
        let owner = robotou_mail::offline::Owner::from(&account);
        let worker = Worker::mailbox(account);
        Self::open_worker(owner, worker, folder, folders, list)
    }
    fn open_worker(
        owner: robotou_mail::offline::Owner,
        worker: Worker,
        folder: &str,
        folders: bool,
        list: bool,
    ) -> Self {
        let mut b = Self {
            owner,
            cached: Vec::new(),
            startup: None,
            worker,
            folders: Vec::new(),
            folder: folder.into(),
            messages: Vec::new(),
            total: 0,
            uid_validity: 0,
            drafts_uid_validity: None,
            marks: Marking::default(),
            page_serial: 0,
            older_pending: None,
            older_more: false,
            older_failed: false,
            cursor: ListCursor::default(),
            follow_selection: true,
            loading: false,
            opening: None,
            search_filter: SearchFilter::default(),
            search_active: false,
            search_truncated: false,
            search_approximate: false,
            search_input: None,
            threaded: false,
            last_bg_refresh: Instant::now(),
            inbox: Inbox::default(),
            sync: Default::default(),
        };
        if folders {
            b.worker.send(Request::Folders);
        }
        if list {
            b.startup = b.worker.local().map(|local| {
                local.client.request(
                    &b.owner,
                    robotou_mail::offline::Action::Page(robotou_mail::offline::Query {
                        scope: robotou_mail::offline::Scope::Folder(b.folder.clone()),
                        ..Default::default()
                    }),
                )
            });
            b.refresh();
        }
        b
    }

    /// The thread a pane of `part` needs for `account`: the panel lists no messages.
    fn for_part(
        part: Part,
        account: Account,
        vault: &Vault,
        ring: &Arc<Keyring>,
        generation: u64,
    ) -> Self {
        let owner = robotou_mail::offline::Owner::from(&account);
        let worker = Worker::shared(account, vault.path(), ring, generation, true);
        Self::open_worker(owner, worker, "INBOX", true, part == Part::Whole)
    }

    /// Shows `folder`, from its newest messages.
    fn go_to(&mut self, folder: &str) {
        self.folder = folder.to_string();
        self.messages.clear();
        self.total = 0;
        self.uid_validity = 0;
        self.marks.clear();
        self.older_more = false;
        self.cursor = ListCursor::default();
        self.follow_selection = true;
        self.search_filter = SearchFilter::default();
        self.search_active = false;
        self.search_truncated = false;
        self.search_approximate = false;
        self.search_input = None;
        self.refresh();
    }

    fn older(&mut self, manual: bool) {
        if self.loading
            || self.search_active
            || self.search_input.is_some()
            || self.older_pending.is_some()
            || !self.older_more
            || self.uid_validity == 0
            || (!manual && self.older_failed)
        {
            return;
        }
        let position = if self.follow_selection {
            self.cursor.selected
        } else {
            self.cursor.top.saturating_add(self.cursor.page)
        };
        if !manual && position.saturating_add(self.cursor.page.max(1)) < self.row_count() {
            return;
        }
        let Some(before) = self.messages.last().map(|m| m.uid) else {
            return;
        };
        let Some(id) = self.page_serial.checked_add(1) else {
            return;
        };
        self.page_serial = id;
        self.older_failed = false;
        if self.worker.send(Request::Older {
            folder: self.folder.clone(),
            epoch: self.uid_validity,
            before,
            id,
        }) {
            self.older_pending = Some(id);
        } else {
            self.older_failed = true;
        }
    }

    fn index_of(&self, uid: u32) -> Option<usize> {
        if self.threaded {
            robotou_mail::group_threads(&self.messages)
                .iter()
                .position(|thread| thread.messages.iter().any(|m| m.uid == uid))
        } else {
            self.messages.iter().position(|m| m.uid == uid)
        }
    }

    fn refresh(&mut self) {
        self.cached.clear();
        self.older_pending = None;
        self.older_failed = false;
        self.loading = true;
        self.worker.send(Request::List {
            folder: self.folder.clone(),
            count: PAGE,
        });
    }

    fn folder_with(&self, role: Role) -> Option<String> {
        self.folders
            .iter()
            .find(|f| f.role == Some(role))
            .map(|f| f.name.clone())
    }

    fn is_drafts_folder(&self, folder: &str) -> bool {
        self.folder_with(Role::Drafts)
            .as_deref()
            .is_some_and(|d| d.eq_ignore_ascii_case(folder))
            || folder.eq_ignore_ascii_case("Drafts")
    }

    fn count_suffix(&self, folder: &str) -> String {
        self.sync
            .folder(folder)
            .and_then(|c| c.unread)
            .filter(|n| *n > 0)
            .map_or_else(String::new, |n| format!(" ({n})"))
    }

    fn sync_label(&self) -> &'static str {
        use robotou_mail::sync::Mode;
        match self.sync.mode {
            Mode::Manual => "",
            Mode::Idle => "IDLE",
            Mode::Polling => tr("Scheduled checks"),
            Mode::Reconnecting => tr("Reconnecting to Inbox…"),
        }
    }

    fn shown_folder(&self) -> String {
        self.folders
            .iter()
            .find(|f| f.name == self.folder)
            .map_or_else(|| self.folder.clone(), |f| f.shown.clone())
    }

    fn selected(&self) -> Option<&Summary> {
        if self.threaded {
            let groups = robotou_mail::group_threads(&self.messages);
            let uid = groups.get(self.cursor.selected)?.latest_uid;
            self.messages.iter().find(|message| message.uid == uid)
        } else {
            self.messages.get(self.cursor.selected)
        }
    }

    fn row_count(&self) -> usize {
        if self.threaded {
            robotou_mail::group_threads(&self.messages).len()
        } else {
            self.messages.len()
        }
    }

    fn run_search(&mut self) {
        self.older_pending = None;
        self.older_more = false;
        self.loading = true;
        self.search_active = !self.search_filter.is_empty();
        self.search_truncated = false;
        self.search_approximate = false;
        if self.search_active {
            self.worker.send(Request::Search {
                folder: self.folder.clone(),
                filter: self.search_filter.clone(),
                limit: PAGE,
            });
        } else {
            self.refresh();
        }
    }

    fn key(&self, uid: u32) -> MailKey {
        MailKey {
            folder: self.folder.clone(),
            uid_validity: self.uid_validity,
            uid,
        }
    }

    fn shown_keys(&self) -> Vec<MailKey> {
        self.messages.iter().map(|m| self.key(m.uid)).collect()
    }

    fn marked_keys(&self) -> Vec<MailKey> {
        self.messages
            .iter()
            .map(|m| self.key(m.uid))
            .filter(|key| self.marks.contains(key))
            .collect()
    }
}

/// A message read.
struct Reading {
    account: usize,
    folder: String,
    /// The folder's UIDVALIDITY when the message was read.
    uid_validity: u32,
    uid: u32,
    raw: Vec<u8>,
    message: Box<Message>,
    /// The message has an HTML body for local preview.
    has_page: bool,
    scroll: usize,
    layout: ReadingLayout,
    /// Saving an attachment (`Some(index)`) or exporting this raw message (`None`).
    save: Option<(Option<usize>, Field)>,
}

#[derive(Default)]
struct ReadingLayout {
    inline: body::Body,
    extra_headers: Option<(bool, bool)>,
    category: Option<String>,
    category_hit: Option<Rect>,
    invitation: Option<String>,
    /// The content width these rows were wrapped for.
    width: u16,
    headers: Vec<Line<'static>>,
    body: Vec<Line<'static>>,
    text_links: Vec<body::TextLink>,
    /// Body rows visible at the last render.
    shown: usize,
    /// Whether the last frame needed the bar.
    bar: bool,
    #[cfg(test)]
    rebuilds: usize,
}

/// A message being written.
struct Compose {
    id: u64,
    account: usize,
    form: Form,
    attachments: Vec<PathBuf>,
    /// Existing attachments preserved in memory when editing a saved draft.
    inline_attachments: Vec<robotou_mail::AttachmentData>,
    sending: bool,
    ticket: Option<robotou_mail::outbox::Receipt>,
    countdown: Option<(u64, robotou_mail::outbox::Phase)>,
    saving_draft: bool,
    /// The message answered: In-Reply-To and References.
    in_reply_to: Option<String>,
    references: Vec<String>,
    /// The message read before, to go back to.
    back: Option<Box<Reading>>,
    local: recovery::Checkpoint,
    draft_uid: Option<(u32, u32)>,
    /// First rendered composer row, independent of the list and Agent scroll positions.
    scroll: usize,
    /// Keyboard field movement follows the caret; explicit paging keeps its chosen viewport.
    follow_caret: bool,
    /// Measured inner composer rows from the last render.
    page_rows: usize,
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

#[derive(Clone)]
struct MessageGroup {
    boxes: Vec<(usize, u64, Vec<MailKey>)>,
    marked: bool,
}

impl MessageGroup {
    fn len(&self) -> usize {
        self.boxes.iter().map(|(_, _, keys)| keys.len()).sum()
    }
}

enum FolderPrompt {
    New(String),
    Rename { from: String, to: String },
}

enum View {
    List,
    Folders(ListCursor, Option<FolderPrompt>),
    MoveFolders(ListCursor, MessageGroup),
    Read(Box<Reading>),
    Compose(Box<Compose>),
    AddAccount(Box<Form>),
    SigningIn(Box<SigningIn>),
}

/// A question a key answers: y does it.
enum Confirm {
    /// The folder's UIDVALIDITY when it was asked, so a reset folder refuses the delete.
    DeleteMessage {
        account: String,
        folder: String,
        uid_validity: u32,
        uid: u32,
    },
    DeleteMessages(MessageGroup),
    MoveMessages {
        to: String,
        group: MessageGroup,
    },
    RemoveAccount(String),
    Discard,
    DeleteFolder {
        account: String,
        name: String,
        count: Option<u32>,
    },
    EmptyFolder {
        account: String,
        folder: String,
    },
}

#[derive(Default)]
struct BulkResult {
    pending: usize,
    done: usize,
    failed: usize,
    uncertain: usize,
    first_error: Option<String>,
    pending_actions: Vec<(usize, String, String)>,
}

enum BulkReplyOutcome {
    Succeeded,
    Failed(String),
    Unknown,
}

struct PendingTuiMutation {
    account_index: usize,
    action_kind: String,
    account: String,
}

struct Open {
    offer_calendar: bool,
    vault: Vault,
    boxes: Vec<Mailbox>,
    current: usize,
    view: View,
    confirm: Option<Confirm>,
    bulks: std::collections::HashMap<u64, BulkResult>,
    next_bulk: u64,
    next_compose_id: u64,
    pending_draft_saves: std::collections::VecDeque<(usize, u64)>,
    pending_mutations: Vec<PendingTuiMutation>,
    agent: MailAgentPanel,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MailRegion {
    #[default]
    List,
    Content,
    Agent,
}

#[derive(Clone, Debug, Default)]
struct WholeLayout {
    /// Pane-local rectangles; App mouse dispatch is pane-local even though rendering is absolute.
    list: Rect,
    content: Rect,
    /// Inner selector rows, excluding the region title.
    selector_inner: Rect,
    /// Rendered row of the first folder inside `selector_inner`.
    selector_first: usize,
    agent: Rect,
    tabs: Vec<(Rect, MailRegion)>,
    list_hits: Vec<(Rect, usize)>,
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

/// The mail panel or the mail tab.
pub struct MailPane {
    managed_refresh: bool,
    live_refresh: bool,
    arrivals: usize,
    desktop: desktop::Desktop,
    quiet: Option<(Field, bool)>,
    outgoing: Option<outgoing::Tools>,
    scheduler: robotou_mail::scheduler::Scheduler,
    contact_view: Option<Box<contacts::Directory>>,
    offline: offline::Local,
    part: Part,
    /// Where the tab goes once the vault is open.
    go: Option<Go>,
    /// Commands for the app (the panel's: what the tab shall show), sent with the next key.
    asks: Vec<(String, Vec<String>)>,
    /// [`VAULT_SAVES`] as last read.
    saves_seen: u64,
    /// The panel's rows: the accounts folded (by address), and the selected row.
    folded: std::collections::HashSet<String>,
    tree: ListCursor,
    path: Option<PathBuf>,
    cost: Cost,
    state: State,
    content: robotou_core::scrollbar::ScrollContent,
    clipboard: Clipboard,
    message: Option<(String, bool)>,
    last_key: Instant,
    /// The passphrase shared with the 2FA tab, and the generation of it last followed.
    keyring: Arc<Keyring>,
    seen: u64,
    /// The 2FA vault: when it exists, its passphrase is this vault's too.
    sibling: Option<PathBuf>,
    /// Only normal panes follow live bundled-vault registrations, never test/injected paths.
    sibling_generation: Option<u64>,
    open_url: fn(&str) -> bool,
    /// The token endpoints of sign-ins (replaced in tests).
    endpoints: fn(Provider) -> oauth::Endpoints,
    export: Option<export::Export>,
    /// Channel receiving OAuth2-refreshed account snapshots from `WorkerMailBackend` instances.
    renewed_tx: std::sync::mpsc::Sender<Account>,
    renewed_rx: Receiver<Account>,
    /// Focus inside the Whole pane. The separate account/folder panel remains an App pane.
    region: MailRegion,
    /// Exact rectangles measured during the last Whole render, used for mouse routing.
    whole_layout: WholeLayout,
    setup: setup::Setup,
    account_radios: Vec<(Rect, usize, usize)>,
    /// Non-sensitive Agent mutation outcomes retained when private open state is discarded.
    agent_outcomes: crate::agent::MutationOutcomeTracker,
    /// A waiting confirmation survives locking without retaining unlocked mailbox workers.
    parked_agent: Option<MailAgentPanel>,
}

impl Drop for MailPane {
    fn drop(&mut self) {
        self.checkpoint(true);
        self.drain_renewed_accounts();
    }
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

fn attachment_path_field(path: &str) -> Field {
    Field::path(path)
}

fn compose_attachments_note(
    attachments: &[PathBuf],
    inline_attachments: &[robotou_mail::AttachmentData],
) -> String {
    inline_attachments
        .iter()
        .map(|att| att.name.clone())
        .chain(
            attachments
                .iter()
                .filter_map(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned()),
        )
        .collect::<Vec<_>>()
        .join(", ")
}

fn add_compose_attachments(compose: &mut Compose, paths: Vec<String>) -> Option<String> {
    for text in paths {
        let path = expand_home(text.trim());
        if !path.is_file() {
            return Some(t!("not a file: {path}", path = path.display()));
        }
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        if !compose.attachments.contains(&path) {
            compose.attachments.push(path);
        }
    }
    let note = compose_attachments_note(&compose.attachments, &compose.inline_attachments);
    if let Some(field) = compose.form.field_mut(ATTACHMENTS) {
        field.note = note;
    }
    None
}

fn send_error(error: &MailError) -> String {
    match error {
        MailError::Compose(ComposeError::Attachment(path, error)) => {
            t!("cannot attach {path}: {e}", path, e = error)
        }
        _ => error.to_string(),
    }
}

/// A file name that is safe to write: no folders, no leading dot.
fn export_message_name(message: &Message) -> String {
    format!(
        "{}.eml",
        safe_file_name(&format!("{}-{}", message.date, message.subject))
    )
}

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

thread_local! {
    static CONSTRUCTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[doc(hidden)]
pub fn constructions() -> usize {
    CONSTRUCTIONS.with(std::cell::Cell::get)
}

impl MailPane {
    pub fn new() -> Self {
        // The app's tests never open the user's vault (nor ask the system for its passphrase).
        if cfg!(test) {
            return Self::with(None, Cost::MIN, Clipboard::internal_only());
        }
        let mut pane = Self::with(vault_path(), Cost::MODERATE, Clipboard::new());
        pane.keyring = Keyring::shared();
        pane.refresh_sibling();
        pane.state = pane.start();
        pane
    }

    pub fn with(path: Option<PathBuf>, cost: Cost, clipboard: Clipboard) -> Self {
        CONSTRUCTIONS.with(|count| count.set(count.get() + 1));
        let (renewed_tx, renewed_rx) = channel();
        let mut pane = Self {
            managed_refresh: false,
            live_refresh: false,
            arrivals: 0,
            desktop: desktop::Desktop::default(),
            quiet: None,
            outgoing: None,
            scheduler: Default::default(),
            contact_view: None,
            offline: offline::Local::default(),
            part: Part::Whole,
            go: None,
            asks: Vec::new(),
            saves_seen: VAULT_SAVES.load(std::sync::atomic::Ordering::SeqCst),
            folded: Default::default(),
            tree: ListCursor::default(),
            state: State::NoPlace,
            content: robotou_core::scrollbar::ScrollContent::new(),
            path,
            cost,
            clipboard,
            message: None,
            last_key: Instant::now(),
            keyring: Keyring::new(),
            seen: 0,
            sibling: None,
            sibling_generation: None,
            open_url: robotou_core::links::open_in_system_browser,
            endpoints: Provider::endpoints,
            export: None,
            renewed_tx,
            renewed_rx,
            region: MailRegion::List,
            whole_layout: WholeLayout::default(),
            setup: setup::Setup::default(),
            account_radios: Vec::new(),
            agent_outcomes: crate::agent::MutationOutcomeTracker::default(),
            parked_agent: None,
        };
        pane.state = pane.start();
        pane
    }

    fn account_renewed_callback(&self) -> crate::agent::AccountRenewedCallback {
        let tx = Arc::new(std::sync::Mutex::new(self.renewed_tx.clone()));
        Arc::new(move |account: Account| {
            if let Ok(guard) = tx.lock() {
                let _ = guard.send(account);
            }
        })
    }

    fn drain_renewed_accounts(&mut self) -> bool {
        let mut renewed = Vec::new();
        while let Ok(account) = self.renewed_rx.try_recv() {
            renewed.push(account);
        }
        if renewed.is_empty() {
            return false;
        }
        for account in renewed {
            if let Some(open) = self.open_mut() {
                if let Some(slot) = open
                    .vault
                    .accounts
                    .iter_mut()
                    .find(|a| a.address.eq_ignore_ascii_case(&account.address))
                {
                    *slot = account.clone();
                }
            }
            self.persist(Change::Renew(Box::new(account)));
        }
        true
    }

    /// The mail panel of the left column.
    pub fn panel() -> Self {
        let mut pane = Self::new();
        pane.part = Part::Panel;
        pane
    }

    #[doc(hidden)]
    pub fn panel_for_test() -> Self {
        let mut pane = Self::with(None, Cost::MIN, Clipboard::internal_only());
        pane.part = Part::Panel;
        pane
    }

    /// The tab, from its saved state: `{"account": …, "folder": …}`. (Older sessions had a tab for
    /// each folder, message and draft; those go to the folder.)
    pub fn from_state(state: &serde_json::Value) -> Self {
        let mut pane = Self::new();
        pane.set_state(state);
        pane
    }

    #[doc(hidden)]
    pub fn from_state_for_test(state: &serde_json::Value) -> Self {
        let mut pane = Self::with(None, Cost::MIN, Clipboard::internal_only());
        pane.set_state(state);
        pane
    }

    fn set_state(&mut self, state: &serde_json::Value) {
        if let Some(account) = state["account"].as_str() {
            self.go = Some(Go::Folder {
                account: account.to_string(),
                folder: state["folder"].as_str().unwrap_or("INBOX").to_string(),
            });
        }
    }

    /// The account and folder shown, or to be shown once the vault is open.
    fn place(&self) -> Option<(String, String)> {
        match (&self.state, &self.go) {
            (State::Open(open), _) => {
                let account = open.vault.accounts.get(open.current)?;
                let b = open.boxes.get(open.current)?;
                Some((account.address.clone(), b.folder.clone()))
            }
            (
                _,
                Some(
                    Go::Folder { account, folder }
                    | Go::Message {
                        account, folder, ..
                    },
                ),
            ) => Some((account.clone(), folder.clone())),
            (_, Some(Go::Compose { account })) => Some((account.clone(), "INBOX".into())),
            _ => None,
        }
    }

    fn compose_dirty(compose: &Compose) -> bool {
        [TO, CC, BCC, SUBJECT, BODY]
            .iter()
            .any(|label| !compose.form.get(label).trim().is_empty())
            || !compose.attachments.is_empty()
            || !compose.inline_attachments.is_empty()
    }

    /// What going elsewhere would lose.
    fn busy(&self) -> bool {
        let State::Open(open) = &self.state else {
            return false;
        };
        match &open.view {
            View::Compose(c) => c.sending || Self::compose_dirty(c),
            View::AddAccount(form) => !form.get(ADDRESS).trim().is_empty(),
            View::SigningIn(_) => true,
            _ => false,
        }
    }

    /// Shows what was asked for, now or once the vault is open. A message being written stays.
    fn go(&mut self, go: Go) {
        let mut recipient = String::new();
        let go = if matches!(go, Go::New | Go::Contact(_)) {
            if let Go::Contact(address) = &go {
                if !matches!(self.state, State::Open(_)) {
                    self.go = Some(go);
                    return;
                }
                recipient = address.clone();
            }
            // Reopening a draft must not replace even an empty reply, dismiss a
            // confirmation, or interrupt another form.
            if let State::Open(open) = &self.state {
                if open.confirm.is_some()
                    || open.agent.focused
                    || open.agent.session.pending_action().is_some()
                {
                    return;
                }
                if matches!(open.view, View::Compose(_)) {
                    self.region = MailRegion::Content;
                    return;
                }
                if !matches!(open.view, View::List | View::Read(_))
                    || self.takes_text()
                    || open.boxes.iter().any(|b| b.search_input.is_some())
                {
                    return;
                }
            }
            match self.place() {
                Some((account, _)) => Go::Compose { account },
                None if matches!(self.state, State::Open(_)) => Go::AddAccount,
                None => Go::New,
            }
        } else {
            go
        };
        if self.busy() {
            self.warn(t!(
                "finish this first, or leave it with Esc: the mail tab shows one thing at a time"
            ));
            return;
        }
        if !matches!(self.state, State::Open(_)) {
            self.go = Some(go);
            return;
        }
        self.message = None;
        let keep_reader = matches!(go, Go::Folder { .. })
            && matches!(&self.state, State::Open(open) if matches!(open.view, View::Read(_)));
        if let Some(open) = self.open_mut() {
            if !keep_reader {
                open.view = View::List;
            }
            open.confirm = None;
            // A message still on its way does not take the place of what is asked for now.
            for b in &mut open.boxes {
                b.opening = None;
            }
        }
        // An account just added elsewhere.
        self.follow_saves();
        let Some(open) = self.open_mut() else { return };
        let (Go::Folder { account, .. } | Go::Message { account, .. } | Go::Compose { account }) =
            &go
        else {
            open.view = View::AddAccount(Box::new(Self::account_form()));
            return;
        };
        let Some(index) = open
            .vault
            .accounts
            .iter()
            .position(|a| a.address.eq_ignore_ascii_case(account))
        else {
            self.warn(t!("{account} is no longer in the mail vault", account));
            return;
        };
        open.current = index;
        let b = &mut open.boxes[index];
        match go {
            Go::Folder { folder, .. } if b.folder == folder => {
                if !b.loading {
                    b.refresh();
                }
            }
            Go::Folder { folder, .. } => b.go_to(&folder),
            Go::Message {
                folder, uid, then, ..
            } => {
                if b.folder != folder {
                    b.go_to(&folder);
                }
                b.opening = Some((uid, then));
                b.worker.send(Request::Read {
                    folder,
                    uid_validity: None,
                    uid,
                });
                self.say(t!("opening…"));
            }
            Go::Compose { .. } => self.compose(
                index,
                Draft {
                    to: recipient,
                    ..Draft::default()
                },
                None,
            ),
            Go::AddAccount | Go::New | Go::Contact(_) => {}
        }
    }

    fn current_reading(&self) -> Option<&Reading> {
        let State::Open(open) = &self.state else {
            return None;
        };
        let View::Read(reading) = &open.view else {
            return None;
        };
        Some(reading)
    }

    /// Both historical page shortcuts open a local tab. Headless sessions
    /// keep the active reader and never start a URL handler or HTTP server.
    fn request_page(&mut self) {
        let Some(r) = self.current_reading() else {
            return;
        };
        if !r.has_page {
            self.say(t!("this message is text only: all of it is shown here"));
        } else if robotou_core::graphics::cell_size().is_none() {
            self.say(t!("Rich preview is available in the GUI window."));
        } else if self.pane_actions_available() {
            self.ask("file.preview_rich", Vec::new());
        }
    }

    fn ask(&mut self, command: &str, args: Vec<String>) {
        self.asks.push((command.to_string(), args));
    }

    // Only the parsed From mailbox of the active reader. Display strings,
    // Reply-To and a neighbouring list selection are not identity evidence.
    fn sender_address(&self) -> Option<&str> {
        if self.part != Part::Whole
            || self.region != MailRegion::Content
            || !self.pane_actions_available()
        {
            return None;
        }
        let [sender] = self.current_reading()?.message.from.as_slice() else {
            return None;
        };
        let address = sender.address.trim();
        let (user, domain) = address.split_once('@')?;
        (!user.is_empty()
            && !domain.is_empty()
            && !domain.contains('@')
            && address.len() <= 320
            && !address.contains([',', ';', '<', '>', ':'])
            && !address.chars().any(|c| c.is_control() || c.is_whitespace()))
        .then_some(address)
    }

    fn pane_actions_available(&self) -> bool {
        let State::Open(open) = &self.state else {
            return false;
        };
        !open.vault.accounts.is_empty()
            && open.confirm.is_none()
            && !open.agent.focused
            && !self.takes_text()
            && matches!(open.view, View::List | View::Read(_))
            && open
                .boxes
                .get(open.current)
                .is_some_and(|b| b.search_input.is_none())
            && self.keyring.is_generation_unlocked(self.seen)
    }

    /// Shares the passphrase through `keyring` with the vault at `sibling`.
    pub fn sharing(mut self, keyring: Arc<Keyring>, sibling: Option<PathBuf>) -> Self {
        self.keyring = keyring;
        self.sibling = sibling;
        self.sibling_generation = None;
        self.state = self.start();
        self
    }

    fn refresh_sibling(&mut self) {
        self.sibling_generation = Some(robotou_vault::registry_generation());
        self.sibling = robotou_vault::registered_vaults(self.path.as_deref())
            .into_iter()
            .next();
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

    fn track_mutation(open: &mut Open, account_index: usize, action_kind: &str) {
        if let Some(account) = open.vault.accounts.get(account_index) {
            open.pending_mutations.push(PendingTuiMutation {
                account_index,
                action_kind: action_kind.to_string(),
                account: account.address.clone(),
            });
        }
    }

    /// Forgets the vault and its key, the 2FA tab's too.
    #[cfg(test)]
    fn lock(&mut self) {
        self.seen = self.keyring.lock();
        self.lock_here();
    }

    fn lock_here(&mut self) {
        self.scheduler = Default::default();
        self.desktop.enable(false);
        self.arrivals = 0;
        self.contact_view = None;
        self.quiet = None;
        self.outgoing = None;
        self.offline = offline::Local::default();
        self.drain_renewed_accounts();
        let outcomes = self.agent_outcomes.clone();
        let keyring = Arc::clone(&self.keyring);
        let generation = self.seen;
        let on_renewed = self.account_renewed_callback();
        if let State::Open(open) = &mut self.state {
            for bulk in open.bulks.values() {
                for (_, action_kind, account) in &bulk.pending_actions {
                    outcomes.retain_external(
                        action_kind.clone(),
                        account.clone(),
                        crate::agent::MutationOutcomeCode::Unknown,
                    );
                }
            }
            for pending in &open.pending_mutations {
                // Durable sends already have a sealed record. In particular,
                // an interrupted undo window has never reached SMTP.
                if pending.action_kind == "send message"
                    && matches!(&open.view,View::Compose(c) if c.account==pending.account_index && c.ticket.is_some())
                {
                    continue;
                }
                outcomes.retain_external(
                    pending.action_kind.clone(),
                    pending.account.clone(),
                    crate::agent::MutationOutcomeCode::Unknown,
                );
            }
            if open.agent.session.pending_action().is_some() {
                let replacement = MailAgentPanel::new_bound(
                    Vec::new(),
                    open.vault.path(),
                    Some(on_renewed),
                    keyring,
                    generation,
                    outcomes.clone(),
                );
                let mut pending = std::mem::replace(&mut open.agent, replacement);
                if pending.suspend_pending_for_lock() {
                    self.parked_agent = Some(pending);
                }
            } else {
                open.agent.clear();
            }
        }
        if matches!(self.state, State::Open(_) | State::Unlocking(..)) {
            let unsaved_compose = matches!(
                &self.state,
                State::Open(open)
                    if matches!(
                        &open.view,
                        View::Compose(compose)
                            if Self::compose_dirty(compose) && !compose.checkpoint_current()
                    )
            );
            // Unlocked again, the tab is where it was.
            if self.part == Part::Whole && matches!(self.state, State::Open(_)) {
                let place = self.place();
                self.go = place.map(|(account, folder)| Go::Folder { account, folder });
            }
            // Dropping the workers ends their threads (and signs out).
            self.state = self.start();
            if unsaved_compose {
                self.warn(t!("locked; unsaved draft changes were not saved"));
            } else {
                self.say(t!("locked"));
            }
        }
    }

    /// Locked on the user's word (`L`, the lock command): the remembered passphrase does not
    /// open it again in this run.
    fn lock_on_purpose(&mut self) {
        self.checkpoint(true);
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
            Some(_) => {
                // Discard UI and pending alerts tied to the previous unlock.
                self.quiet = None;
                self.outgoing = None;
                self.arrivals = 0;
                self.desktop.enable(false);
                self.contact_view = None;
                self.offline = offline::Local::default();
                return false;
            }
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
    /// have saved since this one opened it.
    fn persist(&mut self, change: Change) -> bool {
        let unlocked = self.keyring.get().0;
        let path = self.path.clone();
        let part = self.part;
        let on_renewed = self.account_renewed_callback();
        let lifecycle = (
            Arc::clone(&self.keyring),
            self.seen,
            self.agent_outcomes.clone(),
        );
        let Some(open) = self.open_mut() else {
            return false;
        };
        let apply = |accounts: &mut Vec<Account>| match &change {
            Change::Put(a) => match accounts
                .iter()
                .position(|o| o.address.eq_ignore_ascii_case(&a.address))
            {
                Some(i) => accounts[i] = (**a).clone(),
                None => accounts.push((**a).clone()),
            },
            Change::Renew(a) => {
                let mut all = accounts.iter_mut();
                if let Some(o) = all.find(|o| o.address.eq_ignore_ascii_case(&a.address)) {
                    *o = (**a).clone();
                }
            }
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
                if saved.is_ok() && !holds_account(&open.view) {
                    follow_accounts(open, fresh, part, Some(on_renewed), lifecycle.clone());
                } else {
                    apply(&mut open.vault.accounts);
                }
                saved
            }
            None => open.vault.save(),
        };
        match result {
            Ok(()) => {
                let holds = holds_account(&open.view);
                let saves = VAULT_SAVES.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                // Otherwise the vault is read again once the message is closed.
                if !holds {
                    self.saves_seen = saves;
                }
                true
            }
            Err(e) => {
                self.warn(t!("not saved: {e}", e));
                false
            }
        }
    }

    /// Reads the vault again when another mail pane saved it, for the accounts added or removed
    /// there.
    fn follow_saves(&mut self) -> bool {
        let saves = VAULT_SAVES.load(std::sync::atomic::Ordering::SeqCst);
        if saves == self.saves_seen {
            return false;
        }
        if matches!(&self.state, State::Open(o) if holds_account(&o.view)) {
            return false;
        }
        self.saves_seen = saves;
        let unlocked = self.keyring.get().0;
        let (Some(u), Some(path)) = (unlocked, self.path.clone()) else {
            return false;
        };
        let part = self.part;
        let on_renewed = self.account_renewed_callback();
        let lifecycle = (
            Arc::clone(&self.keyring),
            self.seen,
            self.agent_outcomes.clone(),
        );
        let Some(open) = self.open_mut() else {
            return false;
        };
        match Vault::open_unlocked(&path, &u) {
            Ok(fresh) => {
                follow_accounts(open, fresh, part, Some(on_renewed), lifecycle);
                true
            }
            Err(_) => false,
        }
    }

    /// Whether a field is being typed: pasted text goes there.
    fn takes_text(&self) -> bool {
        if self.outgoing.is_some() || self.quiet.is_some() {
            return true;
        }
        if let Some(v) = &self.contact_view {
            return v.editing();
        }
        match &self.state {
            State::Locked(_) | State::Create { .. } => true,
            State::Open(open) if open.agent.visible && open.agent.focused => {
                open.agent.session.pending_action().is_none()
            }
            State::Open(open) => match &open.view {
                View::Compose(_) | View::AddAccount(_) | View::SigningIn(_) => true,
                View::Read(r) => r.save.is_some(),
                _ => false,
            },
            _ => false,
        }
    }

    fn paste(&mut self, text: &str) {
        if let Some(v) = &mut self.outgoing {
            v.paste(text);
            return;
        }
        if let Some((field, _)) = &mut self.quiet {
            field.paste(text);
            return;
        }
        if let Some(v) = &mut self.contact_view {
            v.paste(text);
            return;
        }
        if let Some(v) = &mut self.offline.view {
            v.paste(text);
            return;
        }
        match &mut self.state {
            State::Locked(f) => f.paste(text),
            State::Create { first, again } => again.as_mut().unwrap_or(first).paste(text),
            State::Open(open) if open.agent.visible && open.agent.focused => {
                open.agent.paste(text);
            }
            State::Open(open) => match &mut open.view {
                View::Compose(c) if !c.sending => {
                    Self::compose_contacts(c, &open.boxes);
                    c.form.paste(text);
                    c.follow_caret = true;
                }
                View::Compose(_) => {}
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
                FormField::choice(SIGN_IN, vec![BY_PASSWORD, MICROSOFT], 0),
                FormField::text(PASSWORD, Field::secret()),
                FormField::text(CLIENT_ID, Field::line(oauth::THUNDERBIRD_MICROSOFT)),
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
        let microsoft = form.get(SIGN_IN) == MICROSOFT;
        for f in &mut form.fields {
            f.hidden = match f.label {
                PASSWORD => microsoft,
                CLIENT_ID => !microsoft,
                _ => false,
            };
            if f.label == CLIENT_ID {
                f.note =
                    tr("empty: Thunderbird's public ID; or your own app's (see docs/usage.md)")
                        .to_string();
            }
        }
    }

    /// Fills the servers in from the address, unless they were typed.
    fn fill_from_address(form: &mut Form) {
        let address = form.get(ADDRESS).trim().to_string();
        let gmail = account::is_gmail_address(&address);
        if let Some(field) = form.field_mut(ADDRESS) {
            field.note = if gmail {
                t!("Adding Gmail accounts is not supported.")
            } else {
                String::new()
            };
        }
        if gmail || !address.contains('@') {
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
    fn form_servers(form: &Form) -> Result<(Server, Server), (&'static str, String)> {
        let server = |host_label: &'static str, port: &'static str, security: &str, what: &str| {
            let host = form.get(host_label).trim();
            if host.is_empty() {
                return Err((host_label, t!("fill in the {what} server", what)));
            }
            let port: u16 = form
                .get(port)
                .trim()
                .parse()
                .map_err(|_| (port, t!("the {what} port is not a number", what)))?;
            Ok(Server::new(host, port, security_of(form.get(security))))
        };
        Ok((
            server(IMAP_HOST, IMAP_PORT, IMAP_SECURITY, "IMAP")?,
            server(SMTP_HOST, SMTP_PORT, SMTP_SECURITY, "SMTP")?,
        ))
    }

    fn form_account(form: &Form, auth: Auth) -> Result<Account, (&'static str, String)> {
        let address = form.get(ADDRESS).trim().to_string();
        if !address.contains('@') {
            return Err((ADDRESS, t!("fill in the address")));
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

    /// Ctrl+S on the account form: adds a password account, or starts the browser sign-in.
    fn submit_account(&mut self, form: Box<Form>) {
        let mut form = form;
        Self::fill_from_address(&mut form);
        let back = |pane: &mut Self, mut form: Box<Form>, (label, problem): (&str, String)| {
            if let Some(i) = form
                .fields
                .iter()
                .position(|f| f.label == label && !f.hidden)
            {
                form.focus = i;
            }
            pane.warn(problem);
            if let Some(open) = pane.open_mut() {
                open.view = View::AddAccount(form);
            }
        };
        if account::is_gmail_address(form.get(ADDRESS)) {
            return back(
                self,
                form,
                (ADDRESS, t!("Adding Gmail accounts is not supported.")),
            );
        }
        if !form.get(ADDRESS).trim().contains('@') {
            return back(self, form, (ADDRESS, t!("fill in the address")));
        }
        if form.get(SIGN_IN) != MICROSOFT {
            let password = form.get(PASSWORD).to_string();
            if password.is_empty() {
                return back(self, form, (PASSWORD, t!("fill in the password")));
            }
            let auth = Auth::Password {
                password: Zeroizing::new(password),
            };
            match Self::form_account(&form, auth) {
                Ok(account) => self.add_account(account),
                Err(problem) => back(self, form, problem),
            }
            return;
        }
        if let Err(problem) = Self::form_account(
            &form,
            Auth::Password {
                password: Zeroizing::new(String::new()),
            },
        ) {
            return back(self, form, problem);
        }
        let provider = Provider::Microsoft;
        let id = match form.get(CLIENT_ID).trim() {
            "" => oauth::THUNDERBIRD_MICROSOFT.to_string(),
            id => id.to_string(),
        };
        let mut client = oauth::Client::new(provider, &id, None);
        client.endpoints.token = (self.endpoints)(provider).token;
        client.endpoints.authorize = (self.endpoints)(provider).authorize;
        let login = match form.get(LOGIN).trim() {
            "" => form.get(ADDRESS).trim().to_string(),
            l => l.to_string(),
        };
        let sign_in = match SignIn::start(client, &login) {
            Ok(s) => s,
            Err(e) => return back(self, form, (SIGN_IN, e.to_string())),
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
        let auth = Auth::OAuth2 {
            provider: Provider::Microsoft,
            client_id: form.get(CLIENT_ID).trim().to_string(),
            client_secret: None,
            refresh_token: refresh,
            access_token: tokens.access,
            expires_at: tokens.expires_at,
        };
        match Self::form_account(&form, auth) {
            Ok(account) => self.add_account(account),
            Err((_, problem)) => self.warn(problem),
        }
    }

    fn add_account(&mut self, account: Account) {
        if matches!(&self.state, State::Open(o) if o.vault.accounts.iter().any(|a|
            a.address.eq_ignore_ascii_case(&account.address)
                && robotou_mail::offline::Owner::from(a) != robotou_mail::offline::Owner::from(&account)))
        {
            self.forget_cached(&account);
        }
        let on_renewed = self.account_renewed_callback();
        let keyring = Arc::clone(&self.keyring);
        let generation = self.seen;
        let outcomes = self.agent_outcomes.clone();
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
            open.boxes[i] = Mailbox::for_part(
                Part::Whole,
                account.clone(),
                &open.vault,
                &keyring,
                generation,
            );
            open.current = i;
        } else {
            open.vault.accounts.push(account.clone());
            open.boxes.push(Mailbox::for_part(
                Part::Whole,
                account.clone(),
                &open.vault,
                &keyring,
                generation,
            ));
            open.current = open.boxes.len() - 1;
        }
        open.view = View::List;
        open.agent = MailAgentPanel::new_bound(
            open.vault.accounts.clone(),
            open.vault.path(),
            Some(on_renewed),
            keyring,
            generation,
            outcomes,
        );
        let microsoft = matches!(
            account.auth,
            Auth::OAuth2 {
                provider: Provider::Microsoft,
                ..
            }
        );
        if self.persist(Change::Put(Box::new(account))) {
            if let Some(open) = self.open_mut() {
                open.offer_calendar = microsoft;
            }
            self.say(t!("added {address}; connecting…", address));
        }
    }

    // ---- the list, reading and writing ----

    fn current(&mut self) -> Option<&mut Mailbox> {
        let open = self.open_mut()?;
        open.boxes.get_mut(open.current)
    }

    fn has_dirty_compose(&self) -> bool {
        matches!(&self.state, State::Open(open) if matches!(&open.view, View::Compose(compose) if Self::compose_dirty(compose)))
    }

    /// Fetches the selected message, then reads it or answers it.
    fn open_selected(&mut self, then: Then) {
        if self.has_dirty_compose() {
            self.warn(t!(
                "Save or discard the current draft before opening another message."
            ));
            return;
        }
        let Some(b) = self.current() else { return };
        let Some(uid) = b.selected().map(|m| m.uid) else {
            return;
        };
        b.opening = Some((uid, then));
        b.worker.send(Request::Read {
            folder: b.folder.clone(),
            uid_validity: Some(b.uid_validity),
            uid,
        });
        self.say(t!("opening…"));
    }

    fn compose(&mut self, account: usize, draft: Draft, back: Option<Box<Reading>>) {
        if self.has_dirty_compose() {
            self.warn(t!(
                "Save or discard the current draft before starting another draft."
            ));
            return;
        }
        let reply = draft.in_reply_to.is_some();
        let mut form = Form {
            fields: vec![
                FormField::text(TO, Field::line(&draft.to)),
                FormField::text(CC, Field::line(&draft.cc)),
                FormField::text(BCC, Field::line(&draft.bcc)),
                FormField::text(SUBJECT, Field::line(&draft.subject)),
                FormField::text(ATTACHMENTS, Field::paths("")),
                FormField::text(BODY, Field::lines(&draft.body)),
            ],
            focus: 0,
        };
        // A reply starts in the body, above the quote; a forward in To.
        if reply {
            form.focus = 5;
            if let Some(fields::FormField {
                value: fields::Value::Text(f),
                ..
            }) = form.field_mut(BODY)
            {
                f.home();
            }
        }
        let attachments_note =
            compose_attachments_note(&draft.attachments, &draft.inline_attachments);
        if let Some(field) = form.field_mut(ATTACHMENTS) {
            field.note = attachments_note;
        }
        if let Some(open) = self.open_mut() {
            let id = open.next_compose_id;
            open.next_compose_id = open.next_compose_id.saturating_add(1);
            open.view = View::Compose(Box::new(Compose {
                id,
                account,
                form,
                attachments: draft.attachments,
                inline_attachments: draft.inline_attachments,
                sending: false,
                ticket: None,
                countdown: None,
                saving_draft: false,
                in_reply_to: draft.in_reply_to,
                references: draft.references,
                back,
                local: Default::default(),
                draft_uid: None,
                scroll: 0,
                follow_caret: true,
                page_rows: 1,
            }));
            self.region = MailRegion::Content;
        }
    }

    fn compose_draft(compose: &Compose) -> Draft {
        Draft {
            to: compose.form.get(TO).to_string(),
            cc: compose.form.get(CC).to_string(),
            bcc: compose.form.get(BCC).to_string(),
            subject: compose.form.get(SUBJECT).to_string(),
            body: compose.form.get(BODY).to_string(),
            attachments: compose.attachments.clone(),
            inline_attachments: compose.inline_attachments.clone(),
            in_reply_to: compose.in_reply_to.clone(),
            references: compose.references.clone(),
        }
    }

    fn save_draft(&mut self) {
        self.checkpoint(true);
        let Some(open) = self.open_mut() else { return };
        let View::Compose(compose) = &mut open.view else {
            return;
        };
        if compose.saving_draft || compose.sending {
            return;
        }
        let account = compose.account;
        let compose_id = compose.id;
        let draft = Self::compose_draft(compose);
        let replace_uid = compose.draft_uid;
        let Some(mailbox) = open.boxes.get(account) else {
            return;
        };
        compose.local.saving = Some(compose.fingerprint());
        compose.saving_draft = true;
        open.pending_draft_saves.push_back((account, compose_id));
        let drafts_folder = mailbox
            .folder_with(Role::Drafts)
            .unwrap_or_else(|| "Drafts".to_string());
        if mailbox.worker.send(Request::SaveDraft {
            drafts_folder,
            draft,
            replace_uid,
        }) {
            Self::track_mutation(open, account, "save draft");
        }
        self.say(t!("saving draft…"));
    }

    fn send(&mut self) {
        self.send_mode(false);
    }
    fn send_mode(&mut self, now: bool) {
        self.checkpoint(true);
        let Some(open) = self.open_mut() else { return };
        let View::Compose(c) = &mut open.view else {
            return;
        };
        if c.sending {
            return;
        }
        let draft = Self::compose_draft(c);
        if let Err(e) = draft.recipients() {
            let e = e.to_string();
            self.warn(t!("not sent: {e}", e));
            return;
        }
        let account = c.account;
        if c.saving_draft {
            return;
        }
        let Some(b) = open.boxes.get(account) else {
            return;
        };
        let sent = b.folder_with(Role::Sent);
        let Some(ticket) = b.worker.submit(&draft, sent, now.then_some(0), None) else {
            self.warn(t!("Not queued. Check storage, addresses and attachments."));
            return;
        };
        c.ticket = Some(ticket);
        c.sending = true;
        Self::track_mutation(open, account, "send message");
        self.message = None;
    }

    fn delete_selected(
        &mut self,
        account: &str,
        folder: String,
        uid_validity: u32,
        uid: u32,
    ) -> bool {
        let Some(open) = self.open_mut() else {
            return false;
        };
        let Some(index) = open
            .vault
            .accounts
            .iter()
            .position(|candidate| candidate.address.eq_ignore_ascii_case(account))
        else {
            self.warn(t!("{account} is no longer in the mail vault", account));
            return false;
        };
        let Some(mailbox) = open.boxes.get(index) else {
            self.warn(t!("{account} is no longer in the mail vault", account));
            return false;
        };
        let trash = mailbox.folder_with(Role::Trash);
        let sent = mailbox.worker.send(Request::Delete {
            batch: None,
            folder,
            uid_validity,
            uids: vec![uid],
            trash,
        });
        if sent {
            Self::track_mutation(open, index, "delete messages");
        }
        sent
    }

    fn message_group(open: &Open) -> Option<MessageGroup> {
        let mut boxes = Vec::new();
        for (index, b) in open.boxes.iter().enumerate() {
            let keys = b.marked_keys();
            if !keys.is_empty() {
                boxes.push((index, b.marks.generation(), keys));
            }
        }
        if !boxes.is_empty() {
            return Some(MessageGroup {
                boxes,
                marked: true,
            });
        }
        let b = open.boxes.get(open.current)?;
        let message = b.selected()?;
        Some(MessageGroup {
            boxes: vec![(open.current, b.marks.generation(), vec![b.key(message.uid)])],
            marked: false,
        })
    }

    fn group_unchanged(open: &Open, group: &MessageGroup) -> bool {
        !group.marked
            || group.boxes.iter().all(|(index, generation, keys)| {
                open.boxes.get(*index).is_some_and(|b| {
                    b.marks.generation() == *generation && b.marked_keys() == *keys
                })
            })
    }

    fn start_delete_group(&mut self, group: MessageGroup) {
        let Some(open) = self.open_mut() else { return };
        if !Self::group_unchanged(open, &group) {
            self.warn(t!("marks changed; nothing was done"));
            return;
        }
        let batch = group.marked.then(|| {
            let id = open.next_bulk;
            open.next_bulk = open.next_bulk.wrapping_add(1).max(1);
            id
        });
        let mut pending = 0;
        let mut pending_actions = Vec::new();
        for (index, _, keys) in &group.boxes {
            let Some(b) = open.boxes.get(*index) else {
                continue;
            };
            let folder = keys[0].folder.clone();
            let uid_validity = keys[0].uid_validity;
            let uids = keys.iter().map(|key| key.uid).collect();
            let trash = b.folder_with(Role::Trash);
            if b.worker.send(Request::Delete {
                batch,
                folder,
                uid_validity,
                uids,
                trash,
            }) {
                pending += 1;
                let account = open.vault.accounts[*index].address.clone();
                if batch.is_some() {
                    pending_actions.push((*index, "delete messages".into(), account));
                } else {
                    Self::track_mutation(open, *index, "delete messages");
                }
            }
        }
        if let Some(batch) = batch {
            open.bulks.insert(
                batch,
                BulkResult {
                    pending,
                    pending_actions,
                    ..BulkResult::default()
                },
            );
        }
        self.say(t!("deleting…"));
    }

    fn start_move_group(&mut self, group: MessageGroup, to: String, spam: Option<bool>) {
        if group
            .boxes
            .iter()
            .flat_map(|(_, _, keys)| keys)
            .all(|key| key.folder == to)
        {
            self.warn(t!("the message is already in that folder"));
            return;
        }
        let Some(open) = self.open_mut() else { return };
        if !Self::group_unchanged(open, &group) {
            self.warn(t!("marks changed; nothing was done"));
            return;
        }
        let batch = group.marked.then(|| {
            let id = open.next_bulk;
            open.next_bulk = open.next_bulk.wrapping_add(1).max(1);
            id
        });
        let mut pending = 0;
        let mut pending_actions = Vec::new();
        for (index, _, keys) in &group.boxes {
            let Some(b) = open.boxes.get(*index) else {
                continue;
            };
            let folder = keys[0].folder.clone();
            let uid_validity = keys[0].uid_validity;
            let uids = keys.iter().map(|key| key.uid).collect();
            if b.worker.send(Request::Move {
                ensure_category: false,
                junk: spam.map(robotou_mail::junk::Classification::new),
                batch,
                folder,
                uid_validity,
                uids,
                to: to.clone(),
            }) {
                pending += 1;
                let account = open.vault.accounts[*index].address.clone();
                if batch.is_some() {
                    pending_actions.push((*index, "move messages".into(), account));
                } else {
                    Self::track_mutation(open, *index, "move messages");
                }
            }
        }
        if let Some(batch) = batch {
            open.bulks.insert(
                batch,
                BulkResult {
                    pending,
                    pending_actions,
                    ..BulkResult::default()
                },
            );
        }
        self.say(t!("moving…"));
    }

    fn toggle_flag(&mut self, flag: &str) {
        let Some(b) = self.current() else { return };
        let folder = b.folder.clone();
        let Some(uid) = b.selected().map(|message| message.uid) else {
            return;
        };
        let Some(m) = b.messages.iter_mut().find(|message| message.uid == uid) else {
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
        let request = Request::SetFlag {
            batch: None,
            folder,
            uid_validity: b.uid_validity,
            uids: vec![uid],
            flag: flag.to_string(),
            on,
        };
        if b.worker.send(request) {
            let index = self.open_mut().map(|open| open.current);
            if let Some(index) = index {
                if let Some(open) = self.open_mut() {
                    Self::track_mutation(open, index, "change message flags");
                }
            }
        }
    }

    fn toggle_marked_seen(&mut self) {
        let group = match &self.state {
            State::Open(open) => Self::message_group(open),
            _ => None,
        };
        let Some(group) = group.filter(|group| group.marked) else {
            self.toggle_flag("\\Seen");
            return;
        };
        let Some(open) = self.open_mut() else { return };
        if !Self::group_unchanged(open, &group) {
            self.warn(t!("marks changed; nothing was done"));
            return;
        }
        let batch = open.next_bulk;
        open.next_bulk = open.next_bulk.wrapping_add(1).max(1);
        let mut pending = 0;
        let mut pending_actions = Vec::new();
        for (index, _, keys) in &group.boxes {
            let Some(b) = open.boxes.get(*index) else {
                continue;
            };
            let folder = keys[0].folder.clone();
            let uid_validity = keys[0].uid_validity;
            for on in [true, false] {
                let uids: Vec<u32> = keys
                    .iter()
                    .filter_map(|key| {
                        b.messages
                            .iter()
                            .find(|m| m.uid == key.uid)
                            .filter(|m| !m.seen == on)
                            .map(|m| m.uid)
                    })
                    .collect();
                if !uids.is_empty()
                    && b.worker.send(Request::SetFlag {
                        batch: Some(batch),
                        folder: folder.clone(),
                        uid_validity,
                        uids,
                        flag: "\\Seen".into(),
                        on,
                    })
                {
                    pending += 1;
                    let account = open.vault.accounts[*index].address.clone();
                    pending_actions.push((*index, "change message flags".into(), account));
                }
            }
        }
        open.bulks.insert(
            batch,
            BulkResult {
                pending,
                pending_actions,
                ..BulkResult::default()
            },
        );
    }

    fn save_attachment(&mut self, reading: &mut Reading) {
        let Some((attachment, field)) = reading.save.take() else {
            return;
        };
        let path = expand_home(field.text.trim());
        let (bytes, default_name) = match attachment {
            Some(n) => {
                let Some(bytes) = message::attachment(&reading.raw, n) else {
                    self.warn(t!("no attachment {n}", n = n + 1));
                    return;
                };
                let name = reading
                    .message
                    .attachments
                    .get(n)
                    .map_or("attachment".into(), |a| safe_file_name(&a.name));
                (bytes, name)
            }
            None => (reading.raw.clone(), export_message_name(&reading.message)),
        };
        let path = if path.is_dir() {
            path.join(default_name)
        } else {
            path
        };
        if path.exists() {
            let p = path.display().to_string();
            self.warn(t!("{p} exists; choose another name", p));
            reading.save = Some((attachment, attachment_path_field(&p)));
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
        let yes = key.code == KeyCode::Char('y')
            || (matches!(
                confirm,
                Confirm::DeleteMessage { .. } | Confirm::DeleteMessages(_)
            ) && key.code == KeyCode::Delete
                && key.modifiers.is_empty()
                && key.kind == KeyEventKind::Press);
        match confirm {
            Confirm::DeleteMessage {
                account,
                folder,
                uid_validity,
                uid,
            } if yes => {
                if self.delete_selected(&account, folder, uid_validity, uid) {
                    if let Some(open) = self.open_mut() {
                        if matches!(open.view, View::Read(_)) {
                            open.view = View::List;
                        }
                    }
                    self.say(t!("deleting…"));
                }
            }
            Confirm::DeleteMessages(group) if yes => self.start_delete_group(group),
            Confirm::MoveMessages { to, group } if yes => self.start_move_group(group, to, None),
            Confirm::RemoveAccount(address) if yes => {
                let removed = self.open_mut().and_then(|open| {
                    let i = open
                        .vault
                        .accounts
                        .iter()
                        .position(|account| account.address.eq_ignore_ascii_case(&address))?;
                    let gone = open.vault.accounts.remove(i);
                    open.boxes.remove(i);
                    open.current = open.current.min(open.boxes.len().saturating_sub(1));
                    Some(gone)
                });
                if let Some(gone) = removed {
                    self.forget_cached(&gone);
                    self.persist(Change::Remove(gone.address.clone()));
                    self.say(t!("removed {address}", address = gone.address));
                } else {
                    self.warn(t!("that account is no longer in the mail vault"));
                }
            }
            Confirm::DeleteFolder { account, name, .. } if yes => {
                let sent =
                    self.open_mut().is_some_and(|open| {
                        let Some(index) =
                            open.vault.accounts.iter().position(|candidate| {
                                candidate.address.eq_ignore_ascii_case(&account)
                            })
                        else {
                            return false;
                        };
                        let sent = open.boxes.get(index).is_some_and(|mailbox| {
                            mailbox.worker.send(Request::DeleteFolder { name })
                        });
                        if sent {
                            Self::track_mutation(open, index, "delete folder");
                        }
                        sent
                    });
                if sent {
                    self.say(t!("deleting folder…"));
                } else {
                    self.warn(t!("that account is no longer in the mail vault"));
                }
            }
            Confirm::EmptyFolder { account, folder } if yes => {
                let sent = self.open_mut().is_some_and(|open| {
                    let Some(index) = open
                        .vault
                        .accounts
                        .iter()
                        .position(|candidate| candidate.address.eq_ignore_ascii_case(&account))
                    else {
                        return false;
                    };
                    let sent = open.boxes.get(index).is_some_and(|mailbox| {
                        mailbox.worker.send(Request::EmptyFolder { folder })
                    });
                    if sent {
                        Self::track_mutation(open, index, "empty folder");
                    }
                    sent
                });
                if sent {
                    self.say(t!("emptying folder…"));
                } else {
                    self.warn(t!("that account is no longer in the mail vault"));
                }
            }
            Confirm::Discard if yes => {
                let Some(open) = self.open_mut() else { return };
                if let View::Compose(c) = &mut open.view {
                    if open
                        .boxes
                        .get(c.account)
                        .is_some_and(|b| !c.finish_local(&b.worker))
                    {
                        self.warn(t!("Local draft unavailable or changed. Reopen the list."));
                        return;
                    }
                }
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
        let Some(open) = self.open_mut() else {
            return Handled::No;
        };
        if open.boxes.is_empty() {
            return match key.code {
                KeyCode::Char('B') => {
                    self.show_tools(false);
                    Handled::Yes
                }
                KeyCode::Char('A') | KeyCode::Enter => {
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
        if let Some(mut input) = open.boxes[current].search_input.take() {
            match key.code {
                KeyCode::Esc => {}
                KeyCode::Enter => {
                    open.boxes[current].search_filter.query = input.trim().to_string();
                    open.boxes[current].run_search();
                }
                KeyCode::Backspace => {
                    input.pop();
                    open.boxes[current].search_input = Some(input);
                }
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                {
                    input.push(c);
                    open.boxes[current].search_input = Some(input);
                }
                _ => open.boxes[current].search_input = Some(input),
            }
            return Handled::Yes;
        }
        let compose_dirty =
            matches!(&open.view, View::Compose(compose) if Self::compose_dirty(compose));
        let count = open.boxes[current].row_count();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if ctrl && key.code == KeyCode::Char('a') {
            for b in &mut open.boxes {
                b.marks.clear();
            }
            let b = &mut open.boxes[current];
            let keys = b.shown_keys();
            let anchor = b.selected().map(|m| b.key(m.uid));
            b.marks.set(keys, anchor);
            return Handled::Yes;
        }
        if shift && matches!(key.code, KeyCode::Up | KeyCode::Down) {
            let b = &mut open.boxes[current];
            let from = b.selected().map(|m| b.key(m.uid));
            b.cursor.handle_key(key, count);
            b.follow_selection = true;
            let to = b.selected().map(|m| b.key(m.uid));
            if let Some(to) = to {
                let from = from.unwrap_or_else(|| to.clone());
                let ordered = b.shown_keys();
                b.marks.anchored_range(&ordered, &from, &to);
            }
            if key.code == KeyCode::Down {
                b.older(false);
            }
            return Handled::Yes;
        }
        if open.boxes[current].cursor.handle_key(key, count) {
            open.boxes[current].follow_selection = true;
            if matches!(key.code, KeyCode::End | KeyCode::PageDown | KeyCode::Down) {
                open.boxes[current].older(false);
            }
            return Handled::Yes;
        }
        let find = robotou_core::keymap::control(key, 'f');
        if !find
            && key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Handled::No;
        }
        if compose_dirty
            && matches!(
                key.code,
                KeyCode::Enter | KeyCode::Char('r' | 'R' | 'f' | 'n' | 'F' | 'A' | 'X' | 'm')
            )
        {
            self.warn(t!(
                "Save or discard the current draft before leaving the composer."
            ));
            return Handled::Yes;
        }
        match key.code {
            KeyCode::Char('K') => self.show_contacts(),
            KeyCode::Char('U') => self.show_recovery(),
            KeyCode::Char('O') => self.show_offline(),
            KeyCode::Char('J' | 'H') => {
                if compose_dirty {
                    self.warn(t!(
                        "Save or discard the current draft before leaving the composer."
                    ));
                } else if let Some(group) = Self::message_group(open) {
                    self.classify_group(group, key.code == KeyCode::Char('J'));
                }
            }
            KeyCode::Char('B') => self.show_tools(false),
            KeyCode::Char('N') => self.quiet_hours(),
            _ if find => {
                let query = open.boxes[current].search_filter.query.clone();
                open.boxes[current].search_input = Some(query);
            }
            KeyCode::Char('!') | KeyCode::Char('*') | KeyCode::Char('@') => {
                let b = &mut open.boxes[current];
                match key.code {
                    KeyCode::Char('!') => {
                        b.search_filter.unread_only = !b.search_filter.unread_only
                    }
                    KeyCode::Char('*') => {
                        b.search_filter.starred_only = !b.search_filter.starred_only
                    }
                    KeyCode::Char('@') => {
                        b.search_filter.has_attachment = !b.search_filter.has_attachment
                    }
                    _ => unreachable!(),
                }
                b.run_search();
            }
            KeyCode::Char('T') => {
                let b = &mut open.boxes[current];
                b.threaded = !b.threaded;
                b.cursor = ListCursor::default();
            }
            KeyCode::Enter => self.open_selected(Then::Read),
            KeyCode::Char('C') => self.open_selected(Then::Categories),
            KeyCode::Char('r') => self.open_selected(Then::Reply),
            KeyCode::Char('R') => self.open_selected(Then::ReplyAll),
            KeyCode::Char('f') => self.open_selected(Then::Forward),
            KeyCode::Char('n') => self.compose(current, Draft::default(), None),
            KeyCode::Char(' ') => {
                let b = &mut open.boxes[current];
                if let Some(uid) = b.selected().map(|m| m.uid) {
                    b.marks.toggle(b.key(uid));
                }
                b.cursor.selected = (b.cursor.selected + 1).min(count.saturating_sub(1));
                b.follow_selection = true;
            }
            KeyCode::Delete => {
                let group = Self::message_group(open);
                if let Some(group) = group.filter(|group| group.marked) {
                    open.confirm = Some(Confirm::DeleteMessages(group));
                } else {
                    let b = &open.boxes[current];
                    if let Some(m) = b.selected() {
                        let account = open
                            .vault
                            .accounts
                            .get(current)
                            .map(|account| account.address.clone())
                            .unwrap_or_default();
                        open.confirm = Some(Confirm::DeleteMessage {
                            account,
                            folder: b.folder.clone(),
                            uid_validity: b.uid_validity,
                            uid: m.uid,
                        });
                    }
                }
            }
            KeyCode::Char('m') => {
                if let Some(group) = Self::message_group(open) {
                    let b = &open.boxes[current];
                    let cursor = ListCursor {
                        selected: b
                            .folders
                            .iter()
                            .position(|f| f.name == b.folder)
                            .unwrap_or(0),
                        ..ListCursor::default()
                    };
                    open.view = View::MoveFolders(cursor, group);
                    self.region = MailRegion::Content;
                }
            }
            KeyCode::Char('u') => self.toggle_marked_seen(),
            KeyCode::Esc if open.boxes[current].search_active => {
                let b = &mut open.boxes[current];
                b.search_filter = SearchFilter::default();
                b.search_active = false;
                b.search_truncated = false;
                b.search_approximate = false;
                b.refresh();
            }
            KeyCode::Esc if open.boxes.iter().any(|b| !b.marks.is_empty()) => {
                for b in &mut open.boxes {
                    b.marks.clear();
                }
            }
            KeyCode::Esc if matches!(open.view, View::Read(_)) => {
                self.region = MailRegion::Content;
            }
            KeyCode::Char('s') => self.toggle_flag("\\Flagged"),
            KeyCode::F(5) => {
                let b = &mut open.boxes[current];
                b.worker.send(Request::Folders);
                if b.search_active {
                    b.run_search();
                } else {
                    b.refresh();
                }
            }
            KeyCode::Char('M') => {
                let b = &mut open.boxes[current];
                if b.search_active {
                    return Handled::Yes;
                }
                if b.older_more {
                    if b.uid_validity == 0 {
                        self.warn(t!("Cannot load history without a mailbox identity"));
                    } else {
                        b.older(true);
                    }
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
                open.view = View::Folders(cursor, None);
                self.region = MailRegion::Content;
            }
            KeyCode::Tab => {
                open.current = (current + 1) % open.boxes.len();
            }
            KeyCode::BackTab => {
                open.current = (current + open.boxes.len() - 1) % open.boxes.len();
            }
            KeyCode::Char('A') => open.view = View::AddAccount(Box::new(Self::account_form())),
            KeyCode::Char('X') => {
                if let Some(account) = open.vault.accounts.get(current) {
                    open.confirm = Some(Confirm::RemoveAccount(account.address.clone()));
                }
            }
            KeyCode::Char('L') => self.lock_on_purpose(),
            _ => return Handled::No,
        }
        Handled::Yes
    }

    fn read_key(&mut self, mut reading: Box<Reading>, key: &KeyEvent) -> Handled {
        if reading.save.is_some() {
            let field_took = reading
                .save
                .as_mut()
                .is_some_and(|(_, field)| field.key(key));
            if !field_took {
                match key.code {
                    KeyCode::Enter => self.save_attachment(&mut reading),
                    KeyCode::Esc => reading.save = None,
                    _ => {}
                }
            }
            if let Some(open) = self.open_mut() {
                open.view = View::Read(reading);
            }
            return Handled::Yes;
        }
        if (key.code == KeyCode::Char('h') && key.modifiers.is_empty() && reading.can_toggle_body())
            || reading.layout.inline.scroll(key.code)
        {
            if key.code == KeyCode::Char('h') && key.kind == KeyEventKind::Press {
                reading.layout.inline.toggle();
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
        if matches!(key.code, KeyCode::Char('r' | 'R' | 'f' | 'e')) {
            reading.layout.inline.release();
        }
        let account = reading.account;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                if let Some(open) = self.open_mut() {
                    open.view = View::List;
                }
                self.region = MailRegion::List;
                return Handled::Yes;
            }
            KeyCode::Up => reading.scroll = reading.scroll.saturating_sub(1),
            KeyCode::Down => reading.scroll += 1,
            KeyCode::PageUp => reading.scroll = reading.scroll.saturating_sub(20),
            KeyCode::PageDown | KeyCode::Char(' ') => reading.scroll += 20,
            KeyCode::Home => reading.scroll = 0,
            KeyCode::End => {
                reading.scroll = reading
                    .layout
                    .inline
                    .text_last
                    .unwrap_or(reading.layout.body.len())
            }
            KeyCode::Char('J' | 'H' | 'U' | 'I' | 'C') if !ctrl => {
                let open = self.open_mut().unwrap();
                let identity = robotou_mail::offline::Identity {
                    folder: reading.folder.clone(),
                    epoch: reading.uid_validity,
                    uid: reading.uid,
                };
                let group = MessageGroup {
                    marked: false,
                    boxes: vec![(
                        account,
                        0,
                        vec![MailKey {
                            folder: reading.folder.clone(),
                            uid_validity: reading.uid_validity,
                            uid: reading.uid,
                        }],
                    )],
                };
                open.view = View::Read(reading);
                if key.code == KeyCode::Char('C') {
                    self.show_categories(account, identity);
                } else if key.code == KeyCode::Char('I') {
                    self.invitation_review(account, identity);
                } else if key.code == KeyCode::Char('U') {
                    self.unsubscribe_preview(account, identity);
                } else {
                    self.classify_group(group, key.code == KeyCode::Char('J'));
                }
                return Handled::Yes;
            }
            KeyCode::Char('P') if !ctrl => {
                self.keep_offline(&reading);
            }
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
            KeyCode::Char('e') => {
                let drafts = self
                    .open_mut()
                    .and_then(|open| open.boxes.get(account))
                    .is_some_and(|mailbox| {
                        mailbox.folder == reading.folder
                            && (mailbox.folder_with(Role::Drafts).as_deref()
                                == Some(reading.folder.as_str())
                                || reading.folder.eq_ignore_ascii_case("Drafts"))
                    });
                if drafts {
                    let addresses = |mailboxes: &[message::Mailbox]| {
                        mailboxes
                            .iter()
                            .map(message::Mailbox::shown)
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    let inline_attachments: Vec<robotou_mail::AttachmentData> = reading
                        .message
                        .attachments
                        .iter()
                        .enumerate()
                        .filter_map(|(idx, att)| {
                            let bytes = robotou_mail::message::attachment(&reading.raw, idx)?;
                            Some(robotou_mail::AttachmentData {
                                name: att.name.clone(),
                                mime: att.mime.clone(),
                                bytes,
                            })
                        })
                        .collect();
                    let draft = Draft {
                        to: addresses(&reading.message.to),
                        cc: addresses(&reading.message.cc),
                        bcc: addresses(&reading.message.bcc),
                        subject: reading.message.subject.clone(),
                        body: reading.message.text.clone(),
                        attachments: Vec::new(),
                        inline_attachments,
                        in_reply_to: reading.message.in_reply_to.clone(),
                        references: reading.message.references.clone(),
                    };
                    let draft_uid = Some((reading.uid_validity, reading.uid));
                    self.compose(account, draft, None);
                    if let Some(open) = self.open_mut() {
                        if let View::Compose(compose) = &mut open.view {
                            compose.draft_uid = draft_uid;
                        }
                    }
                    return Handled::Yes;
                }
            }
            KeyCode::Delete => {
                if let Some(open) = self.open_mut() {
                    let account = open
                        .vault
                        .accounts
                        .get(reading.account)
                        .map(|account| account.address.clone())
                        .unwrap_or_default();
                    open.confirm = Some(Confirm::DeleteMessage {
                        account,
                        folder: reading.folder.clone(),
                        uid_validity: reading.uid_validity,
                        uid: reading.uid,
                    });
                }
            }
            KeyCode::Char('o' | 'O') if !ctrl => {
                if let Some(open) = self.open_mut() {
                    open.view = View::Read(reading);
                }
                if key.kind == KeyEventKind::Press {
                    self.request_page();
                }
                return Handled::Yes;
            }
            KeyCode::Char('v') => {
                let dir = std::env::var_os("HOME")
                    .map(|home| PathBuf::from(home).join("Downloads"))
                    .filter(|path| path.is_dir())
                    .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
                let name = export_message_name(&reading.message);
                reading.save = Some((
                    None,
                    attachment_path_field(&dir.join(name).display().to_string()),
                ));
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
                    reading.save = Some((
                        Some(0),
                        attachment_path_field(&dir.join(name).display().to_string()),
                    ));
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
                        reading.save =
                            Some((Some(n), attachment_path_field(&path.display().to_string())));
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

    fn compose_contacts(c: &mut Compose, boxes: &[Mailbox]) {
        if let Some(book) = boxes.get(c.account).and_then(|b| b.worker.contacts()) {
            let contacts = book.snapshot();
            for label in [TO, CC, BCC] {
                if let Some(FormField {
                    value: fields::Value::Text(field),
                    ..
                }) = c.form.field_mut(label)
                {
                    field.set_contacts(contacts.clone());
                }
            }
        } else if let Some(r) = c.back.as_ref().filter(|r| r.account == c.account) {
            // Standalone workers have no vault. Keep reply context in memory.
            let values: Vec<_> = r
                .message
                .from
                .iter()
                .chain(&r.message.to)
                .chain(&r.message.cc)
                .chain(&r.message.reply_to)
                .map(message::Mailbox::shown)
                .collect();
            for label in [TO, CC, BCC] {
                c.form.set_values(label, values.clone(), true);
            }
        }
    }

    fn account_defaults(form: &mut Form) {
        let domains = [
            "outlook.com",
            "icloud.com",
            "yahoo.com",
            "fastmail.com",
            "qq.com",
            "163.com",
            "aliyun.com",
        ];
        let presets: Vec<_> = domains
            .iter()
            .filter_map(|domain| account::preset(&format!("x@{domain}")))
            .collect();
        form.set_values(
            IMAP_HOST,
            presets.iter().map(|preset| preset.imap.host.clone()),
            false,
        );
        form.set_values(
            IMAP_PORT,
            presets.iter().map(|preset| preset.imap.port.to_string()),
            false,
        );
        form.set_values(
            SMTP_HOST,
            presets.iter().map(|preset| preset.smtp.host.clone()),
            false,
        );
        form.set_values(
            SMTP_PORT,
            presets.iter().map(|preset| preset.smtp.port.to_string()),
            false,
        );
        form.set_values(CLIENT_ID, [oauth::THUNDERBIRD_MICROSOFT.to_string()], false);
    }

    fn open_key(&mut self, key: &KeyEvent) -> Handled {
        let panel = self.part == Part::Panel;
        let list_focused = self.region == MailRegion::List;
        let list_measured = self.whole_layout.list.width > 0;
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
        if !panel
            && list_focused
            && list_measured
            && matches!(open.view, View::Read(_) | View::Compose(_))
            && !(submit && matches!(open.view, View::Compose(_)))
        {
            return self.list_key(key);
        }
        match std::mem::replace(&mut open.view, View::List) {
            View::List => self.list_key(key),
            View::Folders(mut cursor, mut prompt) => {
                let current = open.current;
                let Some(b) = open.boxes.get_mut(current) else {
                    return Handled::Yes;
                };
                if let Some(folder_prompt) = &mut prompt {
                    let text = match folder_prompt {
                        FolderPrompt::New(text) => text,
                        FolderPrompt::Rename { to, .. } => to,
                    };
                    match key.code {
                        KeyCode::Esc => prompt = None,
                        KeyCode::Backspace => {
                            text.pop();
                        }
                        KeyCode::Char(c)
                            if !key
                                .modifiers
                                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                        {
                            text.push(c);
                        }
                        KeyCode::Enter if !text.trim().is_empty() => {
                            let (request, action_kind) = match folder_prompt {
                                FolderPrompt::New(name) => (
                                    Request::CreateFolder {
                                        name: name.trim().to_string(),
                                    },
                                    "create folder",
                                ),
                                FolderPrompt::Rename { from, to } => (
                                    Request::RenameFolder {
                                        from: from.clone(),
                                        to: to.trim().to_string(),
                                    },
                                    "rename folder",
                                ),
                            };
                            if b.worker.send(request) {
                                Self::track_mutation(open, current, action_kind);
                            }
                            prompt = None;
                        }
                        _ => {}
                    }
                    open.view = View::Folders(cursor, prompt);
                    return Handled::Yes;
                }
                if cursor.handle_key(key, b.folders.len()) && key.code != KeyCode::Enter {
                    open.view = View::Folders(cursor, None);
                    return Handled::Yes;
                }
                match key.code {
                    KeyCode::Enter => {
                        if let Some(f) = b.folders.get(cursor.selected) {
                            let name = f.name.clone();
                            b.go_to(&name);
                        }
                        self.region = MailRegion::List;
                    }
                    KeyCode::Char('J') => {
                        if let Some(f) = b.folders.get(cursor.selected) {
                            let name = f.name.clone();
                            self.map_junk(current, name);
                        }
                    }
                    KeyCode::Char('n' | 'N') => {
                        let prefix = if key.code == KeyCode::Char('N') {
                            let Some(folder) = b.folders.get(cursor.selected) else {
                                return Handled::Yes;
                            };
                            let Some(delimiter) = folder.delimiter.as_deref() else {
                                self.warn(t!("this server does not support nested folders here"));
                                return Handled::Yes;
                            };
                            format!("{}{delimiter}", folder.name)
                        } else {
                            String::new()
                        };
                        open.view = View::Folders(cursor, Some(FolderPrompt::New(prefix)));
                    }
                    KeyCode::Char('m') => {
                        if let Some(folder) = b.folders.get(cursor.selected) {
                            if folder.role == Some(Role::Inbox)
                                || (folder.special_use
                                    && matches!(
                                        folder.role,
                                        Some(Role::Sent | Role::Drafts | Role::Trash)
                                    ))
                            {
                                self.warn(t!("special-use folders cannot be renamed"));
                            } else {
                                open.view = View::Folders(
                                    cursor,
                                    Some(FolderPrompt::Rename {
                                        from: folder.name.clone(),
                                        to: folder.name.clone(),
                                    }),
                                );
                            }
                        }
                    }
                    KeyCode::Delete => {
                        if let Some(folder) = b.folders.get(cursor.selected) {
                            if folder.role == Some(Role::Inbox)
                                || (folder.special_use
                                    && matches!(
                                        folder.role,
                                        Some(Role::Sent | Role::Drafts | Role::Trash)
                                    ))
                            {
                                self.warn(t!("special-use folders cannot be deleted"));
                            } else {
                                if let Some(account) = open.vault.accounts.get(current) {
                                    open.confirm = Some(Confirm::DeleteFolder {
                                        account: account.address.clone(),
                                        name: folder.name.clone(),
                                        count: (folder.name == b.folder).then_some(b.total),
                                    });
                                }
                                open.view = View::Folders(cursor, None);
                            }
                        }
                    }
                    KeyCode::Char('E') => {
                        if let Some(folder) = b.folders.get(cursor.selected) {
                            let allowed = matches!(folder.role, Some(Role::Trash | Role::Junk))
                                || ["trash", "junk", "spam"]
                                    .iter()
                                    .any(|name| folder.name.eq_ignore_ascii_case(name));
                            if allowed {
                                if let Some(account) = open.vault.accounts.get(current) {
                                    open.confirm = Some(Confirm::EmptyFolder {
                                        account: account.address.clone(),
                                        folder: folder.name.clone(),
                                    });
                                }
                                open.view = View::Folders(cursor, None);
                            } else {
                                self.warn(t!("only Trash or Junk folders can be emptied"));
                            }
                        }
                    }
                    KeyCode::Esc => self.region = MailRegion::List,
                    _ => open.view = View::Folders(cursor, None),
                }
                Handled::Yes
            }
            View::MoveFolders(mut cursor, group) => {
                let current = open.current;
                let Some(b) = open.boxes.get(current) else {
                    return Handled::Yes;
                };
                if cursor.handle_key(key, b.folders.len()) && key.code != KeyCode::Enter {
                    open.view = View::MoveFolders(cursor, group);
                    return Handled::Yes;
                }
                match key.code {
                    KeyCode::Enter => {
                        if let Some(folder) = b.folders.get(cursor.selected) {
                            open.confirm = Some(Confirm::MoveMessages {
                                to: folder.name.clone(),
                                group,
                            });
                        }
                        self.region = MailRegion::List;
                    }
                    KeyCode::Esc => self.region = MailRegion::List,
                    _ => open.view = View::MoveFolders(cursor, group),
                }
                Handled::Yes
            }
            View::Read(reading) => self.read_key(reading, key),
            View::Compose(mut c) => {
                Self::compose_contacts(&mut c, &open.boxes);
                // With marked files, Enter and Esc go to the attachment handling below.
                let marking = c
                    .form
                    .focused_text_mut()
                    .is_some_and(|field| field.suggestions.marked_len() > 0);
                if !c.sending && !marking && c.form.focused_suggestions_open() && c.form.key(key) {
                    c.follow_caret = true;
                    open.view = View::Compose(c);
                    return Handled::Yes;
                }
                if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                    if key.code == KeyCode::PageUp {
                        c.scroll = c.scroll.saturating_sub(c.page_rows);
                    } else {
                        c.scroll = c.scroll.saturating_add(c.page_rows);
                    }
                    c.follow_caret = false;
                    open.view = View::Compose(c);
                } else if key.code == KeyCode::Esc && marking {
                    c.form.key(key);
                    open.view = View::Compose(c);
                } else if c.sending && matches!(key.code, KeyCode::Char('z')) {
                    open.view = View::Compose(c);
                    self.undo_send();
                } else if !c.sending
                    && matches!(key.code, KeyCode::F(3) | KeyCode::F(7) | KeyCode::F(8))
                {
                    open.view = View::Compose(c);
                    self.show_tools(key.code != KeyCode::F(3));
                    if key.code == KeyCode::F(7) {
                        if let Some(v) = &mut self.outgoing {
                            v.when(None);
                        }
                    }
                } else if key.code == KeyCode::F(4) {
                    open.view = View::Compose(c);
                    self.save_local();
                } else if key.code == KeyCode::Char('s')
                    && key.modifiers.contains(KeyModifiers::CONTROL)
                {
                    open.view = View::Compose(c);
                    self.save_draft();
                } else if submit {
                    open.view = View::Compose(c);
                    self.send();
                } else if key.code == KeyCode::Esc && c.sending {
                    // Stay until the server answers: a failed message is kept to try again.
                    open.view = View::Compose(c);
                } else if key.code == KeyCode::Esc {
                    let dirty = Self::compose_dirty(&c);
                    open.view = View::Compose(c);
                    if !dirty {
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
                        let attachment_field = c.form.focused_label() == ATTACHMENTS;
                        if c.form.key(key) {
                            c.follow_caret = true;
                        }
                        let (mut paths, accepted_folder): (Vec<String>, bool) = c
                            .form
                            .focused_text_mut()
                            .map(|field| {
                                (
                                    field
                                        .suggestions
                                        .take_accepted_files()
                                        .into_iter()
                                        .map(|candidate| candidate.value)
                                        .collect(),
                                    field.take_accepted_folder(),
                                )
                            })
                            .unwrap_or_default();
                        if attachment_field
                            && key.code == KeyCode::Enter
                            && paths.is_empty()
                            && !accepted_folder
                        {
                            let typed = c.form.get(ATTACHMENTS).trim().to_string();
                            if !typed.is_empty() {
                                paths.push(typed);
                            }
                        }
                        if !paths.is_empty() {
                            if let Some(field) = c.form.focused_text_mut() {
                                field.set("");
                            }
                            let problem = add_compose_attachments(&mut c, paths);
                            open.view = View::Compose(c);
                            if let Some(problem) = problem {
                                self.warn(problem);
                            }
                            return Handled::Yes;
                        }
                    }
                    open.view = View::Compose(c);
                }
                Handled::Yes
            }
            View::AddAccount(mut form) => {
                let contacts: Vec<_> = open
                    .vault
                    .accounts
                    .iter()
                    .map(|a| a.address.clone())
                    .collect();
                form.set_values(ADDRESS, contacts.clone(), false);
                let mut logins = contacts;
                let address = form.get(ADDRESS).trim();
                if !address.is_empty() {
                    logins.push(address.to_string());
                }
                form.set_values(LOGIN, logins, false);
                Self::account_defaults(&mut form);
                if form.focused_suggestions_open() && form.key(key) {
                    open.view = View::AddAccount(form);
                    return Handled::Yes;
                }
                if submit {
                    self.submit_account(form);
                    return Handled::Yes;
                }
                if key.code == KeyCode::Esc {
                    self.message = None;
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
            (KeyCode::Char('n'), _) => match address {
                Some(address) => self.ask("mail.compose", vec![address]),
                None => self.warn(t!("choose an account first")),
            },
            (KeyCode::Char('X'), Some(Node::Account(i) | Node::Folder(i, _))) => {
                if let Some(account) = open.vault.accounts.get(*i) {
                    open.confirm = Some(Confirm::RemoveAccount(account.address.clone()));
                }
            }
            (KeyCode::F(5), _) => {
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
                    Line::raw(format!("    {shown}{}", open.boxes[*i].count_suffix(name)))
                }
                Node::Add => Line::styled(format!("+ {}", tr("add account")), dim),
            });
        }
        Some(first + self.tree.selected.min(nodes.len().saturating_sub(1)))
    }

    // ---- replies from the accounts' threads ----

    fn bulk_reply(&mut self, index: usize, request: &Request, outcome: BulkReplyOutcome) -> bool {
        let retained_outcomes = self.agent_outcomes.clone();
        let (batch, folder, uid_validity, uids, flag) = match request {
            Request::Delete {
                batch: Some(batch),
                folder,
                uid_validity,
                uids,
                ..
            }
            | Request::Move {
                batch: Some(batch),
                folder,
                uid_validity,
                uids,
                ..
            } => (*batch, folder, *uid_validity, uids, None),
            Request::SetFlag {
                batch: Some(batch),
                folder,
                uid_validity,
                uids,
                flag,
                on,
            } => (
                *batch,
                folder,
                *uid_validity,
                uids,
                Some((flag.as_str(), *on)),
            ),
            _ => return false,
        };
        let Some(open) = self.open_mut() else {
            return true;
        };
        let Some(bulk) = open.bulks.get_mut(&batch) else {
            return true;
        };
        bulk.pending = bulk.pending.saturating_sub(1);
        if let Some(at) = bulk
            .pending_actions
            .iter()
            .position(|(account_index, _, _)| *account_index == index)
        {
            let (_, action_kind, account) = &bulk.pending_actions[at];
            if matches!(outcome, BulkReplyOutcome::Unknown) {
                retained_outcomes.retain_external(
                    action_kind.clone(),
                    account.clone(),
                    crate::agent::MutationOutcomeCode::Unknown,
                );
            }
            bulk.pending_actions.remove(at);
        }
        match outcome {
            BulkReplyOutcome::Failed(error) => {
                bulk.failed += uids.len();
                bulk.first_error.get_or_insert(error);
            }
            BulkReplyOutcome::Unknown => bulk.uncertain += uids.len(),
            BulkReplyOutcome::Succeeded => {
                bulk.done += uids.len();
                if let Some(b) = open.boxes.get_mut(index) {
                    if b.folder == *folder && b.uid_validity == uid_validity {
                        if let Some((flag, on)) = flag {
                            for message in &mut b.messages {
                                if uids.contains(&message.uid) {
                                    match flag {
                                        "\\Seen" => message.seen = on,
                                        "\\Flagged" => message.flagged = on,
                                        _ => {}
                                    }
                                }
                            }
                        } else {
                            b.messages.retain(|m| !uids.contains(&m.uid));
                            b.total = b.total.saturating_sub(uids.len() as u32);
                            b.cursor.clamp(b.messages.len());
                        }
                    }
                    b.marks.retain(|key| {
                        key.folder != *folder
                            || key.uid_validity != uid_validity
                            || !uids.contains(&key.uid)
                    });
                }
            }
        }
        if bulk.pending == 0 {
            let bulk = open.bulks.remove(&batch).expect("the bulk action exists");
            let mut text = if bulk.uncertain == 0 {
                t!(
                    "{done} done, {failed} not done",
                    done = bulk.done,
                    failed = bulk.failed
                )
            } else {
                t!(
                    "{done} done, {failed} not done, {uncertain} unknown",
                    done = bulk.done,
                    failed = bulk.failed,
                    uncertain = bulk.uncertain
                )
            };
            if bulk.done > 0 {
                if let Request::Move {
                    junk: Some(mode), ..
                } = request
                {
                    text.push_str(" · ");
                    text.push_str(if mode.keywords {
                        tr("Moved and updated the Junk keyword.")
                    } else {
                        tr("Moved. Junk keyword update unavailable.")
                    });
                }
            }
            if let Some(error) = bulk.first_error {
                text.push_str(": ");
                text.push_str(&error);
            }
            self.message = Some((text, bulk.failed > 0 || bulk.uncertain > 0));
        }
        true
    }

    fn take_reply(&mut self, index: usize, reply: Reply) {
        if reply.changes_inbox_count()
            || matches!(&reply,Reply::Failed{error,..} if error.is_connection() || matches!(error,MailError::MailboxChanged))
        {
            if let Some(b) = self.open_mut().and_then(|o| o.boxes.get_mut(index)) {
                b.inbox.unread = None;
            }
        }
        let reply = match reply {
            Reply::InboxCount { epoch, unread } => {
                if let Some(b) = self.open_mut().and_then(|o| o.boxes.get_mut(index)) {
                    b.inbox.unread = b.inbox.high.filter(|(v, _)| *v == epoch).map(|_| unread);
                }
                return;
            }
            Reply::Inbox {
                folder,
                messages,
                total,
                uid_validity,
                unread,
                push,
            } => {
                let Some(b) = self.open_mut().and_then(|o| o.boxes.get_mut(index)) else {
                    return;
                };
                if push && !b.worker.watching() {
                    return;
                }
                let apply = !push
                    || (b.folder == folder
                        && !b.loading
                        && !b.search_active
                        && b.search_input.is_none());
                let arrivals = b
                    .inbox
                    .observe(&b.worker, uid_validity, &messages, total, unread);
                self.announce(arrivals);
                let page = Reply::List {
                    folder,
                    messages,
                    total,
                    uid_validity,
                };
                if !apply {
                    self.cache_reply(index, &page);
                    return;
                }
                page
            }
            other => other,
        };
        self.cache_reply(index, &reply);
        match &reply {
            Reply::Done(request)
                if self.bulk_reply(index, request, BulkReplyOutcome::Succeeded) =>
            {
                return
            }
            Reply::Failed { request, error }
                if matches!(error, MailError::UnknownOutcome { .. })
                    && self.bulk_reply(index, request, BulkReplyOutcome::Unknown) =>
            {
                if let Some(open) = self.open_mut() {
                    if let Some(b) = open.boxes.get_mut(index) {
                        b.worker.send(Request::Folders);
                        b.refresh();
                    }
                }
                let batch_pending = request_batch_id(request).is_some_and(|batch| {
                    self.open_mut()
                        .is_some_and(|open| open.bulks.contains_key(&batch))
                });
                if batch_pending {
                    self.warn(t!(
                        "The server may have completed this action, but its acknowledgement was lost. Refresh before trying again."
                    ));
                }
                return;
            }
            Reply::Failed { request, error }
                if self.bulk_reply(
                    index,
                    request,
                    BulkReplyOutcome::Failed(mail_error_text(error)),
                ) =>
            {
                return
            }
            _ => {}
        }
        let retained_outcomes = self.agent_outcomes.clone();
        let settled_kind = match &reply {
            Reply::Done(request) | Reply::Failed { request, .. } => request_action_kind(request),
            _ => None,
        };
        let Some(open) = self.open_mut() else { return };
        let account_address = open
            .vault
            .accounts
            .get(index)
            .map(|account| account.address.clone())
            .unwrap_or_default();
        if matches!(
            &reply,
            Reply::Sent {
                not_kept: Some(MailError::UnknownOutcome { .. })
            }
        ) {
            retained_outcomes.retain_external_with_copy(
                "send message",
                account_address.clone(),
                crate::agent::MutationOutcomeCode::Succeeded,
                Some(crate::agent::MailCopyOutcome::Unknown),
            );
        }
        if let Some(action_kind) = settled_kind {
            if let Some(at) = open.pending_mutations.iter().position(|pending| {
                pending.account_index == index && pending.action_kind == action_kind
            }) {
                open.pending_mutations.remove(at);
            }
        }
        let Some(b) = open.boxes.get_mut(index) else {
            return;
        };
        match reply {
            Reply::Inbox { .. } | Reply::InboxCount { .. } => unreachable!("normalized above"),
            Reply::Older {
                folder,
                epoch,
                before,
                id,
                messages,
                total,
                more,
            } => {
                if b.older_pending != Some(id) {
                    return;
                }
                b.older_pending = None;
                if b.folder != folder
                    || b.uid_validity != epoch
                    || b.search_active
                    || b.messages.last().map(|m| m.uid) != Some(before)
                {
                    return;
                }
                let selected = b.selected().map(|m| m.uid);
                b.messages.extend(messages);
                b.total = total;
                b.older_more = more;
                if let Some(at) = selected.and_then(|uid| b.index_of(uid)) {
                    b.cursor.selected = at;
                }
            }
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
                uid_validity,
            } => {
                if b.is_drafts_folder(&folder) && uid_validity != 0 {
                    b.drafts_uid_validity = Some(uid_validity);
                }
                if folder == b.folder && !b.search_active {
                    b.startup = None;
                    b.cached.clear();
                    let old_validity = b.uid_validity;
                    let selected_uid = b.selected().map(|message| message.uid);
                    let validity_changed =
                        old_validity != 0 && uid_validity != 0 && old_validity != uid_validity;
                    let mut reader_closed = false;

                    let top = b.messages.get(b.cursor.top).map(|m| m.uid);
                    let mut head = messages;
                    // Only splice a verified overlap. A disjoint page could
                    // hide a gap, so start a new cursor rather than skip mail.
                    let overlap = head
                        .last()
                        .and_then(|last| b.messages.iter().position(|m| m.uid == last.uid));
                    if let Some(at) = overlap.filter(|_| {
                        !b.loading
                            && uid_validity != 0
                            && !validity_changed
                            && total as usize > head.len()
                    }) {
                        head.extend(b.messages.drain(at + 1..));
                    } else {
                        b.older_pending = None;
                    }
                    b.older_more =
                        head.len() < (total as usize) && head.last().is_some_and(|m| m.uid > 1);
                    b.messages = head;
                    if !b.follow_selection && !b.threaded {
                        if let Some(at) = top.and_then(|uid| b.index_of(uid)) {
                            b.cursor.top = at;
                        }
                    }
                    b.total = total;
                    b.uid_validity = uid_validity;
                    b.loading = false;
                    if validity_changed {
                        b.cursor = ListCursor::default();
                        b.marks.clear();
                        b.opening = None;
                        if matches!(&open.view, View::Read(reading) if reading.account == index && reading.folder == folder && reading.uid_validity == old_validity)
                        {
                            open.view = View::List;
                            reader_closed = true;
                        }
                    } else if let Some(uid) = selected_uid {
                        b.cursor.selected = b.index_of(uid).unwrap_or(b.cursor.selected);
                    }
                    let row_count = b.row_count();
                    b.cursor.clamp(row_count);
                    let existing: HashSet<MailKey> = b.shown_keys().into_iter().collect();
                    b.marks.retain(|key| existing.contains(key));
                    if reader_closed {
                        self.warn(t!(
                            "The mailbox identity changed; the previous reader was closed."
                        ));
                    }
                }
            }
            Reply::Search {
                folder,
                filter,
                messages,
                total,
                uid_validity,
                truncated,
                ..
            } => {
                if b.is_drafts_folder(&folder) && uid_validity != 0 {
                    b.drafts_uid_validity = Some(uid_validity);
                }
                if folder == b.folder && filter == b.search_filter {
                    b.messages = messages;
                    b.total = total;
                    b.uid_validity = uid_validity;
                    b.loading = false;
                    b.search_active = !filter.is_empty();
                    b.search_approximate = truncated;
                    b.search_truncated = total as usize > b.messages.len();
                    b.cursor = ListCursor::default();
                }
            }
            Reply::Read {
                folder,
                uid_validity,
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
                // A list activation may replace the existing reader, but never a composer/form.
                if !matches!(open.view, View::List | View::Read(_)) {
                    return;
                }
                let me = open
                    .vault
                    .accounts
                    .get(index)
                    .map(|a| a.address.clone())
                    .unwrap_or_default();
                let invitation = b
                    .worker
                    .local()
                    .and_then(|l| l.invitation(&raw))
                    .map(|card| {
                        let kind = if card.event.as_ref().is_some_and(|e| e.canceled) {
                            t!("Canceled meeting")
                        } else {
                            t!("Calendar invitation")
                        };
                        let title = card
                            .event
                            .map_or_else(String::new, |e| format!("{} · {}", e.title, e.start));
                        format!("I · {kind} · {}", fit(&title, 80).trim_end())
                    });
                let category = b
                    .worker
                    .local()
                    .and_then(|l| l.categories(&folder, &raw, None))
                    .and_then(|p| {
                        if let Some(label) = p.category() {
                            if let Some(row) = b.messages.iter_mut().find(|m| m.uid == uid) {
                                row.category = Some(label.to_owned());
                            }
                        }
                        outgoing::categories::badge(&p)
                    });
                let reading = Box::new(Reading {
                    has_page: robotou_mail::page::has_html(&raw),
                    account: index,
                    folder,
                    uid_validity: uid_validity.unwrap_or(b.uid_validity),
                    uid,
                    raw,
                    message,
                    scroll: 0,
                    layout: ReadingLayout {
                        invitation,
                        category,
                        ..Default::default()
                    },
                    save: None,
                });
                self.message = None;
                match then {
                    Then::Read | Then::Categories => {
                        if let Some(open) = self.open_mut() {
                            if matches!(open.view, View::List | View::Read(_)) {
                                let identity = robotou_mail::offline::Identity {
                                    folder: reading.folder.clone(),
                                    epoch: reading.uid_validity,
                                    uid,
                                };
                                open.view = View::Read(reading);
                                self.region = MailRegion::Content;
                                if then == Then::Categories {
                                    self.show_categories(index, identity);
                                }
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
            Reply::Done(request) => match request {
                Request::Delete {
                    uids,
                    trash,
                    folder,
                    uid_validity,
                    ..
                } => {
                    if b.folder == folder && b.uid_validity == uid_validity {
                        b.messages.retain(|m| !uids.contains(&m.uid));
                        b.total = b.total.saturating_sub(uids.len() as u32);
                        b.cursor.clamp(b.messages.len());
                    }
                    let moved = trash.is_some_and(|t| t != folder);
                    self.say(if moved {
                        t!("moved to the trash")
                    } else {
                        t!("deleted")
                    });
                }
                Request::Move {
                    ensure_category,
                    junk,
                    folder,
                    uid_validity,
                    uids,
                    ..
                } => {
                    if b.folder == folder && b.uid_validity == uid_validity {
                        b.messages.retain(|m| !uids.contains(&m.uid));
                        b.total = b.total.saturating_sub(uids.len() as u32);
                        b.cursor.clamp(b.messages.len());
                    }
                    if ensure_category {
                        b.worker.send(Request::Folders);
                    }
                    self.say(match junk {
                        Some(mode) if mode.keywords => t!("Moved and updated the Junk keyword."),
                        Some(_) => t!("Moved. Junk keyword update unavailable."),
                        _ => t!("moved"),
                    });
                }
                Request::CreateFolder { .. }
                | Request::RenameFolder { .. }
                | Request::DeleteFolder { .. } => {
                    b.worker.send(Request::Folders);
                    self.say(t!("folders updated"));
                }
                _ => {}
            },
            Reply::DraftSaved {
                folder,
                uid_validity,
                uid,
            } => {
                if let Some(at) = open.pending_mutations.iter().position(|pending| {
                    pending.account_index == index && pending.action_kind == "save draft"
                }) {
                    open.pending_mutations.remove(at);
                }
                if let Some(v) = uid_validity.filter(|&v| v != 0) {
                    b.drafts_uid_validity = Some(v);
                }
                let resolved_validity = uid_validity
                    .filter(|&v| v != 0)
                    .or(b.drafts_uid_validity)
                    .or_else(|| {
                        (b.folder == folder && b.uid_validity != 0).then_some(b.uid_validity)
                    })
                    .unwrap_or(0);
                let mut local_failed = false;
                let saved_compose_id = open
                    .pending_draft_saves
                    .iter()
                    .position(|(acc, _)| *acc == index)
                    .and_then(|pos| open.pending_draft_saves.remove(pos))
                    .map(|(_, id)| id);
                if let View::Compose(compose) = &mut open.view {
                    if compose.account == index
                        && saved_compose_id.is_some_and(|id| id == compose.id)
                    {
                        compose.saving_draft = false;
                        if compose.local.saving.take() == Some(compose.fingerprint())
                            && compose.checkpoint_current()
                        {
                            local_failed = !compose.finish_local(&b.worker);
                        }
                        if let Some(uid) = uid {
                            compose.draft_uid = Some((resolved_validity, uid));
                        }
                    }
                }
                if b.folder == folder {
                    b.refresh();
                }
                if local_failed {
                    self.warn(t!(
                        "Mailbox updated, but the local recovery copy could not be removed."
                    ));
                } else {
                    self.say(t!("Draft saved"));
                }
            }
            Reply::FolderEmptied { folder, removed } => {
                if let Some(at) = open.pending_mutations.iter().position(|pending| {
                    pending.account_index == index && pending.action_kind == "empty folder"
                }) {
                    open.pending_mutations.remove(at);
                }
                b.worker.send(Request::Folders);
                if b.folder == folder {
                    b.refresh();
                }
                self.say(t!("Emptied {count} messages", count = removed));
            }
            Reply::Sent { not_kept } => {
                if let Some(at) = open.pending_mutations.iter().position(|pending| {
                    pending.account_index == index && pending.action_kind == "send message"
                }) {
                    open.pending_mutations.remove(at);
                }
                let mut local_failed = false;
                if matches!(&open.view, View::Compose(c) if c.account==index && c.sending) {
                    if let View::Compose(mut c) = std::mem::replace(&mut open.view, View::List) {
                        local_failed = !c.finish_local(&b.worker);
                        if let Some(r) = c.back {
                            open.view = View::Read(r);
                        }
                    }
                }
                match not_kept {
                    None if local_failed => self.warn(t!(
                        "Mailbox updated, but the local recovery copy could not be removed."
                    )),
                    None => self.say(t!("sent")),
                    Some(MailError::UnknownOutcome { .. }) => {
                        b.worker.send(Request::Folders);
                        self.warn(t!(
                            "Sent, but whether a copy was kept in Sent is unknown. Refresh Sent before trying to save another copy."
                        ));
                    }
                    Some(e) => self.warn(t!("sent, but no copy was kept in Sent: {e}", e)),
                }
            }
            Reply::Account(account) => {
                if let Some(slot) = open.vault.accounts.get_mut(index) {
                    *slot = (*account).clone();
                    self.persist(Change::Renew(account));
                }
            }
            Reply::Failed { request, error } => {
                if let Request::Older { id, .. } = &request {
                    if b.older_pending != Some(*id) {
                        return;
                    }
                    b.older_pending = None;
                    b.older_failed = true;
                    if matches!(error, MailError::MailboxChanged) {
                        b.refresh();
                    }
                    self.warn(mail_error_text(&error));
                    return;
                }
                b.loading = false;
                if matches!(request, Request::Read { .. }) {
                    b.opening = None;
                }
                if let Request::SaveDraft { .. } = request {
                    let failed_compose_id = open
                        .pending_draft_saves
                        .iter()
                        .position(|(acc, _)| *acc == index)
                        .and_then(|pos| open.pending_draft_saves.remove(pos))
                        .map(|(_, id)| id);
                    if let View::Compose(compose) = &mut open.view {
                        if compose.account == index
                            && failed_compose_id.is_some_and(|id| id == compose.id)
                        {
                            compose.saving_draft = false;
                        }
                    }
                }
                if let Request::Send { .. } = request {
                    if let View::Compose(c) = &mut open.view {
                        c.sending = false;
                        if let Some(ticket) = c.ticket.take() {
                            c.countdown = None;
                            if ticket.status().phase == robotou_mail::outbox::Phase::Canceled {
                                if let Some(l) = b.worker.local() {
                                    if let Some(d) = l
                                        .outbox_edit(ticket.id())
                                        .and_then(robotou_mail::offline::Edit::into_draft)
                                    {
                                        c.attachments.clear();
                                        c.inline_attachments = d.inline_attachments;
                                        if let Some(field) = c.form.field_mut(ATTACHMENTS) {
                                            field.note = compose_attachments_note(
                                                &[],
                                                &c.inline_attachments,
                                            );
                                        }
                                    }
                                }
                                self.save_local();
                                self.say(t!("Send canceled"));
                                return;
                            }
                        }
                    }
                    if matches!(error, MailError::UnknownOutcome { .. }) {
                        retained_outcomes.retain_external(
                            "send message",
                            account_address,
                            crate::agent::MutationOutcomeCode::Unknown,
                        );
                        b.worker.send(Request::Folders);
                        self.warn(t!(
                            "The message may have been sent, but the server acknowledgement was lost. Check Sent before trying again."
                        ));
                    } else {
                        self.warn(t!(
                            "send failed; the message may not have been sent — check Sent: {e}",
                            e = send_error(&error)
                        ));
                    }
                    return;
                }
                if matches!(error, MailError::UnknownOutcome { .. }) {
                    if let Some(action_kind) = request_action_kind(&request) {
                        retained_outcomes.retain_external(
                            action_kind,
                            account_address,
                            crate::agent::MutationOutcomeCode::Unknown,
                        );
                    }
                    b.worker.send(Request::Folders);
                    b.refresh();
                    self.warn(t!(
                        "The server may have completed this action, but its acknowledgement was lost. Refresh before trying again."
                    ));
                    return;
                }
                let e = mail_error_text(&error);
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
        lines.extend(open.confirm.as_ref().map(confirm_line));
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
                let title = if let Some(ticket) = &c.ticket {
                    outgoing::controls(&ticket.status())
                } else if c.sending {
                    t!("Sending from {from}…", from)
                } else {
                    t!("New message from {from}", from)
                };
                lines.push(Line::styled(title, bold));
                lines.extend(c.form.draw());
                None
            }
            View::Read(r) => {
                lines.extend(
                    reading_headers(r)
                        .iter()
                        .flat_map(|line| wrap_styled_line(line, width)),
                );
                if let Some(line) = save_attachment_line(r) {
                    lines.extend(wrap_styled_line(&line, width));
                }
                lines.push(Line::raw(""));
                lines.extend(wrap_body(&r.message.text, width).into_iter().skip(r.scroll));
                None
            }
            View::Folders(cursor, prompt) => {
                let b = b?;
                lines.push(Line::styled(tr("Folders (Enter opens one)"), bold));
                if let Some(prompt) = prompt {
                    let (label, value) = match prompt {
                        FolderPrompt::New(value) => (tr("New folder:"), value),
                        FolderPrompt::Rename { to, .. } => (tr("Rename folder to:"), to),
                    };
                    lines.push(Line::raw(format!("{label} {value}")));
                }
                let first = lines.len();
                for f in &b.folders {
                    let mark = if f.name == b.folder { "▸ " } else { "  " };
                    lines.push(Line::raw(format!("{mark}{}", f.shown)));
                }
                (!b.folders.is_empty()).then_some(first + cursor.selected)
            }
            View::MoveFolders(cursor, _) => {
                let b = b?;
                lines.push(Line::styled(tr("Move to folder (Enter chooses one)"), bold));
                let first = lines.len();
                for f in &b.folders {
                    lines.push(Line::raw(format!(
                        "  {}{}",
                        f.shown,
                        b.count_suffix(&f.name)
                    )));
                }
                (!b.folders.is_empty()).then_some(first + cursor.selected)
            }
            View::List if self.part == Part::Panel => self.panel_lines(open, lines),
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
                    Span::styled(me.clone(), bold),
                    Span::styled(" ▸ ", dim),
                    Span::styled(b.shown_folder(), bold),
                    Span::styled(
                        format!(
                            "  {}",
                            if b.loading {
                                tr("loading…").to_string()
                            } else if b.search_approximate {
                                t!(
                                    "{account} · showing {count} recent matches; more may exist",
                                    account = me,
                                    count = b.messages.len()
                                )
                            } else if b.search_truncated {
                                t!(
                                    "{account} · showing newest {count} of more",
                                    account = me,
                                    count = b.messages.len()
                                )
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
                if !b.sync_label().is_empty() {
                    head.push(Span::styled(format!("  {}", b.sync_label()), dim));
                }
                lines.push(Line::from(head));
                if let Some(input) = &b.search_input {
                    lines.push(Line::styled(
                        format!("{} {input}", tr("Search:")),
                        Style::default().fg(Color::Cyan),
                    ));
                } else if b.search_active {
                    let mut filters = Vec::new();
                    if !b.search_filter.query.trim().is_empty() {
                        filters.push(format!("{} {}", tr("query:"), b.search_filter.query));
                    }
                    if b.search_filter.unread_only {
                        filters.push(tr("unread").to_string());
                    }
                    if b.search_filter.starred_only {
                        filters.push(tr("starred").to_string());
                    }
                    if b.search_filter.has_attachment {
                        filters.push(tr("attachments").to_string());
                    }
                    lines.push(Line::styled(
                        format!("{} {}", tr("Filtered:"), filters.join(" · ")),
                        Style::default().fg(Color::Cyan),
                    ));
                }
                if b.messages.is_empty() && !b.cached.is_empty() && !b.search_active {
                    lines.push(Line::styled(
                        tr("Cached snapshot · O Open offline · U Local drafts"),
                        dim,
                    ));
                    lines.extend(b.cached.iter().map(|line| Line::styled(line.clone(), dim)));
                } else if b.messages.is_empty() && !b.loading {
                    lines.push(Line::styled(tr("No messages here."), dim));
                }
                let now = oauth::now() as i64;
                let first = lines.len();
                if b.threaded {
                    for thread in robotou_mail::group_threads(&b.messages) {
                        if let Some(latest) = thread.messages.last() {
                            let mut shown = latest.clone();
                            shown.subject = if thread.messages.len() > 1 {
                                format!("{} ({})", thread.subject, thread.messages.len())
                            } else {
                                thread.subject
                            };
                            shown.seen = thread.unread_count == 0;
                            shown.flagged = thread.starred;
                            lines.push(summary_line(
                                &shown,
                                now,
                                width,
                                b.opening.map(|o| o.0) == Some(thread.latest_uid),
                                thread
                                    .messages
                                    .iter()
                                    .any(|message| b.marks.contains(&b.key(message.uid))),
                            ));
                        }
                    }
                } else {
                    for m in &b.messages {
                        lines.push(summary_line(
                            m,
                            now,
                            width,
                            b.opening.map(|o| o.0) == Some(m.uid),
                            b.marks.contains(&b.key(m.uid)),
                        ));
                    }
                }
                (b.row_count() > 0).then_some(first + b.cursor.selected)
            }
        }
    }

    #[doc(hidden)]
    pub fn reading_for_test(text: String) -> Self {
        let dir = tempfile::tempdir().expect("mail test directory");
        let path = dir.path().join("accounts.json");
        let key = robotou_otp::SealKey::new("test passphrase", Cost::MIN).expect("mail test key");
        let mut vault = Vault::create_with_key(&path, key.clone()).expect("mail test vault");
        let server = Server::new("127.0.0.1", 9, Security::Plain);
        let account = Account {
            address: "fixture@example.com".into(),
            display_name: String::new(),
            login: "fixture@example.com".into(),
            imap: server.clone(),
            smtp: server,
            auth: Auth::Password {
                password: Zeroizing::new("fixture-password".into()),
            },
        };
        vault.accounts.push(account.clone());
        let mut mailbox = Mailbox::open_on(account.clone(), "INBOX", false, false);
        mailbox.uid_validity = 7;
        mailbox.total = 12;
        mailbox.folders = (0..60)
            .map(|index| Folder {
                name: if index == 0 {
                    "INBOX".into()
                } else {
                    format!("Folder {index:02}")
                },
                shown: if index == 0 {
                    "INBOX".into()
                } else {
                    format!("Folder {index:02}")
                },
                delimiter: Some("/".into()),
                special_use: index == 0,
                role: (index == 0).then_some(Role::Inbox),
            })
            .collect();
        mailbox.messages = (1..=12)
            .rev()
            .map(|uid| Summary {
                uid,
                from: format!("sender {uid}"),
                subject: format!("fixture message {uid}"),
                preview: message::MessagePreview::available(format!("preview {uid}")),
                ..Summary::default()
            })
            .collect();
        let mut pane = Self::with(None, Cost::MIN, Clipboard::internal_only());
        pane.seen = pane.keyring.unlock(Unlocked {
            key,
            passphrase: Zeroizing::new("test passphrase".into()),
        });
        pane.state = State::Open(Box::new(Open {
            offer_calendar: false,
            vault,
            boxes: vec![mailbox],
            current: 0,
            view: View::Read(Box::new(Reading {
                account: 0,
                folder: "INBOX".into(),
                uid_validity: 7,
                uid: 1,
                raw: Vec::new(),
                message: Box::new(Message {
                    text,
                    ..Message::default()
                }),
                has_page: false,
                scroll: 0,
                layout: ReadingLayout::default(),
                save: None,
            })),
            confirm: None,
            bulks: std::collections::HashMap::new(),
            next_bulk: 1,
            next_compose_id: 1,
            pending_draft_saves: std::collections::VecDeque::new(),
            pending_mutations: Vec::new(),
            agent: MailAgentPanel::new(vec![account], None),
        }));
        pane.region = MailRegion::Content;
        assert!(pane.keyring.is_generation_unlocked(pane.seen));
        pane
    }

    #[doc(hidden)]
    pub fn agent_controls_for_test() -> Self {
        let mut pane = Self::reading_for_test("reader fixture".into());
        if let Some(open) = pane.open_mut() {
            open.agent.session.seed_controls_for_test();
        }
        pane.region = MailRegion::Agent;
        if let Some(open) = pane.open_mut() {
            open.agent.focused = true;
        }
        pane
    }

    #[doc(hidden)]
    pub fn composing_for_test() -> Self {
        let mut pane = Self::reading_for_test("reader fixture".into());
        pane.compose(
            0,
            Draft {
                to: "kept@example.com".into(),
                subject: "Composer remains unchanged".into(),
                body: "existing body".into(),
                ..Draft::default()
            },
            None,
        );
        // This standalone fixture has no shared address book. Seed the
        // candidate used by the host's keyboard and mouse integration tests.
        if let Some(open) = pane.open_mut() {
            if let View::Compose(c) = &mut open.view {
                c.form
                    .set_values(TO, vec!["fixture@example.com".to_owned()], true);
            }
        }
        pane
    }

    #[doc(hidden)]
    pub fn sending_composer_for_test() -> Self {
        let mut pane = Self::composing_for_test();
        if let Some(open) = pane.open_mut() {
            if let View::Compose(compose) = &mut open.view {
                if let Some(field) = compose.form.focused_text_mut() {
                    field.set_values(vec!["kept@example.com-extra".into()], true);
                    field.key(&KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL));
                }
                compose.sending = true;
            }
        }
        pane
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

/// Whether the view must keep the accounts as they are: a message read or written refers to its
/// account by place in the list. They change once it is closed.
fn holds_account(view: &View) -> bool {
    !matches!(
        view,
        View::List | View::Folders(_, _) | View::MoveFolders(_, _)
    )
}

/// Takes the accounts of `fresh` (the vault as saved), keeping the threads of those already
/// shown and starting threads for new ones.
fn follow_accounts(
    open: &mut Open,
    fresh: Vault,
    part: Part,
    on_account_renewed: Option<crate::agent::AccountRenewedCallback>,
    lifecycle: (Arc<Keyring>, u64, crate::agent::MutationOutcomeTracker),
) {
    let accounts_changed = serde_json::to_string(&open.vault.accounts).ok()
        != serde_json::to_string(&fresh.accounts).ok();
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
            .position(|(previous, b)| previous == a || b.worker.matches_snapshot(a))
        {
            Some(i) => old.remove(i).1,
            None => Mailbox::for_part(part, a.clone(), &fresh, &lifecycle.0, lifecycle.1),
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
    if accounts_changed {
        open.agent = MailAgentPanel::new_bound(
            open.vault.accounts.clone(),
            open.vault.path(),
            on_account_renewed,
            lifecycle.0,
            lifecycle.1,
            lifecycle.2,
        );
    }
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

/// The question a confirmation asks, shown above the view it is about.
fn confirm_line(confirm: &Confirm) -> Line<'static> {
    let warn = Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD);
    let q = match confirm {
        Confirm::DeleteMessage { account, .. } => t!(
            "Delete this message from {account}? Delete or y to confirm, Esc to cancel",
            account
        ),
        Confirm::DeleteMessages(group) => t!(
            "Delete {count} marked messages? Delete or y to confirm, Esc to cancel",
            count = group.len()
        ),
        Confirm::MoveMessages { group, .. } => t!(
            "Move {count} messages? y moves them, other keys keep them",
            count = group.len()
        ),
        Confirm::RemoveAccount(_) => {
            tr("Remove this account and its password from the vault? y removes it").to_string()
        }
        Confirm::Discard => tr("Discard this message? y discards it").to_string(),
        Confirm::DeleteFolder {
            name,
            count: Some(count),
            ..
        } => t!(
            "Delete folder {name} with {count} messages? y deletes it",
            name,
            count
        ),
        Confirm::DeleteFolder {
            name, count: None, ..
        } => t!("Delete folder {name}? y deletes it", name),
        Confirm::EmptyFolder { folder, .. } => t!(
            "Empty folder {folder}? y permanently deletes its messages",
            folder
        ),
    };
    Line::styled(q, warn)
}

fn reading_headers(reading: &Reading) -> Vec<Line<'static>> {
    let dim = Style::default().fg(Color::DarkGray);
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let message = &reading.message;
    let head = |label: &str, value: String| {
        Line::from(vec![
            Span::styled(format!("{} ", pad(tr(label), 8)), dim),
            Span::raw(value),
        ])
    };
    let list = |mailboxes: &[message::Mailbox]| {
        mailboxes
            .iter()
            .map(message::Mailbox::shown)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut lines = vec![
        Line::styled(message.subject.clone(), bold),
        head("From", list(&message.from)),
        head("To", list(&message.to)),
    ];
    if let Some(invite) = &reading.layout.invitation {
        lines.push(Line::styled(
            invite.clone(),
            Style::default().fg(Color::Cyan),
        ));
    }
    if !message.cc.is_empty() {
        lines.push(head("Cc", list(&message.cc)));
    }
    lines.push(head("Date", message.date.clone()));
    for (i, attachment) in message.attachments.iter().enumerate() {
        lines.push(Line::styled(
            format!(
                "  [{}] {} ({}, {})",
                i + 1,
                attachment.name,
                attachment.mime,
                size_text(attachment.size)
            ),
            Style::default().fg(Color::Cyan),
        ));
    }
    lines
}

fn save_attachment_line(reading: &Reading) -> Option<Line<'static>> {
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let (n, field) = reading.save.as_ref()?;
    let label = match n {
        Some(n) => t!("Save attachment {n} to:", n = n + 1),
        None => tr("Export message to:").to_string(),
    };
    let mut spans = vec![Span::styled(format!("{label} "), bold)];
    spans.extend(field.draw(true).remove(0).spans);
    Some(Line::from(spans))
}

fn push_grapheme(line: &mut Line<'static>, symbol: &str, style: Style) {
    if let Some(span) = line.spans.last_mut().filter(|span| span.style == style) {
        span.content.to_mut().push_str(symbol);
    } else {
        line.spans.push(Span::styled(symbol.to_string(), style));
    }
}

/// Wraps styled text at word breaks, as the other views do, without dividing a grapheme
/// cluster; a word longer than the row is cut.
fn wrap_styled_line(line: &Line<'_>, width: u16) -> Vec<Line<'static>> {
    let width = usize::from(width.max(1));
    let mut rows = Vec::new();
    // The current row's graphemes, their style and width.
    let mut row: Vec<(&str, Style, usize)> = Vec::new();
    let mut used = 0;
    // Where the last word of the row starts: its index and the width before it.
    let mut break_at: Option<(usize, usize)> = None;
    let mut previous_whitespace = false;
    let to_line = |graphemes: &[(&str, Style, usize)]| {
        let mut line = Line::default();
        for (symbol, style, _) in graphemes {
            push_grapheme(&mut line, symbol, *style);
        }
        line
    };
    for span in &line.spans {
        for grapheme in span.styled_graphemes(line.style) {
            let grapheme_width = grapheme.symbol.width();
            if grapheme_width > width {
                continue;
            }
            while used > 0 && used + grapheme_width > width {
                match break_at.filter(|(at, _)| *at < row.len()) {
                    Some((at, before)) => {
                        let rest = row.split_off(at);
                        rows.push(to_line(&row));
                        row = rest;
                        used -= before;
                    }
                    None => {
                        rows.push(to_line(&row));
                        row.clear();
                        used = 0;
                    }
                }
                break_at = None;
                previous_whitespace = false;
            }
            let whitespace = grapheme.is_whitespace();
            if !whitespace && previous_whitespace {
                break_at = Some((row.len(), used));
            }
            row.push((grapheme.symbol, grapheme.style, grapheme_width));
            used += grapheme_width;
            previous_whitespace = whitespace;
        }
    }
    rows.push(to_line(&row));
    rows
}

/// The message body is plain text, so it can keep Ratatui's word breaks without allocating one
/// owned value per grapheme.
fn wrap_body(text: &str, width: u16) -> Vec<Line<'static>> {
    wrap_body_links(text, width, &mut Vec::new())
}

fn wrap_body_links(text: &str, width: u16, links: &mut Vec<body::TextLink>) -> Vec<Line<'static>> {
    links.clear();
    let width = usize::from(width.max(1));
    let mut rows = Vec::new();
    for source in text.lines() {
        let base = rows.len();
        wrap_body_line(source, width, &mut rows);
        body::mark_links(source, &mut rows[base..], base, links);
    }
    rows
}

fn wrap_body_line(source: &str, width: usize, rows: &mut Vec<Line<'static>>) {
    if source.len() <= width || source.width() <= width {
        rows.push(Line::raw(source.to_string()));
        return;
    }
    let span = Span::raw(source);
    let mut row = String::new();
    let mut used = 0;
    let mut break_at = None;
    let mut previous_whitespace = false;
    for grapheme in span.styled_graphemes(Style::default()) {
        let grapheme_width = grapheme.symbol.width();
        if grapheme_width > width {
            continue;
        }
        while used > 0 && used + grapheme_width > width {
            if let Some((at, before)) = break_at.filter(|(at, _)| *at < row.len()) {
                let rest = row.split_off(at);
                rows.push(Line::raw(std::mem::replace(&mut row, rest)));
                used -= before;
            } else {
                rows.push(Line::raw(std::mem::take(&mut row)));
                used = 0;
            }
            break_at = None;
            previous_whitespace = false;
        }
        let whitespace = grapheme.is_whitespace();
        if !whitespace && previous_whitespace {
            break_at = Some((row.len(), used));
        }
        row.push_str(grapheme.symbol);
        used += grapheme_width;
        previous_whitespace = whitespace;
    }
    rows.push(Line::raw(row));
}

fn rebuild_reading_layout(reading: &mut Reading, width: u16, extra_headers: Option<(bool, bool)>) {
    if reading.layout.width == width && reading.layout.extra_headers == extra_headers {
        return;
    }
    reading.layout.width = width;
    reading.layout.extra_headers = extra_headers;
    #[cfg(test)]
    {
        reading.layout.rebuilds += 1;
    }
    let mut headers = reading_headers(reading);
    if let Some((subject, sender)) = extra_headers {
        // The desktop reader pins these two rows. Keep the original below
        // them only when truncation would hide part of the subject/address.
        if !sender {
            headers.remove(1);
        }
        if !subject {
            headers.remove(0);
        }
    }
    reading.layout.headers = headers
        .iter()
        .flat_map(|line| wrap_styled_line(line, width))
        .collect();
    reading.layout.body =
        wrap_body_links(&reading.message.text, width, &mut reading.layout.text_links);
}

/// `text` cut to `width` cells, with … when cut. Ratatui's styled graphemes keep combining
/// sequences and emoji clusters intact, while `unicode-width` keeps CJK columns aligned.
fn fit(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if text.width() <= width {
        return pad(text, width);
    }
    let span = Span::raw(text);
    let mut out = String::new();
    let mut used = 0;
    for grapheme in span.styled_graphemes(Style::default()) {
        let w = grapheme.symbol.width();
        if used + w + 1 > width {
            break;
        }
        out.push_str(grapheme.symbol);
        used += w;
    }
    out.push('…');
    pad(&out, width)
}

fn preview_text(summary: &Summary) -> String {
    match summary.preview.state {
        robotou_mail::message::PreviewState::Available => summary
            .preview
            .text
            .clone()
            .unwrap_or_else(|| tr("Message preview unavailable").to_string()),
        robotou_mail::message::PreviewState::Empty => {
            tr("No message preview available").to_string()
        }
        robotou_mail::message::PreviewState::Unavailable
        | robotou_mail::message::PreviewState::Error => {
            tr("Message preview unavailable").to_string()
        }
    }
}

/// Fixed-height message card: sender/date, subject, and one real body-preview row.
fn summary_card(
    m: &Summary,
    now: i64,
    width: u16,
    opening: bool,
    marked: bool,
) -> [Line<'static>; 3] {
    let width = usize::from(width.max(1));
    let style = if m.seen {
        Style::default()
    } else {
        Style::default().add_modifier(Modifier::BOLD)
    };
    let dim = Style::default().fg(Color::DarkGray);
    let state = if opening {
        "…"
    } else if !m.seen {
        "●"
    } else {
        " "
    };
    let star = if m.flagged { "★" } else { " " };
    let check = if marked { "✓" } else { "□" };
    let date = message::short_date(m.date, now);
    let desktop = robotou_core::graphics::cell_size().is_some();
    let marks = if desktop {
        vec![
            Span::styled(
                format!("{check} "),
                style.fg(if marked {
                    Color::Yellow
                } else {
                    Color::DarkGray
                }),
            ),
            Span::styled(format!("{state} "), style.fg(Color::Cyan)),
            Span::styled(format!("{star} "), style.fg(Color::Yellow)),
        ]
    } else {
        vec![Span::styled(format!("{check} {state} {star} "), style)]
    };
    let fixed = 6 + 12; // selection/unread/star marks, then a space and the 11-cell date
    let from_width = width.saturating_sub(fixed).max(4);
    [
        Line::from({
            let mut header = marks;
            header.push(Span::styled(fit(&m.from, from_width), style));
            header.push(Span::styled(format!(" {}", fit(&date, 11)), dim));
            header
        }),
        Line::from(vec![
            Span::styled(
                if m.important { "! " } else { "  " },
                Style::default()
                    .fg(Color::LightRed)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                fit(&m.subject, width.saturating_sub(2)),
                style.add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from({
            let mut footer = vec![Span::styled("╰ ", dim)];
            if let Some(category) = &m.category {
                let text = robotou_core::cells::cut(category, (width / 3).min(14));
                footer.push(Span::styled(
                    format!("[{text}] "),
                    Style::default().fg(Color::LightMagenta),
                ));
            }
            if m.answered {
                footer.push(Span::styled("↩ ", Style::default().fg(Color::Green)));
            }
            if m.has_attachments {
                footer.push(Span::styled("+ ", Style::default().fg(Color::Yellow)));
            }
            let used = footer.iter().map(Span::width).sum();
            footer.push(Span::styled(
                fit(&preview_text(m), width.saturating_sub(used)),
                dim,
            ));
            footer
        }),
    ]
}

fn region_title(label: &str, focused: bool, compact: bool) -> Line<'static> {
    let suffix = if focused { tr(" [focused]") } else { "" };
    let mode = if compact { tr(" · compact") } else { "" };
    Line::styled(
        format!("{}{}{}  {}", tr(label), suffix, mode, tr("F6: next region")),
        Style::default()
            .fg(if focused {
                Color::Cyan
            } else {
                Color::DarkGray
            })
            .add_modifier(Modifier::BOLD),
    )
}

struct MailScrollRender<'a> {
    generation: u64,
    content_id: u64,
    scrollbars: &'a mut Vec<robotou_core::ScrollbarRegion>,
}

fn render_message_cards(
    mailbox: &mut Mailbox,
    account: &str,
    notices: &[Line<'static>],
    area: Rect,
    region_state: (bool, bool),
    buf: &mut Buffer,
    scroll: &mut MailScrollRender<'_>,
) -> Vec<(Rect, usize)> {
    let (focused, compact) = region_state;
    if area.width == 0 || area.height == 0 {
        return Vec::new();
    }
    buf.set_line(
        area.x,
        area.y,
        &region_title("Message list", focused, compact),
        area.width,
    );
    if area.height < 2 {
        return Vec::new();
    }
    let dim = Style::default().fg(Color::DarkGray);
    let mut next_row = area.y + 1;
    for notice in notices.iter().take(area.height.saturating_sub(1) as usize) {
        buf.set_line(area.x, next_row, notice, area.width);
        next_row = next_row.saturating_add(1);
    }
    if next_row >= area.bottom() {
        return Vec::new();
    }
    let mut path = format!("{} ▸ {}", account, mailbox.shown_folder());
    if let Some(input) = &mailbox.search_input {
        path.push_str(&format!("  {} {input}", tr("Search:")));
    } else if mailbox.search_approximate {
        path = t!(
            "{account} · showing {count} recent matches; more may exist",
            account,
            count = mailbox.messages.len()
        );
    } else if mailbox.search_truncated {
        path = t!(
            "{account} · showing newest {count} of more",
            account,
            count = mailbox.messages.len()
        );
    } else if mailbox.search_active {
        path.push_str(&format!("  {}", tr("Filtered:")));
    } else if mailbox.loading || mailbox.older_pending.is_some() {
        path.push_str(&format!("  {}", tr("loading…")));
    } else {
        path.push_str(&format!(
            "  {}",
            t!(
                "{shown} of {total}",
                shown = mailbox.messages.len(),
                total = mailbox.total
            )
        ));
    }
    buf.set_line(area.x, next_row, &Line::styled(path, dim), area.width);
    next_row = next_row.saturating_add(1);
    let rows_area = Rect::new(
        area.x,
        next_row,
        area.width,
        area.bottom().saturating_sub(next_row),
    );
    if rows_area.height < 3 {
        return Vec::new();
    }

    let displayed: Vec<Summary> = if mailbox.threaded {
        robotou_mail::group_threads(&mailbox.messages)
            .into_iter()
            .filter_map(|thread| {
                let mut latest = thread.messages.last()?.clone();
                latest.subject = if thread.messages.len() > 1 {
                    format!("{} ({})", thread.subject, thread.messages.len())
                } else {
                    thread.subject
                };
                latest.seen = thread.unread_count == 0;
                latest.flagged = thread.starred;
                latest.important = thread.messages.iter().any(|m| m.important);
                Some(latest)
            })
            .collect()
    } else {
        mailbox.messages.clone()
    };
    if displayed.is_empty() {
        if !mailbox.cached.is_empty() && !mailbox.search_active {
            buf.set_line(
                rows_area.x,
                rows_area.y,
                &Line::styled(tr("Cached snapshot · O Open offline · U Local drafts"), dim),
                rows_area.width,
            );
            for (i, line) in mailbox
                .cached
                .iter()
                .take(rows_area.height.saturating_sub(1) as usize)
                .enumerate()
            {
                buf.set_line(
                    rows_area.x,
                    rows_area.y + 1 + i as u16,
                    &Line::styled(line.as_str(), dim),
                    rows_area.width,
                );
            }
        } else if !mailbox.loading {
            buf.set_line(
                rows_area.x,
                rows_area.y,
                &Line::styled(tr("No messages here."), dim),
                rows_area.width,
            );
        }
        return Vec::new();
    }

    const CARD_HEIGHT: usize = 3;
    let shown = (usize::from(rows_area.height) / CARD_HEIGHT).max(1);
    mailbox.cursor.page = shown;
    mailbox.cursor.width = rows_area.width;
    mailbox.cursor.total = displayed.len();
    mailbox.cursor.clamp(displayed.len());
    if mailbox.follow_selection {
        if mailbox.cursor.selected < mailbox.cursor.top {
            mailbox.cursor.top = mailbox.cursor.selected;
        } else if mailbox.cursor.selected >= mailbox.cursor.top.saturating_add(shown) {
            mailbox.cursor.top = mailbox.cursor.selected + 1 - shown;
        }
    }
    mailbox.cursor.top = mailbox
        .cursor
        .top
        .min(displayed.len().saturating_sub(shown));
    mailbox.follow_selection = false;

    let now = oauth::now() as i64;
    let mut hits = Vec::new();
    for (slot, (index, summary)) in displayed
        .iter()
        .enumerate()
        .skip(mailbox.cursor.top)
        .take(shown)
        .enumerate()
    {
        let y = rows_area.y + (slot * CARD_HEIGHT) as u16;
        let rect = Rect::new(rows_area.x, y, rows_area.width, CARD_HEIGHT as u16);
        let uid = summary.uid;
        let marked = if mailbox.threaded {
            robotou_mail::group_threads(&mailbox.messages)
                .get(index)
                .is_some_and(|thread| {
                    thread
                        .messages
                        .iter()
                        .any(|message| mailbox.marks.contains(&mailbox.key(message.uid)))
                })
        } else {
            mailbox.marks.contains(&mailbox.key(uid))
        };
        let card = summary_card(
            summary,
            now,
            rows_area.width,
            mailbox.opening.map(|opening| opening.0) == Some(uid),
            marked,
        );
        for (row, line) in card.into_iter().enumerate() {
            buf.set_line(rect.x, rect.y + row as u16, &line, rect.width);
        }
        if robotou_core::graphics::cell_size().is_some() {
            let bg = if index == mailbox.cursor.selected {
                Color::Rgb(34, 74, 91)
            } else if index.is_multiple_of(2) {
                Color::Rgb(28, 42, 58)
            } else {
                Color::Rgb(16, 24, 34)
            };
            buf.set_style(rect, Style::default().bg(bg));
            if index == mailbox.cursor.selected && rect.width > 0 {
                buf[(rect.x, rect.y + 2)]
                    .set_symbol("▌")
                    .set_fg(Color::LightCyan);
            }
        } else if index == mailbox.cursor.selected {
            buf.set_style(rect, Style::default().add_modifier(Modifier::REVERSED));
        }
        hits.push((rect, index));
    }
    if let Some(region) = robotou_core::scrollbar::draw(
        area,
        robotou_core::ScrollPosition::new(displayed.len(), shown, mailbox.cursor.top),
        robotou_core::ScrollbarPart::MailList,
        scroll.content_id,
        focused,
        buf,
    ) {
        scroll.scrollbars.push(region);
    }
    hits
}

/// One message in the list: unread dot, star, date, sender, subject.
fn summary_line(m: &Summary, now: i64, width: u16, opening: bool, marked: bool) -> Line<'static> {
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
    let used = 6 + 12 + from_width + 2;
    let subject_width = (width as usize).saturating_sub(used).max(10);
    Line::from(vec![
        Span::styled(
            if marked { "✓ " } else { "  " },
            Style::default().add_modifier(Modifier::BOLD),
        ),
        mark,
        star,
        Span::styled(format!("{} ", pad(&date, 11)), dim),
        Span::styled(fit(&m.from, from_width), style),
        Span::raw("  "),
        Span::styled(fit(&m.subject, subject_width), style),
    ])
}

fn render_reading(
    reading: &mut Reading,
    top: &[Line<'static>],
    area: Rect,
    origin: (u16, u16),
    buf: &mut Buffer,
    focused: bool,
    scroll: &mut MailScrollRender<'_>,
) {
    if body::draw(reading, top, area, origin, buf, focused, scroll) {
        return;
    }
    let bars_on = robotou_core::scrollbar::content_area(area, true).width < area.width;
    // Start from what the last frame needed, also at another width, and correct it once in this
    // frame: the bar is never drawn over text laid out for the full width, and a resize mostly
    // wraps the message once.
    let mut reserved = bars_on && reading.layout.bar;
    let mut corrected = false;
    let (content, top_rows, save_rows, shown) = loop {
        let content = robotou_core::scrollbar::content_area(area, reserved);
        rebuild_reading_layout(reading, content.width, None);
        let mut top_rows: Vec<Line<'static>> = top
            .iter()
            .flat_map(|line| wrap_styled_line(line, content.width))
            .collect();
        reading.layout.category_hit = None;
        if let Some(category) = reading
            .layout
            .category
            .as_ref()
            .filter(|_| reading.save.is_none())
        {
            if top_rows.len() < content.height as usize {
                let label = robotou_core::cells::cut(category, content.width as usize);
                reading.layout.category_hit = Some(Rect::new(
                    content.x - origin.0,
                    content.y - origin.1 + top_rows.len() as u16,
                    label.width() as u16,
                    1,
                ));
                top_rows.push(Line::styled(
                    label,
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ));
            }
        }
        let save_rows = save_attachment_line(reading)
            .map(|line| wrap_styled_line(&line, content.width))
            .unwrap_or_default();
        let header_rows = top_rows.len() + reading.layout.headers.len() + save_rows.len() + 1;
        let shown = usize::from(content.height).saturating_sub(header_rows);
        let needed = reading.layout.body.len() > shown;
        // Narrower rows only add rows, so one correction settles it either way.
        if bars_on && needed != reserved && !corrected {
            reserved = needed;
            corrected = true;
            continue;
        }
        break (content, top_rows, save_rows, shown);
    };
    let header_rows = top_rows.len() + reading.layout.headers.len() + save_rows.len() + 1;
    reading.scroll = reading
        .scroll
        .min(reading.layout.body.len().saturating_sub(shown));
    let needed = reading.layout.body.len() > shown;
    reading.layout.shown = shown;
    reading.layout.bar = needed;

    let mut lines = Vec::with_capacity(header_rows + shown);
    lines.extend(top_rows);
    lines.extend(reading.layout.headers.iter().cloned());
    lines.extend(save_rows);
    lines.push(Line::raw(""));
    lines.extend(
        reading
            .layout
            .body
            .iter()
            .skip(reading.scroll)
            .take(shown)
            .cloned(),
    );
    let skip = header_rows.min(content.height.into()) as u16;
    reading.layout.inline.show_text(
        pane_local(
            Rect::new(
                content.x,
                content.y + skip,
                content.width,
                content.height - skip,
            ),
            origin,
        ),
        reading.scroll,
    );
    render_text(content, buf, lines);

    if let Some(caret) = robotou_core::caret::position(buf, content) {
        if let Some((_, field)) = &mut reading.save {
            field.suggestions.render(
                content,
                Rect::new(content.x, caret.y, content.width, 1),
                origin,
                buf,
            );
        }
    }
    if let Some(region) = robotou_core::scrollbar::draw(
        area,
        robotou_core::ScrollPosition::new(reading.layout.body.len(), shown, reading.scroll),
        robotou_core::ScrollbarPart::MailRead,
        scroll.content_id,
        focused,
        buf,
    ) {
        scroll.scrollbars.push(region);
    }
}

fn pane_local(rect: Rect, origin: (u16, u16)) -> Rect {
    Rect::new(
        rect.x.saturating_sub(origin.0),
        rect.y.saturating_sub(origin.1),
        rect.width,
        rect.height,
    )
}

/// Reuse the title row on narrow screens. All hit targets use pane-local cells.
fn reader_tabs(
    area: Rect,
    buf: &mut Buffer,
    active: MailRegion,
    agent: bool,
) -> Vec<(Rect, MailRegion)> {
    let choices = [
        (MailRegion::List, tr("Message list"), tr("List")),
        (MailRegion::Content, tr("Reader"), tr("Message")),
        (MailRegion::Agent, tr("Mail Agent"), tr("Agent")),
    ];
    let count = if agent { 3 } else { 2 };
    let width = (area.width - 4) / count;
    let muted = Style::default().fg(Color::Gray).bg(Color::Rgb(30, 47, 65));
    buf.set_string(area.x, area.y, " ".repeat(area.width as usize), muted);
    buf.set_string(area.right() - 3, area.y, "F6", muted);
    let mut hits = Vec::new();
    for (index, (region, full, short)) in choices.into_iter().take(count as usize).enumerate() {
        let x = area.x + width * index as u16;
        let rect = Rect::new(x, area.y, width, 1);
        let style = if region == active {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            muted
        };
        let label = if full.width() + 2 <= width as usize {
            full
        } else {
            short
        };
        let offset = width.saturating_sub(label.width() as u16) / 2;
        buf.set_style(rect, style);
        buf.set_stringn(
            x + offset,
            area.y,
            label,
            usize::from(width - offset),
            style,
        );
        hits.push((pane_local(rect, (area.x, area.y)), region));
    }
    hits
}

impl MailPane {
    fn render_whole_layout(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) -> bool {
        if self.part != Part::Whole || !matches!(self.state, State::Open(_)) {
            return false;
        }
        let agent_visible = matches!(&self.state, State::Open(open) if open.agent.visible);
        let compact = area.width < 72 || area.height < 18;
        let mut layout = WholeLayout::default();
        let show_tabs = compact
            && area.height >= 14
            && area.width >= 28
            && matches!(&self.state, State::Open(open) if open.confirm.is_none()
                && matches!(&open.view, View::Read(r) if r.save.is_none())
                && !open.boxes.iter().any(|b| b.search_input.is_some()));
        if compact {
            let shown = if matches!(&self.state,State::Open(o) if matches!(o.view,View::AddAccount(_)|View::SigningIn(_)))
            {
                MailRegion::Content
            } else {
                match (self.region, agent_visible) {
                    (MailRegion::Agent, true) => MailRegion::Agent,
                    (MailRegion::Content, _) => MailRegion::Content,
                    _ => MailRegion::List,
                }
            };
            match shown {
                MailRegion::List => layout.list = area,
                MailRegion::Content => layout.content = area,
                MailRegion::Agent => {
                    layout.agent = area;
                    if show_tabs {
                        layout.agent.y += 1;
                        layout.agent.height -= 1;
                    }
                }
            }
        } else {
            let max_list = area.width.saturating_sub(32);
            let list_width = (area.width * 37 / 100).clamp(30, 44).min(max_list);
            layout.list = Rect::new(area.x, area.y, list_width, area.height);
            let right_x = area.x.saturating_add(list_width).saturating_add(1);
            let right_width = area.width.saturating_sub(list_width.saturating_add(1));
            let mut right = Rect::new(right_x, area.y, right_width, area.height);
            if agent_visible && right.height >= 14 {
                let fold = self.region != MailRegion::Agent
                    && matches!(&self.state, State::Open(open) if matches!(open.view, View::Read(_))
                        && open.agent.can_fold());
                let agent_height = if fold {
                    1
                } else {
                    (right.height * 2 / 5).max(7)
                };
                layout.agent = Rect::new(
                    right.x,
                    right.bottom().saturating_sub(agent_height),
                    right.width,
                    agent_height,
                );
                right.height = right.height.saturating_sub(agent_height);
            }
            layout.content = right;
            for y in area.y..area.bottom() {
                buf.set_string(
                    area.x + list_width,
                    y,
                    "│",
                    Style::default().fg(Color::DarkGray),
                );
            }
        }

        if layout.content.is_empty() {
            self.set_preview_visible(false);
        }
        let generic = if layout.content.width > 0
            && !matches!(&self.state, State::Open(open) if matches!(open.view, View::Read(_) | View::List))
        {
            Some(self.lines(layout.content.width))
        } else {
            None
        };
        let notice = self.message.clone();
        let origin = (area.x, area.y);
        let content_id = self.content.get();
        if let State::Open(open) = &mut self.state {
            if layout.list.width > 0 {
                if let Some(mailbox) = open.boxes.get_mut(open.current) {
                    let account = open
                        .vault
                        .accounts
                        .get(open.current)
                        .map(|account| account.address.as_str())
                        .unwrap_or_default();
                    let list_notices: Vec<Line<'static>> = notice
                        .iter()
                        .map(|(text, problem)| {
                            Line::styled(
                                text.clone(),
                                Style::default().fg(if *problem {
                                    Color::Red
                                } else {
                                    Color::Green
                                }),
                            )
                        })
                        .chain(open.confirm.as_ref().map(confirm_line))
                        .collect();
                    layout.list_hits = render_message_cards(
                        mailbox,
                        account,
                        &list_notices,
                        layout.list,
                        (focused && self.region == MailRegion::List, compact),
                        buf,
                        &mut MailScrollRender {
                            generation: self.seen,
                            content_id,
                            scrollbars,
                        },
                    );
                } else {
                    buf.set_line(
                        layout.list.x,
                        layout.list.y,
                        &region_title("Message list", self.region == MailRegion::List, compact),
                        layout.list.width,
                    );
                    if layout.list.height > 1 {
                        buf.set_line(
                            layout.list.x,
                            layout.list.y + 1,
                            &Line::styled(
                                tr("No accounts yet: A adds one."),
                                Style::default().fg(Color::DarkGray),
                            ),
                            layout.list.width,
                        );
                    }
                }
            }

            if layout.content.width > 0 && layout.content.height > 0 {
                let show_region_title = layout.content.height >= 14 && layout.content.width >= 20;
                let title = match &open.view {
                    View::Read(_) => "Reader",
                    View::Compose(_) => "Composer",
                    _ => "Reader and composer",
                };
                let compose_controls = show_region_title && matches!(open.view, View::Compose(_));
                if show_region_title {
                    buf.set_line(
                        layout.content.x,
                        layout.content.y,
                        &region_title(title, self.region == MailRegion::Content, compact),
                        layout.content.width,
                    );
                }
                if compose_controls {
                    buf.set_line(
                        layout.content.x,
                        layout.content.y + 1,
                        &Line::styled(
                            match &open.view {
                                View::Compose(c) if c.ticket.is_some() => {
                                    outgoing::controls(&c.ticket.as_ref().unwrap().status())
                                }
                                _ => tr("Ctrl+S save draft · Ctrl+Enter send · Esc cancel")
                                    .to_string(),
                            },
                            Style::default().fg(Color::DarkGray),
                        ),
                        layout.content.width,
                    );
                }
                let title_rows = u16::from(show_region_title) + u16::from(compose_controls);
                let inner = Rect::new(
                    layout.content.x,
                    layout.content.y.saturating_add(title_rows),
                    layout.content.width,
                    layout.content.height.saturating_sub(title_rows),
                );
                if matches!(open.view, View::Folders(_, _) | View::MoveFolders(_, _)) {
                    layout.selector_inner = inner;
                }
                match &mut open.view {
                    View::Read(reading) => {
                        let account = open
                            .vault
                            .accounts
                            .get(reading.account)
                            .map(|account| account.address.clone())
                            .unwrap_or_default();
                        let mut top =
                            if show_region_title && robotou_core::graphics::cell_size().is_none() {
                                vec![Line::styled(
                                    format!("{} ▸ {}", account, reading.folder),
                                    Style::default().fg(Color::DarkGray),
                                )]
                            } else {
                                Vec::new()
                            };
                        top.extend(notice.iter().map(|(text, problem)| {
                            Line::styled(
                                text.clone(),
                                Style::default().fg(if *problem {
                                    Color::Red
                                } else {
                                    Color::Green
                                }),
                            )
                        }));
                        top.extend(open.confirm.as_ref().map(confirm_line));
                        render_reading(
                            reading,
                            &top,
                            inner,
                            origin,
                            buf,
                            focused && self.region == MailRegion::Content,
                            &mut MailScrollRender {
                                generation: self.seen,
                                content_id,
                                scrollbars,
                            },
                        );
                    }
                    View::List => {
                        let account = open
                            .vault
                            .accounts
                            .get(open.current)
                            .map(|account| account.address.as_str())
                            .unwrap_or_default();
                        let folder = open
                            .boxes
                            .get(open.current)
                            .map(Mailbox::shown_folder)
                            .unwrap_or_default();
                        let mut lines: Vec<Line<'static>> = notice
                            .iter()
                            .map(|(text, problem)| {
                                Line::styled(
                                    text.clone(),
                                    Style::default().fg(if *problem {
                                        Color::Red
                                    } else {
                                        Color::Green
                                    }),
                                )
                            })
                            .chain(open.confirm.as_ref().map(confirm_line))
                            .collect();
                        lines.extend([
                            Line::styled(
                                format!("{} ▸ {}", account, folder),
                                Style::default().fg(Color::DarkGray),
                            ),
                            Line::raw(""),
                            Line::raw(tr("Select a message and press Enter to open it.")),
                        ]);
                        render_text(inner, buf, lines);
                    }
                    View::Folders(cursor, _) | View::MoveFolders(cursor, _) => {
                        let (lines, selected) = generic.clone().unwrap_or_default();
                        if let Some(selected) = selected {
                            layout.selector_first = selected.saturating_sub(cursor.selected);
                            render_rows(inner, buf, lines, selected, cursor);
                        } else {
                            render_text(inner, buf, lines);
                        }
                    }
                    _ => {
                        let mut lines =
                            generic.clone().map(|generic| generic.0).unwrap_or_default();
                        if let View::Compose(compose) = &mut open.view {
                            let width = inner.width.max(1);
                            lines = lines
                                .into_iter()
                                .flat_map(|line| wrap_styled_line(&line, width))
                                .collect();
                            let focus_row = lines
                                .iter()
                                .position(|line| line.spans.iter().any(robotou_core::caret::is_in))
                                .unwrap_or(0);
                            let shown = usize::from(inner.height).max(1);
                            compose.page_rows = shown;
                            if compose.follow_caret {
                                if focus_row < compose.scroll {
                                    compose.scroll = focus_row;
                                } else if focus_row >= compose.scroll.saturating_add(shown) {
                                    compose.scroll = focus_row + 1 - shown;
                                }
                            }
                            compose.scroll = compose.scroll.min(lines.len().saturating_sub(shown));
                            compose.follow_caret = false;
                            lines = lines.into_iter().skip(compose.scroll).take(shown).collect();
                        }
                        if let View::AddAccount(form) = &open.view {
                            self.account_radios = form.account_rows(
                                &mut lines,
                                3 + usize::from(self.message.is_some())
                                    + usize::from(open.confirm.is_some()),
                                inner,
                                origin,
                            );
                        }
                        render_text(inner, buf, lines);
                        if let Some(caret) = robotou_core::caret::position(buf, inner) {
                            let field = match &mut open.view {
                                View::Compose(compose) => compose.form.focused_text_mut(),
                                View::AddAccount(form) => form.focused_text_mut(),
                                View::SigningIn(signing) => Some(&mut signing.pasted),
                                _ => None,
                            };
                            if let Some(field) = field {
                                field.suggestions.render(
                                    inner,
                                    Rect::new(inner.x, caret.y, inner.width, 1),
                                    origin,
                                    buf,
                                );
                            }
                        }
                    }
                }
            }

            if layout.agent.width > 0 && layout.agent.height > 0 {
                open.agent.focused = self.region == MailRegion::Agent;
                open.agent.render(
                    layout.agent,
                    origin,
                    buf,
                    focused && self.region == MailRegion::Agent,
                );
            } else {
                open.agent.render(Rect::default(), origin, buf, false);
            }
        }
        if show_tabs {
            layout.tabs = reader_tabs(area, buf, self.region, agent_visible);
        }
        layout.list = pane_local(layout.list, origin);
        layout.content = pane_local(layout.content, origin);
        layout.selector_inner = pane_local(layout.selector_inner, origin);
        layout.agent = pane_local(layout.agent, origin);
        for (rect, _) in &mut layout.list_hits {
            *rect = pane_local(*rect, origin);
        }
        self.whole_layout = layout;
        true
    }
}

// Route menu actions through the same list/reader key handlers, including
// their confirmation, selection and mailbox identity checks.
const MESSAGE_ACTIONS: &[(&str, &str, &str, KeyCode)] = &[
    ("mail.read", "Enter", "open", KeyCode::Enter),
    (
        "mail.categories",
        "",
        "Bayesian categories",
        KeyCode::Char('C'),
    ),
    (
        "mail.mark",
        "Space",
        "Select / deselect message",
        KeyCode::Char(' '),
    ),
    (
        "mail.select_all",
        "Ctrl+A",
        "select all",
        KeyCode::Char('a'),
    ),
    ("mail.reply", "", "Reply", KeyCode::Char('r')),
    ("mail.reply_all", "", "Reply All", KeyCode::Char('R')),
    ("mail.forward", "", "Forward message", KeyCode::Char('f')),
    ("mail.toggle_seen", "", "read/unread", KeyCode::Char('u')),
    ("mail.toggle_star", "", "star", KeyCode::Char('s')),
    ("mail.move", "", "Move", KeyCode::Char('m')),
    ("mail.spam", "", "Spam", KeyCode::Char('J')),
    ("mail.not_spam", "", "Not spam", KeyCode::Char('H')),
    ("mail.delete", "Delete", "Delete", KeyCode::Delete),
];

impl MailPane {
    fn dispatch_input(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if key.code == KeyCode::Delete
            && key.kind != KeyEventKind::Press
            && matches!(&self.state, State::Open(o) if matches!(o.view, View::List | View::Read(_)) && !self.takes_text())
        {
            return Handled::Yes;
        }
        self.content.changed();
        if matches!(self.state, State::Open(_)) {
            // Admission is deliberately short: Agent transitions may re-check the generation or
            // acquire an activity lease from the same non-reentrant keyring.
            if !self.keyring.touch_generation(self.seen) {
                self.follow_keyring();
                return Handled::Yes;
            }
            if self.outgoing.is_some() {
                if key.kind == KeyEventKind::Press {
                    self.tools_key(key);
                }
                return Handled::Yes;
            }
            if self.quiet.is_some() {
                if key.kind != KeyEventKind::Release {
                    if matches!(key.code, KeyCode::Char('v' | 'V'))
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        if let Some(text) = self.clipboard.get() {
                            self.paste(&text);
                        }
                    } else {
                        self.quiet_key(key);
                    }
                }
                return Handled::Yes;
            }
            if self.contact_view.is_some() {
                self.contact_key(key);
                return Handled::Yes;
            }
            if self.offline.view.is_some() {
                self.offline_key(key);
                return Handled::Yes;
            }
            if self.part == Part::Whole && self.agent_key(key, ctx) {
                return Handled::Yes;
            }
        }
        let handled = self.take_key(key);
        for (command, args) in self.asks.drain(..) {
            ctx.run(command, args);
        }
        handled
    }
}
impl Pane for MailPane {
    fn rich_mail(&self) -> Option<(String, u64)> {
        let read = self.current_reading()?;
        if !self.pane_actions_available() || !self.keyring.touch_generation(self.seen) {
            return None;
        }
        Some((
            robotou_mail::page::html_with_limit(&read.raw, 16 * 1024 * 1024)?,
            self.seen,
        ))
    }

    fn context_menu(&self) -> Vec<robotou_core::MenuItem> {
        let (mut main, more) = self.context_menu_groups();
        main.extend(more);
        main
    }

    fn context_menu_groups(&self) -> (Vec<robotou_core::MenuItem>, Vec<robotou_core::MenuItem>) {
        let mut main = Vec::new();
        let mut more = Vec::new();
        let State::Open(open) = &self.state else {
            return (main, more);
        };
        if self.outgoing.is_some()
            || self.quiet.is_some()
            || self.contact_view.is_some()
            || self.offline.view.is_some()
            || !self.pane_actions_available()
        {
            return (main, more);
        }
        let item = |key: &str, command: &str, label: &str| robotou_core::MenuItem {
            key: key.into(),
            label: label.into(),
            command: command.into(),
        };
        if self.part == Part::Panel {
            main.push(item(
                "n",
                "mail.write",
                "Write a message from the selected account",
            ));
            main.push(item("F5", "mail.refresh", "Read the folders again"));
            return (main, more);
        }
        // A wide window can keep a different message open beside the focused list.
        let reading = self
            .current_reading()
            .filter(|_| self.region != MailRegion::List);
        let selected = open.boxes.get(open.current).and_then(Mailbox::selected);
        let list = reading.is_none() && selected.is_some();
        let marked = list && open.boxes.iter().any(|b| !b.marks.is_empty());
        let count = self.export_count(open);
        if list || reading.is_some() {
            let mut delete = None;
            for &(command, key, label, _) in MESSAGE_ACTIONS {
                let primary = match command {
                    "mail.read" | "mail.toggle_star" if list && !marked => true,
                    "mail.toggle_seen" | "mail.move" if list => true,
                    "mail.reply" | "mail.forward" if !marked => true,
                    "mail.reply_all" if !marked => reading.is_some(),
                    "mail.categories" if !marked => false,
                    "mail.mark" | "mail.select_all" if list => false,
                    "mail.spam" | "mail.not_spam" => false,
                    "mail.delete" => {
                        let label = if marked {
                            t!("Delete selected ({count})", count)
                        } else {
                            label.into()
                        };
                        delete = Some(item(key, command, &label));
                        continue;
                    }
                    _ => continue,
                };
                let label = match (command, selected) {
                    ("mail.toggle_seen", Some(m)) if !marked => {
                        if m.seen {
                            "Mark as unread"
                        } else {
                            "Mark as read"
                        }
                    }
                    ("mail.toggle_star", Some(m)) => {
                        if m.flagged {
                            "Remove star"
                        } else {
                            "Add star"
                        }
                    }
                    _ => label,
                };
                let dest = if primary { &mut main } else { &mut more };
                dest.push(item(key, command, label));
            }
            if let Some(r) =
                reading.filter(|r| r.has_page && robotou_core::graphics::cell_size().is_some())
            {
                main.push(item("o", "file.preview_rich", "Preview in workspace"));
                if r.can_toggle_body() {
                    more.insert(0, item("h", "mail.toggle_body", r.layout.inline.action()));
                }
            }
            if self.export.is_none() && count > 0 {
                let label = if count == 1 {
                    t!("Export .eml")
                } else {
                    t!("Export {count} messages (.mbox)", count)
                };
                let dest = if marked || reading.is_some() {
                    &mut main
                } else {
                    &mut more
                };
                dest.push(item("", &format!("mail.export {count}"), &label));
            }
            if self.sender_address().is_some() {
                more.push(item(
                    "",
                    "mail.sender_contact",
                    "Open sender in address book",
                ));
            }
            main.extend(delete);
        }
        if matches!(open.view, View::List) {
            let dest = if list { &mut more } else { &mut main };
            dest.push(item("U", "mail.local_drafts", "Local drafts"));
            dest.push(item("", "mail.contacts", "Contacts"));
            dest.push(item("", "mail.offline", "Offline mail"));
        }
        (main, more)
    }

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
                View::Compose(c) if c.sending || Self::compose_dirty(c) => {
                    vec![t!("new message")]
                }
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    fn save_state(&self) -> serde_json::Value {
        match self.place() {
            Some((account, folder)) if self.part == Part::Whole => {
                serde_json::json!({"account": account, "folder": folder})
            }
            _ => serde_json::Value::Null,
        }
    }

    fn launcher_badge(&self) -> Option<u64> {
        let State::Open(open) = &self.state else {
            return None;
        };
        if !self.keyring.is_generation_unlocked(self.seen) || open.boxes.is_empty() {
            return None;
        }
        open.boxes
            .iter()
            .map(|b| b.inbox.unread.map(u64::from))
            .sum()
    }

    fn title(&self) -> String {
        if self.part == Part::Panel {
            return "mail".into();
        }
        match &self.state {
            State::Open(open) if self.keyring.is_generation_unlocked(self.seen) => {
                let marked: usize = open.boxes.iter().map(|b| b.marks.len()).sum();
                let unread = self.launcher_badge().unwrap_or_default();
                match (marked, unread) {
                    (0, 0) => t!("Mail"),
                    (0, n) => t!("Mail ({n} unread)", n),
                    (count, 0) => t!("Mail ({count} marked)", count),
                    (count, n) => t!("Mail ({count} marked, {n} unread)", count, n),
                }
            }
            _ => t!("Mail (locked)"),
        }
    }

    fn set_scrollbar(&mut self, part: robotou_core::ScrollbarPart, first: usize) {
        if part == robotou_core::ScrollbarPart::MailRead {
            if let State::Open(open) = &mut self.state {
                if let View::Read(reading) = &mut open.view {
                    if reading.layout.inline.set_first(first) {
                        return;
                    }
                    if let Some(last) = reading.layout.inline.text_last {
                        reading.scroll = first.min(last);
                        return;
                    }
                    reading.scroll = first.min(
                        reading
                            .layout
                            .body
                            .len()
                            .saturating_sub(reading.layout.shown),
                    );
                }
            }
            return;
        }
        if !matches!(
            part,
            robotou_core::ScrollbarPart::MailFolders | robotou_core::ScrollbarPart::MailList
        ) {
            return;
        }
        if self.part == Part::Whole && part == robotou_core::ScrollbarPart::MailList {
            if let State::Open(open) = &mut self.state {
                if let Some(mailbox) = open.boxes.get_mut(open.current) {
                    mailbox.cursor.top = first.min(mailbox.row_count().saturating_sub(1));
                    mailbox.follow_selection = false;
                    mailbox.older(false);
                }
            }
            return;
        }
        let (_, selected_line) = self.lines(80);
        let State::Open(open) = &mut self.state else {
            return;
        };
        match &mut open.view {
            View::Folders(cursor, _) | View::MoveFolders(cursor, _) => {
                let count = open.boxes.get(open.current).map_or(0, |b| b.folders.len());
                let Some(line) = selected_line else { return };
                let rows = rows_from(line.saturating_sub(cursor.selected), count);
                set_first(cursor, first, &rows);
            }
            View::List if self.part == Part::Panel => {
                let count = self.panel_nodes().len();
                let Some(line) = selected_line else { return };
                let rows = rows_from(line.saturating_sub(self.tree.selected), count);
                set_first(&mut self.tree, first, &rows);
            }
            View::List => {
                let Some(box_) = open.boxes.get_mut(open.current) else {
                    return;
                };
                let Some(line) = selected_line else { return };
                let rows = rows_from(line.saturating_sub(box_.cursor.selected), box_.row_count());
                set_first(&mut box_.cursor, first, &rows);
            }
            _ => {}
        }
    }

    fn tooltip(&self, _: u16, row: u16) -> Option<Vec<String>> {
        if self.part == Part::Panel
            && matches!(&self.state, State::Open(o) if o.confirm.is_none() && matches!(o.view, View::List))
        {
            return self.tree.sticky.hint(row.into());
        }
        None
    }

    fn render(
        &mut self,
        mut area: Rect,
        buf: &mut Buffer,
        focused: bool,
        scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
    ) {
        self.account_radios.clear();
        if (matches!(&self.state, State::Open(o) if matches!(o.view, View::Read(_)))
            || self.outgoing.is_some()
            || self.quiet.is_some()
            || self.contact_view.is_some()
            || self.offline.view.is_some())
            && !self.keyring.is_generation_unlocked(self.seen)
        {
            self.follow_keyring();
        }
        if let Some(mut tools) = self.outgoing.take() {
            if tools.dropdown() {
                // Render the reader under the menu, without registering obscured scrollbars.
                // Keep the menu above any bitmap from the underlying message.
                robotou_core::graphics::capture(|| self.render(area, buf, false, &mut Vec::new()));
            }
            tools.render(area, buf);
            self.outgoing = Some(tools);
            return;
        }
        if let Some((field, invalid)) = &self.quiet {
            desktop::quiet::render(field, *invalid, area, buf);
            return;
        }
        if let Some(view) = &mut self.contact_view {
            view.render(area, buf);
            return;
        }
        if let Some(view) = &mut self.offline.view {
            view.render(area, buf);
            return;
        }
        // Shown locked: open with the remembered passphrase, if there is one.
        if matches!(self.state, State::Locked(_)) {
            self.keyring.recall(self.vaults());
        }
        if self.render_setup(area, buf, focused)
            || self.render_whole_layout(area, buf, focused, scrollbars)
        {
            return;
        }
        let content_id = self.content.get();
        if self.part == Part::Whole {
            if let State::Open(open) = &mut self.state {
                if open.agent.visible && area.height >= 14 {
                    let bottom_height = (area.height * 2 / 5).max(6).min(area.height - 8);
                    let bottom = Rect::new(
                        area.x,
                        area.bottom() - bottom_height,
                        area.width,
                        bottom_height,
                    );
                    area.height -= bottom_height;
                    open.agent.render(bottom, (area.x, area.y), buf, focused);
                } else {
                    open.agent
                        .render(Rect::default(), (area.x, area.y), buf, focused);
                }
            }
        }
        if let State::Open(open) = &mut self.state {
            if let View::Read(reading) = &mut open.view {
                // The same rows the other views have above them: the last message, then a
                // question being asked.
                let top: Vec<Line<'static>> = self
                    .message
                    .iter()
                    .map(|(text, problem)| {
                        let color = if *problem { Color::Red } else { Color::Green };
                        Line::styled(text.clone(), Style::default().fg(color))
                    })
                    .chain(open.confirm.as_ref().map(confirm_line))
                    .collect();
                render_reading(
                    reading,
                    &top,
                    area,
                    (area.x, area.y),
                    buf,
                    focused,
                    &mut MailScrollRender {
                        generation: self.seen,
                        content_id,
                        scrollbars,
                    },
                );
                return;
            }
        }
        let (mut lines, selected) = self.lines(area.width);
        if let State::Open(open) = &self.state {
            if let View::AddAccount(form) = &open.view {
                self.account_radios = form.account_rows(
                    &mut lines,
                    3 + usize::from(self.message.is_some()) + usize::from(open.confirm.is_some()),
                    area,
                    (area.x, area.y),
                );
            }
        }
        let panel = self.part == Part::Panel;
        let metrics = match &self.state {
            State::Open(open) => match &open.view {
                View::Folders(cursor, _) | View::MoveFolders(cursor, _) => Some((
                    robotou_core::ScrollbarPart::MailFolders,
                    lines.len(),
                    area.height as usize,
                    cursor.top,
                )),
                View::List if panel => Some((
                    robotou_core::ScrollbarPart::MailFolders,
                    lines.len(),
                    area.height as usize,
                    self.tree.top,
                )),
                View::List => open.boxes.get(open.current).map(|box_| {
                    (
                        robotou_core::ScrollbarPart::MailList,
                        lines.len(),
                        area.height as usize,
                        box_.cursor.top,
                    )
                }),
                _ => None,
            },
            _ => None,
        };
        let content = robotou_core::scrollbar::content_area(
            area,
            metrics.is_some_and(|(_, total, shown, _)| total > shown),
        );
        let tree_nodes = (panel
            && matches!(&self.state, State::Open(open) if matches!(open.view, View::List)))
        .then(|| self.panel_nodes());
        let cursor = match &mut self.state {
            State::Open(open) => {
                let current = open.current;
                match &mut open.view {
                    View::Folders(c, _) | View::MoveFolders(c, _) => Some(c),
                    View::List if panel => Some(&mut self.tree),
                    View::List => open.boxes.get_mut(current).map(|b| &mut b.cursor),
                    _ => None,
                }
            }
            _ => None,
        };
        match (selected, cursor) {
            (Some(row), Some(cursor)) => {
                if let Some(nodes) = tree_nodes.as_ref() {
                    let first =
                        row.saturating_sub(cursor.selected.min(nodes.len().saturating_sub(1)));
                    let items = rows_from(first, nodes.len());
                    robotou_core::list::render_tree_rows(
                        content,
                        buf,
                        lines,
                        &items,
                        cursor,
                        |i| {
                            usize::from(matches!(
                                i.checked_sub(first).and_then(|j| nodes.get(j)),
                                Some(Node::Folder(..))
                            ))
                        },
                    );
                } else {
                    render_rows(content, buf, lines, row, cursor);
                }
            }
            _ => render_text(content, buf, lines),
        }
        let caret = robotou_core::caret::position(buf, content);
        if let (Some(caret), State::Open(open)) = (caret, &mut self.state) {
            let field = match &mut open.view {
                View::Read(reading) => reading.save.as_mut().map(|(_, field)| field),
                View::Compose(compose) => compose.form.focused_text_mut(),
                View::AddAccount(form) => form.focused_text_mut(),
                View::SigningIn(signing) => Some(&mut signing.pasted),
                _ => None,
            };
            if let Some(field) = field {
                field.suggestions.render(
                    content,
                    Rect::new(content.x, caret.y, content.width, 1),
                    (content.x, content.y),
                    buf,
                );
            }
        }
        if let Some((part, total, shown, first)) = metrics {
            let first = if tree_nodes.is_some() {
                self.tree.top
            } else {
                first
            };
            if let Some(region) = robotou_core::scrollbar::draw(
                area,
                robotou_core::ScrollPosition::new(total, shown, first),
                part,
                self.content.get(),
                focused,
                buf,
            ) {
                scrollbars.push(region);
            }
        }
    }

    fn popup_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if (robotou_core::suggest::save_key(&key) || key.code == KeyCode::Esc)
            && matches!(&self.state, State::Open(open) if open.confirm.is_none() &&
                matches!(open.view,View::AddAccount(_) | View::Compose(_)))
        {
            return self.handle_key(key, ctx);
        }
        Handled::No
    }

    fn handle_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> Handled {
        if !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && matches!(
                key.code,
                KeyCode::Char('C' | 'r' | 'R' | 'f' | 'u' | 's' | 'm' | 'J' | 'H' | 'K' | 'O')
            )
            && self.part != Part::Panel
            && self.contact_view.is_none()
            && self.offline.view.is_none()
            && self.pane_actions_available()
        {
            return Handled::No;
        }
        self.dispatch_input(key, ctx)
    }

    /// An open field list takes clicks first. Otherwise folder and message lists take clicks and
    /// the wheel (a double click opens, as Enter does); the wheel scrolls a message being read.
    fn handle_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        if matches!(self.state, State::Open(_)) && !self.keyring.is_generation_unlocked(self.seen) {
            self.follow_keyring();
            return Handled::Yes;
        }
        if matches!(
            ev.kind,
            MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
        ) {
            self.keyring.touch_generation(self.seen);
        }
        if let Some(tools) = &mut self.outgoing {
            if let Some(key) = tools.category_click(ev) {
                self.tools_key(key);
            }
            return Handled::Yes;
        }
        if self.quiet.is_some() {
            return Handled::Yes;
        }
        if let Some(view) = &mut self.contact_view {
            view.mouse(ev);
            return Handled::Yes;
        }
        let client = self.cache_client();
        if let Some(view) = &mut self.offline.view {
            view.mouse(ev, ctx.double_click(), client.as_ref());
            return Handled::Yes;
        }
        if let State::Open(open) = &mut self.state {
            let field = match &mut open.view {
                View::Read(reading) => reading.save.as_mut().map(|(_, field)| field),
                View::Compose(compose) if !compose.sending => compose.form.focused_text_mut(),
                View::Compose(_) => None,
                View::AddAccount(form) => form.focused_text_mut(),
                View::SigningIn(signing) => Some(&mut signing.pasted),
                _ => None,
            };
            if field.is_some_and(|field| field.suggestion_mouse(&ev)) {
                self.keyring.touch_generation(self.seen);
                return Handled::Yes;
            }
            if open.confirm.is_some() {
                return Handled::No;
            }
            if let (View::Read(r), MouseEventKind::Down(MouseButton::Left)) = (&open.view, ev.kind)
            {
                let at = Position::new(ev.column, ev.row);
                if let Some((_, region)) = self
                    .whole_layout
                    .tabs
                    .iter()
                    .find(|(hit, _)| hit.contains(at))
                {
                    self.region = *region;
                    open.agent.focused = *region == MailRegion::Agent;
                    return Handled::Yes;
                }
                if let Some(hit) = r.layout.category_hit.filter(|hit| {
                    r.save.is_none() && self.whole_layout.content.contains(at) && hit.contains(at)
                }) {
                    let account = r.account;
                    let identity = robotou_mail::offline::Identity {
                        folder: r.folder.clone(),
                        epoch: r.uid_validity,
                        uid: r.uid,
                    };
                    self.region = MailRegion::Content;
                    self.show_categories_at(account, identity, Some(hit));
                    return Handled::Yes;
                }
            }
            if let (View::AddAccount(form), MouseEventKind::Down(MouseButton::Left)) =
                (&mut open.view, ev.kind)
            {
                if let Some(&(_, i, j)) = self
                    .account_radios
                    .iter()
                    .find(|(r, _, _)| r.contains((ev.column, ev.row).into()))
                {
                    if form.focused_label() == ADDRESS {
                        Self::fill_from_address(form);
                    }
                    form.radio(i, j);
                    Self::form_shows(form);
                    self.account_radios.clear();
                    self.region = MailRegion::Content;
                    return Handled::Yes;
                }
            }
        }
        if self.setup_click(ev, ctx) {
            return Handled::Yes;
        }
        if self.part == Part::Whole && matches!(self.state, State::Open(_)) {
            let at = Position::new(ev.column, ev.row);
            // Press and release can arrive before the next paint. A release over
            // the old region must not undo a tab change or take keyboard focus.
            if !matches!(
                ev.kind,
                MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            ) {
                return Handled::No;
            }
            if self.whole_layout.agent.contains(at) {
                if self.whole_layout.agent.height == 1
                    && !matches!(ev.kind, MouseEventKind::Down(MouseButton::Left))
                {
                    return Handled::Yes;
                }
                let previous = self.region;
                self.region = MailRegion::Agent;
                if !self.keyring.is_generation_unlocked(self.seen) {
                    self.follow_keyring();
                    return Handled::Yes;
                }
                // Do not retain the keyring mutex while Agent approval/rejection reacquires it.
                let action = if let State::Open(open) = &mut self.state {
                    open.agent.handle_mouse(ev)
                } else {
                    AgentPanelAction::PassThrough
                };
                match action {
                    AgentPanelAction::Settings => {
                        self.region = previous;
                        ctx.run("settings.agent", Vec::new());
                        return Handled::Yes;
                    }
                    AgentPanelAction::Handled | AgentPanelAction::Unfocus => {
                        self.keyring.touch_generation(self.seen);
                        return Handled::Yes;
                    }
                    AgentPanelAction::LoadDraft(draft) => {
                        if !self.keyring.touch_generation(self.seen) {
                            self.follow_keyring();
                            return Handled::Yes;
                        }
                        self.compose_agent_draft(*draft);
                        return Handled::Yes;
                    }
                    AgentPanelAction::PassThrough => {}
                }
            }
            if self.whole_layout.list.contains(at) {
                self.region = MailRegion::List;
                if let State::Open(open) = &mut self.state {
                    open.agent.focused = false;
                }
                return self.whole_list_mouse(ev, ctx);
            }
            if self.whole_layout.content.contains(at) {
                self.region = MailRegion::Content;
                let selector = matches!(&self.state, State::Open(open) if matches!(open.view, View::Folders(_, _) | View::MoveFolders(_, _)));
                if selector && self.whole_layout.selector_inner.contains(at) {
                    let mut inner_ev = ev;
                    inner_ev.column = inner_ev
                        .column
                        .saturating_sub(self.whole_layout.selector_inner.x);
                    inner_ev.row = inner_ev
                        .row
                        .saturating_sub(self.whole_layout.selector_inner.y);
                    let selected = match &self.state {
                        State::Open(open) => match &open.view {
                            View::Folders(cursor, _) | View::MoveFolders(cursor, _) => {
                                Some(self.whole_layout.selector_first + cursor.selected)
                            }
                            _ => None,
                        },
                        _ => None,
                    };
                    return self.list_mouse(inner_ev, selected, ctx);
                }
                if let State::Open(open) = &mut self.state {
                    open.agent.focused = false;
                    if let View::Read(reading) = &mut open.view {
                        if reading.save.is_none()
                            && ev.kind == MouseEventKind::Down(MouseButton::Left)
                        {
                            let layout = &mut reading.layout;
                            if let Some(target) = layout.inline.link(at, &layout.text_links) {
                                if !ctx.double_click() {
                                    match target {
                                        robotou_core::graphics::HtmlLink::Anchor(y) => {
                                            layout.inline.set_first(y);
                                        }
                                        robotou_core::graphics::HtmlLink::Url(url) => {
                                            if robotou_core::links::web_url(&url).is_none()
                                                || !(self.open_url)(&url)
                                            {
                                                ctx.notify(t!("Cannot open this web link."));
                                            }
                                        }
                                    }
                                }
                                return Handled::Yes;
                            }
                        }
                        if reading.save.is_none()
                            && reading.layout.inline.mouse(ev, ctx.double_click())
                        {
                            return Handled::Yes;
                        }
                        match ev.kind {
                            MouseEventKind::ScrollUp => {
                                reading.scroll = reading.scroll.saturating_sub(WHEEL_STEP)
                            }
                            MouseEventKind::ScrollDown => reading.scroll += WHEEL_STEP,
                            _ => {}
                        }
                    }
                }
                if matches!(
                    ev.kind,
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                ) {
                    return Handled::Yes;
                }
            }
        }
        // Each folder or message is one row whatever the width. An open message has no selected
        // row, and wrapping a long one on every wheel step would be slow.
        let reading = matches!(&self.state, State::Open(o) if matches!(o.view, View::Read(_)));
        let selected_line = if reading { None } else { self.lines(80).1 };
        if self.part == Part::Panel {
            let listing = matches!(&self.state, State::Open(o) if o.confirm.is_none() && matches!(o.view, View::List));
            let Some(line) = selected_line.filter(|_| listing) else {
                return Handled::No;
            };
            let count = self.panel_nodes().len();
            let rows = rows_from(
                line.saturating_sub(self.tree.selected.min(count.saturating_sub(1))),
                count,
            );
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

    fn agent_mailbox(&self) -> Option<&dyn robotou_core::pane::AgentMailbox> {
        (self.part == Part::Whole).then_some(self)
    }
    fn scheduled_refresh(
        &mut self,
        managed: bool,
        start: bool,
    ) -> Vec<std::sync::mpsc::Receiver<bool>> {
        self.managed_refresh = managed;
        if start && matches!(self.state, State::Locked(_)) {
            self.keyring.recall(self.vaults());
        }
        if !start || !self.keyring.is_generation_unlocked(self.seen) {
            return vec![];
        }
        let Some(open) = self.open_mut() else {
            return vec![];
        };
        if !Self::may_refresh(open) {
            // The fallback must keep counting even while a search or editor
            // owns the foreground. Never change the selected folder.
            return open
                .boxes
                .iter()
                .filter(|b| b.worker.watching())
                .map(|b| b.worker.track_refresh("INBOX".into(), PAGE))
                .collect();
        }
        let mut jobs = Vec::new();
        for mailbox in &mut open.boxes {
            mailbox.last_bg_refresh = Instant::now();
            jobs.push(mailbox.worker.track_refresh(mailbox.folder.clone(), PAGE));
            if mailbox.worker.watching() && !mailbox.folder.eq_ignore_ascii_case("INBOX") {
                jobs.push(mailbox.worker.track_refresh("INBOX".into(), PAGE));
            }
        }
        jobs
    }

    fn set_desktop_notifications(&mut self, enabled: bool) {
        self.desktop.enable(enabled && self.live_refresh);
    }

    fn set_live_refresh(&mut self, enabled: bool) {
        self.live_refresh = enabled;
        if !enabled {
            self.desktop.enable(false);
            self.arrivals = 0;
        }
        self.sync_watches();
    }

    fn tick_ctx(&mut self, ctx: &mut Ctx) -> bool {
        let changed = self.tick();
        // Only explicit sign-in can offer setup. No account data crosses into Calendar.
        if let State::Open(open) = &mut self.state {
            if std::mem::take(&mut open.offer_calendar)
                && self.keyring.is_generation_unlocked(self.seen)
            {
                ctx.run("sync.offer_calendar", Vec::new());
            }
        }
        let n = std::mem::take(&mut self.arrivals);
        let unlocked = self.live_refresh && self.keyring.is_generation_unlocked(self.seen);
        let delivery = self.desktop.poll(&self.keyring, self.seen);
        if unlocked && delivery == Some(desktop::Delivery::Open) {
            ctx.run("mail.open_tui", Vec::new());
        }
        let failed = delivery == Some(desktop::Delivery::Unavailable) && unlocked;
        if failed {
            ctx.notify(t!(
                "Desktop notifications unavailable; keeping terminal alerts"
            ));
        }
        if n > 0 && unlocked {
            self.desktop
                .notify(&self.keyring, self.seen, self.path.clone());
            ctx.notify(t!("{n} new unread message(s)", n));
        }
        changed || (unlocked && (n > 0 || delivery.is_some()))
    }

    fn set_preview_visible(&mut self, visible: bool) {
        if !visible {
            if let Some(open) = self.open_mut() {
                if let View::Read(reading) = &mut open.view {
                    reading.layout.inline.release();
                }
            }
        }
    }

    fn tick(&mut self) -> bool {
        let mut changed =
            self.tick_mail() | self.poll_export() | self.poll_offline() | self.checkpoint(false);
        if let State::Open(open) = &self.state {
            let profile = open
                .boxes
                .first()
                .and_then(|b| b.worker.local())
                .unwrap_or_else(|| {
                    robotou_mail::offline::Local::orphaned(
                        &self.keyring,
                        self.seen,
                        open.vault.path(),
                    )
                });
            let workers: Vec<_> = open.boxes.iter().map(|b| &b.worker).collect();
            if self.scheduler.tick(profile, &workers) {
                self.warn(t!("Review scheduled mail in Outbox (B)."));
                changed = true;
            }
        } else {
            self.scheduler = Default::default();
        }
        if let Some(open) = self.open_mut() {
            if let View::Read(reading) = &mut open.view {
                changed |= reading.layout.inline.tick();
            }
        }
        changed |= self.outgoing.as_mut().is_some_and(outgoing::Tools::tick);
        if let Some(open) = self.open_mut() {
            if let View::Compose(c) = &mut open.view {
                if let Some(ticket) = &c.ticket {
                    let status = ticket.status();
                    let now = (status.seconds, status.phase);
                    changed |= c.countdown.replace(now) != Some(now);
                }
            }
        }
        self.sync_watches();
        if self.part == Part::Whole {
            if let State::Open(open) = &mut self.state {
                let account = open
                    .vault
                    .accounts
                    .get(open.current)
                    .map(|a| a.address.as_str());
                let mailbox = open.boxes.get(open.current);
                let folder = mailbox.map(|b| b.folder.as_str());
                let selected = mailbox.and_then(Mailbox::selected);
                open.agent.sync_context(
                    account,
                    folder,
                    selected.map(|m| m.uid),
                    selected.map(|m| m.subject.as_str()),
                );
                changed |= open.agent.poll();
            }
        }
        if changed {
            self.content.changed();
        }
        changed
    }

    fn wants_esc(&self) -> bool {
        if self.outgoing.is_some()
            || self.quiet.is_some()
            || self.contact_view.is_some()
            || self.offline.view.is_some()
        {
            return true;
        }
        match &self.state {
            State::Open(open)
                if open.agent.focused || open.agent.session.pending_action().is_some() =>
            {
                true
            }
            State::Open(open) if open.confirm.is_some() => true,
            State::Open(open) if matches!(open.view, View::List) => {
                open.boxes.iter().any(|b| !b.marks.is_empty())
            }
            State::Open(open) => !matches!(open.view, View::List),
            State::Create { again, .. } => again.is_some(),
            _ => false,
        }
    }

    fn esc_hint(&self) -> String {
        if self.outgoing.is_some()
            || self.quiet.is_some()
            || self.contact_view.is_some()
            || self.offline.view.is_some()
        {
            return t!("back");
        }
        if let State::Open(open) = &self.state {
            if open.confirm.is_some() {
                return "cancel".into();
            }
            if open.agent.focused {
                return if open.agent.session.pending_action().is_some() {
                    "Reject"
                } else if open.agent.session.is_busy() {
                    "cancel"
                } else {
                    "back"
                }
                .into();
            }
            if matches!(&open.view, View::Read(r) if r.save.is_none()) {
                if self.region == MailRegion::List && open.boxes.iter().any(|b| !b.marks.is_empty())
                {
                    return "clear".into();
                }
                return "back".into();
            }
        }
        "cancels".into()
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
        if (self.outgoing.is_some()
            || self.quiet.is_some()
            || self.contact_view.is_some()
            || self.offline.view.is_some())
            && !matches!(id, "mail.lock" | "mail.paste")
        {
            return false;
        }
        if id == "mail.sender_contact" && args.is_empty() {
            if self.keyring.touch_generation(self.seen) {
                if let Some(address) = self.sender_address() {
                    ctx.run("personal.sender_contact", vec![address.to_owned()]);
                }
            }
            return true;
        }
        if id == "personal.contact_mail" && self.part == Part::Whole {
            let [address] = args else { return false };
            self.follow_keyring();
            self.last_key = Instant::now();
            self.keyring.touch();
            self.go(Go::Contact(address.clone()));
            return true;
        }
        if id == "mail.export" && args.len() == 1 {
            return args[0]
                .parse()
                .is_ok_and(|count| self.export_selected(count));
        }
        if let Some(&(_, _, _, code)) = MESSAGE_ACTIONS.iter().find(|action| action.0 == id) {
            if !args.is_empty()
                || !self
                    .context_menu()
                    .iter()
                    .any(|item| item.command.as_str() == id)
            {
                return false;
            }
            let modifiers = if id == "mail.select_all" {
                KeyModifiers::CONTROL
            } else {
                KeyModifiers::NONE
            };
            self.dispatch_input(KeyEvent::new(code, modifiers), ctx);
            return true;
        }
        if id == "mail.local_drafts" && self.keyring.touch_generation(self.seen) {
            self.show_recovery();
            return true;
        }
        if id == "mail.contacts" && self.keyring.touch_generation(self.seen) {
            self.show_contacts();
            return true;
        }
        if id == "mail.offline" && self.keyring.touch_generation(self.seen) {
            self.show_offline();
            return true;
        }
        // The panel's toolbar: the keys that write and read the folders again.
        let panel_key = match id {
            "mail.write" => Some(KeyCode::Char('n')),
            "mail.refresh" => Some(KeyCode::F(5)),
            _ => None,
        };
        if let Some(c) = panel_key.filter(|_| self.part == Part::Panel) {
            self.handle_key(KeyEvent::new(c, KeyModifiers::NONE), ctx);
            return true;
        }
        match id {
            "mail.paste" => {
                if matches!(self.state, State::Open(_)) && !self.keyring.touch_generation(self.seen)
                {
                    self.follow_keyring();
                } else {
                    self.paste(args.first().map(String::as_str).unwrap_or_default());
                }
                true
            }
            "mail.lock" => {
                self.lock_on_purpose();
                true
            }
            "mail.toggle_body"
                if self.pane_actions_available() && self.keyring.touch_generation(self.seen) =>
            {
                if let State::Open(open) = &mut self.state {
                    if let View::Read(r) = &mut open.view {
                        if r.can_toggle_body() {
                            self.region = MailRegion::Content;
                            r.layout.inline.toggle();
                            return true;
                        }
                    }
                }
                false
            }
            "mail.page" if self.part == Part::Whole => {
                if self.pane_actions_available() && self.keyring.touch_generation(self.seen) {
                    self.request_page();
                    for (command, args) in self.asks.drain(..) {
                        ctx.run(command, args);
                    }
                }
                true
            }
            _ if self.part == Part::Whole => match Go::parse(id, args) {
                Ok(go) => {
                    if go == Go::New {
                        self.follow_keyring();
                    }
                    self.last_key = Instant::now();
                    self.keyring.touch();
                    self.go(go);
                    true
                }
                Err(_) => false,
            },
            _ => false,
        }
    }
}

impl MailPane {
    fn agent_key(&mut self, key: KeyEvent, ctx: &mut Ctx) -> bool {
        let action = {
            let State::Open(open) = &mut self.state else {
                return false;
            };
            // Region navigation leaves an outstanding approval untouched.
            if open.confirm.is_some() || (key.code == KeyCode::F(6) && key.modifiers.is_empty()) {
                return false;
            }
            if key.code == KeyCode::Char('g') && key.modifiers.contains(KeyModifiers::CONTROL) {
                if key.kind != KeyEventKind::Press {
                    return true;
                }
                open.agent.visible = !open.agent.visible;
                if !open.agent.visible {
                    open.agent.focused = false;
                    if self.region == MailRegion::Agent {
                        self.region = MailRegion::Content;
                    }
                }
                return true;
            }
            if key.code == KeyCode::Char('o') && key.modifiers.contains(KeyModifiers::CONTROL) {
                open.agent
                    .last_draft()
                    .cloned()
                    .map(|d| AgentPanelAction::LoadDraft(Box::new(d)))
                    .unwrap_or(AgentPanelAction::Handled)
            } else if open.agent.visible && open.agent.focused {
                if matches!(key.code, KeyCode::Tab | KeyCode::BackTab)
                    && open.agent.input.is_empty()
                {
                    open.agent.focused = false;
                    self.region = MailRegion::Content;
                    return true;
                }
                open.agent.handle_key(key)
            } else if open.agent.visible
                && key.code == KeyCode::Char('j')
                && key.modifiers.contains(KeyModifiers::CONTROL)
                && !matches!(
                    open.view,
                    View::Compose(_) | View::AddAccount(_) | View::SigningIn(_)
                )
                && open.confirm.is_none()
            {
                open.agent.focused = true;
                self.region = MailRegion::Agent;
                return true;
            } else {
                return false;
            }
        };
        match action {
            AgentPanelAction::LoadDraft(draft) => self.compose_agent_draft(*draft),
            AgentPanelAction::Settings => ctx.run("settings.agent", Vec::new()),
            AgentPanelAction::Unfocus => self.region = MailRegion::Content,
            AgentPanelAction::Handled => {}
            AgentPanelAction::PassThrough => return false,
        }
        true
    }

    fn compose_agent_draft(&mut self, draft: crate::agent::ComposedDraft) {
        if self.has_dirty_compose() {
            self.warn(t!(
                "Save or discard the current draft before loading the Agent draft."
            ));
            return;
        }
        let Some(open) = self.open_mut() else { return };
        let account = open
            .vault
            .accounts
            .iter()
            .position(|a| a.address.eq_ignore_ascii_case(&draft.account))
            .unwrap_or(open.current);
        let mail_draft = Draft {
            to: draft.to,
            cc: draft.cc,
            bcc: draft.bcc,
            subject: draft.subject,
            body: draft.body,
            attachments: Vec::new(),
            inline_attachments: Vec::new(),
            in_reply_to: draft.in_reply_to,
            references: draft.references,
        };
        self.compose(account, mail_draft, None);
    }

    fn cycle_region(&mut self) {
        let agent_visible = matches!(&self.state, State::Open(open) if open.agent.visible);
        self.region = match (self.region, agent_visible) {
            (MailRegion::List, true) if self.setup.is_empty_screen() => MailRegion::Agent,
            (MailRegion::List, _) => MailRegion::Content,
            (MailRegion::Content, true) => MailRegion::Agent,
            (MailRegion::Content, false) | (MailRegion::Agent, _) => MailRegion::List,
        };
        if let State::Open(open) = &mut self.state {
            open.agent.focused = self.region == MailRegion::Agent;
        }
    }

    #[cfg(test)]
    pub(crate) fn set_agent_session_for_test(&mut self, session: crate::agent::MailAgentSession) {
        if let State::Open(open) = &mut self.state {
            open.agent = MailAgentPanel::with_bound_session(
                session,
                Arc::clone(&self.keyring),
                self.seen,
                self.agent_outcomes.clone(),
            );
        }
    }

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
        if self.part == Part::Whole
            && key.code == KeyCode::F(6)
            && key.modifiers.is_empty()
            && matches!(&self.state, State::Open(open) if open.confirm.is_none() && !matches!(open.view, View::AddAccount(_) | View::SigningIn(_)))
        {
            if key.kind == KeyEventKind::Press {
                self.cycle_region();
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
                        *again = Some(Field::secret());
                    }
                    Some(a) if a.text.is_empty() => {}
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

    fn whole_list_mouse(&mut self, ev: MouseEvent, ctx: &mut Ctx) -> Handled {
        let hits = self.whole_layout.list_hits.clone();
        let at = Position::new(ev.column, ev.row);
        let Some(open) = self.open_mut() else {
            return Handled::No;
        };
        if open.confirm.is_some() {
            return Handled::No;
        }
        let current = open.current;
        let Some(mailbox) = open.boxes.get_mut(current) else {
            return Handled::No;
        };
        match ev.kind {
            MouseEventKind::ScrollUp => {
                mailbox.cursor.top = mailbox.cursor.top.saturating_sub(WHEEL_STEP);
                mailbox.follow_selection = false;
                return Handled::Yes;
            }
            MouseEventKind::ScrollDown => {
                mailbox.cursor.top = mailbox
                    .cursor
                    .top
                    .saturating_add(WHEEL_STEP)
                    .min(mailbox.row_count().saturating_sub(1));
                mailbox.follow_selection = false;
                mailbox.older(false);
                return Handled::Yes;
            }
            MouseEventKind::Down(MouseButton::Left | MouseButton::Right) => {}
            _ => return Handled::No,
        }
        let Some((rect, index)) = hits.iter().find(|(rect, _)| rect.contains(at)) else {
            return Handled::Yes;
        };
        let old = mailbox.selected().map(|message| mailbox.key(message.uid));
        mailbox.cursor.selected = *index;
        mailbox.follow_selection = true;
        let selected = mailbox.selected().map(|message| mailbox.key(message.uid));
        let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
        let shift = ev.modifiers.contains(KeyModifiers::SHIFT);
        let checkbox = ev.column == rect.x && ev.row == rect.y && !shift;
        if ev.kind == MouseEventKind::Down(MouseButton::Right)
            && selected
                .as_ref()
                .is_some_and(|key| mailbox.marks.contains(key))
        {
            return Handled::Yes;
        }
        if ev.kind == MouseEventKind::Down(MouseButton::Left) && (ctrl || checkbox) {
            if ctx.double_click() {
                return Handled::Yes;
            }
            if let Some(key) = selected {
                mailbox.marks.toggle(key);
            }
        } else if ev.kind == MouseEventKind::Down(MouseButton::Left) && shift {
            if let (Some(from), Some(to)) = (old, selected) {
                mailbox.marks.range(&mailbox.shown_keys(), &from, &to);
            }
        } else {
            for box_ in &mut open.boxes {
                box_.marks.clear();
            }
        }
        if ev.kind == MouseEventKind::Down(MouseButton::Left)
            && ev.modifiers.is_empty()
            && !checkbox
            && !ctx.double_click()
        {
            self.open_selected(Then::Read);
        }
        Handled::Yes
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
            View::Folders(cursor, _) | View::MoveFolders(cursor, _) => {
                let count = open.boxes.get(current).map_or(0, |b| b.folders.len());
                Some((cursor, count, false))
            }
            View::List => open.boxes.get_mut(current).map(|b| {
                let count = b.row_count();
                (&mut b.cursor, count, true)
            }),
            _ => None,
        };
        let (Some((cursor, count, message_list)), Some(line)) = (list, selected_line) else {
            return Handled::No;
        };
        let old_selected = cursor.selected;
        let rows = rows_from(line - cursor.selected, count);
        let activate = if message_list {
            ev.kind == MouseEventKind::Down(MouseButton::Left)
                && ev.modifiers.is_empty()
                && !ctx.double_click()
        } else {
            ctx.double_click()
        };
        let action = cursor.mouse(&ev, activate, &rows);
        if message_list
            && matches!(
                ev.kind,
                MouseEventKind::Down(MouseButton::Left | MouseButton::Right)
            )
            && action.is_some()
        {
            let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
            let shift = ev.modifiers.contains(KeyModifiers::SHIFT);
            if ev.kind == MouseEventKind::Down(MouseButton::Left) && !ctrl && !shift {
                for b in &mut open.boxes {
                    b.marks.clear();
                }
            } else {
                let b = &mut open.boxes[current];
                let old = b.messages.get(old_selected).map(|m| b.key(m.uid));
                let key = b.selected().map(|m| b.key(m.uid));
                if ev.kind == MouseEventKind::Down(MouseButton::Left) && ctrl {
                    if let Some(key) = key {
                        b.marks.toggle(key);
                    }
                } else if ev.kind == MouseEventKind::Down(MouseButton::Left) && shift {
                    if let (Some(from), Some(to)) = (old, key) {
                        b.marks.range(&b.shown_keys(), &from, &to);
                    }
                } else if key.as_ref().is_none_or(|key| !b.marks.contains(key)) {
                    for b in &mut open.boxes {
                        b.marks.clear();
                    }
                }
            }
        }
        if message_list && ev.kind == MouseEventKind::ScrollDown {
            open.boxes[current].older(false);
        }
        match action {
            Some(ListMouse::Activate) if ev.modifiers.is_empty() => self.handle_key(enter(), ctx),
            Some(_) => {
                self.last_key = Instant::now();
                self.keyring.touch();
                Handled::Yes
            }
            None => Handled::No,
        }
    }

    fn sync_watches(&self) {
        if let State::Open(open) = &self.state {
            let active = self.live_refresh.then_some((&self.keyring, self.seen));
            for b in &open.boxes {
                b.worker.watch_inbox(active);
            }
        }
    }

    fn announce(&mut self, n: usize) {
        if n == 0 {
            return;
        }
        if self.live_refresh {
            self.arrivals = self.arrivals.saturating_add(n);
        }
        if !matches!(self.message, Some((_, true))) {
            self.say(t!("{n} new unread message(s)", n));
        }
    }

    fn may_refresh(open: &Open) -> bool {
        open.confirm.is_none()
            && !matches!(
                open.view,
                View::Compose(_) | View::AddAccount(_) | View::SigningIn(_)
            )
            && !matches!(open.view, View::Folders(_, Some(_)))
            && open
                .boxes
                .iter()
                .all(|mailbox| mailbox.search_input.is_none() && !mailbox.search_active)
    }

    fn tick_mail(&mut self) -> bool {
        let mut changed = false;
        if self
            .sibling_generation
            .is_some_and(|generation| generation != robotou_vault::registry_generation())
        {
            self.refresh_sibling();
            if matches!(self.state, State::Create { .. })
                && matches!(self.start(), State::Locked(_))
            {
                self.state = State::Locked(Field::secret());
                changed = true;
            }
        }
        let mut followed =
            changed | self.follow_keyring() | self.follow_saves() | self.drain_renewed_accounts();
        if let State::Open(open) = &mut self.state {
            match &mut open.view {
                View::Read(reading) => {
                    if let Some((_, field)) = &mut reading.save {
                        followed |= field.poll_suggestions();
                    }
                }
                View::Compose(compose) => {
                    if let Some(field) = compose.form.focused_text_mut() {
                        followed |= field.poll_suggestions();
                    }
                }
                _ => {}
            }
        }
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
                    let part = self.part;
                    let boxes = vault
                        .accounts
                        .iter()
                        .cloned()
                        .map(|a| Mailbox::for_part(part, a, &vault, &self.keyring, self.seen))
                        .collect();
                    let n = vault.accounts.len();
                    let agent_accounts = vault.accounts.clone();
                    let on_renewed = self.account_renewed_callback();
                    let agent = if let Some(mut pending) = self.parked_agent.take() {
                        pending.resume_pending_after_unlock(
                            agent_accounts.clone(),
                            vault.path(),
                            Some(on_renewed.clone()),
                            Arc::clone(&self.keyring),
                            self.seen,
                            self.agent_outcomes.clone(),
                        );
                        pending
                    } else {
                        MailAgentPanel::new_bound(
                            agent_accounts,
                            vault.path(),
                            Some(on_renewed),
                            Arc::clone(&self.keyring),
                            self.seen,
                            self.agent_outcomes.clone(),
                        )
                    };
                    self.state = State::Open(Box::new(Open {
                        offer_calendar: false,
                        vault,
                        boxes,
                        current: 0,
                        view: View::List,
                        confirm: None,
                        bulks: std::collections::HashMap::new(),
                        next_bulk: 1,
                        next_compose_id: 1,
                        pending_draft_saves: std::collections::VecDeque::new(),
                        pending_mutations: Vec::new(),
                        agent,
                    }));
                    self.last_key = Instant::now();
                    self.saves_seen = VAULT_SAVES.load(std::sync::atomic::Ordering::SeqCst);
                    if let Some(go) = self.go.take() {
                        self.go(go);
                    }
                    if self.message.is_none() {
                        self.say(t!("unlocked: {n} accounts", n));
                    }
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
        let mut dirty = followed;
        let legacy_refresh = !self.managed_refresh && self.part == Part::Whole;
        let Some(open) = self.open_mut() else {
            return followed;
        };
        if legacy_refresh && Self::may_refresh(open) {
            for mailbox in &mut open.boxes {
                if mailbox.last_bg_refresh.elapsed() >= Duration::from_secs(60) {
                    mailbox.last_bg_refresh = Instant::now();
                    mailbox.worker.send_background(Request::List {
                        folder: mailbox.folder.clone(),
                        count: PAGE,
                    });
                }
            }
        }
        let mut replies = Vec::new();
        for (i, b) in open.boxes.iter_mut().enumerate() {
            if let Some(rx) = b.startup.take() {
                match rx.try_recv() {
                    Err(TryRecvError::Empty) => b.startup = Some(rx),
                    Ok(Some(results)) if b.messages.is_empty() && !b.search_active => {
                        b.cached = results
                            .hits
                            .iter()
                            .filter(|h| h.folder == b.folder)
                            .take(50)
                            .map(|h| {
                                format!(
                                    "{} · {} · {}",
                                    h.synced_utc(),
                                    h.summary.from,
                                    h.summary.subject
                                )
                            })
                            .collect();
                        dirty |= !b.cached.is_empty();
                    }
                    _ => {}
                }
            }
            while let Some(r) = b.worker.try_recv() {
                replies.push((i, r));
            }
        }
        let signed_in = match &open.view {
            View::SigningIn(s) => s.done.try_recv().ok(),
            _ => None,
        };
        for (i, r) in replies {
            self.take_reply(i, r);
            dirty = true;
        }
        if let Some(open) = self.open_mut() {
            for b in &mut open.boxes {
                if let Some(sync) = b
                    .worker
                    .local()
                    .and_then(|l| l.sync_snapshot(Some(b.sync.revision)))
                {
                    if let Some(c) = sync.folder("INBOX") {
                        b.inbox.unread = c.unread;
                    }
                    b.sync = sync;
                    dirty = true;
                }
            }
        }
        if let Some(result) = signed_in {
            if let Some(open) = self.open_mut() {
                if let View::SigningIn(s) = std::mem::replace(&mut open.view, View::List) {
                    self.signed_in(s.form, result);
                }
            }
            dirty = true;
        }
        dirty
    }

    fn mail_hints(&self) -> Vec<(String, String)> {
        const LIST_HINTS: &[(&str, &str)] = &[
            ("Space", "Select / deselect message"),
            ("Ctrl+A", "select all"),
            ("Shift+↑/↓", "Extend selection"),
            ("Enter", "read"),
            ("Ctrl+F", "search"),
            ("U", "Local drafts"),
            ("N", "Desktop quiet hours"),
            ("B", "Outbox"),
            ("!/*/@", "filters"),
            ("T", "threads"),
            ("n", "write"),
            ("Delete", "delete"),
            ("F5", "refresh"),
            ("F", "folders"),
            ("Tab", "next account"),
            ("A", "add account"),
            ("L", "lock"),
        ];
        if self.outgoing.is_some()
            || self.quiet.is_some()
            || self.contact_view.is_some()
            || self.offline.view.is_some()
        {
            return vec![("Esc".into(), t!("back")), ("L".into(), t!("lock"))];
        }
        let pairs: &[(&str, &str)] = match &self.state {
            State::Open(open)
                if matches!(
                    open.confirm,
                    Some(Confirm::DeleteMessage { .. } | Confirm::DeleteMessages(_))
                ) =>
            {
                &[("Delete / y", "confirm"), ("Esc", "cancel")]
            }
            State::Open(open) if open.confirm.is_some() => &[("y", "yes"), ("other", "no")],
            State::Open(open) if open.agent.visible && open.agent.focused => {
                if open.agent.session.pending_action().is_some() {
                    &[("y", "Approve"), ("n", "Reject"), ("Esc", "Reject")]
                } else if open.agent.session.is_busy() {
                    &[("Esc", "cancel")]
                } else {
                    &[
                        ("Enter", "Send to Mail Agent"),
                        ("Ctrl+U", "clear"),
                        ("Esc", "back"),
                        ("Ctrl+G", "Toggle Mail Agent"),
                    ]
                }
            }
            State::Open(open)
                if self.part == Part::Panel
                    && open.boxes.is_empty()
                    && matches!(open.view, View::List)
                    && robotou_core::graphics::cell_size().is_some() =>
            {
                &[
                    ("Enter", "add account"),
                    ("A", "add account"),
                    ("L", "lock"),
                ]
            }
            State::Open(open) if self.part == Part::Panel && matches!(open.view, View::List) => &[
                ("Enter", "open"),
                ("→/←", "expand/collapse"),
                ("n", "write"),
                ("A", "add account"),
                ("X", "remove account"),
                ("F5", "refresh"),
                ("L", "lock"),
            ],
            State::Open(open)
                if self.region == MailRegion::List
                    && !self.whole_layout.list.is_empty()
                    && matches!(open.view, View::Read(_) | View::Compose(_)) =>
            {
                LIST_HINTS
            }
            State::Open(open) => match &open.view {
                View::List if open.boxes.is_empty() => &[
                    ("Enter", "add account"),
                    ("A", "add account"),
                    ("B", "Outbox"),
                    ("L", "lock"),
                ],
                View::List => LIST_HINTS,
                View::Read(r)
                    if r.save
                        .as_ref()
                        .is_some_and(|(_, field)| field.suggestions.is_open()) =>
                {
                    &[
                        ("↑↓", "choose"),
                        ("Tab", "fill in"),
                        ("Enter", "choose"),
                        ("Esc", "close"),
                    ]
                }
                View::Read(r) if r.save.is_some() => &[
                    ("Ctrl+Space", "complete"),
                    ("Enter", "save"),
                    ("Esc", "cancel"),
                ],
                View::Read(_) => &[
                    ("Delete", "delete"),
                    ("P", "Keep offline"),
                    ("U", "Unsubscribe options"),
                    ("I", "Calendar invitation"),
                    ("v", "export message"),
                    ("1-9", "save attachment"),
                    ("Esc", "back"),
                ],
                View::Folders(_, _) => &[
                    ("Enter", "open"),
                    ("n/N", "new folder / inside selected"),
                    ("m", "rename folder"),
                    ("J", "Set Junk folder"),
                    ("Delete", "delete folder"),
                    ("E", "empty folder"),
                    ("Esc", "back"),
                ],
                View::MoveFolders(_, _) => &[("Enter", "choose"), ("Esc", "back")],
                View::Compose(c) if c.ticket.is_some() => &[("z", "Undo send")],
                View::Compose(_) => &[
                    ("Tab", "next field"),
                    ("F3", "Templates"),
                    ("F7", "Schedule"),
                    ("F8", "Send now"),
                    ("F4", "Save locally"),
                    ("Ctrl+S", "save draft"),
                    ("Ctrl+Enter", "send"),
                    ("Esc", "cancel"),
                ],
                View::AddAccount(_) => {
                    &[("Tab", "next field"), ("Ctrl+S", "add"), ("Esc", "cancels")]
                }
                View::SigningIn(_) => &[
                    ("Tab", "copy address"),
                    ("Enter", "use the pasted address"),
                    ("Esc", "cancel"),
                ],
            },
            State::Locked(_) if robotou_core::graphics::cell_size().is_some() => {
                &[("Enter", "Unlock")]
            }
            State::Create { again, .. } if robotou_core::graphics::cell_size().is_some() => {
                if again.is_some() {
                    &[("Enter", "Create vault")]
                } else {
                    &[("Enter", "continue")]
                }
            }
            State::Locked(_) | State::Create { .. } => &[("Enter", "ok")],
            _ => &[],
        };
        let mut hints: Vec<_> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        if let Some(r) = self.current_reading().filter(|r| {
            self.pane_actions_available()
                && r.can_toggle_body()
                && (self.region == MailRegion::Content || self.whole_layout.list.is_empty())
        }) {
            hints.insert(0, ("o".into(), "Preview in workspace".into()));
            hints.insert(0, ("h".into(), r.layout.inline.action().into()));
        }
        if self.part == Part::Whole
            && matches!(&self.state, State::Open(o) if o.confirm.is_none() && !matches!(o.view, View::AddAccount(_) | View::SigningIn(_)))
        {
            hints.insert(0, ("F6".into(), "next region".into()));
        }
        hints
    }
}

#[cfg(test)]
mod tests;
