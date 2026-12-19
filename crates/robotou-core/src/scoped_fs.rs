//! Filesystem primitives for recursive transfers and untrusted preview assets.
//!
//! This module is intentionally separate from `workspace_fs`: callers must choose the endpoint
//! platform explicitly, validate every relative name, and perform I/O through a pinned root.

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

/// Name and collision rules of the machine which owns an endpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EndpointPlatform {
    Unix,
    Windows,
}

/// A validated, UTF-8 relative path. Components are retained byte-for-byte; validation never
/// trims, folds, replaces, or otherwise normalizes a name.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct ScopedPath {
    components: Vec<String>,
    bytes: usize,
}

impl ScopedPath {
    pub const DEFAULT_MAX_BYTES: usize = 32 * 1024;

    pub fn root() -> Self {
        Self {
            components: Vec::new(),
            bytes: 0,
        }
    }

    pub fn parse(path: &Path, platform: EndpointPlatform) -> Result<Self, PathPolicyError> {
        Self::parse_checked(path, platform, Self::DEFAULT_MAX_BYTES)
    }

    pub fn parse_checked(
        path: &Path,
        platform: EndpointPlatform,
        max_bytes: usize,
    ) -> Result<Self, PathPolicyError> {
        let raw = path
            .as_os_str()
            .to_str()
            .ok_or(PathPolicyError::NonUtf8Name)?;
        if path.is_absolute() {
            return Err(PathPolicyError::NotRelative);
        }
        // Reject literal empty/dot/traversal components before `Path::components()` can normalize
        // them away. Native Windows accepts both separators; a Windows endpoint parsed on another
        // host still treats backslash as forbidden component data rather than a wire separator.
        if platform == EndpointPlatform::Windows && !cfg!(windows) && raw.contains('\\') {
            return Err(PathPolicyError::InvalidCharacter);
        }
        let fields: Vec<&str> = if platform == EndpointPlatform::Windows && cfg!(windows) {
            raw.split(['/', '\\']).collect()
        } else {
            raw.split('/').collect()
        };
        if !raw.is_empty() && fields.iter().any(|field| field.is_empty()) {
            return Err(PathPolicyError::EmptyName);
        }
        if fields.contains(&".") {
            return Err(PathPolicyError::DotName);
        }
        if fields.contains(&"..") {
            return Err(PathPolicyError::ParentTraversal);
        }
        let mut result = Self::root();
        for component in path.components() {
            match component {
                Component::Normal(name) => result.push_os(name, platform, max_bytes)?,
                Component::CurDir => return Err(PathPolicyError::DotName),
                Component::ParentDir => return Err(PathPolicyError::ParentTraversal),
                Component::RootDir | Component::Prefix(_) => {
                    return Err(PathPolicyError::NotRelative)
                }
            }
        }
        Ok(result)
    }

    pub fn from_names<I, S>(
        names: I,
        platform: EndpointPlatform,
        max_bytes: usize,
    ) -> Result<Self, PathPolicyError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut result = Self::root();
        for name in names {
            result.push_os(name.as_ref(), platform, max_bytes)?;
        }
        Ok(result)
    }

    fn push_os(
        &mut self,
        name: &OsStr,
        platform: EndpointPlatform,
        max_bytes: usize,
    ) -> Result<(), PathPolicyError> {
        let name = name.to_str().ok_or(PathPolicyError::NonUtf8Name)?;
        validate_name(name, platform)?;
        let separator = usize::from(!self.components.is_empty());
        let bytes = self
            .bytes
            .checked_add(separator)
            .and_then(|n| n.checked_add(name.len()))
            .ok_or(PathPolicyError::PathTooLong { max: max_bytes })?;
        if bytes > max_bytes {
            return Err(PathPolicyError::PathTooLong { max: max_bytes });
        }
        self.components.push(name.to_owned());
        self.bytes = bytes;
        Ok(())
    }

    pub fn components(&self) -> impl ExactSizeIterator<Item = &str> {
        self.components.iter().map(String::as_str)
    }

    pub fn file_name(&self) -> Option<&str> {
        self.components.last().map(String::as_str)
    }

    pub fn is_root(&self) -> bool {
        self.components.is_empty()
    }

    pub fn byte_len(&self) -> usize {
        self.bytes
    }

    pub fn join_name(
        &self,
        name: &OsStr,
        platform: EndpointPlatform,
        max_bytes: usize,
    ) -> Result<Self, PathPolicyError> {
        let mut joined = self.clone();
        joined.push_os(name, platform, max_bytes)?;
        Ok(joined)
    }

    pub fn to_path_buf(&self) -> PathBuf {
        self.components.iter().collect()
    }

    pub fn collision_key(&self, platform: EndpointPlatform) -> CollisionKey {
        self.collision_key_for(platform == EndpointPlatform::Unix)
    }

    pub fn collision_key_for(&self, case_sensitive: bool) -> CollisionKey {
        let components = self
            .components
            .iter()
            .map(|name| {
                if case_sensitive {
                    name.clone()
                } else {
                    name.to_uppercase()
                }
            })
            .collect();
        CollisionKey(components)
    }

    pub fn is_ancestor_of(&self, other: &Self, platform: EndpointPlatform) -> bool {
        let left = self.collision_key(platform);
        let right = other.collision_key(platform);
        left.0.len() < right.0.len() && right.0.starts_with(&left.0)
    }
}

