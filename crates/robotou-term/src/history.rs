//! Filtered, shell-confirmed terminal history. Raw shell history is never imported.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock, Weak};

use robotou_core::shell_integration::MAX_LINE_BYTES;
use serde::Serialize;
use sha2::{Digest as _, Sha256};

pub const MAX_ENTRIES: usize = 200;
pub const MAX_BYTES: usize = 256 * 1024;
const TOTAL_RING_BYTES: usize = 4 * 1024 * 1024;
const MAX_PATTERNS: usize = 64;
const MAX_PATTERN_BYTES: usize = 256;
const SERVICE_QUEUE: usize = 256;

#[cfg(test)]
pub(crate) static TEST_POLICY_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct WorkspaceIdentity {
    /// `local`, or a stable remote destination/profile identity.
    pub location: String,
    pub native_root: String,
    pub shell_family: String,
}

impl WorkspaceIdentity {
    pub fn local(root: &Path, shell_family: &str) -> Self {
        Self {
            location: "local".into(),
            native_root: root.to_string_lossy().into_owned(),
            shell_family: shell_family.into(),
        }
    }

    pub fn digest(&self) -> String {
        let bytes = serde_json::to_vec(self).expect("workspace identity is serializable");
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

#[derive(Clone)]
enum Atom {
    Literal(char),
    Any,
    Star,
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

#[derive(Clone)]
struct Glob {
    atoms: Vec<Atom>,
}

impl Glob {
    fn compile(pattern: &str) -> Result<Self, &'static str> {
        let chars: Vec<char> = pattern.chars().collect();
        let mut atoms = Vec::new();
        let mut at = 0;
        while at < chars.len() {
            match chars[at] {
                '*' => {
                    if !matches!(atoms.last(), Some(Atom::Star)) {
                        atoms.push(Atom::Star);
                    }
                    at += 1;
                }
                '?' => {
                    atoms.push(Atom::Any);
                    at += 1;
                }
                '\\' => {
                    let Some(&escaped) = chars.get(at + 1) else {
                        return Err("trailing escape");
                    };
                    atoms.push(Atom::Literal(escaped));
                    at += 2;
                }
                '[' => {
                    let (class, next) = compile_class(&chars, at)?;
                    atoms.push(class);
                    at = next;
                }
                literal => {
                    atoms.push(Atom::Literal(literal));
                    at += 1;
                }
            }
        }
        Ok(Self { atoms })
    }

    /// Whole-line glob matching. The bounded pattern and line caps bound worst-case work to
    /// `O(pattern_atoms * text_chars)`.
    fn matches(&self, text: &str) -> bool {
        let text: Vec<char> = text.chars().collect();
        let (mut pi, mut ti) = (0usize, 0usize);
        let (mut star, mut star_text) = (None, 0usize);
        while ti < text.len() {
            if self
                .atoms
                .get(pi)
                .is_some_and(|atom| atom_matches(atom, text[ti]))
            {
                pi += 1;
                ti += 1;
            } else if matches!(self.atoms.get(pi), Some(Atom::Star)) {
                star = Some(pi);
                pi += 1;
                star_text = ti;
            } else if let Some(star_at) = star {
                star_text += 1;
                ti = star_text;
                pi = star_at + 1;
            } else {
                return false;
            }
        }
        while matches!(self.atoms.get(pi), Some(Atom::Star)) {
            pi += 1;
        }
        pi == self.atoms.len()
    }
}

fn compile_class(chars: &[char], start: usize) -> Result<(Atom, usize), &'static str> {
    let mut at = start + 1;
    let negated = matches!(chars.get(at), Some('!' | '^'));
    at += usize::from(negated);
    let mut values: Vec<(char, bool)> = Vec::new();
    while let Some(&value) = chars.get(at) {
        if value == ']' && !values.is_empty() {
            let mut ranges = Vec::new();
            let mut item = 0;
            while item < values.len() {
                if item + 2 < values.len() && values[item + 1] == ('-', false) {
                    if values[item].0 > values[item + 2].0 {
                        return Err("reversed character range");
                    }
                    ranges.push((values[item].0, values[item + 2].0));
                    item += 3;
                } else {
                    ranges.push((values[item].0, values[item].0));
                    item += 1;
                }
            }
            return Ok((Atom::Class { negated, ranges }, at + 1));
        }
        if value == '[' && chars.get(at + 1) == Some(&':') {
            return Err("POSIX character classes are unsupported");
        }
        if value == '\\' {
            let Some(&escaped) = chars.get(at + 1) else {
                return Err("trailing escape");
            };
            values.push((escaped, true));
            at += 2;
        } else {
            values.push((value, false));
            at += 1;
        }
    }
    Err("unterminated character class")
}

fn atom_matches(atom: &Atom, value: char) -> bool {
    match atom {
        Atom::Literal(expected) => *expected == value,
        Atom::Any => true,
        Atom::Star => false,
        Atom::Class { negated, ranges } => {
            ranges.iter().any(|(lo, hi)| *lo <= value && value <= *hi) != *negated
        }
    }
}

#[derive(Clone)]
struct Policy {
    enabled: bool,
    version: u64,
    source: Vec<String>,
    excludes: Vec<Glob>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            enabled: true,
            version: 1,
            source: Vec::new(),
            excludes: Vec::new(),
        }
    }
}

static POLICY: OnceLock<RwLock<Arc<Policy>>> = OnceLock::new();
static SCRUB_PENDING: AtomicBool = AtomicBool::new(false);

fn policy_lock() -> &'static RwLock<Arc<Policy>> {
    POLICY.get_or_init(|| RwLock::new(Arc::new(Policy::default())))
}

fn policy() -> Arc<Policy> {
    Arc::clone(&policy_lock().read().unwrap_or_else(PoisonError::into_inner))
}

pub fn policy_values() -> (bool, Vec<String>, u64) {
    let policy = policy();
    (policy.enabled, policy.source.clone(), policy.version)
}

pub fn validate_patterns(patterns: &[String]) -> Result<(), String> {
    if patterns.len() > MAX_PATTERNS {
        return Err(robotou_core::t!(
            "terminal.history_exclude allows at most 64 patterns"
        ));
    }
    for pattern in patterns {
        if pattern.len() > MAX_PATTERN_BYTES {
            return Err(robotou_core::t!(
                "terminal.history_exclude patterns may be at most 256 bytes"
            ));
        }
        if pattern.chars().any(char::is_control) {
            return Err(robotou_core::t!(
                "terminal.history_exclude entries must be single-line patterns"
            ));
        }
        if let Err(reason) = Glob::compile(pattern) {
            let reason = match reason {
                "trailing escape" => robotou_core::t!("trailing escape"),
                "POSIX character classes are unsupported" => {
                    robotou_core::t!("POSIX character classes are unsupported")
                }
                "reversed character range" => robotou_core::t!("reversed character range"),
                "unterminated character class" => {
                    robotou_core::t!("unterminated character class")
                }
                _ => robotou_core::t!("invalid pattern"),
            };
            return Err(robotou_core::t!(
                "invalid terminal history exclusion pattern: {reason}",
                reason
            ));
        }
    }
    Ok(())
}

