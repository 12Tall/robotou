//! Installing default language servers into robotou's data folder. Package managers are used only
//! when already present; downloads are checked before any file is kept.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Cursor, Read, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use robotou_core::t;
use sha2::{Digest, Sha256};

const STDERR_LIMIT: usize = 64 * 1024;
const DOWNLOAD_LIMIT: u64 = 512 << 20;

#[cfg(all(test, unix))]
static TEST_ENV: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();

#[cfg(all(test, unix))]
pub(crate) fn test_env_lock() -> std::sync::MutexGuard<'static, ()> {
    TEST_ENV
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap()
}

/// The OS and CPU an installed server must run on.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Platform {
    pub os: String,
    pub arch: String,
}

impl Platform {
    pub fn new(os: impl Into<String>, arch: impl Into<String>) -> Platform {
        Platform {
            os: os.into(),
            arch: arch.into(),
        }
    }

    pub fn current() -> Platform {
        Platform::new(std::env::consts::OS, std::env::consts::ARCH)
    }

    pub fn windows(&self) -> bool {
        self.os == "windows"
    }
}

/// How a server can be installed without installing a runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallMethod {
    /// `package`, and `with` (pinned `name@version`) installed beside it in the same folder.
    Npm {
        package: &'static str,
        with: &'static [&'static str],
    },
    Go {
        module: &'static str,
    },
    Release,
    Manual(ManualReason),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualReason {
    Java,
    CSharp,
}

/// A pinned default-server install.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstallSpec {
    pub language: &'static str,
    pub server: &'static str,
    pub version: &'static str,
    pub executable: &'static str,
    pub method: InstallMethod,
}

const SPECS: &[InstallSpec] = &[
    InstallSpec {
        language: "python",
        server: "pyright",
        version: "1.1.396",
        executable: "pyright-langserver",
        method: InstallMethod::Npm {
            package: "pyright",
            with: &[],
        },
    },
    InstallSpec {
        language: "typescript",
        server: "typescript-language-server",
        version: "4.3.3",
        executable: "typescript-language-server",
        method: InstallMethod::Npm {
            package: "typescript-language-server",
            // The server needs a TypeScript; a project without one gets this.
            with: &["typescript@5.7.3"],
        },
    },
    InstallSpec {
        language: "javascript",
        server: "typescript-language-server",
        version: "4.3.3",
        executable: "typescript-language-server",
        method: InstallMethod::Npm {
            package: "typescript-language-server",
            // The server needs a TypeScript; a project without one gets this.
            with: &["typescript@5.7.3"],
        },
    },
    InstallSpec {
        language: "json",
        server: "vscode-langservers-extracted",
        version: "4.10.0",
        executable: "vscode-json-language-server",
        method: InstallMethod::Npm {
            package: "vscode-langservers-extracted",
            with: &[],
        },
    },
    InstallSpec {
        language: "yaml",
        server: "yaml-language-server",
        version: "1.17.0",
        executable: "yaml-language-server",
        method: InstallMethod::Npm {
            package: "yaml-language-server",
            with: &[],
        },
    },
    InstallSpec {
        language: "bash",
        server: "bash-language-server",
        version: "5.4.3",
        executable: "bash-language-server",
        method: InstallMethod::Npm {
            package: "bash-language-server",
            with: &[],
        },
    },
    InstallSpec {
        language: "html",
        server: "vscode-langservers-extracted",
        version: "4.10.0",
        executable: "vscode-html-language-server",
        method: InstallMethod::Npm {
            package: "vscode-langservers-extracted",
            with: &[],
        },
    },
    InstallSpec {
        language: "css",
        server: "vscode-langservers-extracted",
        version: "4.10.0",
        executable: "vscode-css-language-server",
        method: InstallMethod::Npm {
            package: "vscode-langservers-extracted",
            with: &[],
        },
    },
    InstallSpec {
        language: "dockerfile",
        server: "dockerfile-language-server-nodejs",
        version: "0.14.0",
        executable: "docker-langserver",
        method: InstallMethod::Npm {
            package: "dockerfile-language-server-nodejs",
            with: &[],
        },
    },
    InstallSpec {
        language: "go",
        server: "gopls",
        version: "v0.18.1",
        executable: "gopls",
        method: InstallMethod::Go {
            module: "golang.org/x/tools/gopls",
        },
    },
    InstallSpec {
        language: "sql",
        server: "sqls",
        version: "v0.2.28",
        executable: "sqls",
        method: InstallMethod::Go {
            module: "github.com/sqls-server/sqls",
        },
    },
    InstallSpec {
        language: "rust",
        server: "rust-analyzer",
        version: "2026-12-07",
        executable: "rust-analyzer",
        method: InstallMethod::Release,
    },
    InstallSpec {
        language: "toml",
        server: "taplo",
        version: "0.10.0",
        executable: "taplo",
        method: InstallMethod::Release,
    },
    InstallSpec {
        language: "markdown",
        server: "marksman",
        version: "2026-02-08",
        executable: "marksman",
        method: InstallMethod::Release,
    },
    InstallSpec {
        language: "c",
        server: "clangd",
        version: "23.1.0",
        executable: "clangd",
        method: InstallMethod::Release,
    },
    InstallSpec {
        language: "cpp",
        server: "clangd",
        version: "23.1.0",
        executable: "clangd",
        method: InstallMethod::Release,
    },
    InstallSpec {
        language: "lua",
        server: "lua-language-server",
        version: "3.19.2",
        executable: "lua-language-server",
        method: InstallMethod::Release,
    },
    InstallSpec {
        language: "powershell",
        server: "PowerShellEditorServices",
        version: "4.7.0",
        executable: "Start-EditorServices.ps1",
        method: InstallMethod::Release,
    },
    InstallSpec {
        language: "java",
        server: "jdtls",
        version: "",
        executable: "jdtls",
        method: InstallMethod::Manual(ManualReason::Java),
    },
    InstallSpec {
        language: "csharp",
        server: "omnisharp",
        version: "",
        executable: "omnisharp",
        method: InstallMethod::Manual(ManualReason::CSharp),
    },
    InstallSpec {
        language: "zig",
        server: "zls",
        version: "0.17.0",
        executable: "zls",
        method: InstallMethod::Release,
    },
];

pub fn spec(language: &str) -> Option<&'static InstallSpec> {
    SPECS.iter().find(|spec| spec.language == language)
}

/// Every language affected by replacing or removing this version directory.
pub fn shared_languages(spec: &InstallSpec) -> Vec<&'static str> {
    SPECS
        .iter()
        .filter(|other| other.server == spec.server && other.folder() == spec.folder())
        .map(|other| other.language)
        .collect()
}

pub fn manual_note(reason: ManualReason) -> String {
    match reason {
        ManualReason::Java => t!("install Eclipse JDT LS and a Java runtime"),
        ManualReason::CSharp => t!("install OmniSharp and the required .NET runtime"),
    }
}

pub fn unsupported_note(spec: &InstallSpec, platform: &Platform) -> String {
    t!(
        "no pinned {server} release is available for {os} {arch}; install it yourself",
        server = spec.server,
        os = platform.os,
        arch = platform.arch
    )
}

mod root;
pub(crate) use root::configured;
pub use root::{host_root, managed_executable, take_upload, uninstall};

/// The pinned version under the execution host's resolved LSP root.
pub fn install_dir(data: &Path, spec: &InstallSpec) -> PathBuf {
    data.join(spec.server).join(spec.folder())
}

impl InstallSpec {
    /// The install's folder name under `lsp/<server>/`: the version, and the packages installed
    /// beside it, so an install made without them is not taken for this one.
    pub fn folder(&self) -> String {
        match self.method {
            InstallMethod::Npm { with, .. } if !with.is_empty() => {
                let mut name = self.version.to_string();
                for package in with {
                    name.push('+');
                    name.push_str(&package.replace(['@', '/'], "-"));
                }
                name
            }
            _ => self.version.to_string(),
        }
    }
}

fn executable_name(name: &str, platform: &Platform) -> String {
    if platform.windows() && !name.to_ascii_lowercase().ends_with(".exe") {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// The launcher's path relative to its install root.
pub fn executable_relative(spec: &InstallSpec, platform: &Platform) -> PathBuf {
    match spec.method {
        InstallMethod::Npm { .. } => {
            PathBuf::from("node_modules")
                .join(".bin")
                .join(if platform.windows() {
                    format!("{}.cmd", spec.executable)
                } else {
                    spec.executable.to_string()
                })
        }
        InstallMethod::Go { .. } => PathBuf::from(executable_name(spec.executable, platform)),
        InstallMethod::Release => release_asset(spec, platform)
            .map(|asset| PathBuf::from(asset.executable))
            .unwrap_or_else(|| PathBuf::from(executable_name(spec.executable, platform))),
        InstallMethod::Manual(_) => PathBuf::from(executable_name(spec.executable, platform)),
    }
}

/// The launcher installed in robotou's folder.
pub fn installed_executable(data: &Path, spec: &InstallSpec) -> PathBuf {
    install_dir(data, spec).join(executable_relative(spec, &Platform::current()))
}

#[cfg(unix)]
fn runnable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn runnable(path: &Path) -> bool {
    path.is_file()
}

fn windows_extensions() -> Vec<OsString> {
    std::env::var_os("PATHEXT")
        .unwrap_or_else(|| OsString::from(".COM;.EXE;.BAT;.CMD"))
        .to_string_lossy()
        .split(';')
        .filter(|ext| !ext.is_empty())
        .map(OsString::from)
        .collect()
}

fn executable_in(dir: &Path, name: &OsStr, windows: bool, exts: &[OsString]) -> Option<PathBuf> {
    let name_path = Path::new(name);
    if windows {
        let has_extension = name_path.extension().is_some();
        if has_extension {
            let direct = dir.join(name);
            return direct.is_file().then_some(direct);
        }
        return exts.iter().find_map(|ext| {
            let mut candidate = name.to_os_string();
            candidate.push(ext);
            let candidate = dir.join(candidate);
            candidate.is_file().then_some(candidate)
        });
    }
    let direct = dir.join(name);
    runnable(&direct).then_some(direct)
}

fn on_path_with(
    program: &OsStr,
    path_value: &OsStr,
    windows: bool,
    exts: &[OsString],
) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.components().count() > 1 {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let name = path.file_name()?;
        return executable_in(parent, name, windows, exts);
    }
    std::env::split_paths(path_value).find_map(|dir| executable_in(&dir, program, windows, exts))
}

/// Finds a program on PATH as the platform would launch it.
pub fn on_path(program: &OsStr) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    if cfg!(windows) {
        on_path_with(program, &path, true, &windows_extensions())
    } else {
        on_path_with(program, &path, false, &[])
    }
}

/// PATH wins; otherwise a complete robotou install is used.
pub fn resolve_executable(program: &OsStr, data: &Path, spec: &InstallSpec) -> Option<PathBuf> {
    on_path(program).or_else(|| managed_executable(data, spec).ok().flatten())
}

fn tool(name: &str) -> Option<PathBuf> {
    on_path(OsStr::new(name))
}

// Unix npm bins use an env-node shebang. Keep the selected interpreter available both to
// the installer and to later launches, without changing the daemon or generic spawn paths.
// Windows retains npm's own .cmd launchers and the existing PATHEXT lookup.
#[cfg(unix)]
mod npm_runtime {
    use std::os::unix::ffi::OsStrExt as _;
    use std::time::Instant;

