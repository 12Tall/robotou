//! The agent's tools in a remote workspace (M7.4). They work on the host, with the same paths
//! and the same answers as on a local project:
//!
//! - `read_file` copies the host's file into the workspace cache first, as opening it does
//!   (unsaved editor text and copies not on the host yet win, as they do locally);
//! - `write_file` and `edit_file` write that copy through the editor, then save it to the host
//!   with the conflict check every save gets; the agent's answer waits for the host's;
//! - `list_dir` and `search_text` run on the host, through its robotou server;
//! - `git_status` and `git_diff` run git on the host, through the server;
//! - `run_command` runs on the host as a kept job, in the root under the login shell;
//! - `get_diagnostics` lists what the language servers on the host report for the files open in
//!   the editor, as locally.
//!
//! The web tools are not about the project and run as usual.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use robotou_core::workspace_fs::RelPath;
use robotou_remote::Base;
use serde_json::Value;

use crate::agent_tools::{
    command_timeout, format_entries, git_diff_of, git_status_of, last_lines, resolve, str_arg,
    OUTPUT_LINES, SEARCH_DEFAULT, SEARCH_MAX,
};
use crate::app::App;
use crate::remote_files::{AgentWait, CopyState, Purpose};

/// What a tool needs to reach the host, taken from the workspace for a worker thread.
pub(crate) struct HostAccess {
    /// The host's robotou server; `None` only when the workspace's files do not go through
    /// one (tests' hosts).
    link: Option<Arc<robotou_remote::HostLink>>,
    root: String,
    cache_root: PathBuf,
}

/// What a tool says when the workspace has no link to the host's server.
const NO_SERVER: &str = "no connection to the host's robotou server";

impl HostAccess {
    /// The project's repository on the host, through its server.
    pub(crate) fn git(&self) -> Option<robotou_git::GitRepo> {
        let host = Arc::new(robotou_remote::git::HostGit::through_server(
            Arc::clone(self.link.as_ref()?),
            &self.cache_root,
            &self.root,
        ));
        robotou_git::GitRepo::discover_with(&self.cache_root, host)
    }
}

/// A call of the agent or a plugin, waiting for the host to check its path.
pub struct PathCheck {
    files: Arc<dyn robotou_remote::RemoteFiles>,
    answer: std::sync::mpsc::Receiver<std::io::Result<()>>,
    chat_id: u64,
    call_id: String,
    name: String,
    input: Value,
}

impl App {
    pub(crate) fn host_access(&self) -> Option<HostAccess> {
        let ws = self.remote.workspace.as_ref()?;
        Some(HostAccess {
            link: ws.files().host_link(),
            root: ws.root.clone(),
            cache_root: self.files_root(),
        })
    }

    /// The workspace path of the agent's `path`, and its copy in the cache. An error when it
    /// leaves the project (or, with `writing`, is in `.git`).
    fn remote_target(&self, path: &str, writing: bool) -> Result<(RelPath, PathBuf), String> {
        let root = self.files_root();
        let resolved = resolve(&root, path, writing)?;
        let real_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        let inside = resolved
            .strip_prefix(&real_root)
            .or_else(|_| resolved.strip_prefix(&root))
            .map_err(|_| format!("{path} is outside the project"))?;
        let text = inside.to_string_lossy().replace('\\', "/");
        if text.is_empty() {
            return Err(format!("{path} is the project root, not a file"));
        }
        let rel = RelPath::parse(&text).map_err(|e| format!("{path}: {e}"))?;
        let local = rel.to_local(&root);
        Ok((rel, local))
    }

    /// Whether the cache has a copy of `local` to work on: open in the editor, or recorded in the
    /// journal (and on disk, unless the agent made it and the host has none yet).
    fn has_remote_copy(&self, local: &Path) -> bool {
        self.remote_copy_ready(local).unwrap_or(false)
    }

