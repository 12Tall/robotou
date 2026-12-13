//! Git on a remote host, for the git panel of a remote workspace (M7.4): started by the host's
//! robotou server, on the connection the files use (M8-4), Linux and Windows hosts alike. Git
//! never prompts (`GIT_TERMINAL_PROMPT=0`) and takes no optional locks.
//!
//! The panel works with local paths: the workspace's cache root stands for the root on the host,
//! and the cache mirrors the host's paths below it, so git's paths (relative to the repository)
//! name the same files the files tree shows. A repository whose top level is above the workspace
//! root maps to the matching directory above the cache root.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use robotou_git::{GitHost, GitOutput};

use crate::HostLink;

/// How long one git run may take.
const GIT_TIMEOUT: Duration = Duration::from_secs(120);

/// How long one may take on this machine: a commit's hooks can run a project's tests, and git was
/// never stopped here.
const LOCAL_GIT_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// Runs `git args` in `cwd` (as the server's machine names it) through the server on `link`.
fn run_git(
    link: &HostLink,
    cwd: &str,
    args: &[&str],
    timeout: Duration,
) -> std::io::Result<GitOutput> {
    let mut argv = vec!["git".to_string()];
    argv.extend(args.iter().map(|a| a.to_string()));
    let env = std::collections::BTreeMap::from([
        ("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()),
        ("GIT_OPTIONAL_LOCKS".to_string(), "0".to_string()),
        ("GIT_PAGER".to_string(), "cat".to_string()),
    ]);
    // A commit whose answer was lost must not run twice.
    let ran = link
        .with_once(|c| c.spawn(&argv, cwd, &env))?
        .finish(b"", timeout)?;
    Ok(GitOutput {
        code: ran.code.map(|c| c as i32),
        stdout: ran.stdout,
        stderr: ran.stderr,
    })
}

fn run_git_completion(
    link: &HostLink,
    cwd: &str,
    args: &[&str],
    timeout: Duration,
) -> std::io::Result<GitOutput> {
    let mut argv = vec![
        "git".to_string(),
        "-c".to_string(),
        "core.fsmonitor=false".to_string(),
    ];
    argv.extend(args.iter().map(|arg| (*arg).to_string()));
    let mut env = std::collections::BTreeMap::from([
        ("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()),
        ("GIT_OPTIONAL_LOCKS".to_string(), "0".to_string()),
        ("GIT_PAGER".to_string(), "cat".to_string()),
    ]);
    for name in [
        "GIT_TRACE",
        "GIT_TRACE_SETUP",
        "GIT_TRACE_PACKET",
        "GIT_TRACE_PACK_ACCESS",
        "GIT_TRACE_PERFORMANCE",
        "GIT_TRACE_CURL",
        "GIT_TRACE_SHALLOW",
        "GIT_TRACE_FSMONITOR",
        "GIT_TRACE_REFS",
        "GIT_TRACE2",
        "GIT_TRACE2_EVENT",
        "GIT_TRACE2_PERF",
    ] {
        env.insert(name.to_string(), "0".to_string());
    }
    let ran = link
        .with_once(|client| client.spawn(&argv, cwd, &env))?
        .finish(b"", timeout)?;
    Ok(GitOutput {
        code: ran.code.map(|code| code as i32),
        stdout: ran.stdout,
        stderr: ran.stderr,
    })
}

/// Git on this machine, through its robotou server (M10): paths are the same on both sides.
pub struct LocalServerGit {
    link: Arc<HostLink>,
}

impl LocalServerGit {
    pub fn new(link: Arc<HostLink>) -> LocalServerGit {
        LocalServerGit { link }
    }
}

impl GitHost for LocalServerGit {
    fn run(&self, dir: &Path, args: &[&str]) -> std::io::Result<GitOutput> {
        // The server is in a folder of its own.
        let dir = std::path::absolute(dir)?;
        let cwd = dir.to_str().ok_or_else(|| {
            std::io::Error::other(format!("{} is not valid Unicode", dir.display()))
        })?;
        run_git(&self.link, cwd, args, LOCAL_GIT_TIMEOUT)
    }

    fn local_branches_bounded(&self, dir: &Path, limit: usize, timeout: Duration) -> Vec<String> {
        if limit == 0 {
            return Vec::new();
        }
        let Ok(dir) = std::path::absolute(dir) else {
            return Vec::new();
        };
        let Some(cwd) = dir.to_str() else {
            return Vec::new();
        };
        let count = format!("--count={limit}");
        let Ok(out) = run_git_completion(
            &self.link,
            cwd,
            &[
                "for-each-ref",
                count.as_str(),
                "--format=%(refname:short)",
                "refs/heads",
                "refs/remotes",
            ],
            timeout,
        ) else {
            return Vec::new();
        };
        if out.code != Some(0) || out.stdout.len() > 1024 * 1024 || out.stderr.len() > 1024 * 1024 {
            return Vec::new();
        }
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|line| {
                !line.is_empty() && line.len() <= 1024 && !line.chars().any(char::is_control)
            })
            .take(limit)
            .map(str::to_string)
            .collect()
    }

    fn null_device(&self) -> &'static str {
        if cfg!(windows) {
            "NUL"
        } else {
            "/dev/null"
        }
    }

    fn available(&self) -> bool {
        run_git(&self.link, "", &["--version"], GIT_TIMEOUT).is_ok_and(|out| out.code == Some(0))
    }
}

