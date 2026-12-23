//! One scheduler per running desk, not per calendar view or parked workspace.
use crate::app::App;
use robotou_core::{i18n::tr, Ctx, PaneKind};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::{Duration, Instant};

mod center;
pub(crate) use center::Center;
#[cfg(test)]
mod tests;

const MODULE_LABELS: [&str; 3] = ["Mail", "Calendar", "Microsoft To Do"];
const MODULES: [&str; 3] = ["mail", "calendar", "todo"];

pub(crate) fn setup_field(kind: &PaneKind) -> Option<&'static str> {
    match kind.context() {
        "mail" | "mailpanel" => Some("sync.mail"),
        "calendar" => Some("sync.calendar"),
        "todo" => Some("sync.todo"),
        _ => None,
    }
}

#[derive(Default, Clone, PartialEq, Eq)]
pub(crate) struct Settings {
    managed: bool,
    mail_desktop: bool,
    enabled: bool,
    startup: bool,
    retry: bool,
    modules: [bool; 3],
    seconds: [u64; 3],
}
impl Settings {
    pub(crate) fn read(text: &str) -> anyhow::Result<Self> {
        let table = text
            .parse::<toml::Table>()
            .map_err(|_| anyhow::anyhow!("Invalid configuration"))?;
        let mut s = Self {
            seconds: [60, 300, 300],
            ..Default::default()
        };
        let Some(v) = table.get("sync") else {
            return Ok(s);
        };
        let section = v
            .as_table()
            .ok_or_else(|| anyhow::anyhow!("Expected [sync]"))?;
        let flag = |key: &str, default: bool| -> anyhow::Result<bool> {
            match section.get(key) {
                Some(v) => v
                    .as_bool()
                    .ok_or_else(|| anyhow::anyhow!("sync.{key}: expected true/false")),
                None => Ok(default),
            }
        };
        s.managed = true;
        s.enabled = flag("enabled", false)?;
        s.startup = flag("startup", true)?;
        s.retry = flag("retry", true)?;
        s.mail_desktop = cfg!(any(target_os = "linux", windows, target_os = "macos"))
            && flag("mail_desktop", false)?;
        for (i, key) in MODULES.iter().enumerate() {
            s.modules[i] = flag(key, false)?;
            if let Some(v) = section.get(&format!("{key}_minutes")) {
                let n = v
                    .as_integer()
                    .filter(|n| (1..=1440).contains(n))
                    .ok_or_else(|| anyhow::anyhow!("sync.{key}_minutes: 1..1440"))?;
                s.seconds[i] = n as u64 * 60;
            }
        }
        Ok(s)
    }
}

