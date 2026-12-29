//! Public desktop previews only. Page data never controls a host or a local path.
use super::discovery::{get, Artwork};
use sha2::{Digest, Sha256};

const PAGES: [&str; 2] = [
    "https://bz.zzzmh.cn/gallery?cat=%E4%BA%8C%E6%AC%A1%E5%85%83&type=%E5%8E%9A%E6%B6%82",
    "https://bz.zzzmh.cn/gallery?cat=%E4%BA%8C%E6%AC%A1%E5%85%83&type=%E6%B5%93%E5%BD%A9",
];
const CDN: &str = "https://imageai.zzzmh.cn/wallpaper/desktop/view";
pub(super) const LIMIT: usize = 12;
pub(super) const MAX_BYTES: usize = 5 * 1024 * 1024;

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

pub(super) fn key(id: &str) -> Option<String> {
    valid_id(id).then(|| {
        format!(
            "{:x}",
            Sha256::digest(format!("bz.zzzmh.cn/wallpaper/{id}"))
        )
    })
}

fn cards(html: &str) -> Vec<(&str, &str, &str)> {
    let prefix = format!("src=\"{CDN}/small/");
    html.split("<a class=\"card\"")
        .skip(1)
        .filter_map(|card| {
            let card = card.split_once("</a>")?.0;
            let id = card.split_once("data-pid=\"")?.1.split_once('"')?.0;
            let thumb = card.split_once(&prefix)?.1.split_once(".webp\"")?.0;
            let name = card
                .split_once("<div class=\"cap\"><span>")?
                .1
                .split_once("</span>")?
                .0;
            (valid_id(id) && valid_id(thumb) && !name.contains('<')).then_some((id, thumb, name))
        })
        .take(48)
        .collect()
}

pub(super) fn fetch(id: &str) -> Option<Vec<u8>> {
    key(id)?;
    let page = get(
        &format!("https://bz.zzzmh.cn/wallpaper/{id}"),
        512 * 1024,
        6,
    )?;
    let html = std::str::from_utf8(&page).ok()?;
    let hash = html
        .split_once(&format!(
            r#"<meta property="og:image" content="{CDN}/large/"#
        ))?
        .1
        .split_once(".webp\"")?
        .0;
    if !valid_id(hash) {
        return None;
    }
    get(&format!("{CDN}/large/{hash}.webp"), MAX_BYTES, 8)
}

// Add two thumbnails per page at most. Keep existing previews if either
// index is unavailable, and interleave the new entries in one gallery.
pub(super) fn discover(old: &[Artwork], day: u64) -> Option<Vec<Artwork>> {
    let mut found = Vec::new();
    let mut reached = false;
    for page in PAGES {
        let Some(html) = get(page, 512 * 1024, 8).and_then(|b| String::from_utf8(b).ok()) else {
            continue;
        };
        let list = cards(&html);
        if list.is_empty() {
            continue;
        }
        let mut attempts = 0;
        for (id, thumb, name) in list
            .iter()
            .cycle()
            .skip(day as usize % list.len())
            .take(list.len())
            .copied()
        {
            if old
                .iter()
                .chain(&found)
                .any(|a| a.wallpaper && a.slug == id)
            {
                reached = true;
                continue;
            }
            attempts += 1;
            if attempts > 2 {
                break;
            }
            if let Some(art) = get(&format!("{CDN}/small/{thumb}.webp"), 160 * 1024, 6)
                .and_then(|data| Artwork::wallpaper(id, name, data))
            {
                reached = true;
                found.push(art);
            }
        }
    }
    if found.len() == 4 {
        found.swap(1, 2);
    }
    reached.then_some(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accept_only_fixed_cdn_desktop_cards() {
        let id = "a".repeat(32);
        let html = format!(
            r#"<a class="card" data-pid="{id}"><img src="{CDN}/small/{id}.webp"><div class="cap"><span>夜色</span></div></a>"#
        );
        assert_eq!(cards(&html), [(id.as_str(), id.as_str(), "夜色")]);
        for bad in [
            html.replace("desktop", "mobile"),
            html.replace(&id, "../a"),
            html.replace("imageai.", "invalid."),
        ] {
            assert!(cards(&bad).is_empty());
        }
    }
    #[test]
    #[ignore = "requires the two public wallpaper pages"]
    fn live_minimal_gallery_previews_and_originals() {
        for page in PAGES {
            let html = String::from_utf8(get(page, 512 * 1024, 10).unwrap()).unwrap();
            let (id, preview, name) = cards(&html)[0];
            let thumb = get(&format!("{CDN}/small/{preview}.webp"), 160 * 1024, 8).unwrap();
            let art = Artwork::wallpaper(id, name, thumb).unwrap();
            let gallery = super::super::Gallery {
                items: std::sync::Arc::new(vec![art]),
                refreshed: 1,
                ..Default::default()
            };
            let pic = gallery.picture(super::super::PICTURES.len());
            let dir = tempfile::tempdir().unwrap();
            let (img, _) =
                super::super::cache::load(&pic, Some(dir.path()), |_| fetch(id)).unwrap();
            assert!(super::super::catalog::landscape(img.width(), img.height()));
            assert!(
                super::super::cache::load(&pic, Some(dir.path()), |_| panic!("offline")).is_some()
            );
        }
    }
}
