//! Personal backgrounds are durable local copies, separate from the public
//! catalog and its disposable cache.
use super::{catalog::Picture, discovery::encoded, Origin};
use image::{ImageFormat, ImageReader, RgbaImage};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Cursor, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

pub(super) const LIMIT: usize = 48;
const MAX_BYTES: usize = 16 << 20;
const MAX_META: usize = 256 << 10;
const BAD_IMAGE: &str = "Choose a PNG, JPEG or WebP up to 16 MiB.";
const DISK: &str = "Cannot save the background locally.";
pub(super) const INVALID_URL: &str = "Enter a public HTTPS image URL.";
pub(super) const FAILED: &str = "Cannot load the image. Try again.";
pub(super) const FULL: &str = "Local background library is full.";
type Result<T> = std::result::Result<T, &'static str>;

pub(super) fn root() -> Option<PathBuf> {
    robotou_core::config::data_dir().map(|dir| dir.join("workspace-background"))
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Photo {
    pub digest: String,
    size: (u32, u32),
    bytes: usize,
    #[serde(with = "encoded")]
    thumb: Vec<u8>,
}

impl Photo {
    pub fn picture(&self) -> Picture<'_> {
        Picture {
            name: "My picture",
            path: "local",
            thumbnail: &self.thumb,
            sha256: &self.digest,
            bytes: self.bytes,
            size: self.size,
            center: 0.5,
            flip: false,
        }
    }
}

fn read(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, 0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    let file = options.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit as u64 {
        return None;
    }
    let mut data = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut data).ok()?;
    (data.len() <= limit).then_some(data)
}

fn valid_size((w, h): (u32, u32)) -> bool {
    (1..=8192).contains(&w) && (1..=8192).contains(&h) && w * h <= 16_777_216
}

fn decode(bytes: &[u8]) -> Option<image::DynamicImage> {
    let format = image::guess_format(bytes).ok()?;
    if !matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP
    ) {
        return None;
    }
    let reader = || ImageReader::with_format(Cursor::new(bytes), format);
    if !valid_size(reader().into_dimensions().ok()?) {
        return None;
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 << 20);
    let mut reader = reader();
    reader.limits(limits);
    reader.decode().ok()
}

// Use a separate ID space so a personal copy of a public image never
// inherits the public slide's likes, hidden state or backup status.
fn id(bytes: &[u8]) -> String {
    format!(
        "{:x}",
        Sha256::new()
            .chain_update(b"local-background\0")
            .chain_update(bytes)
            .finalize()
    )
}

pub(super) fn load(dir: &Path) -> Vec<Photo> {
    let Ok(files) = fs::read_dir(dir) else {
        return vec![];
    };
    let mut photos = files
        .flatten()
        .filter_map(|f| {
            let path = f.path();
            if path.extension()? != "json" {
                return None;
            }
            let photo: Photo = serde_json::from_slice(&read(&path, MAX_META)?).ok()?;
            if photo.digest.len() != 64
                || !photo.digest.bytes().all(|c| c.is_ascii_hexdigit())
                || path.file_stem()?.to_str()? != photo.digest
                || !valid_size(photo.size)
                || !(1..=MAX_BYTES).contains(&photo.bytes)
            {
                return None;
            }
            let file = fs::symlink_metadata(path.with_extension("image")).ok()?;
            if !file.is_file() || file.len() != photo.bytes as u64 {
                return None;
            }
            let (w, h) = ImageReader::with_format(Cursor::new(&photo.thumb), ImageFormat::WebP)
                .into_dimensions()
                .ok()?;
            if !(1..=256).contains(&w) || !(1..=160).contains(&h) {
                return None;
            }
            Some(photo)
        })
        .take(LIMIT)
        .collect::<Vec<_>>();
    photos.sort_by(|a, b| a.digest.cmp(&b.digest));
    photos
}

pub(super) fn original(dir: &Path, pic: &Picture) -> Option<(Vec<u8>, RgbaImage, Origin)> {
    let bytes = read(&dir.join(format!("{}.image", pic.sha256)), pic.bytes)?;
    if bytes.len() != pic.bytes || id(&bytes) != pic.sha256 {
        return None;
    }
    let image = decode(&bytes)?.into_rgba8();
    (image.dimensions() == pic.size).then_some((bytes, image, Origin::Disk))
}