struct Clock {
    next: Instant,
    seconds: u64,
    failures: u32,
}
impl Clock {
    fn new(now: Instant, seconds: u64, start: bool) -> Self {
        Self {
            next: if start {
                now
            } else {
                now + Duration::from_secs(seconds)
            },
            seconds,
            failures: 0,
        }
    }
    fn due(&self, now: Instant, manual: bool) -> bool {
        manual || now >= self.next
    }
    fn finish(&mut self, now: Instant, ok: bool, retry: bool) {
        let delay = if ok {
            self.failures = 0;
            self.seconds
        } else {
            let delay = if retry { 15 } else { self.seconds };
            let backoff = delay.saturating_mul(1 << self.failures.min(12));
            self.failures += 1;
            backoff.min(self.seconds.max(900))
        };
        self.next = now + Duration::from_secs(delay);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Synced,
    Planner(PlannerReport),
    Failed,
    Locked,
    Authorize,
    Busy,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PlannerReport {
    pub(crate) download_only: bool,
    pub(crate) writes: u32,
    pub(crate) local: i64,
    pub(crate) pending: bool,
    pub(crate) skipped: bool,
}

impl PlannerReport {
    fn label(self) -> String {
        let mut parts = Vec::new();
        if self.download_only {
            parts.push(tr("Download only. Choose Sync options to enable uploads.").to_owned());
        } else {
            parts.push(format!(
                "{}: {}",
                tr("Successful cloud writes"),
                self.writes
            ));
        }
        if self.local > 0 {
            parts.push(format!(
                "{}: {} ({} → Y)",
                tr("Local only"),
                self.local,
                tr("Sync options")
            ));
        }
        if self.pending {
            parts.push(tr("Review pending changes in Sync options.").to_owned());
        }
        if self.skipped {
            parts.push(tr("Some Outlook events are unsupported and were skipped.").to_owned());
        }
        parts.join(" · ")
    }
}

impl Outcome {
    pub(crate) fn label(self) -> String {
        tr(match self {
            Self::Synced => "Synced",
            Self::Planner(report) => return report.label(),
            Self::Failed => "Sync failed",
            Self::Locked => "Unlock Mail or 2FA first",
            Self::Authorize => "Authorize in Sync options",
            Self::Busy => "Unavailable or busy",
        })
        .to_owned()
    }
}

enum Job {
    Mail(Vec<mpsc::Receiver<bool>>, bool),
    Graph(mpsc::Receiver<Outcome>, Arc<AtomicBool>),
}
impl Job {
    fn poll(&mut self) -> Option<Outcome> {
        use mpsc::TryRecvError::*;
        match self {
            Self::Mail(replies, ok) => {
                replies.retain(|r| match r.try_recv() {
                    Err(Empty) => true,
                    result => {
                        *ok &= result == Ok(true);
                        false
                    }
                });
                replies.is_empty().then_some(if *ok {
                    Outcome::Synced
                } else {
                    Outcome::Failed
                })
            }
            Self::Graph(rx, _) => match rx.try_recv() {
                Ok(v) => Some(v),
                Err(Empty) => None,
                Err(Disconnected) => Some(Outcome::Failed),
            },
        }
    }
    fn cancel(&self) {
        if let Self::Graph(_, stop) = self {
            stop.store(true, Ordering::Release)
        }
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Request {
    All,
    One(usize),
    Retry,
}

struct ManualRun {
    targets: [bool; 3],
    results: [Option<Outcome>; 3],
}
impl ManualRun {
    fn progress(&self) -> (usize, usize) {
        let done = self.results.iter().flatten().count();
        let total = self.targets.iter().filter(|&&selected| selected).count();
        (done, total)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct ModuleState {
    selected: bool,
    running: bool,
    minutes: Option<u64>,
    last: Option<(chrono::NaiveDateTime, Outcome)>,
}

#[derive(Default)]
pub(crate) struct Display {
    states: [ModuleState; 3],
    request: Option<Request>,
    pub reload: bool,
    pub running: bool,
    pub configured: bool,
    pub history: Arc<str>,
    pub progress: Option<(usize, usize)>,
    failed: [bool; 3],
}
impl Display {
    /// Extra displays send requests to the same scheduler and show its status.
    #[cfg(any(target_os = "linux", windows))]
    pub(crate) fn follow(&mut self, primary: &mut Self) -> bool {
        if let Some(request) = self.request.take() {
            primary.request(request);
        }
        primary.reload |= std::mem::take(&mut self.reload);
        let changed = self.states != primary.states
            || self.running != primary.running
            || self.configured != primary.configured
            || self.progress != primary.progress
            || self.failed != primary.failed
            || !Arc::ptr_eq(&self.history, &primary.history);
        if changed {
            self.states = primary.states;
            self.running = primary.running;
            self.configured = primary.configured;
            self.progress = primary.progress;
            self.failed = primary.failed;
            self.history.clone_from(&primary.history);
        }
        changed
    }

    pub fn request(&mut self, request: Request) {
        if self.progress.is_none() {
            self.request.get_or_insert(request);
        }
    }

    pub fn failed_modules(&self) -> impl Iterator<Item = &'static str> + '_ {
        MODULE_LABELS
            .into_iter()
            .enumerate()
            .filter(|(i, _)| self.failed[*i])
            .map(|(_, label)| tr(label))
    }
}
pub(crate) struct Hub {
    config: Settings,
    clocks: [Clock; 3],
    mail_started: bool,
    // Only explicit requests report to the user. Timer runs stay quiet.
    manual: Option<ManualRun>,
    failed: [bool; 3],
    last: [Option<(chrono::NaiveDateTime, Outcome)>; 3],
    jobs: [Option<Job>; 3],
    history: std::collections::VecDeque<String>,
    history_text: Option<Arc<str>>,
    next_check: Instant,
}
impl Hub {
    pub fn new() -> Self {
        Self::with_settings(Self::settings(), Instant::now())
    }

    fn configure(&mut self, config: Settings, now: Instant) {
        for (i, job) in self.jobs.iter().enumerate() {
            if !config.modules[i] {
                self.failed[i] = false;
            }
            if self.config.enabled == config.enabled
                && self.config.modules[i] == config.modules[i]
                && self.config.seconds[i] == config.seconds[i]
            {
                continue;
            }
            if let Some(job) = job {
                job.cancel();
            }
            if i == 0 {
                self.mail_started = false;
            }
            self.clocks[i] = Clock::new(now, config.seconds[i], config.startup);
        }
        self.config = config;
    }

    fn with_settings(config: Settings, now: Instant) -> Self {
        let clocks = config.seconds.map(|n| Clock::new(now, n, config.startup));

        Self {
            config,
            clocks,
            mail_started: false,
            manual: None,
            failed: [false; 3],
            last: [None; 3],
            jobs: [None, None, None],
            history: Default::default(),
            history_text: None,
            next_check: now,
        }
    }
    fn settings() -> Settings {
        Settings::read(&crate::persist::user_config_text()).unwrap_or(Settings {
            managed: true,
            ..Settings::default()
        })
    }
    fn live_mail(&mut self, now: Instant, manual: bool) -> bool {
        if !self.config.enabled || !self.config.modules[0] {
            return false;
        }
        self.mail_started |= self.clocks[0].due(now, manual);
        self.mail_started
    }
    pub fn managed(&self) -> bool {
        self.config.managed
    }
    fn retry_targets(&self) -> [bool; 3] {
        std::array::from_fn(|i| self.failed[i] && self.jobs[i].is_none())
    }
    fn record(&mut self, i: usize, outcome: Outcome) {
        self.failed[i] = self.config.modules[i] && outcome == Outcome::Failed;
        if let Some(run) = &mut self.manual {
            if run.targets[i] {
                run.results[i].get_or_insert(outcome);
            }
        }
        let stamp = chrono::Local::now().naive_local();
        self.last[i] = Some((stamp, outcome));
        let module = tr(MODULE_LABELS[i]);
        self.history.push_front(format!(
            "{}  {module}  {}",
            stamp.format("%m-%d %H:%M:%S"),
            outcome.label()
        ));
        self.history.truncate(50);
        self.history_text = None;
    }
    fn take_report(&mut self) -> Option<String> {
        let (done, total) = self.manual.as_ref()?.progress();
        if done < total {
            return None;
        }
        let results = self.manual.take()?.results;
        let mut report = Vec::new();
        for (i, result) in results.into_iter().enumerate() {
            if let Some(outcome) = result {
                let label = if outcome == Outcome::Failed && self.failed[i] {
                    tr("Sync failed · click Retry failed").to_owned()
                } else {
                    outcome.label()
                };
                report.push(format!("{} · {label}", tr(MODULE_LABELS[i])));
            }
        }
        (!report.is_empty()).then(|| report.join("  |  "))
    }
    fn start(&self, app: &mut App, i: usize) -> Result<Job, Outcome> {
        if i == 0 {
            if !crate::addons::is_enabled("mail")
                || !robotou_vault::mail_vault_path().is_some_and(|p| p.is_file())
            {
                return Err(Outcome::Busy);
            }
            // Prefer the reader's selected folders. If only the account panel exists
            // it has its own inbox worker. Never refresh both copies of an account.
            let main = crate::addons::mail_kind("main");
            let kind = if app
                .panes
                .values()
                .any(|p| crate::addons::canonical_kind(p.kind()) == main)
            {
                main
            } else {
                app.ensure_box(crate::app::Launcher::Mail);
                crate::addons::mail_kind("panel")
            };
            let replies = app
                .panes
                .values_mut()
                .find(|p| crate::addons::canonical_kind(p.kind()) == kind)
                .map(|pane| pane.scheduled_refresh(self.managed(), true))
                .unwrap_or_default();
            return if replies.is_empty() {
                let ring = robotou_vault::Keyring::shared();
                Err(if ring.is_generation_unlocked(ring.generation()) {
                    Outcome::Busy
                } else {
                    Outcome::Locked
                })
            } else {
                Ok(Job::Mail(replies, true))
            };
        }
        let module = MODULES[i];
        if !crate::addons::is_enabled(module) {
            return Err(Outcome::Busy);
        }
        let stop = Arc::<AtomicBool>::default();
        let cancel = stop.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name(format!("sync-{module}"))
            .spawn(move || {
                let _ = tx.send(crate::calendar::scheduled(module, &cancel));
            })
            .map_err(|_| Outcome::Failed)?;
        Ok(Job::Graph(rx, stop))
    }
    pub fn poll(&mut self, app: &mut App) -> bool {
        let now = Instant::now();
        let request = app
            .sync_view
            .request
            .take()
            .filter(|_| self.manual.is_none());
        let reload = std::mem::take(&mut app.sync_view.reload);
        if now < self.next_check && request.is_none() && !reload {
            return false;
        }
        self.next_check = now + Duration::from_millis(500);
        if reload || request.is_some() {
            self.configure(Self::settings(), now);
        }
        self.tick(app, now, request, Self::start)
    }
    fn tick(
        &mut self,
        app: &mut App,
        now: Instant,
        request: Option<Request>,
        mut start: impl FnMut(&Self, &mut App, usize) -> Result<Job, Outcome>,
    ) -> bool {
        let targets = match request {
            Some(Request::One(index)) => {
                std::array::from_fn(|i| index == i && self.config.modules[i])
            }
            Some(Request::All) => self.config.modules,
            Some(Request::Retry) => self.retry_targets(),
            None => [false; 3],
        };
        let live = self.live_mail(now, targets[0]) && crate::addons::is_enabled("mail");
        self.manage_mail(app, live);
        let configured = self.config.modules.contains(&true);
        let mut dirty = request.is_some() || app.sync_view.configured != configured;
        app.sync_view.configured = configured;
        if targets.contains(&true) {
            self.manual = Some(ManualRun {
                targets,
                results: [None; 3],
            });
        } else if request == Some(Request::Retry) {
            app.notify(tr("No failed modules to retry").to_owned());
        } else if request == Some(Request::All) {
            app.run_command("sync.settings", Vec::new());
            app.notify(tr("Select modules in Settings → Automatic sync").to_owned());
        }
        let mut refresh = false;
        for (i, requested) in targets.into_iter().enumerate() {
            if let Some(job) = &mut self.jobs[i] {
                if let Some(outcome) = job.poll() {
                    self.jobs[i] = None;
                    self.record(i, outcome);
                    self.clocks[i].finish(
                        now,
                        matches!(outcome, Outcome::Synced | Outcome::Planner(_)),
                        self.config.retry,
                    );
                    dirty = true;
                    refresh |= i != 0;
                }
                continue;
            }
            // An explicit retry never starts another module, even if its timer is due.
            let automatic = request.is_none()
                && self.config.enabled
                && self.config.modules[i]
                && !self.manual.as_ref().is_some_and(|run| run.targets[i]);
            if !(requested || automatic) || !self.clocks[i].due(now, requested) {
                continue;
            }
            match start(self, app, i) {
                Ok(job) => self.jobs[i] = Some(job),
                Err(outcome) => {
                    self.record(i, outcome);
                    self.clocks[i].finish(now, false, self.config.retry);
                }
            }
            dirty = true;
        }
        if refresh {
            for pane in app.panes.values_mut().filter(|p|matches!(p.kind(), PaneKind::Addon{addon,..} if matches!(addon.as_str(),"calendar"|"todo"))) {
                pane.run_command("planner.refresh", &[], &mut Ctx::new());
            }
        }
        if let Some(summary) = self.take_report() {
            app.notify(summary);
        }
        let running = self.jobs.iter().any(Option::is_some);
        let progress = self.manual.as_ref().map(ManualRun::progress);
        let failed = self.retry_targets();
        let states = std::array::from_fn(|i| ModuleState {
            selected: self.config.modules[i],
            running: self.jobs[i].is_some(),
            minutes: (self.config.enabled && self.config.modules[i])
                .then_some(self.config.seconds[i] / 60),
            last: self.last[i],
        });
        dirty |= states != app.sync_view.states;
        app.sync_view.states = states;
        dirty |= app.sync_view.running != running
            || app.sync_view.progress != progress
            || app.sync_view.failed != failed;
        app.sync_view.running = running;
        app.sync_view.progress = progress;
        app.sync_view.failed = failed;
        // Share the same immutable history across workspaces, even when two
        // successive results format to identical lines within the same second.
        let history = self.history_text.get_or_insert_with(|| {
            self.history
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("\n")
                .into()
        });
        if !Arc::ptr_eq(&app.sync_view.history, history) {
            app.sync_view.history = history.clone();
            dirty = true;
        }
        dirty
    }
    pub fn manage_mail(&self, app: &mut App, live: bool) {
        let main = crate::addons::mail_kind("main");
        let owner = if app
            .panes
            .values()
            .any(|p| crate::addons::canonical_kind(p.kind()) == main)
        {
            main
        } else {
            crate::addons::mail_kind("panel")
        };
        let mut available = live;
        for pane in app.panes.values_mut().filter(|p| {
            matches!(crate::addons::canonical_kind(p.kind()), PaneKind::Addon { addon,.. } if addon.as_str()=="mail")
        }) {
            pane.scheduled_refresh(self.managed(), false);
            let selected=available && crate::addons::canonical_kind(pane.kind())==owner;
            pane.set_live_refresh(selected);
            pane.set_desktop_notifications(selected && self.config.mail_desktop);
            available &= !selected;
        }
    }
}
