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
//! usb = ["0483:374b", "2341:0043"]        # optional: approved USB selectors
//! ```

use robotou_core::t;
use robotou_usb::UsbId;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::ssh::check_destination;

/// One configured remote workspace.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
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
    /// USB VID:PID selectors approved for an attach attempt when this host connects.
    #[serde(default)]
    pub usb: Vec<String>,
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
    let mut hosts = file.remote.unwrap_or_default().hosts;
    let mut seen = HashSet::new();
    for host in &mut hosts {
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
        let mut usb_ids = HashSet::new();
        for value in &mut host.usb {
            let parsed = UsbId::parse(value).map_err(|_| {
                t!(
                    "remote host {host}: usb entry {value} must be four hex digits:four hex digits",
                    host = host.id,
                    value = value
                )
            })?;
            let normalized = parsed.to_string();
            if !usb_ids.insert(parsed) {
                return Err(t!(
                    "remote host {host}: usb entry {value} is used twice",
                    host = host.id,
                    value = value
                ));
            }
            *value = normalized;
        }
    }
    Ok(hosts)
}

const HOST_CACHE_TTL: Duration = Duration::from_secs(30);
const HOST_DISCOVERY_WAIT: Duration = Duration::from_millis(45);
const HOST_DISCOVERY_MAX_AGE: Duration = Duration::from_millis(50);

#[derive(Default)]
struct HostCache {
    values: Vec<String>,
    updated: Option<Instant>,
    generation: u64,
    running: Option<Instant>,
}

impl HostCache {
    fn fresh(&self, now: Instant) -> bool {
        self.updated
            .is_some_and(|updated| now.saturating_duration_since(updated) < HOST_CACHE_TTL)
    }

    fn start(&mut self, now: Instant) -> Option<u64> {
        // Filesystem calls cannot be cancelled: never stack a successor on an unfinished worker.
        if self.running.is_some() {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        self.running = Some(now);
        Some(self.generation)
    }

    fn finish(&mut self, generation: u64, started: Instant, now: Instant, values: Vec<String>) {
        if self.generation != generation || self.running != Some(started) {
            return;
        }
        self.running = None;
        if now.saturating_duration_since(started) <= HOST_DISCOVERY_MAX_AGE {
            self.values = values;
            self.updated = Some(now);
        }
    }
}

/// The host aliases in SSH config and unhashed literal names in known_hosts.
///
/// Filesystem discovery runs outside the interactive caller. A blocked source can consume one
/// bounded worker, while callers receive the last complete value after a short wait.
pub fn user_ssh_config_hosts() -> Vec<String> {
    static CACHE: OnceLock<(Mutex<HostCache>, Condvar)> = OnceLock::new();
    let (cache, ready) = CACHE.get_or_init(|| (Mutex::new(HostCache::default()), Condvar::new()));
    let mut state = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = Instant::now();
    if state.fresh(now) {
        return state.values.clone();
    }
    if let Some(generation) = state.start(now) {
        let started = now;
        std::thread::spawn(move || {
            let values = robotou_core::ssh_hosts::user_ssh_hosts();
            let (cache, ready) = CACHE.get().expect("host cache initialized");
            let mut state = cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.finish(generation, started, Instant::now(), values);
            ready.notify_all();
        });
    }
    let (state, _) = ready
        .wait_timeout(state, HOST_DISCOVERY_WAIT)
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.values.clone()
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
usb = ["0483:374B", "2341:0043"]

[[remote.hosts]]
id = "pi"
destination = "pi"
root = "/srv/app"
"#;
        let hosts = profiles_from_toml(text).unwrap();
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].label(), "Debian dev box");
        assert_eq!(hosts[0].usb, ["0483:374b", "2341:0043"]);
        assert_eq!(hosts[1].label(), "pi");
        assert!(hosts[1].usb.is_empty());
        let encoded = toml::to_string(&hosts[0]).unwrap();
        let decoded: HostProfile = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded, hosts[0]);
        assert!(profiles_from_toml("").unwrap().is_empty());
        assert!(profiles_from_toml("[agent]\nprovider='claude'")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn unfinished_discovery_is_not_stacked_and_stale_results_are_rejected() {
        let base = Instant::now();
        let mut cache = HostCache::default();
        let first = cache.start(base).unwrap();
        let late = base + HOST_DISCOVERY_MAX_AGE + Duration::from_millis(1);
        assert_eq!(cache.start(late), None, "only one worker may remain live");
        assert_eq!(
            cache.start(late + HOST_DISCOVERY_MAX_AGE),
            None,
            "repeated callers do not stack retries"
        );
        cache.finish(first, base, late, vec!["stale".into()]);
        assert!(cache.values.is_empty());
        assert!(cache.updated.is_none());

        let second = cache.start(late).unwrap();
        cache.finish(
            second,
            late,
            late + Duration::from_millis(1),
            vec!["fresh".into()],
        );
        assert_eq!(cache.values, ["fresh"]);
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
                host("id='a'\ndestination='dev'\nroot='/x'\nusb=['123:4567']"),
                "four hex digits",
            ),
            (
                host("id='a'\ndestination='dev'\nroot='/x'\nusb=['ABCD:0001', 'abcd:0001']"),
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
}
