//! Download only an official release archive. The expected digest comes from
//! the client's release lookup, never from a checksum fetched by the host.
use super::{sh_command, Host};
use crate::windows::{cmd_call, cmd_quote, native_path};
use std::sync::atomic::Ordering;

fn member(url: &str, windows: bool) -> Option<&'static str> {
    let (tag, asset) = url
        .strip_prefix("https://github.com/12Tall/robotou/releases/download/")?
        .split_once('/')?;
    let parts: Vec<_> = tag.strip_prefix('v')?.split('.').collect();
    if parts.len() != 3
        || !parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    match (windows, asset) {
        (false, "robotou-x86_64-unknown-linux-musl.tar.gz") => {
            Some("robotou-x86_64-unknown-linux-musl/robotou")
        }
        (false, "robotou-aarch64-unknown-linux-musl.tar.gz") => {
            Some("robotou-aarch64-unknown-linux-musl/robotou")
        }
        (true, "robotou-x86_64-pc-windows-msvc.zip") => {
            Some("robotou-x86_64-pc-windows-msvc/robotou.exe")
        }
        _ => None,
    }
}

impl Host<'_> {
    pub(super) fn download(
        &self,
        archive: &str,
        temp: &str,
        url: &str,
        sha256: &str,
    ) -> Result<(), String> {
        let entry =
            member(url, self.windows).ok_or_else(|| "unsupported server package".to_owned())?;
        let (download, extract) = if self.windows {
            let path = native_path(archive);
            let download = cmd_call(
                "curl.exe",
                &[
                    "-q",
                    "-fsSL",
                    "--proto",
                    "=https",
                    "--connect-timeout",
                    "5",
                    "--max-time",
                    "30",
                    "-o",
                    &path,
                    url,
                ],
            );
            let extract = format!(
                "{} > {}",
                cmd_call("tar.exe", &["-xOf", &path, entry]),
                cmd_quote(&native_path(temp))
            );
            (download, extract)
        } else {
            let get = r#"umask 077
if command -v curl >/dev/null 2>&1; then
    exec curl -q -fsSL --proto '=https' --connect-timeout 5 --max-time 30 -o "$1" "$2"
else
    exec wget -q -T 10 -t 1 -O "$1" "$2"
fi"#;
            let unpack = r#"umask 077; exec tar -xzOf "$1" "$2" > "$3""#;
            (
                sh_command(&["sh", "-c", get, "sh", archive, url]),
                sh_command(&["sh", "-c", unpack, "sh", archive, entry, temp]),
            )
        };
        let run = |line: &str| {
            if self.cancel.load(Ordering::Relaxed) {
                return Err("cancelled".to_owned());
            }
            let out = self.run(line)?;
            if out.status == Some(0) {
                Ok(())
            } else {
                Err(out.stderr)
            }
        };
        run(&download)?;
        self.check_digest(archive, sha256)?;
        run(&extract)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepts_only_supported_packages_from_a_stable_release() {
        let root = "https://github.com/12Tall/robotou/releases/download/v0.10.3";
        let linux = format!("{root}/robotou-aarch64-unknown-linux-musl.tar.gz");
        let win = format!("{root}/robotou-x86_64-pc-windows-msvc.zip");
        assert!(member(&win, true).unwrap().ends_with("/robotou.exe"));
        assert!(member(&linux, false).unwrap().ends_with("/robotou"));
        assert!(member(&linux, true).is_none());
        assert!(member(&win.replace("github.com", "example.org"), true).is_none());
        assert!(member(&win.replace("v0.10.3", "v1.0.0&other"), true).is_none());
    }
}
