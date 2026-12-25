//! The capability probe: one short remote command, run after login, that reports what the host
//! has. It runs under `sh -c` so it works whatever the user's login shell is (fish, csh, …), and
//! it brackets its report with markers so text a login script prints is not mistaken for it.
//! `robotou server status` tells a robotou with the terminal server: it never starts one, and an
//! older robotou refuses the two words at once instead of starting its interface.

use std::sync::atomic::AtomicBool;
use std::time::Duration;

use robotou_core::t;

use crate::quote::sh_quote;
use crate::ssh::{SshError, Transport};

/// Local connection history. The remote report cannot set this value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SshRoute {
    #[default]
    Configured,
    Learned,
    Preferred,
    Measured,
    Fallback,
    Cooling,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Network {
    /// Address of the host side of this SSH connection, when reported.
    pub ssh_address: Option<std::net::IpAddr>,
    pub ssh_route: SshRoute,
    pub addresses: Vec<(String, std::net::IpAddr)>,
    /// Set only after a strict host-key-checked login to an explicit address.
    #[cfg(target_os = "linux")]
    pub(crate) authenticated_peer: Option<std::net::IpAddr>,
    /// One stable IPv6 address discovered inside the authenticated session.
    pub workspace_ipv6: Option<std::net::Ipv6Addr>,
    /// The selected client interface, when explicitly bound.
    pub interface: Option<String>,
    #[cfg(target_os = "linux")]
    pub endpoint: Option<crate::route::Endpoint>,
}

/// The binary selected by SSH can differ from the daemon serving its sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledBuild {
    pub version: String,
    pub commit: Option<String>,
}

impl InstalledBuild {
    fn parse(line: &str) -> Option<Self> {
        let value = line.strip_prefix("robotou ")?;
        let (version, commit) = match value.split_once(" (") {
            Some((v, tail)) => {
                let hash = tail.strip_suffix(')')?;
                if !(7..=40).contains(&hash.len()) || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                (v, Some(hash.to_ascii_lowercase()))
            }
            None => (value, None),
        };
        if version.len() > 64
            || !version.starts_with(|c: char| c.is_ascii_digit())
            || !version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b))
        {
            return None;
        }
        Some(Self {
            version: version.into(),
            commit,
        })
    }

    pub fn matches_commit(&self, commit: &str) -> bool {
        self.commit.as_ref().is_some_and(|hash| {
            commit
                .get(..hash.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(hash))
        })
    }
}

/// What the probe found on a host.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Capabilities {
    /// The host's own name, `uname -n`, so a test can tell which machine answered.
    pub hostname: String,
    pub network: Box<Network>,
    /// `uname -s`, e.g. `Linux`.
    pub os: String,
    /// `uname -m`, e.g. `x86_64`.
    pub arch: String,
    /// The remote `$HOME`.
    pub home: String,
    /// The login shell, `$SHELL`.
    pub shell: String,
    /// The path of a robotou on the host that has the terminal server (`robotou server`):
    /// `~/.robotou/bin/robotou`, else one on the non-interactive PATH.
    pub server: Option<String>,
    pub installed: Option<Box<InstalledBuild>>,
    /// The disk build changed since this probe, without replacing the active link.
    pub server_updated: bool,
    /// git's path when git is on the non-interactive PATH.
    pub git: Option<String>,
    /// The `sftp-server` binary when it is at a usual place. Servers that use `internal-sftp`
    /// have none and may still offer SFTP.
    pub sftp_server: Option<String>,
}

impl Capabilities {
    /// Whether the host is Windows: its commands are `cmd` lines (see [`crate::windows`]).
    pub fn is_windows(&self) -> bool {
        self.os == "Windows"
    }

    pub fn address_family(&self) -> Option<&'static str> {
        self.network
            .ssh_address
            .map(|ip| if ip.is_ipv6() { "IPv6" } else { "IPv4" })
    }

    /// A one-line summary for the status line, e.g. `Linux x86_64 · robotou server · git · sftp`.
    pub fn summary(&self) -> String {
        let mut parts = vec![format!("{} {}", self.os, self.arch)];
        if let Some(family) = self.address_family() {
            parts.push(family.into());
        }
        if self.server.is_some() {
            parts.push("robotou server".into());
        }
        parts.push(if self.git.is_some() {
            "git".into()
        } else {
            t!("no git")
        });
        if self.sftp_server.is_some() {
            parts.push("sftp".into());
        }
        parts.join(" · ")
    }
}

