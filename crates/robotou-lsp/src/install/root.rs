//! Resolve once per host process. Never use project configuration or a client-supplied path.
use super::*;
use std::{io, sync::OnceLock};

pub(crate) fn configured(value: Option<&toml::Value>) -> Result<Option<PathBuf>> {
    let Some(value) = value else { return Ok(None) };
    let text = value
        .as_str()
        .context("lsp.install_root must be a string")?;
    if text.is_empty() {
        return Ok(None);
    }
    let path = Path::new(text);
    if !path.is_absolute()
        || path.file_name().is_none()
        || text.chars().any(char::is_control)
        || path.components().any(|c| c == Component::ParentDir)
    {
        bail!("lsp.install_root must be an absolute directory without '..'");
    }
    #[cfg(windows)]
    if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(),std::path::Prefix::Disk(_)))
    {
        bail!("lsp.install_root must be a local drive path");
    }
    Ok(Some(path.to_owned()))
}

fn resolve(text: &str, data: Option<PathBuf>) -> Result<PathBuf> {
    let table: toml::Table = toml::from_str(text)?;
    let config = table
        .get("lsp")
        .map(|v| v.as_table().context("invalid [lsp]"))
        .transpose()?;
    configured(config.and_then(|v| v.get("install_root")))?
        .or_else(|| data.map(|d| d.join("lsp")))
        .context("no data folder for language servers")
}

pub fn host_root() -> io::Result<PathBuf> {
    static ROOT: OnceLock<std::result::Result<PathBuf, String>> = OnceLock::new();
    ROOT.get_or_init(|| {
        let text = match robotou_core::config::config_path()
            .map(fs::read_to_string)
            .transpose()
        {
            Ok(text) => text.unwrap_or_default(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(_) => return Err("cannot read user LSP configuration".into()),
        };
        resolve(&text, robotou_core::config::data_dir())
            .map_err(|_| "invalid user LSP installation root or configuration".to_string())
    })
    .clone()
    .map_err(io::Error::other)
}

// No recursive replacement/removal of a foreign version folder in a custom root.
// Old versions in the original profile location predate the ownership marker.
pub(super) const MARKER: &str = ".robotou-installed-v1";

fn plain_dir(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
        Ok(m) => {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if m.file_attributes() & 0x400 != 0 {
                    return Err(io::Error::other("unsafe LSP junction"));
                }
            }
            if !m.is_dir() {
                return Err(io::Error::other("unsafe LSP directory"));
            }
            Ok(true)
        }
    }
}

// A profile may have relocated its legacy lsp folder to a different disk.
// Only follow that root itself, never a custom root or its managed children.
fn root_dir(root: &Path) -> io::Result<bool> {
    if robotou_core::config::data_dir().is_some_and(|data| data.join("lsp") == root)
        && root.is_dir()
    {
        return Ok(true);
    }
    plain_dir(root)
}

pub(super) fn validate(root: &Path, spec: &InstallSpec, allow_legacy: bool) -> io::Result<bool> {
    let dir = install_dir(root, spec);
    if !root_dir(root)? {
        return Ok(false);
    }
    for path in [&root.join(spec.server), &dir] {
        if !plain_dir(path)? {
            return Ok(false);
        }
    }
    let original = robotou_core::config::data_dir().map(|d| d.join("lsp"));
    let mark = dir.join(MARKER);
    let meta = match fs::symlink_metadata(&mark) {
        Err(e)
            if allow_legacy
                && original.as_deref() == Some(root)
                && e.kind() == io::ErrorKind::NotFound =>
        {
            return Ok(true)
        }
        other => other,
    };
    if !meta.is_ok_and(|m| m.is_file() && m.len() == spec.server.len() as u64)
        || fs::read(mark)? != spec.server.as_bytes()
    {
        return Err(io::Error::other(
            "refusing to replace an unmanaged LSP directory",
        ));
    }
    Ok(true)
}

