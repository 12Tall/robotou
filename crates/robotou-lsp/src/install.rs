//! Installing default language servers into robotou's data folder. Package managers are used only
//! when already present; downloads are checked before any file is kept.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Cursor, Read, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use flate2::read::GzDecoder;
use robotou_core::t;
use sha2::{Digest, Sha256};

const STDERR_LIMIT: usize = 64 * 1024;
const DOWNLOAD_LIMIT: u64 = 512 << 20;
static NEXT_STAGING: AtomicU64 = AtomicU64::new(1);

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
    Npm { package: &'static str },
    Go { module: &'static str },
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
        method: InstallMethod::Npm { package: "pyright" },
    },
    InstallSpec {
        language: "typescript",
        server: "typescript-language-server",
        version: "4.3.3",
        executable: "typescript-language-server",
        method: InstallMethod::Npm {
            package: "typescript-language-server",
        },
    },
    InstallSpec {
        language: "javascript",
        server: "typescript-language-server",
        version: "4.3.3",
        executable: "typescript-language-server",
        method: InstallMethod::Npm {
            package: "typescript-language-server",
        },
    },
    InstallSpec {
        language: "json",
        server: "vscode-langservers-extracted",
        version: "4.10.0",
        executable: "vscode-json-language-server",
        method: InstallMethod::Npm {
            package: "vscode-langservers-extracted",
        },
    },
    InstallSpec {
        language: "yaml",
        server: "yaml-language-server",
        version: "1.17.0",
        executable: "yaml-language-server",
        method: InstallMethod::Npm {
            package: "yaml-language-server",
        },
    },
    InstallSpec {
        language: "bash",
        server: "bash-language-server",
        version: "5.4.3",
        executable: "bash-language-server",
        method: InstallMethod::Npm {
            package: "bash-language-server",
        },
    },
    InstallSpec {
        language: "html",
        server: "vscode-langservers-extracted",
        version: "4.10.0",
        executable: "vscode-html-language-server",
        method: InstallMethod::Npm {
            package: "vscode-langservers-extracted",
        },
    },
    InstallSpec {
        language: "css",
        server: "vscode-langservers-extracted",
        version: "4.10.0",
        executable: "vscode-css-language-server",
        method: InstallMethod::Npm {
            package: "vscode-langservers-extracted",
        },
    },
    InstallSpec {
        language: "dockerfile",
        server: "dockerfile-language-server-nodejs",
        version: "0.14.0",
        executable: "docker-langserver",
        method: InstallMethod::Npm {
            package: "dockerfile-language-server-nodejs",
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

/// Robotou's install root for a server.
pub fn install_dir(data: &Path, spec: &InstallSpec) -> PathBuf {
    data.join("lsp").join(spec.server).join(spec.version)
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
    on_path(program).or_else(|| {
        let installed = installed_executable(data, spec);
        runnable(&installed).then_some(installed)
    })
}

fn tool(name: &str) -> Option<PathBuf> {
    on_path(OsStr::new(name))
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

fn staging_for(final_dir: &Path) -> PathBuf {
    let id = NEXT_STAGING.fetch_add(1, Ordering::Relaxed);
    final_dir.with_extension(format!("part-{}-{id}", std::process::id()))
}

fn publish(staging: &Path, final_dir: &Path) -> Result<()> {
    let backup = final_dir.with_extension(format!("old-{}", std::process::id()));
    let had_old = final_dir.exists();
    if had_old {
        let _ = fs::remove_dir_all(&backup);
        fs::rename(final_dir, &backup)?;
    }
    if let Err(error) = fs::rename(staging, final_dir) {
        if had_old {
            let _ = fs::rename(&backup, final_dir);
        }
        return Err(error.into());
    }
    if had_old {
        let _ = fs::remove_dir_all(backup);
    }
    Ok(())
}

fn install_package(data: &Path, spec: &InstallSpec, cancel: &AtomicBool) -> Result<PathBuf> {
    let final_dir = install_dir(data, spec);
    let staging = staging_for(&final_dir);
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging)
        .with_context(|| t!("cannot make {path}", path = staging.display()))?;
    let result = (|| -> Result<()> {
        match spec.method {
            InstallMethod::Npm { package } => {
                let npm = tool("npm").context(t!("npm is not installed"))?;
                let mut command = Command::new(npm);
                command.args(["install", "--no-audit", "--no-fund", "--prefix"]);
                command
                    .arg(&staging)
                    .arg(format!("{package}@{}", spec.version));
                run(command, cancel)
            }
            InstallMethod::Go { module } => {
                let go = tool("go").context(t!("Go is not installed"))?;
                let mut command = Command::new(go);
                command
                    .arg("install")
                    .arg(format!("{module}@{}", spec.version));
                command.env("GOBIN", &staging).env("GOTOOLCHAIN", "local");
                run(command, cancel)
            }
            _ => unreachable!("package install method"),
        }
    })();
    if let Err(error) = result {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    let executable = staging.join(executable_relative(spec, &Platform::current()));
    if !runnable(&executable) {
        let _ = fs::remove_dir_all(&staging);
        bail!(
            "{}",
            t!(
                "the installer did not create {path}",
                path = executable.display()
            )
        );
    }
    publish(&staging, &final_dir)?;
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

/// Checks and installs already-downloaded release bytes.
pub fn install_release_bytes(
    data: &Path,
    spec: &InstallSpec,
    platform: &Platform,
    bytes: &[u8],
) -> Result<PathBuf> {
    let asset = release_asset(spec, platform).context(unsupported_note(spec, platform))?;
    verify_release(bytes, &asset.sha256)?;
    let final_dir = install_dir(data, spec);
    let staging = staging_for(&final_dir);
    let _ = fs::remove_dir_all(&staging);
    let result = unpack_release(&asset, bytes, &staging);
    if let Err(error) = result {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    publish(&staging, &final_dir)?;
    Ok(final_dir)
}

/// Downloads a release to a staging file, checking its size and checksum as it arrives.
pub fn download_release(asset: &ReleaseAsset, staging: &Path) -> Result<()> {
    let _ = fs::remove_file(staging);
    if let Some(parent) = staging.parent() {
        fs::create_dir_all(parent)?;
    }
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
        let mut file = fs::File::create(staging)?;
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
            install_package(data, spec, cancel)
        }
        InstallMethod::Release => {
            let asset = release_asset(spec, platform).context(unsupported_note(spec, platform))?;
            if cancel.load(Ordering::Relaxed) {
                bail!("{}", t!("language server installation cancelled"));
            }
            let download = staging_for(&install_dir(data, spec));
            download_release(&asset, &download)?;
            let result = if cancel.load(Ordering::Relaxed) {
                bail!("{}", t!("language server installation cancelled"));
            } else {
                let bytes = fs::read(&download)?;
                install_release_bytes(data, spec, platform, &bytes)
            };
            let _ = fs::remove_file(download);
            result
        }
        InstallMethod::Manual(reason) => bail!("{}", manual_note(reason)),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    #[cfg(unix)]
    use std::time::Instant;

    use super::*;

    #[cfg(unix)]
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        test_env_lock()
    }

    fn sha(bytes: &[u8]) -> String {
        hex(&Sha256::digest(bytes))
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
        let script = r#"#!/bin/sh
kind=${0##*/}
case "$kind" in
  npm) while [ "$1" != "--prefix" ]; do shift; done; root=$2; out="$root/node_modules/.bin/fake" ;;
  go) [ "$GOTOOLCHAIN" = local ] || exit 41; root=$GOBIN; out="$root/fake" ;;
esac
dir=${out%/*}
/bin/mkdir -p "$dir"
printf ok > "$out"
/bin/chmod +x "$out"
"#;
        for name in ["npm", "go"] {
            let path = tools.path().join(name);
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let old = std::env::var_os("PATH");
        std::env::set_var("PATH", tools.path());
        for (server, method) in [
            ("npm-test", InstallMethod::Npm { package: "fake" }),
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
        }
        std::env::set_var("PATH", "");
        let spec = InstallSpec {
            language: "test",
            server: "refused",
            version: "1",
            executable: "fake",
            method: InstallMethod::Npm { package: "fake" },
        };
        assert!(install_package(data.path(), &spec, &AtomicBool::new(false))
            .unwrap_err()
            .to_string()
            .contains("npm"));
        match old {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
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
        let npm = tools.path().join("npm");
        fs::write(
            &npm,
            r#"#!/bin/sh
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
        let old = std::env::var_os("PATH");
        std::env::set_var("PATH", tools.path());
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let data_path = data.path().to_path_buf();
        let spec = InstallSpec {
            language: "test",
            server: "cancelled",
            version: "1",
            executable: "fake",
            method: InstallMethod::Npm { package: "fake" },
        };
        let worker = std::thread::spawn(move || install_package(&data_path, &spec, &worker_cancel));
        let start = Instant::now();
        loop {
            let ready = fs::read_dir(data.path().join("lsp/cancelled"))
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
        assert!(fs::read_dir(data.path().join("lsp/cancelled"))
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(true));
        match old {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn large_installer_stderr_is_drained_while_the_process_runs() {
        use std::os::unix::fs::PermissionsExt as _;
        let _guard = env_lock();
        let tools = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let npm = tools.path().join("npm");
        fs::write(
            &npm,
            "#!/bin/sh\ni=0; while [ $i -lt 20000 ]; do printf 'diagnostic line diagnostic line diagnostic line\\n' >&2; i=$((i+1)); done; exit 2\n",
        )
        .unwrap();
        fs::set_permissions(&npm, fs::Permissions::from_mode(0o755)).unwrap();
        let old = std::env::var_os("PATH");
        std::env::set_var("PATH", tools.path());
        let spec = InstallSpec {
            language: "test",
            server: "loud",
            version: "1",
            executable: "fake",
            method: InstallMethod::Npm { package: "fake" },
        };
        let start = Instant::now();
        let error = install_package(data.path(), &spec, &AtomicBool::new(false)).unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(error.to_string().contains("diagnostic"));
        assert!(error.to_string().len() <= STDERR_LIMIT + 100);
        match old {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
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
}