fn save(dir: &Path, name: &str, data: &[u8]) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|_| DISK)?;
    tmp.write_all(data).map_err(|_| DISK)?;
    tmp.persist(dir.join(name)).map_err(|_| DISK)?;
    Ok(())
}

pub(super) enum Source {
    File(PathBuf),
    Url(String),
}

pub(super) fn import(
    dir: &Path,
    source: Source,
    cancel: &AtomicBool,
) -> Result<(Photo, RgbaImage)> {
    import_with(dir, source, cancel, robotou_web_images::fetch_image)
}

fn import_with(
    dir: &Path,
    source: Source,
    cancel: &AtomicBool,
    fetch: impl FnOnce(&str, u64) -> Option<Vec<u8>>,
) -> Result<(Photo, RgbaImage)> {
    if cancel.load(Ordering::Acquire) {
        return Err(FAILED);
    }
    let bytes = match source {
        Source::File(path) => read(&path, MAX_BYTES).ok_or(BAD_IMAGE)?,
        Source::Url(url) => {
            robotou_web_images::endpoint(&url).ok_or(INVALID_URL)?;
            fetch(&url, MAX_BYTES as u64).ok_or(FAILED)?
        }
    };
    store(dir, &bytes, cancel)
}

fn store(dir: &Path, bytes: &[u8], cancel: &AtomicBool) -> Result<(Photo, RgbaImage)> {
    if bytes.len() > MAX_BYTES || cancel.load(Ordering::Acquire) {
        return Err(BAD_IMAGE);
    }
    let image = decode(bytes).ok_or(BAD_IMAGE)?;
    let mut thumb = Cursor::new(Vec::new());
    image
        .thumbnail(256, 160)
        .to_rgba8()
        .write_to(&mut thumb, ImageFormat::WebP)
        .map_err(|_| BAD_IMAGE)?;
    let photo = Photo {
        digest: id(bytes),
        size: (image.width(), image.height()),
        bytes: bytes.len(),
        thumb: thumb.into_inner(),
    };
    let meta = serde_json::to_vec(&photo).map_err(|_| DISK)?;
    if meta.len() > MAX_META || cancel.load(Ordering::Acquire) {
        return Err(BAD_IMAGE);
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.recursive(true).create(dir).map_err(|_| DISK)?;
    let name = format!("{}.json", photo.digest);
    if !dir.join(&name).exists() && load(dir).len() >= LIMIT {
        return Err(FULL);
    }
    if cancel.load(Ordering::Acquire) {
        return Err(FAILED);
    }
    save(dir, &format!("{}.image", photo.digest), bytes)?;
    save(dir, &name, &meta)?;
    Ok((photo, image.into_rgba8()))
}

/// GTK owns the main thread of a short-lived helper, never the winit event loop.
#[cfg(target_os = "linux")]
pub(crate) fn choose_file() -> anyhow::Result<()> {
    use gtk::prelude::*;
    use std::os::unix::ffi::OsStrExt;
    crate::persist::set_language(&crate::persist::user_config_text());
    gtk::init()?;
    let dialog = gtk::FileChooserNative::new(
        Some(robotou_core::i18n::tr("Choose backgrounds · sync to Quark")),
        None::<&gtk::Window>,
        gtk::FileChooserAction::Open,
        None,
        None,
    );
    dialog.set_local_only(true);
    dialog.set_select_multiple(true);
    let filter = gtk::FileFilter::new();
    filter.set_name(Some("PNG · JPEG · WebP"));
    for mime in ["image/png", "image/jpeg", "image/webp"] {
        filter.add_mime_type(mime);
    }
    dialog.add_filter(filter);
    if dialog.run() == gtk::ResponseType::Accept {
        let mut out = std::io::stdout().lock();
        for path in dialog.filenames().into_iter().take(LIMIT + 1) {
            out.write_all(path.as_os_str().as_bytes())?;
            out.write_all(&[0])?;
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn selection(data: &[u8]) -> Result<Vec<PathBuf>> {
    use std::os::unix::ffi::OsStrExt;
    let mut paths = Vec::new();
    for field in data.split_inclusive(|&b| b == 0) {
        let bytes = field.strip_suffix(&[0]).ok_or(FAILED)?;
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(bytes));
        if !path.is_absolute() || bytes.len() > 4096 {
            return Err(FAILED);
        }
        if paths.len() == LIMIT {
            return Err(FULL);
        }
        paths.push(path);
    }
    Ok(paths)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn choose(_: &AtomicBool) -> Result<Vec<PathBuf>> {
    Ok(Vec::new())
}

#[cfg(target_os = "linux")]
pub(super) fn choose(cancel: &AtomicBool) -> Result<Vec<PathBuf>> {
    use std::{
        io::Seek,
        process::{Command, Stdio},
    };
    // Waiting for the dialog before reading a pipe can deadlock on a large selection.
    let mut output = tempfile::tempfile().map_err(|_| FAILED)?;
    let mut child = Command::new("/proc/self/exe")
        .arg("__background_file")
        .stdin(Stdio::null())
        .stdout(output.try_clone().map_err(|_| FAILED)?)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| FAILED)?;
    loop {
        if cancel.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(Vec::new());
        }
        if let Some(status) = child.try_wait().map_err(|_| FAILED)? {
            if !status.success() {
                return Err(FAILED);
            }
            let mut data = Vec::new();
            output.rewind().map_err(|_| FAILED)?;
            output
                .take(((LIMIT + 1) * 4097) as u64)
                .read_to_end(&mut data)
                .map_err(|_| FAILED)?;
            return selection(&data);
        }
        std::thread::sleep(std::time::Duration::from_millis(60));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "linux")]
    fn chooser_keeps_non_utf8_newlines_and_large_batches_bounded() {
        use std::os::unix::ffi::OsStrExt;
        let raw = b"/tmp/first\nimage.png\0/tmp/\xff.jpg\0";
        let paths = selection(raw).unwrap();
        assert_eq!(paths[0], Path::new("/tmp/first\nimage.png"));
        assert_eq!(paths[1].as_os_str().as_bytes(), b"/tmp/\xff.jpg");
        assert_eq!(selection(&b"/a\0".repeat(LIMIT + 1)), Err(FULL));
        assert!(selection(b"relative.png\0").is_err());
        assert!(selection(b"/partial").is_err());
        assert!(selection(&[]).unwrap().is_empty());
    }

    #[test]
    fn public_link_and_local_file_share_one_private_copy() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("pictures");
        let stop = AtomicBool::default();
        let url = "https://images.example.org/p.jpg?token=private";
        let mut data = Cursor::new(Vec::new());
        image::RgbImage::new(5, 11)
            .write_to(&mut data, ImageFormat::Jpeg)
            .unwrap();
        let bytes = data.into_inner();
        let (photo, image) = import_with(&dir, Source::Url(url.into()), &stop, |request, limit| {
            assert_eq!(request, url);
            assert_eq!(limit, MAX_BYTES as u64);
            Some(bytes.clone())
        })
        .unwrap();
        assert_eq!(image.dimensions(), (5, 11));
        let path = d.path().join("private.jpg");
        fs::write(&path, &bytes).unwrap();
        let (local, _) = import(&dir, Source::File(path), &stop).unwrap();
        assert_eq!(local.digest, photo.digest);
        assert_eq!(load(&dir).len(), 1);
        let json = fs::read_to_string(dir.join(format!("{}.json", photo.digest))).unwrap();
        assert!(!json.contains("private"));
        assert_eq!(original(&dir, &photo.picture()).unwrap().1, image);
        let file = dir.join(format!("{}.image", photo.digest));
        fs::write(&file, vec![0; bytes.len()]).unwrap();
        assert!(original(&dir, &photo.picture()).is_none());
        fs::remove_file(file).unwrap();
        assert!(load(&dir).is_empty());
    }

    #[test]
    fn invalid_sources_and_cancelled_downloads_do_not_create_files() {
        let d = tempfile::tempdir().unwrap();
        let stop = AtomicBool::default();
        for url in [
            "file:///etc/passwd",
            "https://127.0.0.1/x",
            "https://host.local/x",
            "http://images.example.org/x",
        ] {
            let res = import_with(d.path(), Source::Url(url.into()), &stop, |_, _| {
                panic!("unexpected network access")
            });
            assert!(matches!(res, Err(INVALID_URL)));
        }
        assert!(store(d.path(), b"<html>", &stop).is_err());
        assert!(!valid_size((8193, 1)) && !valid_size((8192, 8192)));
        let result = import_with(
            d.path(),
            Source::Url("https://images.example.org/photo".into()),
            &stop,
            |_, _| {
                stop.store(true, Ordering::Release);
                Some(super::super::PICTURES[0].thumbnail.to_vec())
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 0);
    }
}