impl fmt::Display for ScopedPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.components.is_empty() {
            f.write_str(".")
        } else {
            f.write_str(&self.components.join("/"))
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct CollisionKey(Vec<String>);

/// A destination root parsed according to the destination host, not the client's build target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EndpointRoot {
    Unix(PathBuf),
    WindowsDrive {
        drive: char,
        components: Vec<String>,
    },
    WindowsUnc {
        server: String,
        share: String,
        components: Vec<String>,
    },
}

impl EndpointRoot {
    pub fn parse(text: &str, platform: EndpointPlatform) -> Result<Self, PathPolicyError> {
        match platform {
            EndpointPlatform::Unix => {
                let path = Path::new(text);
                if !path.is_absolute() {
                    return Err(PathPolicyError::RootNotAbsolute);
                }
                let mut clean = PathBuf::from("/");
                for component in path.components() {
                    match component {
                        Component::RootDir | Component::CurDir => {}
                        Component::Normal(name) => clean.push(name),
                        Component::ParentDir => {
                            if !clean.pop() {
                                return Err(PathPolicyError::RootEscapes);
                            }
                        }
                        Component::Prefix(_) => return Err(PathPolicyError::InvalidRoot),
                    }
                }
                Ok(Self::Unix(clean))
            }
            EndpointPlatform::Windows => parse_windows_root(text),
        }
    }

    pub fn map(&self, relative: &ScopedPath) -> String {
        match self {
            Self::Unix(root) => root
                .join(relative.to_path_buf())
                .to_string_lossy()
                .into_owned(),
            Self::WindowsDrive { drive, components } => {
                let mut all = components.clone();
                all.extend(relative.components.iter().cloned());
                if all.is_empty() {
                    format!("{drive}:\\")
                } else {
                    format!("{drive}:\\{}", all.join("\\"))
                }
            }
            Self::WindowsUnc {
                server,
                share,
                components,
            } => {
                let mut all = components.clone();
                all.extend(relative.components.iter().cloned());
                let suffix = if all.is_empty() {
                    String::new()
                } else {
                    format!("\\{}", all.join("\\"))
                };
                format!("\\\\{server}\\{share}{suffix}")
            }
        }
    }

    pub fn contains(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Unix(a), Self::Unix(b)) => b.starts_with(a),
            (
                Self::WindowsDrive {
                    drive: ad,
                    components: ac,
                },
                Self::WindowsDrive {
                    drive: bd,
                    components: bc,
                },
            ) => ad.eq_ignore_ascii_case(bd) && starts_with_windows(bc, ac),
            (
                Self::WindowsUnc {
                    server: as_,
                    share: ash,
                    components: ac,
                },
                Self::WindowsUnc {
                    server: bs,
                    share: bsh,
                    components: bc,
                },
            ) => {
                as_.eq_ignore_ascii_case(bs)
                    && ash.eq_ignore_ascii_case(bsh)
                    && starts_with_windows(bc, ac)
            }
            _ => false,
        }
    }
}

