//! Optional pixel decorations for the same grid painted by panes. A capture lives for
//! one UI render only. Terminal and headless callers keep their original text cells.
use ratatui::{layout::Rect, style::Color};
use std::{
    cell::RefCell,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
};

// Optional host service for an add-on reading HTML tied to a vault generation.
// The add-on owns each renderer and drops it when its document goes away.
use std::sync::OnceLock;

pub enum HtmlFrame {
    Loading,
    Ready(crate::ScrollPosition),
    Failed,
}

pub enum HtmlLink {
    Anchor(usize),
    Url(String),
}

pub trait HtmlBody {
    /// Cell coordinates relative to the last painted body, excluding its toolbar.
    fn link_at(&self, column: u16, row: u16, top: usize) -> Option<HtmlLink>;
    fn paint(&mut self, area: Rect, first: usize) -> HtmlFrame;
    fn tick(&mut self) -> bool;
}

pub type MailImages = fn(&[u8], &std::sync::atomic::AtomicBool) -> Option<Vec<u8>>;
static MAIL_IMAGES: OnceLock<MailImages> = OnceLock::new();
pub fn register_mail_images(loader: MailImages) {
    let _ = MAIL_IMAGES.set(loader);
}
pub fn mail_images() -> Option<MailImages> {
    MAIL_IMAGES.get().copied()
}

pub type BodyRenderer = fn(String, u64) -> Box<dyn HtmlBody>;
static BODY_RENDERER: OnceLock<BodyRenderer> = OnceLock::new();

pub fn register_body_renderer(factory: BodyRenderer) {
    let _ = BODY_RENDERER.set(factory);
}

pub fn body_renderer() -> Option<BodyRenderer> {
    BODY_RENDERER.get().copied()
}

static METRICS: AtomicU32 = AtomicU32::new(0);
pub fn set_cell_size(value: Option<(u16, u16)>) {
    let (w, h) = value.unwrap_or_default();
    METRICS.store((u32::from(w) << 16) | u32::from(h), Ordering::Relaxed);
}
pub fn cell_size() -> Option<(u16, u16)> {
    let packed = METRICS.load(Ordering::Relaxed);
    let (w, h) = ((packed >> 16) as u16, packed as u16);
    (w != 0 && h != 0).then_some((w, h))
}

/// Pre-sized pixels. A document scrolls over one shared page buffer; photos
/// are centered at the exact pixel dimensions produced by the image worker.
#[derive(Clone, Debug)]
pub enum Raster {
    Photo(Arc<Vec<u8>>),
    /// Local images painted inside a modal, never behind it.
    ModalPhoto(Arc<Vec<u8>>),
    Page {
        rgba: Arc<Vec<u8>>,
        top: u32,
        /// Markdown uses light ink, unstyled HTML and PDF use dark ink.
        dark: bool,
    },
    /// A private note is painted only in its own plugin window.
    MemoBody {
        rgba: Arc<Vec<u8>>,
        top: u32,
    },
    /// Reader pixels belong to Mail's layer, never to a document behind it.
    MailBody {
        rgba: Arc<Vec<u8>>,
        top: u32,
    },
}

/// Edges meeting a commit marker. A tip or root may end inside its cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CommitNode {
    pub head: bool,
    pub above: bool,
    pub below: bool,
    pub left: bool,
    pub right: bool,
}

