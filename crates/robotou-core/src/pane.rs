//! The pane API: identifiers, the `Pane` trait and the request context panes use.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};
use ratatui::layout::Rect;
use robotou_addon_api::{AddonId, ViewId};
use serde::{Deserialize, Serialize};

use crate::command::{CommandId, CommandSpec};
use crate::lsp::{DocSync, FileEdits, Location, LspCall, LspPos, LspReply};

/// A local approval belongs to the reviewed target and both sources of its text.
/// Kept only while the tool call is pending, never sent to a provider or session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentFileReview {
    /// A remote file cannot be approved until its checked read returns.
    Fetching,
    Remote {
        file: PathBuf,
        workspace_generation: u64,
        stamp: [u8; 32],
    },
    Local {
        file: PathBuf,
        disk: Option<[u8; 32]>,
        text: [u8; 32],
    },
    // Binds a single private action to its selected account or record version.
    Personal([u8; 32]),
    /// The target, connection and exact arguments shown on a command card.
    Command([u8; 32]),
    /// A local shell in an SSH workspace needs an explicit, valid local directory.
    ChooseLocalFolder,
    Unavailable(String),
}

/// A workspace write retained in memory only. Never serialize the snapshots into a session.
#[derive(Clone, PartialEq)]
pub struct AgentFileChange {
    pub file: PathBuf,
    pub path: String,
    pub workspace_generation: u64,
    /// SSH link identity and generation at approval. None for local changes.
    pub remote_link: Option<(u64, u64)>,
    /// Before and after, or a reason to leave this file alone.
    pub versions: Result<(Arc<str>, Arc<str>), String>,
    pub undone: bool,
}

impl std::fmt::Debug for AgentFileChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentFileChange")
            .field("path", &self.path)
            .field("undone", &self.undone)
            .finish_non_exhaustive()
    }
}

impl AgentFileChange {
    /// The expected text and replacement, in the direction shown to the user.
    pub fn replacement(&self) -> Option<(&str, &str)> {
        let (before, after) = self.versions.as_ref().ok()?;
        Some(if self.undone {
            (before, after)
        } else {
            (after, before)
        })
    }
}

/// Stable identifier of a pane inside a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct PaneId(pub u64);

/// What kind of pane this is. `Placeholder` is used for panes without an implementation yet.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PaneKind {
    /// Text editor.
    Editor,
    /// Project file tree.
    Files,
    /// Git status panel.
    Git,
    /// The commit graph with a commit's files, in the main area.
    GitHistory,
    /// Terminal with sub-tabs.
    Terminal,
    /// Agent panel.
    Agent,
    /// Diagnostics of every file, grouped by file.
    Problems,
    /// A list of locations: find usages or definitions.
    Usages,
    /// A preview of replacements across project files.
    Replace,
    /// Read-only text preview of a file converted by host tools.
    Preview,
    /// Text-mode web browser with page tabs.
    Browser,
    /// SQLite connection, query draft and results.
    Sql,
    /// The db panel: the databases and their tables, in the left column.
    SqlPanel,
    /// Validated user configuration editor.
    Settings,
    /// The debug session: stack, variables and output.
    Debug,
    /// The workspace's terminal sessions here and on its host.
    Sessions,
    /// 2FA codes from the encrypted vault.
    Otp,
    /// Mail from the encrypted mail vault: a folder, a message or a message being written.
    Mail,
    /// The mail panel: accounts and their folders, in the left column.
    MailPanel,
    /// A pane supplied by a bundled add-on. IDs are opaque to the host.
    Addon { addon: AddonId, view: ViewId },
    /// Stand-in pane with a label.
    Placeholder(String),
}

impl PaneKind {
    /// Context name used by keymap `when` conditions, e.g. `editor`.
    pub fn context(&self) -> &str {
        match self {
            PaneKind::Editor => "editor",
            PaneKind::Files => "files",
            PaneKind::Git => "git",
            PaneKind::GitHistory => "history",
            PaneKind::Terminal => "terminal",
            PaneKind::Agent => "agent",
            PaneKind::Problems => "problems",
            PaneKind::Usages => "usages",
            PaneKind::Replace => "replace",
            PaneKind::Preview => "preview",
            PaneKind::Browser => "browser",
            PaneKind::Sql => "sql",
            PaneKind::SqlPanel => "db",
            PaneKind::Settings => "settings",
            PaneKind::Debug => "debug",
            PaneKind::Sessions => "sessions",
            PaneKind::Otp => "otp",
            PaneKind::Mail => "mail",
            PaneKind::MailPanel => "mailpanel",
            PaneKind::Addon { addon, .. } => addon.as_str(),
            PaneKind::Placeholder(name) => name,
        }
    }

    /// The first word of this pane's commands on the command line (`term run`, `sql go`), which
    /// can be left out while the pane has focus.
    pub fn scope(&self) -> Option<&str> {
        Some(match self {
            PaneKind::Editor => "editor",
            PaneKind::Files => "files",
            PaneKind::Git => "git",
            PaneKind::Terminal => "term",
            PaneKind::Agent => "agent",
            PaneKind::Problems => "problems",
            PaneKind::Preview => "file",
            PaneKind::Browser => "web",
            PaneKind::Sql | PaneKind::SqlPanel => "sql",
            PaneKind::Settings => "settings",
            PaneKind::Debug => "debug",
            PaneKind::Sessions => "sessions",
            PaneKind::Otp => "otp",
            PaneKind::Mail | PaneKind::MailPanel => "mail",
            PaneKind::Addon { addon, .. } => addon.as_str(),
            PaneKind::Usages
            | PaneKind::Replace
            | PaneKind::GitHistory
            | PaneKind::Placeholder(_) => return None,
        })
    }
}

#[cfg(test)]
mod kind_tests {
    use super::*;

    #[test]
    fn opaque_addon_kind_round_trips_without_an_implementation() {
        let kind = PaneKind::Addon {
            addon: AddonId::new("future-addon").unwrap(),
            view: ViewId::new("inbox.v2").unwrap(),
        };
        let json = serde_json::to_string(&kind).unwrap();
        assert_eq!(serde_json::from_str::<PaneKind>(&json).unwrap(), kind);
        assert_eq!(kind.context(), "future-addon");
        assert_eq!(kind.scope(), Some("future-addon"));
    }

    #[test]
    fn legacy_mail_names_still_restore() {
        assert_eq!(
            serde_json::from_str::<PaneKind>("\"mail\"").unwrap(),
            PaneKind::Mail
        );
        assert_eq!(
            serde_json::from_str::<PaneKind>("\"mailpanel\"").unwrap(),
            PaneKind::MailPanel
        );
    }
}

