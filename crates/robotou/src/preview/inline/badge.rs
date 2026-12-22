//! Two title cells. The text symbol under the image remains the fallback.
//! Only icon shapes, a notification dot and a timer enter the image.
use super::{App, Paint, Placement, Protocol, Rect, RgbImage};
use crate::{app::Launcher, modes::Mode, ui};
use std::{cell::RefCell, sync::Arc};

type Tile = (u64, Arc<str>);
thread_local! {
    static LAST: RefCell<Option<Tile>> = const {RefCell::new(None)};
}

pub(super) fn paint(app: &App, screen: Rect) -> Option<Paint> {
    if app.image_display.protocol != Protocol::Kitty
        || !matches!(app.mode, Mode::Normal)
        || screen.width < 32
        || screen.height < 8
    {
        return None;
    }
    let pane = app.panes.get(&app.modal_pane()?)?;
    let (kind, color) = match app.modal? {
        Launcher::Mail => (1, [24, 112, 205]),
        Launcher::Otp => (2, [103, 75, 195]),
        Launcher::Addon("calendar") => (3, [190, 66, 68]),
        Launcher::Addon("todo") => (4, [6, 132, 112]),
        _ => return None,
    };
    let (cw, ch) = app.image_display.cell;
    if !(4..=64).contains(&cw) || !(8..=128).contains(&ch) {
        return None;
    }
    let (width, height) = (u32::from(cw) * 2, u32::from(ch));
    let unread = kind == 1 && pane.launcher_badge().is_some_and(|count| count > 0);
    let remaining = pane.countdown_percent();
    let state = if unread {
        102
    } else {
        remaining.map_or(0, |n| n.saturating_add(1))
    };
    let id = 0x00e0_0000
        | (u64::from(state) << 24)
        | (kind << 16)
        | (u64::from(cw) << 8)
        | u64::from(ch);
    let data = LAST.with(|slot| {
        if let Some((_, data)) = slot.borrow().as_ref().filter(|(key, _)| *key == id) {
            return Some(data.clone());
        }
        let image = RgbImage::from_fn(width, height, |x, y| {
            if unread {
                let dx = (x as f32 + 0.5) * 16. / width as f32 - 12.5;
                let dy = (y as f32 + 0.5) * 16. / height as f32 - 3.5;
                let radius = dx.hypot(dy);
                if radius < 3.0 {
                    return image::Rgb(if radius < 2.2 {
                        [255, 75, 58]
                    } else {
                        [255; 3]
                    });
                }
            }
            if let Some(percent) = remaining.filter(|_| y >= height - height.div_ceil(8)) {
                return image::Rgb(if x * 100 >= u32::from(percent) * width {
                    [43, 33, 80]
                } else if percent <= 15 {
                    [255, 126, 91]
                } else {
                    [108, 252, 223]
                });
            }
            // Supersample the glyph so diagonal strokes survive small cells.
            let mut ink = 0;
            for dy in [0.25, 0.75] {
                for dx in [0.25, 0.75] {
                    let x = (x as f32 + dx) * 16. / width as f32;
                    let y = (y as f32 + dy) * 16. / height as f32;
                    let d = (x - 8.).abs();
                    let mark = match kind {
                        1 => {
                            d < 6.
                                && (3.5..12.5).contains(&y)
                                && (d > 4.6
                                    || !(5.0..11.).contains(&y)
                                    || (y + 0.7 * d - 9.).abs() < 0.9)
                        }
                        2 => {
                            (d < 4.6
                                && (7.0..13.).contains(&y)
                                && !(d < 0.9 && (8.5..11.5).contains(&y)))
                                || (y < 7. && (1.7..3.4).contains(&d.hypot((y - 6.).min(0.))))
                        }
                        3 => {
                            d < 5.5
                                && (3.0..13.5).contains(&y)
                                && (d > 4. || y < 6. || y > 12. || ((y - 9.).abs() < 1. && d < 3.))
                        }
                        _ => (2.5..14.).contains(&x) && (y + (x - 6.).abs() - 11.8).abs() < 1.4,
                    };
                    ink += u16::from(mark);
                }
            }
            image::Rgb(color.map(|v: u8| ((u16::from(v) * (4 - ink) + 255 * ink) / 4) as u8))
        });
        let data = super::graphics::encode(Protocol::Kitty, &image).ok()?;
        slot.replace(Some((id, data.clone())));
        Some(data)
    })?;
    let outer = ui::modal_area(screen, app.hint_row()).outer;
    Some(Paint {
        data,
        placement: Placement {
            id,
            protocol: Protocol::Kitty,
            x: outer.x + 1,
            y: outer.y,
            cols: 2,
            rows: 1,
            width,
            height,
        },
    })
}