/// Installs startup policy without touching history files.
pub fn install_initial_policy(enabled: bool, patterns: Vec<String>) -> Result<u64, String> {
    if let Some(data_dir) = robotou_core::config::data_dir() {
        register_history_directory(&data_dir);
    }
    validate_patterns(&patterns)?;
    let excludes = patterns
        .iter()
        .map(|pattern| Glob::compile(pattern).expect("validated glob"))
        .collect();
    let mut live = policy_lock()
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let version = live.version;
    *live = Arc::new(Policy {
        enabled,
        version,
        source: patterns,
        excludes,
    });
    Ok(version)
}

/// Updates the one process-wide live policy before notifying the ordered history service.
pub fn configure_policy(enabled: bool, patterns: Vec<String>) -> Result<u64, String> {
    validate_patterns(&patterns)?;
    let excludes = patterns
        .iter()
        .map(|pattern| Glob::compile(pattern).expect("validated glob"))
        .collect();
    let (version, exclusions_changed, enabled_changed) = {
        let mut live = policy_lock()
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let exclusions_changed = live.source != patterns;
        let enabled_changed = live.enabled != enabled;
        let version = if exclusions_changed || enabled_changed {
            live.version.wrapping_add(1).max(1)
        } else {
            live.version
        };
        *live = Arc::new(Policy {
            enabled,
            version,
            source: patterns,
            excludes,
        });
        (version, exclusions_changed, enabled_changed)
    };
    if exclusions_changed {
        SCRUB_PENDING.store(true, Ordering::Release);
        if enabled {
            service().control(Operation::PolicyChanged { version });
        }
    } else if enabled_changed && !enabled {
        service().control(Operation::PolicyOff { version });
    } else if enabled_changed && enabled && SCRUB_PENDING.load(Ordering::Acquire) {
        service().control(Operation::PolicyChanged { version });
    }
    Ok(version)
}

#[derive(Default)]
struct Ring {
    entries: VecDeque<String>,
    bytes: usize,
    loaded: bool,
    signature: Option<FileSignature>,
}

#[derive(Serialize, serde::Deserialize)]
struct HistoryFile {
    generation: u64,
    entries: Vec<String>,
}

pub struct WorkspaceHistory {
    path: PathBuf,
    ring: Mutex<Ring>,
    generation: AtomicU64,
    disk_generation: AtomicU64,
    load_generation: AtomicU64,
    last_access: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileSignature {
    len: u64,
    modified: Option<std::time::SystemTime>,
    inode: u64,
}

static STORES: OnceLock<Mutex<HashMap<String, Weak<WorkspaceHistory>>>> = OnceLock::new();
static HISTORY_DIRS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
static ACCESS_CLOCK: AtomicU64 = AtomicU64::new(1);

fn stores() -> &'static Mutex<HashMap<String, Weak<WorkspaceHistory>>> {
    STORES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn history_dirs() -> &'static Mutex<HashSet<PathBuf>> {
    HISTORY_DIRS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Registers the configured location for later exclusion scrubs, without touching the filesystem.
pub fn register_history_directory(data_dir: &Path) {
    lock(history_dirs()).insert(data_dir.join("terminal-history"));
}

fn lock<T>(value: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    value.lock().unwrap_or_else(PoisonError::into_inner)
}

impl WorkspaceHistory {
    /// Opens a store only after the caller has observed a live eligible Bash prompt.
    pub fn open(data_dir: &Path, identity: WorkspaceIdentity) -> Arc<Self> {
        let id = identity.digest();
        register_history_directory(data_dir);
        let (store, created) = {
            let mut registry = lock(stores());
            if let Some(existing) = registry.get(&id).and_then(Weak::upgrade) {
                (existing, false)
            } else {
                let store = Arc::new(Self {
                    path: data_dir.join("terminal-history").join(format!("{id}.json")),
                    ring: Mutex::new(Ring::default()),
                    generation: AtomicU64::new(0),
                    disk_generation: AtomicU64::new(0),
                    load_generation: AtomicU64::new(1),
                    last_access: AtomicU64::new(ACCESS_CLOCK.fetch_add(1, Ordering::Relaxed)),
                });
                registry.insert(id, Arc::downgrade(&store));
                (store, true)
            }
        };
        store.touch();
        if created {
            service().data(Operation::Load {
                store: Arc::clone(&store),
                generation: store.generation.load(Ordering::Acquire),
                load_generation: store.load_generation.load(Ordering::Acquire),
                policy_version: policy().version,
            });
        }
        store
    }

    pub fn entries(&self) -> Vec<String> {
        self.touch();
        lock(&self.ring).entries.iter().cloned().collect()
    }