fn starts_with_windows(path: &[String], prefix: &[String]) -> bool {
    path.len() >= prefix.len()
        && path
            .iter()
            .zip(prefix)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

fn parse_windows_root(text: &str) -> Result<EndpointRoot, PathPolicyError> {
    let normalized = text.replace('/', "\\");
    if let Some(rest) = normalized.strip_prefix("\\\\") {
        let mut fields = rest.split('\\').filter(|part| !part.is_empty());
        let server = fields.next().ok_or(PathPolicyError::InvalidRoot)?;
        let share = fields.next().ok_or(PathPolicyError::InvalidRoot)?;
        validate_name(server, EndpointPlatform::Windows)?;
        validate_name(share, EndpointPlatform::Windows)?;
        let components = clean_windows_root_components(fields)?;
        return Ok(EndpointRoot::WindowsUnc {
            server: server.to_owned(),
            share: share.to_owned(),
            components,
        });
    }
    let bytes = normalized.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
        return Err(PathPolicyError::RootNotAbsolute);
    }
    let components = clean_windows_root_components(normalized[3..].split('\\'))?;
    Ok(EndpointRoot::WindowsDrive {
        drive: (bytes[0] as char).to_ascii_uppercase(),
        components,
    })
}

fn clean_windows_root_components<'a>(
    fields: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<String>, PathPolicyError> {
    let mut result = Vec::new();
    for field in fields {
        match field {
            "" | "." => {}
            ".." => {
                result.pop().ok_or(PathPolicyError::RootEscapes)?;
            }
            name => {
                validate_name(name, EndpointPlatform::Windows)?;
                result.push(name.to_owned());
            }
        }
    }
    Ok(result)
}

pub fn validate_name(name: &str, platform: EndpointPlatform) -> Result<(), PathPolicyError> {
    if name.is_empty() {
        return Err(PathPolicyError::EmptyName);
    }
    if name == "." || name == ".." {
        return Err(PathPolicyError::DotName);
    }
    if name.contains('\0') || name.contains('/') {
        return Err(PathPolicyError::InvalidCharacter);
    }
    if platform == EndpointPlatform::Unix {
        return Ok(());
    }
    if name.contains('\\')
        || name.contains(':')
        || name.chars().any(|c| c <= '\u{1f}' || "<>\"|?*".contains(c))
    {
        return Err(PathPolicyError::InvalidCharacter);
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err(PathPolicyError::TrailingDotOrSpace);
    }
    let stem = name.split('.').next().unwrap_or(name);
    let upper = stem.to_ascii_uppercase();
    let numbered_device = upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") || numbered_device {
        return Err(PathPolicyError::ReservedWindowsName);
    }
    Ok(())
}

