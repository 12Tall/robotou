//! Local completion. Only a saved weather setting is sent to the weather provider.
use super::{Input, Seg};
use robotou_core::suggest::Candidate;
use std::ops::Range;

#[derive(Clone, Copy)]
pub(super) enum Location {
    Clock,
    Weather,
}

impl Location {
    pub(super) fn field(path: &[Seg]) -> Option<Self> {
        match path {
            [Seg::Key(group), Seg::Key(key)] if group == "desktop" => match key.as_str() {
                "world_clocks" => Some(Self::Clock),
                "weather_city" => Some(Self::Weather),
                _ => None,
            },
            _ => None,
        }
    }
    pub(super) fn range(self, input: &Input) -> Range<usize> {
        if matches!(self, Self::Weather) {
            return 0..input.text.len();
        }
        let mut start = input.text[..input.cursor]
            .iter()
            .rposition(|&c| c == ',')
            .map_or(0, |i| i + 1);
        let end = input.text[input.cursor..]
            .iter()
            .position(|&c| c == ',')
            .map_or(input.text.len(), |n| input.cursor + n);
        while start < end && input.text[start].is_whitespace() {
            start += 1;
        }
        start..end
    }
    pub(super) fn candidates(self, input: &Input, explicit: bool) -> Vec<Candidate> {
        let range = self.range(input);
        let query: String = input.text[range.clone()].iter().collect();
        let search = query.trim().to_lowercase().replace('_', " ");
        let clock = matches!(self, Self::Clock);
        let mut other = input.clone();
        other.replace(range, "");
        let other = other.string();
        if clock && other.matches(',').count() > 1 {
            return vec![];
        }
        let mut values = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut add = |city: &str, region: &str, zone: &str| {
            let value = if clock { zone } else { city };
            if clock && other.split(',').any(|s| s.trim() == zone) {
                return;
            }
            let label = if clock {
                format!("{zone}  {region} {city}")
            } else {
                format!("{city}  {region}")
            };
            let key = label.to_lowercase().replace('_', " ");
            if !explicit && !key.contains(&search) {
                return;
            }
            if !seen.insert(value.to_owned()) {
                return;
            }
            let rank = if value.eq_ignore_ascii_case(query.trim()) {
                0
            } else if search.is_empty()
                || key.starts_with(&search)
                || city.to_lowercase().starts_with(&search)
                || region.starts_with(&search)
            {
                1
            } else {
                2
            };
            values.push((
                rank,
                Candidate {
                    label: label.trim_end().into(),
                    value: value.into(),
                    folder: false,
                },
            ));
        };
        for &(city, region, zone) in CITIES {
            add(city, region, zone)
        }
        for zone in chrono_tz::TZ_VARIANTS {
            let name = zone.name();
            if clock {
                add("", "", name)
            } else if let Some((area, city)) = name.rsplit_once('/') {
                if !matches!(
                    area,
                    "Etc"
                        | "US"
                        | "Canada"
                        | "Brazil"
                        | "Mexico"
                        | "Chile"
                        | "Australia/ACT"
                        | "SystemV"
                ) {
                    add(&city.replace('_', " "), area, name);
                }
            }
        }
        values.sort_by_key(|(rank, _)| *rank);
        values.into_iter().map(|(_, v)| v).collect()
    }
}

// City aliases also cover places without a dedicated IANA identifier.
const CITIES: &[(&str, &str, &str)] = &[
    ("Shanghai", "上海 中国", "Asia/Shanghai"),
    ("Beijing", "北京 中国", "Asia/Shanghai"),
    ("Tokyo", "东京 日本", "Asia/Tokyo"),
    ("Hong Kong", "香港 中国", "Asia/Hong_Kong"),
    ("Taipei", "台北 台湾", "Asia/Taipei"),
    ("Singapore", "新加坡", "Asia/Singapore"),
    ("London", "伦敦 英国", "Europe/London"),
    ("New York", "纽约 美国", "America/New_York"),
    ("Los Angeles", "洛杉矶 美国", "America/Los_Angeles"),
    ("Paris", "巴黎 法国", "Europe/Paris"),
    ("Berlin", "柏林 德国", "Europe/Berlin"),
    ("Sydney", "悉尼 澳大利亚", "Australia/Sydney"),
    ("Seoul", "首尔 韩国", "Asia/Seoul"),
    ("Osaka", "大阪 日本", "Asia/Tokyo"),
    ("Kyoto", "京都 日本", "Asia/Tokyo"),
    ("Shenzhen", "深圳 中国", "Asia/Shanghai"),
    ("Guangzhou", "广州 中国", "Asia/Shanghai"),
    ("Chengdu", "成都 中国", "Asia/Shanghai"),
    ("Wuhan", "武汉 中国", "Asia/Shanghai"),
    ("Hangzhou", "杭州 中国", "Asia/Shanghai"),
    ("Chongqing", "重庆 中国", "Asia/Shanghai"),
    ("Nanjing", "南京 中国", "Asia/Shanghai"),
    ("Tianjin", "天津 中国", "Asia/Shanghai"),
    ("Suzhou", "苏州 中国", "Asia/Shanghai"),
    ("Macau", "澳门 中国", "Asia/Macau"),
    ("Toronto", "多伦多 加拿大", "America/Toronto"),
    ("Vancouver", "温哥华 加拿大", "America/Vancouver"),
    ("San Francisco", "旧金山 美国", "America/Los_Angeles"),
    ("Chicago", "芝加哥 美国", "America/Chicago"),
    ("Bangkok", "曼谷 泰国", "Asia/Bangkok"),
    ("Moscow", "莫斯科 俄罗斯", "Europe/Moscow"),
    ("Dubai", "迪拜 阿联酋", "Asia/Dubai"),
    ("Mumbai", "孟买 印度", "Asia/Kolkata"),
];