    use super::*;

    const PRIVATE_RUNTIME: &str = ".robotou-runtime";

    pub(super) struct Runtime {
        node: PathBuf,
        npm: PathBuf,
    }

    fn absolute_env(name: &str) -> Option<PathBuf> {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    }

    fn fnm_roots() -> Vec<PathBuf> {
        // An explicit root is authoritative, even when its default is missing or broken.
        if let Some(root) = std::env::var_os("FNM_DIR").filter(|value| !value.is_empty()) {
            let root = PathBuf::from(root);
            return root.is_absolute().then_some(root).into_iter().collect();
        }
        let mut roots = Vec::new();
        if let Some(data) = absolute_env("XDG_DATA_HOME") {
            roots.push(data.join("fnm"));
        }
        if let Some(home) = absolute_env("HOME") {
            #[cfg(target_os = "macos")]
            roots.push(home.join("Library/Application Support/fnm"));
            roots.push(home.join(".local/share/fnm"));
            // Older fnm installers used this location.
            roots.push(home.join(".fnm"));
        }
        roots
    }

    // Quote bytes, not a lossy path string. No path or argument is evaluated as shell code.
    fn quoted(value: &OsStr) -> Vec<u8> {
        let mut out = vec![b'\''];
        for byte in value.as_bytes() {
            if *byte == b'\'' {
                out.extend_from_slice(b"'\\''");
            } else {
                out.push(*byte);
            }
        }
        out.push(b'\'');
        out
    }

    fn probe(mut command: Command, cancel: &AtomicBool) -> Result<bool> {
        if cancel.load(Ordering::Relaxed) {
            bail!("{}", t!("language server installation cancelled"));
        }
        command
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        prepare_process_group(&mut command);
        let Ok(mut child) = command.spawn() else {
            return Ok(false);
        };
        let started = Instant::now();
        loop {
            let cancelled = cancel.load(Ordering::Relaxed);
            if cancelled || started.elapsed() >= Duration::from_secs(5) {
                kill_process_tree(&mut child);
                let _ = child.wait();
                if cancelled {
                    bail!("{}", t!("language server installation cancelled"));
                }
                return Ok(false);
            }
            match child.try_wait() {
                Ok(Some(status)) => return Ok(status.success()),
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => {
                    kill_process_tree(&mut child);
                    let _ = child.wait();
                    return Ok(false);
                }
            }
        }
    }

    impl Runtime {
        fn from_tools(node: PathBuf, npm: PathBuf) -> Option<Self> {
            fn stable_command(path: &Path) -> Option<PathBuf> {
                // Resolve directory links such as fnm's multishell, but keep the invocation
                // name: dispatchers may behave differently when called as node or npm.
                let parent = path
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                let stable = fs::canonicalize(parent).ok()?.join(path.file_name()?);
                runnable(&stable).then_some(stable)
            }
            Some(Self {
                node: stable_command(&node)?,
                npm: stable_command(&npm)?,
            })
        }

        fn fnm_default(root: &Path) -> Option<Self> {
            // fnm aliases can point directly to the installation or to its version folder.
            // Follow only that default, never enumerate versions or invoke fnm.
            let default = fs::canonicalize(root.join("aliases/default")).ok()?;
            [default.clone(), default.join("installation")]
                .into_iter()
                .find_map(|installation| {
                    let installation = fs::canonicalize(installation).ok()?;
                    let bin = installation.join("bin");
                    let runtime = Self::from_tools(bin.join("node"), bin.join("npm"))?;
                    (fs::canonicalize(&runtime.node)
                        .ok()?
                        .starts_with(&installation)
                        && fs::canonicalize(&runtime.npm)
                            .ok()?
                            .starts_with(&installation))
                    .then_some(runtime)
                })
        }

        fn bin(&self) -> &Path {
            self.node.parent().expect("canonical node has a parent")
        }

        fn prepare(&self, staging: &Path) -> Result<()> {
            let mut shim = b"#!/bin/sh\nexec ".to_vec();
            shim.extend(quoted(self.node.as_os_str()));
            shim.extend_from_slice(b" \"$@\"\n");
            // This is robotou's own file, created before npm runs, not an npm bin symlink.
            write_file(
                &staging.join(PRIVATE_RUNTIME).join("node"),
                &shim,
                Some(0o755),
            )
            .context(t!("cannot prepare the npm runtime environment"))
        }

        pub(super) fn command(&self, staging: &Path) -> Result<Command> {
            let private = fs::canonicalize(staging)?.join(PRIVATE_RUNTIME);
            let mut path = std::env::join_paths([private.as_path(), self.bin()])
                .context(t!("cannot prepare the npm runtime environment"))?;
            if let Some(inherited) = std::env::var_os("PATH") {
                path.push(":");
                path.push(inherited);
            }
            let mut command = Command::new(&self.npm);
            command.env("PATH", path);
            Ok(command)
        }

        fn usable(&self, staging: &Path, cancel: &AtomicBool) -> Result<bool> {
            if !probe(Command::new(&self.node), cancel)? {
                return Ok(false);
            }
            self.prepare(staging)?;
            probe(self.command(staging)?, cancel)
        }

        pub(super) fn discover(staging: &Path, cancel: &AtomicBool) -> Result<Self> {
            if let Some(runtime) = tool("node")
                .zip(tool("npm"))
                .and_then(|(node, npm)| Self::from_tools(node, npm))
            {
                if runtime.usable(staging, cancel)? {
                    return Ok(runtime);
                }
            }
            for root in fnm_roots() {
                if let Some(runtime) = Self::fnm_default(&root) {
                    if runtime.usable(staging, cancel)? {
                        return Ok(runtime);
                    }
                }
            }
            bail!(
                "{}",
                t!("the installer environment cannot find usable node and npm on PATH or in an installed fnm default")
            )
        }

        fn launcher(&self, relative: &Path) -> Vec<u8> {
            // Only builtins are needed before exec. The trailing slash keeps command
            // substitution from stripping any trailing newlines in a directory name.
            let mut script = b"#!/bin/sh\nbasedir=$(CDPATH= cd -P -- \"${0%/*}\" && printf '%s/' \"$PWD\") || exit 1\nPATH=\"${basedir}../../.robotou-runtime\":".to_vec();
            script.extend(quoted(self.bin().as_os_str()));
            script.extend_from_slice(b"${PATH+\":$PATH\"}\nexport PATH\nexec \"$basedir\"/");
            script.extend(quoted(Path::new("../..").join(relative).as_os_str()));
            script.extend_from_slice(b" \"$@\"\n");
            script
        }

        pub(super) fn persist_launchers(&self, staging: &Path) -> Result<()> {
            self.wrap_bins(staging)
                .context(t!("cannot create persistent npm language server launchers"))
        }

        fn wrap_bins(&self, staging: &Path) -> Result<()> {
            let root = fs::canonicalize(staging)?;
            let bin = root.join("node_modules/.bin");
            if fs::canonicalize(&bin)? != bin {
                bail!(
                    "{}",
                    t!("cannot create persistent npm language server launchers")
                );
            }
            let mut entries = Vec::new();
            // Resolve every target before changing any entry, including bin-to-bin links.
            for entry in fs::read_dir(&bin)? {
                let entry = entry?;
                let path = entry.path();
                let target = fs::canonicalize(&path)?;
                if !target.starts_with(&root) || !runnable(&target) {
                    bail!(
                        "{}",
                        t!("cannot create persistent npm language server launchers")
                    );
                }
                let saved = if entry.file_type()?.is_symlink() {
                    None
                } else {
                    // A regular file (possibly a hardlink) must also be preserved, at the
                    // same directory depth so its own relative imports keep working.
                    let mut name = OsString::from(".robotou-original-");
                    name.push(entry.file_name());
                    let saved = bin.join(name);
                    if fs::symlink_metadata(&saved).is_ok() {
                        bail!(
                            "{}",
                            t!("cannot create persistent npm language server launchers")
                        );
                    }
                    Some(saved)
                };
                entries.push((path, target, saved));
            }
            for (path, _, saved) in &entries {
                if let Some(saved) = saved {
                    fs::rename(path, saved)?;
                }
            }
            for (path, target, saved) in &entries {
                let target = entries
                    .iter()
                    .find_map(
                        |(path, _, saved)| {
                            if path == target {
                                saved.as_ref()
                            } else {
                                None
                            }
                        },
                    )
                    .unwrap_or(target);
                let relative = target.strip_prefix(&root)?;
                if saved.is_none() {
                    // Unlink the npm symlink; writing through it would destroy package JS.
                    fs::remove_file(path)?;
                }
                write_file(path, &self.launcher(relative), Some(0o755))?;
            }
            Ok(())
        }
    }
}

fn drain_stderr(mut stderr: impl Read) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut chunk = [0; 8192];
    while let Ok(read) = stderr.read(&mut chunk) {
        if read == 0 {
            break;
        }
        if kept.len() + read > STDERR_LIMIT {
            let drop = kept.len() + read - STDERR_LIMIT;
            if drop >= kept.len() {
                kept.clear();
            } else {
                kept.drain(..drop);
            }
        }
        kept.extend_from_slice(&chunk[..read]);
    }
    kept
}