pub(crate) const BEGIN: &str = "robotou-probe-begin";
pub(crate) const END: &str = "robotou-probe-end";

/// The POSIX script the probe runs. Every value is one `key=value` line. With `serve`, what
/// follows the report is the robotou server it found, `server stdio`, started in place of the
/// shell, so the same login carries on as the protocol (see [`crate::login`]): the shell's own
/// standard input is kept for it, and nothing the probe runs can read it or write after the end
/// marker.
fn script(serve: bool, learn: bool) -> String {
    let keep = if serve { "exec 3<&0 </dev/null\n" } else { "" };
    let network = if learn {
        r#"if [ -n "$SSH_CONNECTION" ] && command -v awk >/dev/null 2>&1; then
  if command -v ip >/dev/null 2>&1; then
    ip -o addr show 2>/dev/null | awk -v local_ip="$addr" '
      $3 == "inet" || $3 == "inet6" {
        split($4, a, "/")
        if (++reported <= 256) print "interface_ip=" $2 " " a[1]
        if (a[1] == local_ip) device = $1
        if ($3 != "inet6" || $0 !~ / scope global( |$)/) next
        if ($0 ~ / (temporary|tentative|deprecated|dadfailed)( |$)/) next
        iface[++n] = $1
        ip[n] = a[1]
      }
      END {
        for (i = 1; i <= n; i++) if (iface[i] == device) print "workspace_ipv6=" ip[i]
        for (i = 1; i <= n; i++) if (iface[i] != device) print "workspace_ipv6=" ip[i]
      }'
  elif command -v ifconfig >/dev/null 2>&1; then
    ifconfig -a 2>/dev/null | awk '$1 == "inet6" && !/temporary|tentative|deprecated/ { print "workspace_ipv6=" $2 }'
  fi
fi"#
    } else {
        ""
    };
    let start = if serve {
        "\nif [ -n \"$srv\" ]; then exec \"$srv\" server stdio <&3 3<&-; fi"
    } else {
        ""
    };
    format!(
        r#"{keep}echo {BEGIN}
echo "hostname=$(uname -n)"
echo "os=$(uname -s)"
echo "arch=$(uname -m)"
echo "home=$HOME"
echo "shell=$SHELL"
case "$SSH_CONNECTION" in
  *" "*) addr=${{SSH_CONNECTION% *}}; addr=${{addr##* }}; echo "ssh_address=$addr" ;;
esac
{network}
if command -v git >/dev/null 2>&1; then echo "git=$(command -v git)"; fi
srv=
for p in "$HOME/.robotou/bin/robotou" "$(command -v robotou 2>/dev/null)"; do
  if [ -n "$p" ] && [ -x "$p" ]; then
    "$p" server status </dev/null >/dev/null 2>&1; s=$?
    if [ "$s" = 0 ] || [ "$s" = 3 ]; then echo "server=$p"; srv=$p; break; fi
  fi
done
if [ -n "$srv" ]; then "$srv" --version </dev/null 2>/dev/null; fi
for p in /usr/lib/openssh/sftp-server /usr/libexec/openssh/sftp-server /usr/lib/ssh/sftp-server /usr/libexec/sftp-server; do
  if [ -x "$p" ]; then echo "sftp=$p"; break; fi
done
echo {END}{start}"#
    )
}

/// The remote command line of the probe.
pub fn command() -> String {
    format!("sh -c {}", sh_quote(&script(false, false)))
}

/// The remote command line of the probe that goes on as the robotou server it found.
pub fn serving_command() -> String {
    workspace_command(false)
}

pub(crate) fn workspace_command(learn: bool) -> String {
    format!("sh -c {}", sh_quote(&script(true, learn)))
}

/// Reads the probe's report. Lines outside the markers (a login banner, say) are ignored; a
/// report without both markers is an error.
pub fn parse(stdout: &str) -> Result<Capabilities, String> {
    let begin = stdout
        .lines()
        .position(|l| l.trim_end() == BEGIN)
        .ok_or_else(|| t!("the host did not run the probe (no start marker)"))?;
    let mut caps = Capabilities::default();
    for line in stdout.lines().skip(begin + 1) {
        let line = line.trim_end_matches('\r');
        if line == END {
            if caps.os.is_empty() {
                return Err(t!("the probe did not report the operating system"));
            }
            return Ok(caps);
        }
        if caps.server.is_some() && line.starts_with("robotou ") {
            caps.installed = InstalledBuild::parse(line).map(Box::new);
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.to_string();
        match key {
            "hostname" => caps.hostname = value,
            "ssh_address" => caps.network.ssh_address = value.parse().ok(),
            "interface_ip" if caps.network.addresses.len() < 256 => {
                if let Some((name, ip)) = value.split_once(' ') {
                    if let Ok(ip) = ip.parse() {
                        caps.network.addresses.push((name.into(), ip));
                    }
                }
            }
            "workspace_ipv6" => {
                if let Ok(ip) = value.parse::<std::net::Ipv6Addr>() {
                    if crate::address::usable(ip)
                        && (caps.network.workspace_ipv6.is_none()
                            || caps.network.ssh_address == Some(ip.into()))
                    {
                        caps.network.workspace_ipv6 = Some(ip);
                    }
                }
            }
            "os" => caps.os = value,
            "arch" => caps.arch = value,
            "home" => caps.home = value,
            "shell" => caps.shell = value,
            "server" => caps.server = Some(value),
            "git" => caps.git = Some(value),
            "sftp" => caps.sftp_server = Some(value),
            _ => {}
        }
    }
    Err(t!("the probe's report was cut off (no end marker)"))
}

/// Runs the probe on `destination`: the POSIX one, then, when the host did not run that, the
/// Windows one (see [`crate::windows`]). Login and connection errors come back at once.
pub fn run(
    transport: &dyn Transport,
    destination: &str,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Capabilities, SshError> {
    match run_one(transport, destination, &command(), timeout, cancel) {
        Err(SshError::Failed(posix)) => run_windows(transport, destination, posix, timeout, cancel),
        other => other,
    }
}

/// The Windows probe, after the POSIX one failed with `posix`: a host that is not Windows
/// either says what the POSIX probe did.
pub fn run_windows(
    transport: &dyn Transport,
    destination: &str,
    posix: String,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Capabilities, SshError> {
    let windows = crate::windows::probe_command();
    match run_one(transport, destination, &windows, timeout, cancel) {
        Ok(mut caps) if caps.is_windows() => {
            crate::windows::normalize(&mut caps);
            Ok(caps)
        }
        Err(e @ (SshError::Cancelled | SshError::TimedOut)) => Err(e),
        // Not Windows either: what the POSIX probe said is the better reason.
        _ => Err(SshError::Failed(posix)),
    }
}

/// The failure of a probe that ended with `status` and `stderr`.
pub(crate) fn exited(status: Option<i32>, stderr: &str) -> SshError {
    SshError::Failed(t!(
        "the probe exited with {status}: {stderr}",
        status = status.map_or_else(|| t!("a signal"), |c| c.to_string()),
        stderr = stderr.trim()
    ))
}

fn run_one(
    transport: &dyn Transport,
    destination: &str,
    command: &str,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Capabilities, SshError> {
    let out = transport.run(destination, command, timeout, cancel)?;
    if out.status != Some(0) {
        return Err(exited(out.status, &out.stderr));
    }
    parse(&String::from_utf8_lossy(&out.stdout)).map_err(SshError::Failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPORT: &str = "Welcome to dev!\nrobotou-probe-begin\nhostname=dev\nos=Linux\narch=x86_64\nhome=/home/deb\nshell=/usr/bin/fish\nserver=/home/deb/.robotou/bin/robotou\ngit=/usr/bin/git\nsftp=/usr/lib/openssh/sftp-server\nrobotou-probe-end\n";

    #[test]
    fn parses_a_report_and_ignores_a_banner() {
        let caps = parse(REPORT).unwrap();
        assert_eq!(caps.os, "Linux");
        assert_eq!(caps.hostname, "dev");
        assert_eq!(caps.shell, "/usr/bin/fish");
        assert_eq!(
            caps.server.as_deref(),
            Some("/home/deb/.robotou/bin/robotou")
        );
        assert_eq!(caps.summary(), "Linux x86_64 · robotou server · git · sftp");
    }

    #[test]
    fn missing_tools_are_none_and_bad_reports_are_errors() {
        let bare = "robotou-probe-begin\r\nos=Linux\r\narch=armv7l\r\nhome=/root\r\nshell=/bin/ash\r\nrobotou-probe-end\r\n";
        let caps = parse(bare).unwrap();
        assert_eq!(caps.server, None);
        assert_eq!(caps.summary(), "Linux armv7l · no git");
        assert!(parse("Welcome\n").is_err());
        assert!(parse("robotou-probe-begin\nos=Linux\n").is_err(), "cut off");
        assert!(
            parse("robotou-probe-begin\nrobotou-probe-end\n").is_err(),
            "no os"
        );
    }

    /// Answers the POSIX probe with `posix` and the Windows one with `windows`.
    struct TwoProbes {
        posix: Result<crate::ssh::RunOutput, SshError>,
        windows: Result<crate::ssh::RunOutput, SshError>,
        runs: std::sync::Mutex<Vec<String>>,
    }

    impl Transport for TwoProbes {
        fn run(
            &self,
            _destination: &str,
            remote_command: &str,
            _timeout: Duration,
            _cancel: &AtomicBool,
        ) -> Result<crate::ssh::RunOutput, SshError> {
            self.runs.lock().unwrap().push(remote_command.into());
            if remote_command.starts_with("sh -c") {
                self.posix.clone()
            } else {
                self.windows.clone()
            }
        }
    }

    fn out(status: i32, stdout: &str, stderr: &str) -> Result<crate::ssh::RunOutput, SshError> {
        Ok(crate::ssh::RunOutput {
            status: Some(status),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.into(),
        })
    }

    #[test]
    fn installed_build_is_distinct_from_the_running_daemon() {
        let report = |version: &str| {
            parse(&REPORT.replace("git=/", &format!("robotou {version}\r\ngit=/")))
                .unwrap()
                .installed
        };
        let build = report("0.10.5-linux.7 (f3eec31)").unwrap();
        assert_eq!(build.version, "0.10.5-linux.7");
        assert!(build.matches_commit("f3eec31abc"));
        assert!(!build.matches_commit("f3eec32abc"));
        assert!(!report("0.10.5").unwrap().matches_commit("f3eec31abc"));
        for bad in [
            "0.10.5 (f3)",
            "0.10.5 (xxxxxxx)",
            "0.10.5\x1b",
            "0.10.5 (abcdef1) more",
        ] {
            assert!(report(bad).is_none());
        }
        assert!(parse(REPORT).unwrap().installed.is_none());
    }

    fn probe(fake: &TwoProbes) -> Result<Capabilities, SshError> {
        run(fake, "h", Duration::from_secs(1), &AtomicBool::new(false))
    }

    #[test]
    fn a_host_without_sh_is_asked_as_windows() {
        let fake = TwoProbes {
            posix: out(1, "", "'sh' is not recognized as an internal or external command"),
            windows: out(
                0,
                "robotou-probe-begin\r\nos=Windows\r\narch=AMD64\r\nhostname=WIN\r\nhome=C:\\Users\\me\r\nshell=C:\\Windows\\system32\\cmd.exe\r\nserver=C:\\Users\\me\\.robotou\\bin\\robotou.exe\r\nrobotou-probe-end\r\n",
                "",
            ),
            runs: Default::default(),
        };
        let caps = probe(&fake).unwrap();
        assert!(caps.is_windows());
        assert_eq!(caps.arch, "x86_64");
        assert_eq!(caps.home, "/C:/Users/me");
        assert_eq!(
            caps.server.as_deref(),
            Some(r"C:\Users\me\.robotou\bin\robotou.exe")
        );
        assert_eq!(fake.runs.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_unix_host_is_asked_once_and_a_failure_keeps_the_posix_reason() {
        let unix = TwoProbes {
            posix: out(0, REPORT, ""),
            windows: out(1, "", "never asked"),
            runs: Default::default(),
        };
        assert_eq!(probe(&unix).unwrap().os, "Linux");
        assert_eq!(unix.runs.lock().unwrap().len(), 1);

        let neither = TwoProbes {
            posix: out(127, "", "sh: not found"),
            windows: out(127, "", "echo: not found"),
            runs: Default::default(),
        };
        let err = probe(&neither).unwrap_err().to_string();
        assert!(err.contains("sh: not found"), "{err}");

        let refused = TwoProbes {
            posix: Err(SshError::AuthRequired("denied".into())),
            windows: out(0, "", ""),
            runs: Default::default(),
        };
        assert!(matches!(probe(&refused), Err(SshError::AuthRequired(_))));
        assert_eq!(refused.runs.lock().unwrap().len(), 1, "not asked again");
    }

    /// The probe command, run by a local `sh` as the remote shell would, reports this machine.
    #[cfg(unix)]
    #[test]
    fn the_probe_runs_under_a_posix_shell() {
        let out = std::process::Command::new("sh")
            .args(["-c", &command()])
            .output()
            .expect("run sh");
        assert!(out.status.success());
        let caps = parse(&String::from_utf8_lossy(&out.stdout)).unwrap();
        assert!(!caps.os.is_empty() && !caps.arch.is_empty());
    }
}