/// Git on a host, whose `remote_root` is seen here as `local_root`.
pub struct HostGit {
    link: Arc<HostLink>,
    local_root: PathBuf,
    remote_root: String,
}

impl HostGit {
    /// Git through the host's server on `link`; `remote_root` in the `/C:/p` form on a Windows
    /// host.
    pub fn through_server(link: Arc<HostLink>, local_root: &Path, remote_root: &str) -> HostGit {
        HostGit {
            link,
            local_root: local_root.to_path_buf(),
            remote_root: remote_root.trim_end_matches('/').to_string(),
        }
    }

    /// Runs `git args` in the host directory `dir` (SFTP form) through the server.
    fn run_on_server(link: &HostLink, dir: &str, args: &[&str]) -> std::io::Result<GitOutput> {
        run_git(
            link,
            &crate::server_files::host_root(dir),
            args,
            GIT_TIMEOUT,
        )
    }

    /// The host's parts of the root, `/home/deb/p` → `[home, deb, p]`.
    fn remote_parts(&self) -> Vec<&str> {
        self.remote_root
            .split('/')
            .filter(|p| !p.is_empty())
            .collect()
    }

    /// The host path of the local path `local`: the root or below it, or one of the root's
    /// parents. `None` for anything else.
    pub fn to_remote(&self, local: &Path) -> Option<String> {
        let parts = self.remote_parts();
        if let Ok(rel) = local.strip_prefix(&self.local_root) {
            let mut out = parts.iter().map(|p| p.to_string()).collect::<Vec<_>>();
            for part in rel.components() {
                match part {
                    Component::Normal(name) => out.push(name.to_str()?.to_string()),
                    Component::CurDir => {}
                    _ => return None,
                }
            }
            return Some(format!("/{}", out.join("/")));
        }
        let depth = self
            .local_root
            .ancestors()
            .position(|ancestor| ancestor == local)?;
        let kept = parts.len().checked_sub(depth)?;
        Some(format!("/{}", parts[..kept].join("/")))
    }

    /// The local path of the host path `remote`: the inverse of [`HostGit::to_remote`].
    pub fn to_local(&self, remote: &str) -> Option<PathBuf> {
        let remote = remote.trim_end_matches('/');
        let parts = self.remote_parts();
        let theirs: Vec<&str> = remote.split('/').filter(|p| !p.is_empty()).collect();
        if theirs.len() >= parts.len() && theirs[..parts.len()] == parts[..] {
            let mut local = self.local_root.clone();
            for part in &theirs[parts.len()..] {
                if *part == ".." || *part == "." {
                    return None;
                }
                local.push(part);
            }
            return Some(local);
        }
        if parts.len() > theirs.len() && parts[..theirs.len()] == theirs[..] {
            let up = parts.len() - theirs.len();
            return self.local_root.ancestors().nth(up).map(Path::to_path_buf);
        }
        None
    }
}

impl GitHost for HostGit {
    fn run(&self, dir: &Path, args: &[&str]) -> std::io::Result<GitOutput> {
        let remote = self.to_remote(dir).ok_or_else(|| {
            std::io::Error::other(format!("{} is not in the remote workspace", dir.display()))
        })?;
        HostGit::run_on_server(&self.link, &remote, args)
    }

