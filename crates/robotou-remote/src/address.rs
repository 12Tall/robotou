//! Address selection for the workspace login. Keep the destination unchanged so
//! SSH still applies Host options and robotou keeps the same workspace identity.
use std::io::Read;
use std::net::Ipv6Addr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use crate::probe::SshRoute;
use crate::ssh::{wait, OpenSsh, SshError};

const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const COOLDOWN: Duration = Duration::from_secs(10 * 60);

/// Only stable global unicast candidates. Never turn remote output into an
/// arbitrary local/loopback, multicast, mapped IPv4 or link-local target.
pub(crate) fn usable(ip: Ipv6Addr) -> bool {
    let [a, b, ..] = ip.segments();
    a & 0xe000 == 0x2000 && a != 0x2002 && !(a == 0x2001 && matches!(b, 0 | 0xdb8))
}

#[derive(Debug, Default)]
pub(crate) struct Plan {
    key_alias: Option<String>,
    pub(crate) cache: Option<PathBuf>,
    #[cfg(target_os = "linux")]
    pub(crate) endpoint: Option<(String, u16)>,
}

impl Plan {
    pub(crate) fn for_login(
        ssh: &OpenSsh,
        destination: &str,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Self {
        if ssh.workspace_cache.is_none() || timeout < Duration::from_secs(1) {
            return Self::default();
        }
        effective(
            ssh,
            destination,
            timeout.min(Duration::from_secs(2)),
            cancel,
        )
        .and_then(|text| Self::parse(&text, destination, ssh.workspace_cache.as_deref()))
        .unwrap_or_default()
    }

    pub(crate) fn parse(text: &str, destination: &str, data: Option<&Path>) -> Option<Self> {
        let get = |key: &str| {
            text.lines()
                .filter_map(|s| s.split_once(' '))
                .find_map(|(k, v)| (k == key).then_some(v.trim()))
        };
        if get("addressfamily")? != "any"
            || ["proxyjump", "proxycommand", "bindaddress", "bindinterface"]
                .iter()
                .any(|key| get(key).is_some_and(|v| v != "none" && v != "*"))
            || get("canonicalizehostname").is_some_and(|v| v != "false" && v != "no")
        {
            return None;
        }
        let hostname = get("hostname")?;
        if hostname.is_empty()
            || !hostname
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return None;
        }
        let user = get("user")?;
        let port: u16 = get("port")?.parse().ok()?;
        // OpenSSH already supplies an explicit HostKeyAlias, if configured.
        let alias = get("hostkeyalias");
        let key_alias = alias.is_none().then(|| {
            if port == 22 {
                hostname.to_string()
            } else {
                format!("[{hostname}]:{port}")
            }
        });
        let cache = data.map(|dir| {
            let id = format!(
                "{destination}\0{user}\0{hostname}\0{port}\0{}",
                alias.unwrap_or_default()
            );
            dir.join(format!("{:x}", Sha256::digest(id)))
        });
        Some(Self {
            key_alias,
            cache,
            #[cfg(target_os = "linux")]
            endpoint: Some((hostname.to_owned(), port)),
        })
    }

    pub(crate) fn learn(&self) -> bool {
        self.cache.is_some()
    }

    fn cached(&self) -> Option<(Ipv6Addr, bool)> {
        let file = std::fs::File::open(self.cache.as_ref()?).ok()?;
        let age = SystemTime::now()
            .duration_since(file.metadata().ok()?.modified().ok()?)
            .ok()?;
        if age > MAX_AGE {
            return None;
        }
        let mut text = String::new();
        file.take(64).read_to_string(&mut text).ok()?;
        let (value, cooling) = match text.strip_prefix("retry ") {
            Some(ip) => (ip, age < COOLDOWN),
            None => (text.as_str(), false),
        };
        Some((value.parse().ok().filter(|ip| usable(*ip))?, cooling))
    }

