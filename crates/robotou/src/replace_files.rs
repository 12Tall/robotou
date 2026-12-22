//! `project replace`: search the project, read every matching file whole, preview its changed
//! lines, then apply only the ticked ones with version checks.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};

use regex::Regex;
use robotou_core::workspace_fs::RelPath;
use robotou_core::{t, FileEdits};
use robotou_core::{PaneEvent, PaneId, PaneKind, TextEditC};
use robotou_remote::{Base, RemoteFiles, StoreError, Version};

use crate::app::App;
use crate::panes::{ReplaceFileView, ReplaceLineView, ReplacePane};
use crate::project::ProjectGit;
use crate::remote_file_ops::{ReplaceFetchPurpose, ReplaceFetchTask, ReplaceWriteTask};
use crate::remote_files::connection_lost;

const MAX: usize = 1000;
const WORKERS: usize = 8;
/// Full file text and changed lines retained by one preview.
const PREVIEW_TEXT_BYTES: usize = 32 * 1024 * 1024;

fn next_operation() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewSource {
    Open,
    Closed,
}

#[derive(Debug, Clone)]
struct LineChange {
    line: u32,
    col: u32,
    old: String,
    new: String,
    start: usize,
    end: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct PreviewFile {
    rel: RelPath,
    path: PathBuf,
    source: PreviewSource,
    version: Option<Version>,
    open_epoch: u64,
    edit_epochs: BTreeMap<PaneId, u64>,
    original: String,
    lines: Vec<LineChange>,
    issue: Option<String>,
}

struct PreviewBudgetState {
    next: usize,
    used: usize,
    limited: bool,
}

#[derive(Clone)]
pub(crate) struct PreviewBudget {
    state: Arc<(Mutex<PreviewBudgetState>, Condvar)>,
}

impl PreviewBudget {
    fn new() -> PreviewBudget {
        PreviewBudget {
            state: Arc::new((
                Mutex::new(PreviewBudgetState {
                    next: 0,
                    used: 0,
                    limited: false,
                }),
                Condvar::new(),
            )),
        }
    }

    fn keep(&self, index: usize, file: &PreviewFile, too_long: bool) -> bool {
        let relevant = !file.lines.is_empty() || file.issue.is_some();
        let bytes = preview_text_bytes(file);
        let (lock, ready) = &*self.state;
        let mut state = lock.lock().unwrap_or_else(|error| error.into_inner());
        while state.next != index {
            state = ready.wait(state).unwrap_or_else(|error| error.into_inner());
        }
        let keep = relevant
            && (file.issue.is_some() || state.used.saturating_add(bytes) <= PREVIEW_TEXT_BYTES);
        if too_long || relevant && !keep {
            state.limited = true;
        }
        if keep {
            state.used = state.used.saturating_add(bytes);
        }
        state.next += 1;
        ready.notify_all();
        keep
    }

