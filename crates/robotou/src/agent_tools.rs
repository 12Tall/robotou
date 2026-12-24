//! The tools of the agent, run by the app: it owns the files root, the editors, the terminal, the
//! diagnostics and git. Paths are relative to the files root and refused when they leave it.
//! Reads that are quick run on the spot. Searches, git and commands are waited for on a
//! short-lived thread (commands are kept jobs of the robotou server, see `agent_remote`) and their
//! answers are delivered from `tick`.
//!
//! Every answer goes back to the agent pane as `PaneEvent::AgentToolResult`. The pure helpers here
//! (path rules, numbering, listing, searching, marker parsing) need no app and are unit tested.

mod history;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::time::Duration;

use robotou_agent::diff;
use robotou_agent::tools::truncate_result;
use robotou_agent::tools::{DEFAULT_COMMAND_TIMEOUT_SECS, MAX_COMMAND_TIMEOUT_SECS};
use robotou_browser::{Fetcher, Response};
use robotou_core::pane::AgentFileReview;
use robotou_core::{Ctx, Diagnostic, PageLoad, PaneEvent, PaneId, PaneKind, Severity, SplitDir};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::app::{App, DockKind, Focus};

/// Lines `read_file` returns in one call.
pub const READ_LINES: usize = 2000;
/// Entries `list_dir` returns.
pub const LIST_ENTRIES: usize = 500;
/// Matches `search_text` returns when the call does not say.
pub const SEARCH_DEFAULT: usize = 100;
/// The most matches `search_text` returns.
pub const SEARCH_MAX: usize = 1000;
/// The largest file the agent reads.
const READ_BYTES: u64 = 64 * 1024 * 1024;
/// Lines of command output the agent gets.
pub const OUTPUT_LINES: usize = 300;
/// The answer of a `read_page` call: ok, the text, and the page when it was fetched.
type ReadAnswer = (bool, String, Option<Response>);

/// A tool call that is still running when the app is asked for its result.
pub enum AgentJob {
    /// A tool on a short-lived thread; its answer comes on `rx`.
    Thread {
        chat_id: u64,
        call_id: String,
        rx: Receiver<(bool, String)>,
    },
    /// A `read_page` call: the page is fetched on a thread and its answer comes on `rx`. The page
    /// is then also shown in a background browser tab when `[agent] show_pages` is on.
    Read {
        chat_id: u64,
        call_id: String,
        rx: Receiver<ReadAnswer>,
    },
}

pub(crate) fn file_diff_preview(
    name: &str,
    input: &Value,
    old: &str,
    unsaved: bool,
) -> Result<Vec<String>, String> {
    let path = str_arg(input, "path")?;
    let new = if name == "write_file" {
        str_arg(input, "content")?.to_owned()
    } else {
        let old_text = str_arg(input, "old_text")?;
        let new_text = str_arg(input, "new_text")?;
        let count = old.matches(old_text).count();
        if count != 1 {
            return Err(format!(
                "old_text occurs {count} times in {path}; it must occur exactly once"
            ));
        }
        old.replacen(old_text, new_text, 1)
    };
    let mut lines = diff::file_preview(old, &new);
    if unsaved {
        lines.insert(0, robotou_core::t!("Includes unsaved edits"));
    }
    Ok(lines)
}

/// The path of `rel` under `root`, or an error when it leaves the root. `writing` also refuses
/// the `.git` directory. Symbolic links that point outside the root are refused too.
pub fn resolve(root: &Path, rel: &str, writing: bool) -> Result<PathBuf, String> {
    let rel = rel.trim();
    if rel.is_empty() {
        return Err("the path is empty".to_string());
    }
    let root = fs::canonicalize(root).unwrap_or_else(|_| lexical(root));
    let joined = if Path::new(rel).is_absolute() {
        PathBuf::from(rel)
    } else {
        root.join(rel)
    };
    let path = lexical(&joined);
    robotou_core::workspace_fs::check_inside(&root, &path, rel, writing)
        .map_err(|e| e.to_string())?;
    Ok(path)
}

/// `path` with `.` and `..` resolved by text alone.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The lines `start..=end` (1-based, inclusive; the defaults are the whole text) as `  12│ text`,
/// at most [`READ_LINES`] of them, with a note on what is left.
pub fn number_lines(
    text: &str,
    start: Option<usize>,
    end: Option<usize>,
) -> Result<String, String> {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    if total == 0 {
        return Ok("(empty file)".to_string());
    }
    let start = start.unwrap_or(1).max(1);
    if start > total {
        return Err(format!(
            "start_line {start} is past the end of the file ({total} lines)"
        ));
    }
    let end = end.unwrap_or(total).min(total);
    if end < start {
        return Err("end_line is before start_line".to_string());
    }
    let shown_end = end.min(start + READ_LINES - 1);
    let mut out = String::new();
    for number in start..=shown_end {
        out.push_str(&format!("{number:>4}│ {}\n", lines[number - 1]));
    }
    if shown_end < end {
        out.push_str(&format!(
            "… {} more lines: call read_file again with start_line {}",
            end - shown_end,
            shown_end + 1
        ));
    }
    Ok(out.trim_end_matches('\n').to_string())
}