#[cfg(unix)]
fn prepare_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt as _;
    unsafe {
        command.pre_exec(|| {
            unsafe extern "C" {
                fn setpgid(pid: i32, pgid: i32) -> i32;
            }
            if setpgid(0, 0) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
}

#[cfg(not(unix))]
fn prepare_process_group(_command: &mut Command) {}

#[cfg(unix)]
fn kill_process_tree(child: &mut std::process::Child) {
    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    let _ = unsafe { kill(-(child.id() as i32), 9) };
    let _ = child.kill();
}

#[cfg(windows)]
fn kill_process_tree(child: &mut std::process::Child) {
    let _ = Command::new("taskkill")
        .args(["/PID", &child.id().to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
}

fn run(mut command: Command, cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("{}", t!("language server installation cancelled"));
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    prepare_process_group(&mut command);
    let mut child = command.spawn().context(t!("cannot start the installer"))?;
    let stderr = child.stderr.take().expect("piped stderr");
    let drain = std::thread::spawn(move || drain_stderr(stderr));
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            kill_process_tree(&mut child);
            let _ = child.wait();
            let _ = drain.join();
            bail!("{}", t!("language server installation cancelled"));
        }
        if let Some(status) = child.try_wait()? {
            break status;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let stderr = drain.join().unwrap_or_default();
    if status.success() {
        return Ok(());
    }
    let why = String::from_utf8_lossy(&stderr).trim().to_string();
    bail!(
        "{}",
        if why.is_empty() {
            t!("the installer failed")
        } else {
            why
        }
    )
}

// Use a fresh sibling on the same filesystem. PID reuse after a crash
// must neither block a later install nor justify deleting a stale path.
fn staging_for(final_dir: &Path) -> Result<tempfile::TempDir> {
    let parent = final_dir.parent().context("missing server folder")?;
    fs::create_dir_all(parent)?;
    Ok(tempfile::Builder::new()
        .prefix(".part-")
        .tempdir_in(parent)?)
}

fn publish(staging: &Path, final_dir: &Path, spec: &InstallSpec) -> Result<()> {
    fs::File::create_new(staging.join(root::MARKER))?.write_all(spec.server.as_bytes())?;
    // Building a package can take minutes. A directory that appeared in the
    // meantime isn't automatically ours, even under the per-server lock.
    let root = final_dir
        .parent()
        .and_then(Path::parent)
        .context("missing LSP root")?;
    if !root::validate(root, spec, false)? {
        return Ok(fs::rename(staging, final_dir)?);
    }
    let backup = tempfile::Builder::new()
        .prefix(".old-")
        .tempdir_in(final_dir.parent().context("missing server folder")?)?;
    let previous = backup.path().join("previous");
    fs::rename(final_dir, &previous)?;
    if let Err(error) = fs::rename(staging, final_dir) {
        if let Err(restore) = fs::rename(&previous, final_dir) {
            let retained = backup.keep();
            return Err(error).with_context(|| {
                format!(
                    "failed to restore previous installation ({restore}); retained in {}",
                    retained.display()
                )
            });
        }
        return Err(error.into());
    }
    Ok(())
}

fn install_package(data: &Path, spec: &InstallSpec, cancel: &AtomicBool) -> Result<PathBuf> {
    let final_dir = install_dir(data, spec);
    let scratch = staging_for(&final_dir)?;
    let staging = scratch.path().to_owned();
    {
        if cancel.load(Ordering::Relaxed) {
            bail!("{}", t!("language server installation cancelled"));
        }
        match spec.method {
            InstallMethod::Npm { package, with } => {
                #[cfg(unix)]
                let runtime = npm_runtime::Runtime::discover(&staging, cancel)?;
                #[cfg(unix)]
                let mut command = runtime.command(&staging)?;
                #[cfg(not(unix))]
                let mut command = Command::new(tool("npm").context(t!(
                    "the installer environment cannot find {tool} on PATH",
                    tool = "npm"
                ))?);
                command.args(["install", "--no-audit", "--no-fund", "--prefix"]);
                command
                    .arg(&staging)
                    .arg(format!("{package}@{}", spec.version))
                    .args(with);
                run(command, cancel)?;
                #[cfg(unix)]
                runtime.persist_launchers(&staging)?;
            }
            InstallMethod::Go { module } => {
                let go = tool("go").context(t!(
                    "the installer environment cannot find {tool} on PATH",
                    tool = "Go"
                ))?;
                let mut command = Command::new(go);
                command
                    .arg("install")
                    .arg(format!("{module}@{}", spec.version));
                command.env("GOBIN", &staging).env("GOTOOLCHAIN", "local");
                run(command, cancel)?;
            }
            _ => unreachable!("package install method"),
        }
        let executable = staging.join(executable_relative(spec, &Platform::current()));
        if !runnable(&executable) {
            bail!(
                "{}",
                t!(
                    "the installer did not create {path}",
                    path = executable.display()
                )
            );
        }
        if cancel.load(Ordering::Relaxed) {
            bail!("{}", t!("language server installation cancelled"));
        }
        publish(&staging, &final_dir, spec)?;
    }
    let _ = scratch.keep(); // the directory now has its final name
    Ok(final_dir)
}

/// The shape of a pinned release asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseFormat {
    Plain,
    Gzip,
    Zip,
    TarGz,
}

/// A pinned standalone release asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub url: String,
    pub sha256: String,
    pub format: ReleaseFormat,
    /// Path of the launcher inside the installed folder, with `/` separators.
    pub executable: String,
    /// A top folder to remove from archive entries.
    pub strip_prefix: Option<String>,
}

fn asset(
    repo: &str,
    tag: &str,
    name: &str,
    sha256: &str,
    format: ReleaseFormat,
    executable: &str,
    strip_prefix: Option<&str>,
) -> ReleaseAsset {
    ReleaseAsset {
        url: format!("https://github.com/{repo}/releases/download/{tag}/{name}"),
        sha256: sha256.into(),
        format,
        executable: executable.into(),
        strip_prefix: strip_prefix.map(str::to_string),
    }
}

/// The official pinned asset for `spec` on `platform`.
pub fn release_asset(spec: &InstallSpec, platform: &Platform) -> Option<ReleaseAsset> {
    let (os, arch) = (platform.os.as_str(), platform.arch.as_str());
    Some(match (spec.server, os, arch) {
        ("PowerShellEditorServices", "linux" | "windows" | "macos", "x86_64" | "aarch64") => asset(
            "PowerShell/PowerShellEditorServices",
            "v4.7.0",
            "PowerShellEditorServices.zip",
            "5084f0326cc88539e9d880b08f6c52ce5be4672bb8ecee8921e35f8895a6b9d7",
            ReleaseFormat::Zip,
            "PowerShellEditorServices/Start-EditorServices.ps1",
            None,
        ),
        ("rust-analyzer", "linux", "x86_64") => asset(
            "rust-lang/rust-analyzer",
            "2026-12-07",
            "rust-analyzer-x86_64-unknown-linux-gnu.gz",
            "d31e5f520870877b137d24ea24bc6764d4bc901758b95d84bbd2c5292da8bb9f",
            ReleaseFormat::Gzip,
            "rust-analyzer",
            None,
        ),
        ("rust-analyzer", "linux", "aarch64") => asset(
            "rust-lang/rust-analyzer",
            "2026-12-07",
            "rust-analyzer-aarch64-unknown-linux-gnu.gz",
            "11f90183ce911c8f9485dd9edfefe56e8cba51fd5e92fef58b06f7c0ddaac174",
            ReleaseFormat::Gzip,
            "rust-analyzer",
            None,
        ),
        ("rust-analyzer", "macos", "x86_64") => asset(
            "rust-lang/rust-analyzer",
            "2026-12-07",
            "rust-analyzer-x86_64-apple-darwin.gz",
            "18a5a622ff6f14b01660d82636b5ea8fd65347099c0dddd10cf6876589c043da",
            ReleaseFormat::Gzip,
            "rust-analyzer",
            None,
        ),
        ("rust-analyzer", "macos", "aarch64") => asset(
            "rust-lang/rust-analyzer",
            "2026-12-07",
            "rust-analyzer-aarch64-apple-darwin.gz",
            "47d30cff7d3437433e55f182fa60f44a5a71ae7133c177617140a59202adf2ae",
            ReleaseFormat::Gzip,
            "rust-analyzer",
            None,
        ),
        ("rust-analyzer", "windows", "x86_64") => asset(
            "rust-lang/rust-analyzer",
            "2026-12-07",
            "rust-analyzer-x86_64-pc-windows-msvc.zip",
            "d64c934956b50792f121edc8286c1995c8d54ab127de6c061b6e5ded99a18fe5",
            ReleaseFormat::Zip,
            "rust-analyzer.exe",
            None,
        ),
        ("rust-analyzer", "windows", "aarch64") => asset(
            "rust-lang/rust-analyzer",
            "2026-12-07",
            "rust-analyzer-aarch64-pc-windows-msvc.zip",
            "ed287da3d07b72e8ae608b7f9998e2628ff3ac0beadbc8cc6aa6184ee9129f11",
            ReleaseFormat::Zip,
            "rust-analyzer.exe",
            None,
        ),

        ("clangd", "linux", "x86_64") => asset(
            "clangd/clangd",
            "23.1.0",
            "clangd-linux-23.1.0.zip",
            "e53b1a96196095faedb7642cf64964f7fb9ad4a0c1f00dd2c172a3d9dcbafdfd",
            ReleaseFormat::Zip,
            "bin/clangd",
            Some("clangd_23.1.0"),
        ),
        ("clangd", "macos", "x86_64" | "aarch64") => asset(
            "clangd/clangd",
            "23.1.0",
            "clangd-mac-23.1.0.zip",
            "1082e6638223b785ca2daf0939f13afcd0bb95c84ee9a4bbaff4745365159253",
            ReleaseFormat::Zip,
            "bin/clangd",
            Some("clangd_23.1.0"),
        ),
        ("clangd", "windows", "x86_64") => asset(
            "clangd/clangd",
            "23.1.0",
            "clangd-windows-23.1.0.zip",
            "23412a240756a162e7b98a282f36aa2a23a88db5ce16a0cbc4fef7253768c810",
            ReleaseFormat::Zip,
            "bin/clangd.exe",
            Some("clangd_23.1.0"),
        ),

        ("taplo", "linux", "x86_64") => asset(
            "tamasfe/taplo",
            "0.10.0",
            "taplo-linux-x86_64.gz",
            "8fe196b894ccf9072f98d4e1013a180306e17d244830b03986ee5e8eabeb6156",
            ReleaseFormat::Gzip,
            "taplo",
            None,
        ),
        ("taplo", "linux", "aarch64") => asset(
            "tamasfe/taplo",
            "0.10.0",
            "taplo-linux-aarch64.gz",
            "033681d01eec8376c3fd38fa3703c79316f5e14bb013d859943b60a07bccdcc3",
            ReleaseFormat::Gzip,
            "taplo",
            None,
        ),
        ("taplo", "macos", "x86_64") => asset(
            "tamasfe/taplo",
            "0.10.0",
            "taplo-darwin-x86_64.gz",
            "898122cde3a0b1cd1cbc2d52d3624f23338218c91b5ddb71518236a4c2c10ef2",
            ReleaseFormat::Gzip,
            "taplo",
            None,
        ),
        ("taplo", "macos", "aarch64") => asset(
            "tamasfe/taplo",
            "0.10.0",
            "taplo-darwin-aarch64.gz",
            "713734314c3e71894b9e77513c5349835eefbd52908445a0d73b0c7dc469347d",
            ReleaseFormat::Gzip,
            "taplo",
            None,
        ),
        ("taplo", "windows", "x86_64") => asset(
            "tamasfe/taplo",
            "0.10.0",
            "taplo-windows-x86_64.zip",
            "1615eed140039bd58e7089109883b1c434de5d6de8f64a993e6e8c80ca57bdf9",
            ReleaseFormat::Zip,
            "taplo.exe",
            None,
        ),
        ("taplo", "windows", "aarch64") => asset(
            "tamasfe/taplo",
            "0.10.0",
            "taplo-windows-aarch64.zip",
            "65a50c5d3b78f6014e6bc6d64eb6dc1d4992bc236589c9bb29e5609fc3454674",
            ReleaseFormat::Zip,
            "taplo.exe",
            None,
        ),

        ("marksman", "linux", "x86_64") => asset(
            "artempyanykh/marksman",
            "2026-02-08",
            "marksman-linux-x64",
            "be5098e8213219269c47fc0d916a66fa31ce0602ec967475c722260aabf26087",
            ReleaseFormat::Plain,
            "marksman",
            None,
        ),
        ("marksman", "linux", "aarch64") => asset(
            "artempyanykh/marksman",
            "2026-02-08",
            "marksman-linux-arm64",
            "db8e124527f7f8048e3e6c91821b9c52ef173d92c01e47d221bf1337afd962fb",
            ReleaseFormat::Plain,
            "marksman",
            None,
        ),
        ("marksman", "macos", "x86_64" | "aarch64") => asset(
            "artempyanykh/marksman",
            "2026-02-08",
            "marksman-macos",
            "6a801c17b5ac0dba69787c5282b3b3bd416e66c96253fae098d311c6bbd1833b",
            ReleaseFormat::Plain,
            "marksman",
            None,
        ),
        ("marksman", "windows", "x86_64" | "aarch64") => asset(
            "artempyanykh/marksman",
            "2026-02-08",
            "marksman.exe",
            "a6d05beb08ebe41b0a9f09c98a438540421436fa5531424c22e0bb1d22529705",
            ReleaseFormat::Plain,
            "marksman.exe",
            None,
        ),

        ("lua-language-server", "linux", "x86_64") => asset(
            "LuaLS/lua-language-server",
            "3.19.2",
            "lua-language-server-3.19.2-linux-x64.tar.gz",
            "93ad326b10f6c00911dd8c450fa098332dbd8f9f45d1052f5636a2d54479b947",
            ReleaseFormat::TarGz,
            "bin/lua-language-server",
            None,
        ),
        ("lua-language-server", "linux", "aarch64") => asset(
            "LuaLS/lua-language-server",
            "3.19.2",
            "lua-language-server-3.19.2-linux-arm64.tar.gz",
            "17b8e401a874440adeb649e5024c364f2bb9d15156c74a40e56d1ae9a1b2e4f2",
            ReleaseFormat::TarGz,
            "bin/lua-language-server",
            None,
        ),
        ("lua-language-server", "macos", "x86_64") => asset(
            "LuaLS/lua-language-server",
            "3.19.2",
            "lua-language-server-3.19.2-darwin-x64.tar.gz",
            "6f2174ece5ec63bcd9d5b22b2c902445c1cd9045fafe48c62602448ebf4c09cc",
            ReleaseFormat::TarGz,
            "bin/lua-language-server",
            None,
        ),
        ("lua-language-server", "macos", "aarch64") => asset(
            "LuaLS/lua-language-server",
            "3.19.2",
            "lua-language-server-3.19.2-darwin-arm64.tar.gz",
            "79149584320a23bd5fcd5bc31f47a1975acd8a4560a0e89036bb1016fa61687f",
            ReleaseFormat::TarGz,
            "bin/lua-language-server",
            None,
        ),
        ("lua-language-server", "windows", "x86_64") => asset(
            "LuaLS/lua-language-server",
            "3.19.2",
            "lua-language-server-3.19.2-win32-x64.zip",
            "4a3dc851b3b31e7b75a23f645d1ba4a2137579a55f5fa4edbb17a3e2a6254044",
            ReleaseFormat::Zip,
            "bin/lua-language-server.exe",
            None,
        ),

        ("zls", "windows", "aarch64") => asset(
            "zigtools/zls",
            "0.17.0",
            "zls-aarch64-windows.zip",
            "98869d1d2e9532044a3bbb25be16a932041bdc2f422fe074cc499fd20d1b6f53",
            ReleaseFormat::Zip,
            "zls.exe",
            None,
        ),
        _ => return None,
    })
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 15) as usize] as char);
    }
    out
}

