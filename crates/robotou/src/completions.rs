//! Shell completion for robotou's hand-written command line.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use robotou_core::t;

use crate::workspaces;

const MARKER: &str = "# robotou completion";
const STARTUP_MARKER: &str = "# robotou: completions";
const SHELLS: [&str; 4] = ["bash", "zsh", "fish", "powershell"];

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

/// The kinds of candidates, in the order the shells list them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Group {
    Commands,
    Options,
    Sessions,
    Recent,
    Folders,
    Terminals,
    Shells,
}

impl Group {
    /// The heading zsh shows above the group, and the tag it groups by.
    fn heading(self) -> String {
        match self {
            Group::Commands => t!("commands"),
            Group::Options => t!("options"),
            Group::Sessions => t!("saved sessions"),
            Group::Recent => t!("recent workspaces"),
            Group::Folders => t!("folders"),
            Group::Terminals => t!("terminals"),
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
    /// An option when it starts with `-`, else a command; [`Candidate::in_group`] says otherwise.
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

#[derive(Debug, Default)]
struct CompletionData {
    sessions: Vec<SavedSession>,
    places: Vec<PathBuf>,
    terminals: Vec<RunningTerminal>,
    folders: Vec<String>,
}

/// Handles `robotou completions ...`.
pub fn command(args: &[String]) -> Result<(), String> {
    match args {
        [install] if install == "install" => install_command(None),
        [install, shell] if install == "install" => {
            let shell = Shell::parse(shell).ok_or_else(|| t!("unknown shell: {shell}", shell))?;
            install_command(Some(shell))
        }
        [shell] => {
            let shell = Shell::parse(shell).ok_or_else(|| t!("unknown shell: {shell}", shell))?;
            print!("{}", script(shell));
            Ok(())
        }
        _ => Err(t!(
            "usage: robotou completions bash|zsh|fish|powershell|install [shell]"
        )),
    }
}

/// Handles hidden `robotou __complete <position> -- <words...>` without errors or side effects.
pub fn hidden(args: &[String]) {
    // Scripts from this version ask for a third column, the group's heading; older installed
    // scripts read two.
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
    let current = words.get(position).map_or("", String::as_str);
    let data = runtime_data(words, position, current);
    for candidate in candidates(words, position, &data) {
        if !(safe(&candidate.value) && safe(&candidate.description)) {
            continue;
        }
        if groups {
            let heading = candidate.group.heading();
            println!("{}\t{}\t{heading}", candidate.value, candidate.description);
        } else {
            println!("{}\t{}", candidate.value, candidate.description);
        }
    }
}

fn safe(text: &str) -> bool {
    !text.chars().any(char::is_control)
}

fn runtime_data(words: &[String], position: usize, current: &str) -> CompletionData {
    let sessions = if word_before(words, position) == Some("--session")
        || (words.first().is_some_and(|word| word == "session")
            && position == 2
            && words
                .get(1)
                .is_some_and(|command| matches!(command.as_str(), "rename" | "delete")))
    {
        workspaces::named_session_names()
            .into_iter()
            .map(|name| {
                let saved = robotou_core::session::session_path(&name)
                    .and_then(|path| std::fs::metadata(path).ok())
                    .and_then(|metadata| metadata.modified().ok());
                SavedSession {
                    name,
                    folder: None,
                    saved,
                }
            })
            .collect()
    } else {
        Vec::new()
    };
    let places = if position == 0 {
        workspaces::recent()
            .into_iter()
            .filter_map(|place| match place {
                workspaces::Place::Local(path) if path.is_dir() => Some(path),
                _ => None,
            })
            .collect()
    } else {
        Vec::new()
    };
    let folders = if needs_folders(words, position, current) {
        bounded_folders(current)
    } else {
        Vec::new()
    };
    let terminals = if needs_terminals(words, position) {
        running_terminals(server_place(words, position))
    } else {
        Vec::new()
    };
    CompletionData {
        sessions,
        places,
        terminals,
        folders,
    }
}

fn word_before(words: &[String], position: usize) -> Option<&str> {
    position
        .checked_sub(1)
        .and_then(|index| words.get(index))
        .map(String::as_str)
}

fn other_words(words: &[String], position: usize) -> Vec<&str> {
    words
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != position)
        .map(|(_, word)| word.as_str())
        .collect()
}

fn needs_folders(words: &[String], position: usize, current: &str) -> bool {
    if current.starts_with('-') {
        return false;
    }
    match (position != 0)
        .then(|| words.first().map(String::as_str))
        .flatten()
    {
        Some("update" | "completions" | "session") => false,
        Some("server") => matches!(word_before(words, position), Some("--dir" | "--cwd")),
        _ if word_before(words, position) == Some("--session") => false,
        _ => {
            let other = other_words(words, position);
            !has_any(&other, &["--session"]) && !root_folder_except(words, position)
        }
    }
}

fn bounded_folders(current: &str) -> Vec<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let current = current.to_string();
    std::thread::spawn(move || {
        let _ = tx.send(workspaces::folder_completions(&current, 100));
    });
    rx.recv_timeout(Duration::from_millis(20))
        .unwrap_or_default()
}

fn needs_terminals(words: &[String], position: usize) -> bool {
    if position == 0 || words.first().is_none_or(|word| word != "server") {
        return false;
    }
    let rest = other_words(words, position);
    matches!(server_command(&rest[1..]), Some("attach" | "kill"))
        && word_before(words, position)
            .is_none_or(|word| !matches!(word, "--dir" | "--cwd" | "--shell"))
}

fn server_place(words: &[String], position: usize) -> Option<robotou_server::Place> {
    let mut index = 1;
    while index < words.len() {
        if index != position && words[index] == "--dir" {
            let value = index + 1;
            if value != position {
                return words
                    .get(value)
                    .map(|dir| robotou_server::Place::at(dir.clone()));
            }
        }
        index += 1;
    }
    robotou_server::Place::user().ok()
}

/// Lists an already-running server on another thread: completion never starts one or waits on it.
fn running_terminals(place: Option<robotou_server::Place>) -> Vec<RunningTerminal> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut sessions = Vec::new();
        if let Some(place) = place {
            let mut places = vec![place.clone()];
            places.extend(place.running_beside());
            for place in places {
                let listed = robotou_server::Client::connect(&place)
                    .and_then(|client| client.list())
                    .unwrap_or_default();
                sessions.extend(listed.into_iter().map(|session| RunningTerminal {
                    name: session.name,
                    folder: session.dir,
                }));
            }
        }
        let _ = tx.send(sessions);
    });
    rx.recv_timeout(Duration::from_millis(20))
        .unwrap_or_default()
}

