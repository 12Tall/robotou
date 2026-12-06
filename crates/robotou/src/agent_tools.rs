//! The tools of the agent, run by the app: it owns the files root, the editors, the terminal, the
//! diagnostics and git. Paths are relative to the files root and refused when they leave it.
//! Reads that are quick run on the spot. Searches, git and commands run on a short-lived thread
//! (commands in a terminal session when there is one) and their answers are delivered from `tick`.
//!
//! Every answer goes back to the agent pane as `PaneEvent::AgentToolResult`. The pure helpers here
//! (path rules, numbering, listing, searching, marker parsing) need no app and are unit tested.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, TryRecvError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ignore::WalkBuilder;
use robotou_agent::diff;
use robotou_agent::tools::truncate_result;
use robotou_agent::tools::{DEFAULT_COMMAND_TIMEOUT_SECS, MAX_COMMAND_TIMEOUT_SECS};
use robotou_browser::{Fetcher, Response};
use robotou_core::{Ctx, Diagnostic, PageLoad, PaneEvent, PaneId, PaneKind, Severity, SplitDir};
use serde_json::Value;

use crate::app::{App, DockKind, Focus};

/// Lines `read_file` returns in one call.
pub const READ_LINES: usize = 2000;
/// Entries `list_dir` returns.
pub const LIST_ENTRIES: usize = 500;
pub use robotou_core::text_search::search;
/// Matches `search_text` returns when the call does not say.
pub const SEARCH_DEFAULT: usize = 100;
/// The most matches `search_text` returns.
pub const SEARCH_MAX: usize = 1000;
/// Lines of command output the agent gets.
pub const OUTPUT_LINES: usize = 300;
/// Lines of terminal scrollback read when looking for a command's end.
const SCROLLBACK_LINES: usize = 5000;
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
    /// A command typed into a terminal session. Its output is read until the end marker shows up,
    /// or until the timeout, when the command is interrupted.
    Terminal {
        chat_id: u64,
        call_id: String,
        session: String,
        marker: String,
        started: Instant,
        timeout: Duration,
    },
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
    let outside = || format!("{rel} is outside the project");
    if !path.starts_with(&root) {
        return Err(outside());
    }
    // The part that is there. A link is there even when its target is not: writing to it would
    // make the target, wherever that is.
    let mut existing = path.as_path();
    while fs::symlink_metadata(existing).is_err() {
        match existing.parent() {
            Some(parent) => existing = parent,
            None => break,
        }
    }
    let real = match fs::canonicalize(existing) {
        Ok(real) if real.starts_with(&root) => real,
        Ok(_) => return Err(outside()),
        // The root itself may not be there.
        Err(_) if !existing.starts_with(&root) || existing == root => existing.to_path_buf(),
        Err(e) => return Err(format!("{rel}: {e}")),
    };
    if writing {
        // By the name given and by where links lead; `.GIT` is the same folder on some systems.
        let in_git = |p: &Path| {
            p.strip_prefix(&root)
                .unwrap_or(Path::new(""))
                .components()
                .any(|c| c.as_os_str().eq_ignore_ascii_case(".git"))
        };
        if in_git(&path) || in_git(&real) {
            return Err(format!(
                "{rel}: the .git directory is not written by the agent"
            ));
        }
    }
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