pub fn verify_release(bytes: &[u8], expected: &str) -> Result<()> {
    let actual = hex(&Sha256::digest(bytes));
    if actual != expected.to_ascii_lowercase() {
        bail!("{}", t!("the download's SHA-256 does not match"));
    }
    Ok(())
}

fn safe_relative(name: &str) -> Result<PathBuf> {
    let normalized = name.replace('\\', "/");
    let mut safe = PathBuf::new();
    for part in Path::new(&normalized).components() {
        match part {
            Component::CurDir => {}
            Component::Normal(part) => safe.push(part),
            Component::Prefix(_) | Component::RootDir | Component::ParentDir => {
                bail!("{}", t!("the server archive has an unsafe path"));
            }
        }
    }
    Ok(safe)
}

fn archive_path(name: &str, strip_prefix: Option<&str>) -> Result<Option<PathBuf>> {
    let path = safe_relative(name)?;
    let Some(prefix) = strip_prefix else {
        return Ok(Some(path));
    };
    let prefix = safe_relative(prefix)?;
    Ok(path.strip_prefix(prefix).ok().map(Path::to_path_buf))
}

fn write_file(path: &Path, bytes: &[u8], mode: Option<u32>) -> Result<()> {
    #[cfg(not(unix))]
    let _ = mode;
    let parent = path
        .parent()
        .context(t!("the server has no install folder"))?;
    fs::create_dir_all(parent)?;
    fs::write(path, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Some(mode) = mode {
            fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o777))?;
        }
    }
    Ok(())
}

fn unpack_zip(asset: &ReleaseAsset, bytes: &[u8], staging: &Path) -> Result<()> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let mode = entry.unix_mode();
        if mode.is_some_and(|mode| mode & 0o170000 == 0o120000) {
            bail!("{}", t!("the server archive contains a link"));
        }
        let name = entry.name()?;
        let Some(relative) = archive_path(&name, asset.strip_prefix.as_deref())? else {
            continue;
        };
        let target = staging.join(relative);
        if entry.is_dir() {
            fs::create_dir_all(target)?;
        } else {
            let mut content = Vec::new();
            entry.read_to_end(&mut content)?;
            write_file(&target, &content, mode)?;
        }
    }
    Ok(())
}

fn tar_text(field: &[u8]) -> String {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).to_string()
}

fn tar_octal(field: &[u8]) -> Result<usize> {
    let value = tar_text(field);
    let text = value.trim().trim_matches('\0').trim();
    if text.is_empty() {
        return Ok(0);
    }
    usize::from_str_radix(text, 8).context(t!("the server archive has a bad size"))
}

fn pax_path(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes).lines().find_map(|line| {
        let (_, value) = line.split_once(' ')?;
        value.strip_prefix("path=").map(str::to_string)
    })
}

fn unpack_tar_gz(asset: &ReleaseAsset, bytes: &[u8], staging: &Path) -> Result<()> {
    let mut tar = Vec::new();
    GzDecoder::new(bytes).read_to_end(&mut tar)?;
    let mut at = 0;
    let mut next_name = None;
    while at + 512 <= tar.len() {
        let header = &tar[at..at + 512];
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        let size = tar_octal(&header[124..136])?;
        let body_at = at + 512;
        let body_end = body_at
            .checked_add(size)
            .filter(|end| *end <= tar.len())
            .context(t!("the server archive is cut short"))?;
        let kind = header[156];
        let prefix = tar_text(&header[345..500]);
        let plain = tar_text(&header[..100]);
        let name = next_name.take().unwrap_or_else(|| {
            if prefix.is_empty() {
                plain
            } else {
                format!("{prefix}/{plain}")
            }
        });
        match kind {
            b'x' => next_name = pax_path(&tar[body_at..body_end]),
            b'L' => next_name = Some(tar_text(&tar[body_at..body_end])),
            0 | b'0' | b'5' => {
                if let Some(relative) = archive_path(&name, asset.strip_prefix.as_deref())? {
                    let target = staging.join(relative);
                    if kind == b'5' {
                        fs::create_dir_all(target)?;
                    } else {
                        let mode = u32::try_from(tar_octal(&header[100..108])?).ok();
                        write_file(&target, &tar[body_at..body_end], mode)?;
                    }
                }
            }
            b'1' | b'2' => bail!("{}", t!("the server archive contains a link")),
            _ => {}
        }
        let blocks = size.div_ceil(512);
        at = body_at + blocks * 512;
    }
    Ok(())
}

/// Unpacks already-verified release bytes into an empty folder.
pub fn unpack_release(asset: &ReleaseAsset, bytes: &[u8], staging: &Path) -> Result<()> {
    fs::create_dir_all(staging)?;
    match asset.format {
        ReleaseFormat::Plain => write_file(&staging.join(&asset.executable), bytes, Some(0o755))?,
        ReleaseFormat::Gzip => {
            let mut binary = Vec::new();
            GzDecoder::new(bytes).read_to_end(&mut binary)?;
            write_file(&staging.join(&asset.executable), &binary, Some(0o755))?;
        }
        ReleaseFormat::Zip => unpack_zip(asset, bytes, staging)?,
        ReleaseFormat::TarGz => unpack_tar_gz(asset, bytes, staging)?,
    }
    let executable = staging.join(&asset.executable);
    if !executable.is_file() {
        bail!("{}", t!("the server is not in the download"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut permissions = fs::metadata(&executable)?.permissions();
        permissions.set_mode(permissions.mode() | 0o755);
        fs::set_permissions(executable, permissions)?;
    }
    Ok(())
}

/// The lock belongs to the user on the machine doing the install, not to the project
/// or SSH connection. Keep its inode across runs, outside the directory we publish.
fn install_once(
    data: &Path,
    spec: &InstallSpec,
    platform: &Platform,
    cancel: &AtomicBool,
    work: impl FnOnce() -> Result<PathBuf>,
) -> Result<PathBuf> {
    let lock = root::lock(data, spec)?;
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("{}", t!("language server installation cancelled"));
        }
        match lock.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(50))
            }
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    // Recheck under the lock: another session may just have published this version.
    let root = install_dir(data, spec);
    if root::launcher_for(data, spec, platform)?.is_some() {
        return Ok(root);
    }
    work()
}

/// Checks and installs already-downloaded release bytes.
pub fn install_release_bytes(
    data: &Path,
    spec: &InstallSpec,
    platform: &Platform,
    bytes: &[u8],
    cancel: &AtomicBool,
) -> Result<PathBuf> {
    let asset = release_asset(spec, platform).context(unsupported_note(spec, platform))?;
    verify_release(bytes, &asset.sha256)?;
    install_once(data, spec, platform, cancel, || {
        publish_release(data, spec, &asset, bytes)
    })
}

fn publish_release(
    data: &Path,
    spec: &InstallSpec,
    asset: &ReleaseAsset,
    bytes: &[u8],
) -> Result<PathBuf> {
    let final_dir = install_dir(data, spec);
    let stage = staging_for(&final_dir)?;
    unpack_release(asset, bytes, stage.path())?;
    publish(stage.path(), &final_dir, spec)?;
    let _ = stage.keep();
    Ok(final_dir)
}

/// Downloads a release to a staging file, checking its size and checksum as it arrives.
pub fn download_release(asset: &ReleaseAsset, staging: &Path) -> Result<()> {
    if let Some(parent) = staging.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::File::create_new(staging)?;
    let result = (|| -> Result<()> {
        let mut answer = ureq::Agent::new_with_defaults()
            .get(&asset.url)
            .call()
            .with_context(|| t!("cannot download {url}", url = asset.url))?;
        let mut reader = answer
            .body_mut()
            .with_config()
            .limit(DOWNLOAD_LIMIT)
            .reader();

        let mut digest = Sha256::new();
        let mut chunk = [0; 64 * 1024];
        loop {
            let read = reader.read(&mut chunk)?;
            if read == 0 {
                break;
            }
            digest.update(&chunk[..read]);
            file.write_all(&chunk[..read])?;
        }
        file.flush()?;
        let actual = hex(&digest.finalize());
        if actual != asset.sha256.to_ascii_lowercase() {
            bail!("{}", t!("the download's SHA-256 does not match"));
        }
        Ok(())
    })();
    drop(file);
    if result.is_err() {
        let _ = fs::remove_file(staging);
    }
    result
}

