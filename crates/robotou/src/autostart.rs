//! Per-user login entries. Only an explicit settings save may change the OS.
use anyhow::{Context, Result};
use robotou_core::t;
use std::path::Path;

pub(crate) fn enabled(text: &str) -> Result<bool> {
    let table: toml::Table = text.parse()?;
    match table.get("desktop").and_then(|d| d.get("autostart")) {
        Some(value) => value
            .as_bool()
            .context(t!("desktop.autostart must be true or false")),
        None => Ok(false),
    }
}

pub(crate) fn apply(on: bool) -> Result<()> {
    let exe = std::env::current_exe()?;
    install(&exe, on).context(t!("Cannot change launch at login"))
}

#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn entry(path: &Path, body: &str, on: bool) -> Result<()> {
    use std::io::Write;
    let exists = path.try_exists()?;
    if exists {
        let text = std::fs::read_to_string(path)?;
        anyhow::ensure!(
            text.contains("Robotou managed login entry"),
            "{}",
            t!("Login entry belongs to another application")
        );
    }
    if on {
        let dir = path.parent().context("missing startup directory")?;
        std::fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(body.as_bytes())?;
        if exists {
            file.persist(path)?;
        } else {
            file.persist_noclobber(path)?;
        }
    } else if exists {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn desktop_entry(exe: &str) -> String {
    let arg = exe
        .replace('\\', r"\\")
        .replace(['\n', '\r'], "")
        .replace('%', "%%")
        .replace('"', r#"\""#)
        .replace('$', r"\$")
        .replace('`', r"\`")
        .replace('\\', r"\\");
    format!("[Desktop Entry]\n# Robotou managed login entry\nType=Application\nName=Robotou\nExec=\"{arg}\" --wait\nTerminal=false\n")
}

#[cfg(any(target_os = "macos", test))]
fn agent(exe: &str) -> String {
    let arg = exe
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- Robotou managed login entry -->
<plist version="1.0"><dict>
<key>Label</key><string>com.12tall.robotou</string>
<key>ProgramArguments</key><array><string>{arg}</string><string>--wait</string></array>
<key>RunAtLoad</key><true/>
</dict></plist>
"#
    )
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn install(exe: &Path, on: bool) -> Result<()> {
    let dirs = directories::BaseDirs::new().context("missing home directory")?;
    let exe = exe
        .to_str()
        .filter(|s| !s.chars().any(char::is_control))
        .context("invalid executable path")?;
    #[cfg(target_os = "linux")]
    let (path, body) = (
        dirs.config_dir().join("autostart/robotou-login.desktop"),
        desktop_entry(exe),
    );
    #[cfg(target_os = "macos")]
    let (path, body) = (
        dirs.home_dir()
            .join("Library/LaunchAgents/com.12tall.robotou.plist"),
        agent(exe),
    );
    entry(&path, &body, on)
}

#[cfg(windows)]
fn install(exe: &Path, on: bool) -> Result<()> {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};
    const VALUE: &str = "Robotou";
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER)
        .create_subkey(r"Software\Microsoft\Windows\CurrentVersion\Run")?;
    let path = exe.to_str().context("invalid executable path")?;
    let command = format!("\"{path}\" --wait");
    match key.get_value::<String, _>(VALUE) {
        Ok(current) => anyhow::ensure!(
            current == command,
            "{}",
            t!("Login entry belongs to another application")
        ),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
        Err(err) => return Err(err.into()),
    }
    if on {
        key.set_value(VALUE, &command)?;
    } else if let Err(err) = key.delete_value(VALUE) {
        if err.kind() != std::io::ErrorKind::NotFound {
            return Err(err.into());
        }
    }
    Ok(())
}
#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn install(_: &Path, _: bool) -> Result<()> {
    anyhow::bail!("unsupported platform")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn login_files_are_opt_in_and_private_to_the_application() {
        assert!(!enabled("").unwrap());
        assert!(enabled("[desktop]\nautostart=true").unwrap());
        assert!(enabled("[desktop]\nautostart=1").is_err());
        let file = tempfile::tempdir().unwrap();
        let path = file.path().join("autostart/robotou.desktop");
        let body = desktop_entry("/home/A B/50%/robotou");
        assert!(body.contains("Exec=\"/home/A B/50%%/robotou\" --wait"));
        assert!(agent("/a&b/<x>").contains("/a&amp;b/&lt;x&gt;"));
        entry(&path, &body, true).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        entry(&path, &body, false).unwrap();
        assert!(!path.exists());
        std::fs::write(&path, "unmanaged").unwrap();
        assert!(entry(&path, &body, false).is_err());
        assert!(entry(&path, &body, true).is_err());
    }
}