    pub(crate) fn cool_down(&self, ip: Ipv6Addr) {
        if let Some(path) = &self.cache {
            use robotou_core::session::{atomic_write, AtomicWrite};
            let _ = atomic_write(path, format!("retry {ip}").as_bytes(), AtomicWrite::Replace);
        }
    }

    /// Return what actually happened, including a cache that could not be written.
    pub(crate) fn remember(&self, address: Option<Ipv6Addr>) -> SshRoute {
        let Some(path) = &self.cache else {
            return SshRoute::Configured;
        };
        let Some(ip) = address.filter(|ip| usable(*ip)) else {
            let _ = std::fs::remove_file(path);
            return SshRoute::Configured;
        };
        // Repeated IPv4 logins must not keep extending the cooldown.
        if self.cached() == Some((ip, true)) {
            return SshRoute::Cooling;
        }
        use robotou_core::session::{atomic_write, AtomicWrite};
        if atomic_write(path, ip.to_string().as_bytes(), AtomicWrite::Replace).is_ok() {
            SshRoute::Learned
        } else {
            SshRoute::Configured
        }
    }

    pub(crate) fn preferred(&self, ssh: &OpenSsh) -> Option<(Ipv6Addr, Vec<String>)> {
        let (ip, false) = self.cached()? else {
            return None;
        };
        Some((ip, self.direct_args(ssh, ip.into())))
    }

    pub(crate) fn direct_args(&self, ssh: &OpenSsh, ip: std::net::IpAddr) -> Vec<String> {
        let seconds = ssh.options.connect_timeout.as_secs().clamp(1, 3);
        let mut args = vec![
            if ip.is_ipv6() {
                "-6".into()
            } else {
                "-4".into()
            },
            "-o".into(),
            format!("HostName={ip}"),
            "-o".into(),
            "StrictHostKeyChecking=yes".into(),
            "-o".into(),
            format!("ConnectTimeout={seconds}"),
            "-o".into(),
            "ConnectionAttempts=1".into(),
        ];
        if let Some(name) = &self.key_alias {
            args.extend(["-o".into(), format!("HostKeyAlias={name}")]);
        }
        args
    }
}

/// Ask SSH to resolve aliases and Include/Match rules locally. Limit both
/// output and time. Older clients or unusual configurations keep their route.
pub(crate) fn effective(
    ssh: &OpenSsh,
    destination: &str,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Option<String> {
    let mut command = Command::new(&ssh.options.program);
    command
        .args(ssh.common_args(false))
        .args(["-G", "--", destination])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let (send, recv) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        if stdout
            .take(256 * 1024 + 1)
            .read_to_string(&mut text)
            .is_ok()
            && text.len() <= 256 * 1024
        {
            let _ = send.send(text);
        }
    });
    if wait(&mut child, timeout, cancel, || false).ok()? != Some(0) {
        return None;
    }
    recv.recv_timeout(Duration::from_millis(100)).ok()
}

