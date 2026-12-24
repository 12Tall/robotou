//! Prefer confined random reads. Only old hosts require a temporary whole-file copy.
use super::blocks::{Blocks, ReadBlock};
use super::{
    playlist::{self, Entry, Playlist},
    ReadFile,
};
use robotou_core::scoped_fs::{EndpointPlatform, ScopedPath};
use robotou_core::t;
use std::sync::Arc;
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub(super) enum Loaded {
    Track(Track),
    Entries(Vec<Entry>),
}
pub(super) struct Track {
    pub source: String,
    pub network: bool,
    pub blocks: Option<Arc<Blocks>>,
    _copy: Option<NamedTempFile>,
}

fn unreadable() -> String {
    t!("Cannot read this media file.")
}
fn invalid() -> String {
    t!("Unsupported playlist or unsafe media path.")
}

pub(super) fn format(path: &Path) -> Option<&'static str> {
    Some(
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "mp4" | "m4v" | "mov" | "m4a" | "m4b" => "mov",
            "mkv" | "webm" | "mka" => "matroska",
            "ogg" | "oga" | "ogv" | "opus" => "ogg",
            "mp3" => "mp3",
            "aac" => "aac",
            "flac" => "flac",
            "wav" => "wav",
            "avi" => "avi",
            "flv" => "flv",
            "wmv" | "wma" => "asf",
            "m2ts" | "mts" => "mpegts",
            "mpg" | "mpeg" => "mpeg",
            "aiff" | "aif" => "aiff",
            "m3u" | "m3u8" => "playlist",
            _ => return None,
        },
    )
}

pub(super) fn network(input: &str) -> Result<Track, String> {
    let source = playlist::validate_m3u_source(input.trim()).map_err(|_| invalid())?;
    if !source.starts_with("https://") && !source.starts_with("http://") {
        return Err(invalid());
    }
    Ok(Track {
        source,
        network: true,
        blocks: None,
        _copy: None,
    })
}
fn local(path: &Path) -> Result<Track, String> {
    if !path.is_absolute() || !path.is_file() {
        return Err(unreadable());
    }
    Ok(Track {
        source: path.to_str().ok_or_else(unreadable)?.to_owned(),
        network: false,
        blocks: None,
        _copy: None,
    })
}

fn temporary(copy: NamedTempFile) -> Result<Track, String> {
    let mut track = local(copy.path())?;
    track._copy = Some(copy);
    Ok(track)
}

fn relative(base: &Path, name: &str) -> Result<PathBuf, String> {
    let root = base
        .parent()
        .ok_or_else(invalid)?
        .canonicalize()
        .map_err(|_| unreadable())?;
    let path = root.join(name).canonicalize().map_err(|_| unreadable())?;
    if !path.starts_with(root) || !path.is_file() {
        return Err(invalid());
    }
    Ok(path)
}

pub(super) fn entry(base: &Path, name: &str) -> Result<Loaded, String> {
    if name.starts_with("https://") || name.starts_with("http://") {
        return network(name).map(Loaded::Track);
    }
    let path = relative(base, name)?;
    if matches!(format(&path), None | Some("playlist")) {
        return Err(invalid());
    }
    local(&path).map(Loaded::Track)
}

