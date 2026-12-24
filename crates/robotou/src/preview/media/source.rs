//! Local files are streamed directly. SSH copies stay private and live only as long as the tab.
use super::{
    playlist::{self, Entry, Playlist},
    ReadFile,
};
use robotou_core::t;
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
        _copy: None,
    })
}
fn local(path: &Path, copy: Option<NamedTempFile>) -> Result<Track, String> {
    if !path.is_absolute() || !path.is_file() {
        return Err(unreadable());
    }
    Ok(Track {
        source: path.to_str().ok_or_else(unreadable)?.to_owned(),
        network: false,
        _copy: copy,
    })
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

pub(super) fn entry(base: &Path, remote: bool, name: &str) -> Result<Loaded, String> {
    if name.starts_with("https://") || name.starts_with("http://") {
        return network(name).map(Loaded::Track);
    }
    if remote {
        return Err(t!("Open the referenced file from the SSH file tree."));
    }
    let path = relative(base, name)?;
    if matches!(format(&path), None | Some("playlist")) {
        return Err(invalid());
    }
    local(&path, None).map(Loaded::Track)
}

pub(super) fn load(path: &Path, reader: Option<ReadFile>) -> Result<Loaded, String> {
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
            Playlist::Hls if reader.is_some() => Err(t!(
                "Open local HLS segments together or enter the stream URL."
            )),
            Playlist::Hls => {
                // Never pass a workspace manifest to a network-enabled decoder. Only read
                // the validated TS segments, with a single aggregate bound.
                let mut file = tempfile::Builder::new()
                    .suffix(".m2ts")
                    .tempfile()
                    .map_err(|_| unreadable())?;
                let mut left = 512_u64 * 1024 * 1024;
                for line in text
                    .trim_start_matches('\u{feff}')
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.starts_with('#'))
                {
                    let src = fs::File::open(relative(path, line)?).map_err(|_| unreadable())?;
                    let n = std::io::copy(&mut src.take(left + 1), &mut file)
                        .map_err(|_| unreadable())?;
                    left = left.checked_sub(n).ok_or_else(invalid)?;
                }
                local(&file.path().to_owned(), Some(file)).map(Loaded::Track)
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
        local(&copy.path().to_owned(), Some(copy))?
    } else {
        local(path, None)?
    };
    Ok(Loaded::Track(track))
}