type DirtyPathNormalizer = dyn Fn(&Path) -> PathBuf + Send + Sync;
type DirtyPathCallback = dyn Fn(&Path, bool) -> bool + Send + Sync;

/// Synchronous notification that a file-backed editor buffer changed dirty state.
#[derive(Clone)]
pub struct DirtyPathHook {
    normalize: Arc<DirtyPathNormalizer>,
    notify: Arc<DirtyPathCallback>,
}

impl DirtyPathHook {
    pub fn new(callback: impl Fn(&Path, bool) + Send + Sync + 'static) -> Self {
        Self::new_normalized(Path::to_path_buf, callback)
    }

    pub fn new_normalized(
        normalize: impl Fn(&Path) -> PathBuf + Send + Sync + 'static,
        callback: impl Fn(&Path, bool) + Send + Sync + 'static,
    ) -> Self {
        Self::new_checked_normalized(normalize, move |path, dirty| {
            callback(path, dirty);
            true
        })
    }

    pub fn new_checked_normalized(
        normalize: impl Fn(&Path) -> PathBuf + Send + Sync + 'static,
        callback: impl Fn(&Path, bool) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            normalize: Arc::new(normalize),
            notify: Arc::new(callback),
        }
    }

    pub fn normalize(&self, path: &Path) -> PathBuf {
        (self.normalize)(path)
    }

    pub fn notify(&self, path: &Path, dirty: bool) -> bool {
        (self.notify)(path, dirty)
    }
}

impl fmt::Debug for DirtyPathHook {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("DirtyPathHook(..)")
    }
}

/// Whether a pane used a key press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handled {
    /// The pane consumed the key.
    Yes,
    /// The key was not used; the app may try other bindings.
    No,
}

/// A file operation the workspace runs outside the files pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceFileOperation {
    /// One operation belonging to a files-panel queue. The host still receives only `operation`.
    Queued {
        /// Identifies the queue and the marks it was made from.
        queue: u64,
        /// Identifies this entry through retries and reconciliation.
        operation_id: u64,
        /// The existing one-entry operation.
        operation: Box<WorkspaceFileOperation>,
    },
    /// Make an empty file or a folder.
    Create {
        /// The new path.
        path: PathBuf,
        /// Whether to make a folder rather than a file.
        folder: bool,
    },
    /// Copy a file from this machine into the workspace.
    Upload {
        /// The file on this machine.
        source: PathBuf,
        /// Its path in the workspace.
        target: PathBuf,
        /// Whether an existing file may be replaced.
        overwrite: bool,
    },
    /// Copy a workspace file onto this machine.
    Download {
        /// The file in the workspace.
        source: PathBuf,
        /// Its path on this machine.
        target: PathBuf,
        /// Whether an existing file may be replaced.
        overwrite: bool,
    },
    /// Move or rename a file or folder.
    Move {
        /// Where it is now.
        from: PathBuf,
        /// Where it will be.
        to: PathBuf,
    },
    /// Delete a file or folder.
    Delete(PathBuf),
}

/// A structured reference kept in an agent draft. Paths are workspace-relative, so spaces do not
/// need command-line quoting and a reference cannot silently move to another workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentDraftReference {
    /// A frozen excerpt or the complete text of a read-only diff tab.
    Diff {
        label: String,
        text: Arc<str>,
        workspace_generation: u64,
    },
    /// A deliberate, immutable quote of an unsaved editor buffer. Never persisted.
    EditorSnapshot {
        path: String,
        text: Arc<str>,
        workspace_generation: u64,
    },
    File {
        path: String,
        workspace_generation: u64,
        len: u64,
        modified: Option<u128>,
        image: bool,
    },
    Selection {
        label: String,
        text: String,
        workspace_generation: u64,
    },
}

/// Events the app sends to a pane that are not raw key presses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneEvent {
    /// Attach without submitting the active chat.
    AgentDraftAdd(Vec<AgentDraftReference>),
    /// Move to another sub-tab by a relative offset (negative = previous).
    SubTab(i32),
    /// Create a new sub-tab.
    NewSubTab,
    /// Close the active sub-tab.
    CloseSubTab,
    /// Git status of the repository: absolute path to a status letter (`M`, `A`, `?`, `D`, ...).
    /// Sent to every pane when it changes.
    GitStatus(Arc<HashMap<PathBuf, char>>),
    /// An answer from a language server. Diagnostics go to every pane; other answers only to the
    /// pane they concern.
    Lsp(Arc<LspReply>),
    /// The file or folder `from` is now `to`: an editor showing a file there follows it.
    Moved {
        /// Where it was.
        from: PathBuf,
        /// Where it is now.
        to: PathBuf,
    },
    /// The file or folder was deleted: an editor closes its files that have no unsaved changes.
    Removed(PathBuf),
    /// The files tree changed; select this path when there is one.
    FilesChanged(Option<PathBuf>),
    /// A list of locations for the usages pane, with the text of each location's line.
    Locations {
        /// Heading of the list, e.g. `Usages` or `Definitions`.
        title: String,
        /// The locations and the text of their lines.
        items: Vec<(Location, String)>,
    },
    /// A message the agent pane asked to send, after the app expanded its `@` mentions. `display`
    /// is the text as typed; each attachment is `(label, text)`, where the label is shown as a chip
    /// such as `@file src/main.rs · 120 lines`.
    AgentSendExpanded {
        display: String,
        attachments: Vec<(String, String)>,
    },
    /// The app finished a tool call of the agent. `ok` false makes it an error result.
    AgentToolResult {
        chat_id: u64,
        call_id: String,
        ok: bool,
        content: String,
    },
    /// Breakpoints and the paused line, for the editors. Sent to every pane when they change.
    DebugMarks(Arc<crate::debug::DebugMarks>),
    /// The debug session as the debug pane shows it. Sent to every pane when it changes.
    Debug(Arc<crate::debug::DebugView>),
    /// The preview of a call that waits for approval: a diff, or the command with its directory.
    /// Each line starts with `+`, `-`, a space, `@` or is plain text.
    AgentPreview {
        chat_id: u64,
        call_id: String,
        lines: Vec<String>,
        review: Option<AgentFileReview>,
    },
    /// The workspace's terminal sessions, for the Sessions tab.
    Sessions(Arc<crate::sessions::SessionsView>),
    /// Keys successfully ended by one marked sessions action.
    SessionsEnded(Vec<String>),
    /// The app checked every entry of a marked delete before allowing its first deletion.
    DeleteGroupChecked { id: u64, refused: Option<String> },
    /// The app repeated the single-delete safety check just before a queued entry starts.
    DeleteEntryChecked {
        queue: u64,
        operation_id: u64,
        path: PathBuf,
        refused: Option<String>,
    },
    /// A queued host operation saw a lost connection before its final result was known.
    WorkspaceFileOperationInterrupted { queue: u64, operation_id: u64 },
    /// One queued host file operation finished or was refused before it started.
    WorkspaceFileOperationFinished {
        queue: u64,
        operation_id: u64,
        path: PathBuf,
        error: Option<String>,
    },
    /// A replace preview has started writing its ticked files.
    ReplaceApplying,
    /// The result of applying a replace preview: its summary and a status by file index.
    ReplaceResults {
        summary: String,
        files: Vec<(usize, String)>,
    },
}