    /// Runs an agent tool on the remote workspace. Returns false for tools that are not about
    /// the project, which run as usual. One that names a path waits for the host to say that the
    /// path stays in the workspace: only the host knows where its links lead.
    pub(crate) fn run_remote_agent_tool(
        &mut self,
        chat_id: u64,
        call_id: String,
        name: &str,
        input: &Value,
    ) -> bool {
        let names_path = matches!(
            name,
            "read_file"
                | "write_file"
                | "edit_file"
                | "open_in_editor"
                | "list_dir"
                | "search_text"
        );
        let path = str_arg(input, "path").unwrap_or("").trim().to_string();
        if !names_path || path.is_empty() || path == "." {
            return self.run_checked_remote_tool(chat_id, call_id, name, input);
        }
        let writing = matches!(name, "write_file" | "edit_file");
        let rel = match self.remote_target(&path, writing) {
            Ok((rel, _)) => rel,
            Err(e) => {
                self.answer_agent(chat_id, call_id, false, e);
                return true;
            }
        };
        let Some(ws) = self.remote.workspace.as_ref() else {
            return false;
        };
        let files = ws.files();
        let (tx, answer) = std::sync::mpsc::channel();
        let asked = Arc::clone(&files);
        std::thread::spawn(move || {
            let _ = tx.send(asked.check_inside(&rel, writing));
        });
        self.remote.path_checks.push_back(PathCheck {
            files,
            answer,
            chat_id,
            call_id,
            name: name.to_string(),
            input: input.clone(),
        });
        true
    }

    /// Runs the calls whose paths the host has checked, in the order they were made (an edit may
    /// follow the write of the same file). Called from `tick`.
    pub(crate) fn poll_path_checks(&mut self) -> bool {
        use std::sync::mpsc::TryRecvError;
        let mut changed = false;
        while let Some(check) = self.remote.path_checks.front() {
            let answer = match check.answer.try_recv() {
                Ok(answer) => answer,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => Err(std::io::Error::other("the check ended")),
            };
            let Some(check) = self.remote.path_checks.pop_front() else {
                break;
            };
            changed = true;
            let same = self
                .remote
                .workspace
                .as_ref()
                .is_some_and(|ws| Arc::ptr_eq(&ws.files(), &check.files));
            let refused = match answer {
                _ if !same => Some("the remote workspace was closed".to_string()),
                // Offline, only copies made before are worked on.
                Err(e) if !crate::remote_files::connection_lost(e.kind()) => Some(e.to_string()),
                _ => None,
            };
            match refused {
                Some(why) => self.answer_agent(check.chat_id, check.call_id, false, why),
                None => {
                    self.run_checked_remote_tool(
                        check.chat_id,
                        check.call_id,
                        &check.name,
                        &check.input,
                    );
                }
            }
        }
        changed
    }

    fn run_checked_remote_tool(
        &mut self,
        chat_id: u64,
        call_id: String,
        name: &str,
        input: &Value,
    ) -> bool {
        let served = self
            .remote
            .workspace
            .as_ref()
            .is_some_and(|ws| ws.files().host_link().is_some());
        match name {
            "search_text" | "git_status" | "git_diff" | "run_command" | "job_output" if !served => {
                self.answer_agent(chat_id, call_id, false, NO_SERVER.into())
            }
            "read_file" | "write_file" | "edit_file" | "open_in_editor" => {
                self.remote_file_tool(chat_id, call_id, name, input)
            }
            "list_dir" => self.remote_list_dir(chat_id, call_id, input),
            "search_text" => self.remote_search(chat_id, call_id, input),
            "git_status" | "git_diff" => self.remote_git(chat_id, call_id, name, input),
            "get_diagnostics" => {
                let (ok, text) = self.remote_diagnostics(input);
                self.answer_agent(chat_id, call_id, ok, text)
            }
            "run_command" => self.remote_command(chat_id, call_id, input),
            "job_output" => self.remote_job_output(chat_id, call_id, input),
            _ => return false,
        }
        true
    }

    /// What the language servers on the host report for the workspace's files (all of them, or
    /// the agent's `path`), as locally: they check the files open in the editor.
    fn remote_diagnostics(&self, input: &Value) -> (bool, String) {
        let root = self.files_root();
        let only = match input.get("path").and_then(Value::as_str) {
            Some(path) => match self.remote_target(path, false) {
                Ok((_, local)) => Some(local),
                Err(e) => return (false, e),
            },
            None => None,
        };
        // Only the workspace's: what a local project reported before stays out.
        let problems = self
            .problems
            .iter()
            .filter(|(path, _)| path.starts_with(&root))
            .map(|(path, items)| (path.clone(), items.clone()))
            .collect();
        (
            true,
            crate::agent_tools::diagnostics_text(&root, &problems, only.as_deref()),
        )
    }