/// The entries of a directory: sub-directories end with `/`, sorted, respecting `.gitignore`.
pub fn list_dir(dir: &Path) -> Result<String, String> {
    if !dir.is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    let walk = WalkBuilder::new(dir)
        .max_depth(Some(1))
        .require_git(false)
        .hidden(false)
        .filter_entry(|e| e.file_name() != ".git")
        .build();
    let mut entries = Vec::new();
    for entry in walk.flatten() {
        if entry.depth() == 0 {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().is_some_and(|t| t.is_dir()) {
            entries.push(format!("{name}/"));
        } else {
            entries.push(name);
        }
    }
    Ok(format_entries(entries))
}

/// A directory listing for the agent: names sorted (directories end in `/`), cut at
/// [`LIST_ENTRIES`].
pub fn format_entries(mut entries: Vec<String>) -> String {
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

/// The git status of the project: the branch and one line per changed path.
pub fn git_status_text(root: &Path) -> Result<String, String> {
    let repo = robotou_git::GitRepo::discover(root).ok_or("the project is not a git repository")?;
    git_status_of(&repo)
}

/// [`git_status_text`] for a repository already found (on this machine or a remote host).
pub fn git_status_of(repo: &robotou_git::GitRepo) -> Result<String, String> {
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

/// The uncommitted diff of one file, or of every changed file.
pub fn git_diff_text(root: &Path, path: Option<&Path>) -> Result<String, String> {
    let repo = robotou_git::GitRepo::discover(root).ok_or("the project is not a git repository")?;
    git_diff_of(&repo, path)
}

/// [`git_diff_text`] for a repository already found (on this machine or a remote host).
pub fn git_diff_of(repo: &robotou_git::GitRepo, path: Option<&Path>) -> Result<String, String> {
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

/// Runs `command` with the platform shell in `root`, without a terminal. Output over the timeout
/// is cut off by killing the process. The answer is `(ok, text)`: the exit code and the last
/// [`OUTPUT_LINES`] lines of output. A timed-out command is an error.
pub fn run_fallback(root: &Path, command: &str, timeout: Duration) -> (bool, String) {
    let (shell, flag) = if cfg!(windows) {
        ("cmd", "/C")
    } else {
        ("sh", "-c")
    };
    let mut command_line = Command::new(shell);
    command_line
        .arg(flag)
        .arg(command)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own process group, so a timeout stops the commands the shell started too.
        command_line.process_group(0);
    }
    let mut child = match command_line.spawn() {
        Ok(child) => child,
        Err(err) => return (false, format!("cannot start {shell}: {err}")),
    };
    let out_reader = child.stdout.take().map(read_chunks);
    let err_reader = child.stderr.take().map(read_chunks);
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() >= timeout => {
                kill_tree(&mut child);
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(_) => break None,
        }
    };
    let mut output = collect_output(out_reader);
    output.push_str(&collect_output(err_reader));
    let body = last_lines(&output, OUTPUT_LINES);
    match status {
        Some(status) => {
            let code = status
                .code()
                .map_or_else(|| "unknown".to_string(), |c| c.to_string());
            (true, format!("exit code {code}\n{body}"))
        }
        None => (
            false,
            format!(
                "timed out after {} s; the command was stopped\n{body}",
                timeout.as_secs()
            ),
        ),
    }
}

/// Reads a pipe on a thread, sending each chunk of bytes as it comes.
fn read_chunks<R: Read + Send + 'static>(mut reader: R) -> Receiver<Vec<u8>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    rx
}

/// The text of a pipe. It ends when the pipe closes, or after a short wait with no more output,
/// so a grandchild that keeps the pipe open cannot hold the answer back.
fn collect_output(reader: Option<Receiver<Vec<u8>>>) -> String {
    let Some(rx) = reader else {
        return String::new();
    };
    let mut bytes = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match rx.recv_timeout(left.min(Duration::from_millis(50))) {
            Ok(chunk) => bytes.extend_from_slice(&chunk),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Kills a command and the processes its shell started (on unix: its process group).
fn kill_tree(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .arg("-KILL")
            .arg(format!("-{}", child.id()))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// The command line typed into a terminal session: it prints `begin`, runs `command` and prints
/// `end` followed by the exit code, so the output between them can be read back.
pub fn wrap_for_terminal(marker: &str, command: &str, shell: &str) -> String {
    if cfg!(windows) {
        let shell = shell.to_ascii_lowercase();
        if shell.contains("powershell") || shell.contains("pwsh") {
            format!(
                "Write-Output '__ROBOTOU_BEGIN_{marker}__'; {command}; Write-Output ('__ROBOTOU_END_{marker}__ ' + $LASTEXITCODE)"
            )
        } else {
            format!("echo __ROBOTOU_BEGIN_{marker}__ & {command} & echo __ROBOTOU_END_{marker}__ %ERRORLEVEL%")
        }
    } else {
        format!("echo __ROBOTOU_BEGIN_{marker}__; {command}; echo __ROBOTOU_END_{marker}__ $?")
    }
}

/// The exit code and the output between the markers of a wrapped command, once the end marker is
/// on screen. `None` while the command has not finished.
pub fn parse_marked(output: &str, marker: &str) -> Option<(i32, String)> {
    let begin = format!("__ROBOTOU_BEGIN_{marker}__");
    let end_prefix = format!("__ROBOTOU_END_{marker}__ ");
    let lines: Vec<&str> = output.lines().collect();
    let start = lines.iter().position(|l| l.trim() == begin)?;
    let (end, code) = lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find_map(|(i, l)| {
            let rest = l.trim().strip_prefix(&end_prefix)?;
            rest.trim().parse::<i32>().ok().map(|code| (i, code))
        })?;
    Some((
        code,
        last_lines(&lines[start + 1..end].join("\n"), OUTPUT_LINES),
    ))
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

/// A marker unique to one command: the time and a counter.
fn new_marker(seq: u64) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{nanos:x}{seq:x}")
}

/// The session name a command runs in: `agent`, or the first `agent N` no command is using.
fn session_name(busy: &[String]) -> String {
    if !busy.iter().any(|s| s == "agent") {
        return "agent".to_string();
    }
    (2..)
        .map(|n| format!("agent {n}"))
        .find(|name| !busy.contains(name))
        .unwrap_or_else(|| "agent".to_string())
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
        // In a remote workspace the project's tools work on the host.
        if self.remote.workspace.is_some()
            && self.run_remote_agent_tool(chat_id, call_id.clone(), &name, &input)
        {
            return;
        }
        let root = self.files_root();
        let answer = match name.as_str() {
            "read_file" => self.read_file_tool(&root, &input),
            "list_dir" => {
                let path = str_arg(&input, "path").unwrap_or(".");
                resolve(&root, path, false)
                    .and_then(|dir| list_dir(&dir))
                    .map(|text| (true, text))
                    .unwrap_or_else(|e| (false, e))
            }
            "get_diagnostics" => match input.get("path").and_then(Value::as_str) {
                Some(path) => match resolve(&root, path, false) {
                    Ok(file) => (true, diagnostics_text(&root, &self.problems, Some(&file))),
                    Err(e) => (false, e),
                },
                None => (true, diagnostics_text(&root, &self.problems, None)),
            },
            "open_in_editor" => self.open_tool(&root, &input),
            "write_file" => self.write_tool(&root, &input),
            "edit_file" => self.edit_tool(&root, &input),
            "git_status" => {
                self.spawn_job(chat_id, call_id, move || {
                    git_status_text(&root)
                        .map(|t| (true, t))
                        .unwrap_or_else(|e| (false, e))
                });
                return;
            }
            "git_diff" => {
                let path = input
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let file = match path.as_deref().map(|p| resolve(&root, p, false)) {
                    Some(Err(e)) => {
                        self.answer_agent(chat_id, call_id, false, e);
                        return;
                    }
                    Some(Ok(file)) => Some(file),
                    None => None,
                };
                self.spawn_job(chat_id, call_id, move || {
                    git_diff_text(&root, file.as_deref())
                        .map(|t| (true, t))
                        .unwrap_or_else(|e| (false, e))
                });
                return;
            }
            "search_text" => {
                let pattern = str_arg(&input, "pattern").unwrap_or("").to_string();
                let max = input
                    .get("max_results")
                    .and_then(Value::as_u64)
                    .map_or(SEARCH_DEFAULT, |n| (n as usize).clamp(1, SEARCH_MAX));
                let dir = str_arg(&input, "path").unwrap_or(".").to_string();
                match resolve(&root, &dir, false) {
                    Ok(dir) => {
                        self.spawn_job(chat_id, call_id, move || {
                            search(&root, &pattern, &dir, max)
                                .map(|t| (true, t))
                                .unwrap_or_else(|e| (false, e))
                        });
                        return;
                    }
                    Err(e) => (false, e),
                }
            }
            "run_command" => {
                self.start_command(chat_id, call_id, &root, &input);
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
            // Kept jobs are run_command's on a host with robotou's server.
            "job_output" => (
                false,
                "no such job: commands keep running as jobs only on a remote host with \
                 robotou's server"
                    .to_string(),
            ),
            other => (false, format!("unknown tool: {other}")),
        };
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
        self.process_requests(ctx.take_requests());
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

    /// Shows a page the agent read in a background tab of the browser pane. The web tab stays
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

    /// `read_file`: the open buffer when the file is open, else the disk.
    pub(crate) fn read_file_tool(&self, root: &Path, input: &Value) -> (bool, String) {
        let path = match str_arg(input, "path") {
            Ok(path) => path,
            Err(e) => return (false, e),
        };
        let file = match resolve(root, path, false) {
            Ok(file) => file,
            Err(e) => return (false, e),
        };
        let text = match self.current_text(&file) {
            Some(text) => text,
            None => return (false, format!("cannot read {path}: no such file")),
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
        self.panes
            .values()
            .find_map(|pane| pane.open_file_text(file))
            .or_else(|| fs::read_to_string(file).ok())
    }

    /// `open_in_editor`: shows the file at the line, and gives focus back to the agent.
    pub(crate) fn open_tool(&mut self, root: &Path, input: &Value) -> (bool, String) {
        let path = match str_arg(input, "path") {
            Ok(path) => path,
            Err(e) => return (false, e),
        };
        let file = match resolve(root, path, false) {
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
                self.process_requests(ctx.take_requests());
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
        let file = match resolve(root, path, true) {
            Ok(file) => file,
            Err(e) => return (false, e),
        };
        let old = self.current_text(&file).unwrap_or_default();
        let changed = diff::changed_lines(&old, content);
        if let Some(parent) = file.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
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
        let file = match resolve(root, path, true) {
            Ok(file) => file,
            Err(e) => return (false, e),
        };
        let Some(old) = self.current_text(&file) else {
            return (false, format!("cannot read {path}: no such file"));
        };
        let count = old.matches(old_text).count();
        if count != 1 {
            return (
                false,
                format!("old_text occurs {count} times in {path}; it must occur exactly once"),
            );
        }
        let new = old.replacen(old_text, new_text, 1);
        let changed = diff::changed_lines(&old, &new);
        let first = changed.first().copied().unwrap_or(0);
        if let Err(e) = self.write_through_editor(&file, &new, &changed) {
            return (false, e);
        }
        let snippet = edit_snippet(&new, first, changed.len());
        (true, format!("edited {path}\n{snippet}"))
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
            self.process_requests(ctx.take_requests());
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

    /// `run_command`: typed into a terminal session named `agent` (or a free `agent N`) when the
    /// terminal can be used; otherwise run by the shell on a thread.
    fn start_command(&mut self, chat_id: u64, call_id: String, root: &Path, input: &Value) {
        let command = match str_arg(input, "command") {
            Ok(command) => command.to_string(),
            Err(e) => {
                self.answer_agent(chat_id, call_id, false, e);
                return;
            }
        };
        let timeout = command_timeout(input);
        let busy: Vec<String> = self
            .agent_jobs
            .iter()
            .filter_map(|job| match job {
                AgentJob::Terminal { session, .. } => Some(session.clone()),
                AgentJob::Thread { .. } | AgentJob::Read { .. } => None,
            })
            .collect();
        let session = session_name(&busy);
        self.agent_marker_seq += 1;
        let marker = new_marker(self.agent_marker_seq);
        let line = wrap_for_terminal(&marker, &command, &robotou_term::default_shell());
        let terminal = self.docks.terminal;
        let sent = self
            .panes
            .get_mut(&terminal)
            .and_then(|pane| pane.run_in_named_session(&session, &line));
        match sent {
            Some(Ok(())) => {
                DockKind::Terminal.set_visible(self.ws.active_tab_mut(), true);
                self.agent_jobs.push(AgentJob::Terminal {
                    chat_id,
                    call_id,
                    session,
                    marker,
                    started: Instant::now(),
                    timeout,
                });
            }
            Some(Err(e)) => self.answer_agent(chat_id, call_id, false, e),
            None => {
                let root = root.to_path_buf();
                self.spawn_job(chat_id, call_id, move || {
                    run_fallback(&root, &command, timeout)
                });
            }
        }
    }

    /// The preview a call that needs approval shows: the diff for `write_file` and `edit_file`.
    /// `run_command` previews are made by the agent pane itself.
    pub(crate) fn agent_preview(&self, name: &str, input: &Value) -> Vec<String> {
        let root = self.files_root();
        let lines = match name {
            "write_file" => {
                let (Ok(path), Ok(content)) = (str_arg(input, "path"), str_arg(input, "content"))
                else {
                    return vec!["invalid input".to_string()];
                };
                match resolve(&root, path, true) {
                    Ok(file) => {
                        diff::preview(&self.current_text(&file).unwrap_or_default(), content)
                    }
                    Err(e) => vec![e],
                }
            }
            "edit_file" => {
                let (Ok(path), Ok(old_text), Ok(new_text)) = (
                    str_arg(input, "path"),
                    str_arg(input, "old_text"),
                    str_arg(input, "new_text"),
                ) else {
                    return vec!["invalid input".to_string()];
                };
                match resolve(&root, path, true) {
                    Ok(file) => {
                        let old = self.current_text(&file).unwrap_or_default();
                        let count = old.matches(old_text).count();
                        if count == 1 {
                            diff::preview(&old, &old.replacen(old_text, new_text, 1))
                        } else {
                            vec![format!("old_text occurs {count} times in {path}; it must occur exactly once")]
                        }
                    }
                    Err(e) => vec![e],
                }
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
        let mut lines = if lines.is_empty() {
            vec!["(no change)".to_string()]
        } else {
            lines
        };
        if matches!(name, "write_file" | "edit_file") {
            if let Some(note) = self.remote_preview_note(input) {
                lines.insert(0, note);
            }
        }
        lines
    }

    /// Reads the answers of the jobs that finished, and delivers them. Called from `tick`.
    pub(crate) fn poll_agent_jobs(&mut self) -> bool {
        let terminal = self.docks.terminal;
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
                AgentJob::Terminal {
                    chat_id,
                    call_id,
                    session,
                    marker,
                    started,
                    timeout,
                } => {
                    let output = self
                        .panes
                        .get(&terminal)
                        .and_then(|pane| pane.recent_output_in(&session, SCROLLBACK_LINES));
                    if let Some((code, body)) =
                        output.as_deref().and_then(|o| parse_marked(o, &marker))
                    {
                        finished.push((
                            chat_id,
                            call_id,
                            true,
                            format!("exit code {code}\n{body}"),
                        ));
                    } else if started.elapsed() >= timeout {
                        if let Some(pane) = self.panes.get_mut(&terminal) {
                            pane.interrupt_session(&session);
                        }
                        let body = output
                            .map(|o| last_lines(&o, OUTPUT_LINES))
                            .unwrap_or_default();
                        finished.push((
                            chat_id,
                            call_id,
                            false,
                            format!(
                                "timed out after {} s; the command was interrupted\n{body}",
                                timeout.as_secs()
                            ),
                        ));
                    } else {
                        keep.push(AgentJob::Terminal {
                            chat_id,
                            call_id,
                            session,
                            marker,
                            started,
                            timeout,
                        });
                    }
                }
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

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("robotou-tools-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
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
    fn directories_list_dirs_with_a_slash_and_respect_gitignore() {
        let root = dir("list");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("a.txt"), "x").unwrap();
        fs::write(root.join("secret.log"), "x").unwrap();
        fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        let text = list_dir(&root).unwrap();
        assert!(text.contains("src/"), "{text}");
        assert!(text.contains("a.txt"));
        assert!(
            !text.contains("secret.log"),
            "ignored entries are not listed: {text}"
        );
        let _ = fs::remove_dir_all(&root);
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
    fn markers_wrap_the_command_and_parse_back() {
        let line = wrap_for_terminal("abc", "cargo test", "/bin/zsh");
        if !cfg!(windows) {
            assert_eq!(
                line,
                "echo __ROBOTOU_BEGIN_abc__; cargo test; echo __ROBOTOU_END_abc__ $?"
            );
        }
        let screen = "$ echo __ROBOTOU_BEGIN_abc__; cargo test; echo __ROBOTOU_END_abc__ $?\n__ROBOTOU_BEGIN_abc__\nrunning 3 tests\nok\n__ROBOTOU_END_abc__ 0\n$ ";
        assert_eq!(
            parse_marked(screen, "abc"),
            Some((0, "running 3 tests\nok".to_string()))
        );
        let unfinished = "__ROBOTOU_BEGIN_abc__\nstill running";
        assert_eq!(parse_marked(unfinished, "abc"), None);
        assert_eq!(parse_marked(screen, "other"), None);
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

    #[cfg(unix)]
    #[test]
    fn the_fallback_captures_output_and_exit_code_and_times_out() {
        let root = dir("fallback");
        let (ok, text) = run_fallback(
            &root,
            "echo hello; echo oops 1>&2; exit 3",
            Duration::from_secs(20),
        );
        assert!(ok);
        assert!(text.starts_with("exit code 3\n"), "{text}");
        assert!(text.contains("hello") && text.contains("oops"), "{text}");
        let started = Instant::now();
        let (ok, text) = run_fallback(&root, "sleep 30", Duration::from_secs(1));
        assert!(!ok, "{text}");
        assert!(text.contains("timed out after 1 s"), "{text}");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "the process was killed"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sessions_are_reused_only_when_idle() {
        assert_eq!(session_name(&[]), "agent");
        assert_eq!(session_name(&["agent".to_string()]), "agent 2");
        assert_eq!(
            session_name(&["agent".to_string(), "agent 2".to_string()]),
            "agent 3"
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
