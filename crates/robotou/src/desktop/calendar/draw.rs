use super::{Painter, Size, Snapshot, HEIGHT, WIDTH};
use crate::desktop::paint::Canvas;
use crate::personal::day_info;
use chrono::{Datelike, NaiveDate};
use robotou_core::i18n::tr;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const TEXT: u32 = 0xe5effa;
const DIM: u32 = 0xa0b6ce;
const TEAL: u32 = 0x60e4c3;
const WEEKEND: u32 = 0xffb68e;
const LINE: u32 = 0x426074;
const BG: u32 = 0x101a29;
const CELL: usize = 9;
const SMALL: usize = 7;
const FESTIVAL: u32 = 0xffd178;
const LUNAR: u32 = 0x8ea7bf;
const AGENDA: usize = 322;

fn center(col: usize) -> usize {
    73 + col * 51
}

// Each caption has 51 pixels. Three Chinese characters or seven narrow letters fit.
// English names are expanded in today's heading.
fn caption(name: &str) -> &str {
    match name {
        "New Year’s Day" => "NY Day",
        "Labour Day" => "Labour",
        "National Day" => "Nat’l",
        "Spring Festival" => "CNY",
        "Lantern Festival" => "Lantern",
        "Dragon Boat Festival" => "Duanwu",
        "Mid-Autumn Festival" => "Moon",
        "Double Ninth Festival" => "Ninth",
        "Laba Festival" => "Laba",
        "Lunar New Year’s Eve" => "Eve",
        "Start of Spring" => "Spring",
        "Start of Summer" => "Summer",
        "Start of Autumn" => "Autumn",
        "Start of Winter" => "Winter",
        "Spring Equinox" => "Sp. Eq.",
        "Autumn Equinox" => "Au. Eq.",
        "Summer Solstice" => "S. Sol.",
        "Winter Solstice" => "W. Sol.",
        "Minor Cold" => "Xiaohan",
        "Major Cold" => "Dahan",
        "Minor Snow" => "Xiaoxue",
        "Major Snow" => "Daxue",
        "Minor Heat" => "Xiaoshu",
        "Major Heat" => "Dashu",
        "End of Heat" => "Chushu",
        "Rain Water" => "Rain",
        "Awakening of Insects" => "Jingzhe",
        "Grain Rain" => "G. Rain",
        "Grain Buds" => "Buds",
        "Grain in Ear" => "Grain",
        "White Dew" => "Dew",
        "Cold Dew" => "C. Dew",
        "Frost Descent" => "Frost",
        "Qingming" => "Qingm.",
        _ => name,
    }
}

pub(super) fn date_at(date: NaiveDate, size: Size, x: f64, y: f64) -> Option<NaiveDate> {
    let factor = WIDTH as f64 / size.width.max(1) as f64;
    let (x, y) = (x * factor, y * factor);
    if (18.0..WIDTH as f64 - 18.0).contains(&x) && (AGENDA as f64..435.0).contains(&y) {
        return Some(date);
    }
    if !(47.0..404.0).contains(&x) || !(70.0..AGENDA as f64).contains(&y) {
        return None;
    }
    let first = date.with_day(1)?;
    let offset = first.weekday().num_days_from_monday() as usize;
    let days = first
        .iter_days()
        .take_while(|d| d.month() == date.month())
        .count();
    let step = (AGENDA - 70) / (offset + days).div_ceil(7).max(5);
    let index = ((y as usize - 70) / step) * 7 + (x as usize - 47) / 51;
    date.with_day(index.checked_sub(offset)? as u32 + 1)
}

fn grid(date: NaiveDate) -> impl Iterator<Item = (NaiveDate, usize, usize)> {
    let first = date.with_day(1).unwrap();
    let offset = first.weekday().num_days_from_monday() as usize;
    let days = first
        .iter_days()
        .take_while(move |d| d.month() == date.month());
    let rows = (offset + days.clone().count()).div_ceil(7).max(5);
    let step = (AGENDA - 70) / rows;
    days.map(move |d| {
        let slot = offset + d.day0() as usize;
        (
            d,
            center(slot % 7),
            70 + (slot / 7) * step + (step - 34) / 2,
        )
    })
}