    /// The newest live-policy-eligible entry that extends this exact, non-empty prefix.
    pub fn newest_extension(&self, prefix: &str) -> Option<String> {
        if prefix.is_empty() {
            return None;
        }
        self.touch();
        loop {
            // Take the policy before the ring lock. The service can replace a ring after taking
            // file locks, so suggestion lookup must never establish the opposite lock order.
            let live = policy();
            let suffix = lock(&self.ring)
                .entries
                .iter()
                .find(|entry| {
                    entry.len() > prefix.len()
                        && entry.starts_with(prefix)
                        && eligible_under(entry, &live)
                })
                .map(|entry| entry[prefix.len()..].to_string());
            // Linearize the decision against a policy version. If policy changed while the ring
            // was inspected, retry every candidate under the replacement policy.
            if policy().version == live.version {
                return suffix;
            }
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn disk_generation(&self) -> u64 {
        self.disk_generation.load(Ordering::Acquire)
    }

    /// Admission happens synchronously; all disk work is owned by the single service thread.
    pub fn commit(self: &Arc<Self>, line: String, generation: u64, disk_generation: u64) -> bool {
        if generation != self.generation() || !eligible(&line) {
            return false;
        }
        service().data(Operation::Commit {
            store: Arc::clone(self),
            line,
            generation,
            disk_generation,
            policy_version: policy().version,
        })
    }

    pub fn clear(self: &Arc<Self>) {
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.load_generation.fetch_add(1, Ordering::AcqRel);
        clear_ring(self);
        service().control(Operation::Clear {
            store: Arc::clone(self),
            generation,
        });
    }

    /// At most once per prompt, ask the service to refresh when another process changed the file.
    pub fn refresh(self: &Arc<Self>) {
        self.touch();
        service().data(Operation::Refresh {
            store: Arc::clone(self),
            generation: self.generation(),
            load_generation: self.load_generation.load(Ordering::Acquire),
            policy_version: policy().version,
        });
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(test)]
    pub(crate) fn seed_for_test(&self, entries: &[&str]) {
        wait_service();
        self.load_generation.fetch_add(1, Ordering::AcqRel);
        set_ring(
            self,
            entries.iter().map(|entry| (*entry).to_string()).collect(),
        );
    }

    fn touch(&self) {
        self.last_access.store(
            ACCESS_CLOCK.fetch_add(1, Ordering::Relaxed),
            Ordering::Relaxed,
        );
    }
}

pub fn clear_identity(data_dir: &Path, identity: WorkspaceIdentity) {
    let id = identity.digest();
    let store = { lock(stores()).get(&id).and_then(Weak::upgrade) };
    if let Some(store) = store {
        store.clear();
        return;
    }
    service().control(Operation::ClearPath {
        path: data_dir.join("terminal-history").join(format!("{id}.json")),
    });
}

pub fn clear_all(data_dir: &Path) {
    let active: Vec<_> = lock(stores()).values().filter_map(Weak::upgrade).collect();
    for store in &active {
        store.generation.fetch_add(1, Ordering::AcqRel);
        store.load_generation.fetch_add(1, Ordering::AcqRel);
        clear_ring(store);
    }
    service().control(Operation::ClearAll {
        dir: data_dir.join("terminal-history"),
    });
}

pub fn drop_all_rings() {
    for store in lock(stores()).values().filter_map(Weak::upgrade) {
        store.load_generation.fetch_add(1, Ordering::AcqRel);
        clear_ring(&store);
    }
}

fn clear_ring(store: &WorkspaceHistory) {
    let mut ring = lock(&store.ring);
    ring.entries.clear();
    ring.bytes = 0;
    ring.loaded = false;
    ring.signature = None;
}

fn insert(ring: &mut Ring, line: String) {
    if let Some(at) = ring.entries.iter().position(|entry| entry == &line) {
        if let Some(old) = ring.entries.remove(at) {
            ring.bytes = ring.bytes.saturating_sub(old.len());
        }
    }
    ring.bytes = ring.bytes.saturating_add(line.len());
    ring.entries.push_front(line);
    while ring.entries.len() > MAX_ENTRIES || ring.bytes > MAX_BYTES {
        let Some(old) = ring.entries.pop_back() else {
            break;
        };
        ring.bytes = ring.bytes.saturating_sub(old.len());
    }
}

struct Word {
    text: String,
    expanded: bool,
}

enum Lexeme {
    Word(Word),
    Redirection,
    Boundary,
}

/// The sole privacy filter used for candidates, rings, loaded data and persistence.
pub fn eligible(line: &str) -> bool {
    let policy = policy();
    eligible_under(line, &policy)
}

fn eligible_under(line: &str, policy: &Policy) -> bool {
    if !policy.enabled
        || line.is_empty()
        || line.len() > MAX_LINE_BYTES
        || line.starts_with(char::is_whitespace)
        || line.chars().any(char::is_control)
        || policy.excludes.iter().any(|pattern| pattern.matches(line))
    {
        return false;
    }
    let Some(lexemes) = lex(line) else {
        return false;
    };
    let mut command = Vec::new();
    let mut saw_command = false;
    let mut skip_redirection_target = false;
    for lexeme in lexemes.into_iter().chain([Lexeme::Boundary]) {
        match lexeme {
            Lexeme::Redirection => skip_redirection_target = true,
            Lexeme::Word(_word) if skip_redirection_target => skip_redirection_target = false,
            Lexeme::Word(word) => command.push(word),
            Lexeme::Boundary => {
                if skip_redirection_target {
                    return false;
                }
                if command.is_empty() {
                    continue;
                }
                if !simple_command_eligible(&command) {
                    return false;
                }
                saw_command = true;
                command.clear();
            }
        }
    }
    saw_command
}

fn lex(line: &str) -> Option<Vec<Lexeme>> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        if chars[at].is_whitespace() {
            at += 1;
            continue;
        }
        let redirection_start = if chars[at].is_ascii_digit() {
            let mut next = at;
            while chars.get(next).is_some_and(char::is_ascii_digit) {
                next += 1;
            }
            matches!(chars.get(next), Some('>' | '<')).then_some(next)
        } else if matches!(chars[at], '>' | '<')
            || (chars[at] == '&' && chars.get(at + 1) == Some(&'>'))
        {
            Some(at)
        } else {
            None
        };
        if let Some(operator) = redirection_start {
            at = operator;
            if chars.get(at..at + 2) == Some(&['<', '<']) {
                if chars.get(at + 2) == Some(&'<') {
                    at += 3;
                } else {
                    return None;
                }
            } else if chars.get(at..at + 2) == Some(&['&', '>'])
                || chars.get(at..at + 2) == Some(&['>', '&'])
                || chars.get(at..at + 2) == Some(&['>', '|'])
                || chars.get(at..at + 2) == Some(&['>', '>'])
                || chars.get(at..at + 2) == Some(&['<', '>'])
            {
                at += 2;
            } else {
                at += 1;
            }
            out.push(Lexeme::Redirection);
            continue;
        }
        if matches!(chars[at], ';' | '|' | '&' | '(' | ')' | '{' | '}') {
            let first = chars[at];
            at += 1;
            if matches!(first, '|' | '&') && chars.get(at) == Some(&first) {
                at += 1;
            }
            out.push(Lexeme::Boundary);
            continue;
        }
        let mut text = String::new();
        let mut expanded = false;
        let mut quote = None;
        while at < chars.len() {
            let c = chars[at];
            if quote.is_none()
                && (c.is_whitespace()
                    || matches!(c, ';' | '|' | '&' | '(' | ')' | '{' | '}' | '>' | '<'))
            {
                break;
            }
            match quote {
                Some('\'') => {
                    if c == '\'' {
                        quote = None;
                    } else {
                        text.push(c);
                    }
                    at += 1;
                }
                Some('"') => {
                    if c == '"' {
                        quote = None;
                        at += 1;
                    } else if c == '\\' {
                        let escaped = *chars.get(at + 1)?;
                        text.push(escaped);
                        at += 2;
                    } else {
                        expanded |= matches!(c, '$' | '`');
                        text.push(c);
                        at += 1;
                    }
                }
                None => match c {
                    '\'' | '"' => {
                        quote = Some(c);
                        at += 1;
                    }
                    '\\' => {
                        text.push(*chars.get(at + 1)?);
                        at += 2;
                    }
                    '$' | '`' => {
                        expanded = true;
                        text.push(c);
                        at += 1;
                    }
                    '*' | '?' | '[' => {
                        expanded = true;
                        text.push(c);
                        at += 1;
                    }
                    _ => {
                        text.push(c);
                        at += 1;
                    }
                },
                _ => unreachable!(),
            }
        }
        if quote.is_some() || text.is_empty() {
            return None;
        }
        out.push(Lexeme::Word(Word { text, expanded }));
    }
    Some(out)
}

fn simple_command_eligible(words: &[Word]) -> bool {
    if words
        .iter()
        .any(|word| word.expanded || secret_token(&word.text))
    {
        return false;
    }
    let mut at = 0;
    loop {
        if words.get(at).is_some_and(|word| assignment(&word.text)) {
            if secret_assignment(&words[at].text) {
                return false;
            }
            at += 1;
            continue;
        }
        let Some(word) = words.get(at) else {
            return false;
        };
        match word.text.as_str() {
            "!" | "if" | "then" | "elif" | "else" | "while" | "until" | "do" | "{" => {
                at += 1;
            }
            "time" => {
                at += 1;
                if words.get(at).is_some_and(|word| word.text == "-p") {
                    at += 1;
                }
            }
            "coproc" => return false,
            _ => break,
        }
    }
    let Some(command_at) = unwrap_command(words, at) else {
        return false;
    };
    let command = &words[command_at];
    if command.expanded {
        return false;
    }
    let basename = command.text.rsplit('/').next().unwrap_or(&command.text);
    let lower = basename.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "sudo" | "su" | "doas" | "pkexec" | "run0" | "eval" | "read"
    ) {
        return false;
    }
    if matches!(
        lower.as_str(),
        "sh" | "bash" | "dash" | "zsh" | "ksh" | "mksh" | "fish" | "pwsh" | "powershell"
    ) && words[command_at + 1..].iter().any(|word| {
        word.text == "--command"
            || word.text.starts_with("--command=")
            || (word.text.starts_with('-')
                && !word.text.starts_with("--")
                && word.text[1..].contains('c'))
    }) {
        return false;
    }
    true
}

