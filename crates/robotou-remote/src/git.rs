//! Git on a remote host, for the git panel of a remote workspace (M7.4). Each run is one
//! `ssh <host> -- cd <dir> && git …` with the same non-interactive options as every other run;
//! git never prompts (`GIT_TERMINAL_PROMPT=0`) and takes no optional locks.
//!
//! The panel works with local paths: the workspace's cache root stands for the root on the host,
//! and the cache mirrors the host's paths below it, so git's paths (relative to the repository)
//! name the same files the files tree shows. A repository whose top level is above the workspace
//! root maps to the matching directory above the cache root.

use std::path::{Component, Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use robotou_git::{GitHost, GitOutput};

use crate::quote::{sh_command, sh_quote};
use crate::ssh::Transport;

/// How long one git run may take.
const GIT_TIMEOUT: Duration = Duration::from_secs(120);

/// Git on `destination`, whose `remote_root` is seen here as `local_root`.
pub struct SshGit {
    transport: Arc<dyn Transport>,
    destination: String,
    local_root: PathBuf,
    remote_root: String,
}

impl SshGit {
    pub fn new(
        transport: Arc<dyn Transport>,
        destination: &str,
        local_root: &Path,
        remote_root: &str,
    ) -> SshGit {
        SshGit {
            transport,
            destination: destination.to_string(),
            local_root: local_root.to_path_buf(),
            remote_root: remote_root.trim_end_matches('/').to_string(),
        }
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

    /// The local path of the host path `remote`: the inverse of [`SshGit::to_remote`].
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

    fn run_remote(&self, command: &str) -> std::io::Result<GitOutput> {
        let out = self
            .transport
            .run(
                &self.destination,
                command,
                GIT_TIMEOUT,
                &AtomicBool::new(false),
            )
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(GitOutput {
            code: out.status,
            stdout: out.stdout,
            stderr: out.stderr.into_bytes(),
        })
    }
}

impl GitHost for SshGit {
    fn run(&self, dir: &Path, args: &[&str]) -> std::io::Result<GitOutput> {
        let remote = self.to_remote(dir).ok_or_else(|| {
            std::io::Error::other(format!("{} is not in the remote workspace", dir.display()))
        })?;
        self.run_remote(&format!(
            "cd {} && env GIT_TERMINAL_PROMPT=0 GIT_OPTIONAL_LOCKS=0 git {}",
            sh_quote(&remote),
            sh_command(args)
        ))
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
        self.run_remote("git --version")
            .is_ok_and(|out| out.code == Some(0))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::ssh::{RunOutput, SshError};

    /// Records the remote command lines and answers each with `stdout`.
    struct Recorder {
        commands: Mutex<Vec<String>>,
        stdout: &'static str,
    }

    impl Transport for Recorder {
        fn run(
            &self,
            _destination: &str,
            remote_command: &str,
            _timeout: Duration,
            _cancel: &AtomicBool,
        ) -> Result<RunOutput, SshError> {
            self.commands.lock().unwrap().push(remote_command.into());
            Ok(RunOutput {
                status: Some(0),
                stdout: self.stdout.as_bytes().to_vec(),
                stderr: String::new(),
            })
        }
    }

    fn git(stdout: &'static str) -> (SshGit, Arc<Recorder>) {
        let recorder = Arc::new(Recorder {
            commands: Mutex::new(Vec::new()),
            stdout,
        });
        let local = Path::new("/cache/dev/home/deb/p");
        (
            SshGit::new(recorder.clone(), "deb@dev", local, "/home/deb/p"),
            recorder,
        )
    }

    #[test]
    fn paths_map_between_the_cache_and_the_host() {
        let (g, _) = git("");
        let local = Path::new("/cache/dev/home/deb/p");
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
        assert_eq!(g.to_local("/home/deb/p").unwrap(), local);
        assert_eq!(g.to_local("/home/deb/p/src").unwrap(), local.join("src"));
        assert_eq!(
            g.to_local("/home/deb").unwrap(),
            Path::new("/cache/dev/home/deb")
        );
        assert_eq!(g.to_local("/srv/other"), None);
        assert_eq!(g.to_local("/home/deb/p/../../etc"), None);
    }

    #[test]
    fn git_runs_in_the_host_directory_quoted_and_without_prompts() {
        let (g, recorder) = git("");
        g.run(
            Path::new("/cache/dev/home/deb/p"),
            &["commit", "-m", "it's done; rm -rf /"],
        )
        .unwrap();
        assert_eq!(
            recorder.commands.lock().unwrap()[0],
            "cd /home/deb/p && env GIT_TERMINAL_PROMPT=0 GIT_OPTIONAL_LOCKS=0 git commit -m \
             'it'\\''s done; rm -rf /'"
        );
        assert!(g.run(Path::new("/elsewhere"), &["status"]).is_err());
    }

    #[test]
    fn the_top_level_comes_back_as_a_local_path() {
        let (g, _) = git("/home/deb\n");
        assert_eq!(
            g.toplevel(Path::new("/cache/dev/home/deb/p")).unwrap(),
            Path::new("/cache/dev/home/deb")
        );
    }
}