fn candidates(words: &[String], position: usize, data: &CompletionData) -> Vec<Candidate> {
    let current = words.get(position).map_or("", String::as_str);
    let command = (position != 0)
        .then(|| words.first().map(String::as_str))
        .flatten();
    let mut found = match command {
        Some("update") => update_candidates(words, position, current),
        Some("session") => session_command_candidates(words, position, current, data),
        Some("server") => server_candidates(words, position, current, data),
        Some("completions") => completions_candidates(words, position, current),
        _ => root_candidates(words, position, current, data),
    };
    found.retain(|candidate| candidate.value.starts_with(current));
    let mut seen = HashSet::new();
    found.retain(|candidate| seen.insert(candidate.value.clone()));
    // Stable: each group keeps its own order.
    found.sort_by_key(|candidate| candidate.group);
    found
}

fn root_candidates(
    words: &[String],
    position: usize,
    current: &str,
    data: &CompletionData,
) -> Vec<Candidate> {
    let other = other_words(words, position);
    let has_session = has_any(&other, &["--session"]);
    let has_folder = root_folder_except(words, position);
    if word_before(words, position) == Some("--session") {
        return if has_folder {
            Vec::new()
        } else {
            session_candidates(data)
        };
    }
    if current.starts_with('-') {
        let mut options = Vec::new();
        add_option(&mut options, &other, "--fresh", t!("new workspace"));
        if !has_any(&other, &["--version", "-V"]) {
            options.push(Candidate::new("--version", t!("print the version")));
            options.push(Candidate::new("-V", t!("print the version")));
        }
        if !has_any(&other, &["--help", "-h"]) {
            options.push(Candidate::new("--help", t!("show help")));
            options.push(Candidate::new("-h", t!("show help")));
        }
        if !has_folder && !has_session {
            add_option(&mut options, &other, "--session", t!("saved session"));
        }
        return options;
    }
    if has_folder || has_session {
        return Vec::new();
    }
    let mut found = Vec::new();
    if position == 0 && other.is_empty() {
        found.extend([
            Candidate::new("update", t!("install the newest build")),
            Candidate::new("session", t!("manage saved sessions")),
            Candidate::new("server", t!("kept terminal server")),
            Candidate::new("completions", t!("shell completion")),
        ]);
        found.extend(data.places.iter().map(|path| {
            Candidate::new(workspaces::tilde(path), t!("recent workspace")).in_group(Group::Recent)
        }));
    }
    found.extend(
        data.folders
            .iter()
            .cloned()
            .map(|folder| Candidate::new(folder, t!("folder")).in_group(Group::Folders)),
    );
    found
}

