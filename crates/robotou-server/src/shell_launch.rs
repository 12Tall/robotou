//! Explicit planning for robotou-owned interactive shell launches.

use std::collections::BTreeMap;
#[cfg(unix)]
use std::fs;
#[cfg(unix)]
use std::fs::{File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use robotou_core::shell_integration::{LaunchToken, ShellKind};

#[cfg(unix)]
const VERSION: &str = "v1-pass2b-1";
#[cfg(unix)]
const BASH_SCRIPT: &str = include_str!("shell_integration/bash.sh");
#[cfg(unix)]
const BASH_RC: &str = r#"# robotou private interactive Bash wrapper v1
if [[ -r ${HOME-}/.bashrc ]]; then . "${HOME}/.bashrc"; fi
if [[ -r ${ROBOTOU_BASH_INTEGRATION-} ]]; then
    . "$ROBOTOU_BASH_INTEGRATION"
fi
unset ROBOTOU_BASH_INTEGRATION
"#;

/// Why integration is unavailable while the ordinary shell can still start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsupportedShell {
    Shell,
    Materialization,
}

/// A complete child command plan. Its Debug output never exposes bootstrap environment values.
#[derive(Clone)]
pub struct ShellLaunch {
    pub program: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub integration: Result<ShellIntegrationLaunch, UnsupportedShell>,
}

impl std::fmt::Debug for ShellLaunch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellLaunch")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("integration", &self.integration)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellIntegrationLaunch {
    pub kind: ShellKind,
    pub token: LaunchToken,
}

#[derive(Debug, Clone)]
pub struct ShellLaunchOptions<'a> {
    pub shell: &'a str,
    pub data_dir: &'a Path,
    pub integration: bool,
    pub load_bash_completion: bool,
    pub history_exclude: &'a [String],
}

impl ShellLaunch {
    /// Plan an interactive shell. Unsupported shells remain completely ordinary.
    pub fn plan(options: ShellLaunchOptions<'_>) -> ShellLaunch {
        let program = options.shell.to_string();
        if !options.integration {
            return ordinary(program, UnsupportedShell::Shell);
        }
        let Some(kind) = identify(options.shell) else {
            return ordinary(program, UnsupportedShell::Shell);
        };
        let token = random_token();
        let data_dir = if options.data_dir.is_absolute() {
            options.data_dir.to_path_buf()
        } else {
            match std::env::current_dir() {
                Ok(cwd) => cwd.join(options.data_dir),
                Err(_) => return ordinary(program, UnsupportedShell::Materialization),
            }
        };
        let data_dir = normalize_absolute(&data_dir);
        let files = match materialize(&data_dir) {
            Ok(files) => files,
            Err(_) => return ordinary(program, UnsupportedShell::Materialization),
        };
        let (Some(bash), Some(bash_rc)) = (files.bash.to_str(), files.bash_rc.to_str()) else {
            return ordinary(program, UnsupportedShell::Materialization);
        };
        let mut env = BTreeMap::new();
        env.insert("ROBOTOU_SHELL_TOKEN".into(), token.expose().into());
        debug_assert_eq!(kind, ShellKind::Bash);
        env.insert("ROBOTOU_BASH_INTEGRATION".into(), bash.into());
        if !options.history_exclude.is_empty() {
            env.insert(
                "ROBOTOU_HISTORY_EXCLUDE".into(),
                options.history_exclude.join("\n"),
            );
        }
        env.insert(
            "ROBOTOU_LOAD_BASH_COMPLETION".into(),
            if options.load_bash_completion {
                "1"
            } else {
                "0"
            }
            .into(),
        );
        let args = vec![
            "--noprofile".into(),
            "--rcfile".into(),
            bash_rc.into(),
            "-i".into(),
        ];
        ShellLaunch {
            program,
            args,
            env,
            integration: Ok(ShellIntegrationLaunch { kind, token }),
        }
    }
}

fn normalize_absolute(path: &Path) -> PathBuf {
    use std::path::Component;

    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::Normal(name) => normalized.push(name),
        }
    }
    normalized
}

fn ordinary(program: String, why: UnsupportedShell) -> ShellLaunch {
    ShellLaunch {
        program,
        args: Vec::new(),
        env: BTreeMap::new(),
        integration: Err(why),
    }
}

fn identify(shell: &str) -> Option<ShellKind> {
    let name = Path::new(shell)
        .file_name()?
        .to_string_lossy()
        .to_ascii_lowercase();
    match name.as_str() {
        #[cfg(not(windows))]
        "bash" => Some(ShellKind::Bash),
        _ => None,
    }
}

fn random_token() -> LaunchToken {
    let mut bytes = [0u8; 24];
    getrandom::getrandom(&mut bytes).expect("the OS supplies shell launch randomness");
    let text: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    LaunchToken::new(text).expect("hex is a valid launch token")
}

struct Files {
    bash: PathBuf,
    bash_rc: PathBuf,
}

#[cfg(windows)]
fn materialize(_data_dir: &Path) -> io::Result<Files> {
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "shell integration files require Windows ACL validation",
    ))
}

#[cfg(unix)]
fn materialize(data_dir: &Path) -> io::Result<Files> {
    validate_or_create_data_dir(data_dir)?;
    let data_dir = data_dir.canonicalize()?;
    validate_ancestor_chain(&data_dir)?;
    let run = checked_private_dir(&data_dir, "run")?;
    let integration = checked_private_dir(&run, "shell-integration")?;
    let dir = checked_private_dir(&integration, VERSION)?;
    let files = Files {
        bash: dir.join("bash.sh"),
        bash_rc: dir.join("bashrc"),
    };
    write_private(&files.bash, BASH_SCRIPT.as_bytes())?;
    write_private(&files.bash_rc, BASH_RC.as_bytes())?;
    Ok(files)
}

#[cfg(unix)]
fn validate_or_create_data_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;

    if path.exists() {
        validate_ancestor_chain(path)?;
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("data directory has no parent"))?;
    validate_ancestor_chain(parent)?;
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    builder.create(path)?;
    validate_dir(path)
}

#[cfg(unix)]
fn trusted_ancestor(is_dir: bool, uid: u32, mode: u32, euid: u32) -> bool {
    if !is_dir || (uid != 0 && uid != euid) {
        return false;
    }
    let writable = mode & 0o022 != 0;
    !writable || (uid == 0 && mode & 0o1000 != 0)
}

#[cfg(unix)]
fn validate_ancestor_chain(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    let euid = unsafe { libc::geteuid() };
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        let metadata = fs::symlink_metadata(&current)?;
        let uid = testable_ancestor_uid(&current, metadata.uid());
        if !trusted_ancestor(metadata.file_type().is_dir(), uid, metadata.mode(), euid) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("unsafe shell integration ancestor: {}", current.display()),
            ));
        }
    }
    Ok(())
}

#[cfg(all(unix, test))]
fn testable_ancestor_uid(path: &Path, uid: u32) -> u32 {
    // The hermetic test container may present `/` through an id-mapped owner. Inject the
    // conventional root owner for policy tests instead of mutating any real directory.
    if path == Path::new("/") {
        0
    } else {
        uid
    }
}

#[cfg(all(unix, not(test)))]
fn testable_ancestor_uid(_path: &Path, uid: u32) -> u32 {
    uid
}

#[cfg(unix)]
fn checked_private_dir(parent: &Path, name: &str) -> io::Result<PathBuf> {
    use std::os::unix::fs::MetadataExt as _;

    validate_ancestor_chain(parent)?;
    if !parent.exists() {
        use std::os::unix::fs::DirBuilderExt as _;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(parent)?;
    }
    validate_dir(parent)?;
    let path = parent.join(name);
    use std::os::unix::fs::DirBuilderExt as _;
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    match builder.create(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.file_type().is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe shell integration directory",
        ));
    }
    validate_ancestor_chain(&path)?;
    Ok(path)
}

#[cfg(unix)]
fn validate_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o022 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "unsafe shell integration ancestor: {} (dir={}, uid={}, expected_uid={}, mode={:o})",
                path.display(),
                metadata.file_type().is_dir(),
                metadata.uid(),
                unsafe { libc::geteuid() },
                metadata.mode()
            ),
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn open_existing_private(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let path_metadata = fs::symlink_metadata(path)?;
    if !path_metadata.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsupported shell integration file type",
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || !(1..=2).contains(&metadata.nlink())
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe shell integration file",
        ));
    }
    Ok(file)
}

#[cfg(unix)]
fn read_expected(mut file: File, expected: &[u8]) -> io::Result<bool> {
    if file.metadata()?.len() != expected.len() as u64 {
        return Ok(false);
    }
    let mut actual = Vec::with_capacity(expected.len() + 1);
    std::io::Read::by_ref(&mut file)
        .take(expected.len() as u64 + 1)
        .read_to_end(&mut actual)?;
    Ok(actual == expected)
}

#[cfg(unix)]
struct PublicationLock(PathBuf);