    fn remote_file_tool(&mut self, chat_id: u64, call_id: String, name: &str, input: &Value) {
        let writing = matches!(name, "write_file" | "edit_file");
        let path = match str_arg(input, "path") {
            Ok(path) => path.to_string(),
            Err(e) => return self.answer_agent(chat_id, call_id, false, e),
        };
        let (rel, local) = match self.remote_target(&path, writing) {
            Ok(target) => target,
            Err(e) => return self.answer_agent(chat_id, call_id, false, e),
        };
        if name == "open_in_editor" {
            self.open_file(local);
            return self.answer_agent(chat_id, call_id, true, format!("opening {path}"));
        }
        if !self.has_remote_copy(&local) {
            // Fetch first; the call runs again once the copy is here.
            let purpose = Purpose::Agent {
                chat_id,
                call_id,
                tool: name.to_string(),
                input: input.clone(),
            };
            return self.start_fetch(&local, rel, purpose);
        }
        let root = self.files_root();
        if name == "read_file" {
            let (ok, text) = self.read_file_tool(&root, input);
            return self.answer_agent(chat_id, call_id, ok, text);
        }
        let (ok, text) = if name == "write_file" {
            self.write_tool(&root, input)
        } else {
            self.edit_tool(&root, input)
        };
        if !ok {
            return self.answer_agent(chat_id, call_id, false, text);
        }
        // The editor holds it as a copy of the host's file: not reopened from a session, not
        // sent to local language servers.
        let arg = local.to_string_lossy().into_owned();
        self.show_in_editor("editor.open_remote_copy", vec![arg]);
        self.send_agent_write(chat_id, call_id, &local, rel, text);
    }

    /// Saves the copy the agent wrote to the host; the agent is answered with the outcome.
    fn send_agent_write(
        &mut self,
        chat_id: u64,
        call_id: String,
        local: &Path,
        rel: RelPath,
        done: String,
    ) {
        let Some(ws) = self.remote.workspace.as_mut() else {
            return;
        };
        let entry = ws.copies.entries.get(rel.as_str()).cloned();
        if ws.copies.uploading_now(local) {
            ws.copies.again_after(local);
            return self.answer_agent(
                chat_id,
                call_id,
                true,
                format!("{done} (saved here; it goes to the host after the save in progress)"),
            );
        }
        let base = match entry {
            Some(e) if e.new_file => Base::New,
            Some(e) => match e.state {
                CopyState::Conflict { why } => {
                    return self.answer_agent(
                        chat_id,
                        call_id,
                        false,
                        format!(
                            "{done}, but only here: the host's file changed since it was read \
                             ({why}); the user decides with remote overwrite or remote revert"
                        ),
                    )
                }
                _ => Base::Version(e.base),
            },
            None => Base::New,
        };
        ws.copies.agent_waits.insert(
            local.to_path_buf(),
            AgentWait {
                chat_id,
                call_id,
                done,
            },
        );
        self.start_upload(local, rel, base);
    }

    /// A fetch made for an agent call has ended: run the call now that the copy is here, or let
    /// `write_file` create a file the host does not have.
    pub(crate) fn remote_agent_after_fetch(
        &mut self,
        chat_id: u64,
        call_id: String,
        tool: &str,
        input: &Value,
        result: Result<robotou_remote::Version, String>,
        missing: bool,
    ) {
        if missing {
            if tool == "write_file" {
                let target = str_arg(input, "path")
                    .map_err(|e| e.to_string())
                    .and_then(|p| self.remote_target(p, true));
                if let Ok((_, local)) = target {
                    self.record_new_copy(&local);
                    return self.remote_file_tool(chat_id, call_id, tool, input);
                }
            }
            let why = result.err().unwrap_or_default();
            return self.answer_agent(chat_id, call_id, false, why);
        }
        self.remote_file_tool(chat_id, call_id, tool, input);
    }

