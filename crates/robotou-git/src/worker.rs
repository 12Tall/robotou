//! The background thread that runs git for the panel. The pane sends [`GitJob`]s over a channel
//! and polls [`GitResult`]s, so the UI thread never waits for git. The thread finds the
//! repository itself first, then answers jobs in order until the pane is dropped.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;

use std::sync::Arc;

use crate::repo::{Change, Commit, GitHost, GitRepo, LineMark};
use robotou_core::t;

/// Commits loaded by a refresh.
pub const LOG_LIMIT: usize = 500;

/// Work for the worker thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitJob {
    /// Load the log and the status.
    Refresh,
    /// Diff of one file, against the index or HEAD.
    Diff {
        /// Path relative to the repository root.
        path: PathBuf,
        /// Diff the index against HEAD instead of the working tree against the index.
        staged: bool,
    },
    /// Message and patch of one commit.
    Show {
        /// Full or short commit hash.
        hash: String,
    },
    /// Stage these paths.
    Stage(Vec<PathBuf>),
    /// Unstage these paths.
    Unstage(Vec<PathBuf>),
    /// Throw away the working tree's changes to these paths: tracked ones, then untracked ones
    /// (deleted).
    Discard(Vec<PathBuf>, Vec<PathBuf>),
    /// One request belonging to a marked write batch.
    BatchWrite {
        id: u64,
        part: u64,
        write: BatchWrite,
    },
    /// Commit the index.
    Commit {
        /// The message.
        msg: String,
    },
    /// Push the current branch.
    Push,
    /// Gutter marks of one file.
    DiffLines {
        /// Path relative to the repository root.
        path: PathBuf,
    },
    /// The history view's log: every branch (`all`) or HEAD's.
    History { all: bool },
    /// One commit in full, against its first parent.
    Detail {
        hash: String,
        parent: Option<String>,
    },
    /// One file's diff in a commit.
    CommitFileDiff {
        hash: String,
        parent: Option<String>,
        path: String,
    },
}

/// A write whose result belongs to one marked batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchWrite {
    Stage(Vec<PathBuf>),
    Unstage(Vec<PathBuf>),
    Discard {
        tracked: Vec<PathBuf>,
        untracked: Vec<PathBuf>,
    },
}

/// The result for one set of paths in a marked write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchWriteResult {
    pub paths: Vec<PathBuf>,
    pub result: Result<(), String>,
}

/// What the worker sends back. Errors are already text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitResult {
    /// Where the repository was found, or why there is none.
    Repo(Result<PathBuf, String>),
    /// Answer to [`GitJob::Refresh`].
    Refreshed {
        /// The log, newest first.
        commits: Result<Vec<Commit>, String>,
        /// The changed paths.
        changes: Result<Vec<Change>, String>,
    },
    /// Answer to [`GitJob::Diff`].
    Diff {
        /// The file that was diffed.
        path: PathBuf,
        /// The diff text, empty when nothing differs.
        text: Result<String, String>,
    },
    /// Answer to [`GitJob::Show`].
    Show {
        /// The hash that was shown.
        hash: String,
        /// The commit text.
        text: Result<String, String>,
    },
    /// Answer to a stage, unstage, commit or push.
    Written {
        /// What to tell the user when it worked, e.g. `staged 2 files`.
        success: String,
        /// Whether git succeeded.
        result: Result<(), String>,
    },
    /// Answer to one request in a marked write batch.
    BatchWritten {
        id: u64,
        part: u64,
        results: Vec<BatchWriteResult>,
    },
    /// Answer to [`GitJob::History`].
    History(Result<Vec<Commit>, String>),
    /// Answer to [`GitJob::Detail`].
    Detail {
        hash: String,
        detail: Result<crate::repo::CommitDetail, String>,
    },
    /// Answer to [`GitJob::CommitFileDiff`].
    CommitFileDiff {
        hash: String,
        path: String,
        text: Result<String, String>,
    },
    /// Answer to [`GitJob::DiffLines`].
    Lines {
        /// The file.
        path: PathBuf,
        /// Its gutter marks.
        marks: Result<Vec<LineMark>, String>,
    },
}

