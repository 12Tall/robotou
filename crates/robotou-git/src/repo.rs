//! The repository behind the panel. Everything goes through the `git` CLI, run from the
//! repository root, so paths in the output are always relative to that root. Nothing here
//! touches the screen; the worker thread calls these methods and sends the results back.

use std::path::{Path, PathBuf};
#[cfg(any(test, feature = "testing"))]
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use robotou_core::t;

/// One commit of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    /// Full hash.
    pub hash: String,
    /// Full hashes of the parents, first parent first.
    pub parents: Vec<String>,
    /// Ref names pointing at the commit, e.g. `main`, `origin/main`, `HEAD`, `tag: v1.0`.
    pub refs: Vec<String>,
    /// Author name.
    pub author: String,
    /// Author time as seconds since the epoch.
    pub time: i64,
    /// First line of the message.
    pub subject: String,
}

/// One path from `git status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    /// Path relative to the repository root, `/`-separated.
    pub path: PathBuf,
    /// Status letter in the index, if the index differs from HEAD.
    pub staged: Option<char>,
    /// Status letter in the working tree (`?` for untracked), if it differs from the index.
    pub unstaged: Option<char>,
    /// Former path of a rename or copy.
    pub orig_path: Option<PathBuf>,
}

/// One commit in full, for the history view.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommitDetail {
    pub hash: String,
    pub author: String,
    pub email: String,
    /// Author time, seconds since the epoch.
    pub time: i64,
    /// The whole message.
    pub message: String,
    /// The files it changed: status letter and path (the new path of a rename).
    pub files: Vec<crate::changes::Entry>,
}

/// Reads `git diff-tree --name-status -z`: a status (`M`, `A`, `R100`…), then the path, or for a
/// rename or copy the old path and the new one.
pub fn parse_name_status(out: &[u8]) -> Vec<crate::changes::Entry> {
    let text = String::from_utf8_lossy(out);
    let mut parts = text.split('\0').filter(|p| !p.is_empty());
    let mut files = Vec::new();
    while let Some(status) = parts.next() {
        let letter = status.chars().next().unwrap_or('M');
        let mut path = parts.next().unwrap_or_default();
        if matches!(letter, 'R' | 'C') {
            path = parts.next().unwrap_or(path);
        }
        if !path.is_empty() {
            files.push(crate::changes::Entry {
                path: path.replace('\\', "/"),
                letter,
            });
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    files
}

/// How a line of the working file differs from the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkKind {
    /// New lines.
    Added,
    /// Lines that replaced others.
    Modified,
    /// Lines were removed just above this line.
    Deleted,
}

/// A gutter mark. `line` is zero based.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineMark {
    /// Zero-based line of the working file.
    pub line: usize,
    /// What happened to it.
    pub kind: MarkKind,
}

/// What a git run gave back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitOutput {
    /// The exit code; `None` when git was ended by a signal.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Where git runs: this machine (see [`use_local_host`]), or a remote host whose working tree is seen here
/// through a local cache. Directories are always given, and returned, as local paths.
pub trait GitHost: Send + Sync {
    /// Runs `git args` in `dir`, never prompting, without a pager or optional locks.
    fn run(&self, dir: &Path, args: &[&str]) -> std::io::Result<GitOutput>;

