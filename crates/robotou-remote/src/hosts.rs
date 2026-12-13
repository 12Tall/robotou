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

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ProfileGuardError {
    #[error("cannot parse profile destination")]
    InvalidDestination,
    #[error("cannot parse host profiles")]
    InvalidProfiles,
}

impl ProfileGuardError {
    pub fn message_key(&self) -> &'static str {
        "Cannot check host profiles; review config.toml before deleting an alias."
    }
}

/// Returns the destination's host component without DNS lookup. Recognized forms are a bare host,
/// `user@host`, `ssh://[user@]host[:port][/path]`, and bracketed IPv6 literals.
pub fn destination_host_component(destination: &str) -> Result<String, ProfileGuardError> {
    let invalid = || ProfileGuardError::InvalidDestination;
    if destination.is_empty()
        || destination.starts_with('-')
        || destination
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(invalid());
    }
    let (authority, uri) = if let Some(rest) = destination.strip_prefix("ssh://") {
        if rest.contains(['?', '#']) {
            return Err(invalid());
        }
        (rest.split('/').next().unwrap_or_default(), true)
    } else {
        if destination.contains('/') {
            return Err(invalid());
        }
        (destination, false)
    };
    let (user, host_port) = match authority.rsplit_once('@') {
        Some((user, host)) if !user.is_empty() && !user.contains('@') => (Some(user), host),
        Some(_) => return Err(invalid()),
        None => (None, authority),
    };
    let _ = user;
    let host = if let Some(bracketed) = host_port.strip_prefix('[') {
        let close = bracketed.find(']').ok_or_else(invalid)?;
        let literal = &bracketed[..close];
        let tail = &bracketed[close + 1..];
        if tail.contains(['[', ']'])
            || !tail.is_empty() && (!tail.starts_with(':') || !valid_destination_port(&tail[1..]))
        {
            return Err(invalid());
        }
        let (address, zone) = literal
            .split_once('%')
            .map_or((literal, None), |(address, zone)| (address, Some(zone)));
        if address.parse::<std::net::Ipv6Addr>().is_err()
            || zone.is_some_and(|zone| {
                zone.is_empty()
                    || !zone
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
            })
        {
            return Err(invalid());
        }
        literal
    } else {
        if host_port.contains(['[', ']']) {
            return Err(invalid());
        }
        let (host, port) = if uri {
            host_port
                .split_once(':')
                .map_or((host_port, None), |(host, port)| (host, Some(port)))
        } else {
            (host_port, None)
        };
        if host.is_empty()
            || host.contains(':')
            || port.is_some_and(|port| !valid_destination_port(port))
        {
            return Err(invalid());
        }
        host
    };
    Ok(host.to_string())
}

fn valid_destination_port(port: &str) -> bool {
    !port.is_empty() && port.parse::<u16>().ok().is_some_and(|port| port != 0)
}

/// Sorted profile display names whose destination host is `alias`, compared as OpenSSH does for
/// Host matching (ASCII case-insensitively). An unparseable destination fails closed.
pub fn profiles_using_alias(
    alias: &str,
    profiles: &[HostProfile],
) -> Result<Vec<String>, ProfileGuardError> {
    let mut names = Vec::new();
    for profile in profiles {
        let host = destination_host_component(&profile.destination)?;
        if host.eq_ignore_ascii_case(alias) {
            names.push(if profile.label() == profile.id {
                profile.id.clone()
            } else {
                format!("{} ({})", profile.label(), profile.id)
            });
        }
    }
    names.sort();
    names.dedup();
    Ok(names)
}

/// Parses current profile TOML and applies [`profiles_using_alias`]. Invalid TOML is a refusal,
/// never an empty profile list.
pub fn profiles_using_alias_from_toml(
    alias: &str,
    text: &str,
) -> Result<Vec<String>, ProfileGuardError> {
    let profiles = profiles_from_toml(text).map_err(|_| ProfileGuardError::InvalidProfiles)?;
    profiles_using_alias(alias, &profiles)
}