pub(super) fn load(
    path: &Path,
    reader: Option<ReadFile>,
    remote: Option<&Remote>,
) -> Result<Loaded, String> {
    let kind = format(path).ok_or_else(invalid)?;
    if kind == "playlist" {
        if reader.is_none() && !path.is_file() {
            return Err(unreadable());
        }
        let limit = playlist::MAX_TEXT_BYTES as u64;
        let data = match reader.as_ref() {
            Some(read) => read(limit),
            None => super::super::hosts::read_limited(path, limit),
        }
        .map_err(|_| unreadable())?;
        let text = std::str::from_utf8(&data).map_err(|_| invalid())?;
        return match playlist::parse(text).map_err(|_| invalid())? {
            Playlist::Entries(entries) => Ok(Loaded::Entries(entries)),
            Playlist::Hls { init, segments } => {
                // A manifest never goes to a network-enabled decoder. Every segment is validated.
                let mut file = tempfile::Builder::new()
                    .suffix(if init.is_some() { ".mp4" } else { ".m2ts" })
                    .tempfile()
                    .map_err(|_| unreadable())?;
                let mut left = 512_u64 * 1024 * 1024;
                for line in init.into_iter().chain(segments) {
                    let n = if let Some(host) = remote {
                        use std::io::Write as _;
                        let chunk = host
                            .permit
                            .read(&host.sibling(&line)?, left.min(32 << 20))
                            .map_err(|_| unreadable())?;
                        file.write_all(&chunk.bytes).map_err(|_| unreadable())?;
                        chunk.bytes.len() as u64
                    } else {
                        if reader.is_some() {
                            return Err(invalid());
                        }
                        let src =
                            fs::File::open(relative(path, &line)?).map_err(|_| unreadable())?;
                        std::io::copy(&mut src.take(left + 1), &mut file)
                            .map_err(|_| unreadable())?
                    };
                    left = left.checked_sub(n).ok_or_else(invalid)?;
                }
                temporary(file).map(Loaded::Track)
            }
        };
    }
    let track = if let Some(read) = reader {
        use std::io::Write;
        let data = read(128 * 1024 * 1024).map_err(|_| {
            t!("Cannot read SSH media. Check access and file size (128 MiB maximum).")
        })?;
        let suffix = format!(
            ".{}",
            path.extension()
                .and_then(|s| s.to_str())
                .ok_or_else(invalid)?
        );
        let mut copy = tempfile::Builder::new()
            .suffix(&suffix)
            .tempfile()
            .map_err(|_| unreadable())?;
        copy.write_all(&data).map_err(|_| unreadable())?;
        temporary(copy)?
    } else {
        local(path)?
    };
    Ok(Loaded::Track(track))
}

pub(super) struct Remote {
    pub permit: Arc<crate::remote_file_ops::FileWebPreviewPermit>,
    pub scoped: ScopedPath,
    pub platform: EndpointPlatform,
}

impl Remote {
    fn sibling(&self, name: &str) -> Result<ScopedPath, String> {
        let mut path = self.scoped.to_path_buf();
        path.set_file_name(name);
        ScopedPath::parse(&path, self.platform).map_err(|_| invalid())
    }
    pub fn load(&self, base: &Path, name: Option<&str>) -> Result<Loaded, String> {
        let scoped = if let Some(name) = name {
            let name = playlist::validate_m3u_source(name).map_err(|_| invalid())?;
            if name.starts_with("https://") || name.starts_with("http://") {
                return network(&name).map(Loaded::Track);
            }
            if matches!(format(Path::new(&name)), None | Some("playlist")) {
                return Err(invalid());
            }
            self.sibling(&name)?
        } else {
            self.scoped.clone()
        };
        let path = name.map(Path::new).unwrap_or(base);
        if format(path) != Some("playlist") {
            let permit = self.permit.clone();
            let file = scoped.clone();
            let read: ReadBlock = Arc::new(move |offset| permit.media_block(&file, offset));
            if let Some((first, stamp)) = read(0).map_err(|_| unreadable())? {
                if first.is_empty() {
                    return Err(unreadable());
                }
                let suffix = path
                    .extension()
                    .and_then(|s| s.to_str())
                    .ok_or_else(invalid)?;
                return Ok(Loaded::Track(Track {
                    source: format!("rtmedia://track.{suffix}"),
                    network: false,
                    blocks: Some(Arc::new(Blocks {
                        read,
                        first: first.into(),
                        stamp,
                    })),
                    _copy: None,
                }));
            }
        }
        let permit = self.permit.clone();
        load(
            path,
            Some(Arc::new(move |limit| {
                permit
                    .read(&scoped, limit)
                    .map(|r| r.bytes)
                    .map_err(std::io::Error::other)
            })),
            Some(self),
        )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn temporary_media_lives_exactly_as_long_as_the_track() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_path_buf();
        let track = super::temporary(file).unwrap();
        assert_eq!(std::path::Path::new(&track.source), path);
        assert!(path.is_file());
        drop(track);
        assert!(!path.exists());
    }
}
