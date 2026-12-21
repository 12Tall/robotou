//! Bounded image decoding shared by local previews and the scoped host service.
//! The wire contains only PNG tiles and numeric geometry, never terminal commands.
use crate::proto::FileVersion;
use image::{imageops, DynamicImage, ImageDecoder, ImageFormat, ImageReader, RgbImage};
use serde::{Deserialize, Serialize};
use std::io::{self, Cursor, Read};

pub const CAP: &str = "image-preview-v1";
pub const PAN_CAP: &str = "image-pan-v1";
pub const MAX_SOURCE: u64 = 64 << 20;
pub const MAX_WIRE: u64 = 40 << 20;
const TILE: u32 = 512;
const MAX_PIXELS: u64 = 32_000_000;
pub const MAX_VIEW: u64 = 4096 * 2304;

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid or oversized image preview",
    )
}

pub fn decode(bytes: &[u8]) -> io::Result<RgbImage> {
    if bytes.len() as u64 > MAX_SOURCE {
        return Err(invalid());
    }
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    if !matches!(
        reader.format(),
        Some(ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::Gif)
    ) {
        return Err(invalid());
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(32768);
    limits.max_image_height = Some(32768);
    limits.max_alloc = Some(128 << 20);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(|_| invalid())?;
    let (w, h) = decoder.dimensions();
    if w == 0
        || h == 0
        || u64::from(w) * u64::from(h) > MAX_PIXELS
        || decoder.total_bytes() > 128 << 20
    {
        return Err(invalid());
    }
    let orientation = decoder.orientation().map_err(|_| invalid())?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(|_| invalid())?;
    image.apply_orientation(orientation);
    if !image.color().has_alpha() {
        return Ok(image.into_rgb8());
    }
    let rgba = image.into_rgba8();
    Ok(RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [r, g, b, a] = rgba.get_pixel(x, y).0;
        let bg = if (x / 12 + y / 12) % 2 == 0 { 192 } else { 224 };
        image::Rgb(
            [r, g, b].map(|c| {
                ((u32::from(c) * u32::from(a) + bg * u32::from(255 - a) + 127) / 255) as u8
            }),
        )
    }))
}

/// Zoom is measured in thousandths. Zero fits the complete image. Center is in source pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct View {
    pub width: u32,
    pub height: u32,
    pub zoom: u32,
    pub center: Option<(u32, u32)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shape {
    pub source: (u32, u32),
    pub origin: (u32, u32),
    pub crop: (u32, u32),
    pub size: (u32, u32),
    pub scale: u32,
}
impl View {
    pub fn validate(self) -> io::Result<()> {
        if self.width == 0
            || self.height == 0
            || self.width > 8192
            || self.height > 8192
            || self.zoom > 16000
            || u64::from(self.width) * u64::from(self.height) > MAX_VIEW
        {
            return Err(invalid());
        }
        Ok(())
    }
    pub fn shape(self, source: (u32, u32)) -> io::Result<Shape> {
        self.validate()?;
        let (w, h) = source;
        if w == 0 || h == 0 || w > 32768 || h > 32768 || u64::from(w) * u64::from(h) > MAX_PIXELS {
            return Err(invalid());
        }
        let scale = if self.zoom == 0 {
            (self.width as f64 / w as f64)
                .min(self.height as f64 / h as f64)
                .min(1.0)
        } else {
            self.zoom as f64 / 1000.
        };
        let (cx, cy) = self.center.unwrap_or((w / 2, h / 2));
        let axis = |total: u32, available: u32, center: u32| {
            let count = if self.zoom == 0 {
                total
            } else {
                ((available as f64 / scale).ceil() as u32).clamp(1, total)
            };
            let start = center.saturating_sub(count / 2).min(total - count);
            let shown = ((count as f64 * scale).round() as u32).clamp(1, available);
            (start, count, shown)
        };
        let (x, cw, width) = axis(w, self.width, cx);
        let (y, ch, height) = axis(h, self.height, cy);
        Ok(Shape {
            source,
            origin: (x, y),
            crop: (cw, ch),
            size: (width, height),
            scale: ((scale * 1000.).round() as u32).max(1),
        })
    }
}

