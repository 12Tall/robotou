//! Civil dates, not instants: use the local date printed on the calendar.
use super::{
    china_schedule::{self, DayKind},
    lunar_years::YEARS,
    solar_terms,
};
use chrono::{Datelike, NaiveDate};
use robotou_core::i18n::{current, tr, Lang};
use unicode_width::UnicodeWidthStr;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
struct Lunar {
    month: u8,
    day: u8,
    leap: bool,
}

fn lunar(date: NaiveDate) -> Option<Lunar> {
    let mut i = usize::try_from(date.year() - 1900).ok()?;
    let mut ordinal = date.ordinal0();
    if ordinal < YEARS.get(i)?.0 as u32 {
        i = i.checked_sub(1)?;
        ordinal += NaiveDate::from_ymd_opt(date.year() - 1, 12, 31)?.ordinal();
    }
    let (start, repeated, bits) = YEARS[i];
    let mut day = ordinal - start as u32;
    for slot in 0..(12 + u8::from(repeated != 0)) {
        let length = 29 + u32::from((bits >> slot) & 1);
        if day < length {
            return Some(Lunar {
                month: slot + 1 - u8::from(repeated != 0 && slot >= repeated),
                day: day as u8 + 1,
                leap: repeated != 0 && slot == repeated,
            });
        }
        day -= length;
    }
    None
}

const MONTHS: [&str; 12] = [
    "正月", "二月", "三月", "四月", "五月", "六月", "七月", "八月", "九月", "十月", "冬月", "腊月",
];
const DAYS: [&str; 30] = [
    "初一", "初二", "初三", "初四", "初五", "初六", "初七", "初八", "初九", "初十", "十一", "十二",
    "十三", "十四", "十五", "十六", "十七", "十八", "十九", "二十", "廿一", "廿二", "廿三", "廿四",
    "廿五", "廿六", "廿七", "廿八", "廿九", "三十",
];

// Festival names don't imply a day off or a substitute working day.
fn festivals(date: NaiveDate, moon: Option<Lunar>) -> Vec<&'static str> {
    let mut names = Vec::new();
    match (date.month(), date.day()) {
        (1, 1) => names.push(tr("New Year’s Day")),
        (5, 1) => names.push(tr("Labour Day")),
        (10, 1) => names.push(tr("National Day")),
        _ => {}
    }
    if let Some(Lunar {
        month,
        day,
        leap: false,
    }) = moon
    {
        let festival = match (month, day) {
            (1, 1) => Some("Spring Festival"),
            (1, 15) => Some("Lantern Festival"),
            (5, 5) => Some("Dragon Boat Festival"),
            (7, 7) => Some("Qixi"),
            (8, 15) => Some("Mid-Autumn Festival"),
            (9, 9) => Some("Double Ninth Festival"),
            (12, 8) => Some("Laba Festival"),
            (12, 29 | 30)
                if date
                    .succ_opt()
                    .and_then(lunar)
                    .is_some_and(|d| d.month == 1) =>
            {
                Some("Lunar New Year’s Eve")
            }
            _ => None,
        };
        if let Some(name) = festival {
            names.push(tr(name));
        }
    }
    names
}

pub(super) struct Labels {
    pub cell: String,
    pub detail: String,
    pub festival: bool,
    pub term: bool,
    pub kind: Option<DayKind>,
}

impl Labels {
    // Don't lose the holiday or term at the end of a clipped lunar date.
    pub fn summary(self, width: u16) -> String {
        if self.detail.width() <= width as usize {
            return self.detail;
        }
        if let Some(k) = self.kind {
            format!("{} {}", k.badge().trim_end(), self.cell)
        } else {
            self.cell
        }
    }
}

// Keep the lunar date and the observances separate. A narrow cell can show
// one name while the heading still shows the lunar date and all observances.
pub(crate) struct DayInfo {
    pub lunar: String,
    pub cell: String,
    pub names: Vec<&'static str>,
    pub festival: bool,
    pub term: bool,
}