fn unwrap_command(words: &[Word], mut at: usize) -> Option<usize> {
    loop {
        let word = words.get(at)?;
        if word.expanded {
            return None;
        }
        let command = word
            .text
            .rsplit('/')
            .next()
            .unwrap_or(&word.text)
            .to_ascii_lowercase();
        at += 1;
        match command.as_str() {
            "env" => {
                loop {
                    let value = &words.get(at)?.text;
                    if value == "--" {
                        at += 1;
                        break;
                    }
                    if matches!(value.as_str(), "-S" | "--split-string")
                        || value.starts_with("--split-string=")
                    {
                        return None;
                    }
                    if matches!(value.as_str(), "-u" | "-C" | "--unset" | "--chdir") {
                        at += 2;
                    } else if value.starts_with("--unset=")
                        || value.starts_with("--chdir=")
                        || value == "-i"
                        || value == "--ignore-environment"
                    {
                        at += 1;
                    } else if value.starts_with('-') {
                        return None;
                    } else {
                        break;
                    }
                }
                while words.get(at).is_some_and(|word| assignment(&word.text)) {
                    if secret_assignment(&words[at].text) {
                        return None;
                    }
                    at += 1;
                }
            }
            "command" => {
                while words
                    .get(at)
                    .is_some_and(|word| matches!(word.text.as_str(), "-p" | "--"))
                {
                    at += 1;
                }
            }
            "builtin" | "nohup" => {
                while words.get(at).is_some_and(|word| word.text == "--") {
                    at += 1;
                }
            }
            "exec" => {
                while let Some(value) = words.get(at).map(|word| word.text.as_str()) {
                    match value {
                        "-a" => at += 2,
                        "-c" | "-l" => at += 1,
                        "--" => {
                            at += 1;
                            break;
                        }
                        value if value.starts_with('-') => return None,
                        _ => break,
                    }
                }
            }
            "nice" => skip_options_with_operand(words, &mut at, &["-n", "--adjustment"])?,
            "time" => {
                while words
                    .get(at)
                    .is_some_and(|word| matches!(word.text.as_str(), "-p" | "--"))
                {
                    at += 1;
                }
            }
            "timeout" => {
                skip_options_with_operand(
                    words,
                    &mut at,
                    &["-k", "--kill-after", "-s", "--signal"],
                )?;
                at += usize::from(words.get(at).is_some());
            }
            "stdbuf" => skip_options_with_operand(
                words,
                &mut at,
                &["-i", "--input", "-o", "--output", "-e", "--error"],
            )?,
            "ionice" => {
                let mut no_command = false;
                while let Some(value) = words.get(at).map(|word| word.text.as_str()) {
                    match value {
                        "--" => {
                            at += 1;
                            break;
                        }
                        "-c" | "--class" | "-n" | "--classdata" => at += 2,
                        value
                            if value.starts_with("--class=")
                                || value.starts_with("--classdata=") =>
                        {
                            at += 1
                        }
                        "-t" | "--ignore" => at += 1,
                        "-p" | "-P" | "--pid" | "--pgid" => {
                            no_command = true;
                            at += 2;
                        }
                        value if value.starts_with('-') => return None,
                        _ => break,
                    }
                }
                if no_command {
                    return None;
                }
            }
            "chrt" => {
                let mut no_command = false;
                while let Some(value) = words.get(at).map(|word| word.text.as_str()) {
                    match value {
                        "--" => {
                            at += 1;
                            break;
                        }
                        "-b" | "-d" | "-f" | "-i" | "-o" | "-r" | "--batch" | "--deadline"
                        | "--fifo" | "--idle" | "--other" | "--rr" => at += 1,
                        "-T" | "-P" | "-D" | "--sched-runtime" | "--sched-period"
                        | "--sched-deadline" => at += 2,
                        "-p" | "--pid" => {
                            no_command = true;
                            at += 1;
                        }
                        value if value.starts_with('-') => return None,
                        _ => break,
                    }
                }
                if no_command {
                    return None;
                }
                at += 1;
            }
            "taskset" => {
                let mut no_command = false;
                while let Some(value) = words.get(at).map(|word| word.text.as_str()) {
                    match value {
                        "--" => {
                            at += 1;
                            break;
                        }
                        "-a" | "--all-tasks" | "-c" | "--cpu-list" => at += 1,
                        "-p" | "--pid" => {
                            no_command = true;
                            at += 1;
                        }
                        value if value.starts_with('-') => return None,
                        _ => break,
                    }
                }
                if no_command {
                    return None;
                }
                at += 1;
            }
            _ => return Some(at - 1),
        }
    }
}

