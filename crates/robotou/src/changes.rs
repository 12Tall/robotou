//! `changes` (Alt+D): what you changed, as a read-only diff tab. With a file in the focused
//! editor, that file: its unsaved edits, then everything since the last commit (staged or not).
//! Anywhere else, or pressed again on the diff tab, every changed file of the workspace. In a
//! remote workspace git runs on the host.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, TryRecvError};

use robotou_core::t;

use crate::app::App;

/// A diff on its way from a worker: the tab's title, and the text or why there is none.
pub type ChangesJob = Receiver<(String, Result<String, String>)>;

/// How a repository is reached from the worker.
enum Repo {
    Local(PathBuf),
    Host(crate::agent_remote::HostAccess),
}

impl Repo {
    fn open(&self) -> Option<robotou_git::GitRepo> {
        match self {
            Repo::Local(root) => robotou_git::GitRepo::discover(root),
            Repo::Host(host) => host.git(),
        }
    }
}

/// The unified diff of an unsaved buffer against the file as saved, headed like git's.
pub fn unsaved_diff(name: &str, saved: &str, buffer: &str) -> String {
    if saved == buffer {
        return String::new();
    }
    similar::TextDiff::from_lines(saved, buffer)
        .unified_diff()
        .context_radius(3)
        .header(&format!("{name} (saved)"), &format!("{name} (unsaved)"))
        .to_string()
}

impl App {
    /// `changes`: starts the diff of the focused file, or of the whole workspace.
    pub(crate) fn show_changes(&mut self) {
        let root = self.files_root();
        let file = self
            .panes
            .get(&self.focused_id())
            .and_then(|pane| pane.location())
            .map(|(path, _)| path);
        let mut unsaved: Vec<(PathBuf, String)> = self
            .panes
            .values()
            .flat_map(|pane| pane.unsaved_texts())
            .filter(|(path, _)| {
                file.as_deref()
                    .is_none_or(|f| robotou_core::same_file(f, path))
            })
            .collect();
        unsaved.sort();
        let name = |path: &Path| {
            path.strip_prefix(&root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/")
        };
        let unsaved: Vec<(String, PathBuf, String)> = unsaved
            .into_iter()
            .map(|(path, buffer)| (name(&path), path, buffer))
            .collect();
        let title = match &file {
            Some(path) => format!("changes: {}", name(path)),
            None => "changes".to_string(),
        };
        let repo = match self.host_access() {
            Some(host) => Repo::Host(host),
            None => Repo::Local(root),
        };
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut text = String::new();
            for (name, path, buffer) in &unsaved {
                use robotou_editor::buffer::{read_text, OpenError, MAX_FILE_BYTES};
                let saved = match read_text(path, MAX_FILE_BYTES) {
                    Ok(saved) => saved,
                    Err(OpenError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                        String::new()
                    }
                    Err(err) => {
                        let why = t!("cannot open {name}: {err}", name, err);
                        let _ = tx.send((title, Err(why)));
                        return;
                    }
                };
                text.push_str(&unsaved_diff(name, &saved, buffer));
            }
            let committed = match repo.open() {
                Some(git) => git
                    .diff_since_head(file.as_deref())
                    .map_err(|e| format!("{e:#}")),
                None if text.is_empty() => Err(t!("the workspace is not a git repository")),
                None => Ok(String::new()),
            };
            let result = committed.map(|since_head| {
                let mut all = text;
                if !all.is_empty() && !since_head.is_empty() {
                    all.push_str(&format!("\n# {}\n", t!("since the last commit (as saved)")));
                }
                all.push_str(&since_head);
                all
            });
            let _ = tx.send((title, result));
        });
        self.changes_job = Some(rx);
        self.notify(t!("changes: comparing…"));
    }

    /// Opens the diff once it has arrived. Returns true when something changed on screen.
    pub(crate) fn poll_changes(&mut self) -> bool {
        let Some(job) = &self.changes_job else {
            return false;
        };
        let (title, result) = match job.try_recv() {
            Ok(answer) => answer,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => {
                self.changes_job = None;
                return false;
            }
        };
        self.changes_job = None;
        match result {
            Ok(text) if text.trim().is_empty() => {
                let what = match title.strip_prefix("changes: ") {
                    Some(file) => file.to_string(),
                    None => t!("the workspace"),
                };
                self.notify(t!("no changes in {what}", what));
            }
            Ok(text) => {
                self.show_in_editor("editor.open_scratch", vec![title, "diff".into(), text]);
            }
            Err(e) => self.notify(t!("changes: {e}", e)),
        }
        true
    }
}