/// One entry of a context menu (the Esc which-key menu).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuItem {
    /// Key shown and pressed in the menu, e.g. `s`.
    pub key: String,
    /// Human-readable label.
    pub label: String,
    /// Command run when the entry is chosen.
    pub command: CommandId,
}

/// Requests a pane makes while handling input. The app drains them after the call and must
/// retain the originating pane identity when forwarding user-visible notices, including requests
/// produced by background ticks.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Ctx {
    requests: Vec<Request>,
    double_click: bool,
    triple_click: bool,
}

/// What the app's confirm box asks before a risky action: what will happen, the things it
/// touches, and the command that does it when the user agrees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirm {
    /// The question, e.g. `Quit robotou?`.
    pub title: String,
    /// What will happen, in a sentence or two.
    pub message: String,
    /// What it touches (files, sessions); listed under the message.
    pub items: Vec<String>,
    /// The label of the button that goes ahead, e.g. `Discard and quit`.
    pub yes: String,
    /// The command run when the user agrees, with [`CONFIRMED`] added to `args`.
    pub command: CommandId,
    pub args: Vec<String>,
}

/// The last argument of a command run from the confirm box: the user has agreed.
pub const CONFIRMED: &str = "--confirmed";

/// Whether `args` end with [`CONFIRMED`]; removes it.
pub fn take_confirmed(args: &mut Vec<String>) -> bool {
    let confirmed = args.last().is_some_and(|a| a == CONFIRMED);
    if confirmed {
        args.pop();
    }
    confirmed
}

/// A single request recorded in a [`Ctx`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Ask in the confirm box before a risky action.
    Confirm(Confirm),
    /// Show a long job in the status line and the jobs list until it ends.
    Job(crate::jobs::JobWatch),
    /// Run a command with arguments.
    Run {
        /// Command to run.
        command: CommandId,
        /// Arguments, already split.
        args: Vec<String>,
    },
    /// Show a temporary notification. The host associates it with the originating pane.
    Notify(String),
    /// Flag an important problem until the user dismisses it. The host associates it with the
    /// originating pane rather than whichever pane is focused when the request is drained.
    Alert(String),
    /// Open a file in the editor.
    OpenFile(PathBuf),
    /// List, read or save a client-side Quark file from any workspace.
    QuarkFiles(crate::quark_files::Operation),
    /// The editor wrote this file to disk at the user's request.
    FileSaved(PathBuf),
    /// Open a file at a line and column (0-based), as a jump to a definition does: a relative
    /// path is taken from the files root; a file of a remote workspace is fetched first.
    OpenAt {
        /// The file.
        path: PathBuf,
        /// Line, from 0.
        line: u32,
        /// Column, from 0.
        col: u32,
    },
    /// A remote workspace operation parsed by the files pane and run by the app.
    WorkspaceFileOperation(WorkspaceFileOperation),
    /// Start an app-owned local/workspace file or folder transfer.
    StartTransfer(crate::transfer::TransferRequest),
    /// Stop before the transfer selects its next file. An active bounded file attempt may finish.
    CancelTransfer(crate::transfer::TransferJobRef),
    /// Answer the currently displayed transfer conflict. Both generations must still match.
    TransferConflictReply(crate::transfer::TransferConflictReply),
    /// Check all marked delete targets before the first one is allowed to start.
    CheckDeleteGroup { id: u64, paths: Vec<PathBuf> },
    /// Repeat the single-delete safety check just before a queued entry starts.
    CheckDeleteEntry {
        queue: u64,
        operation_id: u64,
        path: PathBuf,
    },
    /// A file or folder of the workspace was moved or renamed (by the files panel).
    Moved {
        /// Where it was.
        from: PathBuf,
        /// Where it is now.
        to: PathBuf,
    },
    /// A file or folder of the workspace was deleted (by the files panel).
    Removed(PathBuf),
    /// Open a read-only text buffer in the editor, e.g. a diff.
    OpenScratch {
        /// Title shown in the sub-tab, e.g. `diff: src/main.rs`.
        title: String,
        /// The text.
        text: String,
        /// Language name for highlighting, e.g. `diff`; `None` for plain text.
        language: Option<String>,
    },
    /// Deliver an event to every pane, the sender included.
    Broadcast(PaneEvent),
    /// Ask a language server for something about a document.
    Lsp(LspCall),
    /// Tell the language servers about a document change, open, save or close.
    LspSync(DocSync),
    /// Apply edits to several files: open the files that are not open, then edit them as one
    /// undo step each, without saving.
    WorkspaceEdit(FileEdits),
    /// The agent pane sends a message. The app expands its `@` mentions and delivers the result
    /// back as [`PaneEvent::AgentSendExpanded`].
    AgentSend {
        /// The message as typed.
        text: String,
    },
    /// Send text with structured references revalidated by the app at send time.
    AgentSendWithReferences {
        text: String,
        references: Vec<AgentDraftReference>,
    },
    /// Open a reference from the active draft without sending it.
    AgentReferencePreview(AgentDraftReference),
    /// Only the originating chat can supply the confirmed selection.
    AgentRestore { chat_id: u64 },
    /// The agent runs a tool call; the app answers with [`PaneEvent::AgentToolResult`].
    AgentTool {
        chat_id: u64,
        call_id: String,
        name: String,
        input: serde_json::Value,
        review: Option<AgentFileReview>,
    },
    /// The agent asks what a call that needs approval would change; the app answers with
    /// [`PaneEvent::AgentPreview`].
    AgentPreview {
        chat_id: u64,
        call_id: String,
        name: String,
        input: serde_json::Value,
    },
}

impl Ctx {
    /// Creates an empty context.
    pub fn new() -> Self {
        Self::default()
    }

    /// Requests that a command runs.
    pub fn run(&mut self, command: impl Into<CommandId>, args: Vec<String>) {
        self.requests.push(Request::Run {
            command: command.into(),
            args,
        });
    }

    /// Asks in the confirm box; the command runs only when the user agrees.
    pub fn confirm(&mut self, confirm: Confirm) {
        self.requests.push(Request::Confirm(confirm));
    }

    /// Shows `job` in the status line and the jobs list until it ends.
    pub fn job(&mut self, job: &crate::jobs::Job) {
        self.requests.push(Request::Job(job.watch()));
    }