/// Handle on the worker thread. Dropping it ends the thread once its queue is done.
pub struct GitWorker {
    jobs: Sender<GitJob>,
    results: Receiver<GitResult>,
}

impl GitWorker {
    /// Starts a thread that discovers the repository containing `start` and serves jobs.
    pub fn spawn(start: PathBuf) -> GitWorker {
        GitWorker::spawn_with(start, crate::repo::local_host())
    }

    /// [`GitWorker::spawn`] with git running on `host`.
    pub fn spawn_with(start: PathBuf, host: Arc<dyn GitHost>) -> GitWorker {
        let (jobs, job_rx) = channel();
        let (result_tx, results) = channel();
        thread::spawn(move || serve(&start, host, &job_rx, &result_tx));
        GitWorker { jobs, results }
    }

    /// Queues a job. False when the thread has stopped.
    pub fn send(&self, job: GitJob) -> bool {
        self.jobs.send(job).is_ok()
    }

    /// Every result that has arrived so far, without waiting.
    pub fn drain(&self) -> Vec<GitResult> {
        let mut out = Vec::new();
        while let Ok(result) = self.results.try_recv() {
            out.push(result);
        }
        out
    }
}

fn serve(
    start: &std::path::Path,
    host: Arc<dyn GitHost>,
    jobs: &Receiver<GitJob>,
    results: &Sender<GitResult>,
) {
    let repo = match GitRepo::discover_with(start, host.clone()) {
        Some(repo) => {
            let _ = results.send(GitResult::Repo(Ok(repo.root.clone())));
            Some(repo)
        }
        None => {
            let reason = if host.available() {
                t!("not a git repository")
            } else {
                t!("git is not installed")
            };
            let _ = results.send(GitResult::Repo(Err(reason)));
            None
        }
    };
    for job in jobs {
        let result = execute(repo.as_ref(), job);
        if results.send(result).is_err() {
            break;
        }
    }
}

