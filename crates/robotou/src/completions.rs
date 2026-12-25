//! Shell completion for robotou's hand-written command line.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use robotou_core::t;

use crate::workspaces;

const MARKER: &str = "# robotou completion";
const STARTUP_MARKER: &str = "# robotou: completions";
const SHELLS: [&str; 4] = ["bash", "zsh", "fish", "powershell"];
/// Time for gathering sessions, hosts, paths and the configured language: the only part that
/// touches the filesystem or other processes.
const REQUEST_BUDGET: Duration = Duration::from_millis(50);
/// Grammar checks per request. Checking is pure computation, so it is bounded by count, not
/// by a clock: a clock would let a slow machine (or the first load of a translation catalog)
/// drop even the fixed flags and commands.
const MAX_VALIDATED: usize = 1024;
const MAX_WORDS: usize = 128;
const MAX_INPUT_BYTES: usize = 16 * 1024;
const MAX_CANDIDATES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    Pwsh,
}
impl Shell {
    fn parse(text: &str) -> Option<Self> {
        match text.to_ascii_lowercase().as_str() {
            "bash" => Some(Self::Bash),
            "zsh" => Some(Self::Zsh),
            "fish" => Some(Self::Fish),
            "powershell" | "pwsh" => Some(Self::Pwsh),
            _ => None,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
            Self::Pwsh => "powershell",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    Commands,
    Options,
    Sessions,
    Recent,
    Hosts,
    Folders,
    Files,
    Terminals,
    Jobs,
    Programs,
    Shells,
}
impl Group {
    fn heading(self) -> String {
        match self {
            Group::Commands => t!("commands"),
            Group::Options => t!("options"),
            Group::Sessions => t!("saved sessions"),
            Group::Recent => t!("recent workspaces"),
            Group::Hosts => t!("hosts"),
            Group::Folders => t!("folders"),
            Group::Files => t!("files"),
            Group::Terminals => t!("terminals"),
            Group::Jobs => t!("jobs"),
            Group::Programs => t!("programs"),
            Group::Shells => t!("shells"),
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    value: String,
    description: String,
    group: Group,
}
impl Candidate {
    fn new(value: impl Into<String>, description: impl Into<String>) -> Self {
        let value = value.into();
        let group = if value.starts_with('-') {
            Group::Options
        } else {
            Group::Commands
        };
        Self {
            value,
            description: description.into(),
            group,
        }
    }
    fn in_group(mut self, group: Group) -> Self {
        self.group = group;
        self
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct SavedSession {
    name: String,
    folder: Option<PathBuf>,
    saved: Option<SystemTime>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct RunningTerminal {
    name: String,
    folder: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct Job {
    id: String,
    name: String,
}
#[derive(Debug, Default)]
struct CompletionData {
    sessions: Vec<SavedSession>,
    places: Vec<PathBuf>,
    terminals: Vec<RunningTerminal>,
    folders: Vec<String>,
    files: Vec<String>,
    programs: Vec<String>,
    jobs: Vec<Job>,
    hosts: Vec<String>,
}

enum CompletionsCommand {
    Install(Option<Shell>),
    Script(Shell),
}

fn parse_command(args: &[String]) -> Result<CompletionsCommand, String> {
    match args {
        [install] if install == "install" => Ok(CompletionsCommand::Install(None)),
        [install, shell] if install == "install" => Shell::parse(shell)
            .map(|shell| CompletionsCommand::Install(Some(shell)))
            .ok_or_else(|| t!("unknown shell: {shell}", shell)),
        [shell] => Shell::parse(shell)
            .map(CompletionsCommand::Script)
            .ok_or_else(|| t!("unknown shell: {shell}", shell)),
        _ => Err(t!(
            "usage: robotou completions bash|zsh|fish|powershell|install [shell]"
        )),
    }
}

/// Side-effect-free grammar acceptance for completion candidate validation.
fn validate_args_prefix(args: &[String]) -> bool {
    args.is_empty() || parse_command(args).is_ok()
}

pub fn command(args: &[String]) -> Result<(), String> {
    match parse_command(args)? {
        CompletionsCommand::Install(shell) => install_command(shell),
        CompletionsCommand::Script(shell) => {
            print!("{}", script(shell));
            Ok(())
        }
    }
}

pub fn hidden(args: &[String]) {
    robotou_core::i18n::set(robotou_core::i18n::system());
    let (groups, args) = match args.first().map(String::as_str) {
        Some("--groups") => (true, &args[1..]),
        _ => (false, args),
    };
    let Some(position) = args.first().and_then(|p| p.parse::<usize>().ok()) else {
        return;
    };
    let words = match args.get(1).map(String::as_str) {
        Some("--") => &args[2..],
        _ => &args[1..],
    };
    if position >= words.len()
        || words.len() > MAX_WORDS
        || words.iter().map(String::len).sum::<usize>() > MAX_INPUT_BYTES
    {
        return;
    }
    let context = CompletionContext::at(words, position);
    let data = runtime_data(words, position, &context);
    for candidate in candidates_with_context(words, position, &context, &data) {
        if !(safe(&candidate.value) && safe(&candidate.description)) {
            continue;
        }
        if groups {
            println!(
                "{}\t{}\t{}",
                candidate.value,
                candidate.description,
                candidate.group.heading()
            )
        } else {
            println!("{}\t{}", candidate.value, candidate.description)
        }
    }
}

fn safe(text: &str) -> bool {
    !text.chars().any(char::is_control)
        && (!text.starts_with('-') || text.starts_with("--") || matches!(text, "-h" | "-V"))
}

pub(crate) fn bounded_text(path: &Path, limit: u64) -> Option<String> {
    use std::io::Read as _;

    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > limit {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > limit {
        return None;
    }
    String::from_utf8(bytes).ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PathRequest {
    Folders,
    Files,
    Programs,
}

fn runtime_data(words: &[String], position: usize, context: &CompletionContext) -> CompletionData {
    // Only charge the data sources for their own work, not cold-start locale
    // initialization or parsing the command line.
    let deadline = Instant::now() + REQUEST_BUDGET;
    enum Part {
        Language(robotou_core::i18n::Lang),
        Sessions(Vec<SavedSession>),
        Places(Vec<PathBuf>),
        Paths(Vec<String>, Vec<String>),
        Terms(Vec<RunningTerminal>),
        Jobs(Vec<Job>),
        Programs(Vec<String>, Vec<String>),
        Hosts(Vec<String>),
    }
    let current = words[position].clone();
    let (tx, rx) = std::sync::mpsc::channel();
    if let Some(path) = robotou_core::config::config_path() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let Some(text) = bounded_text(&path, 64 * 1024) else {
                return;
            };
            let Ok(setting) = robotou_core::i18n::setting_from_toml(&text) else {
                return;
            };
            if let Ok(language) = robotou_core::i18n::resolve(setting.as_deref()) {
                let _ = tx.send(Part::Language(language));
            }
        });
    }
    if context.needs_sessions() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let values = workspaces::completion_session_names(256, deadline)
                .into_iter()
                .map(|name| {
                    let saved = robotou_core::session::session_path(&name)
                        .and_then(|p| std::fs::metadata(p).ok())
                        .and_then(|m| m.modified().ok());
                    SavedSession {
                        name,
                        folder: None,
                        saved,
                    }
                })
                .collect();
            let _ = tx.send(Part::Sessions(values));
        });
    }
    if context.needs_places() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let values = workspaces::completion_recent(100, deadline)
                .into_iter()
                .filter_map(|p| match p {
                    workspaces::Place::Local(path) if path.is_dir() => Some(path),
                    _ => None,
                })
                .collect();
            let _ = tx.send(Part::Places(values));
        });
    }
    if let Some(request) = context.path_request() {
        let tx = tx.clone();
        let typed = current.clone();
        std::thread::spawn(move || match request {
            PathRequest::Folders => {
                let (folders, _) = workspaces::path_completions(&typed, 100, false);
                let _ = tx.send(Part::Paths(folders, Vec::new()));
            }
            PathRequest::Files => {
                let (folders, files) = workspaces::path_completions(&typed, 100, true);
                let _ = tx.send(Part::Paths(folders, files));
            }
            PathRequest::Programs => {
                let (folders, programs) = program_completions(&typed, 100);
                let _ = tx.send(Part::Programs(folders, programs));
            }
        });
    }
    if context.needs_terminals() {
        let tx = tx.clone();
        let place = server_place(context);
        std::thread::spawn(move || {
            let _ = tx.send(Part::Terms(running_terminals(place)));
        });
    }
    if context.needs_jobs() {
        let tx = tx.clone();
        let place = server_place(context);
        std::thread::spawn(move || {
            let values = place
                .map(|p| robotou_server::jobs::completion_jobs(&p, 100))
                .unwrap_or_default()
                .into_iter()
                .map(|(id, name)| Job { id, name })
                .collect();
            let _ = tx.send(Part::Jobs(values));
        });
    }
    if context.needs_hosts() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let home = std::env::var_os("ROBOTOU_COMPLETION_SSH_HOME")
                .map(PathBuf::from)
                .or_else(|| directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf()));
            let mut hosts = home.map_or_else(Vec::new, |home| {
                robotou_core::ssh_hosts::ssh_hosts_at(&home, deadline)
            });
            let mut seen: HashSet<String> = hosts.iter().cloned().collect();
            if let Some(path) = robotou_core::config::config_path() {
                if let Some(text) = bounded_text(&path, 256 * 1024) {
                    if let Ok(profiles) = robotou_remote::hosts::profiles_from_toml(&text) {
                        for profile in profiles {
                            for name in [profile.id, profile.destination] {
                                if hosts.len() >= 1024 || Instant::now() >= deadline {
                                    break;
                                }
                                if seen.insert(name.clone()) {
                                    hosts.push(name)
                                }
                            }
                        }
                    }
                }
            }
            let _ = tx.send(Part::Hosts(hosts));
        });
    }
    drop(tx);
    let mut data = CompletionData::default();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        // Each source sends at most one result. A zero timeout still drains
        // ready results if the main thread was descheduled during startup.
        match rx.recv_timeout(left) {
            Ok(Part::Language(language)) => robotou_core::i18n::set(language),
            Ok(Part::Sessions(v)) => data.sessions = v,
            Ok(Part::Places(v)) => data.places = v,
            Ok(Part::Paths(d, f)) => {
                data.folders = d;
                data.files = f
            }
            Ok(Part::Terms(v)) => data.terminals = v,
            Ok(Part::Jobs(v)) => data.jobs = v,
            Ok(Part::Programs(d, v)) => {
                data.folders = d;
                data.programs = v
            }
            Ok(Part::Hosts(v)) => data.hosts = v,
            Err(_) => break,
        }
    }
    data
}