pub(super) fn lock(root: &Path, spec: &InstallSpec) -> io::Result<fs::File> {
    root_dir(root)?;
    plain_dir(&root.join(spec.server))?;
    let locks = root.join(".locks");
    plain_dir(&locks)?;
    fs::create_dir_all(&locks)?;
    let file = locks.join(spec.server);
    if fs::symlink_metadata(&file).is_ok_and(|m| !m.is_file()) {
        return Err(io::Error::other("invalid LSP lock"));
    }
    fs::File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(file)
}

/// Only consume a verified transfer in the reserved staging directory.
pub fn take_upload(
    root: &Path,
    source: &Path,
    spec: &InstallSpec,
    token: &str,
) -> io::Result<Vec<u8>> {
    let downloads = root.join(".downloads");
    let asset = release_asset(spec, &Platform::current())
        .ok_or_else(|| io::Error::other("not a release"))?;
    let name = asset.url.rsplit('/').next().unwrap_or_default();
    let id = source
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|s| s.strip_prefix(name))
        .and_then(|s| s.strip_prefix('-'))
        .and_then(|s| s.strip_suffix(".part"));
    if source.parent() != Some(downloads.as_path())
        || !root_dir(root)?
        || !plain_dir(&downloads)?
        || !id.is_some_and(|s| s.len() == 32 && s.bytes().all(|c| c.is_ascii_hexdigit()))
    {
        return Err(io::Error::other("invalid staged LSP download"));
    }
    let meta = fs::symlink_metadata(source)?;
    if !meta.is_file() {
        return Err(io::Error::other("invalid LSP archive"));
    }
    let checked = (|| {
        if meta.len() > DOWNLOAD_LIMIT {
            return Err(io::Error::other("invalid LSP archive"));
        }
        let bytes = fs::read(source)?;
        verify_release(&bytes, &asset.sha256).map_err(io::Error::other)?;
        Ok(bytes)
    })();
    // Current clients exclusively create the reserved transfer using the
    // request nonce. Legacy clients used distinct nonces: only consume
    // those files when the archive matches the pinned release.
    if checked.is_ok() || id == Some(token) {
        fs::remove_file(source)?;
    }
    checked
}

/// Recheck ownership even when the expected filename already exists.
pub fn managed_executable(root: &Path, spec: &InstallSpec) -> io::Result<Option<PathBuf>> {
    launcher_for(root, spec, &Platform::current())
}

pub(super) fn launcher_for(
    root: &Path,
    spec: &InstallSpec,
    platform: &Platform,
) -> io::Result<Option<PathBuf>> {
    if !validate(root, spec, true)? {
        return Ok(None);
    }
    let exe = install_dir(root, spec).join(executable_relative(spec, platform));
    if !runnable(&exe) {
        return Ok(None);
    }
    if !exe
        .canonicalize()?
        .starts_with(install_dir(root, spec).canonicalize()?)
    {
        return Err(io::Error::other("LSP executable outside installation"));
    }
    Ok(Some(exe))
}

pub fn uninstall(spec: &InstallSpec) -> io::Result<()> {
    remove(&host_root()?, spec)
}

