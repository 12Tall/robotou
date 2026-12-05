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
use std::path::Path;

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

/// The concrete host aliases of an SSH config text, in file order without repeats. Patterns
/// (`*`, `?`, `!`) are left out since they name no single host. `Include` and `Match` blocks
/// are not followed.
pub fn ssh_config_hosts(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        // `Host a b`, `Host=a`, keyword in any case.
        let (keyword, rest) = match line.find(|c: char| c.is_whitespace() || c == '=') {
            Some(at) => (
                &line[..at],
                line[at..].trim_start_matches(|c: char| c.is_whitespace() || c == '='),
            ),
            None => continue,
        };
        if !keyword.eq_ignore_ascii_case("host") {
            continue;
        }
        for alias in rest.split_whitespace() {
            let alias = alias.trim_matches('"');
            if alias.contains(['*', '?', '!']) || check_destination(alias).is_err() {
                continue;
            }
            if !out.iter().any(|known| known == alias) {
                out.push(alias.to_string());
            }
        }
    }
    out
}

/// The host aliases of `~/.ssh/config`, or none when it is missing or unreadable.
pub fn user_ssh_config_hosts() -> Vec<String> {
    let Some(dirs) = directories::BaseDirs::new() else {
        return Vec::new();
    };
    read_ssh_config_hosts(&dirs.home_dir().join(".ssh").join("config"))
}

fn read_ssh_config_hosts(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .map(|text| ssh_config_hosts(&text))
        .unwrap_or_default()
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

    #[test]
    fn ssh_config_aliases_skip_patterns_and_repeats() {
        let text = "\
# my hosts
Host dev dev-2
    HostName 10.0.0.9
    User deb
host=pi
Host *.internal !bastion web?
Host \"quoted\" dev
Match host prod
    User root
HostName not-a-host
";
        assert_eq!(ssh_config_hosts(text), ["dev", "dev-2", "pi", "quoted"]);
    }

    #[test]
    fn a_missing_ssh_config_gives_no_hosts() {
        assert!(read_ssh_config_hosts(Path::new("/nonexistent/robotou/ssh_config")).is_empty());
    }
}