    /// The top-level directory of the working tree containing `dir`, if there is one.
    fn toplevel(&self, dir: &Path) -> Option<PathBuf> {
        let out = self.run(dir, &["rev-parse", "--show-toplevel"]).ok()?;
        if out.code != Some(0) {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let text = text.trim_end_matches(['\r', '\n']);
        (!text.is_empty()).then(|| PathBuf::from(text))
    }

    /// Bounded local branch names for completion. This is a fixed read-only ref query: it does
    /// not fetch, invoke hooks, use a pager, or interpolate command text.
    fn local_branches(&self, dir: &Path, limit: usize) -> Vec<String> {
        self.local_branches_bounded(dir, limit, Duration::from_secs(24 * 60 * 60))
    }

    /// Completion-only branch query. Implementations owning a process must stop it at `timeout`.
    fn local_branches_bounded(&self, dir: &Path, limit: usize, _timeout: Duration) -> Vec<String> {
        if limit == 0 {
            return Vec::new();
        }
        let count = format!("--count={limit}");
        let Ok(out) = self.run(
            dir,
            &[
                "for-each-ref",
                count.as_str(),
                "--format=%(refname:short)",
                "refs/heads",
                "refs/remotes",
            ],
        ) else {
            return Vec::new();
        };
        parse_local_branches(out, limit)
    }

    /// The empty file for `git diff --no-index`.
    fn null_device(&self) -> &'static str;

    /// Whether a `git` program can be run at all.
    fn available(&self) -> bool;
}

fn parse_local_branches(out: GitOutput, limit: usize) -> Vec<String> {
    if out.code != Some(0) || out.stdout.len() > 1024 * 1024 || out.stderr.len() > 1024 * 1024 {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| {
            !line.is_empty() && line.len() <= 1024 && !line.chars().any(char::is_control)
        })
        .take(limit)
        .map(str::to_string)
        .collect()
}

/// Git on this machine, as robotou set it at its start.
static LOCAL_HOST: std::sync::RwLock<Option<Arc<dyn GitHost>>> = std::sync::RwLock::new(None);

/// Sets how git runs on this machine: through its robotou server.
pub fn use_local_host(host: Arc<dyn GitHost>) {
    *LOCAL_HOST.write().unwrap_or_else(|e| e.into_inner()) = Some(host);
}

/// How git runs on this machine.
pub fn local_host() -> Arc<dyn GitHost> {
    let set = LOCAL_HOST.read().unwrap_or_else(|e| e.into_inner()).clone();
    #[cfg(any(test, feature = "testing"))]
    let unset = LocalGit;
    #[cfg(not(any(test, feature = "testing")))]
    let unset = NoGit;
    set.unwrap_or_else(|| Arc::new(unset))
}

/// Before [`use_local_host`]: no git.
#[cfg(not(any(test, feature = "testing")))]
struct NoGit;

#[cfg(not(any(test, feature = "testing")))]
impl GitHost for NoGit {
    fn run(&self, _: &Path, _: &[&str]) -> std::io::Result<GitOutput> {
        Err(std::io::Error::other("git is not set up"))
    }

    fn null_device(&self) -> &'static str {
        "/dev/null"
    }

    fn available(&self) -> bool {
        false
    }
}

/// Git as a child of this process, for tests.
#[cfg(any(test, feature = "testing"))]
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalGit;

#[cfg(any(test, feature = "testing"))]
impl GitHost for LocalGit {
    fn run(&self, dir: &Path, args: &[&str]) -> std::io::Result<GitOutput> {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(Stdio::null())
            .output()?;
        Ok(GitOutput {
            code: out.status.code(),
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }

    fn null_device(&self) -> &'static str {
        if cfg!(windows) {
            "NUL"
        } else {
            "/dev/null"
        }
    }

    fn available(&self) -> bool {
        git_available()
    }
}

/// A repository whose root directory is known.
#[derive(Clone)]
pub struct GitRepo {
    /// Top-level directory of the working tree.
    pub root: PathBuf,
    host: Arc<dyn GitHost>,
}

impl std::fmt::Debug for GitRepo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitRepo").field("root", &self.root).finish()
    }
}

impl PartialEq for GitRepo {
    fn eq(&self, other: &GitRepo) -> bool {
        self.root == other.root
    }
}

impl GitRepo {
    /// The repository that contains `path` (a file or a directory) on this machine, or `None`
    /// when there is no repository or no `git` program.
    pub fn discover(path: &Path) -> Option<GitRepo> {
        GitRepo::discover_with(path, local_host())
    }

    /// The repository that contains the local path `path` as `host` sees it.
    pub fn discover_with(path: &Path, host: Arc<dyn GitHost>) -> Option<GitRepo> {
        let dir = if path.is_dir() { path } else { path.parent()? };
        let root = host.toplevel(dir)?;
        Some(GitRepo { root, host })
    }

    /// The newest `limit` commits of HEAD, newest first. An empty list for a repository with no
    /// commits yet.
    pub fn log(&self, limit: usize) -> Result<Vec<Commit>> {
        if self
            .output(&["rev-parse", "--verify", "-q", "HEAD"])
            .is_err()
        {
            return Ok(Vec::new());
        }
        let count = limit.max(1).to_string();
        let format = "--format=%H%x1f%P%x1f%D%x1f%an%x1f%at%x1f%s%x1e";
        let out = self.output(&["log", "-n", &count, format])?;
        Ok(parse_log(&String::from_utf8_lossy(&out)))
    }

