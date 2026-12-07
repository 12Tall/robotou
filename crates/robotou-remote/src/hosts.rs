//! Remote host profiles from `config.toml`, and host aliases from the user's SSH config.
//!
//! A profile names a host and a project root on it. How to reach the host (address, port, user,
//! keys, jump hosts) stays in `~/.ssh/config`, which `ssh` reads itself, so robotou never keeps a
//! second copy of it:
//!
//! ```toml
//! [[remote.hosts]]
//! id = "dev"                   # letters, digits, `-`, `_`, `.`
//! destination = "deb@dev"      # an SSH config alias or user@host
//! root = "/home/deb/project"   # absolute path on the host
//! name = "Debian dev box"      # optional label
//! forwards = ["8080", "15432:db:5432"]   # optional: ports forwarded while it is open
//! ```

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use robotou_core::t;
use serde::Deserialize;

use crate::ssh::check_destination;

/// One configured remote workspace.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostProfile {
    /// Stable identifier, unique among the profiles.
    pub id: String,
    /// What to pass to `ssh`.
    pub destination: String,
    /// The project root on the host, an absolute POSIX path.
    pub root: String,
    /// A label for menus; the id when absent.
    #[serde(default)]
    pub name: Option<String>,
    /// Port forwards started when the profile's workspace opens (approved by being written here):
    /// `8080`, `8080:3000` or `8080:db:5432`. Always on the loopback address.
    #[serde(default)]
    pub forwards: Vec<String>,
}

impl HostProfile {
    /// The label shown for the profile.
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }
}

#[derive(Deserialize, Default)]
struct ConfigFile {
    #[serde(default)]
    remote: Option<RemoteSection>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RemoteSection {
    #[serde(default)]
    hosts: Vec<HostProfile>,
}

/// The `[[remote.hosts]]` profiles of a `config.toml` text. Other sections are ignored; a bad
/// profile is an error naming it.
pub fn profiles_from_toml(text: &str) -> Result<Vec<HostProfile>, String> {
    let file: ConfigFile = toml::from_str(text).map_err(|e| format!("[remote]: {e}"))?;
    let hosts = file.remote.unwrap_or_default().hosts;
    let mut seen = HashSet::new();
    for host in &hosts {
        let id_ok = !host.id.is_empty()
            && host
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if !id_ok {
            return Err(t!(
                "remote host id {id}: use letters, digits, -, _ or .",
                id = format!("{:?}", host.id)
            ));
        }
        if !seen.insert(host.id.as_str()) {
            return Err(t!(
                "remote host id {id} is used twice",
                id = format!("{:?}", host.id)
            ));
        }
        check_destination(&host.destination)
            .map_err(|e| t!("remote host {id}: {e}", id = host.id, e))?;
        if !host.root.starts_with('/') || host.root.contains('\0') || host.root.contains('\n') {
            return Err(t!(
                "remote host {id}: root must be an absolute path on the host, like /home/me/project",
                id = host.id
            ));
        }
        let mut ports = HashSet::new();
        for forward in &host.forwards {
            let rule = crate::forward::ForwardRule::parse(forward)
                .map_err(|e| t!("remote host {id}: forwards: {e}", id = host.id, e))?;
            if !ports.insert(rule.local) {
                return Err(t!(
                    "remote host {id}: forwards: local port {port} is used twice",
                    id = host.id,
                    port = rule.local
                ));
            }
        }
    }
    Ok(hosts)
}

/// The most levels of `Include` inside `Include` that `ssh` follows.
const MAX_INCLUDE_DEPTH: usize = 16;
/// Files read for one list. The palette asks for the list on every key, on the UI thread, so a
/// config that includes a huge folder must not make typing slow.
const MAX_CONFIG_FILES: usize = 64;
/// A longer file is not an SSH config worth reading for suggestions.
const MAX_CONFIG_BYTES: u64 = 1 << 20;
/// Folder entries looked at per glob part, and paths kept while a glob is walked.
const MAX_GLOB_ENTRIES: usize = 4096;
const MAX_GLOB_PATHS: usize = 256;

/// The concrete host aliases of `~/.ssh/config` and of the files it names with `Include`, in the
/// order `ssh` reads them and without repeats. They are only suggestions: `ssh` reads the config
/// itself when it connects, so nothing but `Host` and `Include` is looked at. Patterns (`*`,
/// `?`, `!`) name no single host and are left out, and `Match` names no alias at all.
///
/// In a file included inside a `Host` block, `ssh` takes only the hosts that block applies to, so only
/// those are listed. Whether a `Match` block applies is not known here: its hosts are listed.
///
/// Anything that cannot be read (missing, a folder, a FIFO, too big, not UTF-8) is skipped.
/// So is a path with a `%` token other than `%d` and `%%` (the others name the host or user,
/// which are not known here) or with an unset `${VAR}`.
fn collect_ssh_config_hosts(home: &Path, env: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
    let mut reader = ConfigReader {
        home,
        ssh_dir: home.join(".ssh"),
        env,
        windows: cfg!(windows),
        hosts: Vec::new(),
        reading: Vec::new(),
        conditions: Vec::new(),
        files: 0,
    };
    let config = reader.ssh_dir.join("config");
    reader.read_file(&config, 0);
    reader.hosts
}

struct ConfigReader<'a> {
    home: &'a Path,
    /// What a relative `Include` is relative to.
    ssh_dir: PathBuf,
    env: &'a dyn Fn(&str) -> Option<String>,
    /// `\` separates path parts (else it escapes a glob character).
    windows: bool,
    hosts: Vec<String>,
    /// The files being read, each included by the one before: one of them again is a loop.
    reading: Vec<PathBuf>,
    /// The patterns of the `Host` blocks the file being read was included in.
    conditions: Vec<Vec<String>>,
    files: usize,
}