    fn limited(&self) -> bool {
        self.state
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .limited
    }
}

#[derive(Clone)]
pub(crate) struct ReplaceFetchPlan {
    root: PathBuf,
    pattern: Regex,
    with: String,
    regex: bool,
    budget: PreviewBudget,
}

pub(crate) enum ReplaceFetchResult {
    Candidate {
        index: usize,
        rel: RelPath,
        file: Option<PreviewFile>,
    },
    Protected {
        rel: RelPath,
        version: Option<Version>,
    },
}

struct PreviewData {
    backend: Option<Arc<dyn RemoteFiles>>,
    files: Vec<PreviewFile>,
    more: bool,
    git: GitCheck,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitCheck {
    NotNeeded,
    Clean,
    Changed(usize),
    NoRepository,
    Failed,
}

struct OpenSnapshot {
    path: PathBuf,
    text: String,
    edit_epochs: BTreeMap<PaneId, u64>,
    issue: Option<String>,
}

enum PreviewAnswer {
    Preview(Result<PreviewData, String>),
    RemoteSearch(Result<RemoteSearch, String>),
}

struct RemoteSearch {
    rows: Vec<(RelPath, usize)>,
    more: bool,
}

struct RemotePreview {
    pattern: Regex,
    with: String,
    regex: bool,
    open: BTreeMap<RelPath, OpenSnapshot>,
    open_epochs: HashMap<PathBuf, u64>,
    git: ProjectGit,
    candidates: HashMap<usize, RelPath>,
    protected: BTreeMap<RelPath, Version>,
    files: Vec<PreviewFile>,
    server_more: bool,
    budget: PreviewBudget,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReplaceTarget {
    Here,
    Host,
}

struct WritingFile {
    path: PathBuf,
    version: Version,
}

struct Applying {
    answer: Option<Receiver<Vec<WriteOutcome>>>,
    operation: Option<u64>,
    outcomes: BTreeMap<usize, FileOutcome>,
    pending: BTreeSet<usize>,
    writing: HashMap<usize, WritingFile>,
    changed: Vec<PathBuf>,
}

pub(crate) struct Replacing {
    operation: u64,
    target: ReplaceTarget,
    generation: u64,
    root: PathBuf,
    text: String,
    pane: Option<PaneId>,
    preview_answer: Option<Receiver<PreviewAnswer>>,
    remote_preview: Option<RemotePreview>,
    remote_protected: BTreeSet<RelPath>,
    preview: Option<PreviewData>,
    applying: Option<Applying>,
}

struct WriteTask {
    index: usize,
    rel: RelPath,
    data: Vec<u8>,
    version: Version,
}

struct WriteOutcome {
    index: usize,
    data: Vec<u8>,
    result: Result<Version, StoreError>,
}

#[derive(Debug)]
enum FileOutcome {
    Saved(String),
    Edited(String),
    Unconfirmed(String),
    Skipped(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReplaceSpec {
    regex: bool,
    text: String,
    with: String,
}

fn parse_spec(args: &[String]) -> Result<Option<ReplaceSpec>, String> {
    if args.is_empty() {
        return Ok(None);
    }
    let (regex, words) = match args.split_first() {
        Some((flag, rest)) if flag == "--regex" => (true, rest),
        _ => (false, args),
    };
    // The last marker is the separator, so the search text itself can contain `--with`.
    let Some(at) = words.iter().rposition(|word| word == "--with") else {
        return Err(t!(
            "usage: project replace [--regex] <text> --with <new text>"
        ));
    };
    let text = words[..at].join(" ");
    if text.is_empty() {
        return Err(t!(
            "usage: project replace [--regex] <text> --with <new text>"
        ));
    }
    Ok(Some(ReplaceSpec {
        regex,
        text,
        with: words[at + 1..].join(" "),
    }))
}

/// The server's rows as relative paths and zero-based line numbers. Their shown text is ignored.
fn search_rows(answer: &str) -> (Vec<(RelPath, usize)>, bool) {
    let mut rows = Vec::new();
    let mut more = false;
    for row in answer.lines() {
        let place = row.match_indices(':').find_map(|(at, _)| {
            let (number, _) = row[at + 1..].split_once(": ")?;
            let line = number.parse::<usize>().ok()?.checked_sub(1)?;
            Some((&row[..at], line))
        });
        let Some((path, line)) = place else {
            more |= row.starts_with('…');
            continue;
        };
        if let Ok(path) = RelPath::parse(path) {
            rows.push((path, line));
        }
    }
    (rows, more)
}

fn closed_candidates(
    rows: Vec<(RelPath, usize)>,
    server_more: bool,
    open: &BTreeMap<RelPath, OpenSnapshot>,
) -> Vec<(RelPath, Option<BTreeSet<usize>>)> {
    let open_rels: HashSet<RelPath> = open.keys().cloned().collect();
    let mut listed: BTreeMap<RelPath, BTreeSet<usize>> = BTreeMap::new();
    for (rel, line) in rows {
        if !open_rels.contains(&rel) {
            listed.entry(rel).or_default().insert(line);
        }
    }
    listed
        .into_iter()
        .map(|(rel, lines)| (rel, server_more.then_some(lines)))
        .collect()
}

/// Content ranges of lines, excluding `\n` and the `\r` of CRLF. Like `str::lines`, a final
/// newline does not make another empty line.
fn line_ranges(text: &str) -> impl Iterator<Item = (usize, std::ops::Range<usize>)> + '_ {
    let mut start = 0;
    text.split_inclusive('\n')
        .enumerate()
        .map(move |(line, whole)| {
            let content = whole
                .strip_suffix('\n')
                .map_or(whole, |text| text.strip_suffix('\r').unwrap_or(text));
            let range = start..start + content.len();
            start += whole.len();
            (line, range)
        })
}

/// `old` with its matches replaced; None when that could take more than `room` bytes. Checked
/// before each piece is added: a long line with many matches can grow past all memory.
fn replaced(pattern: &Regex, old: &str, with: &str, regex: bool, room: usize) -> Option<String> {
    let groups = if regex { with.matches('$').count() } else { 0 };
    let mut new = String::new();
    let mut last = 0;
    for found in pattern.captures_iter(old) {
        let all = found.get(0).expect("the whole match");
        // A group is never longer than the whole match.
        let most = with.len().saturating_add(groups.saturating_mul(all.len()));
        let kept = &old[last..all.start()];
        if new.len().saturating_add(kept.len()).saturating_add(most) > room {
            return None;
        }
        new.push_str(kept);
        if regex {
            found.expand(with, &mut new);
        } else {
            new.push_str(with);
        }
        last = all.end();
    }
    let rest = &old[last..];
    if new.len().saturating_add(rest.len()) > room {
        return None;
    }
    new.push_str(rest);
    Some(new)
}

/// The lines of `text` that change; None when they do not fit in `room` bytes. No more than one
/// past `MAX`, which is enough to say that there are more: a file can have millions.
fn changes_in(
    text: &str,
    pattern: &Regex,
    with: &str,
    regex: bool,
    allowed: Option<&BTreeSet<usize>>,
    mut room: usize,
) -> Option<Vec<LineChange>> {
    let mut changes = Vec::new();
    for (line, range) in line_ranges(text) {
        let old = &text[range.clone()];
        if allowed.is_some_and(|allowed| !allowed.contains(&line)) || !pattern.is_match(old) {
            continue;
        }
        let new = replaced(pattern, old, with, regex, room)?;
        if new == old {
            continue;
        }
        room = room.checked_sub(old.len() + new.len())?;
        let col = old
            .chars()
            .zip(new.chars())
            .take_while(|(old, new)| old == new)
            .count() as u32;
        changes.push(LineChange {
            line: line as u32,
            col,
            old: old.to_string(),
            new,
            start: range.start,
            end: range.end,
        });
        if changes.len() > MAX {
            break;
        }
    }
    Some(changes)
}

fn changed_text(file: &PreviewFile, selected: &BTreeSet<usize>) -> String {
    let mut text = file.original.clone();
    for index in selected.iter().rev() {
        if let Some(line) = file.lines.get(*index) {
            text.replace_range(line.start..line.end, &line.new);
        }
    }
    text
}

fn text_edits(file: &PreviewFile, selected: &BTreeSet<usize>) -> Vec<TextEditC> {
    let lines: Vec<&LineChange> = selected
        .iter()
        .filter_map(|index| file.lines.get(*index))
        .collect();
    let ranges: Vec<_> = lines.iter().map(|line| line.start..line.end).collect();
    let ranges = robotou_editor::buffer::lsp_ranges_for_bytes(&file.original, &ranges);
    lines
        .into_iter()
        .zip(ranges)
        .map(|(line, range)| TextEditC {
            range,
            text: line.new.clone(),
        })
        .collect()
}

fn rel_of(root: &Path, path: &Path) -> Option<RelPath> {
    RelPath::from_local(root, path).ok().or_else(|| {
        let root = root.canonicalize().ok()?;
        let path = path.canonicalize().ok()?;
        RelPath::from_local(&root, &path).ok()
    })
}

fn file_identity(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn same_host_file_issue(path: &RelPath) -> String {
    t!(
        "it may be the same host file as {path}, which is open or has local changes",
        path = path.as_str()
    )
}

fn issue_file(rel: RelPath, path: PathBuf, issue: String) -> PreviewFile {
    PreviewFile {
        rel,
        path,
        source: PreviewSource::Closed,
        version: None,
        open_epoch: 0,
        edit_epochs: BTreeMap::new(),
        original: String::new(),
        lines: Vec::new(),
        issue: Some(issue),
    }
}

fn preview_text_bytes(file: &PreviewFile) -> usize {
    file.lines
        .iter()
        .fold(file.original.capacity(), |bytes, line| {
            bytes
                .saturating_add(line.old.capacity())
                .saturating_add(line.new.capacity())
        })
}

fn preview_fetched_file(
    order: usize,
    rel: RelPath,
    allowed: Option<BTreeSet<usize>>,
    result: std::io::Result<robotou_remote::Fetched>,
    plan: &ReplaceFetchPlan,
) -> Option<PreviewFile> {
    let path = rel.to_local(&plan.root);
    let mut too_long = false;
    let file = match result {
        Ok(fetched) => match String::from_utf8(fetched.data) {
            Ok(text) => PreviewFile {
                rel,
                path,
                source: PreviewSource::Closed,
                version: Some(fetched.version),
                open_epoch: 0,
                edit_epochs: BTreeMap::new(),
                lines: changes_in(
                    &text,
                    &plan.pattern,
                    &plan.with,
                    plan.regex,
                    allowed.as_ref(),
                    PREVIEW_TEXT_BYTES,
                )
                .unwrap_or_else(|| {
                    too_long = true;
                    Vec::new()
                }),
                original: text,
                issue: None,
            },
            Err(_) => issue_file(rel, path, t!("not UTF-8 text")),
        },
        Err(error) => issue_file(rel, path, error.to_string()),
    };
    plan.budget.keep(order, &file, too_long).then_some(file)
}

pub(crate) fn process_remote_replace_fetch(
    task: ReplaceFetchTask,
    result: std::io::Result<robotou_remote::Fetched>,
    plan: &ReplaceFetchPlan,
) -> ReplaceFetchResult {
    match task.purpose {
        ReplaceFetchPurpose::Candidate { allowed, order } => ReplaceFetchResult::Candidate {
            index: task.index,
            rel: task.rel.clone(),
            file: preview_fetched_file(order, task.rel, allowed, result, plan),
        },
        ReplaceFetchPurpose::Protected => ReplaceFetchResult::Protected {
            rel: task.rel,
            version: result.ok().map(|fetched| fetched.version),
        },
    }
}

fn limit_preview_text(files: &mut Vec<PreviewFile>) -> bool {
    let mut used = 0usize;
    let mut limited = false;
    files.retain(|file| {
        if file.lines.is_empty() && file.issue.is_none() {
            return false;
        }
        let bytes = preview_text_bytes(file);
        if file.issue.is_some() || used.saturating_add(bytes) <= PREVIEW_TEXT_BYTES {
            used = used.saturating_add(bytes);
            true
        } else {
            limited = true;
            false
        }
    });
    limited
}

fn deduplicate_preview_files(mut files: Vec<PreviewFile>) -> Vec<PreviewFile> {
    files.sort_by(|a, b| a.rel.cmp(&b.rel));
    let open: HashSet<PathBuf> = files
        .iter()
        .filter(|file| file.source == PreviewSource::Open)
        .map(|file| file_identity(&file.path))
        .collect();
    let mut kept = Vec::<PreviewFile>::new();
    let mut kept_open: HashMap<PathBuf, usize> = HashMap::new();
    for file in files {
        let identity = file_identity(&file.path);
        match file.source {
            PreviewSource::Open => {
                if let Some(index) = kept_open.get(&identity).copied() {
                    kept[index].edit_epochs.extend(file.edit_epochs);
                } else {
                    kept_open.insert(identity, kept.len());
                    kept.push(file);
                }
            }
            PreviewSource::Closed if !open.contains(&identity) => kept.push(file),
            PreviewSource::Closed => {}
        }
    }
    kept
}

fn fetch_files(
    backend: Arc<dyn RemoteFiles>,
    root: &Path,
    candidates: Vec<(RelPath, Option<BTreeSet<usize>>)>,
    pattern: &Regex,
    with: &str,
    regex: bool,
) -> (Vec<PreviewFile>, bool) {
    if candidates.is_empty() {
        return (Vec::new(), false);
    }
    let candidates: Vec<_> = candidates.into_iter().enumerate().collect();
    let queue = Arc::new(Mutex::new(VecDeque::from(candidates)));
    let budget = PreviewBudget::new();
    let plan = ReplaceFetchPlan {
        root: root.to_path_buf(),
        pattern: pattern.clone(),
        with: with.to_string(),
        regex,
        budget: budget.clone(),
    };
    let (tx, rx) = channel();
    std::thread::scope(|scope| {
        for _ in 0..WORKERS.min(queue.lock().unwrap().len()) {
            let queue = Arc::clone(&queue);
            let tx = tx.clone();
            let backend = Arc::clone(&backend);
            let plan = plan.clone();
            scope.spawn(move || loop {
                let Some((index, (rel, allowed))) = queue.lock().unwrap().pop_front() else {
                    break;
                };
                let result = backend.fetch(&rel, robotou_core::text_search::SEARCH_FILE_BYTES);
                if let Some(file) = preview_fetched_file(index, rel, allowed, result, &plan) {
                    let _ = tx.send(file);
                }
            });
        }
    });
    drop(tx);
    (rx.into_iter().collect(), budget.limited())
}

fn git_change_matches(root: &Path, change: &robotou_git::Change, file: &Path) -> bool {
    std::iter::once(&change.path)
        .chain(change.orig_path.iter())
        .any(|path| robotou_core::same_file(&root.join(path), file))
}

fn check_git(git: ProjectGit, closed: &[RelPath]) -> GitCheck {
    if closed.is_empty() {
        return GitCheck::NotNeeded;
    }
    let Some(repo) = git.open() else {
        return GitCheck::NoRepository;
    };
    let Ok(changes) = repo.status() else {
        return GitCheck::Failed;
    };
    let changed = closed
        .iter()
        .filter(|rel| {
            let file = git.file(rel);
            changes
                .iter()
                .any(|change| git_change_matches(&repo.root, change, &file))
        })
        .count();
    if changed == 0 {
        GitCheck::Clean
    } else {
        GitCheck::Changed(changed)
    }
}

#[allow(clippy::too_many_arguments)]
fn complete_preview(
    backend: Option<Arc<dyn RemoteFiles>>,
    git: ProjectGit,
    mut files: Vec<PreviewFile>,
    pattern: Regex,
    with: String,
    regex: bool,
    open: BTreeMap<RelPath, OpenSnapshot>,
    open_epochs: HashMap<PathBuf, u64>,
    server_more: bool,
    mut bytes_more: bool,
) -> PreviewData {
    let mut room = PREVIEW_TEXT_BYTES;
    for (rel, snapshot) in open {
        let Some(lines) = changes_in(&snapshot.text, &pattern, &with, regex, None, room) else {
            bytes_more = true;
            continue;
        };
        if lines.is_empty() {
            continue;
        }
        if let Some(issue) = snapshot.issue {
            files.push(PreviewFile {
                path: snapshot.path,
                source: PreviewSource::Open,
                version: None,
                open_epoch: 0,
                edit_epochs: snapshot.edit_epochs,
                lines: Vec::new(),
                original: String::new(),
                issue: Some(issue),
                rel,
            });
            continue;
        }
        let used: usize = lines
            .iter()
            .map(|line| line.old.len() + line.new.len())
            .sum();
        room = room.saturating_sub(used);
        files.push(PreviewFile {
            path: snapshot.path,
            source: PreviewSource::Open,
            version: None,
            open_epoch: 0,
            edit_epochs: snapshot.edit_epochs,
            lines,
            original: snapshot.text,
            issue: None,
            rel,
        });
    }
    files = deduplicate_preview_files(files);
    bytes_more |= limit_preview_text(&mut files);
    for file in &mut files {
        file.open_epoch = open_epochs
            .get(Path::new(file.rel.as_str()))
            .copied()
            .unwrap_or(0);
    }

    let total: usize = files.iter().map(|file| file.lines.len()).sum();
    let mut left = MAX;
    for file in &mut files {
        if file.lines.len() > left {
            file.lines.truncate(left);
        }
        left = left.saturating_sub(file.lines.len());
    }
    let more = server_more || total > MAX || bytes_more;
    let closed: Vec<RelPath> = files
        .iter()
        .filter(|file| file.source == PreviewSource::Closed && !file.lines.is_empty())
        .map(|file| file.rel.clone())
        .collect();
    let git = check_git(git, &closed);
    PreviewData {
        backend,
        files,
        more,
        git,
    }
}

#[allow(clippy::too_many_arguments)]
fn preview(
    backend: Arc<dyn RemoteFiles>,
    git: ProjectGit,
    root: PathBuf,
    pattern: Regex,
    with: String,
    regex: bool,
    open: BTreeMap<RelPath, OpenSnapshot>,
    open_epochs: HashMap<PathBuf, u64>,
    no_server: String,
) -> Result<PreviewData, String> {
    let answer = backend
        .search(&RelPath::root(), pattern.as_str(), MAX)
        .ok_or(no_server)?
        .map_err(|error| error.to_string())?;
    let (rows, server_more) = search_rows(&answer);
    let candidates = closed_candidates(rows, server_more, &open);
    let (files, bytes_more) = fetch_files(
        Arc::clone(&backend),
        &root,
        candidates,
        &pattern,
        &with,
        regex,
    );
    Ok(complete_preview(
        Some(backend),
        git,
        files,
        pattern,
        with,
        regex,
        open,
        open_epochs,
        server_more,
        bytes_more,
    ))
}

fn write_files(backend: Arc<dyn RemoteFiles>, tasks: Vec<WriteTask>) -> Vec<WriteOutcome> {
    if tasks.is_empty() {
        return Vec::new();
    }
    let queue = Arc::new(Mutex::new(VecDeque::from(tasks)));
    let (tx, rx) = channel();
    std::thread::scope(|scope| {
        for _ in 0..WORKERS.min(queue.lock().unwrap().len()) {
            let queue = Arc::clone(&queue);
            let tx = tx.clone();
            let backend = Arc::clone(&backend);
            scope.spawn(move || loop {
                let Some(task) = queue.lock().unwrap().pop_front() else {
                    break;
                };
                let result = backend.store(&task.rel, &task.data, Base::Version(task.version));
                let _ = tx.send(WriteOutcome {
                    index: task.index,
                    data: task.data,
                    result,
                });
            });
        }
    });
    drop(tx);
    let mut outcomes: Vec<WriteOutcome> = rx.into_iter().collect();
    outcomes.sort_by_key(|outcome| outcome.index);
    outcomes
}

/// A server may have completed a write before its answer was lost.
fn store_answer_missing(error: &std::io::Error) -> bool {
    connection_lost(error.kind())
}

impl App {
    /// Notes files opened or closed, while there is a preview they matter to: this runs on every
    /// tick, and looking up files outside the project can be slow.
    pub(crate) fn refresh_replace_open_epochs(&mut self) {
        if self.replacing.is_some() {
            self.note_open_files();
        }
    }

    fn note_open_files(&mut self) {
        let root = self.files_root();
        let current: HashSet<PathBuf> = self
            .panes
            .values()
            .flat_map(|pane| pane.open_file_paths())
            .filter_map(|path| rel_of(&root, &path))
            .map(|rel| PathBuf::from(rel.as_str()))
            .collect();
        let changed: Vec<PathBuf> = current
            .symmetric_difference(&self.replace_known_open)
            .cloned()
            .collect();
        for path in changed {
            let epoch = self.replace_open_epochs.entry(path).or_default();
            *epoch = epoch.wrapping_add(1);
        }
        self.replace_known_open = current;
    }

    fn replace_open_epoch(&self, rel: &RelPath) -> u64 {
        self.replace_open_epochs
            .get(Path::new(rel.as_str()))
            .copied()
            .unwrap_or(0)
    }

    /// `project replace [--regex] <text> --with <new text>`; without arguments, its command line.
    pub(crate) fn replace_in_files(&mut self, args: &[String]) {
        if self.replace_is_applying() {
            self.notify(t!("replacements are still being applied"));
            return;
        }
        let spec = match parse_spec(args) {
            Ok(Some(spec)) => spec,
            Ok(None) => return self.prefill_cmdline(&["project replace ".to_string()]),
            Err(message) => return self.notify(message),
        };
        let source = crate::find_files::pattern_source(&spec.text, spec.regex);
        let pattern = match Regex::new(&source) {
            Ok(pattern) => pattern,
            Err(error) => {
                let error = error.to_string();
                let why = error.lines().last().unwrap_or_default().to_string();
                return self.notify(t!("not a regular expression: {why}", why));
            }
        };
        let Some(project_files) = self.project_files() else {
            return self.notify(self.no_server().to_string());
        };
        self.note_open_files();
        let open_epochs = self.replace_open_epochs.clone();
        let root = self.files_root();
        let mut open: BTreeMap<RelPath, OpenSnapshot> = BTreeMap::new();
        for (pane_id, pane) in &self.panes {
            for path in pane.open_file_paths() {
                let Some(rel) = rel_of(&root, &path) else {
                    continue;
                };
                let Some(text) = pane.open_file_text(&path) else {
                    continue;
                };
                let Some(edit_epoch) = pane.open_file_edit_epoch(&path) else {
                    continue;
                };
                open.entry(rel)
                    .and_modify(|snapshot| {
                        snapshot.edit_epochs.insert(*pane_id, edit_epoch);
                    })
                    .or_insert_with(|| OpenSnapshot {
                        path,
                        text,
                        edit_epochs: BTreeMap::from([(*pane_id, edit_epoch)]),
                        issue: None,
                    });
            }
        }
        let operation = next_operation();
        let git = self.project_git();
        let no_server = self.no_server().to_string();
        let with = spec.with.clone();
        let regex = spec.regex;
        let (tx, answer) = channel();
        let (target, remote_preview) = match project_files {
            crate::project::ProjectFiles::Here(backend) => {
                let root_for_job = root.clone();
                std::thread::spawn(move || {
                    let result = preview(
                        backend,
                        git,
                        root_for_job,
                        pattern,
                        with,
                        regex,
                        open,
                        open_epochs,
                        no_server,
                    );
                    let _ = tx.send(PreviewAnswer::Preview(result));
                });
                (ReplaceTarget::Here, None)
            }
            crate::project::ProjectFiles::Remote(files) => {
                let search_pattern = pattern.as_str().to_string();
                std::thread::spawn(move || {
                    let result = files
                        .search(&RelPath::root(), &search_pattern, MAX)
                        .ok_or(no_server)
                        .and_then(|answer| answer.map_err(|error| error.to_string()))
                        .map(|answer| {
                            let (rows, more) = search_rows(&answer);
                            RemoteSearch { rows, more }
                        });
                    let _ = tx.send(PreviewAnswer::RemoteSearch(result));
                });
                (
                    ReplaceTarget::Host,
                    Some(RemotePreview {
                        pattern,
                        with,
                        regex,
                        open,
                        open_epochs,
                        git,
                        candidates: HashMap::new(),
                        protected: BTreeMap::new(),
                        files: Vec::new(),
                        server_more: false,
                        budget: PreviewBudget::new(),
                    }),
                )
            }
        };

        let pane = self
            .panes
            .iter()
            .find_map(|(id, pane)| (pane.kind() == PaneKind::Replace).then_some(*id));
        if let Some(id) = pane {
            self.panes.insert(id, Box::new(ReplacePane::expired()));
        }
        self.replacing = Some(Replacing {
            operation,
            target,
            generation: self.workspace_generation,
            root,
            text: spec.text.clone(),
            pane,
            preview_answer: Some(answer),
            remote_preview,
            remote_protected: BTreeSet::new(),
            preview: None,
            applying: None,
        });
        self.notify(t!("preparing replacements for {text}…", text = spec.text));
    }

    /// Takes preview and apply answers from their workers. True when the screen changed.
    pub(crate) fn poll_replacing(&mut self) -> bool {
        let Some(mut replacing) = self.replacing.take() else {
            return false;
        };
        let mut changed = false;
        let pane_gone = replacing
            .pane
            .is_some_and(|pane| !self.panes.contains_key(&pane));
        if pane_gone && replacing.applying.is_none() {
            return false;
        }

        if let Some(answer) = &replacing.preview_answer {
            let result = match answer.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Disconnected) => Some(PreviewAnswer::Preview(Err(t!(
                    "the replace preview stopped unexpectedly"
                )))),
                Err(TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                replacing.preview_answer = None;
                changed = true;
                if replacing.generation != self.workspace_generation
                    || replacing.root != self.files_root()
                {
                    self.notify(t!("replace preview expired: the workspace changed"));
                } else {
                    match result {
                        PreviewAnswer::Preview(Ok(preview)) => {
                            self.show_replace_preview(&mut replacing, preview)
                        }
                        PreviewAnswer::RemoteSearch(Ok(search)) => {
                            self.start_remote_replace_preview(&mut replacing, search)
                        }
                        PreviewAnswer::Preview(Err(why))
                        | PreviewAnswer::RemoteSearch(Err(why)) => {
                            self.notify(t!("replacement preview failed: {why}", why))
                        }
                    }
                }
            }
        }

        if let Some(answer) = replacing
            .applying
            .as_ref()
            .and_then(|applying| applying.answer.as_ref())
        {
            let answer = match answer.try_recv() {
                Ok(answer) => Some(answer),
                Err(TryRecvError::Disconnected) => Some(Vec::new()),
                Err(TryRecvError::Empty) => None,
            };
            if let Some(answer) = answer {
                changed = true;
                self.finish_replace_apply(&mut replacing, answer, false);
            }
        }

        let pane_gone = replacing
            .pane
            .is_some_and(|pane| !self.panes.contains_key(&pane));
        if pane_gone && replacing.applying.is_none() {
            return changed;
        }
        self.replacing = Some(replacing);
        changed
    }

    fn remote_replace_same_protected(
        &self,
        file: &PreviewFile,
        protected: &BTreeSet<RelPath>,
    ) -> Option<RelPath> {
        let version = file.version?;
        let workspace = self.remote.workspace.as_ref()?;
        protected
            .iter()
            .find(|rel| {
                file.rel != **rel
                    && workspace
                        .copies
                        .entries
                        .get(rel.as_str())
                        .is_some_and(|entry| entry.base == version)
            })
            .cloned()
    }

    fn remote_replace_saving_protected(
        &self,
        file: &PreviewFile,
        protected: &BTreeSet<RelPath>,
    ) -> Option<RelPath> {
        file.version?;
        let workspace = self.remote.workspace.as_ref()?;
        protected
            .iter()
            .find(|rel| {
                file.rel != **rel
                    && workspace
                        .file_ops
                        .uploading(&rel.to_local(workspace.copies.root()))
            })
            .cloned()
    }

    fn start_remote_replace_preview(&mut self, replacing: &mut Replacing, search: RemoteSearch) {
        self.sync_remote_copy_operations();
        let Some(remote) = replacing.remote_preview.as_mut() else {
            return;
        };
        remote.server_more = search.more;
        for snapshot in remote.open.values_mut() {
            snapshot.issue = self.remote_replace_issue(&snapshot.path, true);
        }
        let mut protected = self.remote_replace_protected_paths();
        protected.extend(remote.open.keys().cloned());
        replacing.remote_protected = protected.clone();
        let candidates = closed_candidates(search.rows, search.more, &remote.open);
        let mut tasks = Vec::new();
        for (rel, allowed) in candidates {
            let path = rel.to_local(&replacing.root);
            if let Some(issue) = self.remote_replace_issue(&path, true) {
                remote.files.push(issue_file(rel, path, issue));
                continue;
            }
            let index = tasks.len();
            tasks.push(ReplaceFetchTask {
                index,
                rel: rel.clone(),
                purpose: ReplaceFetchPurpose::Candidate { allowed, order: 0 },
            });
            remote.candidates.insert(index, rel);
        }
        for rel in protected {
            let index = tasks.len();
            tasks.push(ReplaceFetchTask {
                index,
                rel,
                purpose: ReplaceFetchPurpose::Protected,
            });
        }
        let plan = ReplaceFetchPlan {
            root: replacing.root.clone(),
            pattern: remote.pattern.clone(),
            with: remote.with.clone(),
            regex: remote.regex,
            budget: remote.budget.clone(),
        };
        let started = self
            .remote
            .workspace
            .as_mut()
            .map(|ws| {
                ws.file_ops.start_replace_fetches(
                    replacing.operation,
                    tasks,
                    plan,
                    robotou_core::text_search::SEARCH_FILE_BYTES,
                    WORKERS,
                )
            })
            .unwrap_or(crate::remote_file_ops::ReplaceStart {
                busy: Vec::new(),
                started: false,
            });
        for (index, _) in started.busy {
            if let Some(rel) = remote.candidates.remove(&index) {
                let path = rel.to_local(&replacing.root);
                remote.files.push(issue_file(
                    rel,
                    path,
                    t!("another host file operation is using this file"),
                ));
            }
        }
        if !started.started {
            self.finish_remote_replace_preview(replacing);
        }
    }

    pub(crate) fn remote_replace_fetch_result(
        &mut self,
        operation: u64,
        result: ReplaceFetchResult,
    ) {
        let Some(mut replacing) = self.replacing.take() else {
            return;
        };
        if replacing.operation != operation {
            self.replacing = Some(replacing);
            return;
        }
        let Some(remote) = replacing.remote_preview.as_mut() else {
            self.replacing = Some(replacing);
            return;
        };
        match result {
            ReplaceFetchResult::Candidate { index, rel, file } => {
                if remote.candidates.remove(&index).as_ref() == Some(&rel) {
                    if let Some(file) = file {
                        remote.files.push(file);
                    }
                }
            }
            ReplaceFetchResult::Protected { rel, version } => {
                if let Some(version) = version {
                    remote.protected.insert(rel, version);
                }
            }
        }
        self.replacing = Some(replacing);
    }

    pub(crate) fn remote_replace_fetch_done(&mut self, operation: u64) {
        let Some(mut replacing) = self.replacing.take() else {
            return;
        };
        if replacing.operation == operation {
            self.finish_remote_replace_preview(&mut replacing);
        }
        self.replacing = Some(replacing);
    }

    fn finish_remote_replace_preview(&mut self, replacing: &mut Replacing) {
        let Some(mut remote) = replacing.remote_preview.take() else {
            return;
        };
        for rel in std::mem::take(&mut remote.candidates).into_values() {
            let path = rel.to_local(&replacing.root);
            remote.files.push(issue_file(
                rel,
                path,
                t!("the replace preview stopped unexpectedly"),
            ));
        }
        for file in &mut remote.files {
            if file.issue.is_some() {
                continue;
            }
            if let Some(issue) = self.remote_replace_issue(&file.path, false) {
                file.version = None;
                file.original.clear();
                file.lines.clear();
                file.issue = Some(issue);
                continue;
            }
            let same = file
                .version
                .and_then(|version| {
                    remote
                        .protected
                        .iter()
                        .find(|(rel, protected)| file.rel != **rel && version == **protected)
                        .map(|(rel, _)| rel.clone())
                })
                .or_else(|| self.remote_replace_same_protected(file, &replacing.remote_protected));
            if let Some(path) = same {
                file.version = None;
                file.original.clear();
                file.lines.clear();
                file.issue = Some(same_host_file_issue(&path));
            }
        }
        for snapshot in remote.open.values_mut() {
            if snapshot.issue.is_none() {
                snapshot.issue = self.remote_replace_issue(&snapshot.path, false);
            }
        }
        let bytes_more = remote.budget.limited();
        let (tx, answer) = channel();
        std::thread::spawn(move || {
            let preview = complete_preview(
                None,
                remote.git,
                remote.files,
                remote.pattern,
                remote.with,
                remote.regex,
                remote.open,
                remote.open_epochs,
                remote.server_more,
                bytes_more,
            );
            let _ = tx.send(PreviewAnswer::Preview(Ok(preview)));
        });
        replacing.preview_answer = Some(answer);
    }

    fn show_replace_preview(&mut self, replacing: &mut Replacing, preview: PreviewData) {
        let lines: usize = preview.files.iter().map(|file| file.lines.len()).sum();
        let issues = preview
            .files
            .iter()
            .filter(|file| file.issue.is_some())
            .count();
        if lines == 0 && issues == 0 && !preview.more {
            self.notify(t!(
                "{text}: replacement would change nothing in the project",
                text = replacing.text
            ));
            return;
        }
        let mut notices = Vec::new();
        if preview.more {
            notices.push(t!(
                "Only the listed {count} lines will change; more matches were not shown.",
                count = lines
            ));
        }
        match preview.git {
            GitCheck::Changed(count) => notices.push(t!(
                "Warning: {count} closed file(s) already have uncommitted changes.",
                count
            )),
            GitCheck::NoRepository => notices.push(t!(
                "Warning: closed files will be saved directly and this project has no git repository."
            )),
            GitCheck::Failed => notices.push(t!(
                "Warning: git status could not be read for the closed files."
            )),
            GitCheck::NotNeeded | GitCheck::Clean => {}
        }
        let views = preview
            .files
            .iter()
            .map(|file| ReplaceFileView {
                path: file.path.clone(),
                name: file.rel.as_str().to_string(),
                lines: file
                    .lines
                    .iter()
                    .map(|line| ReplaceLineView::new(line.line, line.col, &line.old, &line.new))
                    .collect(),
                issue: file
                    .issue
                    .as_ref()
                    .map(|why| t!("skipped: cannot preview ({why})", why)),
            })
            .collect();
        let pane = match replacing.pane.filter(|pane| self.panes.contains_key(pane)) {
            Some(pane) => {
                self.panes
                    .insert(pane, Box::new(ReplacePane::new(views, notices)));
                self.focus_pane(pane);
                pane
            }
            None => self.open_in_stack(Box::new(ReplacePane::new(views, notices))),
        };
        replacing.pane = Some(pane);
        replacing.preview = Some(preview);
        let files = replacing.preview.as_ref().map_or(0, |preview| {
            preview
                .files
                .iter()
                .filter(|file| !file.lines.is_empty())
                .count()
        });
        self.notify(t!(
            "replacement preview: {lines} lines in {files} files",
            lines,
            files
        ));
    }

    /// Applies the selected `file:line` entries sent by the preview pane.
    pub(crate) fn apply_replace(&mut self, args: &[String]) {
        self.refresh_replace_open_epochs();
        let Some(mut replacing) = self.replacing.take() else {
            self.notify(t!("there is no replace preview to apply"));
            return;
        };
        if replacing.applying.is_some() {
            self.notify(t!("replacements are still being applied"));
            self.replacing = Some(replacing);
            return;
        }
        let Some(pane) = replacing.pane.filter(|pane| {
            self.panes
                .get(pane)
                .is_some_and(|p| p.kind() == PaneKind::Replace)
        }) else {
            self.notify(t!("there is no replace preview to apply"));
            return;
        };
        let current_target = if self.remote.workspace.is_some() {
            ReplaceTarget::Host
        } else {
            ReplaceTarget::Here
        };
        if replacing.target != current_target
            || replacing.generation != self.workspace_generation
            || replacing.root != self.files_root()
        {
            let summary = t!("replace preview expired: nothing was changed");
            self.deliver(
                pane,
                &PaneEvent::ReplaceResults {
                    summary: summary.clone(),
                    files: Vec::new(),
                },
            );
            self.notify(summary);
            return;
        }
        let Some(preview) = replacing.preview.as_ref() else {
            self.notify(t!("the replace preview is still being prepared"));
            self.replacing = Some(replacing);
            return;
        };
        let mut selected: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
        for arg in args {
            let Some((file, line)) = arg.split_once(':') else {
                continue;
            };
            let (Ok(file), Ok(line)) = (file.parse::<usize>(), line.parse::<usize>()) else {
                continue;
            };
            if preview
                .files
                .get(file)
                .and_then(|file| file.lines.get(line))
                .is_some()
            {
                selected.entry(file).or_default().insert(line);
            }
        }
        if selected.is_empty() {
            self.notify(t!("no lines are ticked"));
            self.replacing = Some(replacing);
            return;
        }

        let remote = replacing.target == ReplaceTarget::Host;
        if remote {
            self.sync_remote_copy_operations();
            // Also what was opened, saved or moved since the preview.
            let mut now = self.remote_replace_protected_paths();
            now.append(&mut replacing.remote_protected);
            replacing.remote_protected = now;
        }
        let mut outcomes = BTreeMap::new();
        let mut local_writes = Vec::new();
        let mut remote_writes = Vec::new();
        let mut edits: FileEdits = Vec::new();
        let mut edit_indices = Vec::new();
        let mut writing = HashMap::new();
        for (index, lines) in selected {
            let file = &preview.files[index];
            if self.replace_open_epoch(&file.rel) != file.open_epoch {
                outcomes.insert(
                    index,
                    FileOutcome::Skipped(t!(
                        "skipped: file was opened or closed since the preview"
                    )),
                );
                continue;
            }
            if remote {
                if let Some(why) = self.remote_replace_issue(&file.path, true) {
                    outcomes.insert(index, FileOutcome::Skipped(t!("skipped: {why}", why)));
                    continue;
                }
                let same = self
                    .remote_replace_same_protected(file, &replacing.remote_protected)
                    .or_else(|| {
                        self.remote_replace_saving_protected(file, &replacing.remote_protected)
                    });
                if let Some(path) = same {
                    let why = same_host_file_issue(&path);
                    outcomes.insert(index, FileOutcome::Skipped(t!("skipped: {why}", why)));
                    continue;
                }
            }
            if !file.edit_epochs.is_empty() {
                let current_epochs: BTreeMap<PaneId, u64> = self
                    .panes
                    .iter()
                    .filter_map(|(pane_id, pane)| {
                        pane.open_file_edit_epoch(&file.path)
                            .map(|epoch| (*pane_id, epoch))
                    })
                    .collect();
                if current_epochs != file.edit_epochs {
                    outcomes.insert(
                        index,
                        FileOutcome::Skipped(t!("skipped: edited since the preview")),
                    );
                    continue;
                }
            }
            let open: Vec<String> = self
                .panes
                .values()
                .filter_map(|pane| pane.open_file_text(&file.path))
                .collect();
            if !open.is_empty() {
                if open.iter().any(|text| text != &file.original) {
                    outcomes.insert(
                        index,
                        FileOutcome::Skipped(t!("skipped: open text changed since the preview")),
                    );
                    continue;
                }
                edits.push((file.path.clone(), text_edits(file, &lines)));
                edit_indices.push(index);
                continue;
            }
            if file.source == PreviewSource::Open {
                outcomes.insert(
                    index,
                    FileOutcome::Skipped(t!("skipped: file was closed since the preview")),
                );
                continue;
            }
            let Some(version) = file.version else {
                outcomes.insert(
                    index,
                    FileOutcome::Skipped(t!("skipped: no preview version")),
                );
                continue;
            };
            let data = changed_text(file, &lines).into_bytes();
            writing.insert(
                index,
                WritingFile {
                    path: file.path.clone(),
                    version,
                },
            );
            if remote {
                remote_writes.push(ReplaceWriteTask {
                    index,
                    rel: file.rel.clone(),
                    data,
                    version,
                });
            } else {
                local_writes.push(WriteTask {
                    index,
                    rel: file.rel.clone(),
                    data,
                    version,
                });
            }
        }
        if !edits.is_empty() {
            match self.apply_prepared_workspace_edit(&edits, None) {
                Ok(_) => {
                    for index in edit_indices {
                        outcomes.insert(index, FileOutcome::Edited(t!("edited but unsaved")));
                    }
                }
                Err(message) => {
                    let why = message;
                    let refused = t!("skipped: {why}", why);
                    for index in edit_indices {
                        outcomes.insert(index, FileOutcome::Skipped(refused.clone()));
                    }
                    for index in writing.keys().copied().collect::<Vec<_>>() {
                        outcomes.insert(index, FileOutcome::Skipped(refused.clone()));
                    }
                    local_writes.clear();
                    remote_writes.clear();
                    writing.clear();
                }
            }
        }

        let mut pending: BTreeSet<usize> = local_writes
            .iter()
            .map(|task| task.index)
            .chain(remote_writes.iter().map(|task| task.index))
            .collect();
        let (answer, operation, remote_started) = if remote {
            let started = self
                .remote
                .workspace
                .as_mut()
                .map(|ws| {
                    ws.file_ops
                        .start_replace_writes(replacing.operation, remote_writes, WORKERS)
                })
                .unwrap_or(crate::remote_file_ops::ReplaceStart {
                    busy: Vec::new(),
                    started: false,
                });
            for (index, _) in started.busy {
                pending.remove(&index);
                writing.remove(&index);
                let why = t!("another host file operation is using this file");
                outcomes.insert(index, FileOutcome::Skipped(t!("skipped: {why}", why)));
            }
            (
                None,
                started.started.then_some(replacing.operation),
                started.started,
            )
        } else {
            let backend = Arc::clone(
                preview
                    .backend
                    .as_ref()
                    .expect("a local preview keeps its backend"),
            );
            let (tx, answer) = channel();
            std::thread::spawn(move || {
                let _ = tx.send(write_files(backend, local_writes));
            });
            (Some(answer), None, true)
        };
        replacing.applying = Some(Applying {
            answer,
            operation,
            outcomes,
            pending,
            writing,
            changed: Vec::new(),
        });
        self.deliver(pane, &PaneEvent::ReplaceApplying);
        if remote && !remote_started {
            self.finish_replace_apply(&mut replacing, Vec::new(), true);
        }
        self.replacing = Some(replacing);
    }

    fn record_replace_write(
        &mut self,
        replacing: &mut Replacing,
        write: WriteOutcome,
        remote: bool,
    ) {
        let Some(applying) = replacing.applying.as_mut() else {
            return;
        };
        applying.pending.remove(&write.index);
        let Some(file) = replacing
            .preview
            .as_ref()
            .and_then(|preview| preview.files.get(write.index))
        else {
            return;
        };
        let writing = applying.writing.get(&write.index);
        let path = writing
            .map(|writing| writing.path.clone())
            .unwrap_or_else(|| file.path.clone());
        let base = writing.map_or_else(
            || file.version.unwrap_or(Version::of(&[], None)),
            |writing| writing.version,
        );
        let outcome = match write.result {
            Ok(version) => {
                if remote {
                    self.remote_replace_written(&path, &write.data, version);
                }
                applying.changed.push(path);
                FileOutcome::Saved(t!("saved"))
            }
            Err(StoreError::Conflict(_)) => {
                FileOutcome::Skipped(t!("skipped: changed since the preview"))
            }
            Err(StoreError::Failed(error)) if store_answer_missing(&error) => {
                if remote {
                    self.remote_replace_unconfirmed(&path, base, error.to_string());
                    self.remote_check_connection();
                } else {
                    applying.changed.push(path);
                }
                FileOutcome::Unconfirmed(t!("unconfirmed: {why}", why = error.to_string()))
            }
            Err(StoreError::Failed(error)) => {
                FileOutcome::Skipped(t!("skipped: {why}", why = error.to_string()))
            }
        };
        applying.outcomes.insert(write.index, outcome);
    }

    fn finish_replace_apply(
        &mut self,
        replacing: &mut Replacing,
        writes: Vec<WriteOutcome>,
        remote: bool,
    ) {
        for write in writes {
            self.record_replace_write(replacing, write, remote);
        }
        let Some(mut applying) = replacing.applying.take() else {
            return;
        };
        for index in std::mem::take(&mut applying.pending) {
            if let Some(writing) = applying.writing.get(&index) {
                if remote {
                    self.remote_replace_unconfirmed(
                        &writing.path,
                        writing.version,
                        t!("the write stopped unexpectedly"),
                    );
                } else {
                    applying.changed.push(writing.path.clone());
                }
            }
            applying.outcomes.insert(
                index,
                FileOutcome::Unconfirmed(t!("unconfirmed: the write stopped unexpectedly")),
            );
        }
        if !applying.changed.is_empty() {
            let args: Vec<String> = applying
                .changed
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect();
            self.files_changed(&args);
            let _ = self.offer_to_panes("files.refresh", &[]);
        }

        let mut saved = 0;
        let mut edited = 0;
        let mut unconfirmed = 0;
        let mut skipped = 0;
        let files: Vec<(usize, String)> = applying
            .outcomes
            .into_iter()
            .map(|(index, outcome)| {
                let text = match outcome {
                    FileOutcome::Saved(text) => {
                        saved += 1;
                        text
                    }
                    FileOutcome::Edited(text) => {
                        edited += 1;
                        text
                    }
                    FileOutcome::Unconfirmed(text) => {
                        unconfirmed += 1;
                        text
                    }
                    FileOutcome::Skipped(text) => {
                        skipped += 1;
                        text
                    }
                };
                (index, text)
            })
            .collect();
        let summary = t!(
            "replace finished: {saved} saved, {edited} edited but unsaved, {unconfirmed} unconfirmed, {skipped} skipped",
            saved,
            edited,
            unconfirmed,
            skipped
        );
        if let Some(pane) = replacing.pane.filter(|pane| self.panes.contains_key(pane)) {
            self.deliver(
                pane,
                &PaneEvent::ReplaceResults {
                    summary: summary.clone(),
                    files,
                },
            );
        }
        self.notify(summary);
    }

    pub(crate) fn remote_replace_write_result(
        &mut self,
        operation: u64,
        index: usize,
        data: Vec<u8>,
        result: Result<Version, StoreError>,
    ) {
        let Some(mut replacing) = self.replacing.take() else {
            return;
        };
        let matches = replacing.operation == operation
            && replacing
                .applying
                .as_ref()
                .is_some_and(|applying| applying.operation == Some(operation));
        if matches {
            self.record_replace_write(
                &mut replacing,
                WriteOutcome {
                    index,
                    data,
                    result,
                },
                true,
            );
        }
        self.replacing = Some(replacing);
    }

    pub(crate) fn remote_replace_write_done(&mut self, operation: u64) {
        let Some(mut replacing) = self.replacing.take() else {
            return;
        };
        let matches = replacing.operation == operation
            && replacing
                .applying
                .as_ref()
                .is_some_and(|applying| applying.operation == Some(operation));
        if matches {
            self.finish_replace_apply(&mut replacing, Vec::new(), true);
        }
        self.replacing = Some(replacing);
    }

    pub(crate) fn replace_is_applying(&self) -> bool {
        self.replacing
            .as_ref()
            .is_some_and(|replacing| replacing.applying.is_some())
    }

    pub(crate) fn replace_writes_path(&self, path: &Path) -> bool {
        self.replacing
            .as_ref()
            .and_then(|replacing| replacing.applying.as_ref())
            .is_some_and(|applying| {
                applying.writing.values().any(|writing| {
                    writing.path == path || robotou_core::same_file(&writing.path, path)
                })
            })
    }

    pub(crate) fn replace_path_moved(&mut self, from: &Path, to: &Path) {
        let Some(applying) = self
            .replacing
            .as_mut()
            .and_then(|replacing| replacing.applying.as_mut())
        else {
            return;
        };
        for writing in applying.writing.values_mut() {
            let Ok(rest) = writing.path.strip_prefix(from) else {
                continue;
            };
            writing.path = if rest.as_os_str().is_empty() {
                to.to_path_buf()
            } else {
                to.join(rest)
            };
        }
    }

    pub(crate) fn workspace_changed(&mut self) {
        self.preview_window = None;
        self.transfers.revoke_source();
        self.lsp_install_questions.clear();
        self.workspace_generation = self.workspace_generation.wrapping_add(1);
        self.replace_open_epochs.clear();
        self.replace_known_open.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::sync::mpsc::{sync_channel, SyncSender};
    use std::time::{Duration, Instant};

    fn changes(text: &str, pattern: &str, with: &str, regex: bool) -> (Vec<LineChange>, String) {
        let pattern = Regex::new(pattern).unwrap();
        let changes = changes_in(text, &pattern, with, regex, None, PREVIEW_TEXT_BYTES).unwrap();
        let file = PreviewFile {
            rel: RelPath::parse("a.txt").unwrap(),
            path: "a.txt".into(),
            source: PreviewSource::Closed,
            version: None,
            open_epoch: 0,
            edit_epochs: BTreeMap::new(),
            original: text.into(),
            lines: changes.clone(),
            issue: None,
        };
        let selected = (0..changes.len()).collect();
        let new = changed_text(&file, &selected);
        (changes, new)
    }

    #[test]
    fn replacement_keeps_crlf_mixed_endings_and_a_missing_last_newline() {
        let (lines, new) = changes("a\r\na\nb\r\na", "a", "x", false);
        assert_eq!(lines.len(), 3);
        assert_eq!(new, "x\r\nx\nb\r\nx");
        assert_eq!(
            lines.iter().map(|line| line.line).collect::<Vec<_>>(),
            [0, 1, 3]
        );
    }

    #[test]
    fn replacement_keeps_a_bom_and_replaces_several_matches_on_one_line() {
        let (_, new) = changes("\u{feff}a a\n", "a", "b", false);
        assert_eq!(new, "\u{feff}b b\n");
    }

    #[test]
    fn regex_groups_expand_and_literal_dollars_stay_literal() {
        let (_, grouped) = changes("x=12 y=3", r"(?P<n>\d+)", "[${n}]", true);
        assert_eq!(grouped, "x=[12] y=[3]");
        let (_, literal) = changes("a a", "a", "$1", false);
        assert_eq!(literal, "$1 $1");
    }

    #[test]
    fn empty_matches_and_an_empty_replacement_are_safe() {
        let (_, inserted) = changes("éx\n", "", "·", true);
        assert_eq!(inserted, "·é·x·\n");
        let (_, deleted) = changes("banana", "a", "", false);
        assert_eq!(deleted, "bnn");
    }

    #[test]
    fn a_file_with_millions_of_matching_lines_is_not_listed_whole() {
        let text = "a\r\n".repeat(4 * 1024 * 1024);
        let pattern = Regex::new("a").unwrap();
        let changes = changes_in(&text, &pattern, "b", false, None, PREVIEW_TEXT_BYTES).unwrap();
        assert_eq!(changes.len(), MAX + 1);
        assert_eq!(
            (changes[MAX].start, changes[MAX].end),
            (MAX * 3, MAX * 3 + 1)
        );
        assert!(replaced(&Regex::new("^").unwrap(), &"a".repeat(64), "!", true, 32).is_none());
    }

    #[test]
    fn a_line_that_would_grow_past_the_room_is_not_built() {
        let line = "a".repeat(1024 * 1024);
        let long = "replacement".repeat(100);
        let groups = "$0".repeat(1000);
        for (pattern, with, regex) in [
            ("a", long.as_str(), false),
            ("x*", long.as_str(), true),
            ("a+", groups.as_str(), true),
        ] {
            let pattern = Regex::new(pattern).unwrap();
            let room = PREVIEW_TEXT_BYTES;
            assert!(replaced(&pattern, &line, with, regex, room).is_none());
            assert!(changes_in(&line, &pattern, with, regex, None, room).is_none());
        }
        // The same as the regex crate makes when there is room.
        for (pattern, with) in [("(b)(c)?", "<$2${1}$$>"), ("x*", "-"), ("$", "!")] {
            let pattern = Regex::new(pattern).unwrap();
            for old in ["", "abcab", "é b xx"] {
                let new = replaced(&pattern, old, with, true, 1000).unwrap();
                assert_eq!(new, pattern.replace_all(old, with));
            }
        }
    }

    #[test]
    fn a_file_whose_lines_grow_too_long_is_said_to_be_left_out() {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("a.txt"), "a".repeat(1024 * 1024)).unwrap();
        let (mut app, _server) = app(project.path());
        replace(&mut app, "a", &"replacement".repeat(100));
        let preview = app.replacing.as_ref().unwrap().preview.as_ref().unwrap();
        assert!(preview.more && preview.files.is_empty());
    }

    #[test]
    fn multibyte_text_uses_character_columns() {
        let (lines, new) = changes("猫 é猫", "猫", "犬", false);
        assert_eq!(new, "犬 é犬");
        assert_eq!(lines[0].col, 0);
    }

    #[test]
    fn a_dollar_pattern_does_not_replace_the_cr_of_crlf() {
        let (_, new) = changes("a\r\n", "$", "!", true);
        assert_eq!(new, "a!\r\n");
    }

    #[test]
    fn the_last_with_separates_the_search_so_the_search_can_be_with() {
        assert_eq!(
            parse_spec(&[
                "--with".into(),
                "word".into(),
                "--with".into(),
                "new".into()
            ])
            .unwrap(),
            Some(ReplaceSpec {
                regex: false,
                text: "--with word".into(),
                with: "new".into(),
            })
        );
        assert_eq!(
            parse_spec(&["a  b".into(), "--with".into(), "".into()])
                .unwrap()
                .unwrap()
                .text,
            "a  b"
        );
    }

    #[test]
    fn server_rows_supply_paths_and_numbers_not_preview_text() {
        let (rows, more) = search_rows("src/a.rs:2: cut…\nname:with:colon:4: text\n… stopped");
        assert!(more);
        assert_eq!(
            rows,
            [
                (RelPath::parse("src/a.rs").unwrap(), 1),
                (RelPath::parse("name:with:colon").unwrap(), 3)
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn git_warning_matches_paths_through_an_alias() {
        let project = tempfile::tempdir().unwrap();
        let real = project.path().join("real");
        let alias = project.path().join("alias");
        std::fs::create_dir(&real).unwrap();
        let file = real.join("a.txt");
        std::fs::write(&file, "needle\n").unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let change = robotou_git::Change {
            path: "a.txt".into(),
            staged: None,
            unstaged: Some('M'),
            orig_path: None,
        };
        assert!(git_change_matches(&alias, &change, &file));
    }

    #[test]
    fn an_open_buffer_uses_preview_byte_ranges_with_bare_cr() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("a.txt");
        let original = "keep\runtouched\nneedle\n";
        std::fs::write(&file, original).unwrap();
        let (mut app, _server) = app(project.path());
        app.open_file(file.clone());
        replace(&mut app, "needle", "pin");
        apply(&mut app);
        let actual = app
            .panes
            .values()
            .find_map(|pane| pane.open_file_text(&file))
            .unwrap();
        assert_eq!(actual, "keep\runtouched\npin\n");
    }

    #[cfg(unix)]
    #[test]
    fn an_open_symlink_and_its_target_are_edited_once() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("a.txt");
        let alias = project.path().join("link.txt");
        std::fs::write(&file, "a\n").unwrap();
        std::os::unix::fs::symlink(&file, &alias).unwrap();
        let (mut app, _server) = app(project.path());
        app.open_file(alias);
        replace(&mut app, "a", "abc");
        assert_eq!(
            app.replacing
                .as_ref()
                .unwrap()
                .preview
                .as_ref()
                .unwrap()
                .files
                .len(),
            1
        );
        apply(&mut app);
        let actual = app
            .panes
            .values()
            .find_map(|pane| pane.open_file_text(&file))
            .unwrap();
        assert_eq!(actual, "abc\n");
    }

    #[test]
    fn preview_shows_a_regex_change_after_a_preserved_group() {
        let prefix = "x".repeat(600);
        let (lines, result) = changes(&format!("{prefix}needle"), "^(.*)needle", "${1}pin", true);
        assert_eq!(result, format!("{prefix}pin"));
        let line = &lines[0];
        let view = ReplaceLineView::new(line.line, line.col, &line.old, &line.new);
        assert!(view.old.contains("needle"), "{}", view.old);
        assert!(view.new.contains("pin"), "{}", view.new);
    }

    #[test]
    fn closing_a_pending_preview_discards_its_ready_answer() {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("a.txt"), "needle\n").unwrap();
        let (mut app, _server) = app(project.path());
        replace(&mut app, "needle", "pin");
        app.execute(
            "project.replace",
            vec!["needle".into(), "--with".into(), "pin".into()],
        )
        .unwrap();

        let replacing = app.replacing.as_mut().unwrap();
        let result = replacing
            .preview_answer
            .take()
            .unwrap()
            .recv_timeout(Duration::from_secs(20))
            .unwrap();
        let (tx, rx) = channel();
        tx.send(result).unwrap();
        replacing.preview_answer = Some(rx);

        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app
            .panes
            .values()
            .any(|pane| pane.kind() == PaneKind::Replace));
        app.poll_replacing();
        assert!(!app
            .panes
            .values()
            .any(|pane| pane.kind() == PaneKind::Replace));
    }

