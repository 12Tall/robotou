//! Civil recurrence rules. Count occurrences from the series anchor, not from
//! the visible calendar window (which can start years later).
use super::*;
use chrono::Weekday;
use std::fmt;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Limit {
    Forever,
    Through(NaiveDate),
    Count(u32),
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Ordinal {
    First,
    Second,
    Third,
    Fourth,
    Last,
}

impl Ordinal {
    pub fn parse(name: &str) -> Result<Self> {
        [
            Self::First,
            Self::Second,
            Self::Third,
            Self::Fourth,
            Self::Last,
        ]
        .into_iter()
        .find(|n| n.name() == name)
        .context(tr(FORMAT))
    }

    fn matches(self, date: NaiveDate) -> bool {
        if self == Self::Last {
            (date + Days::new(7)).month() != date.month()
        } else {
            date.day0() / 7 == self as u32
        }
    }
}

#[derive(PartialEq)]
pub(super) enum Pattern {
    Once,
    Daily,
    // Empty days means the weekday of the anchor, as in a legacy weekly row.
    Weekly { days: Vec<Weekday>, first: Weekday },
    Monthly(Option<Ordinal>),
    Yearly(Option<Ordinal>),
}

#[derive(PartialEq)]
pub(super) struct Rule {
    pub pattern: Pattern,
    pub interval: u32,
    pub limit: Limit,
}

impl Rule {
    pub fn once(&self) -> bool {
        self.pattern == Pattern::Once
    }

    // UTC conversion may shift the anchor to a different civil day. Only
    // elapsed-day steps without a civil cutoff survive such a shift.
    pub fn can_shift_date(&self) -> bool {
        !matches!(self.limit, Limit::Through(_))
            && (matches!(self.pattern, Pattern::Once | Pattern::Daily)
                || matches!(&self.pattern, Pattern::Weekly { days, .. } if days.is_empty()))
    }

    pub fn parse(raw: &str, start: NaiveDate) -> Result<Self> {
        let (raw, limit) = if let Some((raw, end)) = raw.split_once('~') {
            (raw, Limit::Through(end.parse()?))
        } else if let Some((raw, count)) = raw.split_once('#') {
            (raw, Limit::Count(count.parse()?))
        } else {
            (raw, Limit::Forever)
        };
        let (raw, detail) = raw
            .split_once(':')
            .map_or((raw, None), |(r, d)| (r, Some(d)));
        let (kind, interval) = if let Some((kind, step)) = raw.split_once('/') {
            (kind, step.parse()?)
        } else {
            (raw, 1)
        };
        let ordinal = || detail.map(Ordinal::parse).transpose();
        let pattern = match kind {
            "once" if detail.is_none() && interval == 1 && limit == Limit::Forever => Pattern::Once,
            "daily" if detail.is_none() => Pattern::Daily,
            "weekly" => {
                let mut days = Vec::new();
                let mut first = Weekday::Mon;
                if let Some(detail) = detail {
                    let names = if let Some((days, origin)) = detail.split_once('@') {
                        first = origin.parse()?;
                        days
                    } else {
                        detail
                    };
                    days = names.split(',').map(str::parse).collect::<Result<_, _>>()?;
                }
                Pattern::Weekly { days, first }
            }
            "monthly" => Pattern::Monthly(ordinal()?),
            "yearly" => Pattern::Yearly(ordinal()?),
            _ => anyhow::bail!("{}", tr(FORMAT)),
        };
        Self::new(pattern, interval, limit, start)
    }

    pub fn new(
        mut pattern: Pattern,
        interval: u32,
        limit: Limit,
        start: NaiveDate,
    ) -> Result<Self> {
        ensure!((1..=9999).contains(&interval), "{}", tr(FORMAT));
        if let Pattern::Weekly { days, first } = &mut pattern {
            if !days.is_empty() {
                days.sort_by_key(|d| d.num_days_from_monday());
                ensure!(
                    days.contains(&start.weekday()) && days.windows(2).all(|p| p[0] != p[1]),
                    "{}",
                    tr(FORMAT)
                );
                if days.len() == 1 {
                    days.clear();
                }
            }
            // The week origin only affects multi-day patterns spanning
            // alternating weeks. Normalize equivalent Graph representations.
            if days.is_empty() || interval == 1 {
                *first = Weekday::Mon;
            }
        }
        match limit {
            Limit::Forever => {}
            Limit::Through(end) => ensure!(end >= start && end.year() <= 9999, "{}", tr(FORMAT)),
            Limit::Count(n) => {
                // Missing civil days are skipped locally. Do not assume they
                // consume a position in a numbered Outlook series.
                ensure!(
                    (1..=i32::MAX as u32).contains(&n)
                        && !(pattern == Pattern::Monthly(None) && start.day() > 28)
                        && !(pattern == Pattern::Yearly(None)
                            && start.month() == 2
                            && start.day() == 29),
                    "{}",
                    tr(FORMAT)
                );
            }
        }
        if let Pattern::Monthly(Some(n)) | Pattern::Yearly(Some(n)) = pattern {
            ensure!(n.matches(start), "{}", tr(FORMAT));
        }
        Ok(Self {
            pattern,
            interval,
            limit,
        })
    }

    pub fn max_duration(&self) -> TimeDelta {
        TimeDelta::days(match &self.pattern {
            Pattern::Once => return TimeDelta::MAX,
            Pattern::Daily => 1,
            Pattern::Weekly { days, .. } if !days.is_empty() => 1,
            Pattern::Weekly { .. } => 7,
            Pattern::Monthly(_) => 28,
            Pattern::Yearly(None) => 365,
            Pattern::Yearly(Some(_)) => 364,
        })
    }

    pub fn includes(&self, start: NaiveDate, date: NaiveDate) -> bool {
        if date < start || matches!(self.limit, Limit::Through(end) if date > end) {
            return false;
        }
        let days = (date - start).num_days() as u32;
        let step = self.interval;
        let matches_day = |n: &Option<Ordinal>| match n {
            None => date.day() == start.day(),
            Some(n) => date.weekday() == start.weekday() && n.matches(date),
        };
        let units = match &self.pattern {
            Pattern::Once => return date == start,
            Pattern::Daily => days,
            Pattern::Weekly { days: mask, first } if !mask.is_empty() => {
                let anchor = start.weekday().days_since(*first);
                let week = (days + anchor) / 7;
                if !week.is_multiple_of(step) || !mask.contains(&date.weekday()) {
                    return false;
                }
                // The first active week can be partial. Count only selected
                // weekdays from the anchor through the candidate, inclusive.
                let before = |pos| {
                    mask.iter()
                        .filter(|day| day.days_since(*first) < pos)
                        .count() as u32
                };
                let count = week / step * mask.len() as u32
                    + before(date.weekday().days_since(*first) + 1)
                    - before(anchor);
                return !matches!(self.limit, Limit::Count(n) if count > n);
            }
            Pattern::Weekly { .. } if date.weekday() == start.weekday() => days / 7,
            Pattern::Monthly(n) if matches_day(n) => {
                (date.year() - start.year()) as u32 * 12 + date.month() - start.month()
            }
            Pattern::Yearly(n) if date.month() == start.month() && matches_day(n) => {
                (date.year() - start.year()) as u32
            }
            _ => return false,
        };
        units.is_multiple_of(step) && !matches!(self.limit, Limit::Count(n) if units / step >= n)
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self.pattern {
            Pattern::Once => "once",
            Pattern::Daily => "daily",
            Pattern::Weekly { .. } => "weekly",
            Pattern::Monthly(_) => "monthly",
            Pattern::Yearly(_) => "yearly",
        };
        f.write_str(name)?;
        if self.interval > 1 {
            write!(f, "/{}", self.interval)?;
        }
        match &self.pattern {
            Pattern::Weekly { days, first } if !days.is_empty() => {
                for (index, day) in days.iter().enumerate() {
                    write!(f, "{}{day}", if index == 0 { ':' } else { ',' })?;
                }
                if *first != Weekday::Mon {
                    write!(f, "@{first}")?;
                }
            }
            Pattern::Monthly(Some(n)) | Pattern::Yearly(Some(n)) => write!(f, ":{}", n.name())?,
            _ => {}
        }
        match self.limit {
            Limit::Forever => Ok(()),
            Limit::Through(date) => write!(f, "~{date}"),
            Limit::Count(n) => write!(f, "#{n}"),
        }
    }
}

impl Ordinal {
    pub fn name(self) -> &'static str {
        match self {
            Self::First => "first",
            Self::Second => "second",
            Self::Third => "third",
            Self::Fourth => "fourth",
            Self::Last => "last",
        }
    }
}