/// Installs one server into `data`, without installing a package tool or runtime.
pub fn install(
    data: &Path,
    spec: &InstallSpec,
    platform: &Platform,
    cancel: &AtomicBool,
) -> Result<PathBuf> {
    match spec.method {
        InstallMethod::Npm { .. } | InstallMethod::Go { .. } => {
            if *platform != Platform::current() {
                bail!("{}", t!("package installation must run on the host"));
            }
            install_once(data, spec, platform, cancel, || {
                install_package(data, spec, cancel)
            })
        }
        InstallMethod::Release => {
            let asset = release_asset(spec, platform).context(unsupported_note(spec, platform))?;
            install_once(data, spec, platform, cancel, || {
                let scratch = staging_for(&install_dir(data, spec))?;
                let download = scratch.path().join("archive");
                download_release(&asset, &download)?;
                let bytes = fs::read(&download);
                drop(scratch);
                if cancel.load(Ordering::Relaxed) {
                    bail!("{}", t!("language server installation cancelled"));
                }
                let bytes = bytes?;
                verify_release(&bytes, &asset.sha256)?;
                publish_release(data, spec, &asset, &bytes)
            })
        }
        InstallMethod::Manual(reason) => bail!("{}", manual_note(reason)),
    }
}

/// The part of `docs/install.md` that says what to fetch for each language server on a machine
/// without internet: made from [`SPECS`] and [`release_asset`], so it never goes stale (a test
/// compares them).
pub fn offline_guide() -> String {
    let mut out = String::new();
    let mut npm: Vec<String> = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    let languages = |server: &str| {
        SPECS
            .iter()
            .filter(|s| s.server == server)
            .map(|s| s.language)
            .collect::<Vec<_>>()
            .join(", ")
    };
    out.push_str(
        "| Server | Version | For | How robotou installs it |\n| --- | --- | --- | --- |\n",
    );
    for spec in SPECS {
        if seen.contains(&spec.server) {
            continue;
        }
        seen.push(spec.server);
        let how = match spec.method {
            InstallMethod::Npm { package, with } => {
                for extra in std::iter::once(format!("{package}@{}", spec.version))
                    .chain(with.iter().map(|w| w.to_string()))
                {
                    if !npm.contains(&extra) {
                        npm.push(extra);
                    }
                }
                let mut how = format!("npm: `{package}@{}`", spec.version);
                for extra in with {
                    how.push_str(&format!(" with `{extra}`"));
                }
                how
            }
            InstallMethod::Go { module } => format!("go: `{module}@{}`", spec.version),
            InstallMethod::Release => "a release download (below)".to_string(),
            InstallMethod::Manual(_) => "not installed by robotou".to_string(),
        };
        let version = if spec.version.is_empty() {
            "—"
        } else {
            spec.version
        };
        out.push_str(&format!(
            "| {} | {version} | {} | {how} |\n",
            spec.server,
            languages(spec.server)
        ));
    }
    out.push_str("\nThe npm servers, all in one folder (on a machine of the same OS family):\n\n```sh\nnpm install --prefix robotou-servers");
    for package in &npm {
        out.push_str(&format!(" \\\n  {package}"));
    }
    out.push_str("\n```\n\nThe Go servers, built for the offline machine's platform:\n\n```sh\n");
    for spec in SPECS {
        if let InstallMethod::Go { module } = spec.method {
            out.push_str(&format!(
                "GOOS=linux GOARCH=amd64 go install {module}@{}\n",
                spec.version
            ));
        }
    }
    out.push_str(
        "```\n\nThe release downloads, by platform (robotou checks each against its SHA-256):\n\n",
    );
    let platforms = [
        ("linux", "x86_64", "Linux x86_64"),
        ("linux", "aarch64", "Linux arm64"),
        ("windows", "x86_64", "Windows x86_64"),
        ("windows", "aarch64", "Windows arm64"),
        ("macos", "aarch64", "macOS arm64"),
    ];
    let mut done: Vec<&str> = Vec::new();
    for spec in SPECS {
        if !matches!(spec.method, InstallMethod::Release) || done.contains(&spec.server) {
            continue;
        }
        done.push(spec.server);
        let links: Vec<String> = platforms
            .iter()
            .filter_map(|(os, arch, label)| {
                let asset = release_asset(spec, &Platform::new(*os, *arch))?;
                Some(format!("[{label}]({})", asset.url))
            })
            .collect();
        out.push_str(&format!(
            "- **{}** {}: {}\n",
            spec.server,
            spec.version,
            if links.is_empty() {
                "no build published".to_string()
            } else {
                links.join(" · ")
            }
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    #[cfg(unix)]
    use std::time::Instant;

    use super::*;

    /// docs/install.md lists what robotou would install, version for version. Run with
    /// `ROBOTOU_BLESS=1` to rewrite its generated part after changing a server.
    #[test]
    fn the_offline_guide_in_the_docs_matches_the_pinned_servers() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/install.md");
        // A Windows checkout may have CRLF line ends.
        let doc = std::fs::read_to_string(&path)
            .unwrap()
            .replace("\r\n", "\n");
        let (begin, end) = (
            "<!-- language servers: generated -->\n",
            "<!-- end generated -->",
        );
        let start = doc.find(begin).expect("the generated part's start") + begin.len();
        let stop = doc[start..].find(end).expect("the generated part's end") + start;
        let fresh = offline_guide();
        if std::env::var_os("ROBOTOU_BLESS").is_some() {
            std::fs::write(&path, format!("{}{fresh}{}", &doc[..start], &doc[stop..])).unwrap();
        } else {
            assert_eq!(
                doc[start..stop],
                fresh,
                "docs/install.md is out of date: run ROBOTOU_BLESS=1 cargo test -p robotou-lsp the_offline_guide"
            );
        }
    }

    #[cfg(unix)]
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        test_env_lock()
    }

    // Callers hold test_env_lock. Restore even on panic, and never discover the real HOME.
    #[cfg(unix)]
    struct TestEnvironment(Vec<(&'static str, Option<OsString>)>);

    #[cfg(unix)]
    impl TestEnvironment {
        fn new(root: &Path) -> Self {
            let saved = ["PATH", "HOME", "XDG_DATA_HOME", "FNM_DIR"]
                .map(|key| (key, std::env::var_os(key)))
                .to_vec();
            for (key, relative) in [
                ("PATH", "minimal"),
                ("HOME", "home"),
                ("XDG_DATA_HOME", "xdg"),
                ("FNM_DIR", "fnm"),
            ] {
                let path = root.join(relative);
                fs::create_dir_all(&path).unwrap();
                std::env::set_var(key, path);
            }
            Self(saved)
        }
    }

    #[cfg(unix)]
    impl Drop for TestEnvironment {
        fn drop(&mut self) {
            for (key, value) in &self.0 {
                match value {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[cfg(unix)]
    fn fake_node(bin: &Path, label: &str) {
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then printf 'v22.0.0\\n'; exit 0; fi\nFAKE_NODE={label}; export FAKE_NODE\nexec /bin/sh \"$@\"\n"
        );
        write_file(&bin.join("node"), script.as_bytes(), Some(0o755)).unwrap();
    }

    fn sha(bytes: &[u8]) -> String {
        hex(&Sha256::digest(bytes))
    }

    #[cfg(unix)]
    mod npm_environment {
        use std::os::unix::fs::{symlink, PermissionsExt as _};

        use super::*;

        const SERVER: &str = "#!/usr/bin/env node\nprintf '%s\\000' \"$FAKE_NODE\" \"$@\"\n";
        const TARGET: &str = "node_modules/fixture/server ' \" $.js";

        fn runtime(installation: &Path, label: &str) -> PathBuf {
            let bin = installation.join("bin");
            fake_node(&bin, label);
            let npm = r#"#!/usr/bin/env node
[ "$FAKE_NODE" = @LABEL@ ] || exit 41
[ "$1" = --version ] && exit 0
[ "$#" = 6 ] && [ "$1" = install ] && [ "$2" = --no-audit ] && [ "$3" = --no-fund ] && [ "$4" = --prefix ] || exit 42
root=$5
case "$6" in
  bash-language-server@5.4.3) names='bash-language-server' ;;
  vscode-langservers-extracted@4.10.0) names='vscode-json-language-server vscode-html-language-server vscode-css-language-server vscode-eslint-language-server' ;;
  *) exit 43 ;;
esac
/bin/mkdir -p "$root/node_modules/.bin" "$root/node_modules/fixture"
printf '%s' "$PATH" > "$root/installer-path"
printf '%s' "$HOME" > "$root/installer-home"
target="$root/node_modules/fixture/server ' \" \$.js"
/bin/cat > "$target" <<'SERVER'
#!/usr/bin/env node
printf '%s\000' "$FAKE_NODE" "$@"
SERVER
/bin/chmod +x "$target"
for name in $names; do
  /bin/ln -s "../fixture/server ' \" \$.js" "$root/node_modules/.bin/$name"
done
/bin/cp "$target" "$root/node_modules/.bin/plain-command"
/bin/ln -s plain-command "$root/node_modules/.bin/also-plain"
"#
            .replace("@LABEL@", label);
            write_file(
                &installation.join("lib/node_modules/npm/bin/npm-cli.js"),
                npm.as_bytes(),
                Some(0o755),
            )
            .unwrap();
            symlink("../lib/node_modules/npm/bin/npm-cli.js", bin.join("npm")).unwrap();
            bin
        }

        fn fnm(root: &Path, label: &str) -> PathBuf {
            let bin = runtime(&root.join("node-versions/v22.0.0/installation"), label);
            fs::create_dir_all(root.join("aliases")).unwrap();
            symlink(
                "../node-versions/v22.0.0/installation",
                root.join("aliases/default"),
            )
            .unwrap();
            bin
        }

        fn install_language(data: &Path, language: &str) -> Result<PathBuf> {
            install(
                data,
                spec(language).unwrap(),
                &Platform::current(),
                &AtomicBool::new(false),
            )
        }

        fn launch(executable: &Path, label: &str) {
            let args = [
                "--stdio",
                "two words",
                "a'b\"c",
                "",
                "$(not-code);$HOME",
                "line\nbreak",
            ];
            let output = Command::new(executable)
                .args(args)
                .env_clear()
                .env("PATH", executable.parent().unwrap().join(".empty-path"))
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}", output);
            let expected: Vec<u8> = std::iter::once(label)
                .chain(args)
                .flat_map(|arg| arg.as_bytes().iter().copied().chain([0]))
                .collect();
            assert_eq!(output.stdout, expected);
            assert!(output.stderr.is_empty());
        }

        fn assert_no_staging(data: &Path, language: &str) {
            let root = install_dir(data, spec(language).unwrap());
            assert!(fs::read_dir(root.parent().unwrap())
                .unwrap()
                .all(|entry| entry.unwrap().path() == root));
        }

        #[test]
        fn fnm_default_installs_and_launches_after_publish_without_shell_initialization() {
            let _guard = env_lock();
            let temp = tempfile::tempdir().unwrap();
            let unusual = temp.path().join("spaces ' quotes \" and $dollars");
            let _env = TestEnvironment::new(&unusual);
            let fnm_root = unusual.join("fnm");
            let bin = fnm(&fnm_root, "fnm");
            let data = unusual.join("data");
            let old_path = std::env::var_os("PATH").unwrap();
            let old_home = std::env::var_os("HOME").unwrap();

            assert!(tool("npm").is_none());
            assert!(tool("node").is_none());
            // The unmodified env-node npm entry really fails in the daemon-like PATH.
            assert!(!Command::new(bin.join("npm"))
                .arg("--version")
                .output()
                .unwrap()
                .status
                .success());
            let root = install_language(&data, "bash").unwrap();
            assert_eq!(std::env::var_os("PATH"), Some(old_path.clone()));
            assert_eq!(std::env::var_os("HOME"), Some(old_home.clone()));
            assert_eq!(std::env::var_os("FNM_DIR"), Some(fnm_root.into_os_string()));
            assert_eq!(
                fs::read(root.join("installer-home")).unwrap(),
                old_home.as_encoded_bytes()
            );
            assert!(fs::read(root.join("installer-path"))
                .unwrap()
                .ends_with(old_path.as_encoded_bytes()));
            assert_eq!(fs::read_to_string(root.join(TARGET)).unwrap(), SERVER);
            assert_no_staging(&data, "bash");

            let executable = installed_executable(&data, spec("bash").unwrap());
            assert!(!fs::symlink_metadata(&executable)
                .unwrap()
                .file_type()
                .is_symlink());
            let shim = fs::read_to_string(root.join(".robotou-runtime/node")).unwrap();
            assert!(!shim.contains("aliases/default"));
            assert!(!shim.contains(".part-"));
            assert!(!fs::read_to_string(&executable).unwrap().contains(".part-"));
            launch(&executable, "fnm");

            // A fresh resolution and child environment need neither the alias nor FNM_DIR.
            fs::remove_file(unusual.join("fnm/aliases/default")).unwrap();
            std::env::remove_var("FNM_DIR");
            let resolved = resolve_executable(
                OsStr::new("bash-language-server"),
                &data,
                spec("bash").unwrap(),
            )
            .unwrap();
            launch(&resolved, "fnm");
            fs::remove_file(bin.join("node")).unwrap();
            assert!(!Command::new(&resolved)
                .env_clear()
                .env("PATH", unusual.join("minimal"))
                .output()
                .unwrap()
                .status
                .success());
        }

        #[test]
        fn fnm_default_can_also_point_to_a_version_folder() {
            let _guard = env_lock();
            let temp = tempfile::tempdir().unwrap();
            let _env = TestEnvironment::new(temp.path());
            let root = temp.path().join("fnm");
            fnm(&root, "nested");
            fs::remove_file(root.join("aliases/default")).unwrap();
            symlink("../node-versions/v22.0.0", root.join("aliases/default")).unwrap();
            let data = temp.path().join("data");
            install_language(&data, "bash").unwrap();
            launch(
                &installed_executable(&data, spec("bash").unwrap()),
                "nested",
            );
        }

        #[test]
        fn usable_path_pair_wins_and_multishell_paths_are_not_persisted() {
            let _guard = env_lock();
            let temp = tempfile::tempdir().unwrap();
            let _env = TestEnvironment::new(temp.path());
            fnm(&temp.path().join("fnm"), "default");
            let bin = runtime(&temp.path().join("selected runtime"), "path");
            fs::rename(bin.join("node"), bin.join("node-real")).unwrap();
            symlink("node-real", bin.join("node")).unwrap();
            // PATH's npm need not live beside PATH's Node, but must use that interpreter.
            let npm_bin = runtime(&temp.path().join("npm-tools"), "path");
            fs::remove_file(npm_bin.join("node")).unwrap();
            fs::remove_file(bin.join("npm")).unwrap();
            let multishell = temp.path().join("fnm_multishells/session");
            fs::create_dir_all(multishell.parent().unwrap()).unwrap();
            symlink(&bin, &multishell).unwrap();
            let path =
                std::env::join_paths([multishell, npm_bin, temp.path().join("minimal")]).unwrap();
            std::env::set_var("PATH", &path);
            let data = temp.path().join("data");
            let root = install_language(&data, "bash").unwrap();
            assert_eq!(std::env::var_os("PATH"), Some(path.clone()));
            assert!(fs::read(root.join("installer-path"))
                .unwrap()
                .ends_with(path.as_encoded_bytes()));
            let shim = fs::read_to_string(root.join(".robotou-runtime/node")).unwrap();
            let stable_node = fs::canonicalize(&bin).unwrap().join("node");
            assert!(shim.contains(stable_node.to_str().unwrap()));
            assert!(!shim.contains("fnm_multishells"));
            // Only the transient directory alias is disposable. The stable command name
            // remains part of the installed runtime, including for dispatcher symlinks.
            fs::remove_dir_all(temp.path().join("fnm_multishells")).unwrap();
            launch(&installed_executable(&data, spec("bash").unwrap()), "path");
        }

        #[test]
        fn path_dispatcher_shims_keep_their_node_and_npm_invocation_names() {
            let _guard = env_lock();
            let temp = tempfile::tempdir().unwrap();
            let _env = TestEnvironment::new(temp.path());
            let bin = runtime(&temp.path().join("path-runtime"), "path");
            let node = bin.join("node");
            let dispatcher = bin.join("node-dispatcher");
            fs::rename(&node, &dispatcher).unwrap();
            let script = fs::read_to_string(&dispatcher).unwrap().replacen(
                "#!/bin/sh\n",
                "#!/bin/sh\n[ \"${0##*/}\" = node ] || exit 64\n",
                1,
            );
            fs::write(&dispatcher, script).unwrap();
            symlink("node-dispatcher", &node).unwrap();
            let npm = bin.join("npm");
            let script = fs::read_to_string(&npm).unwrap().replacen(
                "#!/usr/bin/env node\n",
                "#!/usr/bin/env node\n[ \"${0##*/}\" = npm ] || exit 65\n",
                1,
            );
            fs::write(&npm, script).unwrap();
            std::env::set_var("PATH", &bin);
            for program in [&node, &npm] {
                assert!(Command::new(program)
                    .arg("--version")
                    .output()
                    .unwrap()
                    .status
                    .success());
            }
            let data = temp.path().join("data");
            install_language(&data, "bash").unwrap();
            launch(&installed_executable(&data, spec("bash").unwrap()), "path");
        }

        #[test]
        fn conventional_fnm_roots_are_used_only_without_an_explicit_root() {
            let _guard = env_lock();
            let temp = tempfile::tempdir().unwrap();
            let _env = TestEnvironment::new(temp.path());
            std::env::remove_var("FNM_DIR");
            let mut roots = vec![
                temp.path().join("xdg/fnm"),
                temp.path().join("home/.local/share/fnm"),
                temp.path().join("home/.fnm"),
            ];
            if cfg!(target_os = "macos") {
                roots.push(temp.path().join("home/Library/Application Support/fnm"));
            }
            let data = temp.path().join("data");
            for root in roots {
                fnm(&root, "default");
                install_language(&data, "bash").unwrap();
                launch(
                    &installed_executable(&data, spec("bash").unwrap()),
                    "default",
                );
                std::env::set_var("FNM_DIR", temp.path().join("missing-explicit-root"));
                // Reuse needs no installer runtime. A fresh install must honor FNM_DIR.
                let existing = install_language(&data, "bash").unwrap();
                fs::remove_dir_all(existing).unwrap();
                assert!(install_language(&data, "bash").is_err());
                std::env::remove_var("FNM_DIR");
                fs::remove_dir_all(root).unwrap();
                assert_no_staging(&data, "bash");
            }
        }

        #[test]
        fn incomplete_or_unusable_path_tools_do_not_mix_with_the_fnm_pair() {
            let _guard = env_lock();
            for problem in ["no-node", "no-npm", "bad-node", "bad-npm"] {
                let temp = tempfile::tempdir().unwrap();
                let _env = TestEnvironment::new(temp.path());
                fnm(&temp.path().join("fnm"), "default");
                let path_bin = runtime(&temp.path().join("path-runtime"), "path");
                match problem {
                    "no-node" => fs::remove_file(path_bin.join("node")).unwrap(),
                    "no-npm" => fs::remove_file(path_bin.join("npm")).unwrap(),
                    "bad-node" => fs::write(path_bin.join("node"), "#!/bin/sh\nexit 1\n").unwrap(),
                    "bad-npm" => fs::write(path_bin.join("npm"), "#!/bin/sh\nexit 1\n").unwrap(),
                    _ => unreachable!(),
                }
                std::env::set_var("PATH", path_bin);
                let data = temp.path().join("data");
                install_language(&data, "bash").unwrap();
                launch(
                    &installed_executable(&data, spec("bash").unwrap()),
                    "default",
                );
            }
        }

        #[test]
        fn invalid_fnm_defaults_never_scan_versions_or_publish_partial_installs() {
            let _guard = env_lock();
            for problem in [
                "no-alias",
                "broken-alias",
                "no-installation",
                "no-node",
                "no-npm",
                "node-mode",
                "npm-mode",
                "bad-node",
                "bad-npm",
            ] {
                let temp = tempfile::tempdir().unwrap();
                let _env = TestEnvironment::new(temp.path());
                let root = temp.path().join("fnm");
                let bin = fnm(&root, "default");
                match problem {
                    "no-alias" => fs::remove_file(root.join("aliases/default")).unwrap(),
                    "broken-alias" => {
                        fs::remove_file(root.join("aliases/default")).unwrap();
                        symlink(
                            "../node-versions/not-installed",
                            root.join("aliases/default"),
                        )
                        .unwrap();
                    }
                    "no-installation" => fs::remove_dir_all(bin.parent().unwrap()).unwrap(),
                    "no-node" => fs::remove_file(bin.join("node")).unwrap(),
                    "no-npm" => fs::remove_file(bin.join("npm")).unwrap(),
                    "node-mode" => {
                        fs::set_permissions(bin.join("node"), fs::Permissions::from_mode(0o644))
                            .unwrap();
                    }
                    "npm-mode" => {
                        fs::set_permissions(bin.join("npm"), fs::Permissions::from_mode(0o644))
                            .unwrap();
                    }
                    "bad-node" => fs::write(bin.join("node"), "#!/missing-interpreter\n").unwrap(),
                    "bad-npm" => fs::write(bin.join("npm"), "#!/missing-interpreter\n").unwrap(),
                    _ => unreachable!(),
                }
                let data = temp.path().join("data");
                let old = installed_executable(&data, spec("bash").unwrap());
                write_file(&old, b"old private install", Some(0o755)).unwrap();
                let bash = spec("bash").unwrap();
                fs::write(install_dir(&data, bash).join(root::MARKER), bash.server).unwrap();
                // The normal request reuses the existing launcher. Exercise the actual
                // package replacement separately to check that a failure preserves it.
                install_language(&data, "bash").unwrap();
                let error = install_package(&data, spec("bash").unwrap(), &AtomicBool::new(false))
                    .unwrap_err()
                    .to_string();
                assert!(
                    error.contains("installer environment"),
                    "{problem}: {error}"
                );
                assert!(!error.contains(temp.path().to_str().unwrap()));
                assert_eq!(fs::read(&old).unwrap(), b"old private install");
                assert_eq!(
                    resolve_executable(
                        OsStr::new("bash-language-server"),
                        &data,
                        spec("bash").unwrap()
                    ),
                    Some(old)
                );
                assert_no_staging(&data, "bash");
            }
        }

        #[test]
        fn unsafe_bin_targets_are_preserved_and_the_install_is_not_published() {
            let _guard = env_lock();
            let temp = tempfile::tempdir().unwrap();
            let _env = TestEnvironment::new(temp.path());
            let bin = fnm(&temp.path().join("fnm"), "default");
            let outside = temp.path().join("home/outside.js");
            write_file(&outside, SERVER.as_bytes(), Some(0o755)).unwrap();
            let npm = bin.join("npm");
            let mut script = fs::read_to_string(&npm).unwrap();
            script.push_str(
                "\n/bin/rm \"$root/node_modules/.bin/bash-language-server\"\n/bin/ln -s \"$HOME/outside.js\" \"$root/node_modules/.bin/bash-language-server\"\n",
            );
            fs::write(npm, script).unwrap();
            let data = temp.path().join("data");
            let error = install_language(&data, "bash").unwrap_err().to_string();
            assert!(error.contains("persistent npm language server launchers"));
            assert_eq!(fs::read_to_string(outside).unwrap(), SERVER);
            assert!(!install_dir(&data, spec("bash").unwrap()).exists());
            assert_no_staging(&data, "bash");
        }

        #[test]
        fn cancelling_runtime_discovery_kills_probe_descendants_and_cleans_staging() {
            let _guard = env_lock();
            let temp = tempfile::tempdir().unwrap();
            let _env = TestEnvironment::new(temp.path());
            let bin = fnm(&temp.path().join("fnm"), "default");
            fs::write(
                bin.join("node"),
                "#!/bin/sh\nprintf ready > \"$HOME/probe-ready\"\n( /bin/sleep 1; printf escaped > \"$HOME/escaped\" ) &\n/bin/sleep 10\n",
            )
            .unwrap();
            let cancel = std::sync::Arc::new(AtomicBool::new(false));
            let worker_cancel = cancel.clone();
            let data = temp.path().join("data");
            let worker_data = data.clone();
            let worker = std::thread::spawn(move || {
                install(
                    &worker_data,
                    spec("bash").unwrap(),
                    &Platform::current(),
                    &worker_cancel,
                )
            });
            let start = Instant::now();
            while !temp.path().join("home/probe-ready").exists() {
                assert!(start.elapsed() < Duration::from_secs(2));
                std::thread::sleep(Duration::from_millis(5));
            }
            cancel.store(true, Ordering::Relaxed);
            assert!(worker
                .join()
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("cancelled"));
            std::thread::sleep(Duration::from_millis(1200));
            assert!(!temp.path().join("home/escaped").exists());
            assert!(!install_dir(&data, spec("bash").unwrap()).exists());
            assert_no_staging(&data, "bash");
        }

        #[test]
        fn shared_package_bins_and_regular_files_all_survive_wrapping() {
            let _guard = env_lock();
            let temp = tempfile::tempdir().unwrap();
            let _env = TestEnvironment::new(temp.path());
            fnm(&temp.path().join("fnm"), "shared");
            let data = temp.path().join("data");
            let root = install_language(&data, "json").unwrap();
            for language in ["json", "html", "css"] {
                launch(
                    &installed_executable(&data, spec(language).unwrap()),
                    "shared",
                );
            }
            for name in [
                "vscode-eslint-language-server",
                "plain-command",
                "also-plain",
            ] {
                launch(&root.join("node_modules/.bin").join(name), "shared");
            }
            assert_eq!(fs::read_to_string(root.join(TARGET)).unwrap(), SERVER);
            assert_eq!(
                fs::read_to_string(root.join("node_modules/.bin/.robotou-original-plain-command"))
                    .unwrap(),
                SERVER
            );
            assert_no_staging(&data, "json");
        }
    }

    fn zip_file(name: &str, contents: &[u8]) -> Vec<u8> {
        let mut compressed = Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut compressed);
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(contents).unwrap();
            zip.finish().unwrap();
        }
        compressed.into_inner()
    }

    fn tar_gz_file(name: &str, contents: &[u8]) -> Vec<u8> {
        use flate2::write::GzEncoder;
        use flate2::Compression;

        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[100..108].copy_from_slice(b"0000755\0");
        header[124..136].copy_from_slice(format!("{:011o}\0", contents.len()).as_bytes());
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[148..156].fill(b' ');
        let checksum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
        header[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
        let mut tar = header.to_vec();
        tar.extend_from_slice(contents);
        tar.resize(tar.len().div_ceil(512) * 512, 0);
        tar.extend_from_slice(&[0; 1024]);
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&tar).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn every_release_pin_from_the_review_table_is_wired() {
        let cases = [
            (
                "rust",
                "linux",
                "x86_64",
                "rust-analyzer-x86_64-unknown-linux-gnu.gz",
                "d31e5f520870877b137d24ea24bc6764d4bc901758b95d84bbd2c5292da8bb9f",
            ),
            (
                "rust",
                "linux",
                "aarch64",
                "rust-analyzer-aarch64-unknown-linux-gnu.gz",
                "11f90183ce911c8f9485dd9edfefe56e8cba51fd5e92fef58b06f7c0ddaac174",
            ),
            (
                "rust",
                "macos",
                "x86_64",
                "rust-analyzer-x86_64-apple-darwin.gz",
                "18a5a622ff6f14b01660d82636b5ea8fd65347099c0dddd10cf6876589c043da",
            ),
            (
                "rust",
                "macos",
                "aarch64",
                "rust-analyzer-aarch64-apple-darwin.gz",
                "47d30cff7d3437433e55f182fa60f44a5a71ae7133c177617140a59202adf2ae",
            ),
            (
                "rust",
                "windows",
                "x86_64",
                "rust-analyzer-x86_64-pc-windows-msvc.zip",
                "d64c934956b50792f121edc8286c1995c8d54ab127de6c061b6e5ded99a18fe5",
            ),
            (
                "rust",
                "windows",
                "aarch64",
                "rust-analyzer-aarch64-pc-windows-msvc.zip",
                "ed287da3d07b72e8ae608b7f9998e2628ff3ac0beadbc8cc6aa6184ee9129f11",
            ),
            (
                "c",
                "linux",
                "x86_64",
                "clangd-linux-23.1.0.zip",
                "e53b1a96196095faedb7642cf64964f7fb9ad4a0c1f00dd2c172a3d9dcbafdfd",
            ),
            (
                "c",
                "macos",
                "x86_64",
                "clangd-mac-23.1.0.zip",
                "1082e6638223b785ca2daf0939f13afcd0bb95c84ee9a4bbaff4745365159253",
            ),
            (
                "c",
                "windows",
                "x86_64",
                "clangd-windows-23.1.0.zip",
                "23412a240756a162e7b98a282f36aa2a23a88db5ce16a0cbc4fef7253768c810",
            ),
            (
                "toml",
                "linux",
                "x86_64",
                "taplo-linux-x86_64.gz",
                "8fe196b894ccf9072f98d4e1013a180306e17d244830b03986ee5e8eabeb6156",
            ),
            (
                "toml",
                "linux",
                "aarch64",
                "taplo-linux-aarch64.gz",
                "033681d01eec8376c3fd38fa3703c79316f5e14bb013d859943b60a07bccdcc3",
            ),
            (
                "toml",
                "macos",
                "x86_64",
                "taplo-darwin-x86_64.gz",
                "898122cde3a0b1cd1cbc2d52d3624f23338218c91b5ddb71518236a4c2c10ef2",
            ),
            (
                "toml",
                "macos",
                "aarch64",
                "taplo-darwin-aarch64.gz",
                "713734314c3e71894b9e77513c5349835eefbd52908445a0d73b0c7dc469347d",
            ),
            (
                "toml",
                "windows",
                "x86_64",
                "taplo-windows-x86_64.zip",
                "1615eed140039bd58e7089109883b1c434de5d6de8f64a993e6e8c80ca57bdf9",
            ),
            (
                "toml",
                "windows",
                "aarch64",
                "taplo-windows-aarch64.zip",
                "65a50c5d3b78f6014e6bc6d64eb6dc1d4992bc236589c9bb29e5609fc3454674",
            ),
            (
                "markdown",
                "linux",
                "x86_64",
                "marksman-linux-x64",
                "be5098e8213219269c47fc0d916a66fa31ce0602ec967475c722260aabf26087",
            ),
            (
                "markdown",
                "linux",
                "aarch64",
                "marksman-linux-arm64",
                "db8e124527f7f8048e3e6c91821b9c52ef173d92c01e47d221bf1337afd962fb",
            ),
            (
                "markdown",
                "macos",
                "x86_64",
                "marksman-macos",
                "6a801c17b5ac0dba69787c5282b3b3bd416e66c96253fae098d311c6bbd1833b",
            ),
            (
                "markdown",
                "windows",
                "x86_64",
                "marksman.exe",
                "a6d05beb08ebe41b0a9f09c98a438540421436fa5531424c22e0bb1d22529705",
            ),
            (
                "lua",
                "linux",
                "x86_64",
                "lua-language-server-3.19.2-linux-x64.tar.gz",
                "93ad326b10f6c00911dd8c450fa098332dbd8f9f45d1052f5636a2d54479b947",
            ),
            (
                "lua",
                "linux",
                "aarch64",
                "lua-language-server-3.19.2-linux-arm64.tar.gz",
                "17b8e401a874440adeb649e5024c364f2bb9d15156c74a40e56d1ae9a1b2e4f2",
            ),
            (
                "lua",
                "macos",
                "x86_64",
                "lua-language-server-3.19.2-darwin-x64.tar.gz",
                "6f2174ece5ec63bcd9d5b22b2c902445c1cd9045fafe48c62602448ebf4c09cc",
            ),
            (
                "lua",
                "macos",
                "aarch64",
                "lua-language-server-3.19.2-darwin-arm64.tar.gz",
                "79149584320a23bd5fcd5bc31f47a1975acd8a4560a0e89036bb1016fa61687f",
            ),
            (
                "lua",
                "windows",
                "x86_64",
                "lua-language-server-3.19.2-win32-x64.zip",
                "4a3dc851b3b31e7b75a23f645d1ba4a2137579a55f5fa4edbb17a3e2a6254044",
            ),
            (
                "zig",
                "windows",
                "aarch64",
                "zls-aarch64-windows.zip",
                "98869d1d2e9532044a3bbb25be16a932041bdc2f422fe074cc499fd20d1b6f53",
            ),
        ];
        for (language, os, arch, name, digest) in cases {
            let asset = release_asset(spec(language).unwrap(), &Platform::new(os, arch)).unwrap();
            assert!(asset.url.ends_with(name), "{}", asset.url);
            assert_eq!(asset.sha256, digest);
        }
    }

    #[test]
    fn shared_installs_wait_recheck_and_cancel_independently() {
        let data = tempfile::tempdir().unwrap();
        let data = data.path();
        let platform = Platform::current();
        let python = spec("python").unwrap();
        let cancel = AtomicBool::new(false);
        let stopped = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let (ready, wait) = std::sync::mpsc::channel();
            let (release, blocked) = std::sync::mpsc::channel();
            let owner = scope.spawn(|| {
                install_once(data, python, &platform, &cancel, move || {
                    ready.send(()).unwrap();
                    blocked.recv().unwrap();
                    let launcher = installed_executable(data, python);
                    fs::create_dir_all(launcher.parent().unwrap())?;
                    fs::write(&launcher, b"fake")?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        fs::set_permissions(launcher, fs::Permissions::from_mode(0o755))?;
                    }
                    fs::write(install_dir(data, python).join(root::MARKER), python.server)?;
                    Ok(install_dir(data, python))
                })
            });
            wait.recv().unwrap();
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(80));
                stopped.store(true, Ordering::Relaxed);
            });
            let result = install_once(data, python, &platform, &stopped, || {
                panic!("bypassed lock")
            });
            // Release the owner even if an assertion fails.
            let other = scope.spawn(|| {
                install_once(data, python, &platform, &cancel, || {
                    panic!("installed twice")
                })
            });
            release.send(()).unwrap();
            assert!(result.unwrap_err().to_string().contains("cancel"));
            assert_eq!(
                owner.join().unwrap().unwrap(),
                other.join().unwrap().unwrap()
            );
            assert_eq!(
                install(data, python, &platform, &cancel).unwrap(),
                install_dir(data, python)
            );
        });
    }

    #[test]
    fn good_and_bad_release_checksums_leave_only_the_good_install() {
        let data = tempfile::tempdir().unwrap();
        let spec = InstallSpec {
            language: "test",
            server: "rust-analyzer",
            version: "2026-12-07",
            executable: "rust-analyzer",
            method: InstallMethod::Release,
        };
        let platform = Platform::new("windows", "x86_64");
        let bytes = zip_file("rust-analyzer.exe", b"server");
        let mut asset = release_asset(&spec, &platform).unwrap();
        asset.sha256 = sha(&bytes);
        verify_release(&bytes, &asset.sha256).unwrap();
        let staging = data.path().join("good");
        unpack_release(&asset, &bytes, &staging).unwrap();
        assert_eq!(
            fs::read(staging.join("rust-analyzer.exe")).unwrap(),
            b"server"
        );

        asset.sha256 = "00".repeat(32);
        assert!(verify_release(&bytes, &asset.sha256).is_err());
        assert!(!data.path().join("bad").exists());
    }

    #[test]
    fn release_downloads_larger_than_ten_mibibytes_stream_to_staging() {
        let bytes = vec![b'x'; 12 << 20];
        let expected = sha(&bytes);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0; 1024];
            let _ = std::io::Read::read(&mut stream, &mut request).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            )
            .unwrap();
            stream.write_all(&bytes).unwrap();
        });
        let asset = ReleaseAsset {
            url: format!("http://{address}/server"),
            sha256: expected,
            format: ReleaseFormat::Plain,
            executable: "server".into(),
            strip_prefix: None,
        };
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join("server.download");
        download_release(&asset, &staging).unwrap();
        assert_eq!(fs::metadata(staging).unwrap().len(), 12 << 20);
        server.join().unwrap();
    }

    #[test]
    fn tar_gz_releases_accept_harmless_current_directory_components() {
        let bytes = tar_gz_file("./bin/lua-language-server", b"lua server");
        let asset = ReleaseAsset {
            url: "local.tar.gz".into(),
            sha256: sha(&bytes),
            format: ReleaseFormat::TarGz,
            executable: "bin/lua-language-server".into(),
            strip_prefix: None,
        };
        let dir = tempfile::tempdir().unwrap();
        unpack_release(&asset, &bytes, dir.path()).unwrap();
        assert_eq!(
            fs::read(dir.path().join("bin/lua-language-server")).unwrap(),
            b"lua server"
        );
    }

    #[test]
    fn archives_refuse_paths_and_links_outside_the_staging_folder() {
        let bytes = zip_file("../server", b"bad");
        let asset = ReleaseAsset {
            url: "local.zip".into(),
            sha256: sha(&bytes),
            format: ReleaseFormat::Zip,
            executable: "server".into(),
            strip_prefix: None,
        };
        let dir = tempfile::tempdir().unwrap();
        assert!(unpack_release(&asset, &bytes, &dir.path().join("stage")).is_err());
        assert!(!dir.path().join("server").exists());
    }

    #[cfg(unix)]
    #[test]
    fn npm_and_go_use_existing_tools_go_stays_local_and_absent_tools_are_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let _guard = env_lock();
        let tools = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let _env = TestEnvironment::new(tools.path());
        fake_node(tools.path(), "path");
        let script = r#"#!/bin/sh