/// Runs one job. Without a repository every job fails with the reason.
fn execute(repo: Option<&GitRepo>, job: GitJob) -> GitResult {
    let Some(repo) = repo else {
        let why = t!("no git repository");
        return match job {
            GitJob::Refresh => GitResult::Refreshed {
                commits: Err(why.clone()),
                changes: Err(why),
            },
            GitJob::Diff { path, .. } => GitResult::Diff {
                path,
                text: Err(why),
            },
            GitJob::Show { hash } => GitResult::Show {
                hash,
                text: Err(why),
            },
            GitJob::DiffLines { path } => GitResult::Lines {
                path,
                marks: Err(why),
            },
            GitJob::History { .. } => GitResult::History(Err(why)),
            GitJob::Detail { hash, .. } => GitResult::Detail {
                hash,
                detail: Err(why),
            },
            GitJob::CommitFileDiff { hash, path, .. } => GitResult::CommitFileDiff {
                hash,
                path,
                text: Err(why),
            },
            GitJob::BatchWrite { id, part, write } => GitResult::BatchWritten {
                id,
                part,
                results: batch_paths(write)
                    .into_iter()
                    .map(|paths| BatchWriteResult {
                        paths,
                        result: Err(why.clone()),
                    })
                    .collect(),
            },
            GitJob::Stage(_)
            | GitJob::Unstage(_)
            | GitJob::Discard(..)
            | GitJob::Commit { .. }
            | GitJob::Push => GitResult::Written {
                success: String::new(),
                result: Err(why),
            },
        };
    };
    match job {
        GitJob::Refresh => GitResult::Refreshed {
            commits: repo.log(LOG_LIMIT).map_err(|e| format!("{e:#}")),
            changes: repo.status().map_err(|e| format!("{e:#}")),
        },
        GitJob::Diff { path, staged } => GitResult::Diff {
            text: repo.diff_file(&path, staged).map_err(|e| format!("{e:#}")),
            path,
        },
        GitJob::Show { hash } => GitResult::Show {
            text: repo.show(&hash).map_err(|e| format!("{e:#}")),
            hash,
        },
        GitJob::History { all } => {
            GitResult::History(repo.log_of(LOG_LIMIT, all).map_err(|e| format!("{e:#}")))
        }
        GitJob::Detail { hash, parent } => GitResult::Detail {
            detail: repo
                .commit_detail(&hash, parent.as_deref())
                .map_err(|e| format!("{e:#}")),
            hash,
        },
        GitJob::CommitFileDiff { hash, parent, path } => GitResult::CommitFileDiff {
            text: repo
                .commit_file_diff(&hash, parent.as_deref(), &path)
                .map_err(|e| format!("{e:#}")),
            hash,
            path,
        },
        GitJob::Stage(paths) => GitResult::Written {
            success: t!("staged {files}", files = count_text(paths.len())),
            result: repo.stage(&paths).map_err(|e| format!("{e:#}")),
        },
        GitJob::Unstage(paths) => GitResult::Written {
            success: t!("unstaged {files}", files = count_text(paths.len())),
            result: repo.unstage(&paths).map_err(|e| format!("{e:#}")),
        },
        GitJob::Discard(tracked, untracked) => GitResult::Written {
            success: t!(
                "discarded the changes to {files}",
                files = count_text(tracked.len() + untracked.len())
            ),
            result: repo
                .discard(&tracked, &untracked)
                .map_err(|e| format!("{e:#}")),
        },
        GitJob::BatchWrite { id, part, write } => {
            let results = match write {
                BatchWrite::Stage(paths) => vec![BatchWriteResult {
                    result: repo.stage(&paths).map_err(|e| format!("{e:#}")),
                    paths,
                }],
                BatchWrite::Unstage(paths) => vec![BatchWriteResult {
                    result: repo.unstage(&paths).map_err(|e| format!("{e:#}")),
                    paths,
                }],
                BatchWrite::Discard { tracked, untracked } => {
                    let mut results = Vec::new();
                    if !tracked.is_empty() {
                        results.push(BatchWriteResult {
                            result: repo.discard_tracked(&tracked).map_err(|e| format!("{e:#}")),
                            paths: tracked,
                        });
                    }
                    if !untracked.is_empty() {
                        results.push(BatchWriteResult {
                            result: repo
                                .discard_untracked(&untracked)
                                .map_err(|e| format!("{e:#}")),
                            paths: untracked,
                        });
                    }
                    results
                }
            };
            GitResult::BatchWritten { id, part, results }
        }
        GitJob::Commit { msg } => GitResult::Written {
            success: t!("committed"),
            result: repo.commit(&msg).map_err(|e| format!("{e:#}")),
        },
        GitJob::Push => GitResult::Written {
            success: t!("pushed"),
            result: repo.push().map_err(|e| format!("{e:#}")),
        },
        GitJob::DiffLines { path } => GitResult::Lines {
            marks: repo.diff_lines(&path).map_err(|e| format!("{e:#}")),
            path,
        },
    }
}

fn batch_paths(write: BatchWrite) -> Vec<Vec<PathBuf>> {
    match write {
        BatchWrite::Stage(paths) | BatchWrite::Unstage(paths) => vec![paths],
        BatchWrite::Discard { tracked, untracked } => [tracked, untracked]
            .into_iter()
            .filter(|paths| !paths.is_empty())
            .collect(),
    }
}

pub(crate) fn count_text(n: usize) -> String {
    match n {
        1 => t!("1 file"),
        n => t!("{n} files", n),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_without_a_repository_fail_with_the_reason() {
        let result = execute(None, GitJob::Push);
        assert_eq!(
            result,
            GitResult::Written {
                success: String::new(),
                result: Err("no git repository".to_string()),
            }
        );
        let result = execute(None, GitJob::DiffLines { path: "a".into() });
        assert!(matches!(result, GitResult::Lines { marks: Err(_), .. }));
    }

    #[test]
    fn count_text_handles_singular_and_plural() {
        assert_eq!(count_text(1), "1 file");
        assert_eq!(count_text(3), "3 files");
    }
}
