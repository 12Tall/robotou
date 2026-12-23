//! Provider keys ([ADR 0002](../../../docs/architecture/adr-0002-credential-store.md)).
//!
//! A key comes from the environment variable a provider names (`api_key_env`), or else from a
//! file (`api_key_file`, its first line; on Unix only its owner may read it), or else from a
//! command (`api_key_command`, like git's credential helper): `["pass", "show",
//! "robotou/anthropic"]`, `["op", "read", …]`, `["secret-tool", "lookup", …]`. The command runs
//! without a shell, with stdin closed and a timeout; the key is the first line it prints. It
//! runs on the request's worker thread when a request needs the key, never while a provider is
//! built (which happens on the UI thread), and the key is then kept in memory for the life of the
//! process. A 401 or 403 runs the command again and retries the request once.
//!
//! A key is a [`Secret`]: its `Debug` and `Display` are redacted, it cannot be serialised, and
//! its bytes are overwritten when it is dropped. Nothing here writes a key anywhere or puts a
//! command's output in an error, except the last line of its stderr, which helpers use for
//! messages such as "not unlocked".

use std::collections::HashMap;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use robotou_core::t;

use crate::provider::ProviderError;

/// How long a key command may run. A helper that asks for input on a terminal never ends, so
/// it fails here instead.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);

/// A credential. Shown as `<redacted>`; overwritten when dropped (best effort).
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// The secret itself, for the one place that sends it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Secret {
        Secret(value)
    }
}

impl From<&str> for Secret {
    fn from(value: &str) -> Secret {
        Secret(value.to_string())
    }
}

impl PartialEq<str> for Secret {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        let mut bytes = std::mem::take(&mut self.0).into_bytes();
        for byte in bytes.iter_mut() {
            // Volatile, so the compiler keeps writes to memory that is about to be freed.
            // SAFETY: `byte` is a valid, exclusive reference into `bytes`.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
    }
}

/// Where a key is fetched from when a request needs it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum KeySource {
    /// `api_key_command`: the program and its arguments.
    Command(Vec<String>),
    /// `api_key_file`.
    File(PathBuf),
}

/// A provider's key fetched at request time: its `api_key_file` or `api_key_command`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyCommand {
    /// The provider it belongs to, for messages.
    pub provider: String,
    pub source: KeySource,
}

/// Keys from commands and files, by source, for the life of the process.
fn cache() -> &'static Mutex<HashMap<KeySource, Secret>> {
    static CACHE: OnceLock<Mutex<HashMap<KeySource, Secret>>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

impl KeyCommand {
    /// The key: from memory, or by running the command or reading the file (always, when
    /// `refresh`).
    pub fn key(&self, refresh: bool) -> Result<Secret> {
        if !refresh {
            let cached = cache()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&self.source)
                .cloned();
            if let Some(key) = cached {
                return Ok(key);
            }
        }
        let provider = self.provider.clone();
        let key = match &self.source {
            KeySource::Command(argv) => run(argv, COMMAND_TIMEOUT)
                .map_err(|message| ProviderError::KeyCommand { provider, message })?,
            KeySource::File(path) => read_key_file(path)
                .map_err(|message| ProviderError::KeyFile { provider, message })?,
        };
        cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(self.source.clone(), key.clone());
        Ok(key)
    }
}

/// `~/x` is the home folder's `x`; other paths are kept as they are.
pub fn expand_home(text: &str) -> PathBuf {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    match (text.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(text),
    }
}

/// Reads a key file: its first line, trimmed. On Unix the file must be readable by its owner
/// only, so a key left readable by others is refused rather than used. Errors never contain
/// the file's text.
pub fn read_key_file(path: &Path) -> std::result::Result<Secret, String> {
    check_key_file(path)?;
    let shown = path.display();
    let text = Secret(std::fs::read_to_string(path).map_err(|e| format!("{shown}: {e}"))?);
    let first = text.expose().lines().next().unwrap_or_default().trim();
    if first.is_empty() {
        return Err(t!("{shown} has no key on its first line", shown));
    }
    Ok(Secret(first.to_string()))
}

/// Validate the source for the picker without reading the secret.
pub(crate) fn check_key_file(path: &Path) -> std::result::Result<(), String> {
    let shown = path.display();
    let meta = std::fs::metadata(path).map_err(|e| format!("{shown}: {e}"))?;
    if !meta.is_file() {
        return Err(t!("{shown} is not a file", shown));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(t!(
                "{shown} can be read by others; run chmod 600 on it",
                shown
            ));
        }
    }
    if meta.len() > 64 * 1024 {
        return Err(t!("{shown} is too big for a key", shown));
    }
    if meta.len() == 0 {
        return Err(t!("{shown} has no key on its first line", shown));
    }
    Ok(())
}

/// Writes `key` to `path` (and its folder), readable by its owner only, replacing what was
/// there. For keys typed into the provider wizard.
pub fn write_key_file(path: &Path, key: &Secret) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    let tmp = path.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    file.write_all(key.expose().trim().as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)?;
    // A key just written replaces any read before.
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&KeySource::File(path.to_path_buf()));
    Ok(())
}

/// Runs `send` with the key `command` gives (`None` without a command). When the answer is a
/// 401 or 403, the command runs again (the key may have been rotated) and `send` once more.
pub(crate) fn with_command_key<T>(
    command: Option<&KeyCommand>,
    mut send: impl FnMut(Option<&Secret>) -> Result<T>,
) -> Result<T> {
    let Some(command) = command else {
        return send(None);
    };
    let key = command.key(false)?;
    match send(Some(&key)) {
        Err(err) if is_auth_error(&err) => {
            let fresh = command.key(true)?;
            send(Some(&fresh))
        }
        other => other,
    }
}