/// A directory listing for the agent: names sorted (directories end in `/`), cut at
/// [`LIST_ENTRIES`].
pub fn format_entries(entries: impl IntoIterator<Item = (String, bool)>) -> String {
    let shown = |(name, is_dir)| if is_dir { format!("{name}/") } else { name };
    let mut entries: Vec<String> = entries.into_iter().map(shown).collect();
    entries.sort();
    if entries.is_empty() {
        return "(empty directory)".to_string();
    }
    let more = entries.len().saturating_sub(LIST_ENTRIES);
    entries.truncate(LIST_ENTRIES);
    let mut out = entries.join("\n");
    if more > 0 {
        out.push_str(&format!("\n… {more} more entries"));
    }
    out
}

/// The diagnostics of one file, or of every file, as `path:line:col: severity: message`.
pub fn diagnostics_text(
    root: &Path,
    problems: &BTreeMap<PathBuf, Vec<Diagnostic>>,
    only: Option<&Path>,
) -> String {
    let mut lines = Vec::new();
    for (path, diagnostics) in problems {
        if only.is_some_and(|wanted| wanted != path.as_path()) {
            continue;
        }
        let shown = path
            .strip_prefix(root)
            .unwrap_or(path)
            .display()
            .to_string();
        for d in diagnostics {
            lines.push(format!(
                "{shown}:{}:{}: {}: {}",
                d.range.start.line + 1,
                d.range.start.col + 1,
                severity_word(d.severity),
                d.message
            ));
        }
    }
    if lines.is_empty() {
        "no problems".to_string()
    } else {
        lines.join("\n")
    }
}

fn severity_word(severity: Severity) -> &'static str {
    match severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
        Severity::Information => "info",
        Severity::Hint => "hint",
    }
}

/// The git status of `repo`: the branch and one line per changed path.
pub fn git_status_text(repo: &robotou_git::GitRepo) -> Result<String, String> {
    let changes = repo.status().map_err(|e| format!("{e:#}"))?;
    let mut lines = Vec::new();
    if let Some(branch) = repo.branch() {
        lines.push(format!("branch {branch}"));
    }
    for change in &changes {
        lines.push(format!(
            "{}{} {}",
            change.staged.unwrap_or(' '),
            change.unstaged.unwrap_or(' '),
            change.path.display()
        ));
    }
    if changes.is_empty() {
        lines.push("clean: no changed paths".to_string());
    }
    Ok(lines.join("\n"))
}

/// The uncommitted diff of one file of `repo`, or of every changed file.
pub fn git_diff_text(repo: &robotou_git::GitRepo, path: Option<&Path>) -> Result<String, String> {
    let mut out = String::new();
    match path {
        Some(path) => {
            out.push_str(&repo.diff_file(path, false).map_err(|e| format!("{e:#}"))?);
        }
        None => {
            let changes = repo.status().map_err(|e| format!("{e:#}"))?;
            for change in changes
                .iter()
                .filter(|c| c.unstaged.is_some() || c.staged.is_some())
            {
                let full = repo.root.join(&change.path);
                let staged = change.unstaged.is_none();
                out.push_str(
                    &repo
                        .diff_file(&full, staged)
                        .map_err(|e| format!("{e:#}"))?,
                );
            }
        }
    }
    if out.trim().is_empty() {
        Ok("no changes".to_string())
    } else {
        Ok(out)
    }
}

/// The lines of `text` after the first `count` from the end.
pub(crate) fn last_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let skip = lines.len().saturating_sub(count);
    lines[skip..].join("\n")
}

/// The lines around an edit, numbered, for the agent to check its change: three lines before the
/// first changed line and three after the last one.
pub fn edit_snippet(text: &str, first: usize, count: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let from = first.saturating_sub(3);
    let to = (first + count + 3).min(lines.len());
    (from..to)
        .map(|i| format!("{:>4}│ {}", i + 1, lines[i]))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A string argument of a tool call.
pub(crate) fn str_arg<'a>(input: &'a Value, key: &str) -> Result<&'a str, String> {
    input
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing {key}"))
}

/// Whether the agent shows the pages it reads in a browser tab: `[agent] show_pages`, on by
/// default.
pub fn show_pages_from_config(config_toml: &str) -> bool {
    robotou_agent::config::AgentSettings::from_toml(config_toml)
        .map(|(settings, _)| settings.show_pages)
        .unwrap_or(true)
}