    fn remote_list_dir(&mut self, chat_id: u64, call_id: String, input: &Value) {
        let path = str_arg(input, "path").unwrap_or(".").trim().to_string();
        let rel = if path.is_empty() || path == "." {
            RelPath::root()
        } else {
            match self.remote_target(&path, false) {
                Ok((rel, _)) => rel,
                Err(e) => return self.answer_agent(chat_id, call_id, false, e),
            }
        };
        let Some(ws) = self.remote.workspace.as_ref() else {
            return;
        };
        let files = ws.files();
        self.spawn_job(chat_id, call_id, move || match files.list_dir(&rel) {
            Ok(entries) => {
                let names = entries
                    .into_iter()
                    .map(|e| {
                        if e.is_dir {
                            format!("{}/", e.name)
                        } else {
                            e.name
                        }
                    })
                    .collect();
                (true, format_entries(names))
            }
            Err(e) => (false, format!("cannot list {path}: {e}")),
        });
    }

    fn remote_search(&mut self, chat_id: u64, call_id: String, input: &Value) {
        let pattern = str_arg(input, "pattern").unwrap_or("").to_string();
        if pattern.is_empty() {
            return self.answer_agent(chat_id, call_id, false, "missing pattern".into());
        }
        let max = input
            .get("max_results")
            .and_then(Value::as_u64)
            .map_or(SEARCH_DEFAULT, |n| (n as usize).clamp(1, SEARCH_MAX));
        let dir = str_arg(input, "path").unwrap_or(".").trim().to_string();
        let dir = if dir.is_empty() || dir == "." {
            ".".to_string()
        } else {
            match self.remote_target(&dir, false) {
                Ok((rel, _)) => rel.as_str().to_string(),
                Err(e) => return self.answer_agent(chat_id, call_id, false, e),
            }
        };
        let Some(ws) = self.remote.workspace.as_ref() else {
            return;
        };
        let files = ws.files();
        let rel =
            RelPath::parse(if dir == "." { "" } else { &dir }).unwrap_or_else(|_| RelPath::root());
        self.spawn_job(chat_id, call_id, move || {
            // Through the host's robotou server: the same search as on this machine.
            match files.search(&rel, &pattern, max) {
                Some(Ok(text)) => (true, text),
                Some(Err(e)) => (false, format!("search on the host failed: {e}")),
                None => (false, NO_SERVER.into()),
            }
        });
    }

    fn remote_git(&mut self, chat_id: u64, call_id: String, name: &str, input: &Value) {
        let file = match input.get("path").and_then(Value::as_str) {
            Some(path) => match self.remote_target(path, false) {
                Ok((_, local)) => Some(local),
                Err(e) => return self.answer_agent(chat_id, call_id, false, e),
            },
            None => None,
        };
        let Some(host) = self.host_access() else {
            return;
        };
        let diff = name == "git_diff";
        self.spawn_job(chat_id, call_id, move || {
            let Some(repo) = host.git() else {
                return (
                    false,
                    "the project on the host is not a git repository".into(),
                );
            };
            let result = if diff {
                git_diff_of(&repo, file.as_deref())
            } else {
                git_status_of(&repo)
            };
            result.map(|t| (true, t)).unwrap_or_else(|e| (false, e))
        });
    }

    /// `job_output`: a kept job's state and the last lines of its output; an ended job read
    /// whole is forgotten on the host.
    fn remote_job_output(&mut self, chat_id: u64, call_id: String, input: &Value) {
        let job = match str_arg(input, "job") {
            Ok(job) => job.to_string(),
            Err(e) => return self.answer_agent(chat_id, call_id, false, e),
        };
        let Some(host) = self.host_access() else {
            return;
        };
        let Some(link) = host.link.clone() else {
            return self.answer_agent(chat_id, call_id, false, NO_SERVER.into());
        };
        self.spawn_job(chat_id, call_id, move || {
            let read = link.with(|c| {
                let (channel, _) = c.job_attach(&job, 0, false)?;
                read_job(&channel)
            });
            match read {
                Ok((text, Some(info))) => {
                    use robotou_server::jobs::JobState;
                    let how = match info.state {
                        JobState::Starting | JobState::Running => "still running".to_string(),
                        JobState::Ended => match (info.code, &info.error) {
                            (Some(code), _) => format!("exit code {code}"),
                            (None, Some(why)) => format!("ended: {why}"),
                            (None, None) => "ended".to_string(),
                        },
                        JobState::Lost => info.error.clone().unwrap_or_default(),
                    };
                    if matches!(info.state, JobState::Ended | JobState::Lost) {
                        let _ = link.with(|c| c.job_forget(&job));
                    }
                    (true, format!("{how}\n{}", last_lines(&text, OUTPUT_LINES)))
                }
                Ok((_, None)) => (false, format!("job {job}: the connection broke")),
                Err(e) => (false, format!("job {job}: {e}")),
            }
        });
    }

