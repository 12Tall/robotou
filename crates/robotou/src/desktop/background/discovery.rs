//! Refresh public artwork indexes only while backgrounds are enabled.
//! All network addresses and disk names are constructed from validated digests.
use super::{
    atomic_write, cache,
    catalog::{landscape, Picture, PICTURES},
    minimal, AtomicWrite, Deserialize, Serialize,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::Value;
use std::{
    fs,
    io::{Cursor, Read},
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const HOST: &str = "https://img.xn--pssy23gqgbz2d718b.com";
const INDEX: &str = "https://xn--pssy23gqgbz2d718b.com/open-api/v1/works.json";
pub(super) const LIMIT: usize = 20 + minimal::LIMIT;
const MAX_THUMB: usize = 160 * 1024;
const MAX_SAVED: u64 = 8 * 1024 * 1024;

#[derive(Clone, Default)]
pub(super) struct Gallery {
    pub items: Arc<Vec<Artwork>>,
    pub imported: Arc<Vec<super::custom::Photo>>,
    pub refreshed: u64,
}

#[derive(Serialize, Deserialize, Clone)]
pub(super) struct Artwork {
    #[serde(default)]
    pub wallpaper: bool,
    name: String,
    pub artist: String,
    pub slug: String,
    pub digest: String,
    size: (u32, u32),
    bytes: usize,
    #[serde(with = "encoded")]
    thumb: Vec<u8>,
}

pub(super) mod encoded {
    use super::*;
    pub fn serialize<S: serde::Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        STANDARD
            .decode(String::deserialize(d)?)
            .map_err(serde::de::Error::custom)
    }
}

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn path() -> Option<PathBuf> {
    cache::root().map(|d| d.join("blue-gallery.json"))
}

fn valid_text(s: &str, max: usize) -> bool {
    !s.trim().is_empty() && s.chars().count() <= max && !s.chars().any(char::is_control)
}

impl Artwork {
    fn valid(&self) -> bool {
        let (w, h) = self.size;
        (!self.wallpaper
            || (minimal::key(&self.slug).as_ref() == Some(&self.digest)
                && self.bytes == minimal::MAX_BYTES))
            && self.digest.len() == 64
            && self
                .digest
                .bytes()
                .all(|v| v.is_ascii_hexdigit() && !v.is_ascii_uppercase())
            && (1024..=4096).contains(&w)
            && (900..=4096).contains(&h)
            && w * h <= 8_000_000
            && landscape(w, h)
            && h * 2 >= w
            && (1..=5 * 1024 * 1024).contains(&self.bytes)
            && valid_text(&self.name, 60)
            && valid_text(&self.artist, 36)
            && valid_text(&self.slug, 100)
            && self
                .slug
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
            && !PICTURES.iter().any(|p| p.sha256 == self.digest)
    }

    fn candidate(item: &Value) -> Option<Self> {
        let img = &item["image"];
        if item["license"]["type"] != "cc0"
            || item["characterIds"]
                .as_array()?
                .iter()
                .all(|c| c != "deepseek")
            || item["categoryIds"]
                .as_array()?
                .iter()
                .all(|c| c != "illustration" && c != "standing")
            || img["animated"] != false
            || img["format"] != "png"
        {
            return None;
        }
        let art = Self {
            wallpaper: false,
            name: item["name"].as_str()?.into(),
            artist: item["author"]["name"].as_str()?.into(),
            slug: item["slug"].as_str()?.into(),
            digest: img["sha256"].as_str()?.into(),
            size: (
                img["width"].as_u64()?.try_into().ok()?,
                img["height"].as_u64()?.try_into().ok()?,
            ),
            bytes: img["bytes"].as_u64()?.try_into().ok()?,
            thumb: vec![],
        };
        if !art.valid()
            || img["originalUrl"] != original(&art.digest)
            || img["thumbnailUrl"] != art.preview_url()
        {
            return None;
        }
        Some(art)
    }

    pub(super) fn wallpaper(id: &str, name: &str, thumb: Vec<u8>) -> Option<Self> {
        let art = Self {
            wallpaper: true,
            name: name.into(),
            artist: "上海藏原羚信息技术工作室".into(),
            slug: id.into(),
            digest: minimal::key(id)?,
            size: (1920, 1200),
            bytes: minimal::MAX_BYTES,
            thumb,
        };
        (art.valid()
            && art.valid_preview()
            && image::load_from_memory_with_format(&art.thumb, image::ImageFormat::WebP).is_ok())
        .then_some(art)
    }

    fn preview_url(&self) -> String {
        format!("{HOST}/thumbs/{}/{}.webp", &self.digest[..2], self.digest)
    }

    fn valid_preview(&self) -> bool {
        self.thumb.len() <= MAX_THUMB
            && image::ImageReader::with_format(Cursor::new(&self.thumb), image::ImageFormat::WebP)
                .into_dimensions()
                .is_ok_and(|(w, h)| {
                    (64..=640).contains(&w) && (64..=640).contains(&h) && landscape(w, h)
                })
    }
}

pub(super) fn original(digest: &str) -> String {
    format!("{HOST}/originals/{}/{}.png", &digest[..2], digest)
}

pub(super) fn get(url: &str, max: usize, seconds: u64) -> Option<Vec<u8>> {
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(seconds)))
            .timeout_connect(Some(Duration::from_secs(4)))
            .max_redirects(0)
            .user_agent(concat!("robotou/", env!("CARGO_PKG_VERSION")))
            .build(),
    );
    let mut response = agent.get(url).call().ok()?;
    if response.status() != 200 {
        return None;
    }
    let mut buf = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take(max as u64 + 1)
        .read_to_end(&mut buf)
        .ok()?;
    (buf.len() <= max).then_some(buf)
}