fn skip_options_with_operand(words: &[Word], at: &mut usize, operand: &[&str]) -> Option<()> {
    while let Some(value) = words.get(*at).map(|word| word.text.as_str()) {
        if value == "--" {
            *at += 1;
            break;
        }
        if operand.contains(&value) {
            *at += 2;
        } else if operand
            .iter()
            .any(|option| value.starts_with(&format!("{option}=")))
            || (value.starts_with("-n") && value.len() > 2)
            || matches!(
                value,
                "-p" | "--foreground" | "--preserve-status" | "--verbose"
            )
        {
            *at += 1;
        } else if value.starts_with('-') {
            return None;
        } else {
            break;
        }
    }
    Some(())
}

fn assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

fn secret_assignment(word: &str) -> bool {
    word.split_once('=')
        .is_some_and(|(name, _)| secret_name(name))
}

fn secret_name(value: &str) -> bool {
    let lower = value.to_ascii_lowercase().replace('-', "_");
    [
        "password",
        "passwd",
        "credential",
        "token",
        "secret",
        "authorization",
        "cookie",
        "private_key",
        "id_rsa",
        "api_key",
        "apikey",
        "access_key",
    ]
    .iter()
    .any(|name| lower.contains(name))
}

fn secret_token(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    if assignment(token) && secret_assignment(token) {
        return true;
    }
    if lower.starts_with("-p") && lower.len() > 2 {
        return true;
    }
    let option = lower
        .split_once('=')
        .map_or(lower.as_str(), |(name, _)| name);
    matches!(
        option,
        "--password"
            | "--passwd"
            | "--credential"
            | "--token"
            | "--secret"
            | "--authorization"
            | "--cookie"
            | "--private-key"
            | "--api-key"
            | "--access-key"
    )
}

enum Operation {
    Load {
        store: Arc<WorkspaceHistory>,
        generation: u64,
        load_generation: u64,
        policy_version: u64,
    },
    Refresh {
        store: Arc<WorkspaceHistory>,
        generation: u64,
        load_generation: u64,
        policy_version: u64,
    },
    Commit {
        store: Arc<WorkspaceHistory>,
        line: String,
        generation: u64,
        disk_generation: u64,
        policy_version: u64,
    },
    Clear {
        store: Arc<WorkspaceHistory>,
        generation: u64,
    },
    ClearPath {
        path: PathBuf,
    },
    ClearAll {
        dir: PathBuf,
    },
    PolicyChanged {
        version: u64,
    },
    PolicyOff {
        version: u64,
    },
    #[cfg(test)]
    Barrier(mpsc::Sender<()>),
}

#[derive(Default)]
struct ServiceQueues {
    control: VecDeque<Operation>,
    data: VecDeque<Operation>,
}

struct Service {
    queues: Arc<Mutex<ServiceQueues>>,
    wake: Sender<()>,
}

impl Service {
    fn control(&self, operation: Operation) {
        lock(&self.queues).control.push_back(operation);
        let _ = self.wake.send(());
    }

    fn data(&self, operation: Operation) -> bool {
        let accepted = {
            let mut queues = lock(&self.queues);
            if queues.data.len() >= SERVICE_QUEUE {
                false
            } else {
                queues.data.push_back(operation);
                true
            }
        };
        if accepted {
            let _ = self.wake.send(());
        } else {
            tracing::debug!("terminal history data operation dropped because the queue is full");
        }
        accepted
    }
}

static SERVICE: OnceLock<Service> = OnceLock::new();

fn service() -> &'static Service {
    SERVICE.get_or_init(|| {
        let queues = Arc::new(Mutex::new(ServiceQueues::default()));
        let (wake, wake_rx) = mpsc::channel();
        let worker_queues = Arc::clone(&queues);
        std::thread::Builder::new()
            .name("robotou-history".into())
            .spawn(move || history_service(worker_queues, wake_rx))
            .expect("history service thread");
        Service { queues, wake }
    })
}

fn history_service(queues: Arc<Mutex<ServiceQueues>>, wake: Receiver<()>) {
    while wake.recv().is_ok() {
        loop {
            let operation = {
                let mut queues = lock(&queues);
                queues
                    .control
                    .pop_front()
                    .or_else(|| queues.data.pop_front())
            };
            let Some(operation) = operation else {
                break;
            };
            run_operation(operation);
            enforce_ring_budget();
        }
    }
}

fn run_operation(operation: Operation) {
    match operation {
        Operation::Load {
            store,
            generation,
            load_generation,
            policy_version,
        } => {
            load_store(&store, generation, load_generation, policy_version, false);
        }
        Operation::Refresh {
            store,
            generation,
            load_generation,
            policy_version,
        } => {
            load_store(&store, generation, load_generation, policy_version, true);
        }
        Operation::Commit {
            store,
            line,
            generation,
            disk_generation,
            policy_version,
        } => {
            if store.generation() != generation || policy().version != policy_version {
                return;
            }
            if let Ok(Some((file_generation, entries))) =
                commit_locked(&store.path, line, disk_generation)
            {
                if store.generation() == generation && policy().version == policy_version {
                    store
                        .disk_generation
                        .store(file_generation, Ordering::Release);
                    set_ring(&store, entries);
                }
            }
        }
        Operation::Clear { store, generation } => {
            if store.generation() == generation {
                if let Ok(file_generation) = clear_locked(&store.path) {
                    store
                        .disk_generation
                        .store(file_generation, Ordering::Release);
                    clear_ring(&store);
                }
            }
        }
        Operation::ClearPath { path } => {
            let _ = clear_locked(&path);
        }
        Operation::ClearAll { dir } => clear_all_locked(&dir),
        Operation::PolicyOff { version } => {
            if policy().version == version {
                for store in lock(stores()).values().filter_map(Weak::upgrade) {
                    clear_ring(&store);
                }
            }
        }
        Operation::PolicyChanged { version } => policy_scan(version),
        #[cfg(test)]
        Operation::Barrier(done) => {
            let _ = done.send(());
        }
    }
}

fn load_store(
    store: &Arc<WorkspaceHistory>,
    generation: u64,
    load_generation: u64,
    policy_version: u64,
    refresh_only: bool,
) {
    let current = policy();
    if !current.enabled
        || current.version != policy_version
        || store.generation() != generation
        || store.load_generation.load(Ordering::Acquire) != load_generation
    {
        return;
    }
    if refresh_only && lock(&store.ring).signature == file_signature(&store.path) {
        return;
    }
    let Ok(loaded) = read_locked(&store.path, &current) else {
        return;
    };
    let (disk_generation, entries) = match loaded {
        Loaded::Valid {
            generation,
            entries,
        } => (generation, entries),
        Loaded::Missing | Loaded::Invalid => (store.disk_generation(), Vec::new()),
    };
    if store.generation() == generation
        && store.load_generation.load(Ordering::Acquire) == load_generation
        && policy().version == policy_version
    {
        store
            .disk_generation
            .store(disk_generation, Ordering::Release);
        set_ring(store, entries);
    }
}