    /// Requests an important notification that needs acknowledgment.
    pub fn alert(&mut self, message: impl Into<String>) {
        self.requests.push(Request::Alert(message.into()));
    }

    /// Requests a notification.
    pub fn notify(&mut self, message: impl Into<String>) {
        self.requests.push(Request::Notify(message.into()));
    }

    /// Submit files/list, files/read or files/write with the same JSON parameters as
    /// the plugin API. Use an absolute quark:/ path. Poll pending.rx.try_recv() on tick.
    pub fn quark_files(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> crate::quark_files::Pending {
        let (operation, pending) = crate::quark_files::Operation::new(method, params);
        self.requests.push(Request::QuarkFiles(operation));
        pending
    }

    /// Requests that a file is opened, including a quark:/ path in the drive editor.
    pub fn open_file(&mut self, path: impl Into<PathBuf>) {
        self.requests.push(Request::OpenFile(path.into()));
    }

    /// Reports that the file at `path` was saved.
    pub fn file_saved(&mut self, path: impl Into<PathBuf>) {
        self.requests.push(Request::FileSaved(path.into()));
    }

    /// Opens `path` at `line` and `col` (both from 0).
    pub fn open_at(&mut self, path: impl Into<PathBuf>, line: u32, col: u32) {
        self.requests.push(Request::OpenAt {
            path: path.into(),
            line,
            col,
        });
    }

    /// Asks the app to run a remote workspace's file operation.
    pub fn workspace_file_operation(&mut self, operation: WorkspaceFileOperation) {
        self.requests
            .push(Request::WorkspaceFileOperation(operation));
    }

    /// Starts an app-owned file or folder transfer.
    pub fn start_transfer(&mut self, request: crate::transfer::TransferRequest) {
        self.requests.push(Request::StartTransfer(request));
    }

    /// Stops a transfer before it selects its next file.
    pub fn cancel_transfer(&mut self, job: crate::transfer::TransferJobRef) {
        self.requests.push(Request::CancelTransfer(job));
    }

    /// Answers a generation-qualified transfer conflict.
    pub fn transfer_conflict_reply(&mut self, reply: crate::transfer::TransferConflictReply) {
        self.requests.push(Request::TransferConflictReply(reply));
    }

    /// Asks the app to check every marked delete target together.
    pub fn check_delete_group(&mut self, id: u64, paths: Vec<PathBuf>) {
        self.requests.push(Request::CheckDeleteGroup { id, paths });
    }

    /// Asks the app to repeat the single-delete check for a queued entry.
    pub fn check_delete_entry(&mut self, queue: u64, operation_id: u64, path: PathBuf) {
        self.requests.push(Request::CheckDeleteEntry {
            queue,
            operation_id,
            path,
        });
    }

    /// Says that the workspace's file or folder `from` is now `to`.
    pub fn moved(&mut self, from: impl Into<PathBuf>, to: impl Into<PathBuf>) {
        self.requests.push(Request::Moved {
            from: from.into(),
            to: to.into(),
        });
    }

    /// Says that the workspace's file or folder `path` was deleted.
    pub fn removed(&mut self, path: impl Into<PathBuf>) {
        self.requests.push(Request::Removed(path.into()));
    }

    /// Requests that a read-only scratch buffer is opened in the editor.
    pub fn open_scratch(
        &mut self,
        title: impl Into<String>,
        text: impl Into<String>,
        language: Option<&str>,
    ) {
        self.requests.push(Request::OpenScratch {
            title: title.into(),
            text: text.into(),
            language: language.map(str::to_string),
        });
    }

    /// Requests that an event is delivered to every pane.
    pub fn broadcast(&mut self, event: PaneEvent) {
        self.requests.push(Request::Broadcast(event));
    }

    /// Requests a language-server call.
    pub fn lsp(&mut self, call: LspCall) {
        self.requests.push(Request::Lsp(call));
    }

    /// Reports a document change to the language servers.
    pub fn lsp_sync(&mut self, sync: DocSync) {
        self.requests.push(Request::LspSync(sync));
    }

    /// Requests that edits are applied to files (see [`Request::WorkspaceEdit`]).
    pub fn workspace_edit(&mut self, edits: FileEdits) {
        self.requests.push(Request::WorkspaceEdit(edits));
    }

    /// Requests that the agent sends `text` (see [`Request::AgentSend`]).
    pub fn agent_send(&mut self, text: impl Into<String>) {
        self.requests.push(Request::AgentSend { text: text.into() });
    }

    /// Requests that the agent sends text together with structured draft references.
    pub fn agent_send_with_references(
        &mut self,
        text: impl Into<String>,
        references: Vec<AgentDraftReference>,
    ) {
        self.requests.push(Request::AgentSendWithReferences {
            text: text.into(),
            references,
        });
    }

    /// Requests a read-only preview of one structured draft reference.
    pub fn agent_reference_preview(&mut self, reference: AgentDraftReference) {
        self.requests
            .push(Request::AgentReferencePreview(reference));
    }

    pub fn restore_agent_files(&mut self, chat_id: u64) {
        self.requests.push(Request::AgentRestore { chat_id });
    }

    /// Requests that the app runs an agent tool call (see [`Request::AgentTool`]).
    pub fn agent_tool(
        &mut self,
        chat_id: u64,
        call_id: impl Into<String>,
        name: impl Into<String>,
        input: serde_json::Value,
        review: Option<AgentFileReview>,
    ) {
        self.requests.push(Request::AgentTool {
            review,
            chat_id,
            call_id: call_id.into(),
            name: name.into(),
            input,
        });
    }

    /// Requests the preview of a call that needs approval (see [`Request::AgentPreview`]).
    pub fn agent_preview(
        &mut self,
        chat_id: u64,
        call_id: impl Into<String>,
        name: impl Into<String>,
        input: serde_json::Value,
    ) {
        self.requests.push(Request::AgentPreview {
            chat_id,
            call_id: call_id.into(),
            name: name.into(),
            input,
        });
    }

    /// Removes and returns all requests recorded so far.
    pub fn take_requests(&mut self) -> Vec<Request> {
        std::mem::take(&mut self.requests)
    }

    /// True when no requests are pending.
    pub fn is_empty(&self) -> bool {
        self.requests.is_empty()
    }

    /// Set by the app while it forwards a mouse press that completes a double click.
    pub fn set_double_click(&mut self, on: bool) {
        self.double_click = on;
    }

    /// True when the mouse event being handled is the second press of a double click.
    pub fn double_click(&self) -> bool {
        self.double_click
    }

    /// Set by the app while it forwards the third press of a triple click (which is not a
    /// double click).
    pub fn set_triple_click(&mut self, on: bool) {
        self.triple_click = on;
    }

    /// True when the mouse event being handled is the third press of a triple click.
    pub fn triple_click(&self) -> bool {
        self.triple_click
    }
}

/// The page a browser pane shows: its title, URL and plain text (for the agent's `@page`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageSnapshot {
    pub title: String,
    pub url: String,
    pub text: String,
}