    enum StoreControl {
        Blocking {
            started: SyncSender<()>,
            release: Mutex<Receiver<()>>,
        },
        AnswerBlocked {
            started: SyncSender<()>,
            proceed: Mutex<Receiver<()>>,
            committed: SyncSender<()>,
            answer: Mutex<Receiver<()>>,
        },
        NoAnswer,
    }

    struct TestFiles {
        root: PathBuf,
        control: StoreControl,
    }

    struct AnswerBlock {
        started: Receiver<()>,
        proceed: SyncSender<()>,
        committed: Receiver<()>,
        answer: SyncSender<()>,
    }

    impl TestFiles {
        fn blocking(root: &Path) -> (Arc<Self>, Receiver<()>, SyncSender<()>) {
            let (started_tx, started_rx) = sync_channel(1);
            let (release_tx, release_rx) = sync_channel(1);
            let files = Arc::new(Self {
                root: root.to_path_buf(),
                control: StoreControl::Blocking {
                    started: started_tx,
                    release: Mutex::new(release_rx),
                },
            });
            (files, started_rx, release_tx)
        }

        fn answer_blocked(root: &Path) -> (Arc<Self>, AnswerBlock) {
            let (started_tx, started_rx) = sync_channel(1);
            let (proceed_tx, proceed_rx) = sync_channel(1);
            let (committed_tx, committed_rx) = sync_channel(1);
            let (answer_tx, answer_rx) = sync_channel(1);
            let files = Arc::new(Self {
                root: root.to_path_buf(),
                control: StoreControl::AnswerBlocked {
                    started: started_tx,
                    proceed: Mutex::new(proceed_rx),
                    committed: committed_tx,
                    answer: Mutex::new(answer_rx),
                },
            });
            (
                files,
                AnswerBlock {
                    started: started_rx,
                    proceed: proceed_tx,
                    committed: committed_rx,
                    answer: answer_tx,
                },
            )
        }