    /// The newest `limit` commits of every branch and tag (`all`) or of HEAD, newest first,
    /// children always before their parents.
    pub fn log_of(&self, limit: usize, all: bool) -> Result<Vec<Commit>> {
        if !all {
            return self.log(limit);
        }
        if self
            .output(&["rev-parse", "--verify", "-q", "HEAD"])
            .is_err()
        {
            return Ok(Vec::new());
        }
        let count = limit.max(1).to_string();
        let format = "--format=%H%x1f%P%x1f%D%x1f%an%x1f%at%x1f%s%x1e";
        let out = self.output(&["log", "--all", "--date-order", "-n", &count, format])?;
        Ok(parse_log(&String::from_utf8_lossy(&out)))
    }

    /// One commit's author, date, whole message and the files it changed against its first
    /// parent (`parent`; none for the first commit).
    pub fn commit_detail(&self, hash: &str, parent: Option<&str>) -> Result<CommitDetail> {
        for id in std::iter::once(hash).chain(parent) {
            if id.is_empty() || !id.chars().all(|c| c.is_ascii_hexdigit()) {
                bail!("{}", t!("not a commit id: {hash}", hash = id));
            }
        }
        let head = self.output(&["show", "-s", "--format=%H%x1f%an%x1f%ae%x1f%at%x1f%B", hash])?;
        let head = String::from_utf8_lossy(&head);
        let mut fields = head.splitn(5, '\x1f');
        let mut next = || fields.next().unwrap_or_default().to_string();
        let (full, author, email, time, message) = (next(), next(), next(), next(), next());
        let mut args = vec![
            "diff-tree",
            "-r",
            "-M",
            "--name-status",
            "-z",
            "--no-commit-id",
        ];
        match parent {
            Some(parent) => args.extend([parent, hash]),
            None => args.extend(["--root", hash]),
        }
        let files = parse_name_status(&self.output(&args)?);
        Ok(CommitDetail {
            hash: full.trim().to_string(),
            author,
            email,
            time: time.trim().parse().unwrap_or(0),
            message: message.trim_end().to_string(),
            files,
        })
    }