#[cfg(unix)]
impl Drop for PublicationLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[cfg(unix)]
fn publication_lock(path: &Path) -> io::Result<PublicationLock> {
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::time::{Duration, Instant};

    let lock = path.with_extension("lock");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock)
        {
            Ok(_) => return Ok(PublicationLock(lock)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "shell integration publication lock is busy",
                    ));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing integration file parent"))?;
    validate_ancestor_chain(parent)?;
    match open_existing_private(path) {
        Ok(file) => {
            if read_expected(file, bytes)? {
                return Ok(());
            }
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "an integration file has unexpected contents",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let _lock = publication_lock(path)?;
    validate_ancestor_chain(parent)?;
    match open_existing_private(path) {
        Ok(file) => {
            if read_expected(file, bytes)? {
                return Ok(());
            }
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "an integration file has unexpected contents",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let mut random = [0u8; 12];
    getrandom::getrandom(&mut random)
        .map_err(|error| io::Error::other(format!("cannot make a temporary name: {error}")))?;
    let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let temp = path.with_extension(format!("tmp-{}-{suffix}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    match fs::hard_link(&temp, path) {
        Ok(()) => {
            fs::remove_file(&temp)?;
        }
        Err(error) => {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
    }
    validate_ancestor_chain(parent)?;
    let directory = File::open(parent)?;
    directory.sync_all()?;
    let published = open_existing_private(path)?;
    let matches = read_expected(published, bytes)?;
    validate_ancestor_chain(parent)?;
    matches.then_some(()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "published integration file changed",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    struct ChildGuard(Box<dyn portable_pty::Child + Send + Sync>);

    #[cfg(unix)]
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(unix)]
    fn command_output_with_deadline(
        mut command: std::process::Command,
        timeout: std::time::Duration,
    ) -> io::Result<std::process::Output> {
        use std::os::unix::process::CommandExt as _;
        use std::process::Stdio;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) == 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            });
        }
        let mut child = command.spawn()?;
        let process_group = child.id() as i32;
        const CAPTURE_LIMIT: usize = 256 * 1024;
        fn drain_capped(mut reader: impl std::io::Read, limit: usize) -> io::Result<Vec<u8>> {
            let mut captured = Vec::new();
            let mut buffer = [0u8; 16 * 1024];
            loop {
                let read = reader.read(&mut buffer)?;
                if read == 0 {
                    return Ok(captured);
                }
                let keep = read.min(limit.saturating_sub(captured.len()));
                captured.extend_from_slice(&buffer[..keep]);
            }
        }

        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let (stdout_tx, stdout_rx) = mpsc::channel();
        let (stderr_tx, stderr_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = stdout_tx.send(drain_capped(stdout, CAPTURE_LIMIT));
        });
        std::thread::spawn(move || {
            let _ = stderr_tx.send(drain_capped(stderr, CAPTURE_LIMIT));
        });

        let deadline = Instant::now() + timeout;
        let mut status = None;
        let mut stdout = None;
        let mut stderr = None;
        loop {
            if status.is_none() {
                status = child.try_wait()?;
            }
            if stdout.is_none() {
                if let Ok(value) = stdout_rx.try_recv() {
                    stdout = Some(value?);
                }
            }
            if stderr.is_none() {
                if let Ok(value) = stderr_rx.try_recv() {
                    stderr = Some(value?);
                }
            }
            if let Some(status) = status {
                if stdout.is_some() && stderr.is_some() {
                    return Ok(std::process::Output {
                        status,
                        stdout: stdout.take().unwrap(),
                        stderr: stderr.take().unwrap(),
                    });
                }
            }
            if Instant::now() >= deadline {
                // The command owns this fresh process group, so descendants retaining either pipe
                // are bounded along with the immediate child.
                unsafe {
                    libc::kill(-process_group, libc::SIGKILL);
                }
                let _ = child.kill();
                let cleanup_deadline = Instant::now() + Duration::from_secs(1);
                while Instant::now() < cleanup_deadline {
                    let _ = child.try_wait();
                    if stdout.is_none() {
                        if let Ok(value) = stdout_rx.try_recv() {
                            stdout = value.ok();
                        }
                    }
                    if stderr.is_none() {
                        if let Ok(value) = stderr_rx.try_recv() {
                            stderr = value.ok();
                        }
                    }
                    if stdout.is_some() && stderr.is_some() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "subprocess deadline exceeded (stdout={} bytes, stderr={} bytes)",
                        stdout.as_ref().map_or(0, Vec::len),
                        stderr.as_ref().map_or(0, Vec::len)
                    ),
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn command_deadline_drains_output_and_bounds_owned_descendants() {
        let mut verbose = std::process::Command::new("bash");
        verbose
            .args(["--noprofile", "--norc", "-c", "yes x | head -c 200000"])
            .env_clear()
            .env("LC_ALL", "C")
            .env("LANG", "C");
        let output =
            command_output_with_deadline(verbose, std::time::Duration::from_secs(3)).unwrap();
        assert_eq!(output.stdout.len(), 200_000);

        let mut capped = std::process::Command::new("bash");
        capped
            .args(["--noprofile", "--norc", "-c", "yes y | head -c 1000000"])
            .env_clear()
            .env("LC_ALL", "C")
            .env("LANG", "C");
        let output =
            command_output_with_deadline(capped, std::time::Duration::from_secs(3)).unwrap();
        assert_eq!(output.stdout.len(), 256 * 1024);

        let mut retained_pipe = std::process::Command::new("bash");
        retained_pipe
            .args(["--noprofile", "--norc", "-c", "sleep 30 & exit 0"])
            .env_clear()
            .env("LC_ALL", "C")
            .env("LANG", "C");
        let since = std::time::Instant::now();
        let error =
            command_output_with_deadline(retained_pipe, std::time::Duration::from_millis(200))
                .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(since.elapsed() < std::time::Duration::from_secs(2));
    }

    #[cfg(unix)]
    fn bash_available() -> bool {
        let mut command = std::process::Command::new("bash");
        command
            .arg("--version")
            .env_clear()
            .env("LC_ALL", "C")
            .env("LANG", "C");
        command_output_with_deadline(command, std::time::Duration::from_secs(3)).is_ok()
    }

    #[cfg(unix)]
    #[test]
    fn binding_inventory_rejects_an_unparseable_binding_line() {
        if !bash_available() {
            return;
        }
        let start = BASH_SCRIPT.find("__robotou_decode_key() {").unwrap();
        let end = BASH_SCRIPT[start..]
            .find("# True when exactly one listed line")
            .map(|offset| start + offset)
            .unwrap();
        let functions = &BASH_SCRIPT[start..end];
        let script = format!(
            r#"{functions}
set -o emacs
dump=$(printf '\n__ROBOTOU_FUNCTIONS__\n'; bind -m emacs-standard -p 2>/dev/null; printf 'not a binding\n'; printf '\n__ROBOTOU_MACROS__\n'; bind -m emacs-standard -s 2>/dev/null; printf '\n__ROBOTOU_BIND_X__\n'; bind -m emacs-standard -X 2>/dev/null)
if __robotou_editing_policy_safe "$dump"; then exit 1; fi
"#
        );
        let status = std::process::Command::new("bash")
            .args(["--noprofile", "--norc", "-c", &script])
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[cfg(unix)]
    fn private_tempdir() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn explicit_supported_and_unsupported_shells() {
        let dir = private_tempdir();
        let bash = ShellLaunch::plan(ShellLaunchOptions {
            shell: "/bin/bash",
            data_dir: dir.path(),
            integration: true,
            load_bash_completion: true,
            history_exclude: &[],
        });
        assert!(bash.integration.is_ok());
        assert!(bash.args.iter().any(|a| a == "--rcfile"));
        let zsh = ShellLaunch::plan(ShellLaunchOptions {
            shell: "/bin/zsh",
            data_dir: dir.path(),
            integration: true,
            load_bash_completion: true,
            history_exclude: &[],
        });
        assert_eq!(zsh.integration, Err(UnsupportedShell::Shell));
        assert!(zsh.args.is_empty() && zsh.env.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn helper_paths_are_absolute_and_unrepresentable_paths_fall_back() {
        use std::os::unix::ffi::OsStringExt as _;
        use std::os::unix::fs::PermissionsExt as _;

        let cwd = std::env::current_dir().unwrap();
        let data = tempfile::Builder::new()
            .prefix("robotou-relative-")
            .tempdir_in(std::env::temp_dir())
            .unwrap();
        fs::set_permissions(data.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let mut relative = PathBuf::new();
        for _ in 1..cwd.components().count() {
            relative.push("..");
        }
        relative.push(data.path().strip_prefix("/").unwrap());
        materialize(&cwd.join(&relative).canonicalize().unwrap()).unwrap();
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join(".bashrc"), "printf RC_LOADED\\n\n").unwrap();
        let child_cwd = tempfile::tempdir().unwrap();
        let launch = ShellLaunch::plan(ShellLaunchOptions {
            shell: "bash",
            data_dir: &relative,
            integration: true,
            load_bash_completion: false,
            history_exclude: &[],
        });
        assert!(launch.integration.is_ok());
        assert!(
            launch
                .args
                .iter()
                .filter(|arg| arg.starts_with('/'))
                .count()
                >= 1
        );
        assert!(Path::new(launch.env.get("ROBOTOU_BASH_INTEGRATION").unwrap()).is_absolute());
        let mut command = std::process::Command::new(&launch.program);
        command
            .args(&launch.args)
            .args(["-c", ":"])
            .current_dir(child_cwd.path())
            .env_clear()
            .env("HOME", home.path())
            .env("INPUTRC", home.path().join("inputrc"))
            .env("HISTFILE", home.path().join("history"))
            .env("TERM", "xterm-256color")
            .env("LC_ALL", "C.UTF-8")
            .env("LANG", "C.UTF-8")
            .envs(&launch.env);
        fs::write(home.path().join("inputrc"), b"").unwrap();
        let output =
            command_output_with_deadline(command, std::time::Duration::from_secs(5)).unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("RC_LOADED"));

        let bad_name = std::ffi::OsString::from_vec(vec![b'b', b'a', b'd', 0xff]);
        let bad_data = data.path().join(bad_name);
        fs::create_dir(&bad_data).unwrap();
        fs::set_permissions(&bad_data, fs::Permissions::from_mode(0o700)).unwrap();
        let fallback = ShellLaunch::plan(ShellLaunchOptions {
            shell: "bash",
            data_dir: &bad_data,
            integration: true,
            load_bash_completion: false,
            history_exclude: &[],
        });
        assert_eq!(fallback.integration, Err(UnsupportedShell::Materialization));
        assert!(fallback.args.is_empty() && fallback.env.is_empty());
        let mut command = std::process::Command::new(&fallback.program);
        command
            .args(["-ic", ":"])
            .current_dir(child_cwd.path())
            .env_clear()
            .env("HOME", home.path())
            .env("INPUTRC", home.path().join("inputrc"))
            .env("HISTFILE", home.path().join("history"))
            .env("TERM", "xterm-256color")
            .env("LC_ALL", "C.UTF-8")
            .env("LANG", "C.UTF-8");
        let output =
            command_output_with_deadline(command, std::time::Duration::from_secs(5)).unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("RC_LOADED"));
    }

    #[cfg(unix)]
    #[test]
    fn materialization_does_not_modify_user_rc() {
        let dir = private_tempdir();
        let home = tempfile::tempdir().unwrap();
        let rc = home.path().join(".bashrc");
        let bytes = b"# bytes stay exactly\nPS1='x> '\n";
        fs::write(&rc, bytes).unwrap();
        let _ = ShellLaunch::plan(ShellLaunchOptions {
            shell: "bash",
            data_dir: dir.path(),
            integration: true,
            load_bash_completion: false,
            history_exclude: &[],
        });
        assert_eq!(fs::read(rc).unwrap(), bytes);
    }

    #[cfg(unix)]
    #[test]
    fn scripts_are_versioned_private_and_stable() {
        let dir = private_tempdir();
        let files = materialize(dir.path()).unwrap();
        assert_eq!(fs::read_to_string(&files.bash).unwrap(), BASH_SCRIPT);
        materialize(dir.path()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(files.bash).unwrap().permissions().mode() & 0o077,
                0
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn ancestor_ownership_policy_is_explicit_and_injectable() {
        let me = 1000;
        assert!(trusted_ancestor(true, 0, 0o040755, me));
        assert!(trusted_ancestor(true, me, 0o040700, me));
        assert!(trusted_ancestor(true, 0, 0o041777, me));
        assert!(!trusted_ancestor(true, 2000, 0o040755, me));
        assert!(!trusted_ancestor(true, 2000, 0o041777, me));
        assert!(!trusted_ancestor(true, me, 0o040770, me));
        assert!(!trusted_ancestor(true, 0, 0o040777, me));
        assert!(!trusted_ancestor(false, me, 0o100600, me));
    }

    #[cfg(unix)]
    #[test]
    fn materialization_refuses_unsafe_ancestors_and_existing_files() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::{symlink, PermissionsExt as _};

        let unsafe_root = tempfile::tempdir().unwrap();
        fs::set_permissions(unsafe_root.path(), fs::Permissions::from_mode(0o770)).unwrap();
        assert!(materialize(unsafe_root.path()).is_err());

        let unsafe_ancestor = tempfile::tempdir().unwrap();
        fs::set_permissions(unsafe_ancestor.path(), fs::Permissions::from_mode(0o777)).unwrap();
        let private_child = unsafe_ancestor.path().join("private");
        fs::create_dir(&private_child).unwrap();
        fs::set_permissions(&private_child, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(materialize(&private_child).is_err());

        let linked = private_tempdir();
        symlink("/tmp", linked.path().join("run")).unwrap();
        assert!(materialize(linked.path()).is_err());

        let linked_data_parent = private_tempdir();
        let linked_data_target = private_tempdir();
        let linked_data = linked_data_parent.path().join("data");
        symlink(linked_data_target.path(), &linked_data).unwrap();
        let plan = ShellLaunch::plan(ShellLaunchOptions {
            shell: "bash",
            data_dir: &linked_data,
            integration: true,
            load_bash_completion: false,
            history_exclude: &[],
        });
        assert_eq!(plan.integration, Err(UnsupportedShell::Materialization));

        let root = private_tempdir();
        let version = root.path().join("run/shell-integration").join(VERSION);
        fs::create_dir_all(&version).unwrap();
        fs::set_permissions(root.path().join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(
            root.path().join("run/shell-integration"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        fs::set_permissions(&version, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(version.join("bash.sh"), BASH_SCRIPT).unwrap();
        fs::set_permissions(version.join("bash.sh"), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(materialize(root.path()).is_err());

        let fifo_root = private_tempdir();
        let fifo_version = fifo_root.path().join("run/shell-integration").join(VERSION);
        fs::create_dir_all(&fifo_version).unwrap();
        for path in [
            fifo_root.path().join("run"),
            fifo_root.path().join("run/shell-integration"),
            fifo_version.clone(),
        ] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let fifo = fifo_version.join("bash.sh");
        let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        let since = std::time::Instant::now();
        assert!(materialize(fifo_root.path()).is_err());
        assert!(since.elapsed() < std::time::Duration::from_secs(1));

        let huge_root = private_tempdir();
        let huge_version = huge_root.path().join("run/shell-integration").join(VERSION);
        fs::create_dir_all(&huge_version).unwrap();
        for path in [
            huge_root.path().join("run"),
            huge_root.path().join("run/shell-integration"),
            huge_version.clone(),
        ] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(
            huge_version.join("bash.sh"),
            vec![b'x'; BASH_SCRIPT.len() + 1],
        )
        .unwrap();
        fs::set_permissions(
            huge_version.join("bash.sh"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        assert!(materialize(huge_root.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_materialization_reuses_one_private_identity() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        use std::sync::{Arc, Barrier};

        let root = Arc::new(private_tempdir());
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let barrier = Arc::new(Barrier::new(5));
        let mut threads = Vec::new();
        for _ in 0..4 {
            let root = Arc::clone(&root);
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                materialize(root.path())
            }));
        }
        barrier.wait();
        let files: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap().unwrap())
            .collect();
        let first = fs::metadata(&files[0].bash).unwrap().ino();
        assert!(files
            .iter()
            .all(|files| fs::metadata(&files.bash).unwrap().ino() == first));
    }

    #[cfg(unix)]
    #[test]
    fn materialization_accepts_only_its_coherent_publication_intermediates() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = private_tempdir();
        let first = materialize(root.path()).unwrap();
        let second_link = first.bash.with_extension("documented-intermediate");
        fs::hard_link(&first.bash, &second_link).unwrap();
        assert!(
            materialize(root.path()).is_ok(),
            "nlink-two publication is reusable"
        );
        fs::remove_file(second_link).unwrap();

        let waiting = private_tempdir();
        let version = waiting.path().join("run/shell-integration").join(VERSION);
        fs::create_dir_all(&version).unwrap();
        for path in [
            waiting.path().join("run"),
            waiting.path().join("run/shell-integration"),
            version.clone(),
        ] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let lock = version.join("bash.lock");
        fs::write(&lock, b"").unwrap();
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
        let root_path = waiting.path().to_path_buf();
        let thread = std::thread::spawn(move || materialize(&root_path));
        std::thread::sleep(std::time::Duration::from_millis(50));
        fs::remove_file(lock).unwrap();
        assert!(thread.join().unwrap().is_ok());
    }

    #[test]
    fn pwsh_and_windows_bash_remain_plain_shells() {
        let dir = tempfile::tempdir().unwrap();
        for shell in ["pwsh", "pwsh.exe", "bash.exe"] {
            let plan = ShellLaunch::plan(ShellLaunchOptions {
                shell,
                data_dir: dir.path(),
                integration: true,
                load_bash_completion: true,
                history_exclude: &[],
            });
            assert_eq!(plan.integration, Err(UnsupportedShell::Shell));
            assert!(plan.args.is_empty() && plan.env.is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn launch_debug_redacts_token_and_environment_values() {
        let dir = private_tempdir();
        let plan = ShellLaunch::plan(ShellLaunchOptions {
            shell: "bash",
            data_dir: dir.path(),
            integration: true,
            load_bash_completion: true,
            history_exclude: &[],
        });
        let token = plan.integration.as_ref().unwrap().token.expose();
        let debug = format!("{plan:?}");
        assert!(!debug.contains(token), "{debug}");
        let integration_path = plan.env.get("ROBOTOU_BASH_INTEGRATION").unwrap();
        assert!(!debug.contains(integration_path), "{debug}");
    }

    #[cfg(unix)]
    #[test]
    fn bash_does_not_overwrite_an_occupied_private_function_binding() {
        let data = private_tempdir();
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join(".bashrc"),
            "bind '\"\\e[779~\": accept-line'\n",
        )
        .unwrap();
        let launch = ShellLaunch::plan(ShellLaunchOptions {
            shell: "bash",
            data_dir: data.path(),
            integration: true,
            load_bash_completion: false,
            history_exclude: &[],
        });
        let inputrc = home.path().join("inputrc");
        fs::write(&inputrc, b"").unwrap();
        let mut command = std::process::Command::new(&launch.program);
        command
            .args(&launch.args)
            .args(["-c", "bind -m emacs-standard -q accept-line"])
            .env_clear()
            .env("HOME", home.path())
            .env("INPUTRC", &inputrc)
            .env("HISTFILE", home.path().join("history"))
            .env("TERM", "xterm-256color")
            .env("LC_ALL", "C.UTF-8")
            .env("LANG", "C.UTF-8")
            .envs(&launch.env);
        let output =
            command_output_with_deadline(command, std::time::Duration::from_secs(5)).unwrap();
        let bindings = String::from_utf8_lossy(&output.stdout);
        assert!(bindings.contains("\\e[779~"), "{bindings}");
    }

    #[cfg(unix)]
    #[test]
    fn bash_leaves_uncomposable_prompt_controls_untouched() {
        if !bash_available() {
            eprintln!("skipped: Bash is not installed");
            return;
        }
        for (name, rc, command_text, expected) in [
            (
                "exported",
                "export PS0='EXPORTED-PS0'\nexport PS1='EXPORTED-PS1> '\n",
                "printf '<%s>|<%s>|' \"$PS0\" \"$PS1\"; bash --noprofile --norc -ic 'printf \"nested=<%s>\" \"$PS1\"'",
                b"<EXPORTED-PS0>|<EXPORTED-PS1> >|nested=<EXPORTED-PS1> >".as_slice(),
            ),
            (
                "errexit",
                "set -e\nPS0='ERREXIT-PS0'\nPS1='ERREXIT-PS1> '\nPROMPT_COMMAND='printf original'\n",
                "printf '<%s>|<%s>|<%s>|' \"$PS0\" \"$PS1\" \"$PROMPT_COMMAND\"; declare -F __robotou_report || :",
                b"<ERREXIT-PS0>|<ERREXIT-PS1> >|<printf original>|".as_slice(),
            ),
        ] {
            let data = private_tempdir();
            let home = tempfile::tempdir().unwrap();
            fs::write(home.path().join(".bashrc"), rc).unwrap();
            let inputrc = home.path().join("inputrc");
            fs::write(&inputrc, b"").unwrap();
            let launch = ShellLaunch::plan(ShellLaunchOptions {
                shell: "bash",
                data_dir: data.path(),
                integration: true,
                load_bash_completion: false,
                history_exclude: &[],
            });
            let mut command = std::process::Command::new(&launch.program);
            command
                .args(&launch.args)
                .args(["-c", command_text])
                .env_clear()
                .env("HOME", home.path())
                .env("INPUTRC", &inputrc)
                .env("HISTFILE", home.path().join("history"))
                .env("TERM", "xterm-256color")
                .env("LC_ALL", "C.UTF-8")
                .env("LANG", "C.UTF-8")
                .envs(&launch.env);
            let output = command_output_with_deadline(command, std::time::Duration::from_secs(5))
                .unwrap();
            assert!(output.status.success(), "{name}: {output:?}");
            assert_eq!(output.stdout, expected, "{name}: {output:?}");
            assert!(
                !output.stdout.windows(b"__robotou".len()).any(|w| w == b"__robotou"),
                "{name}: {output:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn bash_late_errexit_restores_prompt_controls_exactly() {
        if !bash_available() {
            eprintln!("skipped: Bash is not installed");
            return;
        }
        let cases = [
            ("scalar", "PS0='S0'\nPS1='S1> '\nPROMPT_COMMAND='printf scalar'\n"),
            ("dense", "PS0=''\nPS1='D> '\nPROMPT_COMMAND=('printf one' '' 'printf three')\n"),
            ("sparse", "unset PS0 PS1\ndeclare -a PROMPT_COMMAND=([4]='printf four' [12]='printf twelve')\n"),
            ("unset", "unset PS0 PS1 PROMPT_COMMAND\n"),
        ];
        for (name, controls) in cases {
            let data = private_tempdir();
            let home = tempfile::tempdir().unwrap();
            fs::write(
                home.path().join(".bashrc"),
                format!(
                    "{controls}{{ declare -p PS0 2>/dev/null || printf 'unset PS0\\n'; declare -p PS1 2>/dev/null || printf 'unset PS1\\n'; declare -p PROMPT_COMMAND 2>/dev/null || printf 'unset PROMPT_COMMAND\\n'; }} > \"$HOME/before\"\n"
                ),
            )
            .unwrap();
            let inputrc = home.path().join("inputrc");
            fs::write(&inputrc, b"").unwrap();
            let launch = ShellLaunch::plan(ShellLaunchOptions {
                shell: "bash",
                data_dir: data.path(),
                integration: true,
                load_bash_completion: false,
                history_exclude: &[],
            });
            let mut command = std::process::Command::new(&launch.program);
            command
                .args(&launch.args)
                .args([
                    "-c",
                    "set -e; ${PROMPT_COMMAND[0]}; set +e; { declare -p PS0 2>/dev/null || printf 'unset PS0\\n'; declare -p PS1 2>/dev/null || printf 'unset PS1\\n'; declare -p PROMPT_COMMAND 2>/dev/null || printf 'unset PROMPT_COMMAND\\n'; } > \"$HOME/after\"; before=$(<\"$HOME/before\"); after=$(<\"$HOME/after\"); if [[ $before == \"$after\" ]]; then printf RESTORED; else printf 'BEFORE<%q>AFTER<%q>' \"$before\" \"$after\"; fi; READLINE_LINE=secret READLINE_POINT=6 __robotou_report; printf '|USABLE|'; bind -m emacs-standard -X; bind -m emacs-standard -s; bind -m emacs-standard -P",
                ])
                .env_clear()
                .env("HOME", home.path())
                .env("INPUTRC", &inputrc)
                .env("HISTFILE", home.path().join("history"))
                .env("TERM", "xterm-256color")
                .env("LC_ALL", "C.UTF-8")
                .env("LANG", "C.UTF-8")
                .envs(&launch.env);
            let output =
                command_output_with_deadline(command, std::time::Duration::from_secs(5)).unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{name}: {output:?}");
            assert!(stdout.contains("RESTORED|USABLE|"), "{name}: {stdout}");
            assert!(!stdout.contains("\\e[777~"), "{name}: {stdout}");
            assert!(!stdout.contains("\\e[778~"), "{name}: {stdout}");
            assert!(!stdout.contains("\\e[779~"), "{name}: {stdout}");
        }

        let data = private_tempdir();
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join(".bashrc"), "PS1='BIND> '\n").unwrap();
        let inputrc = home.path().join("inputrc");
        fs::write(&inputrc, b"").unwrap();
        let launch = ShellLaunch::plan(ShellLaunchOptions {
            shell: "bash",
            data_dir: data.path(),
            integration: true,
            load_bash_completion: false,
            history_exclude: &[],
        });
        let mut command = std::process::Command::new(&launch.program);
        command
            .args(&launch.args)
            .args([
                "-c",
                "bind -x '\"\\e[778~\":printf user-changed'; set -e; ${PROMPT_COMMAND[0]}; set +e; bind -m emacs-standard -X",
            ])
            .env_clear()
            .env("HOME", home.path())
            .env("INPUTRC", &inputrc)
            .env("TERM", "xterm-256color")
            .env("LC_ALL", "C.UTF-8")
            .env("LANG", "C.UTF-8")
            .envs(&launch.env);
        let output =
            command_output_with_deadline(command, std::time::Duration::from_secs(5)).unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("user-changed"), "{stdout}");

        let data = private_tempdir();
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join(".bashrc"), "PS1='BIND> '\n").unwrap();
        let inputrc = home.path().join("inputrc");
        fs::write(&inputrc, b"").unwrap();
        let launch = ShellLaunch::plan(ShellLaunchOptions {
            shell: "bash",
            data_dir: data.path(),
            integration: true,
            load_bash_completion: false,
            history_exclude: &[],
        });
        let mut command = std::process::Command::new(&launch.program);
        command
            .args(&launch.args)
            .args([
                "-c",
                "bind '\"\\e[780~\": redraw-current-line'; set -e; ${PROMPT_COMMAND[0]}; set +e; bind -m emacs-standard -P",
            ])
            .env_clear()
            .env("HOME", home.path())
            .env("INPUTRC", &inputrc)
            .env("TERM", "xterm-256color")
            .env("LC_ALL", "C.UTF-8")
            .env("LANG", "C.UTF-8")
            .envs(&launch.env);
        let output =
            command_output_with_deadline(command, std::time::Duration::from_secs(5)).unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(!stdout.contains("\\e[777~"), "{stdout}");
        assert!(stdout.contains("\\e[780~"), "{stdout}");
    }

    #[cfg(unix)]
    #[test]
    fn direct_bash_dynamic_prompt_controls_fail_closed_without_prompt_expansion() {
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};
        use robotou_core::shell_integration::{IntegrationEvent, OscDecoder, ShellPhase};
        use std::io::Read as _;
        use std::time::{Duration, Instant};

        if !bash_available() {
            eprintln!("skipped: Bash is not installed");
            return;
        }
        for (name, rc, prompt, ready) in [
            (
                "scalar-promptvars",
                "PS0='DIRECT-PS0'\nPS1='DIRECT $(printf visible)> '\nPROMPT_COMMAND='shopt -u promptvars'\n",
                "DIRECT $(printf visible)> ",
                true,
            ),
            (
                "array-framework",
                "PS0='FRAME-PS0'\nPS1='OLD> '\nPROMPT_COMMAND=('shopt -u promptvars' 'PS1=\"FRAME $(printf literal)> \"')\n",
                "FRAME literal> ",
                false,
            ),
        ] {
            let data = private_tempdir();
            let home = tempfile::tempdir().unwrap();
            fs::write(home.path().join(".bashrc"), rc).unwrap();
            let inputrc = home.path().join("inputrc");
            fs::write(&inputrc, b"").unwrap();
            let launch = ShellLaunch::plan(ShellLaunchOptions {
                shell: "bash",
                data_dir: data.path(),
                integration: true,
                load_bash_completion: false,
                history_exclude: &[],
            });
            let pair = native_pty_system()
                .openpty(PtySize {
                    rows: 10,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
            let mut command = CommandBuilder::new(&launch.program);
            command.env_clear();
            command.args(&launch.args);
            command.env("HOME", home.path());
            command.env("INPUTRC", &inputrc);
            command.env("HISTFILE", home.path().join("history"));
            command.env("TERM", "xterm-256color");
            command.env("LC_ALL", "C.UTF-8");
            command.env("LANG", "C.UTF-8");
            command.env("PATH", std::env::var("PATH").unwrap_or_default());
            for (key, value) in &launch.env {
                command.env(key, value);
            }
            let child = pair.slave.spawn_command(command).unwrap();
            let _child = ChildGuard(child);
            drop(pair.slave);
            let mut reader = pair.master.try_clone_reader().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let mut bytes = [0u8; 1024];
                while let Ok(read) = reader.read(&mut bytes) {
                    if read == 0 || tx.send(bytes[..read].to_vec()).is_err() {
                        break;
                    }
                }
            });
            let mut decoder = OscDecoder::default();
            let mut ordinary = Vec::new();
            let mut events = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline
                && !ordinary
                    .windows(prompt.len())
                    .any(|window| window == prompt.as_bytes())
            {
                if let Ok(bytes) = rx.recv_timeout(Duration::from_millis(50)) {
                    decoder.push(&bytes, &mut ordinary, &mut events);
                }
            }
            assert!(
                ordinary
                    .windows(prompt.len())
                    .any(|window| window == prompt.as_bytes()),
                "{name}: {}",
                String::from_utf8_lossy(&ordinary)
            );
            assert_eq!(
                events.iter().any(|event| matches!(event, IntegrationEvent::Ready { .. })),
                ready,
                "{name}: {events:?}"
            );
            if !ready {
                assert!(events.iter().any(|event| matches!(
                    event,
                    IntegrationEvent::Phase { phase: ShellPhase::Suspended, .. }
                )));
            }
            assert!(!String::from_utf8_lossy(&ordinary).contains("__robotou"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn bash_array_prompt_command_is_composed_once() {
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};
        use std::io::Read as _;
        use std::time::{Duration, Instant};

        if !bash_available() {
            eprintln!("skipped: Bash is not installed");
            return;
        }
        let data = private_tempdir();
        let home = tempfile::tempdir().unwrap();
        fs::write(home.path().join(".bashrc"), b"set -u\nstatus=global-status\ncommand=global-command\nnext=global-next\nPS1='${status}:${command}:${next}> '\nPROMPT_COMMAND=('printf \"first:%s\\n\" \"$?\" >> \"$HOME/array-statuses\"; printf a >> \"$HOME/array-hooks\"; printf \"%s|%s|%s\\n\" \"$status\" \"$command\" \"$next\" >> \"$HOME/array-globals\"; (exit 7)' 'printf \"second:%s\\n\" \"$?\" >> \"$HOME/array-statuses\"; status=array-status; command=array-command; next=array-next; printf b >> \"$HOME/array-hooks\"')\n").unwrap();
        let launch = ShellLaunch::plan(ShellLaunchOptions {
            shell: "bash",
            data_dir: data.path(),
            integration: true,
            load_bash_completion: false,
            history_exclude: &[],
        });
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 10,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let inputrc = home.path().join("inputrc");
        fs::write(&inputrc, b"").unwrap();
        let mut command = CommandBuilder::new(&launch.program);
        command.env_clear();
        command.args(&launch.args);
        command.env("HOME", home.path());
        command.env("INPUTRC", &inputrc);
        command.env("HISTFILE", home.path().join("history"));
        command.env("TERM", "xterm-256color");
        command.env("LC_ALL", "C.UTF-8");
        command.env("LANG", "C.UTF-8");
        command.env("PATH", std::env::var("PATH").unwrap_or_default());
        for (key, value) in &launch.env {
            command.env(key, value);
        }
        let child = pair.slave.spawn_command(command).unwrap();
        let _child = ChildGuard(child);
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let mut writer = pair.master.take_writer().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = [0u8; 1024];
            while let Ok(read) = reader.read(&mut bytes) {
                if read == 0 || tx.send(bytes[..read].to_vec()).is_err() {
                    break;
                }
            }
        });
        let since = Instant::now();
        let mut output = Vec::new();
        while since.elapsed() < Duration::from_secs(5)
            && (!fs::read(home.path().join("array-hooks")).is_ok_and(|bytes| bytes == b"ab")
                || !output
                    .windows(b"array-status:array-command:array-next> ".len())
                    .any(|window| window == b"array-status:array-command:array-next> "))
        {
            if let Ok(bytes) = rx.recv_timeout(Duration::from_millis(50)) {
                output.extend(bytes);
            }
        }
        assert_eq!(fs::read(home.path().join("array-hooks")).unwrap(), b"ab");
        assert_eq!(
            fs::read(home.path().join("array-globals")).unwrap(),
            b"global-status|global-command|global-next\n"
        );
        assert_eq!(
            fs::read(home.path().join("array-statuses")).unwrap(),
            b"first:0\nsecond:0\n"
        );
        assert!(
            output
                .windows(b"array-status:array-command:array-next> ".len())
                .any(|window| { window == b"array-status:array-command:array-next> " }),
            "PS1 did not consume the globals: {}",
            String::from_utf8_lossy(&output)
        );
        writer
            .write_all(b"bash --noprofile --norc -c 'exit 42'\r")
            .unwrap();
        writer.flush().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && !fs::read(home.path().join("array-statuses"))
                .is_ok_and(|bytes| bytes.ends_with(b"first:42\nsecond:42\n"))
        {
            let _ = rx.recv_timeout(Duration::from_millis(50));
        }
        assert!(fs::read(home.path().join("array-statuses"))
            .unwrap()
            .ends_with(b"first:42\nsecond:42\n"));
    }

    #[cfg(unix)]
    #[test]
    fn bash_startup_preserves_errexit_nounset_and_hook_status() {
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};
        use std::io::{Read as _, Write as _};
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        for (name, options) in [
            ("plain", ""),
            ("errexit", "set -e"),
            ("nounset", "set -u"),
            ("both", "set -e; set -u"),
            (
                "plain-errtrap",
                "trap 'printf \"ERR:%s\\n\" \"$?\" >> \"$HOME/errors\"' ERR",
            ),
            (
                "plain-errtrace",
                "set -E; trap 'printf \"ERR:%s\\n\" \"$?\" >> \"$HOME/errors\"' ERR",
            ),
            (
                "robotou-errtrap",
                "trap 'printf \"ERR:%s\\n\" \"$?\" >> \"$HOME/errors\"' ERR",
            ),
            (
                "robotou-errtrace",
                "set -E; trap 'printf \"ERR:%s\\n\" \"$?\" >> \"$HOME/errors\"' ERR",
            ),
        ] {
            let data = private_tempdir();
            let home = tempfile::tempdir().unwrap();
            fs::write(
                home.path().join(".bashrc"),
                format!(
                    "{options}\nstatus=global-status\ncommand=global-command\nnext=global-next\nPS1='${{status}}:${{command}}:${{next}}> '\nPROMPT_COMMAND='printf \"%s|%s|%s|%s\\n\" \"$?\" \"$status\" \"$command\" \"$next\" >> \"$HOME/statuses\"; status=hook-status; command=hook-command; next=hook-next; if [[ ${{enable_errexit-0}} == 1 ]]; then set -e; fi'\n"
                ),
            )
            .unwrap();
            let launch = ShellLaunch::plan(ShellLaunchOptions {
                shell: "bash",
                data_dir: data.path(),
                integration: !name.starts_with("plain-err"),
                load_bash_completion: false,
                history_exclude: &[],
            });
            let pair = native_pty_system()
                .openpty(PtySize {
                    rows: 10,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .unwrap();
            let inputrc = home.path().join("inputrc");
            fs::write(&inputrc, b"").unwrap();
            let mut command = CommandBuilder::new(&launch.program);
            command.env_clear();
            command.args(&launch.args);
            command.env("HOME", home.path());
            command.env("INPUTRC", &inputrc);
            command.env("HISTFILE", home.path().join("history"));
            command.env("TERM", "xterm-256color");
            command.env("LC_ALL", "C.UTF-8");
            command.env("LANG", "C.UTF-8");
            command.env("PATH", std::env::var("PATH").unwrap_or_default());
            for (key, value) in &launch.env {
                command.env(key, value);
            }
            let child = pair.slave.spawn_command(command).unwrap();
            let _child = ChildGuard(child);
            drop(pair.slave);
            let mut reader = pair.master.try_clone_reader().unwrap();
            let mut writer = pair.master.take_writer().unwrap();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let mut bytes = [0u8; 1024];
                while let Ok(read) = reader.read(&mut bytes) {
                    if read == 0 || tx.send(bytes[..read].to_vec()).is_err() {
                        break;
                    }
                }
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline
                && !fs::read(home.path().join("statuses"))
                    .is_ok_and(|bytes| bytes == b"0|global-status|global-command|global-next\n")
            {
                let _ = rx.recv_timeout(Duration::from_millis(50));
            }
            assert_eq!(
                fs::read(home.path().join("statuses")).unwrap(),
                b"0|global-status|global-command|global-next\n",
                "{name}"
            );
            writer.write_all(b"! true\r").unwrap();
            writer.flush().unwrap();
            while Instant::now() < deadline
                && !fs::read(home.path().join("statuses"))
                    .is_ok_and(|bytes| bytes.ends_with(b"1|hook-status|hook-command|hook-next\n"))
            {
                let _ = rx.recv_timeout(Duration::from_millis(50));
            }
            assert!(
                fs::read(home.path().join("statuses"))
                    .unwrap()
                    .ends_with(b"1|hook-status|hook-command|hook-next\n"),
                "hook did not receive the original failure status for {name}"
            );
            for code in if options.contains("set -e") {
                Vec::new()
            } else {
                vec![2, 42, 127]
            } {
                writer
                    .write_all(format!("bash --noprofile --norc -c 'exit {code}'\r").as_bytes())
                    .unwrap();
                writer.flush().unwrap();
                let suffix = format!("{code}|hook-status|hook-command|hook-next\n");
                let status_deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < status_deadline
                    && !fs::read(home.path().join("statuses"))
                        .is_ok_and(|bytes| bytes.ends_with(suffix.as_bytes()))
                {
                    let _ = rx.recv_timeout(Duration::from_millis(50));
                }
                assert!(
                    fs::read(home.path().join("statuses"))
                        .unwrap()
                        .ends_with(suffix.as_bytes()),
                    "hook status changed for {name}: {code}"
                );
            }
            if name.contains("errtrap") || name.contains("errtrace") {
                let before = fs::read(home.path().join("errors")).unwrap_or_default();
                let mut expected = before.clone();
                expected.extend_from_slice(b"ERR:1\n");
                writer.write_all(b"false\r").unwrap();
                writer.flush().unwrap();
                let trap_deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < trap_deadline
                    && !fs::read(home.path().join("errors")).is_ok_and(|bytes| bytes == expected)
                {
                    let _ = rx.recv_timeout(Duration::from_millis(50));
                }
                assert_eq!(
                    fs::read(home.path().join("errors")).unwrap(),
                    expected,
                    "prompt handling changed the ordinary ERR count for {name}"
                );
                writer.write_all(b"enable_errexit=1; ! true\r").unwrap();
                writer.flush().unwrap();
                std::thread::sleep(Duration::from_millis(50));
                assert_eq!(
                    fs::read(home.path().join("errors")).unwrap(),
                    expected,
                    "late degradation introduced an ERR trap for {name}"
                );
            }
            writer.write_all(b": > \"$HOME/still-usable\"\r").unwrap();
            writer.flush().unwrap();
            let usable_deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < usable_deadline && !home.path().join("still-usable").exists() {
                let _ = rx.recv_timeout(Duration::from_millis(50));
            }
            assert!(home.path().join("still-usable").exists(), "{name}");
        }
    }

    #[test]
    fn ordered_ingestion_keeps_coalesced_and_split_reader_milestones() {
        use robotou_core::shell_integration::{
            frame, IntegrationEvent, LaunchToken, OscDecoder, OscPart, ShellPhase,
        };

        let event = IntegrationEvent::Phase {
            token: LaunchToken::new("ordered123".into()).unwrap(),
            phase: ShellPhase::Executing,
            prompt_epoch: 3,
        };
        let marker = b"\x1b]9;robotou-read-ready\x07";
        let bytes = [frame(&event), marker.to_vec()].concat();
        for split in 0..=bytes.len() {
            let mut decoder = OscDecoder::default();
            let mut seen_event = false;
            let mut output = Vec::new();
            for chunk in [&bytes[..split], &bytes[split..]] {
                let mut parts = Vec::new();
                decoder.push_parts(chunk, &mut parts);
                for part in parts {
                    match part {
                        OscPart::Event(actual) => {
                            assert_eq!(actual, event);
                            seen_event = true;
                        }
                        OscPart::Bytes(part)
                        | OscPart::PromptEnd(part)
                        | OscPart::CommandStart(part) => output.extend(part),
                    }
                }
            }
            assert!(seen_event, "split {split}");
            assert!(output.windows(marker.len()).any(|window| window == marker));
        }
    }

    /// The pass-2 feasibility gate: this uses a real Bash/Readline PTY, never input echo.
    #[cfg(unix)]
    #[test]
    fn bash_pty_feasibility_gate() {
        use std::cell::RefCell;
        use std::io::Read as _;
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        use portable_pty::{native_pty_system, CommandBuilder, PtySize};
        use robotou_core::shell_integration::{
            IntegrationEvent, KeymapClass, OscDecoder, OscPart, Privacy,
        };

        if !bash_available() {
            eprintln!("skipped: Bash is not installed");
            return;
        }
        let data = private_tempdir();
        let home = tempfile::tempdir().unwrap();
        let rc = home.path().join(".bashrc");
        let rc_bytes = b"PS1='GATE> '\nPROMPT_COMMAND='printf x >> \"$HOME/scalar-hooks\"'\n_gate_complete(){ COMPREPLY=(alpha); }\ncomplete -F _gate_complete gatecmd\n";
        fs::write(&rc, rc_bytes).unwrap();
        let launch = ShellLaunch::plan(ShellLaunchOptions {
            shell: "bash",
            data_dir: data.path(),
            integration: true,
            load_bash_completion: false,
            history_exclude: &[],
        });
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let inputrc = home.path().join("inputrc");
        fs::write(&inputrc, b"").unwrap();
        let mut command = CommandBuilder::new(&launch.program);
        command.env_clear();
        command.args(&launch.args);
        command.env("HOME", home.path());
        command.env("INPUTRC", &inputrc);
        command.env("HISTFILE", home.path().join("history"));
        command.env("TERM", "xterm-256color");
        command.env("LC_ALL", "C.UTF-8");
        command.env("LANG", "C.UTF-8");
        command.env("PATH", std::env::var("PATH").unwrap_or_default());
        for (key, value) in &launch.env {
            command.env(key, value);
        }
        let child = pair.slave.spawn_command(command).unwrap();
        let _child = ChildGuard(child);
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().unwrap();
        let mut writer = pair.master.take_writer().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut bytes = [0u8; 4096];
            while let Ok(n) = reader.read(&mut bytes) {
                if n == 0 || tx.send(bytes[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let mut decoder = OscDecoder::default();
        let mut events = Vec::new();
        let mut screen = vt100::Parser::new(
            std::num::NonZeroU16::new(24).unwrap(),
            std::num::NonZeroU16::new(100).unwrap(),
            0,
        );
        let report_boundaries = RefCell::new(Vec::new());
        let prompt_boundary = RefCell::new(None);
        let ordered_output = RefCell::new(Vec::new());
        let drain_until = |predicate: &dyn Fn(&[IntegrationEvent]) -> bool,
                           decoder: &mut OscDecoder,
                           events: &mut Vec<IntegrationEvent>,
                           screen: &mut vt100::Parser|
         -> bool {
            let since = Instant::now();
            while since.elapsed() < Duration::from_secs(5) {
                if predicate(events) {
                    return true;
                }
                if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(50)) {
                    let mut parts = Vec::new();
                    decoder.push_parts(&chunk, &mut parts);
                    for part in parts {
                        match part {
                            OscPart::Bytes(bytes) | OscPart::CommandStart(bytes) => {
                                ordered_output.borrow_mut().extend_from_slice(&bytes);
                                screen.process(&bytes);
                            }
                            OscPart::PromptEnd(bytes) => {
                                *prompt_boundary.borrow_mut() =
                                    Some(screen.screen().cursor_position());
                                ordered_output.borrow_mut().extend_from_slice(&bytes);
                                screen.process(&bytes);
                            }
                            OscPart::Event(event) => {
                                if let IntegrationEvent::Report(report) = &event {
                                    report_boundaries
                                        .borrow_mut()
                                        .push((report.sequence, screen.screen().cursor_position()));
                                }
                                events.push(event);
                            }
                        }
                    }
                }
            }
            predicate(events)
        };
        let drain_to_cursor = |expected: (u16, u16),
                               decoder: &mut OscDecoder,
                               events: &mut Vec<IntegrationEvent>,
                               screen: &mut vt100::Parser|
         -> bool {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && screen.screen().cursor_position() != expected {
                if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(50)) {
                    let mut parts = Vec::new();
                    decoder.push_parts(&chunk, &mut parts);
                    for part in parts {
                        match part {
                            OscPart::Bytes(bytes) | OscPart::CommandStart(bytes) => {
                                ordered_output.borrow_mut().extend_from_slice(&bytes);
                                screen.process(&bytes);
                            }
                            OscPart::PromptEnd(bytes) => {
                                *prompt_boundary.borrow_mut() =
                                    Some(screen.screen().cursor_position());
                                ordered_output.borrow_mut().extend_from_slice(&bytes);
                                screen.process(&bytes);
                            }
                            OscPart::Event(event) => {
                                if let IntegrationEvent::Report(report) = &event {
                                    report_boundaries
                                        .borrow_mut()
                                        .push((report.sequence, screen.screen().cursor_position()));
                                }
                                events.push(event);
                            }
                        }
                    }
                }
            }
            screen.screen().cursor_position() == expected
        };
        assert!(
            drain_until(
                &|e| e.iter().any(|x| matches!(
                    x,
                    IntegrationEvent::Ready {
                        keymap: KeymapClass::Emacs,
                        ..
                    }
                )),
                &mut decoder,
                &mut events,
                &mut screen
            ),
            "no safe initial prompt: {events:?}; screen={}",
            screen.screen().contents()
        );
        assert_eq!(
            fs::read(&rc).unwrap(),
            rc_bytes,
            "the user's rc was modified"
        );

        // Readline is the line authority. There is no ordered redisplay-complete event: a
        // consumer checks geometry at render time from the literal B-marker cell and the display
        // width of the reported prefix, and otherwise keeps an overlay hidden.
        events.clear();
        writer.write_all(b"echo he\x1b[779~").unwrap();
        writer.flush().unwrap();
        assert!(
            drain_until(
                &|e| {
                    e.iter().any(|x| matches!(x, IntegrationEvent::Report(r) if r.line == "echo he" && r.cursor == 7))
                },
                &mut decoder,
                &mut events,
                &mut screen
            ),
            "no post-edit report: {events:?}"
        );
        let (report_sequence, report_cursor) = events
            .iter()
            .find_map(|e| {
                if let IntegrationEvent::Report(r) = e {
                    Some((r.sequence, r.cursor))
                } else {
                    None
                }
            })
            .unwrap();
        let boundary = prompt_boundary.borrow().expect("prompt B marker");
        let prefix = &"echo he"[..report_cursor];
        let linear = usize::from(boundary.1) + robotou_core::cells::width(prefix);
        let expected = (
            boundary.0 + u16::try_from(linear / 100).unwrap(),
            u16::try_from(linear % 100).unwrap(),
        );
        assert!(
            report_boundaries
                .borrow()
                .iter()
                .any(|(sequence, cursor)| *sequence == report_sequence && *cursor == (0, 0)),
            "the exact report boundary was not recorded: {:?}",
            report_boundaries.borrow()
        );
        assert!(drain_to_cursor(
            expected,
            &mut decoder,
            &mut events,
            &mut screen
        ));
        assert_eq!(screen.screen().cursor_position(), expected);

        // Bash exports UTF-8 byte cursors, including accented, CJK and supplementary text.
        events.clear();
        writer
            .write_all("\u{15}é中😀x\u{1b}[D\u{1b}[D\u{1b}[779~".as_bytes())
            .unwrap();
        writer.flush().unwrap();
        assert!(
            drain_until(
                &|events| events.iter().any(|event| matches!(
                    event,
                    IntegrationEvent::Report(report)
                        if report.line == "é中😀x" && report.cursor == "é中".len()
                )),
                &mut decoder,
                &mut events,
                &mut screen,
            ),
            "no Unicode mid-line report: {events:?}"
        );
        let (unicode_sequence, unicode_prefix) = events
            .iter()
            .find_map(|event| match event {
                IntegrationEvent::Report(report) if report.line == "é中😀x" => {
                    Some((report.sequence, report.line[..report.cursor].to_string()))
                }
                _ => None,
            })
            .unwrap();
        assert!(report_boundaries
            .borrow()
            .iter()
            .any(|(sequence, cursor)| *sequence == unicode_sequence && *cursor == (0, 0)));
        let boundary = prompt_boundary.borrow().expect("prompt B marker");
        let linear = usize::from(boundary.1) + robotou_core::cells::width(&unicode_prefix);
        assert!(drain_to_cursor(
            (
                boundary.0 + u16::try_from(linear / 100).unwrap(),
                u16::try_from(linear % 100).unwrap(),
            ),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        events.clear();
        let wrapped_line = "x".repeat(110);
        writer.write_all(b"\x01\x0b").unwrap();
        writer.write_all(wrapped_line.as_bytes()).unwrap();
        writer.write_all(b"\x1b[779~").unwrap();
        writer.flush().unwrap();
        assert!(
            drain_until(
                &|events| events.iter().any(|event| matches!(
                    event,
                    IntegrationEvent::Report(report) if report.line == wrapped_line
                )),
                &mut decoder,
                &mut events,
                &mut screen,
            ),
            "no wrapped report: {events:?}; screen={}",
            screen.screen().contents()
        );
        let wrapped_prefix = events
            .iter()
            .find_map(|event| match event {
                IntegrationEvent::Report(report) if report.line == wrapped_line => {
                    Some(report.line[..report.cursor].to_string())
                }
                _ => None,
            })
            .unwrap();
        let boundary = prompt_boundary.borrow().expect("prompt B marker");
        let linear = usize::from(boundary.1) + robotou_core::cells::width(&wrapped_prefix);
        assert!(drain_to_cursor(
            (
                boundary.0 + u16::try_from(linear / 100).unwrap(),
                u16::try_from(linear % 100).unwrap(),
            ),
            &mut decoder,
            &mut events,
            &mut screen
        ));

        events.clear();
        writer.write_all(b"\x15echo token-value\x1b[779~").unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|events| events.iter().any(|event| matches!(
                event,
                IntegrationEvent::Report(report)
                    if report.privacy == Privacy::Eligible
                        && report.line == "echo token-value"
            )),
            &mut decoder,
            &mut events,
            &mut screen,
        ));
        // The adapter applies transport bounds only; Rust's one authoritative privacy filter
        // rejects this line before it can become a candidate, ring entry or disk entry.

        // Tab remains Readline's native programmable completion and emits no private report.
        events.clear();
        let before = events
            .iter()
            .filter(|e| matches!(e, IntegrationEvent::Report(_)))
            .count();
        writer.write_all(b"\x15gatecmd al\t\x1b[779~").unwrap();
        writer.flush().unwrap();
        assert!(
            drain_until(
                &|e| {
                    e.iter().any(|x| matches!(x, IntegrationEvent::Report(r) if r.line.starts_with("gatecmd alpha")))
                },
                &mut decoder,
                &mut events,
                &mut screen
            ),
            "native Tab did not complete: {events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, IntegrationEvent::Report(_)))
                .count(),
            before + 1,
            "Tab itself emitted a report"
        );
        let tab_report = events
            .iter()
            .find_map(|event| match event {
                IntegrationEvent::Report(report) if report.line.starts_with("gatecmd alpha") => {
                    Some((report.sequence, report.line[..report.cursor].to_string()))
                }
                _ => None,
            })
            .unwrap();
        assert!(report_boundaries
            .borrow()
            .iter()
            .any(|(sequence, cursor)| *sequence == tab_report.0 && *cursor == (0, 0)));
        let boundary = prompt_boundary.borrow().expect("prompt B marker");
        let linear = usize::from(boundary.1) + robotou_core::cells::width(&tab_report.1);
        assert!(drain_to_cursor(
            (
                boundary.0 + u16::try_from(linear / 100).unwrap(),
                u16::try_from(linear % 100).unwrap(),
            ),
            &mut decoder,
            &mut events,
            &mut screen
        ));

        // Enter and a password-like read transition receive no automatic report probes.
        events.clear();
        writer.write_all(b"\x15printf ENTER_OK\r").unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e
                .iter()
                .any(|x| matches!(x, IntegrationEvent::Ready { .. })),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, IntegrationEvent::Report(_))),
            "report after Enter: {events:?}"
        );
        events.clear();
        let read_ready = b"\x1b]9;robotou-read-ready\x07";
        writer
            .write_all(
                b"printf '\\e]9;robotou-read-ready\\a'; read -s secret; printf '<%s>\\n' \"$secret\"\r",
            )
            .unwrap();
        writer.flush().unwrap();
        let command_start = b"\x1b]133;C\x07";
        assert!(drain_until(
            &|_| ordered_output
                .borrow()
                .windows(command_start.len())
                .any(|window| window == command_start),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        assert!(drain_until(
            &|_| ordered_output
                .borrow()
                .windows(read_ready.len())
                .any(|window| window == read_ready),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        writer.write_all(b"password-value\r").unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e
                .iter()
                .any(|x| matches!(x, IntegrationEvent::Ready { .. })),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        let consumed_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < consumed_deadline
            && !screen.screen().contents().contains("<password-value>")
        {
            if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(50)) {
                let mut ordinary = Vec::new();
                decoder.push(&chunk, &mut ordinary, &mut events);
                screen.process(&ordinary);
            }
        }
        assert!(
            screen.screen().contents().contains("<password-value>"),
            "read -s did not consume exactly the supplied input"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, IntegrationEvent::Report(_))),
            "password/read transition reported a line: {events:?}"
        );

        // Bash, not the client, confirms whether native history policy added the reported line.
        // Timestamps are disabled only inside the prompt capture; trailing spaces and UTF-8 stay
        // part of the exact native entry comparison.
        events.clear();
        writer.write_all(b"HISTTIMEFORMAT='[%s] '\r").unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e
                .iter()
                .any(|event| matches!(event, IntegrationEvent::Ready { .. })),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        events.clear();
        writer
            .write_all("\u{15}echo hé  \u{1b}[779~".as_bytes())
            .unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|event| matches!(
                event,
                IntegrationEvent::Report(report) if report.line == "echo hé  "
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        let (history_epoch, history_sequence) = events
            .iter()
            .find_map(|event| match event {
                IntegrationEvent::Report(report) if report.line == "echo hé  " => {
                    Some((report.prompt_epoch, report.sequence))
                }
                _ => None,
            })
            .unwrap();
        events.clear();
        writer.write_all(b"\r").unwrap();
        writer.flush().unwrap();
        assert!(
            drain_until(
                &|e| e.iter().any(|event| matches!(
                    event,
                    IntegrationEvent::History { ack, .. }
                        if ack.prompt_epoch == history_epoch
                            && ack.report_sequence == history_sequence
                            && ack.added
                )),
                &mut decoder,
                &mut events,
                &mut screen
            ),
            "history acknowledgement missing: {events:?}"
        );

        events.clear();
        writer.write_all(b"HISTIGNORE='echo ignored'\r").unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e
                .iter()
                .any(|event| matches!(event, IntegrationEvent::Ready { .. })),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        events.clear();
        writer.write_all(b"echo ignored\x1b[779~").unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|event| matches!(
                event,
                IntegrationEvent::Report(report) if report.line == "echo ignored"
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        let (ignored_epoch, ignored_sequence) = events
            .iter()
            .find_map(|event| match event {
                IntegrationEvent::Report(report) if report.line == "echo ignored" => {
                    Some((report.prompt_epoch, report.sequence))
                }
                _ => None,
            })
            .unwrap();
        events.clear();
        writer.write_all(b"\r").unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|event| matches!(
                event,
                IntegrationEvent::History { ack, .. }
                    if ack.prompt_epoch == ignored_epoch
                        && ack.report_sequence == ignored_sequence
                        && !ack.added
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));

        events.clear();
        writer.write_all(b"HISTCONTROL=ignorespace\r").unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e
                .iter()
                .any(|event| matches!(event, IntegrationEvent::Ready { .. })),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        events.clear();
        writer.write_all(b" echo spaced\x1b[779~").unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|event| matches!(
                event,
                IntegrationEvent::Report(report) if report.line == " echo spaced"
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        let (space_epoch, space_sequence) = events
            .iter()
            .find_map(|event| match event {
                IntegrationEvent::Report(report) if report.line == " echo spaced" => {
                    Some((report.prompt_epoch, report.sequence))
                }
                _ => None,
            })
            .unwrap();
        events.clear();
        writer.write_all(b"\r").unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|event| matches!(
                event,
                IntegrationEvent::History { ack, .. }
                    if ack.prompt_epoch == space_epoch
                        && ack.report_sequence == space_sequence
                        && !ack.added
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));

        let mut history_case = |setup: Option<&[u8]>, line: &str, added: bool| {
            if let Some(setup) = setup {
                events.clear();
                writer.write_all(setup).unwrap();
                writer.flush().unwrap();
                assert!(drain_until(
                    &|e| e
                        .iter()
                        .any(|event| matches!(event, IntegrationEvent::Ready { .. })),
                    &mut decoder,
                    &mut events,
                    &mut screen
                ));
            }
            events.clear();
            writer.write_all(b"\x15").unwrap();
            writer.write_all(line.as_bytes()).unwrap();
            writer.write_all(b"\x1b[779~").unwrap();
            writer.flush().unwrap();
            assert!(drain_until(
                &|e| e.iter().any(|event| matches!(
                    event,
                    IntegrationEvent::Report(report) if report.line == line
                )),
                &mut decoder,
                &mut events,
                &mut screen
            ));
            let (epoch, sequence) = events
                .iter()
                .find_map(|event| match event {
                    IntegrationEvent::Report(report) if report.line == line => {
                        Some((report.prompt_epoch, report.sequence))
                    }
                    _ => None,
                })
                .unwrap();
            events.clear();
            writer.write_all(b"\r").unwrap();
            writer.flush().unwrap();
            assert!(
                drain_until(
                    &|e| e.iter().any(|event| matches!(
                        event,
                        IntegrationEvent::History { ack, .. }
                            if ack.prompt_epoch == epoch
                                && ack.report_sequence == sequence
                                && ack.added == added
                    )),
                    &mut decoder,
                    &mut events,
                    &mut screen
                ),
                "history case {line:?}: {events:?}"
            );
        };
        // D10: history -s mutates the watermark and is not acknowledged.
        history_case(
            Some(b"HISTCONTROL=; HISTIGNORE=\r"),
            "history -s injected",
            false,
        );
        // D10: ignoredups acknowledges the first command but not its repeat.
        history_case(Some(b"HISTCONTROL=ignoredups\r"), "echo repeat", true);
        history_case(None, "echo repeat", false);
        // D10: history expansion changes the accepted text, so !! is not acknowledged.
        history_case(Some(b"HISTCONTROL=\r"), "!!", false);
        // D10: deleting or clearing history invalidates the exact newest-entry check.
        history_case(None, "history -d 1", false);
        history_case(None, "history -c", false);
        drop(history_case);

        // Vi and custom/conflicting maps classify enhancement-off rather than replacing keys.
        events.clear();
        writer.write_all(b"set -o vi\r").unwrap();
        writer.flush().unwrap();
        assert!(
            drain_until(
                &|e| e.iter().any(|x| matches!(
                    x,
                    IntegrationEvent::Ready {
                        keymap: KeymapClass::Vi,
                        ..
                    }
                )),
                &mut decoder,
                &mut events,
                &mut screen
            ),
            "vi was not classified unsafe: {events:?}"
        );
        events.clear();
        writer
            .write_all(b"set -o emacs; bind '\"q\": accept-line'\r")
            .unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|x| matches!(
                x,
                IntegrationEvent::Ready {
                    keymap: KeymapClass::Custom,
                    ..
                }
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        events.clear();
        writer
            .write_all(b"bind $'\"\\x71\": self-insert'\r")
            .unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|x| matches!(
                x,
                IntegrationEvent::Ready {
                    keymap: KeymapClass::Emacs,
                    ..
                }
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        events.clear();
        writer.write_all(b"bind -x $'\"\\x71\": :'\r").unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|x| matches!(
                x,
                IntegrationEvent::Ready {
                    keymap: KeymapClass::Custom,
                    ..
                }
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        events.clear();
        writer
            .write_all(b"bind -r $'\"\\x71\"'; bind $'\"\\x71\": self-insert'\r")
            .unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|x| matches!(
                x,
                IntegrationEvent::Ready {
                    keymap: KeymapClass::Emacs,
                    ..
                }
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        events.clear();
        writer
            .write_all(b"bind '\"\\e[3~\": delete-char-or-list'\r")
            .unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|x| matches!(
                x,
                IntegrationEvent::Ready {
                    keymap: KeymapClass::Custom,
                    ..
                }
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        events.clear();
        writer
            .write_all(b"bind '\"\\e[3~\": delete-char'\r")
            .unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|x| matches!(
                x,
                IntegrationEvent::Ready {
                    keymap: KeymapClass::Emacs,
                    ..
                }
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        events.clear();
        writer
            .write_all(b"bind '\"\\e[3~\":\"echo submitted\\C-m\"'\r")
            .unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|x| matches!(
                x,
                IntegrationEvent::Ready {
                    keymap: KeymapClass::Custom,
                    ..
                }
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        events.clear();
        writer
            .write_all(b"bind -r '\\e[3~'; bind '\"\\e[3~\": delete-char'\r")
            .unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|x| matches!(
                x,
                IntegrationEvent::Ready {
                    keymap: KeymapClass::Emacs,
                    ..
                }
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        events.clear();
        writer
            .write_all(b"set -o emacs; bind '\"\\e[C\": accept-line'\r")
            .unwrap();
        writer.flush().unwrap();
        assert!(
            drain_until(
                &|e| e.iter().any(|x| matches!(
                    x,
                    IntegrationEvent::Ready {
                        keymap: KeymapClass::Custom,
                        ..
                    }
                )),
                &mut decoder,
                &mut events,
                &mut screen
            ),
            "ordinary function rebinding was not classified unsafe: {events:?}"
        );
        events.clear();
        writer
            .write_all(
                b"bind '\"\\e[C\": forward-char'; bind -x '\"\\e[778~\":__robotou_report; :'\r",
            )
            .unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|x| matches!(
                x,
                IntegrationEvent::Ready {
                    keymap: KeymapClass::Custom,
                    ..
                }
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        events.clear();
        writer
            .write_all(b"bind -x '\"\\e[778~\":__robotou_report'\r")
            .unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|x| matches!(
                x,
                IntegrationEvent::Ready {
                    keymap: KeymapClass::Emacs,
                    ..
                }
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        events.clear();
        writer.write_all(b"bind -x '\"\\e[778~\": :'\r").unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|x| matches!(
                x,
                IntegrationEvent::Ready {
                    keymap: KeymapClass::Custom,
                    ..
                }
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        events.clear();
        writer
            .write_all(b"bind -x '\"\\e[778~\":__robotou_report'; bind '\"\\C-]\":\"harmless\"'\r")
            .unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|x| matches!(
                x,
                IntegrationEvent::Ready {
                    keymap: KeymapClass::Custom,
                    ..
                }
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        events.clear();
        writer
            .write_all(b"bind -r '\\C-]'; bind '\"\\C-]\": abort'\r")
            .unwrap();
        writer.flush().unwrap();
        assert!(
            drain_until(
                &|e| e.iter().any(|x| matches!(
                    x,
                    IntegrationEvent::Ready {
                        keymap: KeymapClass::Emacs,
                        ..
                    }
                )),
                &mut decoder,
                &mut events,
                &mut screen
            ),
            "foreign macro restore did not attest: {events:?} {}",
            screen.screen().contents()
        );
        events.clear();
        writer
            .write_all(b"bind '\"\\C-g\": edit-and-execute-command'\r")
            .unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|x| matches!(
                x,
                IntegrationEvent::Ready {
                    keymap: KeymapClass::Custom,
                    ..
                }
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        events.clear();
        writer.write_all(b"bind -r '\\C-g'\r").unwrap();
        writer.flush().unwrap();
        assert!(drain_until(
            &|e| e.iter().any(|x| matches!(
                x,
                IntegrationEvent::Ready {
                    keymap: KeymapClass::Emacs,
                    ..
                }
            )),
            &mut decoder,
            &mut events,
            &mut screen
        ));
        events.clear();
        for command in [
            b"bind '\"\\C-g\": accept-line'\r".as_slice(),
            b"bind '\"\\C-@\": accept-line'\r".as_slice(),
            b"bind '\"\\C-@\":\"nul macro\"'\r".as_slice(),
            b"bind -x '\"\\C-@\": :'\r".as_slice(),
        ] {
            writer.write_all(command).unwrap();
            writer.flush().unwrap();
            assert!(drain_until(
                &|e| e.iter().any(|x| matches!(
                    x,
                    IntegrationEvent::Ready {
                        keymap: KeymapClass::Custom,
                        ..
                    }
                )),
                &mut decoder,
                &mut events,
                &mut screen
            ));
            events.clear();
            writer
                .write_all(
                    b"bind -r '\\C-@'; bind '\"\\C-@\": set-mark'; bind '\"\\C-g\": abort'\r",
                )
                .unwrap();
            writer.flush().unwrap();
            assert!(drain_until(
                &|e| e.iter().any(|x| matches!(
                    x,
                    IntegrationEvent::Ready {
                        keymap: KeymapClass::Emacs,
                        ..
                    }
                )),
                &mut decoder,
                &mut events,
                &mut screen
            ));
            events.clear();
        }
        writer
            .write_all(
                b"bind -x '\"\\e[778~\":__robotou_report'; bind '\"\\e[779~\": accept-line'\r",
            )
            .unwrap();
        writer.flush().unwrap();
        assert!(
            drain_until(
                &|e| e.iter().any(|x| matches!(
                    x,
                    IntegrationEvent::Ready {
                        keymap: KeymapClass::Custom,
                        ..
                    }
                )),
                &mut decoder,
                &mut events,
                &mut screen
            ),
            "private function conflict was not classified unsafe: {events:?}"
        );
        let hooks = fs::read(home.path().join("scalar-hooks")).unwrap();
        assert!(
            hooks.len() >= 14 && hooks.iter().all(|byte| *byte == b'x'),
            "scalar PROMPT_COMMAND was not composed exactly once per prompt: {hooks:?}"
        );
    }
}