        fn no_answer(root: &Path) -> Arc<Self> {
            Arc::new(Self {
                root: root.to_path_buf(),
                control: StoreControl::NoAnswer,
            })
        }
    }

    impl robotou_core::workspace_fs::FileSystemBackend for TestFiles {
        fn list_dir(
            &self,
            dir: &RelPath,
        ) -> std::io::Result<Vec<robotou_core::workspace_fs::DirEntry>> {
            robotou_core::workspace_fs::LocalBackend::new(&self.root).list_dir(dir)
        }

        fn list_files(&self, cap: usize) -> std::io::Result<Vec<RelPath>> {
            robotou_core::workspace_fs::LocalBackend::new(&self.root).list_files(cap)
        }
    }

    impl RemoteFiles for TestFiles {
        fn fetch(&self, path: &RelPath, limit: u64) -> std::io::Result<robotou_remote::Fetched> {
            let data = std::fs::read(path.to_local(&self.root))?;
            if data.len() as u64 > limit {
                return Err(std::io::ErrorKind::FileTooLarge.into());
            }
            Ok(robotou_remote::Fetched {
                version: Version::of(&data, None),
                data,
            })
        }

        fn store(&self, path: &RelPath, data: &[u8], base: Base) -> Result<Version, StoreError> {
            match &self.control {
                StoreControl::Blocking { started, release } => {
                    let _ = started.send(());
                    let _ = release.lock().unwrap().recv();
                }
                StoreControl::AnswerBlocked {
                    started, proceed, ..
                } => {
                    let _ = started.send(());
                    let _ = proceed.lock().unwrap().recv();
                }
                StoreControl::NoAnswer => {}
            }
            let file = path.to_local(&self.root);
            let current = std::fs::read(&file).ok();
            let expected = match (base, current.as_deref()) {
                (Base::Any, _) | (Base::New, None) => true,
                (Base::Version(version), Some(current)) => Version::of(current, None) == version,
                _ => false,
            };
            if !expected && current.as_deref() != Some(data) {
                return Err(StoreError::Conflict("changed".into()));
            }
            std::fs::write(file, data).map_err(StoreError::Failed)?;
            match &self.control {
                StoreControl::AnswerBlocked {
                    committed, answer, ..
                } => {
                    let _ = committed.send(());
                    let _ = answer.lock().unwrap().recv();
                }
                StoreControl::NoAnswer => {
                    return Err(StoreError::Failed(std::io::Error::new(
                        std::io::ErrorKind::ConnectionAborted,
                        "no answer from the local server",
                    )));
                }
                StoreControl::Blocking { .. } => {}
            }
            Ok(Version::of(data, None))
        }