    /// The diff of one file in a commit, against its first parent (`parent`).
    pub fn commit_file_diff(&self, hash: &str, parent: Option<&str>, path: &str) -> Result<String> {
        for id in std::iter::once(hash).chain(parent) {
            if id.is_empty() || !id.chars().all(|c| c.is_ascii_hexdigit()) {
                bail!("{}", t!("not a commit id: {hash}", hash = id));
            }
        }
        let out = match parent {
            Some(parent) => self.output(&[
                "diff",
                "-M",
                "--no-color",
                "--no-ext-diff",
                parent,
                hash,
                "--",
                path,
            ])?,
            None => self.output(&[
                "show",
                "--format=",
                "--no-color",
                "--no-ext-diff",
                hash,
                "--",
                path,
            ])?,
        };
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// Every changed path: staged, unstaged and untracked (each file listed on its own).
    pub fn status(&self) -> Result<Vec<Change>> {
        let out = self.output(&["status", "--porcelain=v1", "-z", "--untracked-files=all"])?;
        Ok(parse_porcelain(&out))
    }

    /// The diff of one file, against the index (`staged` false) or against HEAD (`staged`
    /// true). An untracked file is shown as a new file. Empty when nothing differs.
    pub fn diff_file(&self, path: &Path, staged: bool) -> Result<String> {
        let rel = self.relative(path);
        let mut args = vec!["diff", "--no-ext-diff", "--no-color"];
        if staged {
            args.push("--cached");
        }
        args.extend(["--", rel.as_str()]);
        let text = String::from_utf8_lossy(&self.output(&args)?).into_owned();
        if !text.is_empty() || staged {
            return Ok(text);
        }
        if self
            .output(&["ls-files", "--error-unmatch", "--", rel.as_str()])
            .is_ok()
        {
            return Ok(text);
        }
        // Untracked: shown as a new file. A path that is gone (deleted, or never there) has no
        // diff, so a failure here is an empty diff rather than an error.
        let null = self.host.null_device();
        let out = self.output_with(
            &[
                "diff",
                "--no-index",
                "--no-ext-diff",
                "--no-color",
                "--",
                null,
                rel.as_str(),
            ],
            &[0, 1],
        );
        Ok(out
            .map(|out| String::from_utf8_lossy(&out).into_owned())
            .unwrap_or(text))
    }

    /// Everything changed since the last commit, staged or not, of `path` or of the whole
    /// repository: one diff against HEAD, then untracked files as new ones. Before the first
    /// commit, against the empty tree. Empty when nothing changed.
    pub fn diff_since_head(&self, path: Option<&Path>) -> Result<String> {
        let rel = path.map(|p| self.relative(p));
        let base = if self
            .output(&["rev-parse", "--verify", "-q", "HEAD"])
            .is_ok()
        {
            "HEAD"
        } else {
            // The empty tree: every staged file shows as new.
            "4b825dc642cb6eb9a060e54bf8d69288fbe4904b"
        };
        let mut args = vec!["diff", "--no-ext-diff", "--no-color", base];
        if let Some(rel) = &rel {
            args.extend(["--", rel.as_str()]);
        }
        let mut text = String::from_utf8_lossy(&self.output(&args)?).into_owned();
        let untracked: Vec<PathBuf> = match &rel {
            Some(_) if !text.is_empty() => Vec::new(),
            Some(_) => vec![path.expect("rel comes from path").to_path_buf()],
            None => self
                .status()?
                .into_iter()
                .filter(|c| c.unstaged == Some('?'))
                .map(|c| self.root.join(c.path))
                .collect(),
        };
        for file in untracked {
            text.push_str(&self.diff_file(&file, false)?);
        }
        Ok(text)
    }

    /// Message, stat and patch of one commit.
    pub fn show(&self, hash: &str) -> Result<String> {
        if hash.is_empty() || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("{}", t!("not a commit id: {hash}", hash));
        }
        let out = self.output(&[
            "show",
            "--stat",
            "--patch",
            "--no-color",
            "--no-ext-diff",
            hash,
        ])?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// Gutter marks for the working file at `path`, from `git diff -U0` against the index.
    pub fn diff_lines(&self, path: &Path) -> Result<Vec<LineMark>> {
        let rel = self.relative(path);
        let out = self.output(&[
            "diff",
            "-U0",
            "--no-ext-diff",
            "--no-color",
            "--",
            rel.as_str(),
        ])?;
        Ok(parse_hunks(&String::from_utf8_lossy(&out)))
    }

    /// Stages the given paths (`git add -A`), deletions included.
    pub fn stage(&self, paths: &[PathBuf]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        self.run_paths(&["add", "-A"], paths)
    }

    /// Removes the given paths from the index. Falls back to `git reset` when `git restore` is
    /// not available or cannot run (old git, no commits yet).
    pub fn unstage(&self, paths: &[PathBuf]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        match self.run_paths(&["restore", "--staged"], paths) {
            Ok(()) => Ok(()),
            Err(_) => self.run_paths(&["reset", "-q"], paths),
        }
    }

    /// Throws away the working tree's changes: `tracked` files go back to what the index has,
    /// `untracked` files are deleted. The index is not touched.
    pub fn discard(&self, tracked: &[PathBuf], untracked: &[PathBuf]) -> Result<()> {
        self.discard_tracked(tracked)?;
        self.discard_untracked(untracked)
    }

    pub(crate) fn discard_tracked(&self, paths: &[PathBuf]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        // `git checkout --` for a git older than `restore`.
        if self.run_paths(&["restore", "--worktree"], paths).is_err() {
            self.run_paths(&["checkout", "-q"], paths)?;
        }
        Ok(())
    }

    pub(crate) fn discard_untracked(&self, paths: &[PathBuf]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        self.run_paths(&["clean", "-f", "-q"], paths)
    }

    /// Commits the index with `message`.
    pub fn commit(&self, message: &str) -> Result<()> {
        if message.trim().is_empty() {
            bail!("{}", t!("commit message required"));
        }
        self.output(&["commit", "-q", "-m", message])?;
        Ok(())
    }

    /// The current branch, or `None` when HEAD is detached or git fails.
    pub fn branch(&self) -> Option<String> {
        let out = self.output(&["rev-parse", "--abbrev-ref", "HEAD"]).ok()?;
        let text = String::from_utf8_lossy(&out).trim().to_string();
        (!text.is_empty() && text != "HEAD").then_some(text)
    }

    /// Commits on this branch not on its upstream, and on the upstream not here; `None`
    /// without an upstream.
    pub fn ahead_behind(&self) -> Option<(u32, u32)> {
        let out = self
            .output(&["rev-list", "--left-right", "--count", "HEAD...@{upstream}"])
            .ok()?;
        let text = String::from_utf8_lossy(&out);
        let mut numbers = text.split_whitespace().map(|n| n.parse::<u32>().ok());
        Some((numbers.next()??, numbers.next()??))
    }

    /// Pushes the current branch with `git push`. Never prompts for credentials.
    pub fn push(&self) -> Result<()> {
        self.output(&["push"])?;
        Ok(())
    }

    /// `path` as git wants it: relative to the root, `/`-separated.
    fn relative(&self, path: &Path) -> String {
        let rel = if path.is_absolute() {
            path.strip_prefix(&self.root).unwrap_or(path)
        } else {
            path
        };
        let text = rel.to_string_lossy().into_owned();
        if cfg!(windows) {
            text.replace('\\', "/")
        } else {
            text
        }
    }

    fn run_paths(&self, head: &[&str], paths: &[PathBuf]) -> Result<()> {
        let rels: Vec<String> = paths.iter().map(|p| self.relative(p)).collect();
        let mut args: Vec<&str> = head.to_vec();
        args.push("--");
        args.extend(rels.iter().map(String::as_str));
        self.output(&args)?;
        Ok(())
    }

    fn output(&self, args: &[&str]) -> Result<Vec<u8>> {
        self.output_with(args, &[0])
    }

    /// Runs `git args` and returns stdout when the exit code is one of `ok_codes`. Otherwise the
    /// error carries git's own message.
    fn output_with(&self, args: &[&str], ok_codes: &[i32]) -> Result<Vec<u8>> {
        // The flags every call uses: no quoting of paths, no pager.
        let mut all = vec!["-c", "core.quotepath=off", "--no-pager"];
        all.extend_from_slice(args);
        let out = self.host.run(&self.root, &all).with_context(|| {
            t!(
                "cannot run git {command}",
                command = args.first().unwrap_or(&"")
            )
        })?;
        let code = out.code.unwrap_or(-1);
        if ok_codes.contains(&code) {
            return Ok(out.stdout);
        }
        bail!("{}", failure_text(args, &out))
    }
}

/// The message for a failed git call: stderr, else stdout, else a generic text.
fn failure_text(args: &[&str], out: &GitOutput) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let failed = t!("failed");
    let detail = [stderr.trim(), stdout.trim()]
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or(&failed);
    format!("git {}: {detail}", args.first().unwrap_or(&""))
}

