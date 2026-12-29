//! Build a reusable, precomposited pixel buffer off the UI thread.
use super::{
    catalog::Picture,
    paint::{blend, BG},
};
use image::{imageops, RgbaImage};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Frame {
    pub width: usize,
    pub height: usize,
    pub index: usize,
    pub opacity: u8,
    pub blur: u8,
    pub original: bool,
}

pub(super) fn preview(pic: &Picture) -> RgbaImage {
    image::load_from_memory_with_format(pic.thumbnail, image::ImageFormat::WebP)
        .map(|image| image.into_rgba8())
        .unwrap_or_else(|_| RgbaImage::new(16, 16))
}

fn rgb([r, g, b, a]: [u8; 4]) -> u32 {
    blend(BG, u32::from_be_bytes([0, r, g, b]), a)
}

pub(super) fn thumbnail(pic: &Picture, w: u32, h: u32) -> Vec<u32> {
    let source = preview(pic);
    let (iw, ih) = source.dimensions();
    let (center, flip) = (pic.center, pic.flip);
    let ratio = (iw as f32 / w as f32).min(ih as f32 / h as f32);
    let cw = ((w as f32 * ratio) as u32).max(1);
    let ch = ((h as f32 * ratio) as u32).max(1);
    let x = (center * iw as f32 - cw as f32 / 2.).clamp(0., iw.saturating_sub(cw) as f32) as u32;
    let y = if pic.imported() {
        ih.saturating_sub(ch) / 2
    } else {
        0
    };
    let view = imageops::crop_imm(&source, x, y, cw.min(iw), ch.min(ih));
    let mut out = imageops::resize(&*view, w, h, imageops::FilterType::Triangle);
    if flip {
        imageops::flip_horizontal_in_place(&mut out);
    }
    out.pixels().map(|p| rgb(p.0)).collect()
}

fn smooth(value: f32) -> f32 {
    let t = value.clamp(0., 1.);
    t * t * (3. - 2. * t)
}

pub(super) fn compose(key: Frame, pic: &Picture, img: &RgbaImage) -> Vec<u32> {
    let (w, h) = (key.width as f32, key.height as f32);
    let aspect = img.width() as f32 / img.height() as f32;
    let anchor = w * if w < 800. { 0.74 } else { 0.71 };
    let (center, flip) = (pic.center, pic.flip);
    let right = if flip { center } else { 1. - center };
    let width = (w * 0.81).max(h * aspect).max((w - anchor) / right);
    let height = width / aspect;
    let scale = img.width() as f32 / width;
    let blurred;
    let src = if key.blur == 0 {
        img
    } else {
        blurred = imageops::fast_blur(img, (key.blur as f32 * scale).clamp(0.5, 32.));
        &blurred
    };
    let mut out = vec![BG; key.width * key.height];
    let columns: Vec<_> = (0..key.width)
        .map(|x| {
            let offset = (x as f32 - anchor) / width;
            let u = center + if flip { -offset } else { offset };
            // Feather the edge nearest the text, keeping the right edge filled.
            let ramp = smooth((x as f32 / w - 0.18) / 0.5);
            let edge = if offset >= 0. {
                1.
            } else {
                smooth(u.min(1. - u) / 0.08)
            };
            let opacity = key.opacity as f32 * 0.01 * ramp * edge;
            ((u * src.width() as f32).floor() as i32, opacity)
        })
        .collect();
    for (y, row) in out.chunks_exact_mut(key.width).enumerate() {
        let row_y = if pic.imported() {
            y as f32 + (height - h).max(0.) / 2.
        } else {
            y as f32
        };
        let v = row_y / height;
        if v >= 1. {
            break;
        }
        let fade = ((1. - v) * 6.).clamp(0., 1.);
        let sy = ((row_y * scale) as u32).min(src.height() - 1);
        for (pixel, &(sx, alpha)) in row.iter_mut().zip(&columns) {
            if alpha == 0. || sx < 0 || sx as u32 >= src.width() {
                continue;
            }
            let [r, g, b, a] = src.get_pixel(sx as u32, sy).0;
            *pixel = blend(
                BG,
                u32::from_be_bytes([0, r, g, b]),
                (alpha * fade * a as f32) as u8,
            );
        }
    }
    out
}