        fn check_inside(&self, _path: &RelPath, _writing: bool) -> std::io::Result<()> {
            Ok(())
        }

        fn search(
            &self,
            dir: &RelPath,
            pattern: &str,
            max: usize,
        ) -> Option<std::io::Result<String>> {
            let folder = dir.to_local(&self.root);
            Some(
                robotou_core::text_search::search(&self.root, pattern, &folder, max)
                    .map_err(std::io::Error::other),
            )
        }
    }

    fn replace_with_test_files(app: &mut App, files: Arc<TestFiles>) {
        app.refresh_replace_open_epochs();
        let root = app.files_root();
        let backend: Arc<dyn RemoteFiles> = files;
        let preview = preview(
            backend,
            ProjectGit::Here(root.clone()),
            root.clone(),
            Regex::new("(?i)needle").unwrap(),
            "pin".into(),
            false,
            BTreeMap::new(),
            app.replace_open_epochs.clone(),
            "no server".into(),
        )
        .unwrap();
        let mut replacing = Replacing {
            operation: next_operation(),
            target: ReplaceTarget::Here,
            generation: app.workspace_generation,
            root,
            text: "needle".into(),
            pane: None,
            preview_answer: None,
            remote_preview: None,
            remote_protected: BTreeSet::new(),
            preview: None,
            applying: None,
        };
        app.show_replace_preview(&mut replacing, preview);
        app.replacing = Some(replacing);
    }

