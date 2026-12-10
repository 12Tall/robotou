//! Long jobs (downloads, uploads, installs, copies) and how far along they are, for the status
//! line and the jobs list.
//!
//! The code doing the work holds a [`Job`]; dropping it ends the job, however the work ended, so
//! a job can never be shown after it stopped. The app keeps a [`JobWatch`] of each job to show
//! it and to ask it to stop.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::t;

/// What `done` and `total` count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Unit {
    #[default]
    Bytes,
    /// Files, folders, entries.
    Items,
}

#[derive(Debug, Default)]
struct Status {
    phase: Option<String>,
    done: u64,
    total: Option<u64>,
    unit: Unit,
}

#[derive(Debug)]
struct State {
    id: u64,
    title: String,
    started: Instant,
    cancellable: bool,
    cancel: Arc<AtomicBool>,
    ended: AtomicBool,
    status: Mutex<Status>,
}

/// A running job, held by the code doing it. Dropping it ends the job.
#[derive(Debug)]
pub struct Job(Arc<State>);

/// The app's view of a job: what it shows, and a way to ask it to stop.
#[derive(Debug, Clone)]
pub struct JobWatch(Arc<State>);

impl PartialEq for JobWatch {
    fn eq(&self, other: &Self) -> bool {
        self.0.id == other.0.id
    }
}

impl Eq for JobWatch {}

/// A job as shown, at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobView {
    pub id: u64,
    pub title: String,
    pub phase: Option<String>,
    pub done: u64,
    pub total: Option<u64>,
    pub unit: Unit,
    pub elapsed: Duration,
    pub cancellable: bool,
    /// Asked to stop, and not stopped yet.
    pub cancelling: bool,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

impl Job {
    /// A job that cannot be stopped from the jobs list.
    pub fn new(title: impl Into<String>) -> Job {
        Job::make(title.into(), false, Arc::new(AtomicBool::new(false)))
    }

    /// A job the jobs list can stop: the work checks [`Job::cancelled`] (or the flag of
    /// [`Job::cancel_flag`]) and gives up.
    pub fn cancellable(title: impl Into<String>) -> Job {
        Job::make(title.into(), true, Arc::new(AtomicBool::new(false)))
    }

    /// A job stopped through a flag the work already checks.
    pub fn with_cancel(title: impl Into<String>, cancel: Arc<AtomicBool>) -> Job {
        Job::make(title.into(), true, cancel)
    }

    fn make(title: String, cancellable: bool, cancel: Arc<AtomicBool>) -> Job {
        Job(Arc::new(State {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            title,
            started: Instant::now(),
            cancellable,
            cancel,
            ended: AtomicBool::new(false),
            status: Mutex::new(Status::default()),
        }))
    }

    /// For the app, to show the job.
    pub fn watch(&self) -> JobWatch {
        JobWatch(Arc::clone(&self.0))
    }

    fn status(&self) -> std::sync::MutexGuard<'_, Status> {
        self.0.status.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What it does now, e.g. `uploading`; the amount done starts again from nothing.
    pub fn phase(&self, phase: impl Into<String>) {
        let mut status = self.status();
        status.phase = Some(phase.into());
        status.done = 0;
        status.total = None;
    }

    /// How much of how much is done.
    pub fn progress(&self, done: u64, total: Option<u64>, unit: Unit) {
        let mut status = self.status();
        status.done = done;
        status.total = total;
        status.unit = unit;
    }

    /// `n` more done.
    pub fn add(&self, n: u64) {
        let mut status = self.status();
        status.done = status.done.saturating_add(n);
    }

    /// Whether the user asked it to stop.
    pub fn cancelled(&self) -> bool {
        self.0.cancel.load(Ordering::Relaxed)
    }

    /// The flag set when the user asks it to stop, for code that takes one.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.0.cancel)
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.0.ended.store(true, Ordering::Relaxed);
    }
}

impl JobWatch {
    pub fn id(&self) -> u64 {
        self.0.id
    }

    pub fn ended(&self) -> bool {
        self.0.ended.load(Ordering::Relaxed)
    }

    /// Asks the job to stop; false when it cannot be stopped.
    pub fn cancel(&self) -> bool {
        if self.0.cancellable {
            self.0.cancel.store(true, Ordering::Relaxed);
        }
        self.0.cancellable
    }

    pub fn view(&self) -> JobView {
        let status = self.0.status.lock().unwrap_or_else(PoisonError::into_inner);
        JobView {
            id: self.0.id,
            title: self.0.title.clone(),
            phase: status.phase.clone(),
            done: status.done,
            total: status.total,
            unit: status.unit,
            elapsed: self.0.started.elapsed(),
            cancellable: self.0.cancellable,
            cancelling: self.0.cancel.load(Ordering::Relaxed),
        }
    }
}