fn policy_scan(mut version: u64) {
    'restart: loop {
        let current = policy();
        if current.version != version || !current.enabled {
            return;
        }
        let active: Vec<_> = lock(stores()).values().filter_map(Weak::upgrade).collect();
        let active_paths: HashMap<PathBuf, Arc<WorkspaceHistory>> = active
            .iter()
            .map(|store| (store.path.clone(), Arc::clone(store)))
            .collect();
        let dirs: Vec<_> = lock(history_dirs()).iter().cloned().collect();
        for dir in dirs {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let live = policy();
                if live.version != version {
                    version = live.version;
                    continue 'restart;
                }
                let path = entry.path();
                if path.extension().is_none_or(|extension| extension != "json") {
                    continue;
                }
                if let Ok(Some((disk_generation, filtered))) = filter_locked(&path, version) {
                    if policy().version != version {
                        version = policy().version;
                        continue 'restart;
                    }
                    if let Some(store) = active_paths.get(&path) {
                        store
                            .disk_generation
                            .store(disk_generation, Ordering::Release);
                        set_ring(store, filtered);
                    }
                }
            }
        }
        let live = policy_lock().read().unwrap_or_else(PoisonError::into_inner);
        if live.enabled && live.version == version {
            SCRUB_PENDING.store(false, Ordering::Release);
        }
        return;
    }
}

fn ring_from(entries: impl IntoIterator<Item = String>) -> Ring {
    let mut entries: Vec<String> = entries.into_iter().collect();
    let mut ring = Ring::default();
    for entry in entries.drain(..).rev() {
        insert(&mut ring, entry);
    }
    ring
}

fn set_ring(store: &WorkspaceHistory, entries: Vec<String>) {
    let mut ring = ring_from(entries);
    ring.loaded = true;
    ring.signature = file_signature(&store.path);
    *lock(&store.ring) = ring;
    store.touch();
}

fn enforce_ring_budget() {
    let mut active: Vec<_> = lock(stores()).values().filter_map(Weak::upgrade).collect();
    active.sort_by_key(|store| store.last_access.load(Ordering::Relaxed));
    let mut total: usize = active.iter().map(|store| lock(&store.ring).bytes).sum();
    for store in active {
        if total <= TOTAL_RING_BYTES {
            break;
        }
        let mut ring = lock(&store.ring);
        total = total.saturating_sub(ring.bytes);
        ring.entries.clear();
        ring.bytes = 0;
        ring.loaded = false;
    }
}

fn with_file_lock<T>(path: &Path, work: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("history has no parent"))?;
    fs::create_dir_all(parent)?;
    set_private_dir(parent)?;
    let lock_path = path.with_extension("lock");
    let lock_file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    lock_file.lock()?;
    let result = work();
    let _ = lock_file.unlock();
    result
}

enum Loaded {
    Missing,
    Valid {
        generation: u64,
        entries: Vec<String>,
    },
    Invalid,
}

fn read_locked(path: &Path, policy: &Policy) -> io::Result<Loaded> {
    // Reading never creates the history directory or its lock: a missing file is empty.
    if !path.exists() {
        return Ok(Loaded::Missing);
    }
    with_file_lock(path, || Ok(load_entries(path, policy)))
}

fn load_entries(path: &Path, policy: &Policy) -> Loaded {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Loaded::Missing,
        Err(_) => return Loaded::Invalid,
    };
    if metadata.len() > (MAX_BYTES * 2) as u64 {
        return Loaded::Invalid;
    }
    let Ok(bytes) = fs::read(path) else {
        return Loaded::Invalid;
    };
    let Ok(file) = serde_json::from_slice::<HistoryFile>(&bytes) else {
        return Loaded::Invalid;
    };
    let mut ring = Ring::default();
    for entry in file.entries.into_iter().rev() {
        if eligible_under(&entry, policy) {
            insert(&mut ring, entry);
        }
    }
    Loaded::Valid {
        generation: file.generation,
        entries: ring.entries.into(),
    }
}

fn commit_locked(
    path: &Path,
    line: String,
    candidate_generation: u64,
) -> io::Result<Option<(u64, Vec<String>)>> {
    with_file_lock(path, || loop {
        let live = policy();
        if !live.enabled || !eligible_under(&line, &live) {
            return Ok(None);
        }
        let (generation, entries) = match load_entries(path, &live) {
            Loaded::Valid {
                generation,
                entries,
            } => (generation, entries),
            Loaded::Missing | Loaded::Invalid => (candidate_generation, Vec::new()),
        };
        if candidate_generation < generation {
            return Ok(None);
        }
        let mut ring = ring_from(entries);
        insert(&mut ring, line.clone());
        let entries: Vec<String> = ring.entries.into();
        if write_entries_if_current(path, generation, &entries, live.version)? {
            return Ok(Some((generation, entries)));
        }
    })
}

fn filter_locked(path: &Path, version: u64) -> io::Result<Option<(u64, Vec<String>)>> {
    // Nothing to scrub, and no directory or lock to create, when the file does not exist.
    if !path.exists() {
        return Ok(None);
    }
    with_file_lock(path, || {
        let live = policy();
        if !live.enabled || live.version != version {
            return Ok(None);
        }
        let Loaded::Valid {
            generation,
            entries,
        } = load_entries(path, &live)
        else {
            return Ok(None);
        };
        if write_entries_if_current(path, generation, &entries, live.version)? {
            Ok(Some((generation, entries)))
        } else {
            Ok(None)
        }
    })
}

fn clear_locked(path: &Path) -> io::Result<u64> {
    with_file_lock(path, || {
        let current = match load_entries(path, &policy()) {
            Loaded::Valid { generation, .. } => generation,
            Loaded::Missing | Loaded::Invalid => 0,
        };
        let generation = current.wrapping_add(1).max(1);
        write_entries(path, generation, &[])?;
        Ok(generation)
    })
}

fn clear_all_locked(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            let _ = clear_locked(&path);
        }
    }
}

fn write_entries_if_current(
    path: &Path,
    generation: u64,
    entries: &[String],
    version: u64,
) -> io::Result<bool> {
    write_entries_inner(path, generation, entries, Some(version))
}

fn write_entries(path: &Path, generation: u64, entries: &[String]) -> io::Result<()> {
    write_entries_inner(path, generation, entries, None).map(drop)
}