fn is_auth_error(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<ProviderError>(),
        Some(ProviderError::Api {
            status: 401 | 403,
            ..
        })
    )
}

/// Runs `argv` and returns the first line of its output, trimmed. Errors never contain what it
/// printed on stdout.
pub fn run(argv: &[String], timeout: Duration) -> std::result::Result<Secret, String> {
    let Some((program, args)) = argv.split_first() else {
        return Err(t!("the command is empty"));
    };
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| t!("cannot run {program}: {e}", program, e))?;
    // Read both pipes on threads, so a chatty helper cannot fill one and stall.
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let out = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        Secret(String::from_utf8_lossy(&bytes).into_owned())
    });
    let err = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stderr.read_to_string(&mut text);
        text
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(10))
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(t!(
                    "{program} did not finish within {timeout} (it must not ask for input)",
                    program,
                    timeout = format!("{timeout:?}")
                ));
            }
            Err(e) => return Err(format!("{program}: {e}")),
        }
    };
    let output = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    if !status.success() {
        let code = status
            .code()
            .map_or_else(|| t!("a signal"), |c| t!("code {c}", c));
        let last = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .map(|l| {
                let l = l.trim();
                let short: String = l.chars().take(200).collect();
                format!(": {short}")
            })
            .unwrap_or_default();
        return Err(t!(
            "{program} failed with {code}{last}",
            program,
            code,
            last
        ));
    }
    let key = output.expose().lines().next().unwrap_or("").trim();
    if key.is_empty() {
        return Err(t!("{program} printed no key", program));
    }
    Ok(Secret::from(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn sh(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    #[test]
    fn a_secret_never_shows_itself() {
        let s = Secret::from("sk-live-123");
        assert_eq!(format!("{s:?}"), "<redacted>");
        assert_eq!(format!("{s}"), "<redacted>");
        assert_eq!(s.expose(), "sk-live-123");
        assert!(s == *"sk-live-123");
    }

    #[test]
    fn a_missing_program_says_so() {
        let err = run(&["robotou-no-such-helper".into()], COMMAND_TIMEOUT).unwrap_err();
        assert!(
            err.starts_with("cannot run robotou-no-such-helper"),
            "{err}"
        );
        assert_eq!(
            run(&[], COMMAND_TIMEOUT).unwrap_err(),
            "the command is empty"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_key_is_the_first_line_and_failures_never_show_stdout() {
        let key = run(&sh("echo '  k-123  '; echo second"), COMMAND_TIMEOUT).unwrap();
        assert_eq!(key.expose(), "k-123");

        let err = run(
            &sh("echo secret-xyz; echo 'vault is locked' >&2; exit 3"),
            COMMAND_TIMEOUT,
        )
        .unwrap_err();
        assert_eq!(err, "sh failed with code 3: vault is locked");
        assert!(!err.contains("secret-xyz"));

        assert_eq!(
            run(&sh("echo; echo later"), COMMAND_TIMEOUT).unwrap_err(),
            "sh printed no key"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_helper_that_waits_for_input_times_out() {
        let started = Instant::now();
        let err = run(&sh("sleep 5; echo late"), Duration::from_millis(300)).unwrap_err();
        assert_eq!(
            err,
            "sh did not finish within 300ms (it must not ask for input)"
        );
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(unix)]
    #[test]
    fn a_key_is_kept_in_memory_until_refreshed() {
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("n");
        let command = KeyCommand {
            provider: "test".into(),
            source: KeySource::Command(sh(&format!(
                "n=$(cat '{c}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{c}'; echo key$n",
                c = counter.display()
            ))),
        };
        assert_eq!(command.key(false).unwrap().expose(), "key1");
        assert_eq!(command.key(false).unwrap().expose(), "key1", "from memory");
        assert_eq!(command.key(true).unwrap().expose(), "key2");
        assert_eq!(command.key(false).unwrap().expose(), "key2");

        let failing = KeyCommand {
            provider: "openai".into(),
            source: KeySource::Command(sh("exit 1")),
        };
        let err = failing.key(false).unwrap_err().to_string();
        assert_eq!(
            err,
            "the api_key_command of openai failed: sh failed with code 1"
        );
    }

    #[test]
    fn a_key_file_is_written_private_and_read_back_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("keys/openai");
        write_key_file(&path, &Secret::from("  sk-one \n")).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "sk-one\n");
        let command = KeyCommand {
            provider: "openai".into(),
            source: KeySource::File(path.clone()),
        };
        assert_eq!(command.key(false).unwrap().expose(), "sk-one");
        // Writing again replaces the remembered key.
        write_key_file(&path, &Secret::from("sk-two")).unwrap();
        assert_eq!(command.key(false).unwrap().expose(), "sk-two");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(path.parent().unwrap()), 0o700);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let err = read_key_file(&path).unwrap_err();
            assert!(
                err.ends_with("can be read by others; run chmod 600 on it"),
                "{err}"
            );
            let err = command.key(true).unwrap_err().to_string();
            assert!(err.starts_with("the api_key_file of openai: "), "{err}");
            assert!(!err.contains("sk-two"));
        }
        let empty = dir.path().join("empty");
        write_key_file(&empty, &Secret::from("")).unwrap();
        assert!(read_key_file(&empty)
            .unwrap_err()
            .ends_with("has no key on its first line"));
    }
}