fn server_place(context: &CompletionContext) -> Option<robotou_server::Place> {
    context
        .flag_value("--dir")
        .map(|dir| robotou_server::Place::at(dir.to_string()))
        .or_else(|| robotou_server::Place::user().ok())
}

fn running_terminals(place: Option<robotou_server::Place>) -> Vec<RunningTerminal> {
    let mut out = Vec::new();
    if let Some(place) = place {
        let mut places = vec![place.clone()];
        places.extend(place.running_beside());
        for place in places {
            if let Ok(client) = robotou_server::Client::connect(&place) {
                if let Ok(list) = client.list() {
                    out.extend(list.into_iter().take(100).map(|s| RunningTerminal {
                        name: s.name,
                        folder: s.dir,
                    }))
                }
            }
        }
    }
    out
}

#[cfg(windows)]
fn executable_extensions() -> Vec<String> {
    std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

#[cfg(not(windows))]
fn executable_extensions() -> Vec<String> {
    Vec::new()
}

fn executable_file(path: &Path, metadata: &std::fs::Metadata, extensions: &[String]) -> bool {
    if !extensions.is_empty() {
        let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
            return false;
        };
        let extension = format!(".{extension}").to_ascii_lowercase();
        return extensions.iter().any(|candidate| candidate == &extension);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        // Windows has no executable bit: the extension list above decides.
        let _ = metadata;
        true
    }
}