fn write_entries_inner(
    path: &Path,
    generation: u64,
    entries: &[String],
    expected_version: Option<u64>,
) -> io::Result<bool> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("history has no parent"))?;
    fs::create_dir_all(parent)?;
    set_private_dir(parent)?;
    let mut bounded = entries.to_vec();
    let bytes = loop {
        let bytes = serde_json::to_vec(&HistoryFile {
            generation,
            entries: bounded.clone(),
        })
        .map_err(io::Error::other)?;
        if bytes.len() <= MAX_BYTES {
            break bytes;
        }
        if bounded.pop().is_none() {
            return Err(io::Error::other("history snapshot exceeds its cap"));
        }
    };
    let mut random = [0u8; 8];
    getrandom::getrandom(&mut random).map_err(|error| io::Error::other(error.to_string()))?;
    let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let temp = path.with_extension(format!("tmp-{}-{suffix}", std::process::id()));
    let result = (|| {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        if let Some(expected) = expected_version {
            let live = policy();
            if !live.enabled || live.version != expected {
                return Ok(false);
            }
        }
        fs::rename(&temp, path)?;
        set_private_file(path)?;
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(true)
    })();
    if !matches!(result, Ok(true)) {
        let _ = fs::remove_file(temp);
    }
    result
}

fn file_signature(path: &Path) -> Option<FileSignature> {
    let metadata = fs::metadata(path).ok()?;
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt as _;
        metadata.ino()
    };
    #[cfg(not(unix))]
    let inode = 0;
    Some(FileSignature {
        len: metadata.len(),
        modified: metadata.modified().ok(),
        inode,
    })
}