/// True when a `git` program can be run at all, for tests.
#[cfg(any(test, feature = "testing"))]
pub fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Reads the output of `git log --format=%H%x1f%P%x1f%D%x1f%an%x1f%at%x1f%s%x1e`.
pub fn parse_log(text: &str) -> Vec<Commit> {
    text.split('\x1e')
        .map(|record| record.trim_start_matches(['\n', '\r']))
        .filter(|record| !record.trim().is_empty())
        .filter_map(|record| {
            let fields: Vec<&str> = record.splitn(6, '\x1f').collect();
            if fields.len() != 6 {
                return None;
            }
            Some(Commit {
                hash: fields[0].trim().to_string(),
                parents: fields[1].split_whitespace().map(str::to_string).collect(),
                refs: parse_refs(fields[2]),
                author: fields[3].to_string(),
                time: fields[4].trim().parse().unwrap_or(0),
                subject: fields[5].trim_end_matches(['\r', '\n']).to_string(),
            })
        })
        .collect()
}

/// Splits the `%D` decoration: `HEAD -> main, tag: v1` becomes `HEAD`, `main`, `tag: v1`.
fn parse_refs(text: &str) -> Vec<String> {
    let mut refs = Vec::new();
    for item in text.split(", ").map(str::trim).filter(|s| !s.is_empty()) {
        match item.strip_prefix("HEAD -> ") {
            Some(branch) => {
                refs.push("HEAD".to_string());
                refs.push(branch.to_string());
            }
            None => refs.push(item.to_string()),
        }
    }
    refs
}

/// Reads `git status --porcelain=v1 -z`: `XY path` entries separated by NUL, where a rename or
/// copy is followed by its former path as one more NUL-separated field.
pub fn parse_porcelain(bytes: &[u8]) -> Vec<Change> {
    let mut fields = bytes.split(|b| *b == 0).filter(|f| !f.is_empty());
    let mut changes = Vec::new();
    while let Some(entry) = fields.next() {
        if entry.len() < 4 {
            continue;
        }
        let x = entry[0] as char;
        let y = entry[1] as char;
        let path = PathBuf::from(String::from_utf8_lossy(&entry[3..]).into_owned());
        let renamed = matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C');
        let orig_path = renamed
            .then(|| fields.next())
            .flatten()
            .map(|f| PathBuf::from(String::from_utf8_lossy(f).into_owned()));
        changes.push(Change {
            path,
            staged: (x != ' ' && x != '?').then_some(x),
            unstaged: (y != ' ').then_some(y),
            orig_path,
        });
    }
    changes
}