pub(crate) fn can_fallback(err: &SshError) -> bool {
    // Only diagnostics from establishing the connection. Never retry a
    // started command, an interrupted session, or a failed authentication.
    let SshError::Unreachable(line) = err else {
        return false;
    };
    if line == &robotou_core::t!("No selected SSH interface could reach the host") {
        return true;
    }
    let line = line.to_ascii_lowercase();
    line.contains("could not resolve hostname")
        || line.contains("connect to host ")
        || line.contains("address family not supported")
        || line.contains("cannot assign requested address")
        || line.contains("connection timed out")
        || line.contains("connection refused")
        || line.contains("network is unreachable")
        || line.contains("no route to host")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::login;
    use crate::SshOptions;

    const CONFIG: &str = "user lin\nhostname 192.0.2.5\nport 2222\naddressfamily any\n";
    const V6: &str = "2001:1234:5678::10";

    #[test]
    fn workspace_routes_respect_ssh_policy_and_scope_cache_by_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let parse = |config: &str| Plan::parse(config, "dev", Some(dir.path()));
        for option in [
            "proxyjump bastion",
            "proxycommand ssh tunnel",
            "bindaddress 192.0.2.6",
            "bindinterface eth0",
            "canonicalizehostname true",
        ] {
            assert!(parse(&format!("{CONFIG}{option}\n")).is_none());
        }
        for family in ["inet", "inet6"] {
            assert!(parse(&CONFIG.replace("any", family)).is_none());
        }
        assert!(parse(&CONFIG.replace("192.0.2.5", "::1")).is_none());
        let plan = parse(CONFIG).unwrap();
        let ssh = OpenSsh::default();
        plan.remember(Some(V6.parse().unwrap()));
        let (_, args) = plan.preferred(&ssh).unwrap();
        assert!(args.contains(&"HostKeyAlias=[192.0.2.5]:2222".into()));
        assert!(args.contains(&"StrictHostKeyChecking=yes".into()));
        for config in [
            CONFIG.replace("2222", "22"),
            CONFIG.replace("lin", "min"),
            CONFIG.replace(".5", ".7"),
            format!("{CONFIG}hostkeyalias pinned\n"),
        ] {
            assert!(parse(&config).unwrap().preferred(&ssh).is_none());
        }
        assert!(Plan::parse(CONFIG, "other", Some(dir.path()))
            .unwrap()
            .preferred(&ssh)
            .is_none());
        let path = plan.cache.as_ref().unwrap();
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - MAX_AGE - Duration::from_secs(5))
            .unwrap();
        assert!(plan.preferred(&ssh).is_none());
        for candidate in [
            "::",
            "::1",
            "fe80::1",
            "ff02::1",
            "fd00::1",
            "::ffff:127.0.0.1",
            "2002:7f00:1::",
            "2001:db8::1",
            "-oHostName=localhost",
        ] {
            std::fs::write(path, candidate).unwrap();
            assert!(plan.preferred(&ssh).is_none(), "{candidate}");
        }
    }

    #[test]
    fn effective_ssh_configuration_preserves_alias_port_and_key_identity() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config");
        std::fs::write(
            &cfg,
            "Host dev\n HostName 192.0.2.5\n User lin\n Port 2222\n",
        )
        .unwrap();
        let mut ssh = OpenSsh::new(SshOptions {
            config_file: Some(cfg),
            ..Default::default()
        });
        if Command::new(&ssh.options.program)
            .arg("-V")
            .output()
            .is_err()
        {
            return;
        }
        ssh.workspace_cache = Some(dir.path().join("cache"));
        let plan = Plan::for_login(&ssh, "dev", Duration::from_secs(3), &AtomicBool::new(false));
        assert!(plan.learn());
        plan.remember(Some(V6.parse().unwrap()));
        let (_, args) = plan.preferred(&ssh).unwrap();
        let result = Command::new(&ssh.options.program)
            .args(args)
            .args(ssh.common_args(false))
            .args(["-G", "--", "dev"])
            .output()
            .unwrap();
        assert!(result.status.success());
        let output = String::from_utf8(result.stdout).unwrap();
        for expected in [
            "hostname 2001:1234:5678::10",
            "addressfamily inet6",
            "user lin",
            "port 2222",
            "hostkeyalias [192.0.2.5]:2222",
            "connecttimeout 3",
        ] {
            assert!(
                output.lines().any(|line| line.trim_end() == expected),
                "{expected}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn login_learns_on_first_use_and_falls_back_only_before_authentication() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = |name| dir.path().join(name);
        let executable = |name, body| {
            std::fs::write(path(name), body).unwrap();
            std::fs::set_permissions(path(name), std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        executable(
            "ip",
            r#"#!/bin/sh
echo "2: eth1 inet6 2001:1234::abcd/64 scope global"
echo "1: eth0 inet 192.0.2.5/24 scope global"
echo "1: eth0 inet6 fe80::1/64 scope link"
echo "1: eth0 inet6 2001:1234::dead/64 scope global temporary dynamic"
echo "1: eth0 inet6 $(cat "$HOME/address")/64 scope global dynamic"
"#,
        );
        executable(
            "ssh",
            r#"#!/bin/sh
export HOME="$(dirname "$0")"
export PATH="$HOME:/usr/bin:/bin"
for last; do
  if [ "$last" = -G ]; then
    printf 'user lin\nhostname 192.0.2.5\nport 2222\naddressfamily any\n'
    exit 0
  fi
done
if [ "$1" = -6 ]; then
  echo "$3" >> "$HOME/runs"
  case "$(cat "$HOME/outcome")" in
    auth) echo 'Permission denied (publickey)' >&2; exit 255 ;;
    changed) echo 'REMOTE HOST IDENTIFICATION HAS CHANGED!' >&2; exit 255 ;;
    down) echo 'ssh: connect to host example port 2222: Network is unreachable' >&2; exit 255 ;;
    late) printf 'robotou-probe-begin\nos=Linux\nrobotou-probe-end\n'; echo 'Connection timed out' >&2; exit 255 ;;
  esac
  export SSH_CONNECTION="::1 4321 ${3#HostName=} 2222"
else
  echo original >> "$HOME/runs"
  export SSH_CONNECTION='192.0.2.1 4321 192.0.2.5 2222'
fi
exec /bin/sh -c "$last"
"#,
        );
        let run = |outcome, cancel| {
            std::fs::write(path("outcome"), outcome).unwrap();
            let mut ssh = OpenSsh::new(SshOptions {
                program: path("ssh"),
                ..Default::default()
            });
            ssh.workspace_cache = Some(path("cache"));
            login::connect(
                &ssh,
                "dev",
                Duration::from_secs(5),
                &AtomicBool::new(cancel),
            )
        };
        std::fs::write(path("address"), V6).unwrap();
        let first = run("ok", false).unwrap().caps;
        assert!(first.summary().contains("IPv4"));
        assert_eq!(first.network.addresses.len(), 5);
        assert!(first
            .network
            .addresses
            .contains(&("eth0".into(), "192.0.2.5".parse().unwrap())));
        assert!(first
            .network
            .addresses
            .contains(&("eth0".into(), "fe80::1".parse().unwrap())));
        assert_eq!(first.network.ssh_route, SshRoute::Learned);
        let next = run("ok", false).unwrap().caps;
        assert!(next.summary().contains("IPv6"));
        assert_eq!(next.network.ssh_route, SshRoute::Preferred);
        #[cfg(target_os = "linux")]
        assert_eq!(next.network.authenticated_peer, Some(V6.parse().unwrap()));
        assert!(matches!(run("auth", false), Err(SshError::AuthRequired(_))));
        assert!(matches!(
            run("changed", false),
            Err(SshError::HostKeyChanged(_))
        ));
        assert!(matches!(run("late", false), Err(SshError::Unreachable(_))));
        assert!(matches!(run("cancel", true), Err(SshError::Cancelled)));
        let fallback = run("down", false).unwrap().caps;
        assert!(fallback.summary().contains("IPv4"));
        assert_eq!(fallback.network.ssh_route, SshRoute::Fallback);
        assert_eq!(
            run("ok", false).unwrap().caps.network.ssh_route,
            SshRoute::Cooling
        );
        std::fs::write(path("address"), "2001:1234:5678::11").unwrap();
        assert!(run("ok", false).unwrap().caps.summary().contains("IPv4"));
        assert!(run("ok", false).unwrap().caps.summary().contains("IPv6"));
        let ipv6 = format!("HostName={V6}");
        let runs = std::fs::read_to_string(path("runs")).unwrap();
        assert_eq!(
            runs.lines().collect::<Vec<_>>(),
            [
                "original",
                &ipv6,
                &ipv6,
                &ipv6,
                &ipv6,
                &ipv6,
                "original",
                "original",
                "original",
                "HostName=2001:1234:5678::11"
            ]
        );
    }
}