[ "$1" = --version ] && exit 0
kind=${0##*/}
case "$kind" in
  npm) while [ "$1" != "--prefix" ]; do shift; done; root=$2; shift 2; out="$root/node_modules/.bin/fake"; /bin/mkdir -p "$root"; echo "$@" > "$root/packages" ;;
  go) [ "$GOTOOLCHAIN" = local ] || exit 41; root=$GOBIN; out="$root/fake" ;;
esac
dir=${out%/*}
/bin/mkdir -p "$dir"
printf '#!/bin/sh\nexit 0\n' > "$out"
/bin/chmod +x "$out"
"#;
        for name in ["npm", "go"] {
            let path = tools.path().join(name);
            let script = if name == "npm" {
                script.replacen("#!/bin/sh", "#!/usr/bin/env node", 1)
            } else {
                script.to_string()
            };
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::env::set_var("PATH", tools.path());
        for (server, method) in [
            (
                "npm-test",
                InstallMethod::Npm {
                    package: "fake",
                    with: &["extra@2"],
                },
            ),
            (
                "go-test",
                InstallMethod::Go {
                    module: "example/fake",
                },
            ),
        ] {
            let spec = InstallSpec {
                language: "test",
                server,
                version: "1",
                executable: "fake",
                method,
            };
            let root = install_package(data.path(), &spec, &AtomicBool::new(false)).unwrap();
            assert!(root
                .join(executable_relative(&spec, &Platform::current()))
                .is_file());
            if server == "npm-test" {
                // The packages beside it are installed with it, and name its folder.
                assert_eq!(root, data.path().join("npm-test/1+extra-2"));
                let packages = fs::read_to_string(root.join("packages")).unwrap();
                assert_eq!(packages.trim(), "fake@1 extra@2");
            }
        }
        std::env::set_var("PATH", tools.path().join("minimal"));
        let spec = InstallSpec {
            language: "test",
            server: "refused",
            version: "1",
            executable: "fake",
            method: InstallMethod::Npm {
                package: "fake",
                with: &[],
            },
        };
        assert!(install_package(data.path(), &spec, &AtomicBool::new(false))
            .unwrap_err()
            .to_string()
            .contains("npm"));
    }

    #[cfg(unix)]
    #[test]
    fn a_non_executable_path_match_does_not_hide_a_later_executable() {
        use std::os::unix::fs::PermissionsExt as _;
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        fs::write(first.path().join("tool"), "no").unwrap();
        fs::write(second.path().join("tool"), "yes").unwrap();
        fs::set_permissions(
            second.path().join("tool"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let path = std::env::join_paths([first.path(), second.path()]).unwrap();
        assert_eq!(
            on_path_with(OsStr::new("tool"), &path, false, &[]),
            Some(second.path().join("tool"))
        );
    }

    #[test]
    fn windows_lookup_uses_pathext_order_and_ignores_the_unix_npm_shim() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("npm"), "unix shim").unwrap();
        fs::write(dir.path().join("npm.CMD"), "windows shim").unwrap();
        fs::write(dir.path().join("npm.EXE"), "exe").unwrap();
        let path = std::env::join_paths([dir.path()]).unwrap();
        assert_eq!(
            on_path_with(
                OsStr::new("npm"),
                &path,
                true,
                &[OsString::from(".CMD"), OsString::from(".EXE")]
            ),
            Some(dir.path().join("npm.CMD"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancelling_kills_installer_descendants_before_cleanup() {
        use std::os::unix::fs::PermissionsExt as _;
        let _guard = env_lock();
        let tools = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let _env = TestEnvironment::new(tools.path());
        fake_node(tools.path(), "path");
        let npm = tools.path().join("npm");
        fs::write(
            &npm,
            r#"#!/usr/bin/env node
[ "$1" = --version ] && exit 0
while [ "$1" != "--prefix" ]; do shift; done
root=$2
/bin/mkdir -p "$root"
printf ready > "$root/ready"
( /bin/sleep 1; /bin/mkdir -p "$root/node_modules/.bin"; printf escaped > "$root/node_modules/.bin/fake" ) &
/bin/sleep 10
"#,
        )
        .unwrap();
        fs::set_permissions(&npm, fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("PATH", tools.path());
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let data_path = data.path().to_path_buf();
        let spec = InstallSpec {
            language: "test",
            server: "cancelled",
            version: "1",
            executable: "fake",
            method: InstallMethod::Npm {
                package: "fake",
                with: &[],
            },
        };
        let worker = std::thread::spawn(move || install_package(&data_path, &spec, &worker_cancel));
        let start = Instant::now();
        loop {
            let ready = fs::read_dir(data.path().join("cancelled"))
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .any(|entry| entry.path().join("ready").is_file());
            if ready {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(5));
        }
        cancel.store(true, Ordering::Relaxed);
        assert!(worker.join().unwrap().is_err());
        std::thread::sleep(Duration::from_millis(1200));
        assert!(!install_dir(data.path(), &spec).exists());
        assert!(fs::read_dir(data.path().join("cancelled"))
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(true));
    }

    #[cfg(unix)]
    #[test]
    fn large_installer_stderr_is_drained_while_the_process_runs() {
        use std::os::unix::fs::PermissionsExt as _;
        let _guard = env_lock();
        let tools = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let _env = TestEnvironment::new(tools.path());
        fake_node(tools.path(), "path");
        let npm = tools.path().join("npm");
        fs::write(
            &npm,
            "#!/usr/bin/env node\n[ \"$1\" = --version ] && exit 0\ni=0; while [ $i -lt 20000 ]; do printf 'diagnostic line diagnostic line diagnostic line\\n' >&2; i=$((i+1)); done; exit 2\n",
        )
        .unwrap();
        fs::set_permissions(&npm, fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("PATH", tools.path());
        let spec = InstallSpec {
            language: "test",
            server: "loud",
            version: "1",
            executable: "fake",
            method: InstallMethod::Npm {
                package: "fake",
                with: &[],
            },
        };
        let start = Instant::now();
        let error = install_package(data.path(), &spec, &AtomicBool::new(false)).unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(error.to_string().contains("diagnostic"));
        assert!(error.to_string().len() <= STDERR_LIMIT + 100);
    }

    #[cfg(unix)]
    #[test]
    fn path_wins_over_robotous_install() {
        use std::os::unix::fs::PermissionsExt as _;
        let _guard = env_lock();
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let spec = InstallSpec {
            language: "test",
            server: "test-server",
            version: "1",
            executable: "test-server",
            method: InstallMethod::Go {
                module: "example/test",
            },
        };
        let path_copy = dir.path().join("test-server");
        fs::write(&path_copy, b"path").unwrap();
        fs::set_permissions(&path_copy, fs::Permissions::from_mode(0o755)).unwrap();
        let own = installed_executable(data.path(), &spec);
        fs::create_dir_all(own.parent().unwrap()).unwrap();
        fs::write(&own, b"own").unwrap();
        fs::set_permissions(&own, fs::Permissions::from_mode(0o755)).unwrap();
        let old = std::env::var_os("PATH");
        std::env::set_var("PATH", dir.path());
        assert_eq!(
            resolve_executable(OsStr::new("test-server"), data.path(), &spec),
            Some(path_copy)
        );
        match old {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
    }

    /// The TypeScript server cannot start without a TypeScript, which a project may not have:
    /// one is installed beside it, and an install made without it is not reused.
    #[test]
    fn the_typescript_server_is_installed_with_a_typescript() {
        for language in ["typescript", "javascript"] {
            let spec = spec(language).unwrap();
            assert!(
                matches!(spec.method, InstallMethod::Npm { with, .. } if with.iter().any(|p| p.starts_with("typescript@")))
            );
            assert_eq!(spec.folder(), "4.3.3+typescript-5.7.3");
        }
        assert_eq!(spec("python").unwrap().folder(), "1.1.396");
    }
}