/// A button on a pane's title row: a short label (a symbol), the command it runs, and what it
/// does, shown when the pointer rests on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tool {
    pub label: String,
    pub command: String,
    pub args: Vec<String>,
    pub tip: String,
    /// False when it does not apply now: drawn dimmed, and a click does nothing.
    pub enabled: bool,
}

impl Tool {
    pub fn new(label: &str, command: &str, tip: &str) -> Self {
        Self {
            label: label.into(),
            command: command.into(),
            args: Vec::new(),
            tip: tip.into(),
            enabled: true,
        }
    }

    pub fn args(mut self, args: &[&str]) -> Self {
        self.args = args.iter().map(|a| a.to_string()).collect();
        self
    }

    pub fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }
}

/// The SQL tab as the agent's `@sql` sees it: the open database, the statement in the draft
/// (or its selection) and the first rows of the last result as a Markdown table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlSnapshot {
    /// The database file's name.
    pub database: String,
    pub statement: String,
    /// Rows in `markdown`.
    pub rows: usize,
    /// Empty when there is no result yet.
    pub markdown: String,
}

/// A page the agent fetched, handed to the browser pane to show in a background tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageLoad {
    /// The URL after redirects.
    pub url: String,
    pub status: u16,
    /// The `Content-Type` header as sent; empty when absent.
    pub content_type: String,
    pub body: Vec<u8>,
    /// The body was cut off at the fetch limit.
    pub truncated: bool,
}

/// Whether a text field must keep this key from changing the text behind it.
pub fn is_text_field_key(key: &KeyEvent) -> bool {
    match key.code {
        KeyCode::Char(_) => !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT),
        KeyCode::Enter | KeyCode::Tab | KeyCode::BackTab | KeyCode::Backspace | KeyCode::Delete => {
            !key.modifiers.contains(KeyModifiers::ALT)
        }
        _ => false,
    }
}

/// Read-only identity of the single message open in the mail reader.
pub struct AgentMessage<'a> {
    pub account: &'a str,
    pub folder: &'a str,
    pub epoch: u32,
    pub uid: u32,
    pub subject: &'a str,
    pub body: &'a str,
}

/// The add-on owns account access and delivery. No credential or raw message
/// object crosses the boundary into a workspace tool.
pub trait AgentMailbox {
    fn workspace_titles(&self, query: &str) -> Option<Vec<(u32, String, i64)>>;
    fn workspace_body(&self, uid: Option<i64>) -> Option<AgentMessage<'_>>;
    fn workspace_envelope(&self, to: &str) -> Option<(&str, u64, Vec<String>)>;
    fn workspace_send(&self, to: &str, subject: &str, body: &str) -> Option<String>;
}