    pub(crate) fn remote_command(&mut self, chat_id: u64, call_id: String, input: &Value) {
        let command = match str_arg(input, "command") {
            Ok(command) => command.to_string(),
            Err(e) => return self.answer_agent(chat_id, call_id, false, e),
        };
        let timeout = command_timeout(input);
        let windows = self.remote.workspace.as_ref().is_some_and(|ws| ws.windows);
        let Some(host) = self.host_access() else {
            return;
        };
        let Some(link) = host.link else {
            return self.answer_agent(chat_id, call_id, false, NO_SERVER.into());
        };
        self.spawn_job(chat_id, call_id, move || {
            command_on_server(&link, &host.root, &command, windows, timeout)
        });
    }

    /// For the approval preview: a note when the file is not in the cache yet, so the preview
    /// cannot show the host's text.
    pub(crate) fn remote_preview_note(&self, input: &Value) -> Option<String> {
        self.remote.workspace.as_ref()?;
        let path = str_arg(input, "path").ok()?;
        let (_, local) = self.remote_target(path, true).ok()?;
        (!self.has_remote_copy(&local)).then(|| {
            "(not read from the host yet: its text is fetched when you approve, and the change \
             is checked against it before it is saved there)"
                .to_string()
        })
    }
}

/// Everything a job's channel carries until it closes, and the job as it closed; `None` for the
/// job when the connection broke first.
fn read_job(
    channel: &robotou_server::Channel,
) -> std::io::Result<(String, Option<robotou_server::jobs::JobInfo>)> {
    let mut out = Vec::new();
    loop {
        match channel.recv()? {
            Some(robotou_server::ChannelEvent::Data(bytes)) => out.extend_from_slice(&bytes),
            Some(robotou_server::ChannelEvent::Closed(how)) => {
                let info = how.result.and_then(|v| serde_json::from_value(v).ok());
                return Ok((String::from_utf8_lossy(&out).into_owned(), info));
            }
            None => return Ok((String::from_utf8_lossy(&out).into_owned(), None)),
        }
    }
}

/// The variable that carries the agent's command to `cmd` on a Windows host.
const WINDOWS_COMMAND_VAR: &str = "ROBOTOU_AGENT_COMMAND";

/// How the agent's `command` is started on a host: on Unix in the login shell, so the user's
/// PATH applies; on Windows in `cmd`, as in its terminal. `cmd` does not take its command line
/// apart the way programs are given their arguments, so a command with quotes would arrive
/// mangled as an argument: it comes in a variable instead, which `cmd` expands before it reads
/// the line, so quotes, `&&` and redirections work as typed.
fn agent_argv(command: &str, windows: bool) -> (Vec<String>, BTreeMap<String, String>) {
    if windows {
        let argv = ["cmd", "/c", &format!("%{WINDOWS_COMMAND_VAR}%")]
            .map(String::from)
            .to_vec();
        let env = BTreeMap::from([(WINDOWS_COMMAND_VAR.to_string(), command.to_string())]);
        return (argv, env);
    }
    let argv = [
        "sh",
        "-c",
        "exec \"${SHELL:-sh}\" -lc \"$1\"",
        "sh",
        command,
    ]
    .map(String::from)
    .to_vec();
    (argv, BTreeMap::new())
}