pub struct Frame {
    pub shape: Shape,
    pub rgb: RgbImage,
}
pub fn render(source: &RgbImage, view: View) -> io::Result<Frame> {
    let shape = view.shape(source.dimensions())?;
    let (x, y) = shape.origin;
    let (w, h) = shape.crop;
    let crop = imageops::crop_imm(source, x, y, w, h);
    let rgb = if shape.size == shape.crop {
        crop.to_image()
    } else {
        // Shrink before the final interpolation to bound the intermediate buffers.
        let (tw, th) = shape.size;
        if w > tw.saturating_mul(3) || h > th.saturating_mul(3) {
            imageops::thumbnail(&*crop, tw, th)
        } else {
            imageops::resize(
                &*crop,
                tw,
                th,
                if shape.scale > 1000 {
                    imageops::FilterType::Nearest
                } else {
                    imageops::FilterType::Triangle
                },
            )
        }
    };
    Ok(Frame { shape, rgb })
}

pub fn png(rgb: &RgbImage) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    rgb.write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .map_err(io::Error::other)?;
    Ok(bytes)
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct Opened {
    pub channel: u32,
    pub source: (u32, u32),
    pub version: FileVersion,
    #[serde(default)]
    pub reused: bool,
}

/// A client may only reference its last complete, source-resolution viewport.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Base {
    pub view: View,
    pub version: FileVersion,
}
pub struct Previous {
    pub base: Base,
    pub rgb: RgbImage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Overlap {
    src: (u32, u32),
    dst: (u32, u32),
    size: (u32, u32),
}
pub(crate) fn overlap(
    base: Base,
    view: View,
    version: FileVersion,
    source: (u32, u32),
) -> Option<Overlap> {
    if base.version != version || base.view.zoom != 1000 || view.zoom != 1000 {
        return None;
    }
    let old = base.view.shape(source).ok()?;
    let new = view.shape(source).ok()?;
    let axis = |a: u32, b: u32, wa: u32, wb: u32| {
        let start = a.max(b);
        let len = (a + wa).min(b + wb).checked_sub(start)?;
        (len != 0).then_some((start - a, start - b, len))
    };
    let (sx, dx, w) = axis(old.origin.0, new.origin.0, old.size.0, new.size.0)?;
    let (sy, dy, h) = axis(old.origin.1, new.origin.1, old.size.1, new.size.1)?;
    Some(Overlap {
        src: (sx, sy),
        dst: (dx, dy),
        size: (w, h),
    })
}

// Partition the complement of the shared rectangle into disjoint strips.
// The receiver derives the same tile order without trusting wire coordinates.
fn missing(
    size: (u32, u32),
    shared: Option<Overlap>,
) -> impl Iterator<Item = (u32, u32, u32, u32)> {
    let (w, h) = size;
    let (x, y, cw, ch) = shared.map_or((0, 0, 0, 0), |o| (o.dst.0, o.dst.1, o.size.0, o.size.1));
    [
        (0, 0, w, y),
        (0, y + ch, w, h - y - ch),
        (0, y, x, ch),
        (x + cw, y, w - x - cw, ch),
    ]
    .into_iter()
    .flat_map(|(x, y, w, h)| tiles((w, h)).map(move |(i, j, a, b)| (x + i, y + j, a, b)))
}

fn tiles((w, h): (u32, u32)) -> impl Iterator<Item = (u32, u32, u32, u32)> {
    (0..h).step_by(TILE as usize).flat_map(move |y| {
        (0..w)
            .step_by(TILE as usize)
            .map(move |x| (x, y, TILE.min(w - x), TILE.min(h - y)))
    })
}

pub(crate) fn pack(frame: &Frame, shared: Option<Overlap>) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for (x, y, w, h) in missing(frame.shape.size, shared) {
        let tile = png(&imageops::crop_imm(&frame.rgb, x, y, w, h).to_image())?;
        bytes.extend_from_slice(&(tile.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&tile);
        if bytes.len() as u64 > MAX_WIRE {
            return Err(invalid());
        }
    }
    Ok(bytes)
}

pub(crate) fn unpack(
    mut bytes: &[u8],
    shape: Shape,
    reuse: Option<(&Previous, Overlap)>,
) -> io::Result<Frame> {
    let mut rgb = RgbImage::new(shape.size.0, shape.size.1);
    if let Some((previous, o)) = reuse {
        if previous.rgb.dimensions() != previous.base.view.shape(shape.source)?.size {
            return Err(invalid());
        }
        let region = imageops::crop_imm(&previous.rgb, o.src.0, o.src.1, o.size.0, o.size.1);
        imageops::replace(&mut rgb, &*region, o.dst.0.into(), o.dst.1.into());
    }
    for (x, y, w, h) in missing(shape.size, reuse.map(|(_, o)| o)) {
        let mut len = [0; 4];
        bytes.read_exact(&mut len)?;
        let n = u32::from_be_bytes(len) as usize;
        if n > 2 << 20 || n > bytes.len() {
            return Err(invalid());
        }
        let mut reader = ImageReader::with_format(Cursor::new(&bytes[..n]), ImageFormat::Png);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(w);
        limits.max_image_height = Some(h);
        limits.max_alloc = Some(8 << 20);
        reader.limits(limits);
        let tile = reader.decode().map_err(|_| invalid())?.into_rgb8();
        if tile.dimensions() != (w, h) {
            return Err(invalid());
        }
        imageops::replace(&mut rgb, &tile, x.into(), y.into());
        bytes = &bytes[n..];
    }
    if !bytes.is_empty() {
        return Err(invalid());
    }
    Ok(Frame { shape, rgb })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn terminal_image_fit_original_and_clamped_pan() {
        let mut v = View {
            width: 960,
            height: 540,
            ..Default::default()
        };
        assert_eq!(v.shape((3840, 2160)).unwrap().scale, 250);
        v.zoom = 1000;
        assert_eq!(v.shape((3840, 2160)).unwrap().origin, (1440, 810));
        v.center = Some((u32::MAX, 0));
        assert_eq!(v.shape((3840, 2160)).unwrap().origin, (2880, 0));
        assert!(v.shape((32000, 32000)).is_err());
        v.height = u32::MAX;
        assert!(v.validate().is_err());
    }
    #[test]
    fn terminal_image_decodes_each_supported_format_and_refuses_corruption() {
        let img = RgbImage::from_pixel(32, 21, image::Rgb([80, 10, 90]));
        for format in [ImageFormat::Jpeg, ImageFormat::Png, ImageFormat::Gif] {
            let mut bytes = Cursor::new(Vec::new());
            img.write_to(&mut bytes, format).unwrap();
            let buf = bytes.into_inner();
            assert_eq!(decode(&buf).unwrap().dimensions(), (32, 21));
            assert!(decode(&buf[..8]).is_err());
        }
        let frame = render(
            &img,
            View {
                width: 16,
                height: 16,
                ..Default::default()
            },
        )
        .unwrap();
        let mut data = pack(&frame, None).unwrap();
        assert_eq!(unpack(&data, frame.shape, None).unwrap().rgb, frame.rgb);
        data.push(1);
        assert!(unpack(&data, frame.shape, None).is_err());
        assert!(unpack(&[255; 4], frame.shape, None).is_err());
    }
}

#[cfg(test)]
mod pan_tests {
    use super::*;
    #[test]
    fn terminal_image_reuses_only_matching_original_pixels() {
        let src = RgbImage::from_fn(1600, 900, |x, y| {
            let n = (x + y * 1600).wrapping_mul(73856093);
            image::Rgb([n as u8, (n >> 13) as u8, (n >> 21) as u8])
        });
        let version = FileVersion {
            size: 100,
            mtime: Some(1),
            hash: 456,
        };
        let view = View {
            width: 960,
            height: 540,
            zoom: 1000,
            center: Some((640, 400)),
        };
        let base = Base { view, version };
        let old = Previous {
            base,
            rgb: render(&src, view).unwrap().rgb,
        };
        for (dx, dy) in [(0, 0), (192, 0), (-100, -90), (0, 90), (192, -70)] {
            let next = View {
                center: Some(((640i32 + dx) as u32, (400i32 + dy) as u32)),
                ..view
            };
            let target = render(&src, next).unwrap();
            let shared = overlap(base, next, version, src.dimensions()).unwrap();
            let partial = pack(&target, Some(shared)).unwrap();
            let reconstructed = unpack(&partial, target.shape, Some((&old, shared))).unwrap();
            assert_eq!(reconstructed.rgb, target.rgb);
            if dx == 192 && dy == 0 {
                let full = pack(&target, None).unwrap();
                println!(
                    "960x540: full {} bytes, pan 192px {} bytes",
                    full.len(),
                    partial.len()
                );
                assert!(partial.len() * 3 < full.len());
            }
            if dx == 0 && dy == 0 {
                assert!(partial.is_empty());
            }
        }
        assert!(overlap(
            base,
            view,
            FileVersion {
                hash: 457,
                ..version
            },
            src.dimensions()
        )
        .is_none());
        assert!(overlap(base, View { zoom: 1250, ..view }, version, src.dimensions()).is_none());
        assert!(overlap(
            base,
            View {
                width: 150,
                center: Some((1520, 0)),
                ..view
            },
            version,
            src.dimensions()
        )
        .is_none());
    }
}