const HOST_CACHE_TTL: Duration = Duration::from_secs(30);
const HOST_DISCOVERY_WAIT: Duration = Duration::from_millis(45);
const HOST_DISCOVERY_MAX_AGE: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostCacheRevision {
    pub invalidation_epoch: u64,
    pub publications: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DiscoveryToken {
    generation: u64,
    epoch: u64,
    started: Instant,
}

#[derive(Default)]
struct HostCache {
    values: Vec<String>,
    updated: Option<Instant>,
    generation: u64,
    epoch: u64,
    publications: u64,
    running: Option<DiscoveryToken>,
}

impl HostCache {
    fn fresh(&self, now: Instant) -> bool {
        self.updated
            .is_some_and(|updated| now.saturating_duration_since(updated) < HOST_CACHE_TTL)
    }

    fn start(&mut self, now: Instant) -> Option<DiscoveryToken> {
        // Filesystem calls cannot be cancelled: never stack a successor on an unfinished worker.
        if self.running.is_some() {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        let token = DiscoveryToken {
            generation: self.generation,
            epoch: self.epoch,
            started: now,
        };
        self.running = Some(token);
        Some(token)
    }

    fn invalidate(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.values.clear();
        self.updated = None;
    }

    fn revision(&self) -> HostCacheRevision {
        HostCacheRevision {
            invalidation_epoch: self.epoch,
            publications: self.publications,
        }
    }

    fn finish(&mut self, token: DiscoveryToken, now: Instant, values: Vec<String>) {
        if self.running != Some(token) {
            return;
        }
        // A matching worker always releases its slot, even after invalidation. Its values publish
        // only when they belong to the current epoch and completed within the interactive budget.
        self.running = None;
        if token.epoch == self.epoch
            && now.saturating_duration_since(token.started) <= HOST_DISCOVERY_MAX_AGE
        {
            self.values = values;
            self.updated = Some(now);
            self.publications = self.publications.wrapping_add(1);
        }
    }
}

fn host_cache() -> &'static (Mutex<HostCache>, Condvar) {
    static CACHE: OnceLock<(Mutex<HostCache>, Condvar)> = OnceLock::new();
    CACHE.get_or_init(|| (Mutex::new(HostCache::default()), Condvar::new()))
}

pub fn invalidate_ssh_host_cache() {
    let (cache, ready) = host_cache();
    cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .invalidate();
    ready.notify_all();
}

pub fn ssh_host_cache_revision() -> HostCacheRevision {
    host_cache()
        .0
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .revision()
}

/// The host aliases in SSH config and unhashed literal names in known_hosts.
///
/// Filesystem discovery runs outside the interactive caller. A blocked source can consume one
/// bounded worker, while callers receive the last complete value after a short wait.
pub fn user_ssh_config_hosts() -> Vec<String> {
    let (cache, ready) = host_cache();
    let mut state = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = Instant::now();
    if state.fresh(now) {
        return state.values.clone();
    }
    if let Some(token) = state.start(now) {
        std::thread::spawn(move || {
            let values = robotou_core::ssh_hosts::user_ssh_hosts();
            let (cache, ready) = host_cache();
            let mut state = cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.finish(token, Instant::now(), values);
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
        cache.finish(first, late, vec!["stale".into()]);
        assert!(cache.values.is_empty());
        assert!(cache.updated.is_none());

        let second = cache.start(late).unwrap();
        cache.finish(
            second,
            late + Duration::from_millis(1),
            vec!["fresh".into()],
        );
        assert_eq!(cache.values, ["fresh"]);
    }

    #[test]
    fn profile_guard_parses_destination_forms_and_fails_closed() {
        let profile = |id: &str, destination: &str| HostProfile {
            id: id.into(),
            destination: destination.into(),
            root: "/x".into(),
            name: None,
            forwards: Vec::new(),
            usb: Vec::new(),
        };
        let profiles = vec![
            profile("a", "DEV"),
            profile("b", "me@dev"),
            profile("c", "ssh://me@dev:2222/path"),
            profile("v6", "ssh://me@[fe80::1]:22/path"),
            profile("other", "other"),
        ];
        assert_eq!(
            profiles_using_alias("dev", &profiles).unwrap(),
            ["a", "b", "c"]
        );
        for (destination, expected) in [
            ("dev", "dev"),
            ("user@DEV", "DEV"),
            ("ssh://user@dev:22/path", "dev"),
            ("[::1]", "::1"),
            ("user@[::1]", "::1"),
            ("ssh://user@[fe80::1%eth0]:22/path", "fe80::1%eth0"),
        ] {
            assert_eq!(destination_host_component(destination).unwrap(), expected);
        }
        for bad in [
            "user@@host",
            "host:bad",
            "ssh://user@/x",
            "ssh://host?x",
            "ssh://[not:ipv6]/x",
            "ssh://[::1/x",
            "ssh://::1]/x",
            "[::1]tail",
            "ssh://[fe80::1%]:22/x",
            "SSH://host/x",
        ] {
            assert!(destination_host_component(bad).is_err(), "{bad}");
        }
        let marker = "PROFILE_SECRET_MARKER";
        let error =
            profiles_using_alias_from_toml("dev", &format!("[[remote.hosts]]\nid='{marker}"))
                .unwrap_err();
        assert!(!format!("{error:?} {error}").contains(marker));
    }

    #[test]
    fn profile_names_are_sorted_and_deduplicated() {
        let profile = |id: &str, name: Option<&str>| HostProfile {
            id: id.into(),
            destination: "DeV".into(),
            root: "/x".into(),
            name: name.map(str::to_string),
            forwards: Vec::new(),
            usb: Vec::new(),
        };
        let profiles = vec![
            profile("z", Some("{brace}")),
            profile("a", None),
            profile("z", Some("{brace}")),
            profile("b", Some("Alpha")),
        ];
        assert_eq!(
            profiles_using_alias("dev", &profiles).unwrap(),
            ["Alpha (b)", "a", "{brace} (z)"]
        );
    }

    #[test]
    fn invalidation_during_worker_rejects_publication_and_releases_slot() {
        let base = Instant::now();
        let mut cache = HostCache::default();
        let old_revision = cache.revision();
        let stale = cache.start(base).unwrap();
        cache.invalidate();
        assert_ne!(cache.revision(), old_revision);
        assert!(cache.start(base).is_none(), "worker slot remains occupied");
        cache.finish(stale, base + Duration::from_millis(1), vec!["stale".into()]);
        assert!(cache.values.is_empty());
        let fresh = cache.start(base + Duration::from_millis(2)).unwrap();
        assert!(cache.start(base + Duration::from_millis(3)).is_none());
        let before_publish = cache.revision();
        cache.finish(fresh, base + Duration::from_millis(3), vec!["fresh".into()]);
        assert_eq!(cache.values, ["fresh"]);
        assert_ne!(cache.revision(), before_publish);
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
