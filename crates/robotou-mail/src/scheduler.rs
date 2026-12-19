//! The enabled, unlocked Mail pane supplies the heartbeat. No sleeping job
//! owns a worker, credentials or an activity lease.
use crate::{
    offline::{Local, Owner},
    Worker,
};
use chrono::{LocalResult, NaiveDateTime, Offset, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Instant};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Due {
    pub local: String,
    pub zone: String,
    pub offset: String,
    pub utc: i64,
}
pub fn default_zone() -> String {
    iana_time_zone::get_timezone()
        .ok()
        .filter(|s| s.parse::<chrono_tz::Tz>().is_ok())
        .unwrap_or_else(|| "UTC".into())
}
/// Zero candidates denotes a gap or invalid input. Both occurrences of a
/// repeated minute must be offered, even if one is already in the past.
pub fn resolve(local: &str, zone: &str) -> Vec<Due> {
    let local = local.replace('T', " ");
    let (Ok(time), Ok(tz)) = (
        NaiveDateTime::parse_from_str(&local, "%Y-%m-%d %H:%M"),
        zone.parse::<chrono_tz::Tz>(),
    ) else {
        return vec![];
    };
    if time.format("%Y-%m-%d %H:%M").to_string() != local {
        return vec![];
    }
    let candidates = match tz.from_local_datetime(&time) {
        LocalResult::None => vec![],
        LocalResult::Single(a) => vec![a],
        LocalResult::Ambiguous(a, b) => vec![a, b],
    };
    candidates
        .into_iter()
        .map(|d| Due {
            local: local.clone(),
            zone: zone.into(),
            offset: d.offset().fix().to_string(),
            utc: d.timestamp(),
        })
        .collect()
}
impl Due {
    pub(crate) fn valid(&self, now: i64) -> bool {
        self.utc > now && resolve(&self.local, &self.zone).contains(self)
    }
    pub fn label(&self) -> String {
        format!("{} UTC{} ({})", self.local, self.offset, self.zone)
    }
}
#[derive(Clone, Copy)]
pub(crate) struct Automatic {
    pub utc: i64,
    pub clock: fn() -> i64,
}
impl Automatic {
    pub fn timely(self) -> bool {
        (0..GAP).contains(&((self.clock)() - self.utc * 1000))
    }
}
pub(crate) struct Alarm {
    pub owner: Owner,
    pub id: String,
    pub revision: u64,
    pub utc: i64,
    pub orphan: bool,
    pub review: bool,
}

#[derive(Default)]
pub struct Scheduler {
    last: Option<(i64, Instant)>,
    profile: Option<Arc<Local>>,
    stamps: Option<u64>,
    alarms: Vec<Alarm>,
}
const GAP: i64 = 5000;
impl Scheduler {
    /// Returns true when newly discovered jobs need the user's attention.
    pub fn tick(&mut self, profile: Arc<Local>, workers: &[&Worker]) -> bool {
        self.step(
            profile,
            workers,
            || Utc::now().timestamp_millis(),
            Instant::now(),
        )
    }
    pub(crate) fn step(
        &mut self,
        profile: Arc<Local>,
        workers: &[&Worker],
        clock: fn() -> i64,
        mono: Instant,
    ) -> bool {
        let wall = clock();
        if !profile.client.unlocked() {
            *self = Self::default();
            return false;
        }
        if self
            .profile
            .as_ref()
            .is_none_or(|p| !p.client.same_session(&profile.client))
        {
            *self = Self {
                profile: Some(profile.clone()),
                ..Default::default()
            };
        }
        let mut rollback = false;
        let continuous = self.last.is_some_and(|(prev, t)| {
            let elapsed = mono.saturating_duration_since(t).as_millis() as i64;
            let delta = wall - prev;
            rollback = delta < -1000 || elapsed - delta > 2000;
            elapsed <= GAP && delta >= 0 && (elapsed - delta).abs() <= 2000
        });
        if continuous && self.last.is_some_and(|(prev, _)| wall - prev < 250) {
            return false;
        }
        let last = self.last.replace((wall, mono));
        let stamps = profile.outbox_version();
        let mut notify = false;
        if self.stamps != Some(stamps) {
            let Some(alarms) = profile.alarms() else {
                self.last = None;
                return false;
            };
            notify = alarms.iter().any(|a| {
                a.review
                    && !self
                        .alarms
                        .iter()
                        .any(|b| b.id == a.id && b.revision == a.revision)
            });
            self.alarms = alarms;
            self.stamps = Some(stamps);
        }
        for alarm in &self.alarms {
            if alarm.review && !alarm.orphan {
                continue;
            }
            let due = alarm.utc * 1000;
            if !alarm.orphan && !rollback && due > wall {
                continue;
            }
            if !alarm.orphan
                && continuous
                && last.is_some_and(|(prev, _)| prev < due)
                && workers
                    .iter()
                    .find(|w| w.local().is_some_and(|l| l.owner == alarm.owner))
                    .is_some_and(|w| {
                        w.dispatch_schedule(
                            &alarm.id,
                            alarm.revision,
                            Some(Automatic {
                                utc: alarm.utc,
                                clock,
                            }),
                        )
                        .is_some()
                    })
            {
                continue;
            }
            if !alarm.orphan
                && profile.pending(&alarm.id, alarm.revision)
                && continuous
                && wall - due < GAP
            {
                continue;
            }
            notify |= profile.mark_review(alarm).is_some();
            self.stamps = None;
        }
        notify
    }
}