impl ConfigReader<'_> {
    fn read_file(&mut self, path: &Path, depth: usize) {
        if depth > MAX_INCLUDE_DEPTH || self.files >= MAX_CONFIG_FILES {
            return;
        }
        // Look before opening: opening a FIFO would block. `metadata` follows symlinks.
        let Ok(meta) = std::fs::metadata(path) else {
            return;
        };
        if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES {
            return;
        }
        let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if self.reading.contains(&key) {
            return;
        }
        self.files += 1;
        if let Ok(text) = std::fs::read_to_string(path) {
            self.reading.push(key);
            self.read_text(&text, depth);
            self.reading.pop();
        }
    }

    fn read_text(&mut self, text: &str, depth: usize) {
        // The patterns of the `Host` block the line is in.
        let mut block: Option<Vec<String>> = None;
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            // `Host a b`, `Host=a`, keyword in any case.
            let Some(at) = line.find(|c: char| c.is_whitespace() || c == '=') else {
                continue;
            };
            let keyword = &line[..at];
            let rest = line[at..].trim_start_matches(|c: char| c.is_whitespace() || c == '=');
            if keyword.eq_ignore_ascii_case("host") {
                let patterns = split_args(rest);
                for alias in &patterns {
                    if alias.contains(['*', '?', '!']) || check_destination(alias).is_err() {
                        continue;
                    }
                    let applies = self.conditions.iter().all(|c| block_applies(c, alias));
                    if applies && !self.hosts.contains(alias) {
                        self.hosts.push(alias.clone());
                    }
                }
                block = Some(patterns);
            } else if keyword.eq_ignore_ascii_case("match") {
                block = None;
            } else if keyword.eq_ignore_ascii_case("include") && self.files < MAX_CONFIG_FILES {
                let outside = self.conditions.len();
                self.conditions.extend(block.clone());
                for pattern in split_args(rest) {
                    for file in self.include_files(&pattern) {
                        self.read_file(&file, depth + 1);
                    }
                }
                self.conditions.truncate(outside);
            }
        }
    }

    /// The paths an `Include` pattern names, in lexical order at each level.
    fn include_files(&self, pattern: &str) -> Vec<PathBuf> {
        let Some(pattern) = self.expand_tokens(pattern) else {
            return Vec::new();
        };
        let is_sep = |c: char| c == '/' || (self.windows && c == '\\');
        let mut parts: Vec<&str> = pattern.split(is_sep).collect();
        // Where the walk starts: the root of an absolute pattern, else `~/.ssh`.
        let start = if pattern.starts_with(is_sep) {
            PathBuf::from(if self.windows { "\\" } else { "/" })
        } else if self.windows && has_drive(&pattern) {
            PathBuf::from(format!("{}\\", parts.remove(0)))
        } else {
            self.ssh_dir.clone()
        };
        let mut paths = vec![start];
        for part in parts.into_iter().filter(|p| !p.is_empty() && *p != ".") {
            if !part.contains(['*', '?', '[']) {
                for path in &mut paths {
                    path.push(part);
                }
                continue;
            }
            let mut next = Vec::new();
            for dir in &paths {
                let Ok(entries) = std::fs::read_dir(dir) else {
                    continue;
                };
                let mut names: Vec<String> = entries
                    .take(MAX_GLOB_ENTRIES)
                    .filter_map(|e| e.ok()?.file_name().into_string().ok())
                    .filter(|name| glob_match(part, name, !self.windows))
                    .collect();
                names.sort();
                next.extend(names.into_iter().map(|name| dir.join(name)));
                next.truncate(MAX_GLOB_PATHS);
            }
            paths = next;
        }
        paths
    }

    /// `~`, `%d`, `%%` and `${VAR}` in an `Include` path; None for anything else with a `%`, or
    /// a variable that is not set.
    fn expand_tokens(&self, path: &str) -> Option<String> {
        let home = self.home.to_string_lossy();
        let mut rest = path;
        let mut out = String::new();
        if let Some(after) = path.strip_prefix('~') {
            if after.is_empty() || after.starts_with('/') || self.windows && after.starts_with('\\')
            {
                out.push_str(&home);
                rest = after;
            }
        }
        while let Some(at) = rest.find(['%', '$']) {
            out.push_str(&rest[..at]);
            let tail = &rest[at..];
            if let Some(after) = tail.strip_prefix("%%") {
                out.push('%');
                rest = after;
            } else if let Some(after) = tail.strip_prefix("%d") {
                out.push_str(&home);
                rest = after;
            } else if tail.starts_with('%') {
                return None;
            } else if let Some(after) = tail.strip_prefix("${") {
                let (name, after) = after.split_once('}')?;
                out.push_str(&(self.env)(name)?);
                rest = after;
            } else {
                out.push('$');
                rest = &tail[1..];
            }
        }
        out.push_str(rest);
        Some(out)
    }
}

