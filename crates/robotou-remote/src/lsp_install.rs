//! Installing a language server on a remote workspace's host.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use robotou_core::t;
use robotou_lsp::install::{self, InstallMethod, Platform, ReleaseAsset};
use robotou_server::proto::{HostInfo, Op, WriteBase, CAN_LSP_INSTALL};

use crate::HostLink;

type Downloaded = Result<(ReleaseAsset, Vec<u8>), String>;

// Different SSH clients can have identical process IDs and counters on the same host.
fn request_id() -> io::Result<String> {
    let mut bytes = [0; 16];
    getrandom::getrandom(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(format!("{:032x}", u128::from_le_bytes(bytes)))
}

// A fallback upload shares its unique nonce with the install RPC, so
// the daemon can dispose of a failed transfer without guessing its owner.
struct Upload<'a> {
    path: &'a str,
    nonce: &'a str,
}

trait InstallHost {
    fn info(&self) -> io::Result<HostInfo>;
    fn can_install(&self) -> bool;
    fn install(
        &self,
        language: &str,
        source: Option<Upload<'_>>,
        cancel: &AtomicBool,
    ) -> io::Result<String>;
    fn mkdir(&self, path: &str) -> io::Result<()>;
    fn write(&self, path: &str, bytes: &[u8]) -> io::Result<()>;
    fn read(&self, path: &str) -> io::Result<Vec<u8>>;
    fn rename(&self, from: &str, to: &str) -> io::Result<()>;
    fn make_executable(&self, path: &str, windows: bool) -> io::Result<()>;
}

struct LinkedHost<'a> {
    link: &'a HostLink,
}

impl InstallHost for LinkedHost<'_> {
    fn info(&self) -> io::Result<HostInfo> {
        self.link.with(|client| client.info())
    }

    fn can_install(&self) -> bool {
        self.link
            .with(|client| Ok(client.can(CAN_LSP_INSTALL)))
            .unwrap_or(false)
    }

    fn install(
        &self,
        language: &str,
        source: Option<Upload<'_>>,
        cancel: &AtomicBool,
    ) -> io::Result<String> {
        let (client, _) = self.link.client()?;
        let token = match &source {
            Some(upload) => upload.nonce.to_owned(),
            None => request_id()?,
        };
        let request = client.clone();
        let language = language.to_string();
        let source = source.map(|upload| upload.path.to_owned());
        let request_token = token.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = request
                .request(Op::LspInstall {
                    language,
                    token: request_token,
                    source,
                })
                .and_then(|value| serde_json::from_value(value).map_err(io::Error::other));
            let _ = tx.send(result);
        });
        loop {
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(result) => return result,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "the server went",
                    ))
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            }
            if cancel.load(Ordering::Relaxed) {
                let _ = client.request(Op::LspCancel {
                    token: token.clone(),
                });
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
        }
    }

    fn mkdir(&self, path: &str) -> io::Result<()> {
        self.link.with_once(|client| match client.fs_mkdir(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error),
        })
    }

    fn write(&self, path: &str, bytes: &[u8]) -> io::Result<()> {
        self.link.with_once(|client| {
            client
                .fs_write(path, WriteBase::New, bytes)?
                .map(drop)
                .map_err(io::Error::other)
        })
    }

    fn read(&self, path: &str) -> io::Result<Vec<u8>> {
        self.link
            .with(|client| client.fs_read(path, 128 << 20).map(|(bytes, _)| bytes))
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.link.with_once(|client| client.fs_rename(from, to))
    }

    fn make_executable(&self, path: &str, windows: bool) -> io::Result<()> {
        if windows {
            return Ok(());
        }
        self.link.with_once(|client| {
            let ran = client.run(
                &["/bin/chmod".into(), "+x".into(), path.into()],
                "/",
                &BTreeMap::new(),
                &[],
                Duration::from_secs(10),
            )?;
            if ran.code == Some(0) {
                Ok(())
            } else {
                Err(io::Error::other(t!(
                    "could not make the server executable on the host"
                )))
            }
        })
    }
}

fn separator(windows: bool) -> char {
    if windows {
        '\\'
    } else {
        '/'
    }
}

fn join(root: &str, part: &str, windows: bool) -> String {
    let separator = separator(windows);
    format!(
        "{}{separator}{}",
        root.trim_end_matches(['/', '\\']),
        part.trim_start_matches(['/', '\\'])
            .replace(['/', '\\'], &separator.to_string())
    )
}