impl Gallery {
    pub(super) fn len(&self) -> usize {
        PICTURES.len() + self.items.len() + self.imported.len()
    }
    pub(super) fn picture(&self, i: usize) -> Picture<'_> {
        if let Some(pic) = PICTURES.get(i) {
            return *pic;
        }
        if i >= PICTURES.len() + self.items.len() {
            return self.imported[i - PICTURES.len() - self.items.len()].picture();
        }
        let art = &self.items[i - PICTURES.len()];
        Picture {
            name: &art.name,
            path: if art.wallpaper { &art.slug } else { "" },
            thumbnail: &art.thumb,
            sha256: &art.digest,
            bytes: art.bytes,
            size: art.size,
            center: 0.55,
            flip: false,
        }
    }

    pub(super) fn load() -> Self {
        let read = || {
            let p = path()?;
            if !p.symlink_metadata().ok()?.is_file() {
                return None;
            }
            let mut data = Vec::new();
            fs::File::open(p)
                .ok()?
                .take(MAX_SAVED + 1)
                .read_to_end(&mut data)
                .ok()?;
            if data.len() as u64 > MAX_SAVED {
                return None;
            }
            Self::from_cache(&data)
        };
        let mut gallery = read().unwrap_or_default();
        if let Some(dir) = super::custom::root() {
            gallery.imported = Arc::new(super::custom::load(&dir));
        }
        gallery
    }

    fn from_cache(data: &[u8]) -> Option<Self> {
        let (refreshed, mut items): (u64, Vec<Artwork>) = serde_json::from_slice(data).ok()?;
        if items.len() > LIMIT || items.iter().filter(|a| a.wallpaper).count() > minimal::LIMIT {
            return None;
        }
        // Keep fitting previews from previous versions available even offline.
        let mut seen = std::collections::HashSet::new();
        items.retain(|a| a.valid() && a.valid_preview() && seen.insert(a.digest.clone()));
        Some(Self {
            refreshed,
            items: Arc::new(items),
            imported: Arc::default(),
        })
    }

    fn fish(&self) -> Option<Vec<Artwork>> {
        let data = get(INDEX, 20 * 1024 * 1024, 25)?;
        let json: Value = serde_json::from_slice(&data).ok()?;
        let list = json["items"].as_array()?;
        if json["apiVersion"] != 1 || list.is_empty() || json["total"] != list.len() {
            return None;
        }
        let mut items = Vec::new();
        let mut fetched = 0;
        for mut art in list.iter().filter_map(Artwork::candidate) {
            if items.iter().any(|a: &Artwork| a.digest == art.digest) {
                continue;
            }
            if let Some(old) = self.items.iter().find(|a| a.digest == art.digest) {
                art.thumb = old.thumb.clone();
            } else {
                if fetched >= 5 {
                    continue;
                }
                fetched += 1;
                art.thumb = get(&art.preview_url(), MAX_THUMB, 6)?;
                if !art.valid_preview()
                    || image::load_from_memory_with_format(&art.thumb, image::ImageFormat::WebP)
                        .is_err()
                {
                    return None;
                }
            }
            items.push(art);
            if items.len() == LIMIT - minimal::LIMIT {
                break;
            }
        }
        // Treat an unexpected schema change or incomplete index as a failed
        // refresh. Never replace a usable offline collection with an empty one.
        if items.is_empty() && self.items.iter().any(|a| !a.wallpaper) {
            return None;
        }
        Some(items)
    }

    fn refresh(&self, keep: &[String]) -> Option<Self> {
        let refreshed = now();
        let fresh = minimal::discover(&self.items, refreshed / 86400);
        let fish = self.fish();
        if fish.is_none() && fresh.is_none() {
            return None;
        }
        let mut items = self
            .items
            .iter()
            .filter(|a| keep.contains(&a.digest))
            .cloned()
            .collect::<Vec<_>>();
        let mut add = |art: Artwork, limit: usize| {
            if items
                .iter()
                .filter(|a| a.wallpaper == art.wallpaper)
                .count()
                < limit
                && !items.iter().any(|a| a.digest == art.digest)
            {
                items.push(art);
            }
        };
        for art in fresh
            .unwrap_or_default()
            .into_iter()
            .chain(self.items.iter().filter(|a| a.wallpaper).cloned())
        {
            add(art, minimal::LIMIT);
        }
        for art in fish.unwrap_or_else(|| {
            self.items
                .iter()
                .filter(|a| !a.wallpaper)
                .cloned()
                .collect()
        }) {
            add(art, LIMIT - minimal::LIMIT);
        }
        let saved = serde_json::to_vec(&(refreshed, &items)).ok()?;
        let dest = path()?;
        atomic_write(&dest, &saved, AtomicWrite::Replace).ok()?;
        let next = Self {
            refreshed,
            items: Arc::new(items),
            imported: Arc::default(),
        };
        if let Some(dir) = dest.parent() {
            self.prune_retired(dir, &next);
        }
        Some(next)
    }

    fn prune_retired(&self, dir: &std::path::Path, next: &Self) {
        for old in self.items.iter() {
            if next.index_of(&old.digest).is_none() {
                let _ = cache::remove(dir, &old.digest, old.wallpaper);
            }
        }
    }
}