fn remove(root: &Path, spec: &InstallSpec) -> io::Result<()> {
    let guard = lock(root, spec)?;
    guard.try_lock().map_err(io::Error::other)?;
    if validate(root, spec, false)? {
        fs::remove_dir_all(install_dir(root, spec))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_backup_never_blocks_replacement_or_gets_deleted() {
        let temp = tempfile::tempdir().unwrap();
        let spec = spec("python").unwrap();
        let dest = install_dir(temp.path(), spec);
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join(MARKER), spec.server).unwrap();
        let previous = dest.with_extension(format!("old-{}", std::process::id()));
        fs::create_dir(&previous).unwrap();
        fs::write(previous.join("keep"), b"existing").unwrap();
        let stage = dest.with_extension("stage");
        fs::create_dir(&stage).unwrap();
        fs::write(stage.join("new"), b"new").unwrap();
        publish(&stage, &dest, spec).unwrap();
        assert!(dest.join("new").is_file());
        assert_eq!(fs::read(previous.join("keep")).unwrap(), b"existing");
    }

    #[test]
    fn publication_rechecks_foreign_folder_after_package_build() {
        let temp = tempfile::tempdir().unwrap();
        let spec = spec("python").unwrap();
        let dest = install_dir(temp.path(), spec);
        let stage = staging_for(&dest).unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("personal"), "keep").unwrap();
        assert!(publish(stage.path(), &dest, spec).is_err());
        assert!(dest.join("personal").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn cached_install_rejects_a_launcher_pointing_outside() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let spec = spec("python").unwrap();
        let dest = install_dir(temp.path(), spec);
        let exe = installed_executable(temp.path(), spec);
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(dest.join(MARKER), spec.server).unwrap();
        symlink(std::env::current_exe().unwrap(), &exe).unwrap();
        assert!(managed_executable(temp.path(), spec).is_err());
        assert!(install_once(
            temp.path(),
            spec,
            &Platform::current(),
            &AtomicBool::new(false),
            || panic!("no installer")
        )
        .is_err());
    }

    #[test]
    fn invalid_upload_never_consumes_an_external_file() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("keep.part");
        fs::write(&file, b"keep").unwrap();
        assert!(take_upload(root.path(), &file, spec("rust").unwrap(), "unrelated").is_err());
        assert!(file.exists());
    }

    #[test]
    fn unmanaged_launcher_is_not_executed() {
        let temp = tempfile::tempdir().unwrap();
        let spec = spec("python").unwrap();
        let bin = installed_executable(temp.path(), spec);
        fs::create_dir_all(bin.parent().unwrap()).unwrap();
        fs::write(&bin, b"not a robotou installation").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(resolve_executable(
            OsStr::new("not-on-path-robotou-test-961"),
            temp.path(),
            spec
        )
        .is_none());
    }

    #[test]
    fn user_root_and_legacy_default_do_not_mix() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().to_owned();
        let custom = data.join("语言 tools");
        let text = format!("[lsp]\ninstall_root = '{}'", custom.display());
        assert_eq!(resolve("", Some(data.clone())).unwrap(), data.join("lsp"));
        assert_eq!(resolve(&text, Some(data)).unwrap(), custom);
        assert!(resolve("[lsp]\ninstall_root = '../bad'", None).is_err());
        let spec = spec("python").unwrap();
        let dir = install_dir(&custom, spec);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("mine"), b"keep").unwrap();
        assert!(remove(&custom, spec).is_err());
        assert!(dir.join("mine").exists());
        fs::write(dir.join(MARKER), spec.server).unwrap();
        let guard = lock(&custom, spec).unwrap();
        guard.try_lock().unwrap();
        assert!(remove(&custom, spec).is_err());
        drop(guard);
        remove(&custom, spec).unwrap();
        assert!(!dir.exists());
        assert!(custom.join(".locks").join(spec.server).exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_custom_root_is_not_a_legacy_profile() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("custom-link");
        let external = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(external.path(), &root).unwrap();
        let spec = spec("python").unwrap();
        assert!(lock(&root, spec).is_err());
        assert!(managed_executable(&root, spec).is_err());
        assert!(fs::read_dir(external.path()).unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_server_parent_is_not_managed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let spec = spec("python").unwrap();
        let other = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(other.path(), root.join(spec.server)).unwrap();
        let dir = other.path().join(spec.folder());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(MARKER), spec.server).unwrap();
        assert!(remove(root, spec).is_err());
        assert!(dir.exists());
    }
    #[test]
    fn version_folder_is_directly_under_the_resolved_root() {
        let root = Path::new("already-resolved");
        let spec = spec("python").unwrap();
        assert_eq!(
            install_dir(root, spec),
            root.join(spec.server).join(spec.folder())
        );
    }
}