fn parent(path: &str) -> Option<&str> {
    path.rfind(['/', '\\']).map(|at| &path[..at])
}

fn fallback_data_dir(info: &HostInfo) -> String {
    if !info.data_dir.is_empty() {
        return info.data_dir.clone();
    }
    match info.os.as_str() {
        "windows" => join(&info.home, "AppData/Roaming/robotou", true),
        "macos" => join(&info.home, "Library/Application Support/robotou", false),
        _ => join(&info.home, ".local/share/robotou", false),
    }
}

fn mkdir_all(host: &dyn InstallHost, path: &str, windows: bool) -> io::Result<()> {
    let mut current = String::new();
    let drive = windows && path.as_bytes().get(1) == Some(&b':');
    for (index, part) in path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .enumerate()
    {
        if index == 0 && drive {
            current.push_str(part);
            continue;
        }
        if current.is_empty() && path.starts_with('/') {
            current.push('/');
        } else if !current.is_empty() && !current.ends_with(['/', '\\']) {
            current.push(separator(windows));
        }
        current.push_str(part);
        host.mkdir(&current)?;
    }
    Ok(())
}

fn absolute_on_host(path: &str, windows: bool) -> bool {
    path.starts_with('/')
        || (windows
            && (path.starts_with('\\') || path.as_bytes().get(1).is_some_and(|byte| *byte == b':')))
}