    fn app(root: &Path) -> (App, tempfile::TempDir) {
        let mut app = App::new_with_root(root);
        let (run, link) = crate::agent_remote::server_for_tests();
        app.local_link = Some(link);
        (app, run)
    }

    fn wait_preview(app: &mut App) {
        let start = Instant::now();
        while app
            .replacing
            .as_ref()
            .is_some_and(|replacing| replacing.preview_answer.is_some())
        {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "no replace preview"
            );
            app.tick();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_apply(app: &mut App) {
        let start = Instant::now();
        while app.replace_is_applying() {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "replace did not finish"
            );
            app.tick();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn apply(app: &mut App) {
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        wait_apply(app);
    }

    fn replace(app: &mut App, text: &str, with: &str) {
        app.execute(
            "project.replace",
            vec![text.into(), "--with".into(), with.into()],
        )
        .unwrap();
        wait_preview(app);
    }

    fn pane_status(app: &App) -> String {
        let pane = app.replacing.as_ref().unwrap().pane.unwrap();
        app.panes[&pane].status().unwrap_or_default()
    }

    #[test]
    fn a_file_opened_while_a_closed_write_runs_reloads_to_the_written_text() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("a.txt");
        std::fs::write(&file, "needle\n").unwrap();
        let (files, started, release) = TestFiles::blocking(project.path());
        let mut app = App::new_with_root(project.path());
        replace_with_test_files(&mut app, files);

        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let (ok, _) = app.open_tool(project.path(), &serde_json::json!({"path": "a.txt"}));
        assert!(ok);
        assert_eq!(
            app.panes
                .values()
                .find_map(|pane| pane.open_file_text(&file))
                .as_deref(),
            Some("needle\n")
        );

        release.send(()).unwrap();
        wait_apply(&mut app);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "pin\n");
        assert_eq!(
            app.panes
                .values()
                .find_map(|pane| pane.open_file_text(&file))
                .as_deref(),
            Some("pin\n")
        );
        assert!(app
            .panes
            .values()
            .flat_map(|pane| pane.unsaved_texts())
            .all(|(path, _)| !robotou_core::same_file(&path, &file)));
    }

