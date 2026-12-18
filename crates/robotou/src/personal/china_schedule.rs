//! Mainland China: explicit dates from State Council General Office notices.
//! Ranges are inclusive MMDD on the printed calendar, not local timestamps.
//! Weekends outside the listed ranges and unannounced years have no badge.
use chrono::{Datelike, NaiveDate};
use robotou_core::i18n::{current, Lang};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DayKind {
    Off,
    Work,
}

impl DayKind {
    // One fixed two-column slot in the week grid and both date pickers.
    pub fn badge(self) -> &'static str {
        match (current(), self) {
            (Lang::ZhCn, Self::Off) => "休",
            (Lang::ZhCn, Self::Work) => "班",
            (Lang::En, Self::Off) => "H ",
            (Lang::En, Self::Work) => "W ",
        }
    }
}

pub(super) fn kind(date: NaiveDate) -> Option<DayKind> {
    let md = date.month() * 100 + date.day();
    // https://www.gov.cn/zhengce/zhengceku/ + paths below.
    #[rustfmt::skip]
    let (off, work): (&[(u32, u32)], &[u32]) = match date.year() {
        // 2019-11/21/content_5454164.htm and extension 2020-01/27/content_5472352.htm
        2020 => (&[(101,101), (124,202), (404,406), (501,505), (625,627), (1001,1008)],
                 &[119, 426, 509, 628, 927, 1010]),
        // 2020-11/25/content_5564127.htm
        2021 => (&[(101,103), (211,217), (403,405), (501,505), (612,614), (919,921), (1001,1007)],
                 &[207, 220, 425, 508, 918, 926, 1009]),
        // 2021-10/25/content_5644835.htm; Dec 31 comes from the 2023 notice.
        2022 => (&[(101,103), (131,206), (403,405), (430,504), (603,605), (910,912), (1001,1007), (1231,1231)],
                 &[129, 130, 402, 424, 507, 1008, 1009]),
        // 2022-12/08/content_5730844.htm
        2023 => (&[(101,102), (121,127), (405,405), (429,503), (622,624), (929,1006)],
                 &[128, 129, 423, 506, 625, 1007, 1008]),
        // 202310/content_6911528.htm; Feb 9 was encouraged, not declared off.
        2024 => (&[(101,101), (210,217), (404,406), (501,505), (610,610), (915,917), (1001,1007)],
                 &[204, 218, 407, 428, 511, 914, 929, 1012]),
        // 202411/content_6986383.htm
        2025 => (&[(101,101), (128,204), (404,406), (501,505), (531,602), (1001,1008)],
                 &[126, 208, 427, 928, 1011]),
        // 202511/content_7047091.htm
        2026 => (&[(101,103), (215,223), (404,406), (501,505), (619,621), (925,927), (1001,1007)],
                 &[104, 214, 228, 509, 920, 1010]),
        // 202611/content_7085102.htm
        2027 => (&[(101,103), (205,213), (403,405), (501,505), (609,609), (915,915), (1001,1007)],
                 &[131, 214, 508, 926, 1009]),
        _ => return None,
    };
    if work.contains(&md) {
        Some(DayKind::Work)
    } else if off
        .iter()
        .any(|&(first, last)| (first..=last).contains(&md))
    {
        Some(DayKind::Off)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{kind, DayKind::*, NaiveDate};
    use chrono::Datelike;

    #[test]
    fn only_explicit_days_including_extensions_and_cross_year_breaks() {
        let day = |s: &str| kind(s.parse().unwrap());
        assert_eq!(day("2020-02-01"), Some(Off));
        assert_eq!(day("2020-02-03"), None);
        assert_eq!(day("2022-12-31"), Some(Off));
        assert_eq!(day("2023-01-02"), Some(Off));
        assert_eq!(day("2024-02-09"), None);
        assert_eq!(day("2025-06-02"), Some(Off));
        assert_eq!(day("2026-02-14"), Some(Work));
        assert_eq!(day("2026-02-15"), Some(Off));
        assert_eq!(day("2026-02-24"), None);
        assert_eq!(day("2026-02-28"), Some(Work));
        assert_eq!(day("2027-01-31"), Some(Work));
        assert_eq!(day("2028-10-01"), None);
    }

    #[test]
    fn annual_totals_and_makeup_weekends() {
        for (y, off, work) in [
            (2020, 30, 6),
            (2021, 31, 7),
            (2022, 32, 7),
            (2023, 26, 7),
            (2024, 28, 8),
            (2025, 28, 5),
            (2026, 33, 6),
            (2027, 29, 5),
        ] {
            let mut totals = (0, 0);
            for date in NaiveDate::from_ymd_opt(y, 1, 1)
                .unwrap()
                .iter_days()
                .take_while(|d| d.year() == y)
            {
                match kind(date) {
                    Some(Off) => totals.0 += 1,
                    Some(Work) => {
                        assert!(date.weekday().num_days_from_monday() >= 5, "{date}");
                        totals.1 += 1;
                    }
                    None => (),
                }
            }
            assert_eq!(totals, (off, work), "{y}");
        }
    }
}