fn command_path(workspace: &str, command: &str, windows: bool) -> String {
    if absolute_on_host(command, windows) {
        command.to_string()
    } else {
        join(workspace, command, windows)
    }
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// The files an explicit command path may start: Windows starts `C:/tools/x` as
/// `C:/tools/x.exe`, so a name without an extension also counts with the launchable ones.
fn explicit_candidates(path: &str, windows: bool) -> Vec<String> {
    let mut candidates = vec![path.to_string()];
    if windows && !basename(path).contains('.') {
        candidates.extend([".exe", ".cmd", ".bat", ".com"].map(|ext| format!("{path}{ext}")));
    }
    candidates
}

fn windows_lookup_is_launchable(command: &str, found: &str) -> bool {
    let command = basename(command);
    let found = basename(found);
    !command.eq_ignore_ascii_case(found) || command.rsplit_once('.').is_some()
}

/// Finds a configured language server on the host, preferring its PATH to robotou's copy.
pub fn resolve_on_host(
    link: &HostLink,
    workspace: &str,
    language: &str,
    command: &str,
    private: bool,
) -> io::Result<Option<String>> {
    let workspace = crate::server_files::host_root(workspace);
    link.with(|client| {
        let info = client.info()?;
        let platform = Platform::new(&info.os, &info.arch);
        if command.contains(['/', '\\']) {
            let path = command_path(&workspace, command, platform.windows());
            for candidate in explicit_candidates(&path, platform.windows()) {
                match client.fs_stat(&candidate) {
                    Ok(Some(stat)) if stat.is_file || stat.is_symlink => {
                        return Ok(Some(command.to_string()))
                    }
                    Ok(_) => {}
                    Err(_) => return Ok(Some(command.to_string())),
                }
            }
            return Ok(None);
        }
        let found = if platform.windows() {
            match client.request(Op::Which {
                names: vec![command.to_string()],
            }) {
                Ok(value) => match serde_json::from_value::<BTreeMap<String, String>>(value) {
                    Ok(found) => match found.get(command) {
                        Some(found) if windows_lookup_is_launchable(command, found) => {
                            Some(found.clone())
                        }
                        Some(_) => return Ok(Some(command.to_string())),
                        None => None,
                    },
                    Err(_) => return Ok(Some(command.to_string())),
                },
                Err(_) => return Ok(Some(command.to_string())),
            }
        } else {
            let query = crate::server_process::host_command(
                &["command".into(), "-v".into(), "--".into(), command.into()],
                false,
            );
            match client.run(
                &query,
                &workspace,
                &BTreeMap::new(),
                &[],
                Duration::from_secs(10),
            ) {
                Ok(ran) if ran.code == Some(0) => Some(
                    String::from_utf8_lossy(&ran.stdout)
                        .lines()
                        .next()
                        .unwrap_or(command)
                        .to_string(),
                ),
                Ok(ran) if ran.code == Some(1) => None,
                Ok(_) | Err(_) => return Ok(Some(command.to_string())),
            }
        };
        if found.is_some() {
            return Ok(found);
        }
        if !private {
            return Ok(None);
        }
        let Some(spec) = install::spec(language) else {
            return Ok(None);
        };
        if info.lsp_root.is_some() {
            return serde_json::from_value(client.request(Op::LspLookup {
                language: language.into(),
            })?)
            .map_err(io::Error::other);
        }
        let executable = managed_launcher(&info, spec)?;
        client.fs_stat(&executable).map(|stat| {
            stat.filter(|stat| stat.is_file || stat.is_symlink)
                .map(|_| executable.clone())
        })
    })
}

fn managed_root(info: &HostInfo) -> io::Result<String> {
    let windows = info.os == "windows";
    match info.lsp_root.as_deref() {
        None => Ok(join(&fallback_data_dir(info), "lsp", windows)),
        Some(path) if absolute_on_host(path, windows) => Ok(path.to_owned()),
        _ => Err(io::Error::other("invalid remote LSP installation root")),
    }
}
fn managed_launcher(info: &HostInfo, spec: &install::InstallSpec) -> io::Result<String> {
    let platform = Platform::new(&info.os, &info.arch);
    let relative = install::executable_relative(spec, &platform);
    let folder = format!("{}/{}", spec.server, spec.folder());
    let root = join(&managed_root(info)?, &folder, platform.windows());
    Ok(join(&root, &relative.to_string_lossy(), platform.windows()))
}

/// A deployment has no project directory. Probe only the host's PATH and user data;
/// a failed lookup is not permission to download a replacement.
pub fn available_on_host(link: &HostLink, language: &str, command: &str) -> io::Result<bool> {
    let spec = install::spec(language)
        .ok_or_else(|| io::Error::other(t!("no installer is known for {language}", language)))?;
    link.with(|client| {
        let info = client.info()?;
        let found: BTreeMap<String, String> =
            serde_json::from_value(client.request(Op::Which {
                names: vec![command.to_owned()],
            })?)
            .map_err(io::Error::other)?;
        if found
            .get(command)
            .is_some_and(|path| info.os != "windows" || windows_lookup_is_launchable(command, path))
        {
            return Ok(true);
        }
        if info.lsp_root.is_some() {
            let path: Option<String> = serde_json::from_value(client.request(Op::LspLookup {
                language: language.into(),
            })?)
            .map_err(io::Error::other)?;
            return Ok(path.is_some());
        }
        Ok(client
            .fs_stat(&managed_launcher(&info, spec)?)?
            .is_some_and(|stat| stat.is_file || stat.is_symlink))
    })
}

/// Removes robotou's copy of a language server from the host.
pub fn uninstall_on_host(link: &HostLink, language: &str) -> io::Result<()> {
    let spec = install::spec(language)
        .ok_or_else(|| io::Error::other(t!("no installer is known for {language}", language)))?;
    link.with_once(|client| {
        let info = client.info()?;
        if info.lsp_root.is_some() {
            client.request(Op::LspUninstall {
                language: language.into(),
            })?;
            return Ok(());
        }
        let data = fallback_data_dir(&info);
        let relative = format!("lsp/{}/{}", spec.server, spec.folder());
        match client.fs_remove(&data, &relative) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    })
}

fn files_under(root: &Path) -> io::Result<Vec<(PathBuf, Vec<u8>)>> {
    fn visit(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                visit(root, &path, out)?;
            } else if path.is_file() {
                out.push((
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(path)?,
                ));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    visit(root, root, &mut out)?;
    Ok(out)
}

fn copy_old_server(
    host: &dyn InstallHost,
    info: &HostInfo,
    spec: &install::InstallSpec,
    asset: &ReleaseAsset,
    bytes: &[u8],
    cancel: &AtomicBool,
) -> Result<String, String> {
    install::verify_release(bytes, &asset.sha256).map_err(|error| error.to_string())?;
    let private = tempfile::tempdir().map_err(|e| e.to_string())?;
    let local = private.path().join("unpacked");
    install::unpack_release(asset, bytes, &local).map_err(|error| error.to_string())?;
    let windows = info.os == "windows";
    let data = fallback_data_dir(info);
    let parent_dir = join(&join(&data, "lsp", windows), spec.server, windows);
    let final_dir = join(&parent_dir, &spec.folder(), windows);
    let staging = format!(
        "{final_dir}.part-{}",
        request_id().map_err(|e| e.to_string())?
    );
    let result = (|| -> io::Result<()> {
        mkdir_all(host, &parent_dir, windows)?;
        host.mkdir(&staging)?;
        let files = files_under(&local)?;
        for (relative, contents) in files {
            if cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            let relative = relative.to_string_lossy().replace('\\', "/");
            let target = join(&staging, &relative, windows);
            if let Some(parent) = parent(&target) {
                mkdir_all(host, parent, windows)?;
            }
            host.write(&target, &contents)?;
            if host.read(&target)? != contents {
                return Err(io::Error::other(t!(
                    "the copied server did not match on the host"
                )));
            }
        }
        let executable = join(&staging, &asset.executable, windows);
        host.make_executable(&executable, windows)?;
        host.rename(&staging, &final_dir)
    })();
    result.map_err(|error| error.to_string())?;
    Ok(final_dir)
}

fn install_with<D>(
    host: &dyn InstallHost,
    language: &str,
    cancel: &AtomicBool,
    download: &D,
) -> Result<String, String>
where
    D: Fn(&ReleaseAsset) -> Downloaded,
{
    let spec = install::spec(language)
        .ok_or_else(|| t!("no installer is known for {language}", language))?;
    let info = host.info().map_err(|error| error.to_string())?;
    let platform = Platform::new(&info.os, &info.arch);
    let root = managed_root(&info).map_err(|e| e.to_string())?;
    let can_install = host.can_install();
    if !can_install && info.lsp_root.is_some() {
        return Err("remote server cannot install into its managed root".into());
    }
    if can_install {
        match host.install(language, None, cancel) {
            Ok(root) => return Ok(root),
            Err(error)
                if error.kind() == io::ErrorKind::Interrupted || cancel.load(Ordering::Relaxed) =>
            {
                return Err(t!("language server installation cancelled"));
            }
            Err(error) if !matches!(spec.method, InstallMethod::Release) => {
                return Err(error.to_string())
            }
            Err(_) => {}
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(t!("language server installation cancelled"));
    }
    if !can_install {
        match spec.method {
            InstallMethod::Npm { .. } | InstallMethod::Go { .. } => {
                return Err(t!(
                    "the robotou server on the host cannot install packages; run `remote server install` to upgrade it, or install the language server manually"
                ));
            }
            InstallMethod::Manual(reason) => return Err(install::manual_note(reason)),
            InstallMethod::Release => {}
        }
    }
    let pinned = install::release_asset(spec, &platform)
        .ok_or_else(|| install::unsupported_note(spec, &platform))?;
    let (asset, bytes) = download(&pinned)?;
    install::verify_release(&bytes, &asset.sha256).map_err(|error| error.to_string())?;
    if cancel.load(Ordering::Relaxed) {
        return Err(t!("language server installation cancelled"));
    }
    if !can_install {
        return copy_old_server(host, &info, spec, &asset, &bytes, cancel);
    }
    let windows = info.os == "windows";
    let downloads = join(&root, ".downloads", windows);
    mkdir_all(host, &downloads, windows).map_err(|error| error.to_string())?;
    let name = asset.url.rsplit('/').next().unwrap_or("server.asset");
    let id = request_id().map_err(|e| e.to_string())?;
    let source = join(&downloads, &format!("{name}-{id}.part"), windows);
    host.write(&source, &bytes)
        .map_err(|error| error.to_string())?;
    host.install(
        language,
        Some(Upload {
            path: &source,
            nonce: &id,
        }),
        cancel,
    )
    .map_err(|error| error.to_string())
}

/// Installs `language` on the host, using a local download and copy when the host cannot download.
pub fn install_on_host(
    link: &HostLink,
    language: &str,
    cancel: &AtomicBool,
) -> Result<String, String> {
    install_with(&LinkedHost { link }, language, cancel, &|asset| {
        let private = tempfile::tempdir().map_err(|e| e.to_string())?;
        let staging = private.path().join("release.part");
        let result = install::download_release(asset, &staging)
            .and_then(|()| fs::read(&staging).map_err(Into::into));
        result
            .map(|bytes| (asset.clone(), bytes))
            .map_err(|error| error.to_string())
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::Cursor;
    use std::sync::Mutex;
    #[cfg(unix)]
    use std::thread::JoinHandle;

    use flate2::write::GzEncoder;
    use flate2::Compression;
    use sha2::{Digest, Sha256};

    use super::*;

    #[cfg(unix)]
    struct TestServer {
        place: robotou_server::Place,
        thread: Option<JoinHandle<()>>,
        _run: tempfile::TempDir,
    }

    #[cfg(unix)]
    impl TestServer {
        fn start() -> TestServer {
            let run = tempfile::tempdir().unwrap();
            let place = robotou_server::Place::at(run.path().join("run"));
            let (ready, started) = std::sync::mpsc::channel();
            let serve_at = place.clone();
            let thread = std::thread::spawn(move || {
                robotou_server::daemon::serve(&serve_at, Duration::from_secs(600), || {
                    ready.send(()).unwrap();
                })
                .unwrap();
            });
            started.recv_timeout(Duration::from_secs(10)).unwrap();
            TestServer {
                place,
                thread: Some(thread),
                _run: run,
            }
        }
    }

    #[cfg(unix)]
    impl Drop for TestServer {
        fn drop(&mut self) {
            if let Ok(client) = robotou_server::Client::connect(&self.place) {
                let _ = client.stop();
            }
            self.thread.take().unwrap().join().unwrap();
        }
    }

    struct FakeHost {
        info: HostInfo,
        can: bool,
        direct: Mutex<Vec<Result<String, String>>>,
        files: Mutex<BTreeMap<String, Vec<u8>>>,
        dirs: Mutex<BTreeSet<String>>,
        installs: Mutex<Vec<Option<String>>>,
        expected_upload: Mutex<Option<String>>,
        cancel_on_direct: bool,
    }

    impl FakeHost {
        fn new(os: &str, arch: &str, can: bool, direct: Result<String, String>) -> FakeHost {
            FakeHost {
                info: HostInfo {
                    os: os.into(),
                    arch: arch.into(),
                    home: if os == "windows" {
                        "C:\\Users\\me"
                    } else {
                        "/home/me"
                    }
                    .into(),
                    shell: String::new(),
                    version: String::new(),
                    tools: BTreeMap::new(),
                    now: 0,
                    lsp_root: None,
                    data_dir: if os == "windows" { "C:\\data" } else { "/data" }.into(),
                },
                can,
                direct: Mutex::new(vec![direct]),
                files: Mutex::new(BTreeMap::new()),
                dirs: Mutex::new(BTreeSet::new()),
                installs: Mutex::new(Vec::new()),
                expected_upload: Mutex::new(None),
                cancel_on_direct: false,
            }
        }
    }

    impl InstallHost for FakeHost {
        fn info(&self) -> io::Result<HostInfo> {
            Ok(self.info.clone())
        }

        fn can_install(&self) -> bool {
            self.can
        }

        fn install(
            &self,
            _language: &str,
            source: Option<Upload<'_>>,
            cancel: &AtomicBool,
        ) -> io::Result<String> {
            let source = source.map(|upload| {
                assert!(upload.path.ends_with(&format!("-{}.part", upload.nonce)));
                upload.path
            });
            self.installs
                .lock()
                .unwrap()
                .push(source.map(str::to_string));
            if source.is_none() && self.cancel_on_direct {
                cancel.store(true, Ordering::Relaxed);
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            if let Some(source) = source {
                if let Some(expected) = self.expected_upload.lock().unwrap().as_ref() {
                    let files = self.files.lock().unwrap();
                    let actual = digest(files.get(source).expect("uploaded asset"));
                    if &actual != expected {
                        return Err(io::Error::other("bad checksum on host"));
                    }
                }
                return Ok(if self.info.os == "windows" {
                    "C:\\data\\lsp\\rust-analyzer\\2026-12-07".into()
                } else {
                    "/data/lsp/rust-analyzer/2026-12-07".into()
                });
            }
            self.direct
                .lock()
                .unwrap()
                .pop()
                .unwrap()
                .map_err(io::Error::other)
        }

        fn mkdir(&self, path: &str) -> io::Result<()> {
            self.dirs.lock().unwrap().insert(path.into());
            Ok(())
        }

        fn write(&self, path: &str, bytes: &[u8]) -> io::Result<()> {
            self.files.lock().unwrap().insert(path.into(), bytes.into());
            Ok(())
        }

        fn read(&self, path: &str) -> io::Result<Vec<u8>> {
            self.files
                .lock()
                .unwrap()
                .get(path)
                .cloned()
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
        }

        fn rename(&self, from: &str, to: &str) -> io::Result<()> {
            let mut files = self.files.lock().unwrap();
            let moved: Vec<(String, Vec<u8>)> = files
                .iter()
                .filter(|(path, _)| path.starts_with(from))
                .map(|(path, bytes)| (path.replacen(from, to, 1), bytes.clone()))
                .collect();
            files.retain(|path, _| !path.starts_with(from));
            files.extend(moved);
            Ok(())
        }

        fn make_executable(&self, _path: &str, _windows: bool) -> io::Result<()> {
            Ok(())
        }
    }

    fn gzip_binary(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        std::io::Write::write_all(&mut encoder, bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn digest(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    #[test]
    fn an_explicit_windows_path_without_extension_also_counts_as_its_launchable_files() {
        assert_eq!(
            explicit_candidates("C:/tools/review-lsp", true),
            [
                "C:/tools/review-lsp",
                "C:/tools/review-lsp.exe",
                "C:/tools/review-lsp.cmd",
                "C:/tools/review-lsp.bat",
                "C:/tools/review-lsp.com",
            ]
        );
        assert_eq!(
            explicit_candidates("C:/tools/review-lsp.exe", true),
            ["C:/tools/review-lsp.exe"]
        );
        assert_eq!(
            explicit_candidates("/opt/review-lsp", false),
            ["/opt/review-lsp"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn deployment_checks_the_server_path_without_a_workspace() {
        let server = TestServer::start();
        let place = server.place.clone();
        let link = HostLink::new(move || {
            robotou_server::Client::connect(&place).map(crate::server_files::Link::client)
        });
        assert!(available_on_host(&link, "python", "sh").unwrap());
        assert!(available_on_host(&link, "not-a-language", "sh").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn workspace_relative_override_is_resolved_and_launched_from_the_host_workspace() {
        use std::io::Read as _;
        use std::os::unix::fs::PermissionsExt as _;

        let server = TestServer::start();
        let place = server.place.clone();
        let link = HostLink::new(move || {
            robotou_server::Client::connect(&place).map(crate::server_files::Link::client)
        });
        link.client().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let program = workspace.path().join("review-lsp");
        fs::write(&program, "#!/bin/sh\nprintf 'started in %s' \"$PWD\"\n").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let root = workspace.path().to_string_lossy();

        let resolved = resolve_on_host(&link, &root, "python", "./review-lsp", false)
            .unwrap()
            .expect("the override exists in the workspace");
        let mut started =
            crate::server_process::start_on_host(&link, &[resolved], &root, false).unwrap();
        let mut output = String::new();
        started.stdout.read_to_string(&mut output).unwrap();

        assert_eq!(output, format!("started in {}", workspace.path().display()));
    }

    #[test]
    fn advertised_root_is_authoritative_on_both_platforms() {
        let spec = install::spec("python").unwrap();
        for (os, root) in [("windows", r"D:\Tools Here"), ("linux", "/srv/my tools")] {
            let mut info = FakeHost::new(os, "x86_64", true, Ok(String::new())).info;
            assert!(managed_launcher(&info, spec).unwrap().contains("data"));
            info.lsp_root = Some(root.into());
            assert!(managed_launcher(&info, spec).unwrap().starts_with(root));
            info.lsp_root = Some(String::new());
            assert!(managed_launcher(&info, spec).is_err());
        }
    }

    #[test]
    fn linux_host_downloads_and_installs_without_copy_when_it_can() {
        let host = FakeHost::new(
            "linux",
            "x86_64",
            true,
            Ok("/data/lsp/rust-analyzer/2026-12-07".into()),
        );
        let root = install_with(&host, "rust", &AtomicBool::new(false), &|_| {
            panic!("the local downloader was not used")
        })
        .unwrap();
        assert_eq!(root, "/data/lsp/rust-analyzer/2026-12-07");
        assert_eq!(*host.installs.lock().unwrap(), [None]);
        assert!(host.files.lock().unwrap().is_empty());
    }

    #[test]
    fn old_hosts_explain_that_npm_and_go_package_installation_need_server_support() {
        for language in ["python", "go"] {
            let host = FakeHost::new("linux", "x86_64", false, Err("unused".into()));
            let downloads = AtomicU64::new(0);
            let error = install_with(&host, language, &AtomicBool::new(false), &|_| {
                downloads.fetch_add(1, Ordering::Relaxed);
                Err("download started".into())
            })
            .unwrap_err();
            assert!(error.contains("robotou server"), "{language}: {error}");
            assert!(
                error.contains("remote server install"),
                "{language}: {error}"
            );
            assert!(error.contains("manually"), "{language}: {error}");
            assert_eq!(downloads.load(Ordering::Relaxed), 0);
            assert!(host.installs.lock().unwrap().is_empty());
            assert!(host.files.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn a_supported_host_forwards_npm_errors_without_release_fallback() {
        let host = FakeHost::new("linux", "x86_64", true, Err("npm failed on host".into()));
        let downloads = AtomicU64::new(0);
        let error = install_with(&host, "python", &AtomicBool::new(false), &|_| {
            downloads.fetch_add(1, Ordering::Relaxed);
            Err("download started".into())
        })
        .unwrap_err();
        assert_eq!(error, "npm failed on host");
        assert_eq!(downloads.load(Ordering::Relaxed), 0);
        assert_eq!(*host.installs.lock().unwrap(), [None]);
    }

    #[test]
    fn cancellation_precedes_the_old_host_package_capability_error() {
        let host = FakeHost::new("linux", "x86_64", false, Err("unused".into()));
        let downloads = AtomicU64::new(0);
        let error = install_with(&host, "python", &AtomicBool::new(true), &|_| {
            downloads.fetch_add(1, Ordering::Relaxed);
            Err("download started".into())
        })
        .unwrap_err();
        assert!(error.contains("cancelled"));
        assert!(!error.contains("remote server install"));
        assert_eq!(downloads.load(Ordering::Relaxed), 0);
        assert!(host.installs.lock().unwrap().is_empty());
    }

    #[test]
    fn cancelling_the_host_install_does_not_start_the_fallback_download() {
        let mut host = FakeHost::new("linux", "x86_64", true, Err("cancelled".into()));
        host.cancel_on_direct = true;
        let downloads = AtomicU64::new(0);
        let error = install_with(&host, "rust", &AtomicBool::new(false), &|_| {
            downloads.fetch_add(1, Ordering::Relaxed);
            Err("download started".into())
        })
        .unwrap_err();
        assert!(error.contains("cancelled"));
        assert_eq!(downloads.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn windows_host_download_failure_copies_the_pinned_asset_for_host_verification() {
        let host = FakeHost::new(
            "windows",
            "x86_64",
            true,
            Err("host download failed".into()),
        );
        let mut archive = Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut archive);
            zip.start_file(
                "rust-analyzer.exe",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            std::io::Write::write_all(&mut zip, b"server").unwrap();
            zip.finish().unwrap();
        }
        let bytes = archive.into_inner();
        *host.expected_upload.lock().unwrap() = Some(digest(&bytes));
        let root = install_with(&host, "rust", &AtomicBool::new(false), &|asset| {
            let mut asset = asset.clone();
            asset.sha256 = digest(&bytes);
            assert!(asset.url.contains("windows"));
            Ok((asset, bytes.clone()))
        })
        .unwrap();
        assert_eq!(root, "C:\\data\\lsp\\rust-analyzer\\2026-12-07");
        let installs = host.installs.lock().unwrap();
        assert_eq!(installs.len(), 2);
        assert!(installs[1]
            .as_deref()
            .is_some_and(|path| path.ends_with(".part")));
    }

    #[test]
    fn old_linux_and_windows_hosts_receive_verified_extracted_release_files() {
        for (os, arch) in [("linux", "x86_64"), ("windows", "x86_64")] {
            let host = FakeHost::new(os, arch, false, Err("unsupported".into()));
            let bytes = if os == "windows" {
                let mut archive = Cursor::new(Vec::new());
                {
                    let mut zip = zip::ZipWriter::new(&mut archive);
                    zip.start_file(
                        "rust-analyzer.exe",
                        zip::write::SimpleFileOptions::default(),
                    )
                    .unwrap();
                    std::io::Write::write_all(&mut zip, b"server").unwrap();
                    zip.finish().unwrap();
                }
                archive.into_inner()
            } else {
                gzip_binary(b"server")
            };
            let root = install_with(&host, "rust", &AtomicBool::new(false), &|asset| {
                let mut asset = asset.clone();
                asset.sha256 = digest(&bytes);
                Ok((asset, bytes.clone()))
            })
            .unwrap();
            assert!(root.contains("rust-analyzer"));
            assert!(host
                .files
                .lock()
                .unwrap()
                .values()
                .any(|contents| contents == b"server"));
        }
    }
}