#[cfg(unix)]
fn set_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}
#[cfg(not(unix))]
fn set_private_dir(_path: &Path) -> io::Result<()> {
    Ok(())
}
#[cfg(unix)]
fn set_private_file(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}
#[cfg(not(unix))]
fn set_private_file(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
pub(crate) fn wait_service() {
    assert!(settle_service(), "the history service did not settle");
}

/// Waits for queued history work, without panicking (for use in `Drop`).
#[cfg(test)]
pub(crate) fn settle_service() -> bool {
    let (tx, rx) = mpsc::channel();
    service().data(Operation::Barrier(tx))
        && rx.recv_timeout(std::time::Duration::from_secs(5)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::TEST_POLICY_LOCK as TEST_LOCK;

    fn test_policy(patterns: &[&str]) -> Policy {
        Policy {
            enabled: true,
            version: 1,
            source: patterns.iter().map(|value| (*value).to_string()).collect(),
            excludes: patterns
                .iter()
                .map(|pattern| Glob::compile(pattern).unwrap())
                .collect(),
        }
    }

    fn reset_policy() {
        configure_policy(true, Vec::new()).unwrap();
        wait_service();
    }

    #[test]
    fn conservative_shell_lexer_checks_every_command_and_wrapper() {
        let _guard = lock(&TEST_LOCK);
        let policy = test_policy(&[]);
        for line in [
            " sudo whoami",
            "sudo whoami",
            "'sudo' x",
            "s\"\"udo x",
            "env -u NAME sudo x",
            "/usr/bin/env FOO=1 sudo x",
            "true; sudo x",
            "mysql '-pabc123'",
            "echo ok | doas id",
            "TOKEN=x printf hi",
            "bash -c 'echo hi'",
            "eval echo hi",
            "echo $(secret)",
            "echo `secret`",
            "echo <<EOF",
            "echo 'unterminated",
            ">out sudo whoami",
            "if sudo whoami; then echo no; fi",
            "if FOO=1 sudo whoami; then printf no; fi",
            "while 2>/dev/null X=1 sudo whoami; do printf no; done",
            "! A=1 >f sudo whoami",
            "then 2>/dev/null A=1 sudo whoami",
            "bash -lc 'echo hidden'",
            "ionice -t sudo whoami",
            "chrt -r 10 sudo whoami",
            "taskset -c 0 sudo whoami",
            "coproc echo unsafe",
        ] {
            assert!(!eligible_under(line, &policy), "{line}");
        }
        for line in [
            "printf hello",
            "git status",
            "FOO=1 env -i command printf '%s' hello",
            "nice -n 5 /usr/bin/printf ok",
            "timeout --signal=TERM 2s echo ok",
            "true && printf done",
            "echo '*.rs'",
            "mkdir -p build/output",
            "2>errors.log printf ok",
            "if true; then printf ok; fi",
            "ionice -c 2 -n 0 printf ok",
            "chrt -r 10 printf ok",
            "taskset -c 0 printf ok",
            "printf ok <<< value",
        ] {
            assert!(eligible_under(line, &policy), "{line}");
        }
    }

    #[test]
    fn globs_validate_escape_ranges_and_whole_lines() {
        let _guard = lock(&TEST_LOCK);
        let policy = test_policy(&["deploy production-*", r"literal\*", "ticket [!a-z0-9]"]);
        assert!(!eligible_under("deploy production-blue", &policy));
        assert!(!eligible_under("literal*", &policy));
        assert!(!eligible_under("ticket !", &policy));
        assert!(eligible_under("deploy staging-blue", &policy));
        assert!(validate_patterns(&["[[:digit:]]".into()]).is_err());
        assert!(validate_patterns(&["[a[:digit:]]".into()]).is_err());
        assert!(validate_patterns(&["unterminated [abc".into()]).is_err());
        assert!(validate_patterns(&[r"trailing\".into()]).is_err());
        let escaped_hyphen = Glob::compile(r"[a\-z]").unwrap();
        assert!(escaped_hyphen.matches("-") && !escaped_hyphen.matches("m"));
    }

    #[test]
    fn service_orders_load_commit_clear_and_replaces_corruption() {
        let _guard = lock(&TEST_LOCK);
        reset_policy();
        let data = tempfile::tempdir().unwrap();
        let identity = WorkspaceIdentity::local(Path::new("/a"), "bash-test-service");
        let store = WorkspaceHistory::open(data.path(), identity.clone());
        let generation = store.generation();
        assert!(store.commit("echo first".into(), generation, store.disk_generation()));
        wait_service();
        assert_eq!(store.entries(), ["echo first"]);

        store.clear();
        assert!(!store.commit("echo stale".into(), generation, store.disk_generation()));
        wait_service();
        let cleared: HistoryFile =
            serde_json::from_slice(&fs::read(store.path()).unwrap()).unwrap();
        assert!(cleared.entries.is_empty());
        assert!(cleared.generation > 0);
        let new_generation = store.generation();
        assert!(store.commit(
            "echo after-clear".into(),
            new_generation,
            store.disk_generation()
        ));
        wait_service();
        assert_eq!(store.entries(), ["echo after-clear"]);

        fs::write(store.path(), b"not json").unwrap();
        store.refresh();
        wait_service();
        assert!(store.entries().is_empty());
        assert_eq!(fs::read(store.path()).unwrap(), b"not json");
        assert!(store.commit(
            "echo repaired".into(),
            store.generation(),
            store.disk_generation()
        ));
        wait_service();
        assert_eq!(store.entries(), ["echo repaired"]);

        clear_identity(
            data.path(),
            WorkspaceIdentity::local(Path::new("/closed"), "bash"),
        );
        wait_service();
    }

    #[test]
    fn opening_a_store_without_history_creates_nothing() {
        let _guard = lock(&TEST_LOCK);
        reset_policy();
        let data = tempfile::tempdir().unwrap();
        let identity = WorkspaceIdentity::local(Path::new("/a"), "bash-test-empty-open");
        let store = WorkspaceHistory::open(data.path(), identity);
        store.refresh();
        wait_service();
        assert!(store.entries().is_empty());
        assert!(!data.path().join("terminal-history").exists());
    }

    #[test]
    fn startup_policy_and_clear_generation_fail_closed() {
        let _guard = lock(&TEST_LOCK);
        reset_policy();
        let data = tempfile::tempdir().unwrap();
        let dir = data.path().join("terminal-history");
        fs::create_dir_all(&dir).unwrap();
        let corrupt = dir.join("corrupt.json");
        fs::write(&corrupt, b"not json").unwrap();
        let (_, patterns, _) = policy_values();
        configure_policy(true, patterns).unwrap();
        wait_service();
        assert_eq!(fs::read(&corrupt).unwrap(), b"not json");

        let path = dir.join("generation.json");
        write_entries(&path, 0, &["echo old".into()]).unwrap();
        assert_eq!(clear_locked(&path).unwrap(), 1);
        assert!(commit_locked(&path, "echo stale".into(), 0)
            .unwrap()
            .is_none());
    }

    #[test]
    fn startup_policy_install_does_not_rewrite_registered_history() {
        let _guard = lock(&TEST_LOCK);
        reset_policy();
        let data = tempfile::tempdir().unwrap();
        let store = WorkspaceHistory::open(
            data.path(),
            WorkspaceIdentity::local(Path::new("/startup"), "bash-startup"),
        );
        write_entries(store.path(), 0, &["echo keep".into()]).unwrap();
        let before = fs::read(store.path()).unwrap();
        install_initial_policy(true, vec!["echo *".into()]).unwrap();
        wait_service();
        assert_eq!(fs::read(store.path()).unwrap(), before);
        reset_policy();
    }

    #[test]
    fn scrub_changed_while_off_runs_when_reenabled() {
        let _guard = lock(&TEST_LOCK);
        reset_policy();
        let data = tempfile::tempdir().unwrap();
        let store = WorkspaceHistory::open(
            data.path(),
            WorkspaceIdentity::local(Path::new("/reenable"), "bash-reenable"),
        );
        write_entries(store.path(), 0, &["echo secret".into(), "echo keep".into()]).unwrap();
        configure_policy(false, Vec::new()).unwrap();
        configure_policy(false, vec!["echo secret".into()]).unwrap();
        wait_service();
        let off: HistoryFile = serde_json::from_slice(&fs::read(store.path()).unwrap()).unwrap();
        assert_eq!(off.entries.len(), 2);
        configure_policy(true, vec!["echo secret".into()]).unwrap();
        wait_service();
        let on: HistoryFile = serde_json::from_slice(&fs::read(store.path()).unwrap()).unwrap();
        assert_eq!(on.entries, ["echo keep"]);
        reset_policy();
    }

    #[test]
    fn exclusion_change_scrubs_registered_directory_without_an_open_store() {
        let _guard = lock(&TEST_LOCK);
        reset_policy();
        let data = tempfile::tempdir().unwrap();
        register_history_directory(data.path());
        let path = data.path().join("terminal-history/existing.json");
        write_entries(&path, 0, &["echo secret".into(), "echo keep".into()]).unwrap();

        configure_policy(true, vec!["echo secret".into()]).unwrap();
        wait_service();

        let file: HistoryFile = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(file.entries, ["echo keep"]);
        reset_policy();
    }

    #[test]
    fn commit_rechecks_policy_after_waiting_for_the_file_lock() {
        let _guard = lock(&TEST_LOCK);
        reset_policy();
        let data = tempfile::tempdir().unwrap();
        let path = data.path().join("terminal-history/locked.json");
        write_entries(&path, 0, &[]).unwrap();
        let acquired = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let held_path = path.clone();
        let acquired_thread = Arc::clone(&acquired);
        let release_thread = Arc::clone(&release);
        let holder = std::thread::spawn(move || {
            with_file_lock(&held_path, || {
                let (lock, changed) = &*acquired_thread;
                *lock.lock().unwrap() = true;
                changed.notify_all();
                let (lock, changed) = &*release_thread;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = changed.wait(released).unwrap();
                }
                Ok(())
            })
            .unwrap();
        });
        let (lock, changed) = &*acquired;
        let mut ready = lock.lock().unwrap();
        while !*ready {
            ready = changed.wait(ready).unwrap();
        }
        drop(ready);
        let commit_path = path.clone();
        let commit = std::thread::spawn(move || {
            commit_locked(&commit_path, "echo blocked".into(), 0).unwrap()
        });
        configure_policy(true, vec!["echo blocked".into()]).unwrap();
        let (lock, changed) = &*release;
        *lock.lock().unwrap() = true;
        changed.notify_all();
        holder.join().unwrap();
        assert!(commit.join().unwrap().is_none());
        reset_policy();
    }

    #[test]
    fn concurrent_disk_commits_merge_instead_of_losing_entries() {
        let _guard = lock(&TEST_LOCK);
        reset_policy();
        let data = tempfile::tempdir().unwrap();
        let identity = WorkspaceIdentity::local(Path::new("/shared"), "bash-concurrent");
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let data_a = data.path().to_path_buf();
        let identity_a = identity.clone();
        let barrier_a = Arc::clone(&barrier);
        let open_a = std::thread::spawn(move || {
            barrier_a.wait();
            WorkspaceHistory::open(&data_a, identity_a)
        });
        let data_b = data.path().to_path_buf();
        let barrier_b = Arc::clone(&barrier);
        let open_b = std::thread::spawn(move || {
            barrier_b.wait();
            WorkspaceHistory::open(&data_b, identity)
        });
        barrier.wait();
        let first = open_a.join().unwrap();
        let second = open_b.join().unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        let generation = first.generation();
        let disk_generation = first.disk_generation();
        let a = Arc::clone(&first);
        let one =
            std::thread::spawn(move || a.commit("echo one".into(), generation, disk_generation));
        let b = Arc::clone(&second);
        let two =
            std::thread::spawn(move || b.commit("echo two".into(), generation, disk_generation));
        assert!(one.join().unwrap());
        assert!(two.join().unwrap());
        wait_service();
        let entries = first.entries();
        assert!(entries.contains(&"echo one".into()) && entries.contains(&"echo two".into()));
    }
}