fn program_completions(typed: &str, limit: usize) -> (Vec<String>, Vec<String>) {
    let extensions = executable_extensions();
    if typed.contains(['/', '\\']) {
        return workspaces::program_path_completions(typed, limit, &extensions);
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let started = Instant::now();
    for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).take(64) {
        if started.elapsed() >= Duration::from_millis(20) {
            break;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten().take(1000) {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Ok(metadata) = std::fs::metadata(entry.path()) else {
                continue;
            };
            if name.starts_with(typed)
                && metadata.is_file()
                && executable_file(&entry.path(), &metadata, &extensions)
                && seen.insert(name.clone())
            {
                out.push(name);
                if out.len() >= limit {
                    out.sort();
                    return (Vec::new(), out);
                }
            }
        }
    }
    out.sort();
    (Vec::new(), out)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    Root,
    Session,
    Update,
    Server,
    Completions,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Role {
    Command,
    Subcommand,
    Flag,
    FlagValue(&'static str),
    Positional(usize),
    Invalid,
}

#[derive(Debug)]
struct CompletionContext {
    family: Family,
    roles: Vec<Role>,
    subcommand: Option<String>,
    flags: HashSet<String>,
    flag_values: HashMap<String, String>,
    positionals: usize,
    cursor: Option<usize>,
    invalid: bool,
}

impl CompletionContext {
    fn at(words: &[String], position: usize) -> Self {
        Self::parse(words, Some(position))
    }

    fn parse(words: &[String], cursor: Option<usize>) -> Self {
        let family = match words.first().map(String::as_str) {
            Some("session") if cursor != Some(0) => Family::Session,
            Some("update") if cursor != Some(0) => Family::Update,
            Some("server") if cursor != Some(0) => Family::Server,
            Some("completions") if cursor != Some(0) => Family::Completions,
            _ => Family::Root,
        };
        let mut context = Self {
            family,
            roles: vec![Role::Invalid; words.len()],
            subcommand: None,
            flags: HashSet::new(),
            flag_values: HashMap::new(),
            positionals: 0,
            cursor,
            invalid: false,
        };
        if family != Family::Root && !words.is_empty() {
            context.roles[0] = Role::Command;
        }
        match family {
            Family::Root => context.parse_root(words),
            Family::Session => context.parse_session(words),
            Family::Update => context.parse_update(words),
            Family::Server => context.parse_server(words),
            Family::Completions => context.parse_completions(words),
        }
        context
    }

    fn is_cursor(&self, index: usize) -> bool {
        self.cursor == Some(index)
    }

    fn add_flag(&mut self, name: &str) {
        if !self.flags.insert(name.to_string()) {
            self.invalid = true;
        }
    }

    fn parse_root(&mut self, words: &[String]) {
        let mut pending = None;
        for (index, word) in words.iter().enumerate() {
            if let Some(flag) = pending.take() {
                self.roles[index] = Role::FlagValue(flag);
                if !self.is_cursor(index) {
                    self.flag_values.insert(flag.into(), word.clone());
                }
                continue;
            }
            if self.is_cursor(index) {
                self.roles[index] = if word.starts_with('-') {
                    Role::Flag
                } else {
                    let role = Role::Positional(self.positionals);
                    self.positionals += 1;
                    role
                };
                continue;
            }
            match word.as_str() {
                "--session" => {
                    self.roles[index] = Role::Flag;
                    self.add_flag("--session");
                    pending = Some("--session");
                }
                "--wait" => {
                    self.roles[index] = Role::Flag;
                    self.add_flag("--wait");
                }
                "--fresh" => {
                    self.roles[index] = Role::Flag;
                    self.add_flag("--fresh");
                }
                #[cfg(any(target_os = "linux", windows))]
                "--resident" if index == 0 => {
                    self.roles[index] = Role::Flag;
                    self.add_flag("--resident");
                }
                "--help" | "-h" => {
                    self.roles[index] = Role::Flag;
                    if self.flags.contains("--help") {
                        self.invalid = true;
                    }
                    self.flags.insert("--help".into());
                }
                "--version" | "-V" => {
                    self.roles[index] = Role::Flag;
                    if self.flags.contains("--version") {
                        self.invalid = true;
                    }
                    self.flags.insert("--version".into());
                }
                value if value.starts_with('-') => self.invalid = true,
                _ => {
                    self.roles[index] = Role::Positional(self.positionals);
                    self.positionals += 1;
                }
            }
        }
        if self.positionals > 1
            || self.flags.contains("--session") && self.positionals > 0
            || (self.flags.contains("--help") || self.flags.contains("--version"))
                && words.len() > 1
        {
            self.invalid = true;
        }
    }

    fn parse_session(&mut self, words: &[String]) {
        if words.len() < 2 {
            return;
        }
        self.roles[1] = Role::Subcommand;
        if !self.is_cursor(1) {
            self.subcommand = Some(words[1].clone());
        }
        let rest = &words[2..];
        if self.cursor.is_none()
            && matches!(rest, [help] if matches!(help.as_str(), "--help" | "-h"))
        {
            self.roles[2] = Role::Flag;
            return;
        }
        let command = self.subcommand.clone();
        for index in 2..words.len() {
            let word = &words[index];
            if self.is_cursor(index) {
                self.roles[index] = if word.starts_with('-')
                    || matches!(command.as_deref(), Some("list" | "prune"))
                {
                    Role::Flag
                } else {
                    let role = Role::Positional(self.positionals);
                    self.positionals += 1;
                    role
                };
                continue;
            }
            match command.as_deref() {
                Some("list") if word == "--json" => {
                    self.roles[index] = Role::Flag;
                    self.add_flag("--json");
                }
                Some("prune") if matches!(word.as_str(), "--json" | "--yes") => {
                    self.roles[index] = Role::Flag;
                    self.add_flag(word);
                }
                Some("rename" | "delete") if !word.starts_with('-') => {
                    self.roles[index] = Role::Positional(self.positionals);
                    self.positionals += 1;
                }
                _ => self.invalid = true,
            }
        }
        let max = match command.as_deref() {
            Some("rename") => 2,
            Some("delete") => 1,
            Some("list" | "prune") => 0,
            Some("--help" | "-h") if words.len() == 2 => 0,
            _ if self.cursor == Some(1) => usize::MAX,
            _ => {
                self.invalid = true;
                usize::MAX
            }
        };
        if self.positionals > max {
            self.invalid = true;
        }
    }

    fn parse_update(&mut self, words: &[String]) {
        let mut pending = None;
        for index in 1..words.len() {
            let word = &words[index];
            if let Some(flag) = pending.take() {
                self.roles[index] = Role::FlagValue(flag);
                if !self.is_cursor(index) {
                    self.flag_values.insert(flag.into(), word.clone());
                }
                continue;
            }
            if self.is_cursor(index) {
                self.roles[index] = Role::Flag;
                continue;
            }
            match word.as_str() {
                "--from" => {
                    self.roles[index] = Role::Flag;
                    self.add_flag("--from");
                    pending = Some("--from");
                }
                "--check" | "--force" | "--preview" => {
                    self.roles[index] = Role::Flag;
                    self.add_flag(word);
                }
                "--help" | "-h" => {
                    self.roles[index] = Role::Flag;
                    self.add_flag("--help");
                }
                _ => self.invalid = true,
            }
        }
        if self.flags.contains("--help") && words.len() > 2 {
            self.invalid = true;
        }
    }

    fn parse_server(&mut self, words: &[String]) {
        let mut pending = None;
        let mut command_reserved = false;
        for index in 1..words.len() {
            let word = &words[index];
            if let Some(flag) = pending.take() {
                self.roles[index] = Role::FlagValue(flag);
                if !self.is_cursor(index) {
                    self.flag_values.insert(flag.into(), word.clone());
                }
                continue;
            }
            if self.is_cursor(index) {
                if word.starts_with('-') {
                    self.roles[index] = Role::Flag;
                } else if self.subcommand.is_none() && !command_reserved {
                    self.roles[index] = Role::Subcommand;
                    command_reserved = true;
                } else {
                    let max = server_positional_max(self.subcommand.as_deref());
                    if self.positionals < max {
                        self.roles[index] = Role::Positional(self.positionals);
                        self.positionals += 1;
                    } else {
                        self.roles[index] = Role::Flag;
                    }
                }
                continue;
            }
            if word == "--dir" {
                self.roles[index] = Role::Flag;
                self.add_flag("--dir");
                pending = Some("--dir");
                continue;
            }
            if self.subcommand.is_none() && !command_reserved {
                if word.starts_with('-') {
                    self.invalid = true;
                } else {
                    self.roles[index] = Role::Subcommand;
                    self.subcommand = Some(word.clone());
                    command_reserved = true;
                }
                continue;
            }
            let command = self.subcommand.as_deref();
            match word.as_str() {
                "--cwd" | "--workspace" | "--shell" if command == Some("attach") => {
                    self.roles[index] = Role::Flag;
                    self.add_flag(word);
                    pending = Some(match word.as_str() {
                        "--cwd" => "--cwd",
                        "--workspace" => "--workspace",
                        _ => "--shell",
                    });
                }
                "--follow" if command == Some("logs") => {
                    self.roles[index] = Role::Flag;
                    self.add_flag("--follow");
                }
                value if value.starts_with('-') => self.invalid = true,
                _ => {
                    self.roles[index] = Role::Positional(self.positionals);
                    self.positionals += 1;
                }
            }
        }
        if self.positionals > server_positional_max(self.subcommand.as_deref()) {
            self.invalid = true;
        }
        if self
            .subcommand
            .as_deref()
            .is_some_and(|command| !SERVER_COMMANDS.iter().any(|(name, _)| *name == command))
        {
            self.invalid = true;
        }
    }

    fn parse_completions(&mut self, words: &[String]) {
        for index in 1..words.len() {
            if self.is_cursor(index) {
                self.roles[index] = if index == 1 {
                    Role::Subcommand
                } else {
                    Role::Positional(index - 1)
                };
                continue;
            }
            self.roles[index] = if index == 1 {
                Role::Subcommand
            } else {
                Role::Positional(index - 1)
            };
        }
        if self.cursor != Some(1) {
            self.subcommand = words.get(1).cloned();
        }
        let valid = match self.subcommand.as_deref() {
            None => true,
            Some("install") => words.len() <= 3,
            Some(shell) if SHELLS.contains(&shell) => words.len() == 2,
            _ => false,
        };
        self.invalid = !valid;
    }

    fn cursor_role(&self) -> Role {
        self.cursor
            .and_then(|index| self.roles.get(index))
            .cloned()
            .unwrap_or(Role::Invalid)
    }

    fn flag_value(&self, name: &str) -> Option<&str> {
        self.flag_values.get(name).map(String::as_str)
    }

    fn needs_sessions(&self) -> bool {
        matches!(self.cursor_role(), Role::FlagValue("--session"))
            || self.family == Family::Session
                && matches!(self.subcommand.as_deref(), Some("rename" | "delete"))
                && matches!(self.cursor_role(), Role::Positional(0))
    }

    fn needs_places(&self) -> bool {
        self.family == Family::Root && matches!(self.cursor_role(), Role::Positional(0))
    }

    fn needs_hosts(&self) -> bool {
        self.needs_places()
    }

    fn path_request(&self) -> Option<PathRequest> {
        match (self.family, self.cursor_role()) {
            (Family::Root, Role::Positional(0)) => Some(PathRequest::Folders),
            (Family::Update, Role::FlagValue("--from")) => Some(PathRequest::Files),
            (Family::Server, Role::FlagValue("--dir")) => Some(PathRequest::Folders),
            (Family::Server, Role::FlagValue("--cwd" | "--workspace")) if self.positionals >= 1 => {
                Some(PathRequest::Folders)
            }
            (Family::Server, Role::FlagValue("--shell")) if self.positionals >= 1 => {
                Some(PathRequest::Programs)
            }
            _ => None,
        }
    }

    fn needs_terminals(&self) -> bool {
        self.family == Family::Server
            && matches!(
                self.subcommand.as_deref(),
                Some("attach" | "kill" | "interrupt" | "label" | "watch-label")
            )
            && matches!(self.cursor_role(), Role::Positional(0))
    }

    fn needs_jobs(&self) -> bool {
        self.family == Family::Server
            && self.subcommand.as_deref() == Some("logs")
            && matches!(self.cursor_role(), Role::Positional(0))
    }
}

const SERVER_COMMANDS: [(&str, &str); 16] = [
    ("run", "run the server"),
    ("attach", "attach to a terminal"),
    ("stdio", "relay standard input and output"),
    ("list", "list terminals"),
    ("workspaces", "list live workspaces and terminals as JSON"),
    ("labels", "list terminal display names"),
    ("label", "set a terminal display name from stdin"),
    ("watch-label", "follow a terminal display name"),
    ("kill", "end a terminal"),
    ("interrupt", "interrupt a terminal"),
    ("jobs", "list jobs"),
    ("logs", "show job output"),
    ("restart", "queue a manager restart and preserve terminals"),
    ("stop", "stop the server and end terminals"),
    ("status", "show server status"),
    ("uninstall", "remove the server"),
];

fn server_positional_max(command: Option<&str>) -> usize {
    match command {
        Some("attach" | "kill" | "interrupt" | "label" | "watch-label" | "logs") | None => 1,
        _ => 0,
    }
}

fn parsed_cli_accepts(parsed: crate::Parsed) -> bool {
    #[cfg(any(target_os = "linux", windows))]
    if let crate::Parsed::Resident(options) = parsed {
        return parsed_cli_accepts(crate::Parsed::Run(options));
    }
    if let crate::Parsed::Run(options) = parsed {
        if options.session.is_some() {
            if let Some(workspace) = options.workspace.as_deref() {
                return matches!(
                    crate::workspace_operand_with(workspace, |_| false),
                    crate::WorkspaceOperand::Remote { .. }
                );
            }
        }
    }
    true
}

fn real_cli_accepts(words: &[String]) -> bool {
    if words.first().is_some_and(|word| word == "server") {
        return robotou_server::cli::validate_args_prefix(&words[1..]);
    }
    if words.first().is_some_and(|word| word == "completions") {
        return validate_args_prefix(&words[1..]);
    }
    if let Ok(parsed) = crate::parse_grammar(words.to_vec()) {
        return parsed_cli_accepts(parsed);
    }
    let mut extended = words.to_vec();
    if extended.as_slice() == ["session"] {
        extended.push("list".into());
        return crate::parse_grammar(extended).is_ok();
    }
    for _ in 0..2 {
        extended.push("completion-value".into());
        if let Ok(parsed) = crate::parse_grammar(extended.clone()) {
            return parsed_cli_accepts(parsed);
        }
    }
    false
}

fn candidate_allowed(words: &[String], position: usize, value: &str) -> bool {
    let mut replaced = words.to_vec();
    replaced[position] = value.to_string();
    real_cli_accepts(&replaced)
}

#[cfg(test)]
fn candidates(words: &[String], position: usize, data: &CompletionData) -> Vec<Candidate> {
    if position >= words.len() {
        return Vec::new();
    }
    let context = CompletionContext::at(words, position);
    candidates_with_context(words, position, &context, data)
}

fn candidates_with_context(
    words: &[String],
    position: usize,
    context: &CompletionContext,
    data: &CompletionData,
) -> Vec<Candidate> {
    let current = &words[position];
    let generated = match context.family {
        Family::Root => root_candidates(context, current, data),
        Family::Session => session_candidates(context, data),
        Family::Update => update_candidates(context, data),
        Family::Server => server_candidates(context, data),
        Family::Completions => completions_candidates(context),
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut validated = 0;
    for candidate in generated {
        if out.len() >= MAX_CANDIDATES || validated >= MAX_VALIDATED {
            break;
        }
        if candidate.value.starts_with(current) && seen.insert(candidate.value.clone()) {
            validated += 1;
            if candidate_allowed(words, position, &candidate.value) {
                out.push(candidate);
            }
        }
    }
    out.sort_by_key(|candidate| candidate.group);
    out
}

fn option(out: &mut Vec<Candidate>, name: &str, description: String) {
    out.push(Candidate::new(name, description));
}

fn session_values(data: &CompletionData) -> Vec<Candidate> {
    data.sessions
        .iter()
        .map(|session| {
            let description = session.folder.as_deref().map_or_else(
                || session.saved.map_or_else(|| t!("saved session"), saved_age),
                workspaces::tilde,
            );
            Candidate::new(session.name.clone(), description).in_group(Group::Sessions)
        })
        .collect()
}

fn saved_age(saved: SystemTime) -> String {
    let seconds = SystemTime::now()
        .duration_since(saved)
        .map_or(0, |duration| duration.as_secs());
    match seconds {
        0..60 => t!("saved just now"),
        60..3600 => t!("saved {n} min ago", n = seconds / 60),
        3600..86400 => t!("saved {n} h ago", n = seconds / 3600),
        _ => t!("saved {n} d ago", n = seconds / 86400),
    }
}

fn root_candidates(
    context: &CompletionContext,
    current: &str,
    data: &CompletionData,
) -> Vec<Candidate> {
    match context.cursor_role() {
        Role::FlagValue("--session") => session_values(data),
        Role::Flag => {
            let mut out = Vec::new();
            #[cfg(any(target_os = "linux", windows))]
            if context.cursor == Some(0) {
                option(&mut out, "--resident", t!("start a resident workspace"));
                option(&mut out, "--resume", t!("resume a resident workspace"));
                option(
                    &mut out,
                    "--resident-status",
                    t!("resident workspace status"),
                );
            }
            if context.cursor == Some(0) {
                option(
                    &mut out,
                    "--outlook-client",
                    t!("Set default Outlook application ID"),
                );
                option(&mut out, "--outlook-sync", t!("Sync Outlook calendar"));
                option(
                    &mut out,
                    "--outlook-diagnose",
                    t!("Check skipped Outlook events"),
                );
            }
            option(&mut out, "--wait", t!("Wait for the window to close"));
            option(&mut out, "--fresh", t!("new workspace"));
            option(&mut out, "--version", t!("print the version"));
            option(&mut out, "-V", t!("print the version"));
            option(&mut out, "--help", t!("show help"));
            option(&mut out, "-h", t!("show help"));
            option(&mut out, "--session", t!("saved session"));
            out
        }
        Role::Positional(0) => {
            let mut out = Vec::new();
            if context.cursor == Some(0) {
                out.extend([
                    Candidate::new("update", t!("install the newest build")),
                    Candidate::new("session", t!("manage saved sessions")),
                    Candidate::new("server", t!("kept terminal server")),
                    Candidate::new("completions", t!("shell completion")),
                ]);
                out.extend(data.places.iter().map(|path| {
                    Candidate::new(workspaces::tilde(path), t!("recent workspace"))
                        .in_group(Group::Recent)
                }));
            }
            let user = current
                .rsplit_once('@')
                .map(|(user, _)| format!("{user}@"))
                .unwrap_or_default();
            for host in &data.hosts {
                if let Some(value) = robotou_core::ssh_hosts::format_host_path(host, &user) {
                    out.push(Candidate::new(value, t!("remote host")).in_group(Group::Hosts));
                }
            }
            out.extend(
                data.folders
                    .iter()
                    .cloned()
                    .map(|value| Candidate::new(value, t!("folder")).in_group(Group::Folders)),
            );
            out
        }
        _ => Vec::new(),
    }
}

fn session_candidates(context: &CompletionContext, data: &CompletionData) -> Vec<Candidate> {
    if matches!(context.cursor_role(), Role::Subcommand) {
        return [
            ("list", t!("list saved sessions")),
            ("rename", t!("rename a saved session")),
            ("delete", t!("delete a saved session")),
            ("prune", t!("remove missing workspaces")),
            ("--help", t!("show help")),
            ("-h", t!("show help")),
        ]
        .into_iter()
        .map(|(value, description)| Candidate::new(value, description))
        .collect();
    }
    match (context.subcommand.as_deref(), context.cursor_role()) {
        (Some("rename" | "delete"), Role::Positional(0)) => session_values(data),
        (Some("list"), Role::Flag) => vec![
            Candidate::new("--json", t!("machine-readable output")),
            Candidate::new("--help", t!("show help")),
            Candidate::new("-h", t!("show help")),
        ],
        (Some("prune"), Role::Flag) => vec![
            Candidate::new("--json", t!("machine-readable output")),
            Candidate::new("--yes", t!("confirm pruning missing workspaces")),
            Candidate::new("--help", t!("show help")),
            Candidate::new("-h", t!("show help")),
        ],
        (Some("rename" | "delete"), Role::Flag) => vec![
            Candidate::new("--help", t!("show help")),
            Candidate::new("-h", t!("show help")),
        ],
        _ => Vec::new(),
    }
}

fn update_candidates(context: &CompletionContext, data: &CompletionData) -> Vec<Candidate> {
    match context.cursor_role() {
        Role::FlagValue("--from") => data
            .files
            .iter()
            .cloned()
            .chain(data.folders.iter().cloned())
            .map(|value| {
                let group = if value.ends_with('/') {
                    Group::Folders
                } else {
                    Group::Files
                };
                Candidate::new(value, t!("release archive")).in_group(group)
            })
            .collect(),
        Role::Flag => vec![
            Candidate::new("--check", t!("only check for an update")),
            Candidate::new("--force", t!("replace any build")),
            Candidate::new("--preview", t!("use the latest compatible preview")),
            Candidate::new("--from", t!("release archive")),
            Candidate::new("--help", t!("show help")),
            Candidate::new("-h", t!("show help")),
        ],
        _ => Vec::new(),
    }
}

fn server_candidates(context: &CompletionContext, data: &CompletionData) -> Vec<Candidate> {
    match context.cursor_role() {
        Role::FlagValue("--dir") => data
            .folders
            .iter()
            .cloned()
            .map(|value| Candidate::new(value, t!("folder")).in_group(Group::Folders))
            .collect(),
        Role::FlagValue("--cwd" | "--workspace") if context.positionals >= 1 => data
            .folders
            .iter()
            .cloned()
            .map(|value| Candidate::new(value, t!("folder")).in_group(Group::Folders))
            .collect(),
        Role::FlagValue("--shell") if context.positionals >= 1 => {
            data.folders
                .iter()
                .cloned()
                .map(|value| Candidate::new(value, t!("folder")).in_group(Group::Folders))
                .chain(
                    data.programs.iter().cloned().map(|value| {
                        Candidate::new(value, t!("program")).in_group(Group::Programs)
                    }),
                )
                .collect()
        }
        Role::Subcommand => SERVER_COMMANDS
            .into_iter()
            .map(|(value, description)| Candidate::new(value, robotou_core::i18n::tr(description)))
            .collect(),
        Role::Positional(0)
            if matches!(
                context.subcommand.as_deref(),
                Some("attach" | "kill" | "interrupt" | "label" | "watch-label")
            ) =>
        {
            data.terminals
                .iter()
                .map(|terminal| {
                    Candidate::new(terminal.name.clone(), terminal.folder.clone())
                        .in_group(Group::Terminals)
                })
                .collect()
        }
        Role::Positional(0) if context.subcommand.as_deref() == Some("logs") => data
            .jobs
            .iter()
            .map(|job| Candidate::new(job.id.clone(), job.name.clone()).in_group(Group::Jobs))
            .collect(),
        Role::Flag => {
            let mut out = vec![Candidate::new("--dir", t!("server data folder"))];
            match context.subcommand.as_deref() {
                Some("attach") => {
                    out.push(Candidate::new("--cwd", t!("starting folder")));
                    out.push(Candidate::new("--workspace", t!("workspace root")));
                    out.push(Candidate::new("--shell", t!("shell program")));
                }
                Some("logs") => {
                    out.push(Candidate::new("--follow", t!("follow output")));
                }
                _ => {}
            }
            out
        }
        _ => Vec::new(),
    }
}

fn completions_candidates(context: &CompletionContext) -> Vec<Candidate> {
    match (context.subcommand.as_deref(), context.cursor_role()) {
        (Some("install"), Role::Positional(1)) => shell_candidates(),
        (_, Role::Subcommand) => {
            let mut out = vec![Candidate::new("install", t!("install shell completion"))];
            out.extend(shell_candidates());
            out
        }
        _ => Vec::new(),
    }
}

fn shell_candidates() -> Vec<Candidate> {
    SHELLS
        .into_iter()
        .map(|shell| Candidate::new(shell, t!("shell")).in_group(Group::Shells))
        .collect()
}

fn script(shell: Shell) -> &'static str {
    match shell {
        Shell::Bash => BASH,
        Shell::Zsh => ZSH,
        Shell::Fish => FISH,
        Shell::Pwsh => POWERSHELL,
    }
}

const BASH: &str = r#"# robotou completion
_robotou_unquote() {
    local text=$1 out= char state=plain i
    for ((i = 0; i < ${#text}; i++)); do
        char=${text:i:1}
        case $state:$char in
            plain:\\)
                ((i++))
                ((i < ${#text})) && out+=${text:i:1}
                ;;
            plain:\') state=single ;;
            plain:\") state=double ;;
            single:\') state=plain ;;
            double:\") state=plain ;;
            double:\\)
                if ((i + 1 < ${#text})) && [[ ${text:i+1:1} == [\\\"\`\$] ]]; then
                    ((i++))
                    out+=${text:i:1}
                else
                    out+=\\
                fi
                ;;
            *) out+=$char ;;
        esac
    done
    printf %s "$out"
}
_robotou_quote_plain() {
    local text=$1 keep_tilde=$2 out= char code i
    for ((i = 0; i < ${#text}; i++)); do
        char=${text:i:1}
        printf -v code %d "'$char"
        case $char in
            [A-Za-z0-9_./:,+@%-]) out+=$char ;;
            '~')
                if ((i == 0 && keep_tilde)); then out+=~; else out+=\\~; fi
                ;;
            *)
                if ((code > 127)); then out+=$char; else out+=\\$char; fi
                ;;
        esac
    done
    printf %s "$out"
}
_robotou_quote_double() {
    local text=$1 out= char i
    for ((i = 0; i < ${#text}; i++)); do
        char=${text:i:1}
        case $char in
            [\\\"\$\`]) out+=\\$char ;;
            *) out+=$char ;;
        esac
    done
    printf %s "$out"
}
_robotou_quote_single() {
    local text=$1 out= char i
    for ((i = 0; i < ${#text}; i++)); do
        char=${text:i:1}
        if [[ $char == \' ]]; then out+="'\\''"; else out+=$char; fi
    done
    printf %s "$out"
}
_robotou_words() {
    local i j line ref
    local -a raw=()
    line=$COMP_LINE
    cword=$COMP_CWORD
    bash_current=${COMP_WORDS[COMP_CWORD]-}
    for ((i = 0, j = 0; i < ${#COMP_WORDS[@]}; i++, j++)); do
        while [[ $i -gt 0 && ${COMP_WORDS[i]} && -z ${COMP_WORDS[i]//:/} ]]; do
            [[ $line != [[:blank:]]* ]] && ((j >= 2)) && ((j--))
            ref="raw[$j]"
            printf -v "$ref" %s "${!ref-}${COMP_WORDS[i]}"
            ((i == COMP_CWORD)) && cword=$j
            line=${line#*"${COMP_WORDS[i]}"}
            if ((i < ${#COMP_WORDS[@]} - 1)); then
                ((i++))
            else
                break 2
            fi
            [[ $line == [[:blank:]]* ]] && ((j++))
        done
        ref="raw[$j]"
        printf -v "$ref" %s "${!ref-}${COMP_WORDS[i]}"
        line=${line#*"${COMP_WORDS[i]}"}
        ((i == COMP_CWORD)) && cword=$j
    done
    quoted_current=${raw[cword]-}
    words=()
    for i in "${!raw[@]}"; do
        words[i]=$(_robotou_unquote "${raw[i]}")
    done
}
_robotou_context() {
    local text=$quoted_current logical= char i open=0
    quote=plain
    replace_prefix=
    keep_tilde=0
    for ((i = 0; i < ${#text}; i++)); do
        char=${text:i:1}
        case $quote:$char in
            plain:\\)
                ((i++))
                ((i < ${#text})) && logical+=${text:i:1}
                ;;
            plain:\') quote=single; open=${#logical} ;;
            plain:\") quote=double; open=${#logical} ;;
            single:\') quote=plain ;;
            double:\") quote=plain ;;
            double:\\)
                if ((i + 1 < ${#text})) && [[ ${text:i+1:1} == [\\\"\`\$] ]]; then
                    ((i++))
                    logical+=${text:i:1}
                else
                    logical+=\\
                fi
                ;;
            *) logical+=$char ;;
        esac
    done
    if [[ $quote != plain ]]; then
        replace_prefix=${logical:0:open}
    elif [[ $current == *:* && $COMP_WORDBREAKS == *:* && $bash_current != "$quoted_current" ]]; then
        # Bash replaces its split part, except that a part made only of word breaks stays in place.
        replace_prefix=${quoted_current%"$bash_current"}
        [[ -z ${bash_current//:/} ]] && replace_prefix+=$bash_current
        replace_prefix=$(_robotou_unquote "$replace_prefix")
    fi
    [[ $quote == plain && $quoted_current == '~/'* ]] && keep_tilde=1
}
_robotou_complete() {
    local candidate common completion_current current cword display_marker display_quote i is_directory
    local quote replace_prefix keep_tilde rendered rendered_current request_component request_parent swap
    local -a words request_words reply_candidates=() reply_directories=()
    COMPREPLY=()
    # Bash 3 has no per-invocation nospace option. Loading is harmless, but it offers nothing.
    type -t compopt >/dev/null || return 0
    _robotou_words
    current=${words[cword]-}
    _robotou_context
    request_words=("${words[@]}")
    # On Unix a backslash can be in a name, while the cross-platform folder lookup treats it as a
    # separator. Broaden only the final component, keeping its real parent for the lookup.
    if [[ $OSTYPE != msys* && $OSTYPE != cygwin* && ${current##*/} == *\\* ]]; then
        request_parent=
        request_component=$current
        if [[ $current == */* ]]; then
            request_parent=${current%/*}/
            request_component=${current##*/}
        fi
        request_words[cword]=$request_parent${request_component%%\\*}
    fi
    while IFS=$'\t' read -r candidate _; do
        [[ -n $candidate && $candidate == "$current"* ]] || continue
        [[ $quote == double && $candidate == *'!'* ]] && continue
        is_directory=0
        [[ $candidate == */ ]] && is_directory=1
        if [[ -n $replace_prefix ]]; then
            [[ $candidate == "$replace_prefix"* ]] || continue
            candidate=${candidate#"$replace_prefix"}
        fi
        reply_candidates+=("$candidate")
        case $quote in
            single) rendered=$(_robotou_quote_single "$candidate") ;;
            double) rendered=$(_robotou_quote_double "$candidate") ;;
            *) rendered=$(_robotou_quote_plain "$candidate" "$keep_tilde") ;;
        esac
        COMPREPLY+=("$rendered")
        reply_directories+=("$is_directory")
    done < <(command robotou __complete --groups "$((cword - 1))" -- "${request_words[@]:1}" 2>/dev/null)
    # The list comes grouped (commands, options, sessions, folders, ...): keep that order.
    compopt -o nosort 2>/dev/null
    if [[ ${#COMPREPLY[@]} -gt 1 ]]; then
        common=${reply_candidates[0]}
        for candidate in "${reply_candidates[@]:1}"; do
            while [[ $candidate != "$common"* ]]; do
                common=${common:0:${#common}-1}
            done
        done
        completion_current=$current
        [[ -n $replace_prefix ]] && completion_current=${current#"$replace_prefix"}
        # Only without quotes: inside them bash closes the quote after a single offer, and the
        # shared part would end the argument. There the names are listed and nothing is inserted.
        if [[ $quote == plain ]] && ((${#common} > ${#completion_current})); then
            rendered=$(_robotou_quote_plain "$common" "$keep_tilde")
            COMPREPLY=("$rendered")
            compopt -o nospace
            return
        fi
        case $quote in
            single)
                rendered_current=$(_robotou_quote_single "$completion_current")
                display_quote="''"
                display_marker="'"
                ;;
            double)
                rendered_current=$(_robotou_quote_double "$completion_current")
                display_quote='""'
                display_marker='"'
                ;;
            *)
                rendered_current=$(_robotou_quote_plain "$completion_current" "$keep_tilde")
                display_quote="''"
                display_marker="'"
                ;;
        esac
        # Put an empty quote just after what was typed, so Bash displays the names but shares no
        # more rendered text. If every name must close the open quote there, list the safe data
        # directly because letting Bash share that quote would close the argument.
        i=-1
        for candidate in "${!COMPREPLY[@]}"; do
            if [[ ${COMPREPLY[candidate]} != "$rendered_current"* ]]; then
                COMPREPLY=()
                return
            fi
            rendered=${COMPREPLY[candidate]#"$rendered_current"}
            [[ $i == -1 && $rendered != "$display_marker"* ]] && i=$candidate
        done
        if ((i < 0)); then
            printf '\n'
            printf '%s\n' "${reply_candidates[@]}"
            COMPREPLY=()
            return
        fi
        if ((i != 0)); then
            swap=${COMPREPLY[0]}
            COMPREPLY[0]=${COMPREPLY[i]}
            COMPREPLY[i]=$swap
        fi
        COMPREPLY[1]=$rendered_current$display_quote${COMPREPLY[1]#"$rendered_current"}
    fi
    if [[ ${#COMPREPLY[@]} -eq 1 && ${reply_directories[0]} == 1 ]]; then
        [[ $quote == single ]] && COMPREPLY[0]+="'"
        [[ $quote == double ]] && COMPREPLY[0]+='"'
        compopt -o nospace
    fi
}
complete -F _robotou_complete robotou
"#;

const ZSH: &str = r#"# robotou completion
(( $+functions[compdef] )) || { autoload -Uz compinit && compinit }
_robotou() {
    local row candidate rest description group current_group
    local -a rows candidates descriptions
    rows=("${(@f)$(command robotou __complete --groups "$((CURRENT - 2))" -- "${(@)words[2,-1]}" 2>/dev/null)}")
    # Rows come grouped; each group is added under its heading, in the order given.
    _robotou_add_group() {
        (( ${#candidates} )) || return
        # compadd quotes metacharacters unless -Q asks it not to.
        compadd -V "$current_group" -X "$current_group" -f -d descriptions -- "${candidates[@]}"
        candidates=()
        descriptions=()
    }
    for row in "${rows[@]}"; do
        [[ "$row" == *$'\t'* ]] || continue
        candidate="${row%%$'\t'*}"
        rest="${row#*$'\t'}"
        description="${rest%%$'\t'*}"
        group="${rest#*$'\t'}"
        if [[ "$group" != "$current_group" ]]; then
            _robotou_add_group
            current_group="$group"
        fi
        candidates+=("$candidate")
        descriptions+=("$description")
    done
    _robotou_add_group
}
compdef _robotou robotou
"#;

const FISH: &str = r#"# robotou completion
function __robotou_complete
    # The words before the one at the cursor, that one up to the cursor, and those after it.
    set -l before (commandline -opc)
    set -l after (commandline -op)
    set -e after[1..(count $before)]
    set -l token (commandline -t)
    if test -n "$token"
        set -e after[1]
    end
    set -e before[1]
    set -l current (commandline -ct)
    command robotou __complete (count $before) -- $before "$current" $after 2>/dev/null
end
# fish escapes completion candidates when it inserts them into the command line. -k keeps the
# grouped order robotou gives (commands, options, sessions, folders, ...).
complete -c robotou -f -k -a '(__robotou_complete)'
"#;

const POWERSHELL: &str = r#"# robotou completion
Register-ArgumentCompleter -Native -CommandName robotou -ScriptBlock {
    param($wordToComplete, $commandAst, $cursorPosition)
    $elements = @($commandAst.CommandElements)
    $words = @()
    $position = -1
    foreach ($element in ($elements | Select-Object -Skip 1)) {
        $value = if ($null -ne $element.Value) { [string]$element.Value } else { $element.Extent.Text }
        if ($position -lt 0 -and $element.Extent.EndOffset -ge $cursorPosition) {
            $position = $words.Count
            if ($element.Extent.StartOffset -gt $cursorPosition) { $words += '' }
        }
        $words += $value
    }
    if ($position -lt 0) {
        $position = $words.Count
        $words += ''
    }
    # Before 7.3 PowerShell leaves out empty arguments, so an empty word is passed as quotes.
    if ($PSVersionTable.PSVersion -lt [version]'7.3') {
        $words = @($words | ForEach-Object { if ($_ -eq '') { '""' } else { $_ } })
    }
    $command = $elements[0].Value
    # The rows come grouped, and PowerShell keeps their order.
    & $command __complete --groups $position -- @words 2>$null | ForEach-Object {
        $parts = $_.Split("`t")
        if ($parts.Count -ge 2) {
            $candidate = $parts[0]
            $description = $parts[1]
            if ($parts.Count -ge 3) { $description = $parts[2] + ': ' + $description }
            # Single-quoted PowerShell strings are verbatim; doubled quotes stay data.
            $completion = $candidate
            if ($candidate -notmatch '^[A-Za-z0-9_./\\:-]+$') {
                $completion = "'" + $candidate.Replace("'", "''") + "'"
            }
            [System.Management.Automation.CompletionResult]::new(
                $completion, $candidate, 'ParameterValue', $description)
        }
    }
}
"#;

#[derive(Debug, Clone)]
struct InstallEnv {
    home: PathBuf,
    documents: PathBuf,
    xdg_data: Option<PathBuf>,
    modify_startup: bool,
    bash_completion: bool,
    powershell_core: bool,
}

impl InstallEnv {
    fn current() -> Result<Self, String> {
        let home = directories::BaseDirs::new()
            .map(|dirs| dirs.home_dir().to_path_buf())
            .ok_or_else(|| t!("HOME is not set"))?;
        let documents = directories::UserDirs::new()
            .and_then(|dirs| dirs.document_dir().map(Path::to_path_buf))
            .unwrap_or_else(|| home.join("Documents"));
        let powershell_core = std::env::var("SHELL")
            .ok()
            .and_then(|shell| Path::new(&shell).file_stem()?.to_str().map(str::to_owned))
            .is_some_and(|shell| shell.eq_ignore_ascii_case("pwsh"))
            || std::env::var("PSModulePath").is_ok_and(|paths| {
                paths
                    .replace('\\', "/")
                    .to_ascii_lowercase()
                    .contains("/powershell/modules")
            });
        Ok(Self {
            home,
            documents,
            xdg_data: std::env::var_os("XDG_DATA_HOME").map(PathBuf::from),
            modify_startup: std::env::var("ROBOTOU_NO_MODIFY_PATH")
                .map_or(true, |value| value != "1"),
            bash_completion: Path::new("/usr/share/bash-completion/bash_completion").exists()
                || Path::new("/etc/bash_completion").exists(),
            powershell_core,
        })
    }
}

fn install_command(shell: Option<Shell>) -> Result<(), String> {
    let shell = shell
        .or_else(detect_shell)
        .ok_or_else(|| t!("cannot tell the shell; give bash, zsh, fish or powershell"))?;
    for message in install(shell, &InstallEnv::current()?)? {
        println!("{message}");
    }
    Ok(())
}

fn detect_shell() -> Option<Shell> {
    if cfg!(windows) {
        return Some(Shell::Pwsh);
    }
    let shell = std::env::var("SHELL").ok()?;
    let name = Path::new(&shell).file_stem()?.to_str()?;
    Shell::parse(name)
}

fn install(shell: Shell, env: &InstallEnv) -> Result<Vec<String>, String> {
    let (path, startup) = install_paths(shell, env);
    let text = script(shell);
    let mut messages = Vec::new();
    if path.exists() {
        let old = std::fs::read_to_string(&path).unwrap_or_default();
        if old == text {
            messages.push(t!(
                "completion for {shell} is already installed at {path}",
                shell = shell.name(),
                path = path.display()
            ));
        } else if !old.starts_with(MARKER) {
            return Err(t!(
                "{path} already exists and is not robotou's; it was not overwritten",
                path = path.display()
            ));
        } else {
            std::fs::write(&path, text)
                .map_err(|e| t!("cannot write {path}: {e}", path = path.display(), e))?;
            messages.push(t!(
                "updated completion for {shell} at {path}",
                shell = shell.name(),
                path = path.display()
            ));
        }
    } else {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| t!("cannot create {path}: {e}", path = parent.display(), e))?;
        }
        std::fs::write(&path, text)
            .map_err(|e| t!("cannot write {path}: {e}", path = path.display(), e))?;
        messages.push(t!(
            "installed completion for {shell} at {path}",
            shell = shell.name(),
            path = path.display()
        ));
    }

    if let Some((rc, line)) = startup {
        if env.modify_startup {
            match add_startup_line(&rc, &line)? {
                StartupChange::Added | StartupChange::AlreadyPresent => messages.push(t!(
                    "enabled completion in {path}; open a new shell",
                    path = rc.display()
                )),
                StartupChange::Manual => messages.push(t!(
                    "could not decode {path}; it was left alone; add this line: {line}",
                    path = rc.display(),
                    line
                )),
            }
        } else {
            messages.push(t!(
                "startup files were left alone; source {path} in the open shell",
                path = path.display()
            ));
        }
    } else {
        messages.push(t!(
            "open a new {shell} shell to use completion",
            shell = shell.name()
        ));
    }
    if shell == Shell::Bash && !env.bash_completion {
        messages.push(t!(
            "bash-completion was not found; the script also works when sourced"
        ));
    }
    Ok(messages)
}

fn install_paths(shell: Shell, env: &InstallEnv) -> (PathBuf, Option<(PathBuf, String)>) {
    match shell {
        Shell::Bash => {
            let data = env
                .xdg_data
                .clone()
                .unwrap_or_else(|| env.home.join(".local/share"));
            let path = data.join("bash-completion/completions/robotou");
            let startup = (!env.bash_completion).then(|| {
                let rc = env.home.join(".bashrc");
                let line = format!(". {} {STARTUP_MARKER}", sh_quote(&path));
                (rc, line)
            });
            (path, startup)
        }
        Shell::Fish => (env.home.join(".config/fish/completions/robotou.fish"), None),
        Shell::Zsh => {
            let path = env.home.join(".local/share/robotou/completions/_robotou");
            let rc = env.home.join(".zshrc");
            let line = format!("source {} {STARTUP_MARKER}", sh_quote(&path));
            (path, Some((rc, line)))
        }
        Shell::Pwsh => {
            let dir = if cfg!(windows) {
                let folder = if env.powershell_core {
                    "PowerShell"
                } else {
                    "WindowsPowerShell"
                };
                env.documents.join(folder)
            } else {
                env.home.join(".config/powershell")
            };
            let path = dir.join("robotou-completion.ps1");
            let rc = dir.join("Microsoft.PowerShell_profile.ps1");
            let line = format!(". {} {STARTUP_MARKER}", powershell_quote(&path));
            (path, Some((rc, line)))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupChange {
    Added,
    AlreadyPresent,
    Manual,
}

#[derive(Debug, Clone, Copy)]
enum TextEncoding {
    Utf8 { bom: bool },
    Utf16Le,
    Utf16Be,
}

fn add_startup_line(path: &Path, line: &str) -> Result<StartupChange, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return Ok(StartupChange::Manual),
    };
    let Some((old, encoding)) = decode_text(&bytes) else {
        return Ok(StartupChange::Manual);
    };
    if old
        .lines()
        .any(|old_line| old_line.contains(STARTUP_MARKER))
    {
        return Ok(StartupChange::AlreadyPresent);
    }
    let newline = if old.contains("\r\n") { "\r\n" } else { "\n" };
    let mut new = old;
    if !new.is_empty() && !new.ends_with(['\r', '\n']) {
        new.push_str(newline);
    }
    new.push_str(line);
    new.push_str(newline);
    write_beside(path, &encode_text(&new, encoding))?;
    Ok(StartupChange::Added)
}

fn decode_text(bytes: &[u8]) -> Option<(String, TextEncoding)> {
    if let Some(rest) = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        return String::from_utf8(rest.to_vec())
            .ok()
            .map(|text| (text, TextEncoding::Utf8 { bom: true }));
    }
    let (encoding, rest) = if let Some(rest) = bytes.strip_prefix(&[0xff, 0xfe]) {
        (TextEncoding::Utf16Le, rest)
    } else if let Some(rest) = bytes.strip_prefix(&[0xfe, 0xff]) {
        (TextEncoding::Utf16Be, rest)
    } else {
        return String::from_utf8(bytes.to_vec())
            .ok()
            .map(|text| (text, TextEncoding::Utf8 { bom: false }));
    };
    let (pairs, remainder) = rest.as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    let units = pairs.iter().map(|pair| match encoding {
        TextEncoding::Utf16Le => u16::from_le_bytes(*pair),
        TextEncoding::Utf16Be => u16::from_be_bytes(*pair),
        TextEncoding::Utf8 { .. } => unreachable!(),
    });
    String::from_utf16(&units.collect::<Vec<_>>())
        .ok()
        .map(|text| (text, encoding))
}

fn encode_text(text: &str, encoding: TextEncoding) -> Vec<u8> {
    match encoding {
        TextEncoding::Utf8 { bom } => {
            let mut bytes = if bom {
                vec![0xef, 0xbb, 0xbf]
            } else {
                Vec::new()
            };
            bytes.extend_from_slice(text.as_bytes());
            bytes
        }
        TextEncoding::Utf16Le | TextEncoding::Utf16Be => {
            let mut bytes = match encoding {
                TextEncoding::Utf16Le => vec![0xff, 0xfe],
                TextEncoding::Utf16Be => vec![0xfe, 0xff],
                TextEncoding::Utf8 { .. } => unreachable!(),
            };
            for unit in text.encode_utf16() {
                let pair = match encoding {
                    TextEncoding::Utf16Le => unit.to_le_bytes(),
                    TextEncoding::Utf16Be => unit.to_be_bytes(),
                    TextEncoding::Utf8 { .. } => unreachable!(),
                };
                bytes.extend_from_slice(&pair);
            }
            bytes
        }
    }
}

fn write_beside(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let target = symlink_target(path);
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|e| t!("cannot create {path}: {e}", path = parent.display(), e))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|e| t!("cannot write {path}: {e}", path = target.display(), e))?;
    if let Ok(metadata) = std::fs::metadata(&target) {
        temp.as_file()
            .set_permissions(metadata.permissions())
            .map_err(|e| t!("cannot write {path}: {e}", path = target.display(), e))?;
    }
    use std::io::Write as _;
    temp.write_all(bytes)
        .and_then(|()| temp.flush())
        .map_err(|e| t!("cannot write {path}: {e}", path = target.display(), e))?;
    temp.persist(&target).map_err(|e| {
        t!(
            "cannot write {path}: {e}",
            path = target.display(),
            e = e.error
        )
    })?;
    Ok(())
}

fn symlink_target(path: &Path) -> PathBuf {
    let mut target = path.to_path_buf();
    for _ in 0..16 {
        let Ok(metadata) = std::fs::symlink_metadata(&target) else {
            break;
        };
        if !metadata.file_type().is_symlink() {
            break;
        }
        let Ok(next) = std::fs::read_link(&target) else {
            break;
        };
        target = if next.is_absolute() {
            next
        } else {
            target.parent().unwrap_or_else(|| Path::new(".")).join(next)
        };
    }
    target
}

fn sh_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\"'\"'"))
}

fn powershell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data() -> CompletionData {
        CompletionData {
            sessions: vec![
                SavedSession {
                    name: "work".into(),
                    folder: Some(PathBuf::from("/src/work")),
                    saved: None,
                },
                SavedSession {
                    name: "plain".into(),
                    folder: None,
                    saved: None,
                },
            ],
            places: vec![PathBuf::from("/recent/app")],
            terminals: vec![RunningTerminal {
                name: "term one".into(),
                folder: "/src/work".into(),
            }],
            folders: vec!["alpha/".into(), "a space/".into()],
            files: vec!["release.zip".into()],
            programs: vec!["bash".into()],
            jobs: vec![Job {
                id: "job-1".into(),
                name: "cargo test".into(),
            }],
            hosts: vec!["dev".into(), "2001:db8::1".into()],
        }
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn resident_options_are_only_offered_for_valid_launches() {
        assert!(values(&["--res"], 0).contains(&"--resume".into()));
        assert!(values(&["--resident", "--"], 1).contains(&"--session".into()));
        assert!(!values(&["--resident", "--"], 1).contains(&"--resume".into()));
        assert!(!values(&["--resume", "--"], 1).contains(&"--fresh".into()));
    }

    #[test]
    fn candidates_come_grouped_commands_then_recent_workspaces_then_folders() {
        let words = vec![String::new()];
        let found = candidates(&words, 0, &data());
        let groups: Vec<Group> = found.iter().map(|candidate| candidate.group).collect();
        let mut sorted = groups.clone();
        sorted.sort();
        assert_eq!(groups, sorted);
        assert_eq!(
            found.iter().map(|c| c.value.as_str()).collect::<Vec<_>>(),
            [
                "update",
                "session",
                "server",
                "completions",
                "/recent/app",
                "dev:",
                "[2001:db8::1]:",
                "alpha/",
                "a space/"
            ]
        );
        assert_eq!(found[4].group, Group::Recent);
        assert_eq!(found[5].group, Group::Hosts);
        assert_eq!(found[7].group, Group::Folders);
    }

    fn values(words: &[&str], position: usize) -> Vec<String> {
        candidates(
            &words
                .iter()
                .map(|word| (*word).to_string())
                .collect::<Vec<_>>(),
            position,
            &data(),
        )
        .into_iter()
        .map(|candidate| candidate.value)
        .collect()
    }

    #[test]
    fn each_command_position_offers_only_arguments_it_accepts() {
        let first = values(&[""], 0);
        assert!(first.contains(&"update".into()));
        assert!(first.contains(&"session".into()));
        assert!(first.contains(&"server".into()));
        assert!(first.contains(&"completions".into()));
        assert!(first.contains(&"/recent/app".into()));
        assert!(first.contains(&"alpha/".into()));
        assert!(values(&["-"], 0).contains(&"--session".into()));
        assert_eq!(values(&["--session", ""], 1), ["work", "plain"]);
        assert!(!values(&["--fresh", "-"], 1).contains(&"--fresh".into()));
        assert!(!values(&["--version", "-"], 1).contains(&"-V".into()));
        assert!(!values(&["alpha/", "-"], 1).contains(&"--session".into()));
        assert!(values(&["update", "-"], 1).contains(&"--check".into()));
        assert!(values(&["update", "-"], 1).contains(&"--from".into()));
        assert_eq!(values(&["update", "--check", "--pr"], 2), ["--preview"]);
        assert!(!values(&["update", "--preview", "-"], 2).contains(&"--from".into()));
        assert!(!values(&["update", "--preview", "-"], 2).contains(&"--preview".into()));
        assert!(!values(&["update", "-", "--from", "release.zip"], 1).contains(&"--preview".into()));
        assert_eq!(values(&["update", "--from", "rel"], 2), ["release.zip"]);
        assert!(values(&["session", ""], 1).contains(&"list".into()));
        let delete = values(&["session", "delete", ""], 2);
        assert!(delete.contains(&"work".into()) && delete.contains(&"plain".into()));
        let rename = values(&["session", "rename", ""], 2);
        assert!(rename.contains(&"work".into()) && rename.contains(&"plain".into()));
        assert!(values(&["session", "list", "-"], 2).contains(&"--json".into()));
        assert!(!values(&["update", "--check", "-"], 2).contains(&"--check".into()));
        assert!(values(&["server", ""], 1).contains(&"attach".into()));
        assert!(values(&["server", ""], 1).contains(&"workspaces".into()));
        assert!(values(&["server", "attach", "term one", "-"], 3).contains(&"--workspace".into()));
        assert_eq!(
            values(&["server", "attach", "term one", "--workspace", ""], 4),
            ["alpha/", "a space/"]
        );
        assert!(values(&["server", ""], 1).contains(&"stdio".into()));
        assert_eq!(values(&["server", "attach", ""], 2), ["term one"]);
        assert_eq!(values(&["server", "kill", ""], 2), ["term one"]);
        assert_eq!(values(&["server", "label", ""], 2), ["term one"]);
        assert_eq!(values(&["server", "watch-label", ""], 2), ["term one"]);
        assert_eq!(values(&["server", "interrupt", ""], 2), ["term one"]);
        assert_eq!(values(&["server", "logs", ""], 2), ["job-1"]);
        assert!(!values(&["server", "attach", "-"], 2).contains(&"--cwd".into()));
        assert_eq!(
            values(&["server", "attach", "--dir", "/tmp", ""], 4),
            ["term one"]
        );
        assert!(values(&["server", "attach", "term one", "-"], 3).contains(&"--cwd".into()));
        assert!(values(&["server", "attach", "--cwd", ""], 3).is_empty());
        assert_eq!(
            values(&["server", "attach", "term one", "--cwd", ""], 4),
            ["alpha/", "a space/"]
        );
        assert!(
            values(&["server", "attach", "term one", "--shell", ""], 4).contains(&"bash".into())
        );
        assert_eq!(values(&["me@"], 0), ["me@dev:", "me@[2001:db8::1]:"]);
        assert!(values(&["session", "rename", "-"], 2).contains(&"--help".into()));
        assert!(values(&["session", "rename", "old", "-"], 3).is_empty());
        assert_eq!(
            values(&["completions", ""], 1),
            ["install", "bash", "zsh", "fish", "powershell"]
        );
        assert_eq!(values(&["completions", "install", ""], 2), SHELLS);
    }

    #[test]
    fn every_public_server_context_is_listed_and_internal_ones_are_hidden() {
        let listed = values(&["server", ""], 1);
        let expected: Vec<String> = SERVER_COMMANDS
            .iter()
            .map(|(command, _)| (*command).to_string())
            .collect();
        assert_eq!(listed, expected);
        assert!(!listed.contains(&"keep".into()));
        assert!(!listed.contains(&"__complete".into()));

        for command in [
            "run",
            "stdio",
            "list",
            "jobs",
            "restart",
            "stop",
            "status",
            "uninstall",
        ] {
            assert!(
                values(&["server", command, "extra", ""], 3).is_empty(),
                "{command} accepted an impossible positional context"
            );
        }
        for command in ["attach", "kill", "interrupt", "logs"] {
            assert!(
                values(&["server", command, "one", "two"], 3).is_empty(),
                "{command} accepted too many positional arguments"
            );
        }
    }

    #[test]
    fn parser_contexts_validate_both_sides_and_public_arities() {
        let cases: &[(&[&str], usize, &str, bool)] = &[
            (&["--fresh", ""], 1, "dev:", true),
            (&["", "--session", "work"], 0, "alpha/", false),
            (&["session", "list", "--j", "--json"], 2, "--json", false),
            (&["session", "delete", "wo", "other"], 2, "work", false),
            (&["session", "rename", "", "new"], 2, "work", true),
            (&["session", "li", "--json"], 1, "list", true),
            (&["update", "-", "--check"], 1, "--check", false),
            (&["update", "--fr", "release.zip"], 1, "--from", true),
            (&["update", "--from", "rel"], 2, "release.zip", true),
            (&["server", "at", "terminal-name"], 1, "attach", true),
            (
                &["server", "at", "terminal-name", "--shell", "/bin/bash"],
                1,
                "attach",
                true,
            ),
            (
                &["server", "attach", "terminal-name", "--sh", "/bin/bash"],
                3,
                "--shell",
                true,
            ),
            (&["server", "kill", "", "other"], 2, "term one", false),
            (&["server", "logs", "job", "--follow"], 2, "job-1", true),
            (&["server", "logs", "--follow", "jo"], 3, "job-1", false),
            (
                &["server", "attach", "--cwd", "/tmp", "te"],
                4,
                "term one",
                false,
            ),
            (&["completions", "install", ""], 2, "bash", true),
            (&["completions", "", "bash"], 1, "install", true),
            (&["completions", "ba", "bash"], 1, "bash", false),
            (&["completions", "install", "ba", "extra"], 2, "bash", false),
        ];
        for (words, position, candidate, expected) in cases {
            let found = values(words, *position);
            assert_eq!(
                found.iter().any(|value| value == candidate),
                *expected,
                "{words:?} at {position}: {found:?}"
            );
        }
    }

    #[test]
    fn program_provider_keeps_directories_and_only_executable_files() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("tools");
        let executable = temp.path().join("tool");
        let text = temp.path().join("todo.txt");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(&executable, b"").unwrap();
        std::fs::write(&text, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(windows)]
        let executable = {
            let path = temp.path().join("tool.EXE");
            std::fs::rename(&executable, &path).unwrap();
            path
        };
        let typed = format!("{}{}to", temp.path().display(), std::path::MAIN_SEPARATOR);
        let (folders, programs) = program_completions(&typed, 10);
        assert!(folders.iter().any(|value| value.ends_with("tools/")));
        assert!(programs
            .iter()
            .any(|value| value == &executable.to_string_lossy()));
        assert!(!programs.iter().any(|value| value.ends_with("todo.txt")));
    }

    #[test]
    fn directory_only_provider_does_not_spend_its_result_quota_on_files() {
        let temp = tempfile::tempdir().unwrap();
        for index in 0..50 {
            std::fs::write(temp.path().join(format!("file-{index:02}")), b"").unwrap();
        }
        std::fs::create_dir(temp.path().join("folder-last")).unwrap();
        let typed = format!("{}{}", temp.path().display(), std::path::MAIN_SEPARATOR);
        let (folders, files) = workspaces::path_completions(&typed, 1, false);
        assert!(files.is_empty());
        assert_eq!(folders.len(), 1);
        assert!(folders[0].ends_with("folder-last/"));
    }

    #[test]
    fn fixed_candidates_survive_providers_that_gave_nothing_and_a_slow_catalog() {
        let words = ["-".to_string()];
        let context = CompletionContext::at(&words, 0);
        let offered = robotou_core::i18n::with_lang(robotou_core::i18n::Lang::ZhCn, || {
            candidates_with_context(&words, 0, &context, &CompletionData::default())
        });
        assert!(offered.iter().any(|candidate| candidate.value == "--help"));
    }

    #[test]
    fn candidate_validation_is_bounded_by_count() {
        let words = ["--session".to_string(), String::new()];
        let context = CompletionContext::at(&words, 1);
        let mut many = data();
        many.sessions = (0..MAX_VALIDATED * 2)
            .map(|index| SavedSession {
                name: format!("s{index:05}"),
                ..many.sessions[0].clone()
            })
            .collect();
        let offered = candidates_with_context(&words, 1, &context, &many);
        assert_eq!(offered.len(), MAX_CANDIDATES.min(MAX_VALIDATED));
    }

    #[test]
    fn words_after_the_cursor_rule_out_invalid_candidates() {
        assert!(!values(&["", "--session", "work"], 0).contains(&"alpha/".into()));
        assert!(values(&["--session", "", "alpha/"], 1).is_empty());
        assert!(!values(&["update", "-", "--check"], 1).contains(&"--check".into()));
        assert!(!values(&["--fresh", "-", "--fresh"], 1).contains(&"--fresh".into()));
        assert!(!values(&["server", "-", "--dir", "/tmp"], 1).contains(&"--dir".into()));
        assert!(values(&["--help", ""], 1).is_empty());
        assert!(values(&["update", "--help", ""], 2).is_empty());
        assert!(values(&["session", "list", "--help", ""], 3).is_empty());
    }

    #[test]
    fn server_dir_is_used_on_either_side_of_the_cursor() {
        let words = ["server", "--dir", "/tmp/custom", "attach", ""].map(str::to_string);
        assert_eq!(
            server_place(&CompletionContext::at(&words, 4))
                .unwrap()
                .dir(),
            Path::new("/tmp/custom")
        );
        let words = ["server", "attach", "", "--dir", "/tmp/after"].map(str::to_string);
        assert_eq!(
            server_place(&CompletionContext::at(&words, 2))
                .unwrap()
                .dir(),
            Path::new("/tmp/after")
        );
    }

    #[test]
    fn control_characters_are_never_safe_to_print() {
        assert!(safe("space $() : ~ 日本語"));
        assert!(!safe("line\nbreak"));
        assert!(!safe("tab\there"));
        assert!(!safe("escape\u{1b}"));
    }

    #[test]
    fn installing_twice_adds_one_line_and_does_not_replace_a_foreign_file() {
        let temp = tempfile::tempdir().unwrap();
        let env = InstallEnv {
            home: temp.path().to_path_buf(),
            documents: temp.path().join("Documents"),
            xdg_data: Some(temp.path().join("data")),
            modify_startup: true,
            bash_completion: false,
            powershell_core: true,
        };
        install(Shell::Bash, &env).unwrap();
        install(Shell::Bash, &env).unwrap();
        let rc = std::fs::read_to_string(temp.path().join(".bashrc")).unwrap();
        assert_eq!(rc.matches(STARTUP_MARKER).count(), 1);

        let fish = temp.path().join(".config/fish/completions/robotou.fish");
        std::fs::create_dir_all(fish.parent().unwrap()).unwrap();
        std::fs::write(&fish, "foreign\n").unwrap();
        assert!(install(Shell::Fish, &env).is_err());
        assert_eq!(std::fs::read_to_string(fish).unwrap(), "foreign\n");
    }

    #[test]
    fn powershell_profile_keeps_utf16_and_gets_one_marker() {
        let temp = tempfile::tempdir().unwrap();
        let env = InstallEnv {
            home: temp.path().to_path_buf(),
            documents: temp.path().join("Documents"),
            xdg_data: None,
            modify_startup: true,
            bash_completion: true,
            powershell_core: true,
        };
        let (_, startup) = install_paths(Shell::Pwsh, &env);
        let (profile, _) = startup.unwrap();
        std::fs::create_dir_all(profile.parent().unwrap()).unwrap();
        std::fs::write(
            &profile,
            encode_text("Write-Host 'hello'\r\n", TextEncoding::Utf16Le),
        )
        .unwrap();

        install(Shell::Pwsh, &env).unwrap();
        let once = std::fs::read(&profile).unwrap();
        install(Shell::Pwsh, &env).unwrap();
        let twice = std::fs::read(&profile).unwrap();

        assert_eq!(once, twice);
        let (text, encoding) = decode_text(&twice).unwrap();
        assert!(matches!(encoding, TextEncoding::Utf16Le));
        assert_eq!(text.matches(STARTUP_MARKER).count(), 1);
        assert!(!text.replace("\r\n", "").contains('\n'));
    }

    #[test]
    fn undecodable_startup_file_is_left_for_a_manual_line() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("profile");
        let bytes = [0xff, 0xfe, 0x00];
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(
            add_startup_line(&path, "source completion"),
            Ok(StartupChange::Manual)
        );
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }

    #[cfg(unix)]
    #[test]
    fn startup_symlink_stays_a_symlink() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("real-rc");
        let link = temp.path().join("rc");
        std::fs::write(&target, "existing\n").unwrap();
        symlink(&target, &link).unwrap();
        assert_eq!(
            add_startup_line(&link, "source completion").unwrap(),
            StartupChange::Added
        );
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(std::fs::read_to_string(target)
            .unwrap()
            .contains("source completion"));
    }
}