/// Whether a `Host` line with `patterns` applies to `alias`: one matches, and none with `!` does.
fn block_applies(patterns: &[String], alias: &str) -> bool {
    let matches = |pattern: &str| name_match(pattern.as_bytes(), alias.as_bytes());
    let refused = |p: &String| p.strip_prefix('!').is_some_and(matches);
    !patterns.iter().any(refused) && patterns.iter().any(|p| !p.starts_with('!') && matches(p))
}

/// `ssh`'s own patterns for names: only `*` and `?` are special.
fn name_match(pattern: &[u8], name: &[u8]) -> bool {
    // Whether the pattern so far matches the first `n` bytes of the name.
    let mut matched = vec![false; name.len() + 1];
    matched[0] = true;
    for &p in pattern {
        if p == b'*' {
            for n in 0..name.len() {
                matched[n + 1] |= matched[n];
            }
        } else {
            for n in (0..name.len()).rev() {
                matched[n + 1] = matched[n] && (p == b'?' || p == name[n]);
            }
            matched[0] = false;
        }
    }
    matched[name.len()]
}

/// `C:` at the start of a path.
fn has_drive(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// The words of a config line's value: separated by white space, `"` or `'` groups words with
/// spaces, an unquoted `#` starts a comment. A backslash stays as it is (a Windows path).
fn split_args(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for c in text.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => word.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                in_word = true;
            }
            (None, '#') => break,
            (None, c) if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            (None, c) => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        out.push(word);
    }
    out
}

/// glob(7) on one name: `*`, `?`, `[a-z]`, `[!a]` (or `[^a]`). A name starting with `.` is
/// matched only by a pattern that starts with `.`. With `escapes`, `\` makes the next character
/// literal.
fn glob_match(pattern: &str, name: &str, escapes: bool) -> bool {
    if name.starts_with('.') && !pattern.starts_with('.') {
        return false;
    }
    let pat: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut p, mut n) = (0, 0);
    // The last `*`, and how much of the name it has swallowed.
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        // How many pattern chars match `name[n]`.
        let step = match pat.get(p) {
            Some('*') => {
                star = Some((p, n));
                p += 1;
                continue;
            }
            Some('?') => Some(1),
            Some('[') => match class_match(&pat[p..], name[n], escapes) {
                Some((hit, len)) => hit.then_some(len),
                None => (name[n] == '[').then_some(1),
            },
            Some('\\') if escapes && p + 1 < pat.len() => (pat[p + 1] == name[n]).then_some(2),
            Some(&c) => (c == name[n]).then_some(1),
            None => None,
        };
        match (step, star) {
            (Some(len), _) => {
                p += len;
                n += 1;
            }
            (None, Some((sp, sn))) => {
                p = sp + 1;
                n = sn + 1;
                star = Some((sp, sn + 1));
            }
            (None, None) => return false,
        }
    }
    pat[p..].iter().all(|&c| c == '*')
}

