//! Only the local desktop reads these paths. Dynamic names are validated SHA-256 digests.
use super::catalog::{Picture, REVISION};
use image::RgbaImage;
use robotou_core::session::{atomic_write, AtomicWrite};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Origin {
    Preview,
    Disk,
    Download,
    Memory,
}

pub(super) fn root() -> Option<PathBuf> {
    robotou_core::config::data_dir().map(|p| p.join("cache/workspace-background"))
}

fn path(dir: &Path, pic: &Picture) -> PathBuf {
    dir.join(format!("{}.png", pic.sha256))
}

fn fetch(pic: &Picture) -> Option<Vec<u8>> {
    let url = if pic.path.is_empty() {
        super::discovery::original(pic.sha256)
    } else if pic.path.starts_with("https://") {
        pic.path.to_owned()
    } else {
        format!(
            "https://raw.githubusercontent.com/opsCar/claude-daxiaojie-assets/{REVISION}/{}",
            pic.path
        )
    };
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(8)))
            .timeout_connect(Some(Duration::from_secs(5)))
            .max_redirects(0)
            .user_agent(concat!("robotou/", env!("CARGO_PKG_VERSION")))
            .build(),
    );
    let mut result = agent.get(&url).call().ok()?;
    if result.status() != 200 {
        return None;
    }
    let mut bytes = Vec::with_capacity(pic.bytes);
    result
        .body_mut()
        .as_reader()
        .take(pic.bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(bytes)
}

fn verified(bytes: &[u8], pic: &Picture) -> Option<RgbaImage> {
    if bytes.len() != pic.bytes || format!("{:x}", Sha256::digest(bytes)) != pic.sha256 {
        return None;
    }
    if image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Png)
        .into_dimensions()
        .ok()?
        != pic.size
    {
        return None;
    }
    let image = image::load_from_memory_with_format(bytes, image::ImageFormat::Png).ok()?;
    ((image.width(), image.height()) == pic.size).then(|| image.into_rgba8())
}

pub(super) fn original(pic: &Picture) -> Option<(RgbaImage, Origin)> {
    load(pic, root().as_deref(), fetch)
}

/// Disk only. Never waits on the network.
pub(super) fn cached(pic: &Picture) -> Option<(RgbaImage, Origin)> {
    load(pic, root().as_deref(), |_| None)
}

pub(super) fn load(
    pic: &Picture,
    dir: Option<&Path>,
    download: impl FnOnce(&Picture) -> Option<Vec<u8>>,
) -> Option<(RgbaImage, Origin)> {
    let dest = dir.map(|d| path(d, pic));
    if let Some(file) = &dest {
        if file
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() == pic.bytes as u64)
        {
            let mut bytes = Vec::new();
            if fs::File::open(file)
                .and_then(|f| f.take(pic.bytes as u64 + 1).read_to_end(&mut bytes))
                .is_ok()
            {
                if let Some(image) = verified(&bytes, pic) {
                    return Some((image, Origin::Disk));
                }
            }
        }
    }
    let bytes = download(pic)?;
    let image = verified(&bytes, pic)?;
    let saved = dest.is_some_and(|file| atomic_write(&file, &bytes, AtomicWrite::Replace).is_ok());
    Some((
        image,
        if saved {
            Origin::Download
        } else {
            Origin::Memory
        },
    ))
}

// Covers every source. Never recursively remove the directory or touch
// unrelated cache files.
pub(super) fn clear(dir: &Path, gallery: &super::Gallery) -> std::io::Result<()> {
    for i in 0..gallery.len() {
        let pic = &gallery.picture(i);
        match fs::remove_file(path(dir, pic)) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