#[derive(Clone, Debug)]
pub enum Graphic {
    /// Blend only the matching cell background with the desktop wallpaper.
    Backdrop {
        area: Rect,
        color: Color,
        opacity: u8,
    },
    /// Desktop treatment of a cell surface. Text terminals keep their original cells.
    Rounded { area: Rect, outline: bool },
    Icon {
        x: u16,
        y: u16,
        symbol: &'static str,
        color: Color,
    },
    Graph {
        x: u16,
        y: u16,
        glyph: char,
        color: Color,
        node: Option<CommitNode>,
    },
    Raster {
        area: Rect,
        width: u32,
        height: u32,
        pixels: Raster,
    },
    Image {
        area: Rect,
        width: u32,
        height: u32,
        rgba: Arc<[u8]>,
    },
}
thread_local! {
    static SCENE: RefCell<Option<Vec<Graphic>>> = const { RefCell::new(None) };
}
pub fn capture<R>(f: impl FnOnce() -> R) -> (R, Vec<Graphic>) {
    struct Reset(Option<Vec<Graphic>>);
    impl Drop for Reset {
        fn drop(&mut self) {
            SCENE.replace(self.0.take());
        }
    }
    let _guard = Reset(SCENE.replace(Some(Vec::new())));
    let value = f();
    (value, SCENE.take().unwrap_or_default())
}
fn record(g: Graphic) {
    SCENE.with_borrow_mut(|scene| {
        if let Some(v) = scene {
            v.push(g)
        }
    });
}
pub fn backdrop(area: Rect, color: Color, opacity: u8) {
    if !area.is_empty() {
        record(Graphic::Backdrop {
            area,
            color,
            opacity,
        });
    }
}
pub fn rounded(area: Rect, outline: bool) {
    if !area.is_empty() {
        record(Graphic::Rounded { area, outline });
    }
}
pub fn icon(x: u16, y: u16, symbol: &'static str, color: Color) {
    record(Graphic::Icon {
        x,
        y,
        symbol,
        color,
    });
}
pub fn graph(x: u16, y: u16, glyph: char, color: Color, node: Option<CommitNode>) {
    record(Graphic::Graph {
        x,
        y,
        glyph,
        color,
        node,
    });
}
pub fn raster(area: Rect, width: u32, height: u32, pixels: Raster) {
    let (channels, len, start) = match &pixels {
        Raster::Photo(rgb) | Raster::ModalPhoto(rgb) => (3, rgb.len(), 0),
        Raster::Page { rgba, top, .. }
        | Raster::MemoBody { rgba, top }
        | Raster::MailBody { rgba, top } => (4, rgba.len(), *top),
    };
    if !area.is_empty()
        && width > 0
        && height > start
        && (width as usize)
            .checked_mul(height as usize)
            .and_then(|size| size.checked_mul(channels))
            == Some(len)
    {
        record(Graphic::Raster {
            area,
            width,
            height,
            pixels,
        });
    }
}

pub fn image(area: Rect, width: u32, height: u32, rgba: Arc<[u8]>) {
    if !area.is_empty()
        && width > 0
        && height > 0
        && (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            == Some(rgba.len())
    {
        record(Graphic::Image {
            area,
            width,
            height,
            rgba,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_records_graphics_in_order_and_ignores_calls_outside_capture() {
        icon(99, 99, "outside", Color::Reset);
        let (value, scene) = capture(|| {
            icon(1, 2, "!", Color::Red);
            graph(3, 4, '│', Color::Blue, None);
            17
        });

        assert_eq!(value, 17);
        assert_eq!(scene.len(), 2);
        assert!(matches!(
            &scene[0],
            Graphic::Icon {
                x: 1,
                y: 2,
                symbol: "!",
                color: Color::Red
            }
        ));
        assert!(matches!(
            &scene[1],
            Graphic::Graph {
                x: 3,
                y: 4,
                glyph: '│',
                color: Color::Blue,
                node: None
            }
        ));
    }

    #[test]
    fn nested_capture_is_isolated_and_restores_the_outer_scene() {
        let (inner, outer) = capture(|| {
            icon(1, 1, "outer-before", Color::Green);
            let (_, inner) =
                capture(|| graph(2, 2, '*', Color::Yellow, Some(CommitNode::default())));
            icon(3, 3, "outer-after", Color::Cyan);
            inner
        });

        assert_eq!(outer.len(), 2);
        assert!(matches!(&outer[0], Graphic::Icon { x: 1, .. }));
        assert!(matches!(&outer[1], Graphic::Icon { x: 3, .. }));
        assert_eq!(inner.len(), 1);
        assert!(matches!(&inner[0], Graphic::Graph { x: 2, .. }));
    }

    #[test]
    fn image_capture_accepts_only_complete_nonempty_rgba_images() {
        let rgba: Arc<[u8]> = Arc::from([1, 2, 3, 4, 5, 6, 7, 8]);
        let (_, scene) = capture(|| {
            image(Rect::new(4, 5, 2, 1), 2, 1, Arc::clone(&rgba));
            image(Rect::new(0, 0, 0, 1), 2, 1, Arc::clone(&rgba));
            image(Rect::new(0, 0, 1, 1), 2, 1, Arc::from([0; 4]));
        });

        assert_eq!(scene.len(), 1);
        match &scene[0] {
            Graphic::Image {
                area,
                width,
                height,
                rgba: recorded,
            } => {
                assert_eq!(*area, Rect::new(4, 5, 2, 1));
                assert_eq!((*width, *height), (2, 1));
                assert!(Arc::ptr_eq(recorded, &rgba));
            }
            other => panic!("expected image, got {other:?}"),
        }
    }
}