/// The timeout a command gets: the call's `timeout_secs`, within the limits.
pub(crate) fn command_timeout(input: &Value) -> Duration {
    let secs = input
        .get("timeout_secs")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_COMMAND_TIMEOUT_SECS)
        .clamp(1, MAX_COMMAND_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

impl App {
    /// Runs one tool call of the agent. The answer goes back to the agent pane, now or later.
    pub(crate) fn run_agent_tool(
        &mut self,
        chat_id: u64,
        call_id: String,
        name: String,
        input: Value,
    ) {
        // Tools of plugins and MCP servers run where they do, on this machine.
        if name.starts_with("plugin__") || name.starts_with("mcp__") {
            self.run_external_tool(chat_id, call_id, &name, input);
            return;
        }
        // Agent jobs follow their command target even when SSH is disconnected.
        if chat_id < crate::plugin_requests::PLUGIN_CHAT {
            match name.as_str() {
                "job_output" => return self.job_output(chat_id, call_id, &input),
                "run_command" => return self.start_command(chat_id, call_id, &input, "agent"),
                _ => {}
            }
        }
        // In a remote workspace the project's tools work on the host.
        if self.remote.workspace.is_some()
            && self.run_remote_agent_tool(chat_id, call_id.clone(), &name, &input)
        {
            return;
        }
        let root = self.files_root();
        let snapshot = if chat_id < crate::plugin_requests::PLUGIN_CHAT
            && matches!(name.as_str(), "edit_file" | "write_file")
        {
            self.capture_agent_change(&root, &name, &input)
        } else {
            None
        };
        let answer = match name.as_str() {
            "read_file" => self.read_file_tool(&root, &input),
            "list_dir" => return self.list_tool(chat_id, call_id, &input),
            "get_diagnostics" => match input.get("path").and_then(Value::as_str) {
                Some(path) => match self.resolve_tool_path(&root, path, false) {
                    Ok(file) => (true, diagnostics_text(&root, &self.problems, Some(&file))),
                    Err(e) => (false, e),
                },
                None => (true, diagnostics_text(&root, &self.problems, None)),
            },
            "open_in_editor" => self.open_tool(&root, &input),
            "write_file" => self.write_tool(&root, &input),
            "edit_file" => self.edit_tool(&root, &input),
            "git_status" => return self.git_tool(chat_id, call_id, false, &input),
            "git_diff" => return self.git_tool(chat_id, call_id, true, &input),
            "search_text" => return self.search_tool(chat_id, call_id, &input),
            "run_command" => {
                self.start_command(chat_id, call_id, &input, "agent");
                return;
            }
            "web_search" => match str_arg(&input, "query").map(str::trim) {
                Ok(query) if !query.is_empty() => {
                    let query = query.to_string();
                    let max = input
                        .get("max_results")
                        .and_then(Value::as_u64)
                        .map_or(robotou_browser::search::DEFAULT_RESULTS, |n| {
                            (n as usize).clamp(1, robotou_browser::search::MAX_RESULTS)
                        });
                    let template = robotou_browser::pane::search_template(&self.browser_config);
                    self.spawn_job(chat_id, call_id, move || {
                        let mut fetcher = Fetcher::new();
                        robotou_browser::search::run_search(&mut fetcher, &template, &query, max)
                            .map(|t| (true, t))
                            .unwrap_or_else(|e| (false, e))
                    });
                    return;
                }
                _ => (false, "missing query".to_string()),
            },
            "sql_query" => {
                self.start_sql_query(chat_id, call_id, &input);
                return;
            }
            "read_page" => match str_arg(&input, "url").map(str::trim) {
                Ok(url) if !url.is_empty() => {
                    self.start_read(chat_id, call_id, url.to_string());
                    return;
                }
                _ => (false, "missing url".to_string()),
            },
            "job_output" => {
                self.job_output(chat_id, call_id, &input);
                return;
            }
            other => (false, format!("unknown tool: {other}")),
        };
        if let (true, Some(change)) = (answer.0, snapshot) {
            if let Some(agent) = self.panes.get_mut(&self.docks.agent) {
                agent.agent_file_changed(chat_id, change);
            }
        }
        if answer.0
            && matches!(name.as_str(), "write_file" | "edit_file")
            && self.ws.active_tab().docks.git
        {
            let _ = self.run_git_command("git.refresh", Vec::new());
        }
        self.answer_agent(chat_id, call_id, answer.0, answer.1);
    }

    /// `sql_query`: the SQL pane runs the statement read-only on its worker and answers when the
    /// rows are in (from its tick). Without a SQL pane the answer is an error now.
    fn start_sql_query(&mut self, chat_id: u64, call_id: String, input: &Value) {
        let sql = str_arg(input, "sql").unwrap_or("").trim().to_string();
        if sql.is_empty() {
            self.answer_agent(chat_id, call_id, false, "missing sql".to_string());
            return;
        }
        let request = serde_json::json!({
            "chat_id": chat_id,
            "call_id": call_id,
            "sql": sql,
            "max_rows": input.get("max_rows").and_then(Value::as_u64),
        })
        .to_string();
        let pane = self
            .panes
            .iter()
            .find(|(_, pane)| pane.kind() == robotou_core::PaneKind::Sql)
            .map(|(id, _)| *id);
        let mut ctx = Ctx::new();
        let handled = pane.is_some_and(|id| {
            self.panes
                .get_mut(&id)
                .is_some_and(|pane| pane.run_command("sql.agent_query", &[request], &mut ctx))
        });
        if let Some(id) = pane {
            self.process_pane_requests(id, ctx.take_requests());
        }
        if !handled {
            self.answer_agent(
                chat_id,
                call_id,
                false,
                "no SQL console is open; the user opens a database from the db panel or with \
                 sql connect <path>"
                    .into(),
            );
        }
    }

    /// `read_page`: fetches the page on a thread. The text is cut to the result limit; the page
    /// is shown in a background tab when the answer comes back (see `poll_agent_jobs`).
    fn start_read(&mut self, chat_id: u64, call_id: String, url: String) {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut fetcher = Fetcher::new();
            let answer = match robotou_browser::read_page(&mut fetcher, &url) {
                Ok(read) => (true, truncate_result(&read.text), Some(read.response)),
                Err(e) => (false, e, None),
            };
            let _ = tx.send(answer);
        });
        self.agent_jobs.push(AgentJob::Read {
            chat_id,
            call_id,
            rx,
        });
    }

    /// Shows a page the agent read in a background tab of the browser pane. What is shown stays
    /// as it is.
    fn show_page_in_background(&mut self, response: Response) {
        let page = PageLoad {
            url: response.final_url.to_string(),
            status: response.status,
            content_type: response.content_type,
            body: response.body,
            truncated: response.truncated,
        };
        let id = self.browser_pane_id();
        if let Some(pane) = self.panes.get_mut(&id) {
            pane.show_page_in_background(page);
        }
    }

    /// Sends the answer of a tool call to the agent pane.
    pub(crate) fn answer_agent(
        &mut self,
        chat_id: u64,
        call_id: String,
        ok: bool,
        content: String,
    ) {
        // A plugin's request, made with the agent's tools.
        if chat_id >= crate::plugin_requests::PLUGIN_CHAT {
            return self.answer_plugin(chat_id, ok, content);
        }
        self.broadcast(&PaneEvent::AgentToolResult {
            chat_id,
            call_id,
            ok,
            content,
        });
    }

    /// Runs `work` on a short-lived thread; its answer is delivered from `tick`.
    pub(crate) fn spawn_job(
        &mut self,
        chat_id: u64,
        call_id: String,
        work: impl FnOnce() -> (bool, String) + Send + 'static,
    ) {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let _ = tx.send(work());
        });
        self.agent_jobs.push(AgentJob::Thread {
            chat_id,
            call_id,
            rx,
        });
    }

    /// Resolves a tool path, then gives a remote copy the workspace's own root name.
    fn resolve_tool_path(&self, root: &Path, path: &str, writing: bool) -> Result<PathBuf, String> {
        let path = resolve(root, path, writing)?;
        Ok(self.remote_copy_path(&path).unwrap_or(path))
    }

    /// `read_file`: the open buffer when the file is open, else the disk.
    pub(crate) fn read_file_tool(&self, root: &Path, input: &Value) -> (bool, String) {
        let path = match str_arg(input, "path") {
            Ok(path) => path,
            Err(e) => return (false, e),
        };
        let file = match self.resolve_tool_path(root, path, false) {
            Ok(file) => file,
            Err(e) => return (false, e),
        };
        let text = match self.read_current(&file) {
            Ok(text) => text,
            Err(why) => return (false, format!("cannot read {path}: {why}")),
        };
        let start = input
            .get("start_line")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        let end = input
            .get("end_line")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        // A plugin's `files/read`: the text as it is.
        if input.get("raw").and_then(Value::as_bool) == Some(true) {
            return (true, text);
        }
        match number_lines(&text, start, end) {
            Ok(text) => (true, text),
            Err(e) => (false, e),
        }
    }

    /// The text of a file as the editor has it (unsaved text included), else as the disk has it.
    pub(crate) fn current_text(&self, file: &Path) -> Option<String> {
        self.read_current(file).ok()
    }

    /// [`App::current_text`], or why there is none.
    fn read_current(&self, file: &Path) -> Result<String, String> {
        use robotou_editor::buffer::{read_text, OpenError};
        let open = self.panes.values().find_map(|p| p.open_file_text(file));
        if let Some(text) = open {
            return Ok(text);
        }
        read_text(file, READ_BYTES).map_err(|e| match e {
            OpenError::TooLarge => "larger than 64 MB".to_string(),
            OpenError::Io(e) if e.kind() == std::io::ErrorKind::NotFound => {
                "no such file".to_string()
            }
            e => e.to_string(),
        })
    }

    /// `open_in_editor`: shows the file at the line, and gives focus back to the agent.
    pub(crate) fn open_tool(&mut self, root: &Path, input: &Value) -> (bool, String) {
        let path = match str_arg(input, "path") {
            Ok(path) => path,
            Err(e) => return (false, e),
        };
        let file = match self.resolve_tool_path(root, path, false) {
            Ok(file) if file.is_file() => file,
            Ok(_) => return (false, format!("{path} is not a file")),
            Err(e) => return (false, e),
        };
        let line = input
            .get("line")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .max(1) as usize;
        match self.reveal_editor() {
            Ok(target) => {
                let mut ctx = Ctx::new();
                let args = [
                    file.to_string_lossy().into_owned(),
                    (line - 1).to_string(),
                    "0".to_string(),
                ];
                if let Some(pane) = self.panes.get_mut(&target) {
                    pane.run_command("editor.open_at", &args, &mut ctx);
                }
                self.process_pane_requests(target, ctx.take_requests());
                // A plugin's `editor/open` leaves the editor focused.
                if input.get("keep_focus").and_then(Value::as_bool) != Some(true) {
                    self.return_focus_to_agent();
                }
                (true, format!("opened {path}:{line}"))
            }
            Err(e) => (false, e),
        }
    }

    /// `write_file`: the whole content of the file, through the editor.
    pub(crate) fn write_tool(&mut self, root: &Path, input: &Value) -> (bool, String) {
        let (path, content) = match (str_arg(input, "path"), str_arg(input, "content")) {
            (Ok(path), Ok(content)) => (path, content),
            (Err(e), _) | (_, Err(e)) => return (false, e),
        };
        let file = match self.resolve_tool_path(root, path, true) {
            Ok(file) => file,
            Err(e) => return (false, e),
        };
        let old = self.current_text(&file).unwrap_or_default();
        let changed = diff::changed_lines(&old, content);
        if let Some(parent) = file.parent() {
            if let Err(e) = robotou_editor::buffer::make_folders(parent) {
                return (false, format!("cannot create {}: {e}", parent.display()));
            }
        }
        match self.write_through_editor(&file, content, &changed) {
            Ok(()) => (
                true,
                format!("wrote {} lines to {path}", content.lines().count()),
            ),
            Err(e) => (false, e),
        }
    }

    /// `edit_file`: one exact replacement, through the editor. Answers with a snippet of the result.
    pub(crate) fn edit_tool(&mut self, root: &Path, input: &Value) -> (bool, String) {
        let (path, old_text, new_text) = match (
            str_arg(input, "path"),
            str_arg(input, "old_text"),
            str_arg(input, "new_text"),
        ) {
            (Ok(p), Ok(o), Ok(n)) => (p, o, n),
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => return (false, e),
        };
        let file = match self.resolve_tool_path(root, path, true) {
            Ok(file) => file,
            Err(e) => return (false, e),
        };
        let old = match self.read_current(&file) {
            Ok(old) => old,
            Err(why) => return (false, format!("cannot read {path}: {why}")),
        };
        let count = old.matches(old_text).count();
        if count != 1 {
            return (
                false,
                format!("old_text occurs {count} times in {path}; it must occur exactly once"),
            );
        }
        let expected = old.replacen(old_text, new_text, 1);
        let expected_changed = diff::changed_lines(&old, &expected);
        let (old, new) =
            match self.edit_through_editor(&file, old_text, new_text, &expected_changed) {
                Ok(texts) => texts,
                Err(e) => return (false, e),
            };
        let changed = diff::changed_lines(&old, &new);
        let first = changed.first().copied().unwrap_or(0);
        let snippet = edit_snippet(&new, first, changed.len());
        (true, format!("edited {path}\n{snippet}"))
    }

    /// Applies one exact replacement to the editor's current text and saves it.
    fn edit_through_editor(
        &mut self,
        file: &Path,
        old_text: &str,
        new_text: &str,
        changed: &[usize],
    ) -> Result<(String, String), String> {
        let holders: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(_, pane)| {
                pane.kind() == PaneKind::Editor && pane.open_file_text(file).is_some()
            })
            .map(|(id, _)| *id)
            .collect();
        let target = self.reveal_editor()?;
        let targets = if holders.is_empty() {
            vec![target]
        } else {
            holders
        };
        let mut texts = None;
        for id in targets {
            let mut ctx = Ctx::new();
            let result = self
                .panes
                .get_mut(&id)
                .and_then(|pane| pane.agent_edit(file, old_text, new_text, changed, &mut ctx));
            self.process_pane_requests(id, ctx.take_requests());
            match result {
                Some(Ok(actual)) => {
                    texts.get_or_insert(actual);
                }
                Some(Err(e)) => {
                    self.return_focus_to_agent();
                    return Err(e);
                }
                None => return Err("no editor takes the change".to_string()),
            }
        }
        self.return_focus_to_agent();
        texts.ok_or_else(|| "no editor takes the change".to_string())
    }

    /// Replaces the text of a file through the editor: every editor that has the file open takes
    /// the change, or the editor of the code tab does when none has it. The editor is shown first.
    fn write_through_editor(
        &mut self,
        file: &Path,
        text: &str,
        changed: &[usize],
    ) -> Result<(), String> {
        let holders: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(_, pane)| {
                pane.kind() == PaneKind::Editor && pane.open_file_text(file).is_some()
            })
            .map(|(id, _)| *id)
            .collect();
        let target = self.reveal_editor()?;
        let targets = if holders.is_empty() {
            vec![target]
        } else {
            holders
        };
        for id in targets {
            let mut ctx = Ctx::new();
            let result = self
                .panes
                .get_mut(&id)
                .and_then(|pane| pane.agent_write(file, text, changed, &mut ctx));
            self.process_pane_requests(id, ctx.take_requests());
            match result {
                Some(Ok(())) => {}
                Some(Err(e)) => {
                    self.return_focus_to_agent();
                    return Err(e);
                }
                None => return Err("no editor takes the change".to_string()),
            }
        }
        self.return_focus_to_agent();
        Ok(())
    }

    /// Shows the code tab with an editor focused: the editor that had focus last, or a new split.
    /// Returns that editor.
    pub(crate) fn reveal_editor(&mut self) -> Result<PaneId, String> {
        if !self.allow_leave_focused() {
            return Err("resolve the unsaved settings draft before opening the editor".into());
        }
        if !self.ws.select_tab_named("code") {
            return Err("no code tab to show the file in".to_string());
        }
        self.after_tab_change();
        let target = match self.editor_target() {
            Some(id) => id,
            None => {
                self.focus = Focus::Center;
                self.split_focused(SplitDir::Right)
                    .map_err(|e| e.to_string())?;
                self.ws.active_tab().focus
            }
        };
        self.focus_pane(target);
        Ok(target)
    }

    /// Focus goes back to the agent dock, which is shown on the active tab.
    fn return_focus_to_agent(&mut self) {
        DockKind::Agent.set_visible(self.ws.active_tab_mut(), true);
        self.focus = Focus::Dock(DockKind::Agent);
    }

    /// Read the local disk and buffer together so the diff and the check use the same text.
    fn reviewed_text(&self, file: &Path) -> Result<(String, Option<AgentFileReview>), String> {
        use robotou_editor::buffer::{read_text, OpenError};
        if self.remote.workspace.is_some() {
            // SSH writes require a checked, asynchronous read, even for cached files.
            return Err(robotou_core::t!("SSH review unavailable"));
        }
        let disk = match read_text(file, READ_BYTES) {
            Ok(data) => Some(data),
            Err(OpenError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.to_string()),
        };
        let version = disk.as_ref().map(|s| Sha256::digest(s.as_bytes()).into());
        let text = self
            .panes
            .values()
            .find_map(|p| p.open_file_text(file))
            .or(disk)
            .unwrap_or_default();
        let review = AgentFileReview::Local {
            file: file.to_path_buf(),
            disk: version,
            text: Sha256::digest(text.as_bytes()).into(),
        };
        Ok((text, Some(review)))
    }

    pub(crate) fn agent_review_current(&self, input: &Value, review: &AgentFileReview) -> bool {
        if self.remote.workspace.is_some() || matches!(review, AgentFileReview::Unavailable(_)) {
            return false;
        }
        str_arg(input, "path")
            .and_then(|path| self.resolve_tool_path(&self.files_root(), path, true))
            .and_then(|file| self.reviewed_text(&file))
            .is_ok_and(|(_, current)| current.as_ref() == Some(review))
    }

    /// Preview the same target that the app will use for execution.
    pub(crate) fn agent_preview(
        &self,
        name: &str,
        input: &Value,
    ) -> (Vec<String>, Option<AgentFileReview>) {
        if name == "run_command" {
            return self.command_review(self.agent_pane().map_or(0, |p| p.shell_chat()), input);
        }
        if robotou_agent::tools::personal_review(name) {
            return self.personal_preview(name, input);
        }
        let root = self.files_root();
        let mut review = None;
        let lines = match name {
            "write_file" | "edit_file" => {
                let result = (|| {
                    let path = str_arg(input, "path")?;
                    let file = self.resolve_tool_path(&root, path, true)?;
                    let (old, baseline) = self.reviewed_text(&file)?;
                    let unsaved = matches!(&baseline, Some(AgentFileReview::Local { disk: Some(disk), text, .. }) if disk != text);
                    let lines = file_diff_preview(name, input, &old, unsaved)?;
                    review = baseline;
                    Ok(lines)
                })();
                result.unwrap_or_else(|err: String| {
                    review = Some(AgentFileReview::Unavailable(err.clone()));
                    vec![err]
                })
            }
            "web_search" => {
                vec!["sends the query to the search engine set in [browser] search_url".to_string()]
            }
            "read_page" => vec![format!(
                "fetches {} and reads its text",
                str_arg(input, "url").unwrap_or("")
            )],
            // A tool from outside robotou: who runs it, and everything it is given.
            external if external.starts_with("plugin__") || external.starts_with("mcp__") => {
                let mut parts = external.splitn(3, "__");
                let (kind, source, tool) = (
                    parts.next().unwrap_or(""),
                    parts.next().unwrap_or(""),
                    parts.next().unwrap_or(""),
                );
                let who = if kind == "mcp" {
                    format!("MCP server {source}")
                } else {
                    format!("plugin {source}")
                };
                let mut lines = vec![format!("{tool} of {who}, with:")];
                let pretty = serde_json::to_string_pretty(input).unwrap_or_default();
                lines.extend(pretty.lines().map(str::to_string));
                lines
            }
            _ => Vec::new(),
        };
        let lines = if lines.is_empty() {
            vec!["(no change)".to_string()]
        } else {
            lines
        };
        (lines, review)
    }

    /// Reads the answers of the jobs that finished, and delivers them. Called from `tick`.
    pub(crate) fn poll_agent_jobs(&mut self) -> bool {
        let mut finished: Vec<(u64, String, bool, String)> = Vec::new();
        let mut keep = Vec::new();
        for job in std::mem::take(&mut self.agent_jobs) {
            match job {
                AgentJob::Thread {
                    chat_id,
                    call_id,
                    rx,
                } => match rx.try_recv() {
                    Ok((ok, text)) => finished.push((chat_id, call_id, ok, text)),
                    Err(TryRecvError::Empty) => keep.push(AgentJob::Thread {
                        chat_id,
                        call_id,
                        rx,
                    }),
                    Err(TryRecvError::Disconnected) => finished.push((
                        chat_id,
                        call_id,
                        false,
                        "the tool stopped unexpectedly".to_string(),
                    )),
                },
                AgentJob::Read {
                    chat_id,
                    call_id,
                    rx,
                } => match rx.try_recv() {
                    Ok((ok, text, page)) => {
                        if let (true, Some(response), true) = (ok, page, self.show_pages) {
                            self.show_page_in_background(response);
                        }
                        finished.push((chat_id, call_id, ok, text));
                    }
                    Err(TryRecvError::Empty) => keep.push(AgentJob::Read {
                        chat_id,
                        call_id,
                        rx,
                    }),
                    Err(TryRecvError::Disconnected) => finished.push((
                        chat_id,
                        call_id,
                        false,
                        "the tool stopped unexpectedly".to_string(),
                    )),
                },
            }
        }
        self.agent_jobs = keep;
        let changed = !finished.is_empty();
        for (chat_id, call_id, ok, content) in finished {
            self.answer_agent(chat_id, call_id, ok, content);
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::layout::Rect;
    use robotou_core::text_search::search;
    use robotou_core::Pane;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn dir(name: &str) -> PathBuf {
        crate::test_temp::dir(name)
    }

    struct EditDuringReplace {
        path: PathBuf,
        first_read: AtomicBool,
    }

    impl Pane for EditDuringReplace {
        fn kind(&self) -> PaneKind {
            PaneKind::Placeholder("snapshot".into())
        }

        fn title(&self) -> String {
            "snapshot".into()
        }

        fn render(
            &mut self,
            _area: Rect,
            _buf: &mut ratatui::buffer::Buffer,
            _focused: bool,
            _scrollbars: &mut Vec<robotou_core::ScrollbarRegion>,
        ) {
        }

        fn open_file_text(&self, path: &Path) -> Option<String> {
            if !robotou_core::same_file(path, &self.path) {
                return None;
            }
            if self.first_read.swap(false, Ordering::SeqCst) {
                fs::write(&self.path, "pin\nkeep\n").unwrap();
                Some("needle\nkeep\n".into())
            } else {
                Some("pin\nkeep\n".into())
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_the_agent_opened_follows_a_move_in_a_project_behind_a_link() {
        let base = dir("linked-project");
        let root = base.join("link");
        fs::create_dir_all(base.join("real/src")).unwrap();
        std::os::unix::fs::symlink(base.join("real"), &root).unwrap();
        fs::write(root.join("src/a.txt"), "text\n").unwrap();
        let mut app = App::new_with_root(&root);
        let opened = app.open_tool(&root, &serde_json::json!({"path": "src/a.txt"}));
        assert!(opened.0, "{}", opened.1);
        for (from, to) in [("src/a.txt", "src/b.txt"), ("src", "code")] {
            fs::rename(root.join(from), root.join(to)).unwrap();
            app.moved(root.join(from), root.join(to));
        }
        let open: Vec<PathBuf> = app
            .panes
            .values()
            .flat_map(|pane| pane.open_file_paths())
            .collect();
        assert_eq!(open.len(), 1, "{open:?}");
        assert!(
            robotou_core::same_file(&open[0], &root.join("code/b.txt")),
            "{open:?}"
        );
    }

    #[test]
    fn review_distinguishes_creation_empty_files_and_unreadable_content() {
        let root = dir("review-creation");
        let app = App::new_with_root(&root);
        let file = root.join("a.txt");
        let input = serde_json::json!({"path": "a.txt", "content": "new"});
        let (_, missing) = app.agent_preview("write_file", &input);
        let missing = missing.unwrap();
        assert!(app.agent_review_current(&input, &missing));
        fs::write(&file, "").unwrap();
        assert!(!app.agent_review_current(&input, &missing));
        let (_, empty) = app.agent_preview("write_file", &input);
        let empty = empty.unwrap();
        assert!(app.agent_review_current(&input, &empty));
        let other = serde_json::json!({"path": "b.txt", "content": "new"});
        fs::write(root.join("b.txt"), "").unwrap();
        assert!(!app.agent_review_current(&other, &empty));
        fs::write(&file, [0xff]).unwrap();
        assert!(!app.agent_review_current(&input, &empty));
        let (_, invalid) = app.agent_preview("write_file", &input);
        assert!(matches!(invalid, Some(AgentFileReview::Unavailable(_))));
        assert!(!app.agent_review_current(&input, &invalid.unwrap()));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn review_checks_the_editor_even_when_disk_is_unchanged() {
        let root = dir("review-buffer");
        let file = root.join("a.txt");
        fs::write(&file, "pin\nkeep\n").unwrap();
        let mut app = App::new_with_root(&root);
        let snapshot = app.ws.alloc_pane_id();
        app.panes.insert(
            snapshot,
            Box::new(EditDuringReplace {
                path: file.clone(),
                first_read: AtomicBool::new(true),
            }),
        );
        let input = serde_json::json!({"path": "a.txt", "old_text": "keep", "new_text": "edit"});
        let (lines, review) = app.agent_preview("edit_file", &input);
        assert_eq!(lines[0], "Includes unsaved edits");
        assert!(!app.agent_review_current(&input, &review.unwrap()));
        assert_eq!(fs::read_to_string(file).unwrap(), "pin\nkeep\n");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn an_agent_edit_uses_text_changed_after_its_initial_read() {
        let root = dir("edit-during-replace");
        let file = root.join("a.txt");
        fs::write(&file, "needle\nkeep\n").unwrap();
        let mut app = App::new_with_root(&root);
        let snapshot = app.ws.alloc_pane_id();
        app.panes.insert(
            snapshot,
            Box::new(EditDuringReplace {
                path: file.clone(),
                first_read: AtomicBool::new(true),
            }),
        );

        let (ok, result) = app.edit_tool(
            &root,
            &serde_json::json!({
                "path": "a.txt",
                "old_text": "keep",
                "new_text": "agent"
            }),
        );

        assert!(ok, "{result}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "pin\nagent\n");
        assert_eq!(
            app.panes
                .values()
                .filter(|pane| pane.kind() == PaneKind::Editor)
                .find_map(|pane| pane.open_file_text(&file))
                .as_deref(),
            Some("pin\nagent\n")
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn paths_that_leave_the_root_are_refused() {
        let root = dir("escape");
        assert!(resolve(&root, "src/main.rs", false).is_ok());
        assert!(resolve(&root, "../outside.txt", false).is_err());
        assert!(resolve(&root, "a/../../outside.txt", true).is_err());
        assert!(resolve(&root, "/etc/passwd", false).is_err());
        assert!(resolve(&root, "", false).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn writes_into_git_internals_are_refused() {
        let root = dir("git");
        assert!(resolve(&root, ".git/config", true).is_err());
        assert!(
            resolve(&root, ".git/config", false).is_ok(),
            "reads are fine"
        );
        assert!(resolve(&root, "src/.github/x.yml", true).is_ok());
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_out_of_the_root_is_refused() {
        let root = dir("link");
        let outside = dir("link-target");
        std::os::unix::fs::symlink(&outside, root.join("out")).unwrap();
        assert!(resolve(&root, "out/file.txt", true).is_err());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_file_not_there_yet_is_refused() {
        let root = dir("dangling");
        let outside = dir("dangling-target");
        std::os::unix::fs::symlink(outside.join("new.txt"), root.join("new.txt")).unwrap();
        std::os::unix::fs::symlink(outside.join("sub"), root.join("sub")).unwrap();
        assert!(resolve(&root, "new.txt", true).is_err());
        assert!(resolve(&root, "sub/new.txt", true).is_err());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[cfg(unix)]
    #[test]
    fn git_internals_are_refused_under_other_names() {
        let root = dir("git-names");
        fs::create_dir_all(root.join(".git/hooks")).unwrap();
        std::os::unix::fs::symlink(".git", root.join("g")).unwrap();
        assert!(resolve(&root, "g/hooks/pre-commit", true).is_err());
        assert!(resolve(&root, ".GIT/hooks/pre-commit", true).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn numbered_lines_respect_ranges_and_the_limit() {
        let text = "one\ntwo\nthree\n";
        assert_eq!(
            number_lines(text, None, None).unwrap(),
            "   1│ one\n   2│ two\n   3│ three"
        );
        assert_eq!(number_lines(text, Some(2), Some(2)).unwrap(), "   2│ two");
        assert!(number_lines(text, Some(9), None)
            .unwrap_err()
            .contains("past the end"));
        let long: String = (1..=2500).map(|i| format!("l{i}\n")).collect();
        let shown = number_lines(&long, None, None).unwrap();
        assert!(shown.contains("2000│ l2000"));
        assert!(shown.ends_with("… 500 more lines: call read_file again with start_line 2001"));
        assert_eq!(number_lines("", None, None).unwrap(), "(empty file)");
    }

    #[test]
    fn search_respects_gitignore_and_skips_binary_files() {
        let root = dir("search");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("build")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}\nlet needle = 1;\n").unwrap();
        fs::write(root.join("build/out.rs"), "let needle = 2;\n").unwrap();
        fs::write(root.join(".gitignore"), "build/\n").unwrap();
        fs::write(root.join("blob.bin"), b"needle\0binary").unwrap();
        let text = search(&root, "needle", &root, 100).unwrap();
        assert_eq!(text, "src/main.rs:2: let needle = 1;");
        assert_eq!(search(&root, "absent", &root, 100).unwrap(), "no matches");
        assert!(search(&root, "(", &root, 100)
            .unwrap_err()
            .starts_with("bad pattern"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn search_stops_at_max_results() {
        let root = dir("search-max");
        fs::write(root.join("a.txt"), "x\nx\nx\n").unwrap();
        let text = search(&root, "x", &root, 2).unwrap();
        assert!(text.ends_with("… stopped at 2 matches"), "{text}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn edit_snippets_show_three_lines_around_the_change() {
        let text = "1\n2\n3\n4\n5\n6\n7\n8";
        let snippet = edit_snippet(text, 3, 1);
        assert_eq!(snippet.lines().count(), 7);
        assert!(
            snippet.starts_with("   1│ 1") && snippet.ends_with("   7│ 7"),
            "{snippet}"
        );
    }

    #[test]
    fn diagnostics_are_listed_per_file() {
        let root = PathBuf::from("/work");
        let mut problems = BTreeMap::new();
        let d = Diagnostic {
            range: robotou_core::LspRange::new(
                robotou_core::LspPos::new(2, 4),
                robotou_core::LspPos::new(2, 5),
            ),
            severity: Severity::Error,
            message: "mismatched types".into(),
            source: None,
            code: None,
        };
        problems.insert(root.join("src/a.rs"), vec![d]);
        assert_eq!(
            diagnostics_text(&root, &problems, None),
            "src/a.rs:3:5: error: mismatched types"
        );
        assert_eq!(
            diagnostics_text(&root, &problems, Some(&root.join("src/b.rs"))),
            "no problems"
        );
    }
}