impl JobView {
    /// How far along, e.g. `3.2 MB of 10.0 MB · 32%`, `2 of 5`, `1.5 MB`; empty when nothing is
    /// known.
    pub fn amount(&self) -> String {
        let shown = |n: u64| match self.unit {
            Unit::Bytes => bytes(n),
            Unit::Items => n.to_string(),
        };
        match self.total {
            Some(total) if total > 0 => {
                let percent = (self.done.min(total) * 100) / total;
                t!(
                    "{done} of {total} · {percent}%",
                    done = shown(self.done),
                    total = shown(total),
                    percent
                )
            }
            _ if self.done > 0 => shown(self.done),
            _ => String::new(),
        }
    }

    /// The fraction done, when the total is known.
    pub fn fraction(&self) -> Option<f64> {
        self.total
            .filter(|t| *t > 0)
            .map(|t| self.done.min(t) as f64 / t as f64)
    }

    /// How much of how much, without the percent: `512.0 KB of 2.0 MB`, `2 of 5`, `1.5 MB`.
    pub fn amount_only(&self) -> String {
        if self.done == 0 {
            return String::new();
        }
        let shown = |n: u64| match self.unit {
            Unit::Bytes => bytes(n),
            Unit::Items => n.to_string(),
        };
        match self.total.filter(|t| *t > 0) {
            Some(total) => t!(
                "{done} of {total}",
                done = shown(self.done),
                total = shown(total)
            ),
            None => shown(self.done),
        }
    }

    /// The percent done, when the total is known.
    pub fn percent(&self) -> Option<u64> {
        self.fraction().map(|f| (f * 100.0) as u64)
    }

    /// Short, for the status line: percent first (it stays when the line is cut), then title,
    /// phase, amount and time taken.
    pub fn short(&self) -> String {
        let mut parts = vec![self.title.clone()];
        if let Some(phase) = &self.phase {
            parts.push(phase.clone());
        }
        let amount = self.amount_only();
        if !amount.is_empty() {
            parts.push(amount);
        }
        parts.push(clock(self.elapsed));
        if self.cancelling {
            parts.push(t!("stopping"));
        }
        let text = parts.join(" · ");
        match self.percent() {
            Some(percent) => format!("{percent}% {text}"),
            None => text,
        }
    }

    /// One line: title, phase, amount, time taken.
    pub fn line(&self) -> String {
        let mut parts = vec![self.title.clone()];
        if let Some(phase) = &self.phase {
            parts.push(phase.clone());
        }
        let amount = self.amount();
        if !amount.is_empty() {
            parts.push(amount);
        }
        parts.push(clock(self.elapsed));
        if self.cancelling {
            parts.push(t!("stopping"));
        }
        parts.join(" · ")
    }
}

/// `850 B`, `12.3 KB`, `4.0 MB`, `1.2 GB`.
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut value = n as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// `0:07`, `12:30`, `1:02:03`.
pub fn clock(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

/// The spinner's frame for a job that has run `elapsed`: it turns ten times a second.
pub fn spinner(elapsed: Duration) -> &'static str {
    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    FRAMES[(elapsed.as_millis() / 100) as usize % FRAMES.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_ends_when_its_holder_drops_it() {
        let job = Job::new("copy");
        let watch = job.watch();
        assert!(!watch.ended());
        drop(job);
        assert!(watch.ended());
    }

    #[test]
    fn progress_phase_and_cancel_are_seen_by_the_watch() {
        let job = Job::cancellable("upload");
        let watch = job.watch();
        job.phase("uploading");
        job.progress(512 * 1024, Some(2 * 1024 * 1024), Unit::Bytes);
        let view = watch.view();
        assert_eq!(view.phase.as_deref(), Some("uploading"));
        assert_eq!(view.amount(), "512.0 KB of 2.0 MB · 25%");
        assert_eq!(view.fraction(), Some(0.25));
        assert!(!job.cancelled());
        assert!(watch.cancel());
        assert!(job.cancelled() && watch.view().cancelling);
        assert!(watch.view().line().ends_with("stopping"));
        assert!(
            watch
                .view()
                .short()
                .starts_with("25% upload · uploading · 512.0 KB of 2.0 MB · 0:00"),
            "{}",
            watch.view().short()
        );

        // A new phase counts again from nothing.
        job.phase("checking");
        assert_eq!(watch.view().amount(), "");
        job.progress(2, Some(5), Unit::Items);
        assert_eq!(watch.view().amount(), "2 of 5 · 40%");
    }

    #[test]
    fn a_job_without_a_stop_cannot_be_cancelled() {
        let job = Job::new("install");
        assert!(!job.watch().cancel());
        assert!(!job.cancelled());
    }

    #[test]
    fn sizes_times_and_the_spinner() {
        assert_eq!(bytes(900), "900 B");
        assert_eq!(bytes(1536), "1.5 KB");
        assert_eq!(bytes(10 * 1024 * 1024), "10.0 MB");
        assert_eq!(clock(Duration::from_secs(7)), "0:07");
        assert_eq!(clock(Duration::from_secs(750)), "12:30");
        assert_eq!(clock(Duration::from_secs(3723)), "1:02:03");
        assert_ne!(
            spinner(Duration::from_millis(0)),
            spinner(Duration::from_millis(100))
        );
    }
}