    fn toplevel(&self, dir: &Path) -> Option<PathBuf> {
        let out = self.run(dir, &["rev-parse", "--show-toplevel"]).ok()?;
        if out.code != Some(0) {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        self.to_local(text.trim_end_matches(['\r', '\n']))
    }

    fn null_device(&self) -> &'static str {
        "/dev/null"
    }

    fn available(&self) -> bool {
        let root = format!("/{}", self.remote_parts().join("/"));
        HostGit::run_on_server(&self.link, &root, &["--version"])
            .is_ok_and(|out| out.code == Some(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn completion_runner_disables_environment_and_configured_git_traces() {
        use std::process::Command;
        use std::sync::mpsc::channel;

        if !Command::new("git")
            .arg("--version")
            .status()
            .is_ok_and(|status| status.success())
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        assert!(Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args([
                "-c",
                "user.name=Completion Test",
                "-c",
                "user.email=completion@example.invalid",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "initial",
            ])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .args(["branch", "known-completion-branch"])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success());
        let event_trace = dir.path().join("configured-event.trace");
        let normal_trace = dir.path().join("configured-normal.trace");
        let inherited_trace = dir.path().join("inherited-event.trace");
        let config = dir.path().join("gitconfig");
        std::fs::write(
            &config,
            format!(
                "[trace2]\n\teventTarget = {}\n\tnormalTarget = {}\n",
                event_trace.display(),
                normal_trace.display()
            ),
        )
        .unwrap();

        let place = robotou_server::Place::at(dir.path().join("run"));
        let (ready_tx, ready_rx) = channel();
        let server_place = place.clone();
        let server = std::thread::spawn(move || {
            robotou_server::daemon::serve(&server_place, Duration::from_secs(600), move || {
                let _ = ready_tx.send(());
            })
        });
        ready_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let mut values = std::env::vars().collect::<std::collections::BTreeMap<_, _>>();
        values.insert(
            "GIT_CONFIG_GLOBAL".into(),
            config.to_string_lossy().into_owned(),
        );
        values.insert(
            "GIT_TRACE2_EVENT".into(),
            inherited_trace.to_string_lossy().into_owned(),
        );
        let client = robotou_server::Client::connect(&place)
            .unwrap()
            .with_environment(robotou_server::proto::Environment(values))
            .unwrap();
        let git = LocalServerGit::new(Arc::new(HostLink::new(move || {
            Ok(crate::server_files::Link::client(client.clone()))
        })));
        let branches = git.local_branches_bounded(&repo, 200, Duration::from_secs(5));
        assert!(
            branches
                .iter()
                .any(|branch| branch == "known-completion-branch"),
            "the completion Git query did not succeed: {branches:?}"
        );
        assert!(!event_trace.exists());
        assert!(!normal_trace.exists());
        assert!(!inherited_trace.exists());
        robotou_server::Client::connect(&place)
            .unwrap()
            .stop()
            .unwrap();
        server.join().unwrap().unwrap();
    }

    #[test]
    fn paths_map_between_the_cache_and_the_host() {
        // Mapping paths reaches nothing: the link is never dialled.
        let link = Arc::new(HostLink::new(|| Err(std::io::Error::other("not dialled"))));
        let local = Path::new("/cache/dev/home/deb/p");
        let g = HostGit::through_server(link, local, "/home/deb/p");
        assert_eq!(g.to_remote(local).unwrap(), "/home/deb/p");
        assert_eq!(
            g.to_remote(&local.join("src/a b.rs")).unwrap(),
            "/home/deb/p/src/a b.rs"
        );
        assert_eq!(
            g.to_remote(Path::new("/cache/dev/home/deb")).unwrap(),
            "/home/deb"
        );
        assert_eq!(g.to_remote(Path::new("/elsewhere")), None);
        assert!(g.run(Path::new("/elsewhere"), &["status"]).is_err());
        assert_eq!(g.to_local("/home/deb/p").unwrap(), local);
        assert_eq!(g.to_local("/home/deb/p/src").unwrap(), local.join("src"));
        assert_eq!(
            g.to_local("/home/deb").unwrap(),
            Path::new("/cache/dev/home/deb")
        );
        assert_eq!(g.to_local("/srv/other"), None);
        assert_eq!(g.to_local("/home/deb/p/../../etc"), None);
    }
}
