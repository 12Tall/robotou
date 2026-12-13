//! Explicit, append-only completion for an accepted Bash edit report.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use crate::history::WorkspaceHistory;
use crate::session::SuggestionIdentity;

pub(crate) const PROVIDER_DEADLINE: Duration = Duration::from_millis(300);
const MAX_COMMANDS: usize = 2_000;
const MAX_PATHS: usize = 500;
const MAX_BRANCHES: usize = 200;
const MAX_HOSTS: usize = 1_024;
const MAX_VISIBLE: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Command,
    Directory,
    File,
    Branch,
    Host,
}

impl Kind {
    pub(crate) fn tag(self) -> &'static str {
        match self {
            Self::Command => "cmd",
            Self::Directory => "dir",
            Self::File => "file",
            Self::Branch => "branch",
            Self::Host => "host",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Item {
    pub(crate) value: String,
    pub(crate) insertion: String,
    pub(crate) kind: Kind,
    /// Full history line that supplied a command name. `None` for non-history providers.
    pub(crate) history_line: Option<String>,
}

impl Item {
    pub(crate) fn live_under_policy(&self) -> bool {
        self.history_line
            .as_deref()
            .is_none_or(crate::history::eligible)
    }
}

impl std::fmt::Debug for Item {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Item")
            .field("kind", &self.kind)
            .field("value_bytes", &self.value.len())
            .field("insertion_bytes", &self.insertion.len())
            .finish()
    }
}

#[derive(Clone)]
pub(crate) struct Context {
    pub(crate) identity: SuggestionIdentity,
    pub(crate) line: String,
    pub(crate) cwd: PathBuf,
    pub(crate) cursor: (u16, u16),
    pub(crate) history: Arc<WorkspaceHistory>,
}

#[derive(Clone)]
struct Word {
    decoded: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Provider {
    Commands,
    Paths,
    Branches,
    Hosts,
}

#[derive(Clone)]
pub(crate) struct Query {
    current: Word,
    words: Vec<String>,
    provider: Provider,
}

fn parse_query(line: &str) -> Option<Query> {
    if line.contains(['\r', '\n', '\0']) {
        return None;
    }
    let mut words = Vec::new();
    let mut decoded = String::new();
    let mut in_word = false;
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        match ch {
            ' ' | '\t' => {
                if in_word {
                    words.push(std::mem::take(&mut decoded));
                    in_word = false;
                }
            }
            '\\' => {
                let escaped = chars.next()?;
                if escaped == '\n' || escaped == '\r' {
                    return None;
                }
                decoded.push(escaped);
                in_word = true;
            }
            ch if ch.is_ascii_alphanumeric()
                || matches!(
                    ch,
                    '.' | '_' | '+' | '-' | '/' | ',' | ':' | '@' | '%' | '='
                ) =>
            {
                decoded.push(ch);
                in_word = true;
            }
            _ => return None,
        }
    }
    if in_word {
        words.push(decoded.clone());
    } else {
        decoded.clear();
    }
    let current_index = words.len().saturating_sub(usize::from(in_word));
    let previous = &words[..current_index];
    let provider = if branch_context(previous) {
        Provider::Branches
    } else if host_context(previous) {
        Provider::Hosts
    } else if current_index == 0 && !decoded.contains('/') {
        Provider::Commands
    } else {
        Provider::Paths
    };
    Some(Query {
        current: Word { decoded },
        words,
        provider,
    })
}

fn branch_context(words: &[String]) -> bool {
    if words.first().map(String::as_str) != Some("git") {
        return false;
    }
    match words.get(1).map(String::as_str) {
        Some("checkout" | "switch" | "merge" | "rebase") => words.len() == 2,
        Some("branch") => {
            matches!(words.get(2).map(String::as_str), Some("-d" | "-D")) && words.len() == 3
        }
        _ => false,
    }
}

fn host_context(words: &[String]) -> bool {
    matches!(
        words.first().map(String::as_str),
        Some("ssh" | "scp" | "sftp")
    ) && words.len() == 1
}

fn quote_suffix(word: &Word, candidate: &str) -> Option<String> {
    let suffix = candidate.strip_prefix(&word.decoded)?;
    if suffix.is_empty() {
        return None;
    }
    let mut out = String::new();
    for ch in suffix.chars() {
        if ch.is_ascii_alphanumeric()
            || matches!(
                ch,
                '_' | '-' | '.' | '/' | ':' | '@' | '%' | '+' | ',' | '='
            )
            || !ch.is_ascii()
        {
            out.push(ch);
        } else {
            out.push('\\');
            out.push(ch);
        }
    }
    (!out.bytes().any(|b| matches!(b, 0 | b'\r' | b'\n'))).then_some(out)
}

#[derive(Clone)]
pub(crate) struct Candidate {
    value: String,
    kind: Kind,
    history_line: Option<String>,
}

impl Candidate {
    fn plain(value: String, kind: Kind) -> Self {
        Self {
            value,
            kind,
            history_line: None,
        }
    }
}

pub(crate) trait Source: Send + Sync + 'static {
    fn candidates(
        &self,
        query: &Query,
        context: &Context,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<Vec<Candidate>, ()>;
}

#[derive(Default)]
struct CancellationFlags {
    cancelled: bool,
    branch_result_ready: bool,
}

struct CancellationState {
    flags: Mutex<CancellationFlags>,
    changed: Condvar,
}

impl CancellationState {
    fn new() -> Self {
        Self {
            flags: Mutex::new(CancellationFlags::default()),
            changed: Condvar::new(),
        }
    }

    fn cancel(&self) {
        self.flags
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cancelled = true;
        self.changed.notify_all();
    }
}

pub(crate) struct Cancellation {
    state: Arc<CancellationState>,
}

impl Cancellation {
    fn cancelled(&self) -> bool {
        self.state
            .flags
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .cancelled
    }
}

type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

trait BranchRunner: Send + Sync + 'static {
    fn branches(&self, cwd: &Path) -> Vec<String>;
}

struct GitBranchRunner;

impl BranchRunner for GitBranchRunner {
    fn branches(&self, cwd: &Path) -> Vec<String> {
        robotou_git::local_host().local_branches_bounded(cwd, MAX_BRANCHES, Duration::from_secs(5))
    }
}

static BRANCH_RUNNING: OnceLock<Arc<AtomicBool>> = OnceLock::new();

struct BranchProvider {
    runner: Arc<dyn BranchRunner>,
    running: Arc<AtomicBool>,
    clock: Clock,
    #[cfg(test)]
    after_empty_check: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    after_publish: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Test-only observation of each wait's outcome: `true` when the wait ran out its time.
    #[cfg(test)]
    after_wait: Option<Arc<dyn Fn(bool) + Send + Sync>>,
}