pub fn is_git_metadata(name: &str, platform: EndpointPlatform) -> bool {
    match platform {
        EndpointPlatform::Unix => name == ".git",
        EndpointPlatform::Windows => name.eq_ignore_ascii_case(".git"),
    }
}

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum PathPolicyError {
    #[error("the path must be relative to the selected root")]
    NotRelative,
    #[error("parent path components are not allowed")]
    ParentTraversal,
    #[error("the name is not valid UTF-8 and cannot be transferred safely")]
    NonUtf8Name,
    #[error("an empty path component is not allowed")]
    EmptyName,
    #[error("'.' and '..' are not transferable names")]
    DotName,
    #[error("the name contains a character forbidden by the destination")]
    InvalidCharacter,
    #[error("Windows names may not end in a dot or space")]
    TrailingDotOrSpace,
    #[error("the name is reserved by Windows")]
    ReservedWindowsName,
    #[error("the checked path exceeds the {max}-byte limit")]
    PathTooLong { max: usize },
    #[error("the endpoint root must be absolute")]
    RootNotAbsolute,
    #[error("the endpoint root escapes above its drive, share, or filesystem root")]
    RootEscapes,
    #[error("the endpoint root is invalid")]
    InvalidRoot,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryKind {
    File,
    Directory,
    Link,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScopedMetadata {
    pub kind: EntryKind,
    pub len: u64,
    /// Whole seconds since the Unix epoch, when the platform exposes a representable value.
    pub modified: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScopedDirEntry {
    pub name: String,
    pub metadata: ScopedMetadata,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScopedEntryErrorKind {
    InvalidName,
    PermissionDenied,
    Io,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScopedListItem {
    Entry(ScopedDirEntry),
    Error {
        name: Option<String>,
        kind: ScopedEntryErrorKind,
        message: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScopedList {
    pub items: Vec<ScopedListItem>,
    pub complete: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScopedFileVersion {
    pub size: u64,
    pub modified: Option<u32>,
    pub hash: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScopedRead {
    pub bytes: Vec<u8>,
    pub version: ScopedFileVersion,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CheckedCommitBase {
    New,
    Version(ScopedFileVersion),
    Any,
}

#[derive(Debug, thiserror::Error)]
pub enum CheckedCommitError {
    #[error("the destination changed since it was observed")]
    Conflict,
    #[error("publication admission was denied")]
    AdmissionDenied,
    #[error(transparent)]
    Fs(#[from] ScopedFsError),
}

#[derive(Debug, thiserror::Error)]
pub enum ScopedFsError {
    #[error(transparent)]
    Path(#[from] PathPolicyError),
    #[error("symbolic links, junctions, and reparse points are not allowed: {path}")]
    Link { path: String },
    #[error("special filesystem entries are not supported: {path}")]
    Special { path: String },
    #[error("the read exceeded the {limit}-byte limit")]
    ReadLimit { limit: usize },
    #[error("the operation is unavailable because this platform cannot guarantee confined no-follow I/O")]
    Unsupported,
    #[error("filesystem operation on {path} failed: {source}")]
    Io {
        path: String,
        #[source]
        source: io::Error,
    },
}

impl ScopedFsError {
    fn io(path: impl Into<String>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(unix)]
pub use unix::{ScopedRoot, StagingFile};
#[cfg(windows)]
pub use windows::{ScopedRoot, StagingFile};

#[cfg(not(any(unix, windows)))]
compile_error!("scoped filesystem support requires Unix or Windows");

/// Pin both parent directories without following links. A late collision is
/// final: never retry a failed no-replace operation with `fs::rename`.
#[cfg(any(target_os = "linux", windows))]
pub(crate) fn move_new(from: &Path, to: &Path) -> io::Result<()> {
    fn entry(path: &Path) -> Result<(ScopedRoot, &str), ScopedFsError> {
        let parent = path.parent().ok_or(PathPolicyError::EmptyName)?;
        let name = path
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or(PathPolicyError::NonUtf8Name)?;
        validate_name(
            name,
            if cfg!(windows) {
                EndpointPlatform::Windows
            } else {
                EndpointPlatform::Unix
            },
        )?;
        Ok((ScopedRoot::open(parent)?, name))
    }
    let run = || {
        let (source, name) = entry(from)?;
        let (destination, new_name) = entry(to)?;
        source.move_entry(name, &destination, new_name)
    };
    run().map_err(|error| match error {
        ScopedFsError::Io { source, .. } => source,
        error => io::Error::new(io::ErrorKind::PermissionDenied, error),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_names_are_literal_and_not_normalized() {
        for name in ["a\\b", "report:stream", "CON", "tail. ", "é"] {
            let path = ScopedPath::from_names([name], EndpointPlatform::Unix, 100).unwrap();
            assert_eq!(path.file_name(), Some(name));
        }
    }

    #[test]
    fn windows_rejects_ambiguous_and_reserved_names() {
        for name in [
            "a\\b",
            "a/b",
            "x:y",
            "C:\\escape",
            "\\\\server\\share",
            "CON",
            "con.txt",
            "AUX.md",
            "COM1",
            "lpt9.log",
            "COM¹.txt",
            "LPT²",
            "com³.log",
            "tail.",
            "tail ",
            "bad?name",
        ] {
            assert!(
                ScopedPath::from_names([name], EndpointPlatform::Windows, 100).is_err(),
                "{name}"
            );
        }
        for name in ["console", "COM0", "LPT10", "normal.txt", ".gitignore"] {
            assert!(
                ScopedPath::from_names([name], EndpointPlatform::Windows, 100).is_ok(),
                "{name}"
            );
        }
    }

    #[test]
    fn windows_native_relative_paths_use_native_separators() {
        #[cfg(windows)]
        assert_eq!(
            ScopedPath::parse(Path::new(r"nested\file.txt"), EndpointPlatform::Windows)
                .unwrap()
                .components()
                .collect::<Vec<_>>(),
            ["nested", "file.txt"]
        );
        #[cfg(not(windows))]
        assert_eq!(
            ScopedPath::parse(Path::new(r"nested\file.txt"), EndpointPlatform::Windows)
                .unwrap_err(),
            PathPolicyError::InvalidCharacter
        );
    }

    #[test]
    fn windows_drive_unc_mapping_and_containment() {
        let rel =
            ScopedPath::from_names(["Dir", "file.txt"], EndpointPlatform::Windows, 100).unwrap();
        let drive = EndpointRoot::parse("c:/Work/./Tree", EndpointPlatform::Windows).unwrap();
        assert_eq!(drive.map(&rel), "C:\\Work\\Tree\\Dir\\file.txt");
        let unc =
            EndpointRoot::parse("\\\\Server\\Share\\base", EndpointPlatform::Windows).unwrap();
        assert_eq!(unc.map(&rel), "\\\\Server\\Share\\base\\Dir\\file.txt");
        let child =
            EndpointRoot::parse("C:\\work\\tree\\CHILD", EndpointPlatform::Windows).unwrap();
        assert!(drive.contains(&drive));
        assert!(drive.contains(&child));
        assert!(!drive
            .contains(&EndpointRoot::parse("D:\\work\\tree", EndpointPlatform::Windows).unwrap()));
    }

    #[test]
    fn collision_keys_follow_endpoint_rules() {
        let upper = ScopedPath::from_names(["Readme"], EndpointPlatform::Windows, 100).unwrap();
        let lower = ScopedPath::from_names(["README"], EndpointPlatform::Windows, 100).unwrap();
        assert_eq!(
            upper.collision_key(EndpointPlatform::Windows),
            lower.collision_key(EndpointPlatform::Windows)
        );
        let sigma = ScopedPath::from_names(["σ"], EndpointPlatform::Windows, 100).unwrap();
        let final_sigma = ScopedPath::from_names(["ς"], EndpointPlatform::Windows, 100).unwrap();
        assert_eq!(
            sigma.collision_key(EndpointPlatform::Windows),
            final_sigma.collision_key(EndpointPlatform::Windows)
        );
        assert_ne!(
            upper.collision_key(EndpointPlatform::Unix),
            lower.collision_key(EndpointPlatform::Unix)
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_rejection_has_visible_reason() {
        use std::os::unix::ffi::OsStrExt;
        let bad = OsStr::from_bytes(b"bad\xffname");
        let error = ScopedPath::from_names([bad], EndpointPlatform::Unix, 100).unwrap_err();
        assert_eq!(error, PathPolicyError::NonUtf8Name);
        assert!(error.to_string().contains("UTF-8"));
    }

    #[test]
    fn overlap_and_checked_length_are_explicit() {
        assert_eq!(
            ScopedPath::parse(Path::new("./destination"), EndpointPlatform::Unix).unwrap_err(),
            PathPolicyError::DotName
        );
        assert_eq!(
            ScopedPath::parse(Path::new("a//b"), EndpointPlatform::Unix).unwrap_err(),
            PathPolicyError::EmptyName
        );
        let source = ScopedPath::from_names(["a"], EndpointPlatform::Unix, 10).unwrap();
        let child = ScopedPath::from_names(["a", "b"], EndpointPlatform::Unix, 10).unwrap();
        assert!(source.is_ancestor_of(&child, EndpointPlatform::Unix));
        assert!(!source.is_ancestor_of(&source, EndpointPlatform::Unix));
        assert_eq!(
            ScopedPath::from_names(["1234", "56"], EndpointPlatform::Unix, 6).unwrap_err(),
            PathPolicyError::PathTooLong { max: 6 }
        );
    }

    #[cfg(not(windows))]
    #[test]
    #[ignore = "Windows runtime coverage unavailable on a non-Windows host"]
    fn windows_runtime_coverage_unavailable() {}

    #[test]
    fn git_policy_is_endpoint_specific() {
        assert!(is_git_metadata(".git", EndpointPlatform::Unix));
        assert!(!is_git_metadata(".GIT", EndpointPlatform::Unix));
        assert!(is_git_metadata(".GIT", EndpointPlatform::Windows));
    }
}