impl Gallery {
    pub(super) fn index_of(&self, digest: &str) -> Option<usize> {
        (0..self.len()).find(|&i| self.picture(i).sha256 == digest)
    }

    pub(super) fn due(&self) -> u64 {
        if self.refreshed > now() {
            return 0;
        }
        self.refreshed + 172800 + self.refreshed % 86400
    }
}

impl super::Background {
    pub(super) fn poll_discovery(&mut self, visible: bool) -> bool {
        if let Some(rx) = &self.refreshing {
            // Indices used by a pending render or download must remain stable.
            if self.reading.is_some()
                || self.work.is_some()
                || self.pending.is_some()
                || self.clear_pending
                || self.panel.confirming()
            {
                return false;
            }
            let gallery = match rx.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => return false,
                result => result.ok().flatten(),
            };
            self.refreshing = None;
            self.next_refresh = now() + 1800;
            if let Some(mut gallery) = gallery {
                // A manual import may have completed after this refresh started.
                gallery.imported = self.gallery.imported.clone();
                let old = self.settings.index;
                let was_hidden = self.excluded(old);
                let index = gallery.index_of(self.gallery.picture(old).sha256);
                self.next_refresh = gallery.due();
                // While a slide is loading, the previous frame may still point
                // into the old catalog. Do not carry a stale heart across refresh.
                if self.frame.as_ref().is_some_and(|(key, _)| key.index != old) {
                    self.frame = None;
                }
                self.gallery = gallery;
                self.panel.thumbs.clear();
                self.likes.reset_order();
                if index != Some(old) || was_hidden || self.excluded(old) {
                    self.frame = None;
                    self.select(index.unwrap_or(super::GROUP));
                }
            }
            return true;
        }
        if !visible
            || !self.settings.enabled
            || self.backup.active.is_some()
            || self.offline()
            || now() < self.next_refresh
        {
            return false;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let gallery = self.gallery.clone();
        let keep = gallery
            .items
            .iter()
            .filter(|art| self.likes.count(&art.digest) > 0 && !self.likes.hidden(&art.digest))
            .map(|art| art.digest.clone())
            .collect::<Vec<_>>();
        self.refreshing = Some(rx);
        let _ = std::thread::Builder::new()
            .name("background-gallery".into())
            .spawn(move || {
                let _ = tx.send(gallery.refresh(&keep));
            });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn record() -> Value {
        let digest = "ab".repeat(32);
        serde_json::json!({
            "name":"Blue", "slug":"whale-2","characterIds":["deepseek"],
            "license":{"type":"cc0"},"categoryIds":["standing"],"author":{"name":"Author"},
            "image":{"width":1600,"height":1000,"bytes":2500,"animated":false,"format":"png",
            "sha256":digest,"originalUrl":original(&digest),
            "thumbnailUrl":format!("{HOST}/thumbs/ab/{digest}.webp")}
        })
    }
    #[test]
    fn selection_requires_license_dimensions_and_digest_bound_urls() {
        let mut valid = record();
        assert!(Artwork::candidate(&valid).is_some());
        for (field, value) in [
            ("sha256", "../bad".into()),
            ("animated", true.into()),
            ("width", 200.into()),
            ("height", 5000.into()),
            ("bytes", 99999999.into()),
            ("originalUrl", "https://localhost/".into()),
            ("thumbnailUrl", "file:///tmp/image".into()),
        ] {
            let mut bad = record();
            bad["image"][field] = value;
            assert!(Artwork::candidate(&bad).is_none());
        }
        valid["license"]["type"] = "unknown".into();
        assert!(Artwork::candidate(&valid).is_none());
    }

    #[test]
    fn dynamic_gallery_switches_pages_and_preserves_likes() {
        use super::super::{cycle, Background, Settings};
        let mut art = Artwork::candidate(&record()).unwrap();
        art.thumb = PICTURES[5].thumbnail.to_vec();
        assert!(art.valid_preview());
        let mut bg = Background::with_settings(Settings::default());
        bg.gallery.items = Arc::new(vec![art.clone()]);
        let i = PICTURES.len();
        bg.select(i);
        assert_eq!(cycle(i, 1, bg.gallery.len()), 0);
        assert_eq!(cycle(0, -1, bg.gallery.len()), i);
        bg.likes.add(&art.digest);
        let mut new = art.clone();
        new.digest = "c".repeat(64);
        let (tx, rx) = std::sync::mpsc::channel();
        bg.refreshing = Some(rx);
        tx.send(Some(Gallery {
            items: Arc::new(vec![new, art]),
            refreshed: now(),
            ..Default::default()
        }))
        .ok()
        .unwrap();
        assert!(bg.poll_discovery(false));
        assert_eq!(bg.settings.index, i + 1);
        assert_eq!(bg.likes.count(bg.gallery.picture(i + 1).sha256), 1);
    }

    #[test]
    fn removed_image_cleanup_is_limited_to_previous_artwork() {
        let dir = tempfile::tempdir().unwrap();
        let art = Artwork::candidate(&record()).unwrap();
        let cached = dir.path().join(format!("{}.png", art.digest));
        let keep = dir.path().join("unrelated.png");
        fs::write(&cached, b"cached").unwrap();
        fs::write(&keep, b"other").unwrap();
        let old = Gallery {
            items: Arc::new(vec![art]),
            refreshed: 1,
            ..Default::default()
        };
        old.prune_retired(dir.path(), &old);
        assert!(cached.exists());
        old.prune_retired(dir.path(), &Gallery::default());
        assert!(!cached.exists() && keep.exists());
    }

    #[test]
    fn retired_slide_cannot_receive_a_like_after_gallery_refresh() {
        use super::super::{Background, Settings, GROUP};
        let art = Artwork::candidate(&record()).unwrap();
        let mut bg = Background::with_settings(Settings {
            enabled: true,
            ..Settings::default()
        });
        bg.gallery.items = Arc::new(vec![art]);
        bg.select(PICTURES.len());
        bg.pixels(32, 32);
        bg.frame = Some((bg.frame_key().unwrap(), vec![0; 1024]));
        bg.select(GROUP);
        let (tx, rx) = std::sync::mpsc::channel();
        bg.refreshing = Some(rx);
        tx.send(Some(Gallery::default())).ok().unwrap();
        assert!(bg.poll_discovery(false));
        assert!(bg.heart().is_none());
        bg.like_visible(PICTURES.len());
        assert!(bg.save_at.is_none());
    }

    #[test]
    fn old_gallery_keeps_wide_previews_and_drops_portrait_and_square_entries() {
        let mut wide = Artwork::candidate(&record()).unwrap();
        wide.thumb = PICTURES[super::super::GROUP].thumbnail.to_vec();
        let mut entries = vec![wide];
        for (w, h) in [(1086, 1448), (1254, 1254), (1200, 1150)] {
            let mut item = record();
            item["image"]["width"] = w.into();
            item["image"]["height"] = h.into();
            assert!(Artwork::candidate(&item).is_none());
            let mut old = entries[0].clone();
            old.size = (w, h);
            entries.push(old);
        }
        let data = serde_json::to_vec(&(125u64, entries)).unwrap();
        let gallery = Gallery::from_cache(&data).unwrap();
        assert_eq!(gallery.items.len(), 1);
        assert_eq!(gallery.items[0].size, (1600, 1000));
    }
}