/// Whether `c` is in the bracket expression at the start of `pat`, and how long it is. None
/// when it has no closing `]`, so the `[` is an ordinary character.
fn class_match(pat: &[char], c: char, escapes: bool) -> Option<(bool, usize)> {
    let mut i = 1;
    let negate = matches!(pat.get(i), Some('!' | '^'));
    if negate {
        i += 1;
    }
    let first = i;
    let mut hit = false;
    loop {
        let mut lo = *pat.get(i)?;
        // A `]` right after the opening is a member.
        if lo == ']' && i > first {
            return Some((hit != negate, i + 1));
        }
        if lo == '\\' && escapes && i + 1 < pat.len() {
            i += 1;
            lo = pat[i];
        }
        i += 1;
        if pat.get(i) == Some(&'-') && pat.get(i + 1).is_some_and(|&h| h != ']') {
            hit |= lo <= c && c <= pat[i + 1];
            i += 2;
        } else {
            hit |= lo == c;
        }
    }
}

/// The host aliases of `~/.ssh/config` and what it includes; none when it is missing.
pub fn user_ssh_config_hosts() -> Vec<String> {
    let Some(dirs) = directories::BaseDirs::new() else {
        return Vec::new();
    };
    collect_ssh_config_hosts(dirs.home_dir(), &|name| std::env::var(name).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_parse_and_other_sections_are_ignored() {
        let text = r#"
[agent]
provider = "claude"

[[remote.hosts]]
id = "dev"
destination = "deb@dev"
root = "/home/deb/project"
name = "Debian dev box"

[[remote.hosts]]
id = "pi"
destination = "pi"
root = "/srv/app"
"#;
        let hosts = profiles_from_toml(text).unwrap();
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].label(), "Debian dev box");
        assert_eq!(hosts[1].label(), "pi");
        assert!(profiles_from_toml("").unwrap().is_empty());
        assert!(profiles_from_toml("[agent]\nprovider='claude'")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn bad_profiles_are_refused_with_a_reason() {
        let host = |body: &str| format!("[[remote.hosts]]\n{body}");
        let cases = [
            (host("id='a b'\ndestination='dev'\nroot='/x'"), "id"),
            (
                host("id='a'\ndestination='-oProxyCommand=x'\nroot='/x'"),
                "destination",
            ),
            (
                host("id='a'\ndestination='dev'\nroot='relative/path'"),
                "absolute",
            ),
            (host("id='a'\ndestination='dev'"), "root"),
            (
                host("id='a'\ndestination='dev'\nroot='/x'\nforwards=['80800']"),
                "forwards",
            ),
            (
                host("id='a'\ndestination='dev'\nroot='/x'\nforwards=['8080', '8080:3000']"),
                "twice",
            ),
            (
                host("id='a'\ndestination='dev'\nroot='/x'\nport=22"),
                "port",
            ),
            (
                format!(
                    "{}\n{}",
                    host("id='a'\ndestination='d'\nroot='/x'"),
                    host("id='a'\ndestination='e'\nroot='/y'")
                ),
                "twice",
            ),
            ("[remote]\nhost = 1".to_string(), "host"),
        ];
        for (text, word) in cases {
            let err = profiles_from_toml(&text).unwrap_err();
            assert!(err.contains(word), "{text:?} gave {err:?}");
        }
    }

    /// A temporary home folder to write SSH config files in.
    struct Home(tempfile::TempDir);

    impl Home {
        fn new() -> Home {
            Home(tempfile::tempdir().unwrap())
        }

        /// Writes `text` at `rel` under the home folder, and returns the path.
        fn write(&self, rel: &str, text: &str) -> PathBuf {
            self.write_bytes(rel, text.as_bytes())
        }

        fn write_bytes(&self, rel: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, bytes).unwrap();
            path
        }

        fn hosts_with(&self, env: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
            collect_ssh_config_hosts(self.0.path(), env)
        }

        fn hosts(&self) -> Vec<String> {
            self.hosts_with(&|_| None)
        }
    }

    #[test]
    fn ssh_config_aliases_skip_patterns_and_repeats() {
        let home = Home::new();
        home.write(
            ".ssh/config",
            "\
# my hosts
Host dev dev-2
    HostName 10.0.0.9
    User deb
host=pi
Host *.internal !bastion web?
Host \"quoted\" dev # a comment
Match host prod
    User root
HostName not-a-host
",
        );
        assert_eq!(home.hosts(), ["dev", "dev-2", "pi", "quoted"]);
    }

    #[test]
    fn a_missing_ssh_config_gives_no_hosts() {
        assert!(Home::new().hosts().is_empty());
        let missing = Path::new("/nonexistent/robotou/home");
        assert!(collect_ssh_config_hosts(missing, &|_| None).is_empty());
    }

    #[test]
    fn include_reads_relative_tilde_and_absolute_paths() {
        let home = Home::new();
        let abs = home.write("elsewhere/abs", "Host from-abs\n");
        home.write(".ssh/rel", "Host from-rel\n");
        home.write("tilde-file", "Host from-tilde\n");
        home.write(
            ".ssh/config",
            &format!(
                "Host first\nMatch all\nInclude rel\nInclude ~/tilde-file\nInclude {}\nHost last\n",
                abs.display()
            ),
        );
        assert_eq!(
            home.hosts(),
            ["first", "from-rel", "from-tilde", "from-abs", "last"]
        );
    }

    #[test]
    fn include_accepts_equals_any_case_quotes_and_several_patterns() {
        let home = Home::new();
        home.write(".ssh/a", "Host a\n");
        home.write(".ssh/b c", "Host b\n");
        home.write(".ssh/d", "Host d\n");
        home.write(".ssh/e", "Host e\n");
        home.write(
            ".ssh/config",
            "INCLUDE=a\ninclude \"b c\" d # note\nInclude = 'e'\n",
        );
        assert_eq!(home.hosts(), ["a", "b", "d", "e"]);
    }

    #[test]
    fn include_globs_match_in_lexical_order_and_skip_dot_files() {
        let home = Home::new();
        home.write(".ssh/conf.d/20-b.conf", "Host b\n");
        home.write(".ssh/conf.d/10-a.conf", "Host a\n");
        home.write(".ssh/conf.d/30-c.conf", "Host c\n");
        home.write(".ssh/conf.d/.hidden.conf", "Host hidden\n");
        home.write(".ssh/conf.d/notes.txt", "Host notes\n");
        home.write(".ssh/conf.d/x1", "Host x1\n");
        home.write(".ssh/conf.d/x9", "Host x9\n");
        home.write(".ssh/conf.d/xz", "Host xz\n");
        home.write(".ssh/sub1/f", "Host s1\n");
        home.write(".ssh/sub2/f", "Host s2\n");
        home.write(
            ".ssh/config",
            "Include conf.d/*.conf\nInclude conf.d/x[1-5] conf.d/x[!1-8] conf.d/?z\nInclude sub*/f\nInclude conf.d/.h*\n",
        );
        // `x[1-5]` gives x1, `x[!1-8]` gives x9 and xz, and `?z` gives xz again (a repeat).
        assert_eq!(
            home.hosts(),
            ["a", "b", "c", "x1", "x9", "xz", "s1", "s2", "hidden"]
        );
    }

    #[test]
    fn include_follows_nested_files_relative_to_the_ssh_folder() {
        let home = Home::new();
        home.write(".ssh/config", "Include one\nHost end\n");
        home.write(".ssh/one", "Host one\nMatch all\nInclude sub/two\n");
        home.write(".ssh/sub/two", "Include three\nHost two\n");
        home.write(".ssh/three", "Host three\n");
        // Not relative to the including file: `.ssh/sub/three` is never read.
        home.write(".ssh/sub/three", "Host wrong\n");
        assert_eq!(home.hosts(), ["one", "three", "two", "end"]);
    }

    #[test]
    fn include_loops_and_deep_nesting_end() {
        let home = Home::new();
        home.write(
            ".ssh/config",
            "Host top\nMatch all\nInclude config\nInclude a\n",
        );
        home.write(".ssh/a", "Host a\nMatch all\nInclude b\n");
        home.write(
            ".ssh/b",
            "Host b\nMatch all\nInclude a\nInclude ~/.ssh/config\n",
        );
        assert_eq!(home.hosts(), ["top", "a", "b"]);

        // A chain of 30 files: ssh stops at 16 levels, and so do we.
        let home = Home::new();
        home.write(".ssh/config", "Include n1\n");
        for i in 1..30 {
            home.write(
                &format!(".ssh/n{i}"),
                &format!("Host h{i}\nMatch all\nInclude n{}\n", i + 1),
            );
        }
        let hosts = home.hosts();
        assert_eq!(hosts.len(), MAX_INCLUDE_DEPTH);
        assert_eq!(hosts.last().unwrap(), "h16");
    }

    #[test]
    fn include_skips_what_cannot_be_read_and_keeps_the_rest() {
        let home = Home::new();
        home.write_bytes(".ssh/binary", b"Host bad\n\xff\xfe\n");
        std::fs::create_dir_all(home.0.path().join(".ssh/a-dir")).unwrap();
        home.write(".ssh/zz", "Host after\n");
        home.write(
            ".ssh/config",
            "Include missing binary a-dir nope/*\nInclude *\nHost end\n",
        );
        // `*` matches `a-dir` (a folder) and `binary` (not UTF-8), both skipped, `config`
        // itself (a loop), and `zz`.
        assert_eq!(home.hosts(), ["after", "end"]);
    }

    #[cfg(unix)]
    #[test]
    fn include_never_opens_a_fifo() {
        let home = Home::new();
        std::fs::create_dir_all(home.0.path().join(".ssh")).unwrap();
        let fifo = home.0.path().join(".ssh/pipe");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        if !made.map(|s| s.success()).unwrap_or(false) {
            return;
        }
        home.write(".ssh/config", "Include pipe\nInclude p*\nHost end\n");
        assert_eq!(home.hosts(), ["end"]);
    }

    #[test]
    fn include_skips_files_that_are_too_big_and_stops_after_many_files() {
        let home = Home::new();
        let big = format!(
            "Host big\n{}",
            "# x\n".repeat(MAX_CONFIG_BYTES as usize / 4)
        );
        home.write(".ssh/big", &big);
        for i in 0..MAX_CONFIG_FILES + 10 {
            home.write(&format!(".ssh/many/f{i:03}"), &format!("Host h{i:03}\n"));
        }
        home.write(".ssh/config", "Include big\nInclude many/*\n");
        let hosts = home.hosts();
        assert!(!hosts.contains(&"big".to_string()));
        // The config itself counts as one file.
        assert_eq!(hosts.len(), MAX_CONFIG_FILES - 1);
        assert_eq!(hosts[0], "h000");
    }

    #[test]
    fn an_alias_in_a_file_is_listed_once_in_the_order_ssh_reads_it() {
        let home = Home::new();
        home.write(".ssh/inc", "Host dev extra\n");
        home.write(
            ".ssh/config",
            "Host dev\nMatch all\nInclude inc\nInclude inc\nHost extra late\n",
        );
        assert_eq!(home.hosts(), ["dev", "extra", "late"]);
    }

    /// As `ssh -G` says for the same files.
    #[test]
    fn a_file_included_in_a_host_block_gives_only_the_hosts_the_block_applies_to() {
        let home = Home::new();
        home.write(".ssh/inc", "Host bar work-a work-old\nInclude deeper\n");
        home.write(".ssh/deeper", "Host work-a bar deep\n");
        home.write(".ssh/in-match", "Host from-match\n");
        home.write(
            ".ssh/config",
            "Host foo work-* !work-old\n    Include inc\nMatch host *.corp\n    Include in-match\n",
        );
        assert_eq!(home.hosts(), ["foo", "work-a", "from-match"]);

        // The same file again without a condition gives the rest.
        home.write(
            ".ssh/config",
            "Host foo\nInclude inc\nHost *\nInclude inc\n",
        );
        assert_eq!(home.hosts(), ["foo", "bar", "work-a", "work-old"]);
    }

    #[test]
    fn names_match_with_stars_and_question_marks_only() {
        for (pattern, name, want) in [
            ("*", "a", true),
            ("w*-?", "web-1", true),
            ("w*-?", "web-12", false),
            ("*a*b", "xayab", true),
            ("[ab]", "a", false),
            ("a", "ab", false),
            ("", "a", false),
        ] {
            let matched = name_match(pattern.as_bytes(), name.as_bytes());
            assert_eq!(matched, want, "{pattern} {name}");
        }
    }

    #[test]
    fn include_paths_with_tokens_are_expanded_or_skipped() {
        let home = Home::new();
        home.write(".ssh/from-var", "Host var\n");
        home.write(".ssh/100%", "Host percent\n");
        home.write("home-file", "Host home-d\n");
        home.write(".ssh/for-host-h", "Host unknown-token\n");
        home.write(
            ".ssh/config",
            "Include ${ROBOTOU_DIR}/from-var\nInclude ${UNSET}/x\nInclude for-host-%h\nInclude 100%%\nInclude %d/home-file\n",
        );
        let dir = home.0.path().join(".ssh").display().to_string();
        let hosts = home.hosts_with(&|name| (name == "ROBOTOU_DIR").then(|| dir.clone()));
        assert_eq!(hosts, ["var", "percent", "home-d"]);
    }

    #[test]
    fn include_splits_windows_paths_and_drives() {
        let reader = |windows| ConfigReader {
            home: Path::new("C:\\Users\\me"),
            ssh_dir: PathBuf::from("C:\\Users\\me\\.ssh"),
            env: &|_| None,
            windows,
            hosts: Vec::new(),
            reading: Vec::new(),
            conditions: Vec::new(),
            files: 0,
        };
        // Nothing is on disk, so a path without wildcards comes back as built. Compared with
        // one kind of separator, since the test also runs where `\` is no separator.
        let paths = |pattern: &str| -> Vec<String> {
            reader(true)
                .include_files(pattern)
                .iter()
                .map(|p| p.to_string_lossy().replace('\\', "/").replace("//", "/"))
                .collect()
        };
        assert_eq!(paths("~\\x\\y"), ["C:/Users/me/x/y"]);
        assert_eq!(paths("C:/x/y"), ["C:/x/y"]);
        assert_eq!(paths("C:\\x"), ["C:/x"]);
        assert_eq!(paths("rel\\f"), ["C:/Users/me/.ssh/rel/f"]);
        assert!(has_drive("c:/x") && !has_drive("/x") && !has_drive("x"));
        // Elsewhere a backslash is not a separator.
        assert_eq!(
            reader(false).include_files("a\\b"),
            [PathBuf::from("C:\\Users\\me\\.ssh").join("a\\b")]
        );
    }

    #[test]
    fn glob_matches_like_glob_7() {
        let yes = |p: &str, n: &str| glob_match(p, n, true);
        assert!(yes("*", "a") && yes("a*c", "abbc") && yes("a*", "a") && yes("*a*b*", "xaxbx"));
        assert!(!yes("a*c", "abbd") && !yes("?", "") && !yes("?", "ab"));
        assert!(yes("[a-c]x", "bx") && !yes("[a-c]x", "dx") && yes("[!a-c]x", "dx"));
        assert!(yes("[^a]", "b") && yes("[]]", "]") && yes("[a-]", "-") && yes("[a\\]]", "]"));
        // No closing bracket: an ordinary character.
        assert!(yes("[a", "[a") && !yes("[a", "a"));
        assert!(yes("a\\*", "a*") && !yes("a\\*", "ab"));
        // Without escapes (Windows) a backslash is an ordinary character.
        assert!(glob_match("a\\*", "a\\x", false));
        // A leading dot is matched only by a dot.
        assert!(!yes("*", ".a") && !yes("?a", ".a") && !yes("[.]a", ".a") && yes(".*", ".a"));
    }

    #[test]
    fn config_values_split_into_words_like_ssh() {
        assert_eq!(split_args("a  b\tc"), ["a", "b", "c"]);
        assert_eq!(split_args("\"a b\" c 'd e'"), ["a b", "c", "d e"]);
        assert_eq!(split_args("a # b"), ["a"]);
        assert_eq!(split_args("\"\" x"), ["", "x"]);
        assert_eq!(split_args("C:\\x\\y"), ["C:\\x\\y"]);
        assert!(split_args("  ").is_empty());
    }
}