// Positions remain in the design grid. Rasterize glyphs at the display's
// pixel density and round each position independently to avoid drift.
struct Sheet<'a> {
    canvas: Canvas<'a>,
    scale: f64,
}
impl<'a> Sheet<'a> {
    fn new(painter: &mut Painter, pixels: &'a mut [u32], size: Size, cell: usize) -> Self {
        let scale = size.width as f64 / WIDTH as f64;
        let cw = (scale * cell as f64).round().max(1.) as u16;
        painter.set_cell(cw as usize, cw as usize * 2);
        Self {
            canvas: Canvas::new(pixels, size.width as usize, (cw, cw * 2)),
            scale,
        }
    }
    fn px(&self, n: usize) -> usize {
        (n as f64 * self.scale).round() as usize
    }
    fn rect(&mut self, x: usize, y: usize, w: usize, h: usize, color: u32) {
        let (x0, y0) = (self.px(x), self.px(y));
        self.canvas.rect(
            x0,
            y0,
            (self.px(x + w) - x0).max(1),
            (self.px(y + h) - y0).max(1),
            color,
        );
    }
}

fn draw_captions(painter: &mut Painter, pixels: &mut [u32], size: Size, date: NaiveDate) {
    let mut sheet = Sheet::new(painter, pixels, size, SMALL);
    for (d, x, y) in grid(date) {
        let info = day_info(d);
        let ink = if info.festival {
            FESTIVAL
        } else if info.term {
            TEAL
        } else if d == date {
            TEXT
        } else {
            LUNAR
        };
        let label = caption(&info.cell);
        let advance = if label.width() > 6 { 6 } else { SMALL };
        let label = fit(label, 42 / advance);
        let mut left = x - label.width() * advance / 2;
        for c in label.chars() {
            let (px, py) = (sheet.px(left), sheet.px(y + 20));
            painter.glyph(
                &mut sheet.canvas,
                c.encode_utf8(&mut [0; 4]),
                px,
                py,
                ink,
                false,
            );
            left += advance * c.width().unwrap_or(0);
        }
    }
}

fn fit(text: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut width = 0;
    for c in text.chars().filter(|c| !c.is_control()) {
        let w = c.width().unwrap_or(0);
        if w == 0 {
            continue;
        }
        if width + w > limit {
            if width == limit {
                out.pop();
            }
            out.push('…');
            break;
        }
        width += w;
        out.push(c);
    }
    out
}

fn occasion(names: &[&str], space: usize) -> String {
    let full = names.join(" / ");
    if full.width() <= space {
        return full;
    }
    let short = names
        .iter()
        .map(|name| name.strip_suffix(" Festival").unwrap_or(name))
        .collect::<Vec<_>>()
        .join(" / ");
    if short.width() <= space {
        return short;
    }
    fit(
        &names
            .iter()
            .map(|name| caption(name))
            .collect::<Vec<_>>()
            .join(" / "),
        space,
    )
}