    #[test]
    fn an_open_buffer_moved_before_the_write_answer_reloads_at_its_new_path() {
        let project = tempfile::tempdir().unwrap();
        // As the agent names files: on Windows that is not how the folder is written.
        let root = project.path().canonicalize().unwrap();
        let file = root.join("a.txt");
        let moved = root.join("b.txt");
        std::fs::write(&file, "needle\n").unwrap();
        let (files, block) = TestFiles::answer_blocked(&root);
        let mut app = App::new_with_root(&root);
        replace_with_test_files(&mut app, files);

        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        block.started.recv_timeout(Duration::from_secs(5)).unwrap();
        let (ok, result) = app.open_tool(&root, &serde_json::json!({"path": "a.txt"}));
        assert!(ok, "{result}");
        block.proceed.send(()).unwrap();
        block
            .committed
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        std::fs::rename(&file, &moved).unwrap();
        app.moved(file, moved.clone());
        block.answer.send(()).unwrap();
        wait_apply(&mut app);

        assert_eq!(std::fs::read_to_string(&moved).unwrap(), "pin\n");
        assert_eq!(
            app.panes
                .values()
                .find_map(|pane| pane.open_file_text(&moved))
                .as_deref(),
            Some("pin\n")
        );
        assert!(app
            .panes
            .values()
            .flat_map(|pane| pane.unsaved_texts())
            .all(|(path, _)| !robotou_core::same_file(&path, &moved)));
    }

    #[test]
    fn a_move_answer_after_the_write_answer_reloads_the_moved_buffer() {
        let project = tempfile::tempdir().unwrap();
        // As the agent names files: on Windows that is not how the folder is written.
        let root = project.path().canonicalize().unwrap();
        let file = root.join("a.txt");
        let moved = root.join("b.txt");
        std::fs::write(&file, "needle\n").unwrap();
        let (files, block) = TestFiles::answer_blocked(&root);
        let mut app = App::new_with_root(&root);
        replace_with_test_files(&mut app, files);

        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        block.started.recv_timeout(Duration::from_secs(5)).unwrap();
        let (ok, result) = app.open_tool(&root, &serde_json::json!({"path": "a.txt"}));
        assert!(ok, "{result}");
        block.proceed.send(()).unwrap();
        block
            .committed
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        std::fs::rename(&file, &moved).unwrap();
        block.answer.send(()).unwrap();
        wait_apply(&mut app);
        app.moved(file, moved.clone());

        assert_eq!(std::fs::read_to_string(&moved).unwrap(), "pin\n");
        assert_eq!(
            app.panes
                .values()
                .find_map(|pane| pane.open_file_text(&moved))
                .as_deref(),
            Some("pin\n")
        );
        assert!(app
            .panes
            .values()
            .flat_map(|pane| pane.unsaved_texts())
            .all(|(path, _)| !robotou_core::same_file(&path, &moved)));
    }