impl BranchProvider {
    #[cfg(test)]
    fn new(runner: Arc<dyn BranchRunner>, clock: Clock) -> Self {
        Self {
            runner,
            running: Arc::new(AtomicBool::new(false)),
            clock,
            after_empty_check: None,
            after_publish: None,
            after_wait: None,
        }
    }

    fn production(clock: Clock) -> Self {
        Self {
            runner: Arc::new(GitBranchRunner),
            running: Arc::clone(BRANCH_RUNNING.get_or_init(|| Arc::new(AtomicBool::new(false)))),
            clock,
            #[cfg(test)]
            after_empty_check: None,
            #[cfg(test)]
            after_publish: None,
            #[cfg(test)]
            after_wait: None,
        }
    }

    fn candidates(
        &self,
        cwd: &Path,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Vec<String> {
        if self
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Vec::new();
        }
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let runner = Arc::clone(&self.runner);
        let running = Arc::clone(&self.running);
        let cwd = cwd.to_path_buf();
        let wake = Arc::clone(&cancellation.state);
        #[cfg(test)]
        let after_publish = self.after_publish.clone();
        wake.flags
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .branch_result_ready = false;
        if thread::Builder::new()
            .name("completion-branches".into())
            .spawn(move || {
                let result = runner.branches(&cwd);
                running.store(false, Ordering::Release);
                let mut flags = wake.flags.lock().unwrap_or_else(PoisonError::into_inner);
                let sent = send.send(result).is_ok();
                flags.branch_result_ready = sent;
                drop(flags);
                wake.changed.notify_all();
                #[cfg(test)]
                if let Some(after_publish) = after_publish {
                    after_publish();
                }
            })
            .is_err()
        {
            self.running.store(false, Ordering::Release);
            return Vec::new();
        }
        loop {
            match receive.try_recv() {
                Ok(values) => return values,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return Vec::new(),
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
            #[cfg(test)]
            if let Some(after_empty_check) = &self.after_empty_check {
                after_empty_check();
            }
            if (self.clock)() >= deadline {
                return Vec::new();
            }
            let flags = cancellation
                .state
                .flags
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if flags.cancelled {
                return Vec::new();
            }
            let left = deadline.saturating_duration_since((self.clock)());
            let (next, _waited) = cancellation
                .state
                .changed
                .wait_timeout_while(flags, left, |flags| {
                    !flags.cancelled && !flags.branch_result_ready
                })
                .unwrap_or_else(PoisonError::into_inner);
            #[cfg(test)]
            if let Some(after_wait) = &self.after_wait {
                after_wait(_waited.timed_out());
            }
            if next.cancelled {
                return Vec::new();
            }
        }
    }
}

struct DefaultSource {
    branches: BranchProvider,
    clock: Clock,
}

impl DefaultSource {
    fn new(clock: Clock) -> Self {
        Self {
            branches: BranchProvider::production(Arc::clone(&clock)),
            clock,
        }
    }
}

impl Source for DefaultSource {
    fn candidates(
        &self,
        query: &Query,
        context: &Context,
        deadline: Instant,
        cancellation: &Cancellation,
    ) -> Result<Vec<Candidate>, ()> {
        if cancellation.cancelled() {
            return Err(());
        }
        Ok(match query.provider {
            Provider::Commands => command_candidates(query, context, deadline, &self.clock),
            Provider::Paths => path_candidates(query, context, deadline, &self.clock),
            Provider::Branches => {
                branch_candidates(query, context, deadline, cancellation, &self.branches)
            }
            Provider::Hosts => host_candidates(query, deadline, &self.clock),
        })
    }
}

#[derive(Clone)]
struct CommandCacheEntry {
    generation: u64,
    values: Vec<String>,
}

type CommandCache = HashMap<(String, Option<PathBuf>), CommandCacheEntry>;
static COMMAND_CACHE: OnceLock<Mutex<CommandCache>> = OnceLock::new();
static COMMAND_CACHE_GENERATION: AtomicU64 = AtomicU64::new(1);

fn command_candidates(
    query: &Query,
    context: &Context,
    deadline: Instant,
    clock: &Clock,
) -> Vec<Candidate> {
    command_candidates_under_path(
        query,
        context,
        deadline,
        &std::env::var("PATH").unwrap_or_default(),
        clock,
    )
}

fn command_candidates_under_path(
    query: &Query,
    context: &Context,
    deadline: Instant,
    path: &str,
    clock: &Clock,
) -> Vec<Candidate> {
    let path_parts: Vec<PathBuf> = std::env::split_paths(&path).take(64).collect();
    let has_relative = path_parts.iter().any(|directory| !directory.is_absolute());
    let cache_key = (path.to_string(), has_relative.then(|| context.cwd.clone()));
    let cached = COMMAND_CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&cache_key)
        .cloned();
    let mut values = if let Some(entry) = cached {
        let _generation = entry.generation;
        entry.values
    } else {
        let mut found = HashSet::new();
        let mut visited = 0usize;
        'paths: for directory in path_parts {
            if clock() >= deadline || visited >= MAX_COMMANDS {
                break;
            }
            let directory = if directory.is_absolute() {
                directory
            } else {
                context.cwd.join(directory)
            };
            let Ok(entries) = fs::read_dir(directory) else {
                continue;
            };
            for entry in entries.flatten() {
                if clock() >= deadline || visited >= MAX_COMMANDS {
                    break 'paths;
                }
                visited += 1;
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                if name.chars().any(char::is_control) || !is_executable(&entry.path()) {
                    continue;
                }
                found.insert(name);
            }
        }
        let mut values: Vec<_> = found.into_iter().collect();
        values.sort();
        let entry = CommandCacheEntry {
            generation: COMMAND_CACHE_GENERATION.fetch_add(1, Ordering::Relaxed),
            values: values.clone(),
        };
        let mut cache = COMMAND_CACHE
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= 8 {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, entry)| entry.generation)
                .map(|(key, _)| key.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(cache_key, entry);
        values
    };
    let path_values: HashSet<String> = values.iter().cloned().collect();
    let mut history_sources = HashMap::<String, String>::new();
    for line in context.history.entries() {
        if clock() >= deadline || values.len() >= MAX_COMMANDS {
            break;
        }
        if !crate::history::eligible(&line) {
            continue;
        }
        if let Some(word) = parse_query(&line).and_then(|parsed| parsed.words.first().cloned()) {
            if !word.contains('/')
                && !path_values.contains(&word)
                && !history_sources.contains_key(&word)
            {
                history_sources.insert(word.clone(), line);
                values.push(word);
            }
        }
    }
    values.sort();
    values
        .into_iter()
        .filter(|value| value.starts_with(&query.current.decoded))
        .take(MAX_COMMANDS)
        .map(|value| Candidate {
            history_line: history_sources.remove(&value),
            value,
            kind: Kind::Command,
        })
        .collect()
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(_: &Path) -> bool {
    false
}