pub(super) fn render(painter: &mut Painter, snapshot: &Snapshot, size: Size, pixels: &mut [u32]) {
    painter.auxiliary(|painter| {
        robotou_core::i18n::with_lang(snapshot.lang, || paint(painter, snapshot, size, pixels))
    })
}
fn paint(painter: &mut Painter, snapshot: &Snapshot, size: Size, pixels: &mut [u32]) {
    let date = snapshot.date;
    let month = snapshot.month.as_ref();
    pixels.fill(BG);
    draw_captions(painter, pixels, size, date);
    let mut canvas = Sheet::new(painter, pixels, size, CELL);
    let mut text =
        |canvas: &mut Sheet<'_>, mut x: usize, y: usize, s: &str, ink: u32, bold: bool| {
            for c in s.chars() {
                let (px, py) = (canvas.px(x), canvas.px(y));
                painter.glyph(
                    &mut canvas.canvas,
                    c.encode_utf8(&mut [0; 4]),
                    px,
                    py,
                    ink,
                    bold,
                );
                x += CELL * c.width().unwrap_or(0);
            }
        };
    // A one-pixel frame with a terminal-style title inset.
    for x in [1, WIDTH as usize - 2] {
        canvas.rect(x, 1, 1, HEIGHT as usize - 2, LINE);
    }
    for y in [1, 39, HEIGHT as usize - 2] {
        canvas.rect(1, y, WIDTH as usize - 2, 1, LINE);
    }
    canvas.rect(1, 1, 70, 2, TEAL);
    text(
        &mut canvas,
        18,
        12,
        &date.format("%Y-%m-%d  %a").to_string(),
        TEAL,
        true,
    );
    let settings = if snapshot.weather.is_empty() {
        tr("Settings")
    } else {
        &snapshot.weather
    };
    text(
        &mut canvas,
        161,
        12,
        &format!("⚙ {}", fit(settings, 10)),
        TEAL,
        false,
    );
    let today_info = day_info(date);
    let label = if today_info.lunar.is_empty() {
        tr("Calendar")
    } else {
        &today_info.lunar
    };
    text(
        &mut canvas,
        WIDTH as usize - 18 - label.width() * CELL,
        12,
        label,
        TEXT,
        true,
    );
    text(&mut canvas, 14, 49, tr("Wk"), DIM, false);
    canvas.rect(43, 47, 1, AGENDA - 55, LINE);
    for (col, day) in tr("Mo  Tu  We  Th  Fr  Sa  Su")
        .split_whitespace()
        .take(7)
        .enumerate()
    {
        text(
            &mut canvas,
            center(col) - day.width() * CELL / 2,
            49,
            day,
            if col >= 5 { WEEKEND } else { DIM },
            false,
        );
    }
    for (d, x, y) in grid(date) {
        if d.day() == 1 || d.weekday() == chrono::Weekday::Mon {
            let ink = if d.iso_week() == date.iso_week() {
                TEAL
            } else {
                DIM
            };
            text(
                &mut canvas,
                14,
                y,
                &format!("{:02}", d.iso_week().week()),
                ink,
                false,
            );
        }
        let index = d.day0() as usize;
        let today = d == date;
        if today {
            canvas.rect(x - 18, y - 1, 36, 20, TEAL);
        }
        let ink = if today {
            BG
        } else if d.weekday().num_days_from_monday() >= 5 {
            WEEKEND
        } else {
            TEXT
        };
        let number = d.day().to_string();
        text(
            &mut canvas,
            x - number.len() * CELL / 2,
            y,
            &number,
            ink,
            today,
        );
        if month.is_some_and(|m| m.marked[index]) {
            canvas.rect(x + 11, y + 7, 4, 4, if today { BG } else { TEAL });
        }
    }
    canvas.rect(18, AGENDA, WIDTH as usize - 36, 1, LINE);
    canvas.rect(18, 435, WIDTH as usize - 36, 1, LINE);
    for (index, label) in snapshot.clocks.iter().enumerate() {
        let x = match index {
            0 => 18,
            1 => 140,
            _ => WIDTH as usize - 18 - label.width() * CELL,
        };
        text(
            &mut canvas,
            x,
            447,
            label,
            if index == 0 { TEAL } else { TEXT },
            false,
        );
    }
    if snapshot.clocks.len() == 1 {
        let hint = if snapshot.plain_double_click {
            tr("Double-click a date")
        } else {
            tr("Ctrl + double-click a date")
        };
        text(
            &mut canvas,
            WIDTH as usize - 18 - hint.width() * CELL,
            447,
            hint,
            DIM,
            false,
        );
    }
    text(&mut canvas, 18, AGENDA + 10, tr("Today"), TEAL, true);
    let agenda = month.map(|m| m.today.as_slice()).unwrap_or_default();
    let extra = if agenda.len() > 3 {
        format!("+{}", agenda.len() - 3)
    } else {
        String::new()
    };
    let space = 36usize.saturating_sub(extra.len());
    let occasion = occasion(&today_info.names, space);
    text(
        &mut canvas,
        81,
        AGENDA + 10,
        &occasion,
        if today_info.festival { FESTIVAL } else { TEAL },
        false,
    );
    if agenda.is_empty() {
        let message = if !snapshot.enabled {
            tr("Enable Calendar to show events")
        } else if month.is_some() {
            tr("No events today")
        } else {
            tr("Calendar unavailable")
        };
        text(&mut canvas, 18, AGENDA + 38, message, DIM, false);
    }
    if !extra.is_empty() {
        text(
            &mut canvas,
            WIDTH as usize - 18 - extra.len() * CELL,
            AGENDA + 10,
            &extra,
            DIM,
            false,
        );
    }
    for (i, (time, title)) in agenda.iter().take(3).enumerate() {
        let y = AGENDA + 36 + i * 24;
        text(&mut canvas, 18, y, &fit(time, 7), DIM, false);
        text(&mut canvas, 90, y, &fit(title, 36), TEXT, false);
    }
    // ARGB8888 premultiplied channels. Keep the glyphs legible over bright wallpaper.
    for p in pixels {
        *p = if *p == BG {
            0xbf0c131f
        } else {
            *p | 0xff000000
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clipping_preserves_cell_boundaries() {
        assert_eq!(fit("中文日程", 5), "中文…");
        assert_eq!(fit("今日会议", 6), "今日…");
        assert_eq!(fit("A\nB\tCD", 4), "ABCD");
    }

    #[test]
    fn lunar_dates_and_observances_survive_the_compact_layout() {
        use robotou_core::i18n::{with_lang, Lang};
        let info = |date: &str| day_info(date.parse().unwrap());
        with_lang(Lang::ZhCn, || {
            let new_year = info("2026-02-17");
            assert_eq!(new_year.lunar, "农历正月初一");
            assert_eq!(new_year.cell, "春节");
            assert!(new_year.festival);
            assert_eq!(info("2026-02-16").cell, "除夕");
            assert_eq!(info("2025-07-25").cell, "闰六月");
            let solstice = info("2026-12-22");
            assert_eq!(solstice.lunar, "农历冬月十四");
            assert!(solstice.term && !solstice.festival);
            assert_eq!(solstice.cell, "冬至");
            let both = info("2020-10-01");
            assert_eq!(both.cell, "国庆节");
            assert_eq!(occasion(&both.names, 23), "国庆节 / 中秋节");
            assert!(info("2101-02-01").lunar.is_empty());
        });
        with_lang(Lang::En, || {
            let new_year = info("2026-02-17");
            assert_eq!(new_year.lunar, "Lunar 1/1");
            assert_eq!(caption(&new_year.cell), "CNY");
            assert_eq!(occasion(&new_year.names, 23), "Spring Festival");
            let both = info("2020-10-01");
            assert_eq!(occasion(&both.names, 23), "Nat’l / Moon");
            assert_eq!(occasion(&both.names, 25), "National Day / Mid-Autumn");
        });
    }

    #[test]
    fn grid_leaves_room_for_captions_and_agenda_even_in_six_row_months() {
        use robotou_core::i18n::{with_lang, Lang};
        for lang in Lang::ALL {
            with_lang(lang, || {
                for month in 1..=12 {
                    let date = NaiveDate::from_ymd_opt(2026, month, 1).unwrap();
                    for (d, x, y) in grid(date) {
                        assert_eq!(x, center(d.weekday().num_days_from_monday() as usize));
                        assert!(y >= 70 && y + 34 < AGENDA);
                        let label = day_info(d);
                        assert!(caption(&label.cell).width() <= 7, "{}", label.cell);
                    }
                }
            });
        }
        let aug = NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
        let (d, x, y) = grid(aug).last().unwrap();
        assert_eq!((d.day(), x), (31, center(0)));
        assert!(y > 280);
    }
}