pub(crate) fn day_info(date: NaiveDate) -> DayInfo {
    let moon = lunar(date);
    let mut names = festivals(date, moon);
    let festival = !names.is_empty();
    let term = solar_terms::name(date);
    names.extend(term);
    let (mut cell, lunar) = match moon {
        Some(d) if current() == Lang::ZhCn => {
            let month = format!(
                "{}{}",
                if d.leap { "闰" } else { "" },
                MONTHS[d.month as usize - 1]
            );
            let day = DAYS[d.day as usize - 1];
            let detail = format!("农历{month}{day}");
            (if d.day == 1 { month } else { day.to_owned() }, detail)
        }
        Some(d) => {
            let short = format!("{}{}/{}", if d.leap { "L" } else { "" }, d.month, d.day);
            let detail = format!("Lunar {short}");
            (short, detail)
        }
        None => (String::new(), String::new()),
    };
    if let Some(name) = names.first() {
        cell = name.to_string();
    }
    DayInfo {
        lunar,
        cell,
        names,
        festival,
        term: term.is_some(),
    }
}

pub(super) fn labels(date: NaiveDate) -> Labels {
    let DayInfo {
        lunar: mut detail,
        cell,
        names,
        festival,
        term,
    } = day_info(date);
    let kind = china_schedule::kind(date);
    if !names.is_empty() {
        if !detail.is_empty() {
            detail.push_str(" · ");
        }
        detail.push_str(&names.join(" / "));
    }
    if let Some(k) = kind {
        let prefix = match (current(), k) {
            (Lang::En, DayKind::Work) => "Make-up workday · ",
            (Lang::En, DayKind::Off) => "Day off · ",
            (Lang::ZhCn, DayKind::Work) => "班 ",
            (Lang::ZhCn, DayKind::Off) => "休 ",
        };
        detail.insert_str(0, prefix);
    }
    Labels {
        cell,
        detail,
        festival,
        term,
        kind,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use robotou_core::i18n::with_lang;

    #[test]
    fn english_workday_and_term_are_distinct_from_lunar_festivals() {
        with_lang(Lang::En, || {
            let day = |s: &str| labels(s.parse().unwrap());
            let start = day("2024-02-04");
            assert_eq!(start.cell, "Start of Spring");
            assert!(start.detail.starts_with("Make-up workday"));
            assert!(start.term && !start.festival);
            assert!(day("2026-05-05").detail.ends_with("Start of Summer"));
            let both = day("2026-06-19");
            assert!(both.detail.starts_with("Day off"));
            assert!(both.detail.ends_with("Dragon Boat Festival"));
            assert!(day("2028-10-01").kind.is_none());
        });
    }

    #[test]
    fn every_lunar_year_ends_at_the_next_new_year() {
        for (i, pair) in YEARS.windows(2).enumerate() {
            let (start, leap, mask) = pair[0];
            let year = 1900 + i as i32;
            let days = (12 + u32::from(leap != 0)) * 29 + mask.count_ones();
            let last = NaiveDate::from_ymd_opt(year, 12, 31).unwrap().ordinal();
            assert_eq!(start as u32 + days, last + pair[1].0 as u32, "{year}");
        }
    }

    #[test]
    fn festivals_leap_months_and_range_limits() {
        with_lang(Lang::ZhCn, || {
            let day = |s: &str| labels(s.parse().unwrap());
            assert_eq!(day("2025-07-25").cell, "闰六月");
            assert_eq!(day("2033-12-22").cell, "闰冬月");
            assert_eq!(day("2026-02-16").cell, "除夕");
            assert_eq!(day("2026-02-17").detail, "休 农历正月初一 · 春节");
            assert_eq!(day("2026-04-05").detail, "休 农历二月十八 · 清明");
            assert_eq!(day("2024-02-04").cell, "立春");
            assert!(day("2024-02-04").detail.starts_with("班 "));
            assert!(day("2026-12-22").detail.ends_with("冬至"));
            assert_eq!(day("2026-12-21").kind, None);
            assert!(!day("2101-01-05").term);
            assert!(day("2025-05-31").detail.contains("端午节"));
            assert_eq!(day("2026-06-19").cell, "端午节");
            assert_eq!(day("2026-09-25").cell, "中秋节");
            assert!(day("2020-10-01").detail.ends_with("国庆节 / 中秋节"));
            assert!(day("1900-01-30").detail.is_empty());
            assert!(day("2101-02-01").detail.is_empty());
        });
    }
}