fn path_candidates(
    query: &Query,
    context: &Context,
    deadline: Instant,
    clock: &Clock,
) -> Vec<Candidate> {
    let prefix = &query.current.decoded;
    let path = Path::new(prefix);
    let (typed_dir, name_prefix) = if prefix.ends_with('/') {
        (prefix.clone(), String::new())
    } else {
        let parent = path.parent().and_then(Path::to_str).unwrap_or("");
        let parent = if parent.is_empty() {
            String::new()
        } else {
            format!("{parent}/")
        };
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        (parent, name.to_string())
    };
    let directory = if Path::new(&typed_dir).is_absolute() {
        PathBuf::from(&typed_dir)
    } else {
        context.cwd.join(&typed_dir)
    };
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (visited, entry) in entries.flatten().enumerate() {
        if clock() >= deadline || visited >= MAX_PATHS {
            break;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.chars().any(char::is_control)
            || !name.starts_with(&name_prefix)
            || (name.starts_with('.') && !name_prefix.starts_with('.'))
        {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let is_dir = kind.is_dir()
            || (kind.is_symlink() && fs::metadata(entry.path()).is_ok_and(|m| m.is_dir()));
        let mut value = format!("{typed_dir}{name}");
        let item_kind = if is_dir {
            value.push('/');
            Kind::Directory
        } else {
            Kind::File
        };
        out.push(Candidate::plain(value, item_kind));
    }
    out.sort_by(|a, b| a.value.cmp(&b.value));
    out
}

fn branch_candidates(
    query: &Query,
    context: &Context,
    deadline: Instant,
    cancellation: &Cancellation,
    provider: &BranchProvider,
) -> Vec<Candidate> {
    provider
        .candidates(&context.cwd, deadline, cancellation)
        .into_iter()
        .filter(|name| name.starts_with(&query.current.decoded))
        .map(|name| Candidate::plain(name, Kind::Branch))
        .collect()
}

fn host_candidates(query: &Query, deadline: Instant, clock: &Clock) -> Vec<Candidate> {
    let (user, prefix) = query
        .current
        .decoded
        .rsplit_once('@')
        .map_or(("", query.current.decoded.as_str()), |(user, host)| {
            (user, host)
        });
    robotou_core::ssh_hosts::user_ssh_config_hosts()
        .into_iter()
        .take(MAX_HOSTS)
        .take_while(|_| clock() < deadline)
        .filter(|name| name.starts_with(prefix))
        .map(|name| {
            let value = if user.is_empty() {
                name
            } else {
                format!("{user}@{name}")
            };
            Candidate::plain(value, Kind::Host)
        })
        .collect()
}

#[derive(Clone)]
struct Work {
    generation: u64,
    deadline: Instant,
    context: Context,
    cancellation: Arc<CancellationState>,
}

struct Answer {
    generation: u64,
    result: Result<Vec<Item>, ()>,
}

#[derive(Default)]
struct Queue {
    work: Option<Work>,
    answer: Option<Answer>,
    stopped: bool,
}

pub(crate) struct Engine {
    queue: Arc<(Mutex<Queue>, Condvar)>,
    current_generation: Arc<AtomicU64>,
    next_generation: u64,
    active_cancellation: Option<Arc<CancellationState>>,
    provider_deadline: Duration,
    clock: Clock,
}

impl Default for Engine {
    fn default() -> Self {
        let clock: Clock = Arc::new(Instant::now);
        Self::with_source_config(
            Arc::new(DefaultSource::new(Arc::clone(&clock))),
            PROVIDER_DEADLINE,
            clock,
        )
    }
}

impl Engine {
    fn with_source_config(
        source: Arc<dyn Source>,
        provider_deadline: Duration,
        clock: Clock,
    ) -> Self {
        let queue = Arc::new((Mutex::new(Queue::default()), Condvar::new()));
        let worker_queue = Arc::clone(&queue);
        let current_generation = Arc::new(AtomicU64::new(0));
        let worker_generation = Arc::clone(&current_generation);
        let worker_clock = Arc::clone(&clock);
        thread::Builder::new()
            .name("terminal-completion".into())
            .spawn(move || loop {
                let work = {
                    let (lock, wake) = &*worker_queue;
                    let mut queue = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    while queue.work.is_none() && !queue.stopped {
                        queue = wake.wait(queue).unwrap_or_else(PoisonError::into_inner);
                    }
                    if queue.stopped {
                        return;
                    }
                    queue.work.take().expect("completion work was present")
                };
                let cancellation = Cancellation {
                    state: Arc::clone(&work.cancellation),
                };
                let result = if worker_clock() >= work.deadline || cancellation.cancelled() {
                    Err(())
                } else {
                    parse_query(&work.context.line)
                        .ok_or(())
                        .and_then(|query| {
                            source
                                .candidates(&query, &work.context, work.deadline, &cancellation)
                                .map(|values| (query, values))
                        })
                        .map(|(query, values)| {
                            let limit = match query.provider {
                                Provider::Commands => MAX_COMMANDS,
                                Provider::Paths => MAX_PATHS,
                                Provider::Branches => MAX_BRANCHES,
                                Provider::Hosts => MAX_HOSTS,
                            };
                            values
                                .into_iter()
                                .take(limit)
                                .filter_map(|candidate| {
                                    quote_suffix(&query.current, &candidate.value).map(
                                        |insertion| Item {
                                            value: candidate.value,
                                            insertion,
                                            kind: candidate.kind,
                                            history_line: candidate.history_line,
                                        },
                                    )
                                })
                                .collect()
                        })
                };
                if worker_generation.load(Ordering::Acquire) == work.generation {
                    let mut queue = worker_queue
                        .0
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    queue.answer = Some(Answer {
                        generation: work.generation,
                        result,
                    });
                    worker_queue.1.notify_all();
                }
            })
            .expect("terminal completion worker");
        Self {
            queue,
            current_generation,
            next_generation: 1,
            active_cancellation: None,
            provider_deadline,
            clock,
        }
    }

    fn request(&mut self, context: Context) -> (u64, Instant) {
        self.request_with_deadline(context, (self.clock)() + self.provider_deadline)
    }

    fn request_with_deadline(&mut self, context: Context, deadline: Instant) -> (u64, Instant) {
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        self.current_generation.store(generation, Ordering::Release);
        if let Some(cancellation) = self
            .active_cancellation
            .replace(Arc::new(CancellationState::new()))
        {
            cancellation.cancel();
        }
        let cancellation = Arc::clone(
            self.active_cancellation
                .as_ref()
                .expect("completion cancellation was installed"),
        );
        let (lock, wake) = &*self.queue;
        let mut queue = lock.lock().unwrap_or_else(PoisonError::into_inner);
        queue.work = Some(Work {
            generation,
            deadline,
            context,
            cancellation,
        });
        queue.answer = None;
        wake.notify_one();
        (generation, deadline)
    }

    pub(crate) fn cancel(&mut self, generation: u64) {
        if self
            .current_generation
            .compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            if let Some(cancellation) = self.active_cancellation.take() {
                cancellation.cancel();
            }
        }
        let mut queue = self.queue.0.lock().unwrap_or_else(PoisonError::into_inner);
        if queue
            .work
            .as_ref()
            .is_some_and(|work| work.generation == generation)
        {
            queue.work = None;
        }
        if queue
            .answer
            .as_ref()
            .is_some_and(|answer| answer.generation == generation)
        {
            queue.answer = None;
        }
    }

    fn expired(&self, deadline: Instant) -> bool {
        (self.clock)() >= deadline
    }

    fn poll(&self, generation: u64) -> Option<Result<Vec<Item>, ()>> {
        let mut queue = self.queue.0.lock().unwrap_or_else(PoisonError::into_inner);
        match queue.answer.take() {
            Some(answer) if answer.generation == generation => Some(answer.result),
            _ => None,
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let (lock, wake) = &*self.queue;
        let mut queue = lock.lock().unwrap_or_else(PoisonError::into_inner);
        queue.stopped = true;
        if let Some(cancellation) = self.active_cancellation.take() {
            cancellation.cancel();
        }
        wake.notify_one();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Loading,
    Ready(Vec<Item>),
    Error,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct DisplayedCompletion {
    pub(crate) identity: SuggestionIdentity,
    pub(crate) index: usize,
    pub(crate) item: Item,
}

pub(crate) struct Popup {
    pub(crate) context: Context,
    pub(crate) generation: u64,
    pub(crate) deadline: Instant,
    pub(crate) status: Status,
    pub(crate) selected: usize,
    pub(crate) first: usize,
    pub(crate) area: Option<Rect>,
    pub(crate) hit_area: Option<Rect>,
    pub(crate) displayed: Option<DisplayedCompletion>,
    pub(crate) visible_indices: Vec<usize>,
    pub(crate) viewport_rows: usize,
}

impl Popup {
    pub(crate) fn open(engine: &mut Engine, context: Context) -> Self {
        let (generation, deadline) = engine.request(context.clone());
        Self {
            context,
            generation,
            deadline,
            status: Status::Loading,
            selected: 0,
            first: 0,
            area: None,
            hit_area: None,
            displayed: None,
            visible_indices: Vec::new(),
            viewport_rows: 0,
        }
    }

    pub(crate) fn poll(&mut self, engine: &mut Engine) -> bool {
        if self.status != Status::Loading {
            return false;
        }
        let result = engine.poll(self.generation);
        if engine.expired(self.deadline) {
            engine.cancel(self.generation);
            self.status = Status::Error;
            return true;
        }
        let Some(result) = result else {
            return false;
        };
        self.status = match result {
            Ok(items) => Status::Ready(items),
            Err(()) => Status::Error,
        };
        self.selected = 0;
        self.first = 0;
        true
    }

    pub(crate) fn move_by(&mut self, delta: isize) {
        let Status::Ready(items) = &self.status else {
            return;
        };
        if items.is_empty() {
            return;
        }
        self.selected = self
            .selected
            .saturating_add_signed(delta)
            .min(items.len() - 1);
        if self.selected < self.first {
            self.first = self.selected;
        }
        let rows = self.viewport_rows.max(1);
        if self.selected >= self.first + rows {
            self.first = self.selected + 1 - rows;
        }
        self.displayed = None;
    }

    pub(crate) fn displayed_selection(&self) -> Option<DisplayedCompletion> {
        self.displayed.clone().filter(|displayed| {
            displayed.index == self.selected
                && displayed.identity == self.context.identity
                && displayed.item.live_under_policy()
        })
    }

    pub(crate) fn item_at(&self, column: u16, row: u16) -> Option<DisplayedCompletion> {
        let area = self.hit_area?;
        if column < area.x || column >= area.right() || row < area.y || row >= area.bottom() {
            return None;
        }
        let visible_row = usize::from(row - area.y);
        let index = *self.visible_indices.get(visible_row)?;
        let Status::Ready(items) = &self.status else {
            return None;
        };
        let item = items.get(index)?.clone();
        item.live_under_policy().then_some(DisplayedCompletion {
            identity: self.context.identity,
            index,
            item,
        })
    }
}

pub(crate) fn draw_popup(body: Rect, buf: &mut Buffer, popup: &mut Popup) {
    popup.area = None;
    popup.hit_area = None;
    popup.displayed = None;
    popup.visible_indices.clear();
    popup.viewport_rows = 0;

    let mut indexed_labels: Vec<(Option<usize>, String)> = match &popup.status {
        Status::Loading => vec![(None, robotou_core::t!("loading…"))],
        Status::Error => vec![(None, robotou_core::t!("completion unavailable"))],
        Status::Ready(items) => {
            let live: Vec<usize> = items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| item.live_under_policy().then_some(index))
                .collect();
            if live.is_empty() {
                vec![(None, robotou_core::t!("no matches"))]
            } else {
                if !live.contains(&popup.selected) {
                    popup.selected = live
                        .iter()
                        .copied()
                        .find(|index| *index >= popup.selected)
                        .unwrap_or(live[0]);
                }
                if popup.selected < popup.first {
                    popup.first = popup.selected;
                }
                live.into_iter()
                    .filter(|index| *index >= popup.first)
                    .take(MAX_VISIBLE)
                    .map(|index| {
                        let item = &items[index];
                        (Some(index), format!("[{}] {}", item.kind.tag(), item.value))
                    })
                    .collect()
            }
        }
    };
    if body.is_empty() || indexed_labels.is_empty() {
        return;
    }
    let wanted = indexed_labels.len().min(MAX_VISIBLE) as u16;
    let cursor_row = popup.context.cursor.0.min(body.height.saturating_sub(1));
    let below = body.height.saturating_sub(cursor_row + 1);
    let above = cursor_row;
    let (local_y, rows) = if below >= wanted {
        (cursor_row + 1, wanted)
    } else if above >= wanted {
        (cursor_row - wanted, wanted)
    } else if below >= above && below > 0 {
        (cursor_row + 1, below.min(wanted))
    } else if above > 0 {
        (cursor_row - above.min(wanted), above.min(wanted))
    } else {
        return;
    };
    indexed_labels.truncate(usize::from(rows));
    popup.viewport_rows = usize::from(rows);
    popup.visible_indices = indexed_labels
        .iter()
        .filter_map(|(index, _)| *index)
        .collect();
    if let Some(position) = popup
        .visible_indices
        .iter()
        .position(|index| *index == popup.selected)
    {
        let _ = position;
        if let Status::Ready(items) = &popup.status {
            popup.displayed = Some(DisplayedCompletion {
                identity: popup.context.identity,
                index: popup.selected,
                item: items[popup.selected].clone(),
            });
        }
    }
    let local_x = popup.context.cursor.1.min(body.width.saturating_sub(1));
    let width = indexed_labels
        .iter()
        .map(|(_, label)| robotou_core::cells::width(label))
        .max()
        .unwrap_or(1)
        .min(usize::from(body.width.saturating_sub(local_x)).max(1)) as u16;
    let area = Rect::new(body.x + local_x, body.y + local_y, width, rows);
    popup.area = Some(area);
    popup.hit_area = Some(Rect::new(local_x, local_y + 1, width, rows));
    let scrolling = matches!(&popup.status, Status::Ready(items) if items.iter().filter(|item| item.live_under_policy()).count() > usize::from(rows));
    for (row, (index, label)) in indexed_labels.into_iter().enumerate() {
        let y = area.y + row as u16;
        if area.x > body.x
            && buf
                .cell((area.x, y))
                .is_some_and(|cell| cell.diff_option == CellDiffOption::Skip)
        {
            for x in [area.x - 1, area.x] {
                if let Some(cell) = buf.cell_mut((x, y)) {
                    let style = cell.style();
                    cell.reset();
                    cell.set_symbol(" ").set_style(style);
                }
            }
        }
        if area.right() < body.right()
            && buf
                .cell((area.right(), y))
                .is_some_and(|cell| cell.diff_option == CellDiffOption::Skip)
        {
            if let Some(cell) = buf.cell_mut((area.right(), y)) {
                let style = cell.style();
                cell.reset();
                cell.set_symbol(" ").set_style(style);
            }
        }
        let selected = index == Some(popup.selected);
        let style = Style::default()
            .fg(if selected { Color::Black } else { Color::White })
            .bg(if selected {
                Color::LightCyan
            } else {
                Color::DarkGray
            })
            .add_modifier(if selected {
                Modifier::BOLD
            } else {
                Modifier::empty()
            });
        let text_width = width.saturating_sub(u16::from(scrolling));
        let clipped = crate::view::ghost_slice(&label, text_width);
        let mut col = 0u16;
        for cluster in crate::view::clusters(&clipped) {
            let cell_width = robotou_core::cells::width(cluster) as u16;
            if let Some(cell) = buf.cell_mut((area.x + col, y)) {
                cell.reset();
                cell.set_symbol(cluster)
                    .set_style(style)
                    .set_diff_option(CellDiffOption::None);
            }
            for tail in 1..cell_width {
                if let Some(cell) = buf.cell_mut((area.x + col + tail, y)) {
                    cell.reset();
                    cell.set_diff_option(CellDiffOption::Skip);
                }
            }
            col += cell_width;
        }
        while col < text_width {
            if let Some(cell) = buf.cell_mut((area.x + col, y)) {
                cell.reset();
                cell.set_symbol(" ")
                    .set_style(style)
                    .set_diff_option(CellDiffOption::None);
            }
            col += 1;
        }
        if scrolling {
            let marker = if popup.first > 0 { "↑" } else { "↓" };
            if let Some(cell) = buf.cell_mut((area.right() - 1, y)) {
                cell.reset();
                cell.set_symbol(marker).set_style(style);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Condvar;

    fn context(line: &str) -> (tempfile::TempDir, Context) {
        let dir = tempfile::tempdir().unwrap();
        let history = WorkspaceHistory::open(
            dir.path(),
            crate::history::WorkspaceIdentity::local(dir.path(), "bash"),
        );
        crate::history::wait_service();
        (
            dir,
            Context {
                identity: SuggestionIdentity {
                    epoch: 1,
                    sequence: 2,
                    revision: 3,
                    store_generation: history.generation(),
                },
                line: line.into(),
                cwd: PathBuf::from("/workspace"),
                cursor: (1, 2),
                history,
            },
        )
    }

    #[test]
    fn parser_selects_contexts_and_rejects_ambiguous_syntax() {
        assert_eq!(parse_query("ec").unwrap().provider, Provider::Commands);
        assert_eq!(parse_query("cat wi").unwrap().provider, Provider::Paths);
        assert_eq!(parse_query("cat ./wi").unwrap().provider, Provider::Paths);
        assert_eq!(
            parse_query("git switch fe").unwrap().provider,
            Provider::Branches
        );
        assert_eq!(
            parse_query("git branch -D fe").unwrap().provider,
            Provider::Branches
        );
        assert_eq!(parse_query("ssh de").unwrap().provider, Provider::Hosts);
        assert_eq!(
            parse_query(r"cat with\ space").unwrap().current.decoded,
            "with space"
        );
        for line in [
            "echo $(whoami)",
            "echo a; ec",
            "cat a''b",
            "cat ~/f",
            "cat $x",
            "cat `x`",
            "cat !x",
            "cat *.txt",
            "cat {a,b}",
            "cat 中",
            "cat \\\n",
        ] {
            assert!(parse_query(line).is_none(), "{line:?}");
        }
    }

    #[test]
    fn append_only_quoting_handles_shell_characters_and_unicode() {
        let word = |decoded: &str| Word {
            decoded: decoded.into(),
        };
        assert_eq!(
            quote_suffix(&word("with"), "with space$*[x]"),
            Some("\\ space\\$\\*\\[x\\]".into())
        );
        assert_eq!(quote_suffix(&word("中"), "中文.txt"), Some("文.txt".into()));
        assert_eq!(quote_suffix(&word("later"), "other"), None);
    }

    struct RecordingSource {
        calls: Mutex<Vec<(Provider, thread::ThreadId, Instant)>>,
        count: usize,
    }

    impl Source for RecordingSource {
        fn candidates(
            &self,
            query: &Query,
            _: &Context,
            deadline: Instant,
            _: &Cancellation,
        ) -> Result<Vec<Candidate>, ()> {
            self.calls
                .lock()
                .unwrap()
                .push((query.provider, thread::current().id(), deadline));
            let kind = match query.provider {
                Provider::Commands => Kind::Command,
                Provider::Paths => Kind::File,
                Provider::Branches => Kind::Branch,
                Provider::Hosts => Kind::Host,
            };
            Ok((0..self.count)
                .map(|index| {
                    Candidate::plain(format!("{}item{index}", query.current.decoded), kind)
                })
                .collect())
        }
    }

    fn wait_answer(engine: &Engine, generation: u64) -> Result<Vec<Item>, ()> {
        let (lock, changed) = &*engine.queue;
        let mut queue = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if queue
                .answer
                .as_ref()
                .is_some_and(|answer| answer.generation == generation)
            {
                return queue.answer.take().unwrap().result;
            }
            let left = until.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "timed out waiting for completion answer");
            let (next, timeout) = changed
                .wait_timeout(queue, left)
                .unwrap_or_else(PoisonError::into_inner);
            assert!(
                !timeout.timed_out(),
                "timed out waiting for completion answer"
            );
            queue = next;
        }
    }

    fn wait_flag(flag: &(Mutex<bool>, Condvar)) {
        let (lock, changed) = flag;
        let ready = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let (ready, timeout) = changed
            .wait_timeout_while(ready, Duration::from_secs(5), |ready| !*ready)
            .unwrap_or_else(PoisonError::into_inner);
        assert!(
            *ready && !timeout.timed_out(),
            "timed out waiting for worker"
        );
    }

    #[test]
    fn every_fake_provider_is_bounded_deadlined_and_off_the_ui_thread() {
        let source = Arc::new(RecordingSource {
            calls: Mutex::new(Vec::new()),
            count: MAX_COMMANDS + 10,
        });
        let now = Instant::now();
        let mut engine = Engine::with_source_config(
            source.clone(),
            Duration::from_secs(30),
            Arc::new(move || now),
        );
        let ui = thread::current().id();
        for (line, limit) in [
            ("x", MAX_COMMANDS),
            ("cat x", MAX_PATHS),
            ("git switch x", MAX_BRANCHES),
            ("ssh x", MAX_HOSTS),
        ] {
            let (_dir, context) = context(line);
            let (generation, _) = engine.request(context);
            assert_eq!(wait_answer(&engine, generation).unwrap().len(), limit);
        }
        let calls = source.calls.lock().unwrap();
        assert_eq!(calls.len(), 4);
        for (_, worker, deadline) in calls.iter() {
            assert_ne!(*worker, ui);
            assert_eq!(*deadline, now + Duration::from_secs(30));
        }
    }

    #[test]
    fn production_provider_deadline_is_300_milliseconds() {
        assert_eq!(
            Engine::default().provider_deadline,
            Duration::from_millis(300)
        );
    }

    struct BlockingSource {
        gate: Arc<(Mutex<bool>, Condvar)>,
        calls: AtomicU64,
        started: Arc<(Mutex<bool>, Condvar)>,
    }

    impl Source for BlockingSource {
        fn candidates(
            &self,
            query: &Query,
            _: &Context,
            _: Instant,
            cancellation: &Cancellation,
        ) -> Result<Vec<Candidate>, ()> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                let (started, changed) = &*self.started;
                *started.lock().unwrap() = true;
                changed.notify_all();
                let (lock, wake) = &*self.gate;
                let open = lock.lock().unwrap();
                let (open, timeout) = wake
                    .wait_timeout_while(open, Duration::from_secs(5), |open| {
                        !*open && !cancellation.cancelled()
                    })
                    .unwrap();
                assert!(
                    (*open || cancellation.cancelled()) && !timeout.timed_out(),
                    "blocking source was not released"
                );
            }
            if cancellation.cancelled() {
                return Err(());
            }
            Ok(vec![Candidate::plain(
                format!("{}new", query.current.decoded),
                Kind::Command,
            )])
        }
    }

    #[cfg(unix)]
    #[test]
    fn relative_and_empty_path_components_use_report_cwd_and_cache_it() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        for (cwd, name) in [(&first, "tool-one"), (&second, "tool-two")] {
            fs::create_dir_all(cwd.join("bin")).unwrap();
            let executable = cwd.join("bin").join(name);
            fs::write(&executable, b"#!/bin/sh\n").unwrap();
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let query = parse_query("tool").unwrap();
        let (_dir, mut first_context) = context("tool");
        first_context.cwd = first;
        let now = Instant::now();
        let clock: Clock = Arc::new(move || now);
        let first_values = command_candidates_under_path(
            &query,
            &first_context,
            now + Duration::from_secs(10),
            "bin:",
            &clock,
        );
        assert!(first_values
            .iter()
            .any(|candidate| candidate.value == "tool-one"));
        assert!(!first_values
            .iter()
            .any(|candidate| candidate.value == "tool-two"));

        let (_dir, mut second_context) = context("tool");
        second_context.cwd = second;
        let second_values = command_candidates_under_path(
            &query,
            &second_context,
            now + Duration::from_secs(10),
            "bin:",
            &clock,
        );
        assert!(second_values
            .iter()
            .any(|candidate| candidate.value == "tool-two"));
        assert!(!second_values
            .iter()
            .any(|candidate| candidate.value == "tool-one"));
    }

    #[cfg(unix)]
    #[test]
    fn path_provider_marks_symlink_directories_and_omits_control_names() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("target")).unwrap();
        symlink(root.path().join("target"), root.path().join("linked")).unwrap();
        fs::write(root.path().join("line\nbreak"), b"x").unwrap();
        let (_dir, mut context) = context("cat l");
        context.cwd = root.path().to_path_buf();
        let query = parse_query("cat l").unwrap();
        let now = Instant::now();
        let clock: Clock = Arc::new(move || now);
        let values = path_candidates(&query, &context, now + Duration::from_secs(10), &clock);
        assert!(values
            .iter()
            .any(|candidate| candidate.value == "linked/" && candidate.kind == Kind::Directory));
        assert!(!values
            .iter()
            .any(|candidate| candidate.value.contains('\n')));
    }

    #[test]
    fn popup_deadline_drops_a_late_answer_and_never_resurrects_it() {
        let source = Arc::new(RecordingSource {
            calls: Mutex::new(Vec::new()),
            count: 1,
        });
        let now = Arc::new(Mutex::new(Instant::now()));
        let clock_now = Arc::clone(&now);
        let mut engine = Engine::with_source_config(
            source,
            Duration::from_secs(30),
            Arc::new(move || *clock_now.lock().unwrap()),
        );
        let (_dir, context) = context("x");
        let mut popup = Popup::open(&mut engine, context);
        *now.lock().unwrap() += Duration::from_secs(31);
        assert!(popup.poll(&mut engine));
        assert_eq!(popup.status, Status::Error);
        thread::yield_now();
        assert!(!popup.poll(&mut engine));
        assert_eq!(popup.status, Status::Error);
    }

    #[test]
    fn popup_clips_narrow_and_wide_rows_and_chooses_above_or_below() {
        let (_dir, context) = context("cat 中");
        for width in 1..=3 {
            let body = Rect::new(0, 0, width, 4);
            let mut buffer = Buffer::empty(body);
            let mut popup = Popup {
                context: Context {
                    cursor: (0, width.saturating_sub(1)),
                    ..context.clone()
                },
                generation: 1,
                deadline: Instant::now() + PROVIDER_DEADLINE,
                status: Status::Ready(vec![Item {
                    value: "中文 file".into(),
                    insertion: "文\\ file".into(),
                    kind: Kind::File,
                    history_line: None,
                }]),
                selected: 0,
                first: 0,
                area: None,
                hit_area: None,
                displayed: None,
                visible_indices: Vec::new(),
                viewport_rows: 0,
            };
            draw_popup(body, &mut buffer, &mut popup);
            let area = popup.area.unwrap();
            assert_eq!(area.y, 1, "below the first row");
            assert!(area.right() <= body.right());
            assert!(buffer
                .content()
                .iter()
                .all(|cell| { cell.diff_option != CellDiffOption::Skip || cell.symbol() == " " }));
        }

        let body = Rect::new(0, 0, 20, 4);
        let mut buffer = Buffer::empty(body);
        let mut popup = Popup {
            context: Context {
                cursor: (3, 19),
                ..context
            },
            generation: 1,
            deadline: Instant::now() + PROVIDER_DEADLINE,
            status: Status::Loading,
            selected: 0,
            first: 0,
            area: None,
            hit_area: None,
            displayed: None,
            visible_indices: Vec::new(),
            viewport_rows: 0,
        };
        draw_popup(body, &mut buffer, &mut popup);
        let area = popup.area.unwrap();
        assert!(area.bottom() <= 3, "last-row cursor places popup above");
        assert_eq!(area.right(), 20, "last-column popup is clipped to one cell");
    }

    #[test]
    fn branch_result_published_after_empty_check_wakes_without_reaching_deadline() {
        struct HandshakeRunner {
            release: Arc<(Mutex<bool>, Condvar)>,
        }

        impl BranchRunner for HandshakeRunner {
            fn branches(&self, _: &Path) -> Vec<String> {
                let released = self.release.0.lock().unwrap();
                let (released, timeout) = self
                    .release
                    .1
                    .wait_timeout_while(released, Duration::from_secs(5), |released| !*released)
                    .unwrap();
                assert!(*released && !timeout.timed_out(), "runner was not released");
                vec!["published-result".into()]
            }
        }

        let now = Instant::now();
        let clock: Clock = Arc::new(move || now);
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let published = Arc::new((Mutex::new(false), Condvar::new()));
        let empty_checked = Arc::new(AtomicBool::new(false));
        let mut provider = BranchProvider::new(
            Arc::new(HandshakeRunner {
                release: Arc::clone(&release),
            }),
            Arc::clone(&clock),
        );
        let publish_signal = Arc::clone(&published);
        provider.after_publish = Some(Arc::new(move || {
            *publish_signal.0.lock().unwrap() = true;
            publish_signal.1.notify_all();
        }));
        let checked = Arc::clone(&empty_checked);
        provider.after_empty_check = Some(Arc::new(move || {
            if checked.swap(true, Ordering::SeqCst) {
                return;
            }
            *release.0.lock().unwrap() = true;
            release.1.notify_all();
            let published_guard = published.0.lock().unwrap();
            let (published_guard, timeout) = published
                .1
                .wait_timeout_while(published_guard, Duration::from_secs(5), |published| {
                    !*published
                })
                .unwrap();
            assert!(
                *published_guard && !timeout.timed_out(),
                "result was not published in the empty-check/wait handoff"
            );
        }));
        let waits = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&waits);
        provider.after_wait = Some(Arc::new(move |timed_out| {
            recorded.lock().unwrap().push(timed_out);
        }));
        let cancellation = Cancellation {
            state: Arc::new(CancellationState::new()),
        };

        // The frozen clock leaves a 5 s wait budget. A wait that missed the published result would
        // run it out and be recorded as timed out; the predicate must see the result at once.
        assert_eq!(
            provider.candidates(
                Path::new("/workspace"),
                now + Duration::from_secs(5),
                &cancellation,
            ),
            ["published-result"]
        );
        assert!(empty_checked.load(Ordering::SeqCst));
        let waits = waits.lock().unwrap().clone();
        assert!(
            waits.iter().all(|timed_out| !timed_out),
            "the waiter ran out its budget instead of seeing the published result: {waits:?}"
        );
        assert_eq!(clock(), now, "the injected deadline was not advanced");
    }

    #[test]
    fn branch_queries_are_single_flight_and_popup_expiry_only_abandons_the_wait() {
        struct FakeBranchRunner {
            calls: AtomicU64,
            started: Arc<(Mutex<bool>, Condvar)>,
            gate: Arc<(Mutex<bool>, Condvar)>,
            finished: Mutex<Option<std::sync::mpsc::SyncSender<()>>>,
        }

        impl BranchRunner for FakeBranchRunner {
            fn branches(&self, _: &Path) -> Vec<String> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                *self.started.0.lock().unwrap() = true;
                self.started.1.notify_all();
                let open = self.gate.0.lock().unwrap();
                let (open, timeout) = self
                    .gate
                    .1
                    .wait_timeout_while(open, Duration::from_secs(5), |open| !*open)
                    .unwrap();
                assert!(
                    *open && !timeout.timed_out(),
                    "fake branch runner was not released"
                );
                if let Some(finished) = self.finished.lock().unwrap().take() {
                    let _ = finished.send(());
                }
                vec!["feature-one".into()]
            }
        }

        let now = Arc::new(Mutex::new(Instant::now()));
        let clock_now = Arc::clone(&now);
        let clock: Clock = Arc::new(move || *clock_now.lock().unwrap());
        let started = Arc::new((Mutex::new(false), Condvar::new()));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (finished, did_finish) = std::sync::mpsc::sync_channel(1);
        let runner = Arc::new(FakeBranchRunner {
            calls: AtomicU64::new(0),
            started: Arc::clone(&started),
            gate: Arc::clone(&gate),
            finished: Mutex::new(Some(finished)),
        });
        let source = Arc::new(DefaultSource {
            branches: BranchProvider::new(runner.clone(), Arc::clone(&clock)),
            clock: Arc::clone(&clock),
        });
        let mut engine = Engine::with_source_config(source, Duration::from_secs(30), clock);
        let (_first_dir, first) = context("git switch f");
        let mut first = Popup::open(&mut engine, first);
        wait_flag(&started);

        *now.lock().unwrap() += Duration::from_secs(31);
        assert!(first.poll(&mut engine));
        assert_eq!(first.status, Status::Error);

        let (_second_dir, second) = context("git switch f");
        let (second_generation, _) = engine.request(second);
        let second_answer = wait_answer(&engine, second_generation).unwrap();
        assert!(
            second_answer.is_empty(),
            "a second branch query was started"
        );
        assert_eq!(runner.calls.load(Ordering::SeqCst), 1);
        assert!(engine.poll(first.generation).is_none());

        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        did_finish.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(runner.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn queued_work_keeps_its_request_deadline_and_only_the_newest_slot() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let started = Arc::new((Mutex::new(false), Condvar::new()));
        let source = Arc::new(BlockingSource {
            gate: gate.clone(),
            calls: AtomicU64::new(0),
            started: Arc::clone(&started),
        });
        let now = Instant::now();
        let mut engine = Engine::with_source_config(
            source.clone(),
            Duration::from_secs(30),
            Arc::new(move || now),
        );
        let (_first_dir, first) = context("a");
        let _ = engine.request(first);
        wait_flag(&started);
        let (_old_dir, old) = context("b");
        let _ = engine.request_with_deadline(old, now - Duration::from_secs(1));
        let (_new_dir, newest) = context("c");
        let (generation, _) = engine.request_with_deadline(newest, now - Duration::from_secs(1));
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        assert!(wait_answer(&engine, generation).is_err());
        assert_eq!(source.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn popup_records_only_a_selection_that_was_really_drawn_in_the_viewport() {
        let (_dir, context) = context("cat w");
        let items: Vec<Item> = (0..3)
            .map(|index| Item {
                value: format!("with-{index}"),
                insertion: format!("ith-{index}"),
                kind: Kind::File,
                history_line: None,
            })
            .collect();
        let mut popup = Popup {
            context: Context {
                cursor: (0, 0),
                ..context
            },
            generation: 1,
            deadline: Instant::now() + PROVIDER_DEADLINE,
            status: Status::Ready(items),
            selected: 2,
            first: 0,
            area: None,
            hit_area: None,
            displayed: None,
            visible_indices: Vec::new(),
            viewport_rows: 0,
        };
        let zero_room = Rect::new(0, 0, 8, 1);
        draw_popup(zero_room, &mut Buffer::empty(zero_room), &mut popup);
        assert!(popup.displayed_selection().is_none());

        let short = Rect::new(0, 0, 8, 3);
        draw_popup(short, &mut Buffer::empty(short), &mut popup);
        assert!(popup.displayed_selection().is_none());
        popup.first = 1;
        draw_popup(short, &mut Buffer::empty(short), &mut popup);
        assert_eq!(popup.displayed_selection().unwrap().index, 2);
    }

    #[test]
    fn popup_repairs_wide_pairs_at_both_edges_and_before_the_scroll_marker() {
        let (_dir, context) = context("cat w");
        let body = Rect::new(0, 0, 14, 3);
        let mut parser = vt100::Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(14).unwrap(),
            0,
        );
        parser.process("\x1b[2;2H中\x1b[2;12H中".as_bytes());
        let mut base = Buffer::empty(body);
        crate::view::draw_screen(body, &mut base, parser.screen(), true, None);
        let mut overlay = base.clone();
        let items: Vec<Item> = (0..11)
            .map(|index| Item {
                value: match index {
                    0 => "x中".into(),
                    1 => "中x".into(),
                    _ => format!("x{index}"),
                },
                insertion: format!("-{index}"),
                kind: Kind::File,
                history_line: None,
            })
            .collect();
        let mut popup = Popup {
            context: Context {
                cursor: (0, 2),
                ..context
            },
            generation: 1,
            deadline: Instant::now() + PROVIDER_DEADLINE,
            status: Status::Ready(items),
            selected: 0,
            first: 0,
            area: None,
            hit_area: None,
            displayed: None,
            visible_indices: Vec::new(),
            viewport_rows: 0,
        };
        draw_popup(body, &mut overlay, &mut popup);
        assert_eq!(popup.area, Some(Rect::new(2, 1, 10, 2)));
        assert_eq!(overlay[(1, 1)].symbol(), " ");
        assert_ne!(overlay[(1, 1)].diff_option, CellDiffOption::Skip);
        assert_eq!(overlay[(2, 1)].symbol(), "[");
        assert_eq!(overlay[(2, 1)].diff_option, CellDiffOption::None);
        assert_eq!(overlay[(12, 1)].symbol(), " ");
        assert_ne!(overlay[(12, 1)].diff_option, CellDiffOption::Skip);
        assert_eq!(overlay[(9, 1)].symbol(), "x");
        assert_eq!(overlay[(9, 1)].diff_option, CellDiffOption::None);
        assert_eq!(overlay[(10, 1)].symbol(), " ");
        assert_eq!(overlay[(10, 1)].diff_option, CellDiffOption::None);
        assert_eq!(overlay[(11, 1)].symbol(), "↓");
        assert_eq!(overlay[(11, 1)].diff_option, CellDiffOption::None);
        assert_eq!(overlay[(9, 2)].symbol(), "中");
        assert_eq!(overlay[(9, 2)].diff_option, CellDiffOption::None);
        assert_eq!(overlay[(10, 2)].symbol(), " ");
        assert_eq!(overlay[(10, 2)].diff_option, CellDiffOption::Skip);
        assert_eq!(overlay[(11, 2)].symbol(), "↓");
        for y in body.top()..body.bottom() {
            for x in body.left()..body.right() {
                let cell = &overlay[(x, y)];
                if robotou_core::cells::width(cell.symbol()) > 1 {
                    assert!(x + 1 < body.right(), "wide lead at right edge");
                    assert_eq!(overlay[(x + 1, y)].diff_option, CellDiffOption::Skip);
                }
                if cell.diff_option == CellDiffOption::Skip {
                    assert!(x > body.left(), "continuation at left edge");
                    assert!(robotou_core::cells::width(overlay[(x - 1, y)].symbol()) > 1);
                }
            }
        }
        assert!(!base.diff(&overlay).is_empty());
    }

    #[test]
    fn dismissing_a_generation_cancels_its_running_provider() {
        struct CancelSource {
            started: Arc<(Mutex<bool>, Condvar)>,
            stopped: Mutex<Option<std::sync::mpsc::SyncSender<()>>>,
        }
        impl Source for CancelSource {
            fn candidates(
                &self,
                _: &Query,
                _: &Context,
                _: Instant,
                cancellation: &Cancellation,
            ) -> Result<Vec<Candidate>, ()> {
                let (started, changed) = &*self.started;
                *started.lock().unwrap() = true;
                changed.notify_all();
                while !cancellation.cancelled() {
                    thread::yield_now();
                }
                if let Some(stopped) = self.stopped.lock().unwrap().take() {
                    let _ = stopped.send(());
                }
                Err(())
            }
        }

        let started = Arc::new((Mutex::new(false), Condvar::new()));
        let (stopped, did_stop) = std::sync::mpsc::sync_channel(1);
        let source = Arc::new(CancelSource {
            started: Arc::clone(&started),
            stopped: Mutex::new(Some(stopped)),
        });
        let now = Instant::now();
        let mut engine =
            Engine::with_source_config(source, Duration::from_secs(30), Arc::new(move || now));
        let (_dir, context) = context("a");
        let (generation, _) = engine.request(context);
        wait_flag(&started);
        engine.cancel(generation);
        did_stop.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(engine.poll(generation).is_none());
    }

    #[test]
    fn stale_provider_generation_is_dropped() {
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let started = Arc::new((Mutex::new(false), Condvar::new()));
        let source = Arc::new(BlockingSource {
            gate: gate.clone(),
            calls: AtomicU64::new(0),
            started: Arc::clone(&started),
        });
        let now = Instant::now();
        let mut engine = Engine::with_source_config(
            source.clone(),
            Duration::from_secs(30),
            Arc::new(move || now),
        );
        let (_first_dir, first) = context("a");
        let (first_generation, _) = engine.request(first);
        wait_flag(&started);
        let (_second_dir, second) = context("b");
        let (second_generation, _) = engine.request(second);
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        let answer = wait_answer(&engine, second_generation).unwrap();
        assert_eq!(answer[0].value, "bnew");
        assert!(engine.poll(first_generation).is_none());
    }
}
