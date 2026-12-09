use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};

use robotou_core::t;
use tempfile::TempDir;

use super::hosts::ReadFile;
use super::kinds::extension;
use super::FILE_LIMIT;

fn allowed_extension(path: &Path) -> bool {
    matches!(
        extension(path).as_str(),
        "pdf"
            | "docx"
            | "doc"
            | "odt"
            | "rtf"
            | "xlsx"
            | "xls"
            | "ods"
            | "pptx"
            | "ppt"
            | "odp"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "bmp"
            | "webp"
            | "ico"
            | "tiff"
            | "tif"
            | "heic"
            | "avif"
            | "mp3"
            | "wav"
            | "flac"
            | "ogg"
            | "m4a"
            | "aac"
            | "mp4"
            | "m4v"
            | "mov"
            | "avi"
            | "mkv"
            | "webm"
            | "txt"
            | "text"
            | "md"
            | "markdown"
            | "csv"
    )
}

fn program_header(bytes: &[u8]) -> bool {
    bytes.starts_with(b"#!")
        || bytes.starts_with(b"MZ")
        || bytes.starts_with(b"\x7fELF")
        || bytes.starts_with(&[0xfe, 0xed, 0xfa, 0xce])
        || bytes.starts_with(&[0xfe, 0xed, 0xfa, 0xcf])
        || bytes.starts_with(&[0xce, 0xfa, 0xed, 0xfe])
        || bytes.starts_with(&[0xcf, 0xfa, 0xed, 0xfe])
}

#[cfg(unix)]
fn executable_program(path: &Path, bytes: &[u8]) -> bool {
    use std::os::unix::fs::PermissionsExt;

    std::fs::metadata(path)
        .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
        && program_header(bytes)
}

#[cfg(not(unix))]
fn executable_program(_path: &Path, _bytes: &[u8]) -> bool {
    false
}

pub fn refuses_outside(path: &Path) -> bool {
    if !allowed_extension(path) {
        return true;
    }
    let mut bytes = Vec::new();
    if let Ok(file) = std::fs::File::open(path) {
        let _ = file.take(16).read_to_end(&mut bytes);
    }
    executable_program(path, &bytes)
}

fn refusal(path: &Path) -> String {
    t!(
        "Refusing to open {path} outside; use file preview instead.",
        path = path.display()
    )
}

fn desktop_opener(path: &Path) -> Result<Command, String> {
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return Err(t!(
                "No desktop is reachable here; use file preview or download the file."
            ));
        }
        let mut command = Command::new("xdg-open");
        command.arg(path);
        Ok(command)
    }
    #[cfg(target_os = "macos")]
    {
        if std::env::var_os("SSH_CONNECTION").is_some() {
            return Err(t!(
                "No desktop is reachable here; use file preview or download the file."
            ));
        }
        let mut command = Command::new("open");
        command.arg(path);
        Ok(command)
    }
    #[cfg(windows)]
    {
        if std::env::var_os("SSH_CONNECTION").is_some() {
            return Err(t!(
                "No desktop is reachable here; use file preview or download the file."
            ));
        }
        let mut command = Command::new("explorer.exe");
        command.arg(path);
        Ok(command)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = path;
        Err(t!(
            "No desktop is reachable here; use file preview or download the file."
        ))
    }
}

pub struct OutsideJob {
    pub rx: Receiver<Result<(String, Option<TempDir>), String>>,
}

pub fn open_outside(path: PathBuf, read: Option<ReadFile>) -> OutsideJob {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        if refuses_outside(&path) {
            let _ = tx.send(Err(refusal(&path)));
            return;
        }
        let (opened, keep, copied) = match read {
            None => (path, None, false),
            Some(read) => {
                let dir = match tempfile::Builder::new().prefix("robotou-open-").tempdir() {
                    Ok(dir) => dir,
                    Err(e) => {
                        let _ = tx.send(Err(e.to_string()));
                        return;
                    }
                };
                let target = dir.path().join(path.file_name().unwrap_or_default());
                let bytes = match read(FILE_LIMIT) {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        let _ = tx.send(Err(e.to_string()));
                        return;
                    }
                };
                if program_header(&bytes[..bytes.len().min(16)]) {
                    let _ = tx.send(Err(refusal(&path)));
                    return;
                }
                if let Err(e) = std::fs::write(&target, bytes) {
                    let _ = tx.send(Err(e.to_string()));
                    return;
                }
                if let Ok(metadata) = std::fs::metadata(&target) {
                    let mut permissions = metadata.permissions();
                    permissions.set_readonly(true);
                    let _ = std::fs::set_permissions(&target, permissions);
                }
                (target, Some(dir), true)
            }
        };
        let mut command = match desktop_opener(&opened) {
            Ok(command) => command,
            Err(why) => {
                let _ = tx.send(Err(why));
                return;
            }
        };
        match command.spawn() {
            Ok(_) => {
                let message = if copied {
                    t!("Opened a read-only copy in the desktop program.")
                } else {
                    t!("Opened in the desktop program.")
                };
                let _ = tx.send(Ok((message, keep)));
            }
            Err(e) => {
                let _ = tx.send(Err(t!(
                    "cannot open {path}: {e}",
                    path = opened.display(),
                    e
                )));
            }
        }
    });
    OutsideJob { rx }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outside_opening_uses_a_conservative_allowlist() {
        for name in [
            "x.exe",
            "x.BAT",
            "x.desktop",
            "x.sh",
            "x.command",
            "x.app",
            "x.jar",
            "x.html",
            "x.svg",
            "x.unknown",
            "x.docm",
            "x.xlsm",
            "x.pptm",
        ] {
            assert!(refuses_outside(Path::new(name)), "{name}");
        }
        for name in [
            "x.pdf", "x.odt", "x.png", "x.mp3", "x.mp4", "x.txt", "x.md", "x.csv",
        ] {
            assert!(!refuses_outside(Path::new(name)), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn executable_text_with_a_program_header_is_refused() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("looks-safe.txt");
        std::fs::write(&path, "#!/bin/sh\necho bad\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(refuses_outside(&path));
    }
}