    #[test]
    fn an_agent_edit_during_a_closed_write_wins_without_losing_its_text() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("a.txt");
        std::fs::write(&file, "needle\n").unwrap();
        let (files, started, release) = TestFiles::blocking(project.path());
        let mut app = App::new_with_root(project.path());
        replace_with_test_files(&mut app, files);

        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let (ok, result) = app.edit_tool(
            project.path(),
            &serde_json::json!({
                "path": "a.txt",
                "old_text": "needle",
                "new_text": "agent"
            }),
        );
        assert!(ok, "{result}");
        release.send(()).unwrap();
        wait_apply(&mut app);

        assert_eq!(std::fs::read_to_string(&file).unwrap(), "agent\n");
        assert_eq!(
            app.panes
                .values()
                .find_map(|pane| pane.open_file_text(&file))
                .as_deref(),
            Some("agent\n")
        );
        assert!(pane_status(&app).contains("1 skipped"));
    }

    #[test]
    fn a_local_server_write_without_an_answer_is_reported_as_unconfirmed() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("a.txt");
        std::fs::write(&file, "needle\n").unwrap();
        let files = TestFiles::no_answer(project.path());
        let mut app = App::new_with_root(project.path());
        replace_with_test_files(&mut app, files);

        apply(&mut app);
        assert_eq!(std::fs::read_to_string(file).unwrap(), "pin\n");
        assert!(pane_status(&app).contains("1 unconfirmed, 0 skipped"));
    }

    #[test]
    fn preview_then_apply_writes_closed_files() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("a.txt");
        std::fs::write(&file, "needle one\nnone\nneedle two\n").unwrap();
        let (mut app, _server) = app(project.path());
        replace(&mut app, "needle", "pin");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "needle one\nnone\nneedle two\n"
        );
        apply(&mut app);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "pin one\nnone\npin two\n"
        );
        assert!(pane_status(&app).contains("1 saved"));
    }

    #[test]
    fn an_open_unsaved_file_is_edited_and_one_undo_restores_it() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("a.txt");
        std::fs::write(&file, "plain\n").unwrap();
        let (mut app, _server) = app(project.path());
        app.open_file(file.clone());
        app.execute("editor.insert_text", vec!["needle ".into()])
            .unwrap();
        replace(&mut app, "needle", "pin");
        apply(&mut app);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "plain\n");
        assert_eq!(
            app.panes
                .values()
                .find_map(|pane| pane.open_file_text(&file))
                .as_deref(),
            Some("pin plain\n")
        );
        app.execute("editor.undo", Vec::new()).unwrap();
        assert_eq!(
            app.panes
                .values()
                .find_map(|pane| pane.open_file_text(&file))
                .as_deref(),
            Some("needle plain\n")
        );
    }

    #[test]
    fn publication_refusal_keeps_project_replace_open_buffers_and_outcomes_truthful() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("a.txt");
        std::fs::write(&file, "needle\n").unwrap();
        let (mut app, _server) = app(project.path());
        app.open_file(file.clone());
        replace(&mut app, "needle", "pin");
        let publication = app
            .local_publication_gate
            .admit(&file)
            .expect("the clean open file can be published");
        apply(&mut app);
        assert_eq!(
            app.panes
                .values()
                .find_map(|pane| pane.open_file_text(&file))
                .as_deref(),
            Some("needle\n")
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "needle\n");
        let status = pane_status(&app);
        assert!(status.contains("0 edited but unsaved"), "{status}");
        assert!(status.contains("1 skipped"), "{status}");
        drop(publication);
    }

    #[test]
    fn an_open_file_edited_then_undone_after_preview_is_still_skipped() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("a.txt");
        std::fs::write(&file, "needle\n").unwrap();
        let (mut app, _server) = app(project.path());
        app.open_file(file.clone());
        replace(&mut app, "needle", "pin");
        let editor = app
            .panes
            .iter()
            .find_map(|(id, pane)| (pane.kind() == PaneKind::Editor).then_some(*id))
            .unwrap();
        app.focus_pane(editor);
        app.execute("editor.insert_text", vec!["x".into()]).unwrap();
        app.execute("editor.undo", Vec::new()).unwrap();
        let replace = app.replacing.as_ref().unwrap().pane.unwrap();
        app.focus_pane(replace);
        apply(&mut app);
        assert_eq!(
            app.panes
                .values()
                .find_map(|pane| pane.open_file_text(&file))
                .as_deref(),
            Some("needle\n")
        );
        assert!(pane_status(&app).contains("1 skipped"));
    }

    #[test]
    fn equal_split_buffers_with_earlier_undo_history_can_be_replaced() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("a.txt");
        std::fs::write(&file, "needle\n").unwrap();
        let (mut app, _server) = app(project.path());
        app.open_file(file.clone());
        app.split_focused(robotou_core::SplitDir::Right).unwrap();
        app.execute(
            "editor.open_path",
            vec![file.to_string_lossy().into_owned()],
        )
        .unwrap();
        app.execute("editor.insert_text", vec!["x".into()]).unwrap();
        app.execute("editor.undo", Vec::new()).unwrap();

        replace(&mut app, "needle", "pin");
        apply(&mut app);

        let texts: Vec<String> = app
            .panes
            .values()
            .filter_map(|pane| pane.open_file_text(&file))
            .collect();
        assert_eq!(texts.len(), 2);
        assert!(texts.iter().all(|text| text == "pin\n"));
        assert!(pane_status(&app).contains("1 edited but unsaved"));
    }

    #[test]
    fn a_file_changed_after_preview_is_skipped_and_untouched() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("a.txt");
        std::fs::write(&file, "needle\n").unwrap();
        let (mut app, _server) = app(project.path());
        replace(&mut app, "needle", "pin");
        std::fs::write(&file, "theirs\n").unwrap();
        apply(&mut app);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "theirs\n");
        assert!(pane_status(&app).contains("1 skipped"));
    }

    #[test]
    fn a_file_opened_and_closed_after_preview_is_skipped() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("a.txt");
        std::fs::write(&file, "needle\n").unwrap();
        let (mut app, _server) = app(project.path());
        replace(&mut app, "needle", "pin");
        app.open_file(file.clone());
        app.execute("editor.close_tab", Vec::new()).unwrap();
        let replace = app.replacing.as_ref().unwrap().pane.unwrap();
        app.focus_pane(replace);
        apply(&mut app);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "needle\n");
        assert!(pane_status(&app).contains("1 skipped"));
    }

    #[test]
    fn unticked_lines_and_files_stay_as_they_were() {
        let project = tempfile::tempdir().unwrap();
        let a = project.path().join("a.txt");
        let b = project.path().join("b.txt");
        std::fs::write(&a, "needle first\nneedle second\n").unwrap();
        std::fs::write(&b, "needle other\n").unwrap();
        let (mut app, _server) = app(project.path());
        replace(&mut app, "needle", "pin");
        let key = |app: &mut App, code| {
            app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        };
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Char(' '));
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Char(' '));
        apply(&mut app);
        assert_eq!(
            std::fs::read_to_string(&a).unwrap(),
            "needle first\npin second\n"
        );
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "needle other\n");
    }

    #[test]
    fn too_many_matches_are_said_and_only_the_listed_lines_are_previewed() {
        let project = tempfile::tempdir().unwrap();
        let text = "needle\n".repeat(MAX + 1);
        std::fs::write(project.path().join("a.txt"), text).unwrap();
        let (mut app, _server) = app(project.path());
        replace(&mut app, "needle", "pin");
        let preview = app.replacing.as_ref().unwrap().preview.as_ref().unwrap();
        assert!(preview.more);
        assert_eq!(preview.files[0].lines.len(), MAX);
        assert!(pane_status(&app).contains("Only the listed 1000 lines will change"));
    }

    #[test]
    fn preview_text_is_bounded_for_many_large_matching_files() {
        let project = tempfile::tempdir().unwrap();
        let text = format!("{}needle\n", "x".repeat(1024 * 1024 - 7));
        let count = 12;
        for index in 0..count {
            std::fs::write(project.path().join(format!("{index:02}.txt")), &text).unwrap();
        }
        let (mut app, _server) = app(project.path());

        replace(&mut app, "needle", "pin");

        let preview = app.replacing.as_ref().unwrap().preview.as_ref().unwrap();
        let retained: usize = preview.files.iter().map(preview_text_bytes).sum();
        assert!(retained <= PREVIEW_TEXT_BYTES, "retained {retained} bytes");
        assert!(preview.files.len() < count);
        assert!(preview.more);
        assert!(pane_status(&app).contains("Only the listed"));
    }

    #[test]
    fn an_entirely_byte_limited_preview_says_it_was_limited() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("large.txt");
        let text = format!("{}needle\n", "x".repeat(12 * 1024 * 1024));
        std::fs::write(&file, text).unwrap();
        let (mut app, _server) = app(project.path());
        app.open_file(file);

        replace(&mut app, "needle", "pin");

        let preview = app.replacing.as_ref().unwrap().preview.as_ref().unwrap();
        assert!(preview.files.is_empty());
        assert!(preview.more);
        assert!(pane_status(&app).contains("Only the listed 0 lines will change"));
    }

    #[test]
    fn closed_uncommitted_files_are_warned_about() {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("a.txt"), "needle\n").unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(project.path())
            .status()
            .unwrap();
        assert!(status.success());
        let (mut app, _server) = app(project.path());
        replace(&mut app, "needle", "pin");
        assert!(pane_status(&app).contains("uncommitted changes"));
    }

    #[test]
    fn no_arguments_prefill_the_command_and_quotes_keep_double_spaces() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("a.txt");
        std::fs::write(&file, "two  spaces\n").unwrap();
        let (mut app, _server) = app(project.path());
        app.execute("project.replace", Vec::new()).unwrap();
        assert!(matches!(
            &app.mode,
            crate::modes::Mode::Palette(state) if state.query() == "project replace "
        ));
        app.run_cmdline(r#"project replace "two  spaces" --with """#);
        wait_preview(&mut app);
        apply(&mut app);
        assert_eq!(std::fs::read_to_string(file).unwrap(), "\n");
    }
}