/// The agent's `run_command` on a host through its robotou server: a kept job (M8-5b), started
/// as [`agent_argv`] says, in the workspace root. When the connection breaks it keeps running,
/// and the agent is told its id for `job_output`; at the timeout it is stopped with what it
/// started.
fn command_on_server(
    link: &robotou_remote::HostLink,
    root: &str,
    command: &str,
    windows: bool,
    timeout: std::time::Duration,
) -> (bool, String) {
    let (argv, env) = agent_argv(command, windows);
    let cwd = robotou_remote::server_files::host_root(root);
    let name = format!("agent: {command}");
    // Started once: a retry on a new connection would start it twice.
    let job = match link
        .client()
        .and_then(|(c, _)| c.job_start(&argv, &cwd, &env, &name, root))
    {
        Ok(job) => job,
        Err(e) => return (false, format!("not run on the host: {e}")),
    };
    let channel = match link.with(|c| c.job_attach(&job, 0, true)) {
        Ok((channel, _)) => channel,
        Err(e) => {
            return (
                false,
                format!(
                    "started as job {job} on the host, which keeps it running; its output \
                     could not be read ({e}): job_output reads it"
                ),
            )
        }
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(read_job(&channel));
    });
    match rx.recv_timeout(timeout) {
        Ok(Ok((text, Some(info)))) => {
            let code = match (info.code, info.error) {
                (Some(code), _) => code.to_string(),
                (None, Some(why)) => why,
                (None, None) => "unknown".into(),
            };
            let _ = link.with(|c| c.job_forget(&job));
            (
                true,
                format!("exit code {code}\n{}", last_lines(&text, OUTPUT_LINES)),
            )
        }
        Ok(result) => {
            let text = result.map(|(text, _)| text).unwrap_or_default();
            (
                false,
                format!(
                    "the connection broke; job {job} keeps running on the host (job_output \
                     reads it)\n{}",
                    last_lines(&text, OUTPUT_LINES)
                )
                .trim_end()
                .to_string(),
            )
        }
        Err(_) => {
            let _ = link.with(|c| c.job_signal(&job, robotou_server::proto::Signal::Kill));
            (
                false,
                format!(
                    "timed out after {} s; job {job} was stopped on the host",
                    timeout.as_secs()
                ),
            )
        }
    }
}

// Its one test needs an in-process server, which these tests start on Unix only.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// The agent's command as a kept job through an in-process server: its output and code,
    /// forgotten once read; stopped at the timeout.
    #[test]
    fn an_agent_command_runs_as_a_kept_job() {
        use robotou_remote::server_files::Link;
        let run = tempfile::tempdir().unwrap();
        let place = robotou_server::Place::at(run.path().join("run"));
        let (ready, started) = std::sync::mpsc::channel();
        let at = place.clone();
        std::thread::spawn(move || {
            robotou_server::daemon::serve(&at, std::time::Duration::from_secs(600), move || {
                let _ = ready.send(());
            })
        });
        started
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        let dial = place.clone();
        let link = robotou_remote::HostLink::new(move || {
            robotou_server::Client::connect(&dial).map(Link::client)
        });
        let root = run.path().to_string_lossy().into_owned();
        let (ok, text) = command_on_server(
            &link,
            &root,
            "echo hello-$((6*7)); exit 4",
            false,
            std::time::Duration::from_secs(20),
        );
        assert!(ok, "{text}");
        assert!(text.starts_with("exit code 4\n"), "{text}");
        assert!(text.contains("hello-42"), "{text}");
        let (client, _) = link.client().unwrap();
        assert!(client.jobs(None).unwrap().is_empty(), "forgotten once read");

        let since = std::time::Instant::now();
        let (ok, text) = command_on_server(
            &link,
            &root,
            "sleep 30",
            false,
            std::time::Duration::from_millis(500),
        );
        assert!(!ok && text.contains("timed out"), "{text}");
        assert!(since.elapsed() < std::time::Duration::from_secs(10));
        let jobs = client.jobs(None).unwrap();
        let since = std::time::Instant::now();
        while client.jobs(None).unwrap()[0].state != robotou_server::jobs::JobState::Ended {
            assert!(
                since.elapsed() < std::time::Duration::from_secs(10),
                "{jobs:?}"
            );
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    /// The agent's command reaches `cmd` as typed, quotes, `&&` and redirection included, run
    /// the way the host's server starts a job's program.
    #[test]
    fn an_agent_command_reaches_cmd_as_typed() {
        let dir = tempfile::tempdir().unwrap();
        let command = r#"echo "two  spaces" > "out file.txt" && type "out file.txt" && exit /b 3"#;
        let (argv, env) = agent_argv(command, true);
        let out = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .envs(&env)
            .current_dir(dir.path())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(3), "{stdout}");
        assert!(stdout.contains(r#""two  spaces""#), "{stdout}");
        assert!(dir.path().join("out file.txt").exists());
    }
}
