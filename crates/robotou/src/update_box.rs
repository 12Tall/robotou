//! Updates inside robotou: Help › Check for updates asks GitHub on a thread and shows the newest
//! build, when it was published and what changed since this one; "Update now" downloads it as a
//! cancellable job and queues a restart on success. After an update, the first start
//! shows once what changed since the build that ran before.

use std::sync::mpsc::{channel, Receiver, TryRecvError};

use robotou_core::jobs::{Job, Unit};
use robotou_core::{t, take_confirmed, Confirm};

use crate::app::App;
use crate::confirm::Then;
use crate::modes::Mode;
use crate::update::{Available, Changes, Release};

/// Asks for the newest build and what changed (a stand-in in tests).
pub type FindUpdate = fn() -> Result<Available, String>;
/// Installs a build over this one for the next start, telling `progress` how far it is.
pub type InstallUpdate = fn(&Release, &Job) -> Result<(), String>;

/// The in-app update's state.
pub struct Updates {
    pub find: FindUpdate,
    pub install: InstallUpdate,
    /// The commit this build is from; `None` for a local build, which is never replaced from
    /// here (as `robotou update` replaces it only with `--force`).
    pub built: Option<&'static str>,
    /// The check the user asked for, while it runs.
    checking: Option<Receiver<Result<Available, String>>>,
    /// The build the open box offers.
    offer: Option<Release>,
    /// The install, while it runs: its message.
    installing: Option<Receiver<(String, bool)>>,
    pub(crate) restart: bool,
    /// What changed since the build that ran before, once fetched.
    pub whats_new: Option<Receiver<(String, Changes)>>,
}

impl Updates {
    pub(crate) fn installing(&self) -> bool {
        self.installing.is_some()
    }
}

impl Default for Updates {
    fn default() -> Self {
        Updates {
            find: crate::update::available,
            install: install_release,
            built: crate::update::BUILD_COMMIT,
            checking: None,
            offer: None,
            installing: None,
            restart: false,
            whats_new: None,
        }
    }
}

fn install_release(release: &Release, progress: &Job) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    progress.phase(t!("downloading"));
    crate::update::install_with(release, &exe, &mut |done, total| {
        progress.progress(done, total, Unit::Bytes);
        !progress.cancelled()
    })
    .map_err(|e| format!("{e:#}"))
}

/// "abc1234, published 2026-12-10" or "abc1234".
fn described(release: &Release) -> String {
    match &release.date {
        Some(date) => t!(
            "{release}, published {date}",
            release = release.short(),
            date
        ),
        None => release.short().to_string(),
    }
}

impl App {
    /// `app.update`: checks for a newer build and offers it; agreed (`--confirmed`), installs
    /// the build offered.
    pub(crate) fn update_command(&mut self, mut args: Vec<String>) {
        if take_confirmed(&mut args) {
            return self.install_update();
        }
        if self.updates.checking.is_some() {
            return self.notify(t!("already checking for updates"));
        }
        if self.updates.installing.is_some() {
            return self.notify(t!("an update is already being installed"));
        }
        let find = self.updates.find;
        let job = Job::new(t!("checking for updates"));
        self.add_job(job.watch());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let found = find();
            drop(job);
            let _ = tx.send(found);
        });
        self.updates.checking = Some(rx);
    }

    fn install_update(&mut self) {
        let Some(release) = self.updates.offer.take() else {
            return self.notify(t!("check for updates first"));
        };
        if self.updates.installing.is_some() {
            return self.notify(t!("an update is already being installed"));
        }
        let install = self.updates.install;
        let job = Job::cancellable(t!(
            "updating robotou to {release}",
            release = release.short()
        ));
        self.add_job(job.watch());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let result = install(&release, &job);
            let installed = result.is_ok();
            let message = match result {
                Ok(()) => t!(
                    "robotou was updated to {release}; preparing to restart",
                    release = release.short()
                ),
                Err(err) => t!(
                    "update to {release} failed: {err}",
                    release = release.short(),
                    err
                ),
            };
            drop(job);
            let _ = tx.send((message, installed));
        });
        self.updates.installing = Some(rx);
        self.notify(t!("updating robotou in the background…"));
    }

    /// Takes in what the update threads found; true when the screen changed.
    pub(crate) fn poll_updates(&mut self) -> bool {
        let mut dirty = false;
        if let Some(rx) = &self.updates.checking {
            match rx.try_recv() {
                Ok(found) => {
                    self.updates.checking = None;
                    self.offer_update(found);
                    dirty = true;
                }
                Err(TryRecvError::Disconnected) => self.updates.checking = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.updates.installing {
            match rx.try_recv() {
                Ok((message, installed)) => {
                    self.updates.restart |= installed;
                    self.updates.installing = None;
                    self.notify(message);
                    dirty = true;
                }
                Err(TryRecvError::Disconnected) => self.updates.installing = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        // Shown when nothing else is open, so it never covers a question.
        if matches!(self.mode, Mode::Normal) {
            if let Some(rx) = &self.updates.whats_new {
                match rx.try_recv() {
                    Ok((before, changes)) => {
                        self.updates.whats_new = None;
                        self.show_whats_new(&before, changes);
                        dirty = true;
                    }
                    Err(TryRecvError::Disconnected) => self.updates.whats_new = None,
                    Err(TryRecvError::Empty) => {}
                }
            }
        }
        dirty
    }

    fn offer_update(&mut self, found: Result<Available, String>) {
        let available = match found {
            Ok(available) => available,
            Err(err) => return self.notify(t!("cannot check for updates: {err}", err)),
        };
        let release = available.release;
        let Some(built) = self.updates.built else {
            return self.notify(t!(
                "this robotou was built locally; the newest build is {release}: robotou update --force installs it",
                release = described(&release)
            ));
        };
        if built == release.commit {
            return self.notify(t!(
                "robotou is up to date ({release})",
                release = described(&release)
            ));
        }
        let (message, items) = match available.changes {
            Some(changes) => (
                t!(
                    "{release} is newer than this build ({this}): {count} change(s). Robotou will verify the download and restart after installation.",
                    release = described(&release),
                    this = crate::update::this_build(),
                    count = changes.total
                ),
                changes.titles,
            ),
            None => (
                t!(
                    "{release} is newer than this build ({this}). Robotou will verify the download and restart after installation.",
                    release = described(&release),
                    this = crate::update::this_build()
                ),
                Vec::new(),
            ),
        };
        self.updates.offer = Some(release);
        if !matches!(self.mode, Mode::Normal) {
            // Something else is asking: the box waits for the user to ask again.
            return self.notify(t!(
                "a newer robotou is available: Help › Check for updates shows it"
            ));
        }
        self.ask(Confirm {
            title: t!("Update robotou?"),
            message,
            items,
            yes: t!("Update now"),
            command: "app.update".into(),
            args: Vec::new(),
        });
    }

    fn show_whats_new(&mut self, before: &str, changes: Changes) {
        let message = t!(
            "Updated from {before} to {this}: {count} change(s).",
            before = &before[..before.len().min(7)],
            this = crate::update::this_build(),
            count = changes.total
        );
        self.ask_then(
            Confirm {
                title: t!("What's new in robotou"),
                message,
                items: changes.titles,
                yes: t!("Close"),
                command: "".into(),
                args: Vec::new(),
            },
            Then::Info,
        );
    }
}