fn root_folder_except(words: &[String], position: usize) -> bool {
    let mut index = 0;
    while index < words.len() {
        if index == position {
            index += 1;
            continue;
        }
        if words[index] == "--session" {
            index += 1;
            if index != position {
                index += 1;
            }
            continue;
        }
        if !words[index].starts_with('-') {
            return true;
        }
        index += 1;
    }
    false
}

fn session_candidates(data: &CompletionData) -> Vec<Candidate> {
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

fn session_command_candidates(
    words: &[String],
    position: usize,
    current: &str,
    data: &CompletionData,
) -> Vec<Candidate> {
    let other = other_words(words, position);
    if position == 1 {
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
    match words.get(1).map(String::as_str) {
        Some("rename" | "delete") if position == 2 && !current.starts_with('-') => {
            session_candidates(data)
        }
        Some("list") if position == 2 && current.starts_with('-') => {
            vec![Candidate::new("--json", t!("machine-readable output"))]
        }
        Some("prune") if position >= 2 && current.starts_with('-') => [
            ("--json", t!("machine-readable output")),
            ("--yes", t!("confirm pruning missing workspaces")),
        ]
        .into_iter()
        .filter(|(flag, _)| !other.iter().any(|word| word == flag))
        .map(|(flag, description)| Candidate::new(flag, description))
        .collect(),
        _ if current.starts_with('-') && !has_any(&other, &["--help", "-h"]) => vec![
            Candidate::new("--help", t!("show help")),
            Candidate::new("-h", t!("show help")),
        ],
        _ => Vec::new(),
    }
}

fn update_candidates(words: &[String], position: usize, current: &str) -> Vec<Candidate> {
    if !current.starts_with('-') && !current.is_empty() {
        return Vec::new();
    }
    let other = other_words(words, position);
    if other[1..]
        .iter()
        .any(|word| !matches!(*word, "--check" | "--force" | "--help" | "-h"))
    {
        return Vec::new();
    }
    let mut found = Vec::new();
    add_option(
        &mut found,
        &other,
        "--check",
        t!("only check for an update"),
    );
    add_option(&mut found, &other, "--force", t!("replace any build"));
    if !has_any(&other, &["--help", "-h"]) {
        found.push(Candidate::new("--help", t!("show help")));
        found.push(Candidate::new("-h", t!("show help")));
    }
    found
}

fn server_candidates(
    words: &[String],
    position: usize,
    current: &str,
    data: &CompletionData,
) -> Vec<Candidate> {
    if matches!(word_before(words, position), Some("--dir" | "--cwd")) {
        return data
            .folders
            .iter()
            .cloned()
            .map(|folder| Candidate::new(folder, t!("folder")).in_group(Group::Folders))
            .collect();
    }
    if word_before(words, position) == Some("--shell") {
        return Vec::new();
    }
    let other = other_words(words, position);
    let rest = &other[1..];
    let command = server_command(rest);
    if current.starts_with('-') {
        let mut found = Vec::new();
        add_option(&mut found, rest, "--dir", t!("server data folder"));
        match command {
            Some("attach") if command_has_argument(rest, "attach") => {
                add_option(&mut found, rest, "--cwd", t!("starting folder"));
                add_option(&mut found, rest, "--shell", t!("shell program"));
            }
            Some("logs") if command_has_argument(rest, "logs") => {
                add_option(&mut found, rest, "--follow", t!("follow output"));
            }
            _ => {}
        }
        return found;
    }
    match command {
        None => [
            ("run", "run the server"),
            ("attach", "attach to a terminal"),
            ("stdio", "relay standard input and output"),
            ("list", "list terminals"),
            ("kill", "end a terminal"),
            ("interrupt", "interrupt a terminal"),
            ("jobs", "list jobs"),
            ("logs", "show job output"),
            ("stop", "stop the server"),
            ("status", "show server status"),
            ("uninstall", "remove the server"),
        ]
        .into_iter()
        .map(|(value, description)| Candidate::new(value, robotou_core::i18n::tr(description)))
        .collect(),
        Some("attach" | "kill") if !command_has_argument(rest, command.unwrap()) => data
            .terminals
            .iter()
            .map(|terminal| {
                Candidate::new(terminal.name.clone(), terminal.folder.clone())
                    .in_group(Group::Terminals)
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn server_command<'a>(words: &'a [&str]) -> Option<&'a str> {
    let mut index = 0;
    while index < words.len() {
        if matches!(words[index], "--dir" | "--cwd" | "--shell") {
            index += 2;
        } else if words[index].starts_with('-') {
            index += 1;
        } else {
            return Some(words[index]);
        }
    }
    None
}

fn command_has_argument(words: &[&str], command: &str) -> bool {
    let mut found = false;
    let mut index = 0;
    while index < words.len() {
        if matches!(words[index], "--dir" | "--cwd" | "--shell") {
            index += 2;
            continue;
        }
        if found && !words[index].starts_with('-') {
            return true;
        }
        found |= words[index] == command;
        index += 1;
    }
    false
}

fn completions_candidates(words: &[String], position: usize, current: &str) -> Vec<Candidate> {
    let other = other_words(words, position);
    let rest = &other[1..];
    if rest.first() == Some(&"install") {
        if rest.len() > 1 {
            return Vec::new();
        }
        return shell_candidates();
    }
    if !rest.is_empty() || current.starts_with('-') {
        return Vec::new();
    }
    let mut found = shell_candidates();
    found.push(Candidate::new("install", t!("install shell completion")));
    found
}

fn shell_candidates() -> Vec<Candidate> {
    SHELLS
        .into_iter()
        .map(|shell| Candidate::new(shell, t!("shell")).in_group(Group::Shells))
        .collect()
}

fn add_option(found: &mut Vec<Candidate>, words: &[&str], option: &str, description: String) {
    if !words.contains(&option) {
        found.push(Candidate::new(option, description));
    }
}

fn has_any(words: &[&str], options: &[&str]) -> bool {
    words.iter().any(|word| options.contains(word))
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
        }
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
                "alpha/",
                "a space/"
            ]
        );
        assert_eq!(found[4].group, Group::Recent);
        assert_eq!(found[5].group, Group::Folders);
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
        assert!(values(&["session", ""], 1).contains(&"list".into()));
        assert_eq!(values(&["session", "delete", ""], 2), ["work", "plain"]);
        assert_eq!(values(&["session", "rename", ""], 2), ["work", "plain"]);
        assert!(values(&["session", "list", "-"], 2).contains(&"--json".into()));
        assert!(!values(&["update", "--check", "-"], 2).contains(&"--check".into()));
        assert!(values(&["server", ""], 1).contains(&"attach".into()));
        assert!(values(&["server", ""], 1).contains(&"stdio".into()));
        assert_eq!(values(&["server", "attach", ""], 2), ["term one"]);
        assert_eq!(values(&["server", "kill", ""], 2), ["term one"]);
        assert!(!values(&["server", "attach", "-"], 2).contains(&"--cwd".into()));
        assert_eq!(
            values(&["server", "attach", "--dir", "/tmp", ""], 4),
            ["term one"]
        );
        assert!(values(&["server", "attach", "term one", "-"], 3).contains(&"--cwd".into()));
        assert_eq!(
            values(&["server", "attach", "--cwd", ""], 3),
            ["alpha/", "a space/"]
        );
        assert_eq!(
            values(&["completions", ""], 1),
            ["install", "bash", "zsh", "fish", "powershell"]
        );
        assert_eq!(values(&["completions", "install", ""], 2), SHELLS);
    }

    #[test]
    fn words_after_the_cursor_rule_out_invalid_candidates() {
        assert!(!values(&["", "--session", "work"], 0).contains(&"alpha/".into()));
        assert!(values(&["--session", "", "alpha/"], 1).is_empty());
        assert!(!values(&["update", "-", "--check"], 1).contains(&"--check".into()));
        assert!(!values(&["--fresh", "-", "--fresh"], 1).contains(&"--fresh".into()));
        assert!(!values(&["server", "-", "--dir", "/tmp"], 1).contains(&"--dir".into()));
    }

    #[test]
    fn server_dir_is_used_on_either_side_of_the_cursor() {
        let words = ["server", "--dir", "/tmp/custom", "attach", ""].map(str::to_string);
        assert_eq!(
            server_place(&words, 4).unwrap().dir(),
            Path::new("/tmp/custom")
        );
        let words = ["server", "attach", "", "--dir", "/tmp/after"].map(str::to_string);
        assert_eq!(
            server_place(&words, 2).unwrap().dir(),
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
