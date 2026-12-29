//! The machine the server runs on, for [`crate::proto::Op::Info`] and `Which`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::proto::HostInfo;

/// The programs robotou looks for on every host.
const TOOLS: &[&str] = &["git", "gdb"];

/// This machine.
pub fn info() -> HostInfo {
    let mut tools = which_all(TOOLS);
    // A remote workspace needs the host executable, even for a private SSH installation.
    if let Some(path) = std::env::current_exe()
        .ok()
        .and_then(|p| p.into_os_string().into_string().ok())
    {
        tools.insert("robotou-jx-lsp".into(), path);
    }
    HostInfo {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        home: home()
            .map(|h| h.to_string_lossy().into_owned())
            .unwrap_or_default(),
        shell: crate::daemon::default_shell(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        tools,
        now: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
        lsp_root: Some(
            robotou_lsp::install::host_root()
                .ok()
                .and_then(|path| path.into_os_string().into_string().ok())
                .unwrap_or_default(),
        ),
        data_dir: robotou_core::config::data_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default(),
    }
}

fn home() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// Where each of `names` is on the `PATH`, for those found.
pub fn which_all(names: &[impl AsRef<str>]) -> BTreeMap<String, String> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let exts = extensions();
    names
        .iter()
        .filter_map(|name| {
            let name = name.as_ref();
            let found = which_in(name, &path, &exts)?;
            Some((name.to_string(), found.to_string_lossy().into_owned()))
        })
        .collect()
}

/// The endings a program may have: `PATHEXT` on Windows, none elsewhere.
fn extensions() -> Vec<String> {
    if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(str::to_string)
            .collect()
    } else {
        Vec::new()
    }
}

/// `name` in the folders of `path`, as a shell would find it. A name with a folder in it is
/// not looked up.
fn which_in(name: &str, path: &std::ffi::OsStr, exts: &[String]) -> Option<PathBuf> {
    if name.is_empty() || name.contains(['/', '\\']) {
        return None;
    }
    std::env::split_paths(path).find_map(|dir| {
        let plain = dir.join(name);
        if exts.is_empty()
            || exts.iter().any(|ext| {
                name.to_ascii_lowercase()
                    .ends_with(&ext.to_ascii_lowercase())
            })
        {
            return runnable(&plain).then_some(plain);
        }
        exts.iter()
            .map(|ext| dir.join(format!("{name}{ext}")))
            .find(|candidate| runnable(candidate))
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_are_found_on_the_path_as_a_shell_finds_them() {
        let dir = tempfile::tempdir().unwrap();
        let (name, file) = if cfg!(windows) {
            ("tool", dir.path().join("tool.EXE"))
        } else {
            ("tool", dir.path().join("tool"))
        };
        std::fs::write(&file, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = std::env::join_paths([dir.path()]).unwrap();
        let exts = if cfg!(windows) {
            vec![".EXE".to_string()]
        } else {
            Vec::new()
        };
        assert_eq!(which_in(name, &path, &exts), Some(file));
        assert_eq!(which_in("missing", &path, &exts), None);
        assert_eq!(
            which_in("a/tool", &path, &exts),
            None,
            "a path is not looked up"
        );
    }

    #[test]
    fn windows_path_lookup_skips_an_extensionless_npm_shim_for_cmd() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("pyright-langserver");
        let cmd = dir.path().join("pyright-langserver.CMD");
        std::fs::write(&shim, "").unwrap();
        std::fs::write(&cmd, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&cmd, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = std::env::join_paths([dir.path()]).unwrap();
        let exts = [".EXE", ".CMD"].map(String::from);

        assert_eq!(which_in("pyright-langserver", &path, &exts), Some(cmd));
    }

    #[test]
    fn info_names_this_machine() {
        let info = info();
        assert_eq!(info.os, std::env::consts::OS);
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
        assert!(!info.shell.is_empty());
    }
}