/// The contract every pane implements.
pub trait Pane: std::any::Any {
    fn agent_mailbox(&self) -> Option<&dyn AgentMailbox> {
        None
    }
    /// The kind of this pane.
    fn kind(&self) -> PaneKind;
    /// Title shown in the pane header.
    fn title(&self) -> String;
    /// Title shown in the status line, before the cursor text. Defaults to [`Pane::title`].
    fn status_title(&self) -> String {
        self.title()
    }
    /// Whether this pane is currently showing robotou's empty welcome view.
    fn shows_welcome(&self) -> bool {
        false
    }
    /// Draws the pane into `area`. `focused` selects the accent border. Each scrolling part
    /// appends the bar it actually drew, after settling its rows and first row for this frame.
    fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        focused: bool,
        scrollbars: &mut Vec<crate::scrollbar::ScrollbarRegion>,
    );
    /// Changes only the first shown row of `part`.
    fn set_scrollbar(&mut self, _part: crate::scrollbar::ScrollbarPart, _first: usize) {}
    /// Handles a key press while focused.
    fn handle_key(&mut self, _key: KeyEvent, _ctx: &mut Ctx) -> Handled {
        Handled::No
    }
    /// Lets an open bar, form or popup take its own keys before keymap bindings.
    fn popup_key(&mut self, _key: KeyEvent, _ctx: &mut Ctx) -> Handled {
        Handled::No
    }
    /// Notifies the pane that an app key binding consumed this key instead of dispatching it.
    fn app_key(&mut self, _key: KeyEvent) {}
    /// Notifies the focused pane that the app consumed a mouse event outside its content.
    fn app_mouse(&mut self, _event: MouseEvent) {}
    /// Lets an open text field take pasted text before the pane behind it.
    fn popup_paste(&mut self, _text: &str, _ctx: &mut Ctx) -> Handled {
        Handled::No
    }
    /// Handles a mouse event. `ev` is relative to the pane's inner area (the rectangle inside
    /// its border), so `(0, 0)` is the top-left cell of the content. Scroll events arrive
    /// whether or not the pane has focus.
    fn handle_mouse(&mut self, _ev: MouseEvent, _ctx: &mut Ctx) -> Handled {
        Handled::No
    }
    /// Handles a non-key event such as a sub-tab change.
    fn handle_event(&mut self, _ev: &PaneEvent, _ctx: &mut Ctx) {}
    /// Handles app-owned transfer progress and conflict events. Existing panes opt out.
    fn handle_transfer_event(&mut self, _ev: &crate::transfer::TransferPaneEvent, _ctx: &mut Ctx) {}
    /// Buttons for the right of the pane's title row: a click runs the command with the pane
    /// focused.
    fn toolbar(&self) -> Vec<Tool> {
        Vec::new()
    }
    /// Pane-local commands, listed before global ones in menus.
    fn commands(&self) -> Vec<CommandSpec> {
        Vec::new()
    }
    /// Entries of the right-click menu. The shortcut menu's entries unless the pane has better ones.
    fn context_menu(&self) -> Vec<MenuItem> {
        self.menu()
    }

    /// Primary and secondary actions for right-click and Shift+F10. The full
    /// context_menu remains available to the add-on action list and command checks.
    fn context_menu_groups(&self) -> (Vec<MenuItem>, Vec<MenuItem>) {
        (self.context_menu(), Vec::new())
    }

    /// HTML source and vault generation for a workspace preview.
    fn rich_mail(&self) -> Option<(String, u64)> {
        None
    }

    fn preview_selection(&self) -> Option<PathBuf> {
        None
    }

    /// File-tree command targets, in visible order.
    fn file_selection(&self) -> Vec<PathBuf> {
        Vec::new()
    }
    /// The tooltip for the cell `(column, row)` of the pane's inner area, when the pointer rests
    /// there: one or two short lines.
    fn tooltip(&self, _column: u16, _row: u16) -> Option<Vec<String>> {
        None
    }
    /// The pointer has rested a while (longer than for a tooltip) on the cell `(column, row)`
    /// of the inner area: the pane may ask for more about it, as the editor asks the language
    /// server about the word there.
    fn pointer_rest(&mut self, _column: u16, _row: u16, _ctx: &mut Ctx) {}
    /// The pointer moved on, or a key was pressed, after [`Pane::pointer_rest`]: what it showed
    /// goes. True when the screen changed.
    fn pointer_left(&mut self) -> bool {
        false
    }
    /// Entries for the context group of the shortcut menu.
    fn menu(&self) -> Vec<MenuItem> {
        Vec::new()
    }
    /// `(key, label)` pairs for the hint line and shortcut reference.
    /// Use `>command` for mapped actions and `>previous|next` for a pair.
    /// Literal keys are for interactions handled directly by the pane.
    fn hints(&self) -> Vec<(String, String)> {
        Vec::new()
    }
    /// Serialisable state saved in a session.
    fn save_state(&self) -> serde_json::Value {
        serde_json::Value::Null
    }
    /// Hand periodic refresh to the workspace scheduler. Return one completion per
    /// accepted request; a locked or busy pane may defer by returning none.
    fn scheduled_refresh(
        &mut self,
        _managed: bool,
        _start: bool,
    ) -> Vec<std::sync::mpsc::Receiver<bool>> {
        Vec::new()
    }
    /// Exact count for this pane's launcher. Unknown or private state has no badge.
    /// Multiple views of the same data report the same total.
    fn launcher_badge(&self) -> Option<u64> {
        None
    }
    /// Fraction of a visible timer remaining, as a percentage. None hides the gauge.
    fn countdown_percent(&self) -> Option<u8> {
        None
    }
    /// Permit live updates only for the active workspace's chosen refresh owner.
    fn set_live_refresh(&mut self, _enabled: bool) {}
    /// Enable generic desktop alerts only for the active live-update owner.
    fn set_desktop_notifications(&mut self, _enabled: bool) {}
    /// The focused media tab requests full-screen presentation.
    fn fullscreen_preview(&self) -> bool {
        false
    }

    /// A hidden preview can discard derived pixels while retaining its reading position.
    /// Called before ticking previews, including those in parked workspaces.
    fn set_preview_visible(&mut self, _visible: bool) {}
    /// Periodic update; returns true when the pane needs a redraw.
    fn tick(&mut self) -> bool {
        false
    }
    /// Periodic update that may also make requests (e.g. a broadcast). The app calls this one;
    /// the default calls [`Pane::tick`].
    fn tick_ctx(&mut self, _ctx: &mut Ctx) -> bool {
        self.tick()
    }
    /// True when the pane has something to cancel (e.g. a selection), so Esc goes to it.
    fn wants_esc(&self) -> bool {
        false
    }
    /// What Esc does while [`Pane::wants_esc`], for the hint line: `Esc <this>`.
    fn esc_hint(&self) -> String {
        "cancels".into()
    }
    /// Text for the status line while this pane has focus, e.g. the cursor position.
    fn status(&self) -> Option<String> {
        None
    }
    /// Runs a command the app does not know itself. Returns true when the pane handled it.
    fn run_command(&mut self, _id: &str, _args: &[String], _ctx: &mut Ctx) -> bool {
        false
    }
    /// Values this pane already knows for a palette command argument.
    fn palette_values(&self, _id: &str) -> Vec<String> {
        Vec::new()
    }
    /// Slow values for a palette argument, fetched by the shared suggestion worker.
    fn palette_value_work(&self, _id: &str) -> Option<Box<dyn FnOnce() -> Vec<String> + Send>> {
        None
    }
    /// The file and cursor position of an editor pane; `None` for other panes.
    fn location(&self) -> Option<(PathBuf, LspPos)> {
        None
    }
    /// The text of line `line` (zero based) of an open file in this pane, if it has that file.
    fn open_text_line(&self, _path: &std::path::Path, _line: u32) -> Option<String> {
        None
    }
    /// Ask before navigation closes or leaves an editing workflow. False keeps focus here;
    /// the pane may show a save/discard prompt. Existing panes allow navigation by default.
    fn request_leave(&mut self, _ctx: &mut Ctx) -> bool {
        true
    }
    /// Names of unsaved buffers, checked before the app quits.
    fn unsaved_files(&self) -> Vec<String> {
        Vec::new()
    }
    /// Installs the app-owned synchronous dirty-state hook used by local publication admission.
    fn set_dirty_path_hook(&mut self, _hook: Option<DirtyPathHook>) {}
    /// Typed paths of dirty file-backed buffers. UI labels must not be used for filesystem
    /// admission decisions.
    fn unsaved_paths(&self) -> Vec<PathBuf> {
        Vec::new()
    }
    /// The files of unsaved buffers, with their text: what `changes` shows as unsaved edits.
    fn unsaved_texts(&self) -> Vec<(PathBuf, String)> {
        Vec::new()
    }
    /// How many sub-tabs (open files) the pane has. The close key closes a sub-tab while there
    /// is more than one, and the pane otherwise.
    fn sub_tab_count(&self) -> usize {
        0
    }
    /// Which sub-tab is shown, counted from 0. Alt+←/→ go on to the next pane of a stack past
    /// the first or last one.
    fn active_sub_tab(&self) -> usize {
        0
    }
    /// Stable session id and whether the clicked terminal tab is active.
    fn terminal_tab_at(&self, _column: u16) -> Option<(u64, bool)> {
        None
    }
    /// File tab at a column in the editor strip, or the active file for keyboard menus.
    /// Its stable identity lets a pending action survive focus changes without retargeting.
    fn file_tab_at(&self, _column: Option<u16>) -> Option<(usize, u64)> {
        None
    }
    /// The selected text of the active editor buffer; `None` when nothing is selected or the
    /// pane is not an editor.
    fn selection_text(&self) -> Option<String> {
        None
    }
    /// File and inclusive one-based line range of the active editor selection.
    fn selection_lines(&self) -> Option<(PathBuf, usize, usize)> {
        None
    }
    /// The last `lines` lines of the active terminal session's screen and scrollback, oldest
    /// first; `None` for panes that are not terminals.
    fn recent_output(&self, _lines: usize) -> Option<String> {
        None
    }
    /// The files open in this pane (an editor's buffers).
    fn open_file_paths(&self) -> Vec<std::path::PathBuf> {
        Vec::new()
    }
    /// Copies this pane keeps open. Editors use their open files; SQL panes add databases.
    fn open_copy_paths(&self) -> Vec<std::path::PathBuf> {
        self.open_file_paths()
    }
    /// Local workspace files a pane worker is reading or changing until its result is applied.
    fn active_file_operations(&self) -> Vec<std::path::PathBuf> {
        Vec::new()
    }
    /// Drops work that has not started when closing this pane is requested.
    fn prepare_close(&mut self) {}
    /// Stops work before leaving, waiting no later than `deadline` for cleanup.
    fn prepare_close_before(&mut self, _deadline: std::time::Instant) {
        self.prepare_close();
    }
    /// The file of the active editor buffer and its cursor line (from 1); `None` when the
    /// pane is not an editor or the buffer has no file.
    fn active_file(&self) -> Option<(std::path::PathBuf, usize)> {
        None
    }
    /// The text of an open file of this editor pane, unsaved text included. `None` when the file
    /// is not open here or the pane is not an editor.
    fn open_file_text(&self, _path: &std::path::Path) -> Option<String> {
        None
    }
    /// A monotonic edit epoch of an open file. It advances even when undo restores the same text.
    fn open_file_edit_epoch(&self, _path: &std::path::Path) -> Option<u64> {
        None
    }
    /// Dirty editor buffers, including SSH copies, without allocating their text.
    /// Each entry identifies the path, buffer, edit epoch and UTF-8 byte count.
    fn unsaved_document_versions(&self) -> Vec<(PathBuf, u64, u64, usize)> {
        Vec::new()
    }
    /// Copy only the dirty buffer explicitly chosen by identity and edit epoch.
    fn unsaved_document_text(&self, _id: u64, _epoch: u64) -> Option<String> {
        None
    }
    fn agent_file_changed(&mut self, _chat: u64, _change: AgentFileChange) {}
    /// Consume a one-shot confirmation. Only the active chat may return changes.
    fn take_agent_restore(&mut self, _chat: u64) -> Vec<AgentFileChange> {
        Vec::new()
    }
    fn agent_restore_result(&mut self, _chat: u64, _file: &Path, _result: Result<(), String>) {}

    /// Stable identity of the chat accepting references, independent of tab position.
    fn agent_chat_id(&self) -> Option<u64> {
        None
    }
    /// Shareable local documents, without copying text: (path, buffer identity, epoch, bytes).
    fn peer_documents(&self) -> Vec<(PathBuf, u64, u64, usize)> {
        Vec::new()
    }
    /// Snapshot this exact open buffer, never an alias that refers to the same file.
    fn peer_text(&self, _id: u64) -> Option<String> {
        None
    }
    /// Apply a peer's in-memory change without moving focus or saving to disk.
    fn apply_peer_text(
        &mut self,
        _path: &Path,
        _expected_epoch: u64,
        _text: &str,
        _ctx: &mut Ctx,
    ) -> Option<Result<bool, String>> {
        None
    }
    /// Binds an app-issued identity to the unique editor buffer. Existing panes opt out.
    fn bind_web_document(
        &mut self,
        _document: crate::web_edit::DocumentRef,
        _path: &std::path::Path,
    ) -> Option<Result<crate::web_edit::DocumentSnapshot, String>> {
        None
    }
    /// Whether an app-issued web-edit document is still bound, without copying its text.
    fn has_web_document(&self, _document: crate::web_edit::DocumentRef) -> bool {
        false
    }
    /// The authoritative snapshot of an app-issued web-edit document. Existing panes opt out.
    fn web_document_snapshot(
        &self,
        _document: crate::web_edit::DocumentRef,
    ) -> Option<crate::web_edit::DocumentSnapshot> {
        None
    }
    /// Applies staged web text at an expected epoch without saving it. Existing panes opt out.
    fn apply_web_document(
        &mut self,
        _apply: crate::web_edit::DocumentApply,
        _ctx: &mut Ctx,
    ) -> Option<crate::web_edit::DocumentApplyResult> {
        None
    }
    /// Saves a specific accepted web-edit epoch, independent of which sub-tab is focused.
    fn save_web_document(
        &mut self,
        _save: crate::web_edit::DocumentSave,
        _ctx: &mut Ctx,
    ) -> Option<crate::web_edit::DocumentSaveResult> {
        None
    }
    /// Applies a separately acknowledged overwrite only to its observed destination version.
    fn overwrite_web_document(
        &mut self,
        _overwrite: crate::web_edit::DocumentOverwrite,
        _ctx: &mut Ctx,
    ) -> Option<crate::web_edit::DocumentSaveResult> {
        None
    }
    /// Releases web-edit replay/decision ownership while preserving the editor buffer text.
    fn revoke_web_document(&mut self, _document: crate::web_edit::DocumentRef) {}
    /// The page the active page tab shows, once it is loaded. `None` for panes that are not
    /// browsers, or while the page loads.
    fn page(&self) -> Option<PageSnapshot> {
        None
    }
    /// The SQL tab for the agent's `@sql`; `None` for panes that are not the SQL pane.
    fn sql_snapshot(&self) -> Option<SqlSnapshot> {
        None
    }
    /// Shows a page the agent read in a new background tab, without switching to it. Returns
    /// false for panes that are not browsers.
    fn show_page_in_background(&mut self, _page: PageLoad) -> bool {
        false
    }
    /// Prepares one all-or-nothing workspace edit. The opaque admission token releases every
    /// unused clean-buffer admission when dropped. `open_missing` is nonempty only for the origin
    /// editor and names files it may stage without changing its tabs yet.
    fn prepare_workspace_edit(
        &mut self,
        _edits: &crate::FileEdits,
        _open_missing: &[PathBuf],
    ) -> Option<Result<Box<dyn std::any::Any>, String>> {
        None
    }
    /// Commits a workspace edit previously prepared by this pane.
    fn apply_prepared_workspace_edit(
        &mut self,
        _edits: &crate::FileEdits,
        _admission: Box<dyn std::any::Any>,
        _ctx: &mut Ctx,
    ) -> Option<Result<bool, String>> {
        None
    }
    /// Replaces the whole text of a file through the editor: opens it (or creates its buffer), makes
    /// the change one undo step, saves it and flashes `changed_lines` (zero based). `None` for panes
    /// that are not editors.
    fn agent_write(
        &mut self,
        _path: &std::path::Path,
        _text: &str,
        _changed_lines: &[usize],
        _ctx: &mut Ctx,
    ) -> Option<Result<(), String>> {
        None
    }
    /// Replaces one exact occurrence in the editor's current text, saves it, flashes
    /// `changed_lines` and returns the text before and after the edit. `None` for other panes.
    fn agent_edit(
        &mut self,
        _path: &std::path::Path,
        _old_text: &str,
        _new_text: &str,
        _changed_lines: &[usize],
        _ctx: &mut Ctx,
    ) -> Option<Result<(String, String), String>> {
        None
    }
    /// Types a command line into the terminal session called `name`, creating that session when it
    /// does not exist, and makes it the active one. `None` when this pane is not a live terminal
    /// (a detached pane in tests), so the caller runs the command another way.
    fn run_in_named_session(&mut self, _name: &str, _line: &str) -> Option<Result<(), String>> {
        None
    }
    /// The recent output of the terminal session called `name`, as [`Pane::recent_output`] gives it.
    fn recent_output_in(&self, _name: &str, _lines: usize) -> Option<String> {
        None
    }
    /// Whether the host terminal sub-tab `name` currently has an attachment.
    fn host_terminal_shown(&self, _name: &str) -> bool {
        false
    }
    /// The server session names owned by this terminal pane's host sub-tabs.
    fn host_terminal_sessions(&self) -> Vec<String> {
        Vec::new()
    }
    /// Ends the host session `session` and removes its sub-tab. Returns the sub-tab and whether
    /// its worker owns the kill; otherwise the caller must kill the name separately.
    fn end_host_terminal(&mut self, _session: &str) -> Option<(String, bool)> {
        None
    }
    /// Whether there are (resumable terminals, temporary terminals) when leaving the app.
    /// This is a local snapshot: asking must never wait for a host.
    fn terminal_exit_options(&self) -> (bool, bool) {
        (false, false)
    }
    /// The terminal's sub-tabs kept here: `(sub-tab name, session)`.
    fn kept_sessions(&self) -> Vec<(String, String)> {
        Vec::new()
    }
    /// What the names of this workspace's kept shells start with; `None` for other panes.
    fn kept_prefix(&self) -> Option<String> {
        None
    }
    /// Ends host terminals after their queued input. Returns the server names whose workers own
    /// their kills; the caller handles the other names.
    fn end_host_terminals(&mut self, _deadline: std::time::Instant) -> Vec<String> {
        Vec::new()
    }
    /// Detaches host terminals while robotou leaves their sessions running.
    fn detach_host_terminals(&mut self, _deadline: std::time::Instant) {}
    /// Waits for queued host-terminal work, no later than `deadline`.
    fn wait_host_terminals(&self, _deadline: std::time::Instant) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dummy;

    impl Pane for Dummy {
        fn kind(&self) -> PaneKind {
            PaneKind::Placeholder("dummy".into())
        }
        fn title(&self) -> String {
            "dummy".into()
        }
        fn render(
            &mut self,
            _area: Rect,
            _buf: &mut Buffer,
            _focused: bool,
            _scrollbars: &mut Vec<crate::ScrollbarRegion>,
        ) {
        }
    }

    #[test]
    fn trait_is_object_safe_and_defaults_apply() {
        let mut pane: Box<dyn Pane> = Box::new(Dummy);
        let mut ctx = Ctx::new();
        let key = KeyEvent::new(
            ratatui::crossterm::event::KeyCode::Char('x'),
            ratatui::crossterm::event::KeyModifiers::NONE,
        );
        assert_eq!(pane.handle_key(key, &mut ctx), Handled::No);
        assert!(pane.commands().is_empty());
        assert!(!pane.wants_esc());
        assert!(!pane.tick());
        let document = crate::web_edit::DocumentRef {
            id: crate::web_edit::DocumentId(1),
            generation: crate::web_edit::DocumentGeneration(1),
        };
        assert_eq!(pane.web_document_snapshot(document), None);
        assert_eq!(
            pane.apply_web_document(
                crate::web_edit::DocumentApply {
                    document,
                    expected_epoch: crate::web_edit::EditEpoch(0),
                    operation: crate::web_edit::EditOperationId(1),
                    text: String::new(),
                },
                &mut ctx,
            ),
            None
        );
        assert_eq!(
            pane.save_web_document(
                crate::web_edit::DocumentSave {
                    document,
                    expected_epoch: crate::web_edit::EditEpoch(0),
                    operation: crate::web_edit::EditOperationId(2),
                },
                &mut ctx,
            ),
            None
        );
        pane.handle_transfer_event(
            &crate::transfer::TransferPaneEvent::Started {
                request: crate::transfer::TransferRequestId(1),
                job: crate::transfer::TransferJobRef {
                    id: crate::transfer::TransferJobId(1),
                    generation: crate::transfer::TransferJobGeneration(1),
                },
            },
            &mut ctx,
        );
    }

    #[test]
    fn ctx_collects_and_drains_requests() {
        let mut ctx = Ctx::new();
        assert!(ctx.is_empty());
        ctx.run("tab.next", vec!["2".into()]);
        ctx.notify("saved");
        ctx.open_file("src/main.rs");
        let requests = ctx.take_requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests[0],
            Request::Run {
                command: CommandId::from("tab.next"),
                args: vec!["2".into()],
            }
        );
        assert!(ctx.is_empty());
    }

    #[test]
    fn ctx_records_typed_transfer_requests() {
        let mut ctx = Ctx::new();
        let job = crate::transfer::TransferJobRef {
            id: crate::transfer::TransferJobId(3),
            generation: crate::transfer::TransferJobGeneration(4),
        };
        ctx.start_transfer(crate::transfer::TransferRequest {
            id: crate::transfer::TransferRequestId(2),
            workspace_generation: 8,
            mark_generation: Some(5),
            collision_policy: crate::transfer::TransferCollisionPolicy::Ask,
            operation: crate::transfer::TransferOperation::Download {
                sources: vec![crate::workspace_fs::RelPath::parse("docs").unwrap()],
                destination: PathBuf::from("backup"),
                intent: crate::transfer::TransferDestinationIntent::Container,
            },
        });
        ctx.cancel_transfer(job);
        ctx.transfer_conflict_reply(crate::transfer::TransferConflictReply {
            job,
            conflict: crate::transfer::TransferConflictRef {
                id: crate::transfer::TransferConflictId(6),
                generation: crate::transfer::TransferConflictGeneration(7),
            },
            decision: crate::transfer::TransferConflictDecision::Skip,
            apply_to_all: false,
        });

        let requests = ctx.take_requests();
        assert!(matches!(requests[0], Request::StartTransfer(_)));
        assert_eq!(requests[1], Request::CancelTransfer(job));
        assert!(matches!(requests[2], Request::TransferConflictReply(_)));
    }

    #[test]
    fn pane_kind_context_names() {
        assert_eq!(PaneKind::Editor.context(), "editor");
        assert_eq!(PaneKind::Terminal.context(), "terminal");
        assert_eq!(PaneKind::Placeholder("sql".into()).context(), "sql");
    }
}