/// Reads `git diff -U0` output: every hunk header becomes gutter marks. Hunks that only add
/// lines are `Added`; hunks that replace lines are `Modified`, and surplus removed lines become
/// a `Deleted` mark just below the hunk.
pub fn parse_hunks(text: &str) -> Vec<LineMark> {
    let mut marks = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("@@ ") else {
            continue;
        };
        let spec = rest.split(" @@").next().unwrap_or("");
        let mut parts = spec.split_whitespace();
        let (Some(old), Some(new)) = (parts.next(), parts.next()) else {
            continue;
        };
        let (_, old_count) = parse_range(old.trim_start_matches('-'));
        let (start, count) = parse_range(new.trim_start_matches('+'));
        if count == 0 {
            // Lines were removed after line `start` (1-based), so the mark sits on the next line.
            marks.push(LineMark {
                line: start,
                kind: MarkKind::Deleted,
            });
            continue;
        }
        let modified = old_count.min(count);
        for i in 0..count {
            let kind = if i < modified {
                MarkKind::Modified
            } else {
                MarkKind::Added
            };
            marks.push(LineMark {
                line: start.saturating_sub(1) + i,
                kind,
            });
        }
        if old_count > count {
            marks.push(LineMark {
                line: start.saturating_sub(1) + count,
                kind: MarkKind::Deleted,
            });
        }
    }
    marks
}

/// `start,count` of a hunk range; the count defaults to 1 when omitted.
fn parse_range(text: &str) -> (usize, usize) {
    match text.split_once(',') {
        Some((start, count)) => (start.parse().unwrap_or(0), count.parse().unwrap_or(0)),
        None => (text.parse().unwrap_or(0), 1),
    }
}

/// Where git runs for the files under one local folder: a remote workspace's cache, whose
/// repository is on the host. Set while such a workspace is open.
static MARKS_HOST: std::sync::Mutex<Option<(PathBuf, Arc<dyn GitHost>)>> =
    std::sync::Mutex::new(None);

/// Sets where the gutter marks of the files under `root` come from: `host` (git on a remote
/// workspace's host, its cache seen as `root`), or, with `None`, this machine for every file.
pub fn use_marks_host(host: Option<(PathBuf, Arc<dyn GitHost>)>) {
    *MARKS_HOST.lock().unwrap_or_else(|e| e.into_inner()) = host;
}

// Gutter workers run outside the UI thread. Route by the cache they read, not by
// whichever workspace was most recently focused. The owning Git pane holds the Arc.
static WORKSPACE_HOSTS: std::sync::Mutex<Vec<(PathBuf, std::sync::Weak<dyn GitHost>)>> =
    std::sync::Mutex::new(Vec::new());

pub fn register_marks_host(root: PathBuf, host: Arc<dyn GitHost>) {
    let mut hosts = WORKSPACE_HOSTS.lock().unwrap_or_else(|e| e.into_inner());
    hosts.retain(|(_, host)| host.strong_count() != 0);
    hosts.push((root, Arc::downgrade(&host)));
}

fn remote_host_for(path: &Path) -> Option<Arc<dyn GitHost>> {
    WORKSPACE_HOSTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .rev()
        .filter(|(root, _)| path.starts_with(root))
        .find_map(|(_, host)| host.upgrade())
        .or_else(|| {
            MARKS_HOST
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .filter(|(root, _)| path.starts_with(root))
                .map(|(_, host)| host.clone())
        })
}

/// How git runs for the local path `path`: on the host for a remote workspace's files (see
/// [`use_marks_host`]), else on this machine.
pub fn host_for(path: &Path) -> Arc<dyn GitHost> {
    remote_host_for(path).unwrap_or_else(local_host)
}

/// Gutter marks for the file at `path`, found by discovering its repository: on the host for a
/// file of a remote workspace (see [`use_marks_host`]), else here. Empty when the file is not in
/// a repository or git fails. Meant to run on a short-lived thread.
pub fn line_marks_for(path: &Path) -> Vec<LineMark> {
    let repo = match remote_host_for(path) {
        Some(host) => GitRepo::discover_with(path, host),
        None => GitRepo::discover(path),
    };
    repo.and_then(|repo| repo.diff_lines(path).ok())
        .unwrap_or_default()
}
