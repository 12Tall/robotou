//! The session manager's data and actions: the workspace's kept terminal sessions, here (its
//! kept shells) and on its host (its terminals there, and any left under robotou's old names),
//! its kept jobs on the host (M8-5c: shown, interrupted, ended, run again, forgotten) and what
//! runs for it while connected; listed off the UI thread every few seconds while the manager is
//! open. A job of the workspace that ends while the manager is not in front is told on the status
//! line.

pub(crate) mod import;
pub(crate) mod labels;
mod lifecycle;
pub(crate) use lifecycle::Restart;

use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context as _};
use robotou_core::sessions::{
    AttachedRow, JobRow, KeptSession, SessionPlace, SessionRow, SessionsView,
};
use robotou_core::t;
use robotou_core::{PaneEvent, PaneKind};
use robotou_server::jobs::{JobInfo, JobState};
use robotou_term::kept;

use crate::app::{App, DockKind, Focus, Launcher};

/// How often the open manager lists the sessions again.
const EVERY: Duration = Duration::from_secs(3);

/// What one listing found: the kept shells here (or why not), and the host's sessions with
/// the host's clock (`None`: no remote workspace).
struct Listing {
    server: Option<lifecycle::Snapshot>,
    generation: u64,
    local_client: Option<robotou_server::Client>,
    local: Result<Vec<KeptSession>, String>,
    now: u64,
    host: Option<Result<HostListing, String>>,
    /// The host's kept jobs; `None` when it has no robotou server.
    jobs: Option<Result<Vec<JobInfo>, String>>,
}

struct HostListing {
    imports: HashMap<String, (String, String)>,
    now: u64,
    client: robotou_server::Client,
    sessions: Vec<KeptSession>,
}

struct EndManyResult {
    text: String,
    succeeded: Vec<String>,
}

/// How often the workspace's jobs are looked at for ends to tell, when the manager is not open.
const NOTICE_EVERY: Duration = Duration::from_secs(10);

/// The active listing and the separate read-only preview of a parked workspace.
#[derive(Default)]
pub struct SessionsState {
    /// Instance and label from the open manager only. Never written into a layout.
    imports: HashMap<String, (String, String)>,
    server: Option<lifecycle::Snapshot>,
    labels: labels::Watches,
    preview: Option<(u64, Receiver<Listing>)>,
    pending: Option<Receiver<Listing>>,
    asked: Option<Instant>,
    /// Asked again while a listing was on its way.
    again: bool,
    /// Host sessions to end before the next listing.
    end_on_host: Vec<String>,
    /// Jobs of other workspaces are listed too.
    others: bool,
    /// The jobs of the last listing, for `run again`.
    pub(crate) jobs: Vec<JobInfo>,
    /// The workspace's jobs seen running, to tell when they end.
    pub(crate) running: std::collections::HashSet<String>,
    /// A look at the jobs for ends, on its way, and when the last was asked for.
    notices: Option<Receiver<Vec<JobInfo>>>,
    notices_asked: Option<Instant>,
    /// A job's output on its way to a file, to open.
    output: Option<Receiver<Result<std::path::PathBuf, String>>>,
    /// Each running job's processor time at the listing before, and when that came.
    samples: HashMap<String, (Instant, u64)>,
    /// Jobs of the workspace that ended while the tab was not in front.
    pub(crate) unseen: usize,
    /// What the actions on their own threads have to say, for the status line.
    told: Option<(Sender<String>, Receiver<String>)>,
    /// Per-key results of marked end actions.
    ended: Option<(Sender<EndManyResult>, Receiver<EndManyResult>)>,
}

/// On the host, through its server: ends `end` (exact names), then its clock (this machine's
/// when it does not say) and its kept terminals.
fn host_sessions(link: &robotou_remote::HostLink, end: &[String]) -> std::io::Result<HostListing> {
    let list = |c: &robotou_server::Client| {
        for name in end {
            // Gone already is as good as ended.
            let _ = c.kill(name);
        }
        let now = match c.info()?.now {
            0 => now_here(),
            now => now,
        };
        let list = c.workspaces()?;
        let mut imports = HashMap::new();
        let sessions = list
            .workspaces
            .into_iter()
            .flat_map(|w| w.sessions)
            .chain(list.unassigned)
            .map(|row| {
                let s = row.session;
                if import::created_id(&s.name).is_some() {
                    if let Some(id) = row.instance {
                        imports.insert(s.name.clone(), (id, s.display_name.clone()));
                    }
                }
                kept::listed_session(s)
            })
            .collect();
        Ok(HostListing {
            now,
            client: c.clone(),
            sessions,
            imports,
        })
    };
    if end.is_empty() {
        link.with(list)
    } else {
        link.with_once(list)
    }
}

fn now_here() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl App {
    // Older saved layouts may still contain an inline Sessions pane.
    fn sessions_id(&self) -> Option<robotou_core::PaneId> {
        if self.modal == Some(Launcher::Sessions) {
            self.modal_pane()
        } else {
            self.find_center_pane(&PaneKind::Sessions)
        }
    }

    /// `sessions.<action>`.
    pub(crate) fn sessions_command(&mut self, id: &str, args: &[String]) -> anyhow::Result<()> {
        let target = || -> anyhow::Result<(SessionPlace, String)> {
            let place = match args.first().map(String::as_str) {
                Some("local") => SessionPlace::Local,
                Some("host") => SessionPlace::Host,
                _ => bail!(t!("usage: {id} local|host <session>", id)),
            };
            let name = args.get(1).context(t!("which session?"))?;
            Ok((place, name.clone()))
        };
        match id {
            "sessions.host" | "sessions.host_new" => {
                self.add_from_host(id == "sessions.host_new")?
            }
            "sessions.open" => self.toggle_modal(Launcher::Sessions),
            "sessions.device_show" | "sessions.device_close" => {
                let name = args.first().context(t!("which session?"))?;
                let terminal = self
                    .terminal_pane_mut()
                    .context(t!("Terminal unavailable"))?;
                if id == "sessions.device_close" {
                    if terminal
                        .device_sessions()
                        .iter()
                        .any(|(tab, _)| tab == name)
                    {
                        terminal.close_named(name);
                    }
                } else {
                    terminal
                        .show_device(name, false)
                        .map_err(anyhow::Error::msg)?;
                    self.focus_terminal_panel();
                }
                self.list_again_soon();
            }
            "sessions.refresh" => self.refresh_sessions(),
            "sessions.server_restart" => self.ask_server_restart(),
            "sessions.label_prompt" => self.edit_session_label()?,
            "sessions.share" => {
                let (place, name) = target()?;
                self.ask_then(
                    import::share_question(&name),
                    crate::confirm::Then::ShareSession(self.workspace_generation, place, name),
                );
            }
            "sessions.show" => {
                let (place, name) = target()?;
                self.show_session(place, &name)?;
            }
            "sessions.end" => {
                let (place, name) = target()?;
                self.end_session(place, &name);
            }
            "sessions.end_many" => self.end_many(args)?,
            "sessions.others" => {
                self.sessions.others = !self.sessions.others;
                self.refresh_sessions();
            }
            "sessions.interrupt" => {
                let (place, name) = target()?;
                self.interrupt_session(place, &name)?;
            }
            "sessions.detach" => {
                let (place, name) = target()?;
                self.detach_session(place, &name)?;
            }
            "sessions.restart" => {
                let id = args.first().context(t!("which program?"))?;
                self.restart_attached(id)?;
            }
            "sessions.job_rename" => {
                let job = args.first().context(t!("which job?"))?.clone();
                let name = args[1..].join(" ");
                if name.trim().is_empty() {
                    bail!(t!("usage: sessions rename <job> <name>"));
                }
                let (link, _) = self
                    .jobs_link()
                    .context(t!("no connection to the robotou server"))?;
                let tell = self.teller();
                std::thread::spawn(move || {
                    if let Err(e) = link.with_once(|c| c.job_rename(&job, &name)) {
                        let _ = tell.send(t!("cannot rename job {job}: {e}", job, e));
                    }
                });
                self.list_again_soon();
            }
            "sessions.job_show"
            | "sessions.job_interrupt"
            | "sessions.job_end"
            | "sessions.job_again"
            | "sessions.job_forget" => {
                let job = args.first().context(t!("which job?"))?.clone();
                self.job_action(id, &job)?;
            }
            other => bail!(t!("unknown command: {other}", other)),
        }
        Ok(())
    }

    /// The terminal sub-tabs that show the host's sessions: name → sub-tab.
    fn host_sessions_shown(&self) -> HashMap<String, String> {
        let Some(ws) = self.remote.workspace.as_ref() else {
            return HashMap::new();
        };
        let mut shown: HashMap<_, _> = ws
            .terminals
            .iter()
            .filter(|tab| {
                self.panes
                    .get(&self.docks.terminal)
                    .is_some_and(|pane| pane.host_terminal_shown(tab))
            })
            .filter_map(|tab| {
                let extra = crate::remote::terminal_extra(&ws.key, tab)?;
                let extra = (!extra.is_empty()).then_some(extra.as_str());
                let name = crate::remote::host_session_name(&ws.key, &ws.root, extra);
                Some((name, tab.clone()))
            })
            .collect();
        if let Some(pane) = self.panes.get(&self.docks.terminal).and_then(|p| {
            (p.as_ref() as &dyn std::any::Any).downcast_ref::<robotou_term::TerminalPane>()
        }) {
            shown.extend(pane.shown_host_imports());
        }
        shown
    }

    /// The kept shells shown here: name → sub-tab.
    fn local_sessions_shown(&self) -> HashMap<String, String> {
        self.panes
            .get(&self.docks.terminal)
            .map(|pane| {
                pane.kept_sessions()
                    .into_iter()
                    .map(|(tab, name)| (name, tab))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Asks for the sessions again (off the UI thread); when a listing is on its way already,
    /// once more after it.
    pub(crate) fn refresh_sessions(&mut self) {
        if self.sessions.pending.is_some() {
            self.sessions.again = true;
            return;
        }
        self.sessions.asked = Some(Instant::now());
        let end = std::mem::take(&mut self.sessions.end_on_host);
        self.sessions.pending = Some(self.list_sessions(end));
    }

    pub(crate) fn sync_session_browser(&mut self) {
        if self.modal == Some(Launcher::Sessions) {
            if let Some(pane) = self
                .modal_pane()
                .and_then(|id| self.panes.get_mut(&id))
                .and_then(|p| {
                    (p.as_mut() as &mut dyn std::any::Any)
                        .downcast_mut::<crate::panes::sessions::SessionsPane>()
                })
            {
                pane.set_workspaces(self.desk.id, &self.desk.tabs, !self.desk.secondary);
            }
        }
    }

    /// Only the selected slot is queried. Keep its reply separate from the live pane and
    /// never take pending mutations or label watches out of the parked workspace.
    pub(crate) fn poll_session_browser(&mut self, parked: &[App]) -> bool {
        if self.modal != Some(Launcher::Sessions) {
            self.sessions.preview = None;
            return false;
        }
        let Some(pane) = self
            .modal_pane()
            .and_then(|id| self.panes.get_mut(&id))
            .and_then(|p| {
                (p.as_mut() as &mut dyn std::any::Any)
                    .downcast_mut::<crate::panes::sessions::SessionsPane>()
            })
        else {
            return false;
        };
        let Some(id) = pane.preview_id() else {
            self.sessions.preview = None;
            return false;
        };
        let Some(slot) = parked.iter().find(|s| s.desk.id == id) else {
            return false;
        };
        if self
            .sessions
            .preview
            .as_ref()
            .is_none_or(|(target, _)| *target != id)
            && pane.needs_preview()
        {
            self.sessions.preview = Some((id, slot.list_sessions(Vec::new())));
        }
        let Some((target, rx)) = &self.sessions.preview else {
            return false;
        };
        if *target != id {
            return false;
        }
        match rx.try_recv() {
            Ok(list) if list.generation == slot.workspace_generation => {
                pane.show_preview(slot.sessions_view(list))
            }
            Err(TryRecvError::Empty) => return false,
            _ => {}
        }
        self.sessions.preview = None;
        true
    }

    fn list_sessions(&self, end: Vec<String>) -> Receiver<Listing> {
        let prefix = self
            .panes
            .get(&self.docks.terminal)
            .and_then(|pane| pane.kept_prefix());
        // The host's terminals, in a remote workspace: `None` inside when it has no link.
        let host = self
            .remote
            .workspace
            .as_ref()
            .map(|ws| ws.file_ops.host_link());
        let jobs_of = self.jobs_link();
        let others = self.sessions.others;
        let generation = self.workspace_generation;
        let previous = self
            .sessions
            .labels
            .local_client()
            .or_else(|| self.sessions.server.as_ref()?.local_client());
        let remote = host.is_some();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let local_client = previous.filter(|c| !c.is_closed()).or_else(kept::client);
            let local = if !kept::available() {
                Err(t!("no robotou server here: terminals end with robotou"))
            } else if let Some(client) = &local_client {
                let prefix = prefix.unwrap_or_default();
                kept::list_on(client)
                    .map(|mut rows| {
                        rows.retain(|s| !prefix.is_empty() && s.name.starts_with(&prefix));
                        rows
                    })
                    .map_err(|e| e.to_string())
            } else {
                Ok(Vec::new())
            };
            let host = host.map(|link| {
                let link = link.ok_or_else(|| t!("no connection to the host's robotou server"))?;
                host_sessions(&link, &end).map_err(|e| e.to_string())
            });
            let server = if remote {
                host.as_ref()
                    .and_then(|h| h.as_ref().ok())
                    .map(|h| lifecycle::Snapshot::read(&h.client, generation, true, &h.sessions))
            } else {
                local_client
                    .as_ref()
                    .map(|c| lifecycle::Snapshot::read(c, generation, false, &[]))
            };
            let jobs = jobs_of.map(|(link, root)| {
                let workspace = (!others).then_some(root.as_str());
                link.with(|c| c.jobs(workspace)).map_err(|e| e.to_string())
            });
            let _ = tx.send(Listing {
                server,
                generation,
                local_client,
                local,
                now: now_here(),
                host,
                jobs,
            });
        });
        rx
    }

    /// Takes a listing that arrived and shows it; lists again every few seconds while the tab
    /// is open. True when the manager changed.
    pub(crate) fn poll_sessions(&mut self) -> bool {
        let told = self.poll_session_label()
            | self.poll_job_output()
            | self.poll_job_notices()
            | self.poll_told()
            | self.poll_ended();
        let id = self.sessions_id();
        if id.is_none() {
            self.sessions.labels = Default::default();
            self.sessions.server = None;
            self.sessions.imports.clear();
            // A refresh explicitly requested after opening job output still updates
            // job state. Do not keep polling the closed manager.
            if self.sessions.pending.is_none() {
                return told;
            }
        }
        if self.sessions.labels.changed() {
            self.refresh_sessions();
        }
        let mut listing = match self.sessions.pending.as_ref().map(Receiver::try_recv) {
            Some(Ok(listing)) => listing,
            Some(Err(TryRecvError::Empty)) => return told,
            Some(Err(TryRecvError::Disconnected)) => {
                self.sessions.pending = None;
                return told;
            }
            None => {
                let due = self.sessions.asked.is_none_or(|at| at.elapsed() >= EVERY);
                if due {
                    self.refresh_sessions();
                }
                return told;
            }
        };
        self.sessions.pending = None;
        if listing.generation != self.workspace_generation {
            self.refresh_sessions();
            return told;
        }
        if let Some(Ok(jobs)) = &listing.jobs {
            self.note_job_ends(jobs);
            self.sessions.jobs = jobs.clone();
        }
        let Some(id) = id else {
            if std::mem::take(&mut self.sessions.again) {
                self.refresh_sessions()
            }
            return true;
        };
        if self.sessions_in_front() {
            self.sessions.unseen = 0;
        }
        let local = listing.local_client.clone();
        let host = listing
            .host
            .as_ref()
            .and_then(|h| h.as_ref().ok())
            .map(|h| h.client.clone());
        self.sessions.imports = listing
            .host
            .as_mut()
            .and_then(|v| v.as_mut().ok())
            .map(|host| std::mem::take(&mut host.imports))
            .unwrap_or_default();
        self.sessions.server = listing.server.take();
        let mut view = self.sessions_view(listing);
        view.server = self.sessions.server.as_ref().map(|s| s.description(self));
        self.sessions.labels.update(&view, local, host);
        self.fill_usage(&mut view);
        self.deliver(id, &PaneEvent::Sessions(Arc::new(view)));
        if std::mem::take(&mut self.sessions.again) {
            self.refresh_sessions();
        }
        true
    }

    /// What the tab shows of a listing: the workspace's sessions, each with the sub-tab that
    /// shows it here.
    fn sessions_view(&self, listing: Listing) -> SessionsView {
        let host_now = match &listing.host {
            Some(Ok(host)) => host.now,
            _ => listing.now,
        };
        let local_shown = self.local_sessions_shown();
        let host_shown = self.host_sessions_shown();
        let mut view = SessionsView {
            local_heading: t!(
                "This machine · {folder}",
                folder = crate::workspaces::tilde(&self.local_root())
            ),
            ..SessionsView::default()
        };
        match listing.local {
            Ok(list) => view.rows.extend(list.into_iter().map(|session| SessionRow {
                place: SessionPlace::Local,
                shown_here: local_shown.get(&session.name).cloned(),
                idle: listing.now.saturating_sub(session.activity),
                old: false,
                session,
            })),
            Err(why) => view.local_note = Some(why),
        }
        if let Some(ws) = self.remote.workspace.as_ref() {
            view.host_heading = Some(t!(
                "On the host · {key}:{root}",
                key = ws.key,
                root = ws.root
            ));
            match listing.host {
                Some(Ok(host)) => {
                    for session in host.sessions {
                        let own =
                            crate::remote::host_session_extra(&ws.key, &ws.root, &session.name)
                                .is_some();
                        let old = crate::remote::old_host_session_name(&ws.key, &session.name);
                        if !own && !old {
                            continue;
                        }
                        let shown_here = host_shown.get(&session.name).cloned().or_else(|| {
                            let tab = format!("{} (host)", session.name);
                            self.terminal_has(&tab).then_some(tab)
                        });
                        view.rows.push(SessionRow {
                            place: SessionPlace::Host,
                            shown_here,
                            idle: host.now.saturating_sub(session.activity),
                            old,
                            session,
                        });
                    }
                }
                Some(Err(why)) => view.host_note = Some(why),
                None => view.host_note = Some("listing…".into()),
            }
        }
        view.others = self.sessions.others;
        match listing.jobs {
            Some(Ok(jobs)) => {
                let root = self.jobs_root();
                view.jobs = Some(
                    jobs.iter()
                        .map(|job| job_row(job, host_now, root.as_deref()))
                        .collect(),
                );
            }
            Some(Err(why)) => {
                view.jobs = Some(Vec::new());
                view.jobs_note = Some(why);
            }
            None => {}
        }
        view.attached = self.attached_rows();
        view.unseen = self.sessions.unseen;
        view
    }

    /// Whether the user is looking at the current workspace’s session list.
    fn sessions_in_front(&self) -> bool {
        self.sessions_id().is_some_and(|id| {
            id == self.focused_id()
                && self
                    .panes
                    .get(&id)
                    .and_then(|p| {
                        (p.as_ref() as &dyn std::any::Any)
                            .downcast_ref::<crate::panes::sessions::SessionsPane>()
                    })
                    .is_some_and(|pane| pane.preview_id().is_none())
        })
    }

    /// Puts each running job's memory and processor share (from its processor time now and at
    /// the listing before) into the view's rows.
    fn fill_usage(&mut self, view: &mut SessionsView) {
        let now = Instant::now();
        let mut samples = HashMap::new();
        let usage: HashMap<&str, robotou_server::process::Usage> = self
            .sessions
            .jobs
            .iter()
            .filter_map(|job| Some((job.id.as_str(), job.usage?)))
            .collect();
        for row in view.jobs.iter_mut().flatten() {
            let Some(usage) = usage.get(row.id.as_str()) else {
                continue;
            };
            row.memory = Some(usage.memory);
            if let Some((at, cpu_ms)) = self.sessions.samples.get(&row.id) {
                let wall = now.duration_since(*at).as_millis() as u64;
                let used = usage.cpu_ms.saturating_sub(*cpu_ms);
                if let Some(share) = (used * 100).checked_div(wall) {
                    row.cpu = Some(u32::try_from(share).unwrap_or(u32::MAX));
                }
            }
            samples.insert(row.id.clone(), (now, usage.cpu_ms));
        }
        self.sessions.samples = samples;
    }

    /// Where an action on a thread of its own says how it went.
    fn teller(&mut self) -> Sender<String> {
        self.sessions.told.get_or_insert_with(channel).0.clone()
    }

    /// Shows what the actions said. True when one did.
    fn poll_told(&mut self) -> bool {
        let said: Vec<String> = match &self.sessions.told {
            Some((_, rx)) => rx.try_iter().collect(),
            None => return false,
        };
        let any = !said.is_empty();
        for text in said {
            self.notify(text);
        }
        any
    }

    fn end_teller(&mut self) -> Sender<EndManyResult> {
        self.sessions.ended.get_or_insert_with(channel).0.clone()
    }

    fn poll_ended(&mut self) -> bool {
        let results: Vec<EndManyResult> = match &self.sessions.ended {
            Some((_, rx)) => rx.try_iter().collect(),
            None => return false,
        };
        let any = !results.is_empty();
        for result in results {
            if let Some(id) = self.sessions_id() {
                self.deliver(id, &PaneEvent::SessionsEnded(result.succeeded));
            }
            self.notify(result.text);
        }
        any
    }

    /// The next listing soon, to show a change made.
    fn list_again_soon(&mut self) {
        self.sessions.asked = Some(Instant::now() - EVERY + Duration::from_millis(300));
    }

    /// `sessions.interrupt`: Ctrl+C typed into a terminal session, here or on the host.
    fn interrupt_session(&mut self, place: SessionPlace, name: &str) -> anyhow::Result<()> {
        let name = name.to_string();
        match place {
            SessionPlace::Local => {
                let interrupted = name.clone();
                std::thread::spawn(move || kept::interrupt(&interrupted));
                self.notify(t!("interrupted {name}", name));
            }
            SessionPlace::Host => {
                let (link, _) = self
                    .host_jobs_link()
                    .context(t!("no connection to the host's robotou server"))?;
                let tell = self.teller();
                std::thread::spawn(move || {
                    let _ = tell.send(match link.with_once(|c| c.interrupt(&name)) {
                        Ok(()) => t!("interrupted {name}", name),
                        Err(e) => t!("cannot interrupt {name}: {e}", name, e),
                    });
                });
            }
        }
        Ok(())
    }

    /// `sessions.detach`: the session is shown here only (or, not shown here, nowhere); a
    /// robotou showing it is told and does not show it again on its own. With the host's
    /// server a session shown here stays shown; elsewhere one shown here is refused, as it
    /// would go too.
    fn detach_session(&mut self, place: SessionPlace, name: &str) -> anyhow::Result<()> {
        let name = name.to_string();
        let shown_here = match place {
            SessionPlace::Local => self.local_sessions_shown().contains_key(&name),
            SessionPlace::Host => self.host_sessions_shown().contains_key(&name),
        };
        let refuse = || {
            anyhow::anyhow!(t!(
                "{name} is shown here, and would be detached here too: close its sub-tab instead",
                name = name.clone()
            ))
        };
        match place {
            SessionPlace::Local => {
                if shown_here {
                    return Err(refuse());
                }
                let detached = name.clone();
                std::thread::spawn(move || kept::detach(&detached));
                self.notify(t!(
                    "detached the other terminals showing {name}",
                    name = name.clone()
                ));
            }
            SessionPlace::Host => {
                let (link, _) = self
                    .host_jobs_link()
                    .context(t!("no connection to the host's robotou server"))?;
                let detached = name.clone();
                let tell = self.teller();
                std::thread::spawn(move || {
                    let _ = tell.send(match link.with_once(|c| c.detach_others(&detached)) {
                        Ok(0) => t!("no other terminal showed {name}", name = detached),
                        Ok(n) => {
                            t!("{name}: other terminals detached ({n})", n, name = detached)
                        }
                        Err(e) => t!("cannot detach {name}: {e}", name = detached, e),
                    });
                });
            }
        }
        self.list_again_soon();
        Ok(())
    }

    /// `sessions.restart <id>`: starts an attached program again (a language server).
    fn restart_attached(&mut self, id: &str) -> anyhow::Result<()> {
        if let Some(name) = id.strip_prefix("device\t") {
            self.terminal_pane_mut()
                .context(t!("Terminal unavailable"))?
                .show_device(name, true)
                .map_err(anyhow::Error::msg)?;
            self.focus_terminal_panel();
            self.list_again_soon();
            return Ok(());
        }
        let Some(("lsp", rest)) = id.split_once('\t') else {
            bail!(t!("only a language server can be restarted from here"));
        };
        let (language, root) = rest
            .split_once('\t')
            .context(t!("only a language server can be restarted from here"))?;
        self.lsp.restart(language, std::path::Path::new(root));
        self.notify(t!("restarting the {language} server", language));
        self.list_again_soon();
        Ok(())
    }

    /// The host's server link and the workspace's root (its jobs' workspace), when its files go
    /// through the server.
    fn host_jobs_link(&self) -> Option<(Arc<robotou_remote::HostLink>, String)> {
        let ws = self.remote.workspace.as_ref()?;
        Some((ws.file_ops.host_link()?, ws.root.clone()))
    }

    /// The server that keeps the workspace's jobs, on the host or this machine, and the workspace's
    /// root there.
    fn jobs_link(&self) -> Option<(Arc<robotou_remote::HostLink>, String)> {
        self.command_place().map(|place| (place.link, place.root))
    }

    /// The root that the workspace's jobs carry.
    fn jobs_root(&self) -> Option<String> {
        match self.remote.workspace.as_ref() {
            Some(ws) => Some(ws.root.clone()),
            None => self.jobs_link().map(|(_, root)| root),
        }
    }

    /// What the workspace's server runs for this robotou while connected: language servers, the
    /// debugger, forwards.
    pub(crate) fn attached_rows(&self) -> Vec<AttachedRow> {
        let mut rows: Vec<AttachedRow> = self
            .lsp
            .status()
            .into_iter()
            .map(|server| AttachedRow {
                kind: t!("language server"),
                what: format!("{} · {}", server.language, server.root.display()),
                restart: Some(format!(
                    "lsp\t{}\t{}",
                    server.language,
                    server.root.display()
                )),
                state: match server.state {
                    robotou_lsp::ServerState::Starting => t!("starting"),
                    robotou_lsp::ServerState::Running => t!("running"),
                    robotou_lsp::ServerState::Failed(why) => t!("failed: {why}", why),
                    robotou_lsp::ServerState::Stopped => t!("stopped"),
                },
            })
            .collect();
        if let Some(session) = &self.debug.session {
            rows.push(AttachedRow {
                kind: t!("debugger"),
                what: self.debug.adapter.join(" "),
                state: if session.ended() {
                    t!("ended")
                } else if session.waiting() {
                    t!("connection lost; waiting")
                } else {
                    t!("running")
                },
                restart: None,
            });
        }
        if let Some(terminal) = self.panes.get(&self.docks.terminal).and_then(|pane| {
            (pane.as_ref() as &dyn std::any::Any).downcast_ref::<robotou_term::TerminalPane>()
        }) {
            rows.extend(
                terminal
                    .device_sessions()
                    .into_iter()
                    .map(|(name, open)| AttachedRow {
                        kind: t!("Device terminal"),
                        state: if open {
                            t!("running")
                        } else {
                            t!("Disconnected")
                        },
                        restart: Some(format!("device\t{name}")),
                        what: name,
                    }),
            );
        }
        rows.extend(self.remote.forwards.iter().map(|f| AttachedRow {
            kind: t!("port forward"),
            what: f.rule.label(),
            state: f.state().label(),
            restart: None,
        }));
        rows
    }

    /// Tells the workspace's jobs that were seen running and have ended now, unless the manager is
    /// in front (its rows say so).
    fn note_job_ends(&mut self, jobs: &[JobInfo]) {
        let Some(root) = self.jobs_root() else {
            return;
        };
        let mine = jobs.iter().filter(|j| j.workspace == root);
        let mut ended = Vec::new();
        let mut running = std::collections::HashSet::new();
        for job in mine {
            if matches!(job.state, JobState::Starting | JobState::Running) {
                running.insert(job.id.clone());
            } else if self.sessions.running.contains(&job.id) {
                ended.push(job);
            }
        }
        self.sessions.running = running;
        if ended.is_empty() {
            return;
        }
        if self.sessions_in_front() {
            return;
        }
        self.sessions.unseen += ended.len();
        let failed = ended.iter().filter(|j| j.code != Some(0)).count();
        let text = match (ended.as_slice(), failed) {
            ([job], _) => t!(
                "job ended: {name} ({state})",
                name = job.name,
                state = job_state(job)
            ),
            (_, 0) => t!("{n} jobs ended", n = ended.len()),
            (_, failed) => t!("{n} jobs ended ({failed} failed)", n = ended.len(), failed),
        };
        self.notify(text);
    }

    /// Looks at the workspace's jobs every [`NOTICE_EVERY`] while some run and the manager is not
    /// open (it lists them itself), to tell their ends. True when a look came back.
    fn poll_job_notices(&mut self) -> bool {
        if let Some(rx) = &self.sessions.notices {
            match rx.try_recv() {
                Ok(jobs) => {
                    self.sessions.notices = None;
                    self.note_job_ends(&jobs);
                    return true;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => self.sessions.notices = None,
            }
            return false;
        }
        if self.sessions.running.is_empty()
            || self.sessions_id().is_some()
            || self.sessions.notices_asked.is_some_and(|at| {
                // Keep the existing refresh cadence just after leaving the manager.
                let recent = self
                    .sessions
                    .asked
                    .is_some_and(|t| t.elapsed() < NOTICE_EVERY);
                at.elapsed() < if recent { EVERY } else { NOTICE_EVERY }
            })
        {
            return false;
        }
        let Some((link, root)) = self.jobs_link() else {
            return false;
        };
        self.sessions.notices_asked = Some(Instant::now());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            if let Ok(jobs) = link.with(|c| c.jobs(Some(&root))) {
                let _ = tx.send(jobs);
            }
        });
        self.sessions.notices = Some(rx);
        false
    }

    /// Opens a job's output that has arrived in a file. True when it (or why not) arrived.
    fn poll_job_output(&mut self) -> bool {
        let Some(rx) = &self.sessions.output else {
            return false;
        };
        match rx.try_recv() {
            Ok(Ok(path)) => {
                self.sessions.output = None;
                self.open_file(path);
                true
            }
            Ok(Err(why)) => {
                self.sessions.output = None;
                self.notify(why);
                true
            }
            Err(TryRecvError::Empty) => false,
            Err(TryRecvError::Disconnected) => {
                self.sessions.output = None;
                false
            }
        }
    }

    /// `sessions.job_*`: on the host, off the UI thread; the list is asked for again after.
    fn job_action(&mut self, id: &str, job: &str) -> anyhow::Result<()> {
        use robotou_server::proto::Signal;
        let (link, _) = self
            .jobs_link()
            .context(t!("no connection to the robotou server"))?;
        let job = job.to_string();
        match id {
            "sessions.job_show" => {
                let dir = self
                    .remote
                    .cache_base()
                    .context(t!("no data directory for the remote cache"))?
                    .join("jobs");
                self.notify(t!("reading the output of job {job}…", job = job.clone()));
                let (tx, rx) = channel();
                std::thread::spawn(move || {
                    let _ = tx.send(job_output_file(&link, &job, &dir));
                });
                self.sessions.output = Some(rx);
                return Ok(());
            }
            "sessions.job_interrupt" => {
                let tell = self.teller();
                std::thread::spawn(move || {
                    if let Err(e) = link.with_once(|c| c.job_signal(&job, Signal::Interrupt)) {
                        let _ = tell.send(t!("cannot interrupt job {job}: {e}", job, e));
                    }
                });
            }
            "sessions.job_end" => {
                // Asked to end, then made to after 5 s.
                let tell = self.teller();
                std::thread::spawn(move || {
                    if let Err(e) = link.with_once(|c| c.job_signal(&job, Signal::Terminate)) {
                        let _ = tell.send(t!("cannot end job {job}: {e}", job, e));
                        return;
                    }
                    std::thread::sleep(Duration::from_secs(5));
                    let _ = link.with_once(|c| c.job_signal(&job, Signal::Kill));
                });
            }
            "sessions.job_again" => {
                let info = self
                    .sessions
                    .jobs
                    .iter()
                    .find(|j| j.id == job)
                    .cloned()
                    .context(t!("no job {job}", job))?;
                let tell = self.teller();
                std::thread::spawn(move || {
                    let started = link.with_once(|c| {
                        c.job_start(
                            &info.argv,
                            &info.cwd,
                            &info.env,
                            &info.name,
                            &info.workspace,
                        )
                    });
                    let _ = tell.send(match started {
                        Ok(id) => t!("started {name} again as job {id}", name = info.name, id),
                        Err(e) if e.kind() == std::io::ErrorKind::ConnectionAborted => t!(
                            "the connection ended; it is not known whether {name} started again: {e}",
                            name = info.name,
                            e
                        ),
                        Err(e) => t!("cannot start {name} again: {e}", name = info.name, e),
                    });
                });
            }
            "sessions.job_forget" => {
                // Every finished job of this workspace (only: others' are forgotten one at a
                // time, from their rows).
                let root = self.jobs_root();
                let finished: Vec<String> = if job == "--finished" {
                    self.sessions
                        .jobs
                        .iter()
                        .filter(|j| Some(&j.workspace) == root.as_ref())
                        .filter(|j| matches!(j.state, JobState::Ended | JobState::Lost))
                        .map(|j| j.id.clone())
                        .collect()
                } else {
                    vec![job]
                };
                let tell = self.teller();
                std::thread::spawn(move || {
                    for job in finished {
                        if let Err(e) = link.with_once(|c| c.job_forget(&job)) {
                            let _ = tell.send(t!("cannot forget job {job}: {e}", job, e));
                        }
                    }
                });
            }
            _ => {}
        }
        // The change shows in the next listing; ask for one soon.
        self.list_again_soon();
        Ok(())
    }

    /// Shows the terminal panel and focuses it.
    fn focus_terminal_panel(&mut self) {
        if self.modal == Some(Launcher::Sessions) {
            self.close_modal();
        }
        if self.focus != Focus::Dock(DockKind::Terminal) || !self.ws.active_tab().docks.terminal {
            self.toggle_dock(DockKind::Terminal);
        }
    }

    /// `sessions.show`: the session in the terminal panel; its sub-tab when one shows it.
    fn show_session(&mut self, place: SessionPlace, name: &str) -> anyhow::Result<()> {
        match place {
            SessionPlace::Local => {
                self.run_on_terminal("term.attach_kept", &[name.to_string()]);
            }
            SessionPlace::Host => {
                let ws = self
                    .remote
                    .workspace
                    .as_ref()
                    .context(t!("no remote workspace is open"))?;
                let (key, root) = (ws.key.clone(), ws.root.clone());
                if let Some(tab) = self.host_sessions_shown().remove(name) {
                    self.run_on_terminal("term.show_named", &[tab]);
                } else if import::created_id(name).is_some() {
                    let (instance, display) = self
                        .sessions
                        .imports
                        .get(name)
                        .cloned()
                        .context(t!("Refresh the host session list and try again."))?;
                    self.sync_terminal_size();
                    let pane = self
                        .terminal_pane_mut()
                        .context(t!("Terminal unavailable"))?;
                    import::resume(pane, name, &instance, &display).map_err(anyhow::Error::msg)?;
                } else if let Some(extra) = crate::remote::host_session_extra(&key, &root, name) {
                    let extra = (!extra.is_empty()).then_some(extra);
                    self.open_remote_terminal_named(extra, true)
                        .map_err(anyhow::Error::msg)?;
                } else {
                    // Under an old name: shown as it is through the server, not started again
                    // if it ends.
                    let dir = if ws.windows {
                        robotou_remote::windows::native_path(&root)
                    } else {
                        root.clone()
                    };
                    let args = [
                        format!("{name} (host)"),
                        robotou_term::session::HOST_PROGRAM.to_string(),
                        name.to_string(),
                        dir,
                    ];
                    self.run_on_terminal("term.open_command", &args);
                }
            }
        }
        self.focus_terminal_panel();
        self.refresh_sessions();
        Ok(())
    }

    /// Ends the marked sessions and jobs after the tab's one question. Terminal tabs are all
    /// told first; only then are hidden sessions killed and jobs terminated.
    fn end_many(&mut self, args: &[String]) -> anyhow::Result<()> {
        let mut sessions = Vec::new();
        let mut jobs = Vec::new();
        for arg in args {
            let mut parts = arg.split('\t');
            match parts.next() {
                Some("s") => {
                    let place = match parts.next() {
                        Some("local") => SessionPlace::Local,
                        Some("host") => SessionPlace::Host,
                        _ => bail!(t!("bad marked session")),
                    };
                    let name = parts.next().context(t!("bad marked session"))?.to_string();
                    sessions.push((place, name));
                }
                Some("j") => jobs.push(parts.next().context(t!("bad marked job"))?.to_string()),
                _ => bail!(t!("bad marked session or job")),
            }
        }
        if sessions.is_empty() && jobs.is_empty() {
            return Ok(());
        }

        let local_shown = self.local_sessions_shown();
        let host_shown = self.host_sessions_shown();
        let mut local_hidden = Vec::new();
        let mut host_hidden = Vec::new();
        let mut done = 0usize;
        let mut succeeded = Vec::new();
        for (place, name) in &sessions {
            match place {
                SessionPlace::Local => match local_shown.get(name) {
                    Some(tab) => {
                        self.run_on_terminal("term.close_named", std::slice::from_ref(tab));
                        done += 1;
                        succeeded.push(format!("s local {name}"));
                    }
                    None => local_hidden.push(name.clone()),
                },
                SessionPlace::Host => {
                    let ended = self
                        .panes
                        .get_mut(&self.docks.terminal)
                        .and_then(|pane| pane.end_host_terminal(name));
                    match ended {
                        Some((tab, worker_owns_kill)) => {
                            if let Some(ws) = self.remote.workspace.as_mut() {
                                ws.terminals.retain(|saved| *saved != tab);
                            }
                            if worker_owns_kill {
                                done += 1;
                                succeeded.push(format!("s host {name}"));
                            } else {
                                host_hidden.push(name.clone());
                            }
                        }
                        None => {
                            let _ = host_shown.get(name);
                            host_hidden.push(name.clone());
                        }
                    }
                }
            }
        }
        for name in local_hidden {
            kept::end(&name);
            done += 1;
            succeeded.push(format!("s local {name}"));
        }

        let host_link = self
            .remote
            .workspace
            .as_ref()
            .and_then(|ws| ws.file_ops.host_link());
        let jobs_link = self.jobs_link().map(|(link, _)| link);
        let running: std::collections::HashSet<String> = self
            .sessions
            .jobs
            .iter()
            .filter(|job| matches!(job.state, JobState::Starting | JobState::Running))
            .map(|job| job.id.clone())
            .collect();
        let not_running = jobs.iter().filter(|job| !running.contains(*job)).count();
        let jobs: Vec<String> = jobs
            .into_iter()
            .filter(|job| running.contains(job))
            .collect();
        let tell = self.end_teller();
        std::thread::spawn(move || {
            use robotou_server::proto::Signal;
            let mut failed = not_running;
            let mut first = (not_running > 0).then(|| t!("a marked job has already ended"));
            for name in host_hidden {
                let result = host_link
                    .as_ref()
                    .context(t!("no connection to the host's robotou server"))
                    .and_then(|link| link.with_once(|c| c.kill(&name)).map_err(Into::into));
                match result {
                    Ok(()) => {
                        done += 1;
                        succeeded.push(format!("s host {name}"));
                    }
                    Err(e) => {
                        failed += 1;
                        first.get_or_insert_with(|| e.to_string());
                    }
                }
            }
            let mut terminated = Vec::new();
            for job in jobs {
                let result = jobs_link
                    .as_ref()
                    .context(t!("no connection to the robotou server"))
                    .and_then(|link| {
                        link.with_once(|c| c.job_signal(&job, Signal::Terminate))
                            .map_err(Into::into)
                    });
                match result {
                    Ok(()) => {
                        done += 1;
                        succeeded.push(format!("j {job}"));
                        terminated.push(job);
                    }
                    Err(e) => {
                        failed += 1;
                        first.get_or_insert_with(|| e.to_string());
                    }
                }
            }
            if !terminated.is_empty() {
                std::thread::sleep(Duration::from_secs(5));
                if let Some(link) = jobs_link {
                    for job in terminated {
                        let _ = link.with_once(|c| c.job_signal(&job, Signal::Kill));
                    }
                }
            }
            let mut text = t!("{done} done, {failed} not done", done, failed);
            if let Some(reason) = first {
                text.push_str(": ");
                text.push_str(&reason);
            }
            let _ = tell.send(EndManyResult { text, succeeded });
        });
        self.list_again_soon();
        Ok(())
    }

    /// `sessions.end` (after the tab asked): closes the sub-tab that shows the session here, so
    /// nothing starts it again, and ends it.
    fn end_session(&mut self, place: SessionPlace, name: &str) {
        match place {
            SessionPlace::Local => match self.local_sessions_shown().remove(name) {
                // Closing a kept shell's sub-tab ends it.
                Some(tab) => self.run_on_terminal("term.close_named", &[tab]),
                None => kept::end(name),
            },
            SessionPlace::Host => {
                let ended_here = self
                    .panes
                    .get_mut(&self.docks.terminal)
                    .and_then(|pane| pane.end_host_terminal(name));
                let worker_owns_kill = match ended_here {
                    Some((tab, worker_owns_kill)) => {
                        if let Some(ws) = self.remote.workspace.as_mut() {
                            ws.terminals.retain(|saved| *saved != tab);
                        }
                        worker_owns_kill
                    }
                    None => false,
                };
                if !worker_owns_kill {
                    self.sessions.end_on_host.push(name.to_string());
                }
                self.notify(t!("ending {name} on the host", name));
                self.refresh_sessions();
                return;
            }
        }
        self.notify(t!("ended {name}", name));
        self.refresh_sessions();
    }
}

/// How a job stands, for people: `running`, `exited 0`, `failed 2`, or what ended it.
fn job_state(job: &JobInfo) -> String {
    match (job.state, job.code, &job.error) {
        (JobState::Starting | JobState::Running, _, _) => t!("running"),
        (_, Some(0), _) => t!("exited 0"),
        (_, Some(code), _) => t!("failed {code}", code),
        (_, None, Some(why)) => why.clone(),
        (_, None, None) => t!("ended"),
    }
}

/// A job as the tab shows it; `now` is the host's clock.
fn job_row(job: &JobInfo, now: u64, root: Option<&str>) -> JobRow {
    let running = matches!(job.state, JobState::Starting | JobState::Running);
    let end = job.ended.unwrap_or(now);
    JobRow {
        id: job.id.clone(),
        name: job.name.clone(),
        command: robotou_remote::quote::sh_command(
            &job.argv.iter().map(String::as_str).collect::<Vec<_>>(),
        ),
        dir: job.cwd.clone(),
        state: job_state(job),
        running,
        failed: !running && job.code != Some(0),
        age: now.saturating_sub(job.started),
        duration: end.saturating_sub(job.started),
        output: job.written,
        cpu: None,
        memory: None,
        other: root.is_some_and(|root| root != job.workspace),
    }
}

/// Job `job`'s output, read whole from the host into `<dir>/<id>.log` (in robotou's own remote
/// cache, private to the user), after a line saying how it stands.
fn job_output_file(
    link: &robotou_remote::HostLink,
    job: &str,
    dir: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    let (bytes, start, info) = link
        .with(|c| {
            let (channel, start) = c.job_attach(job, 0, false)?;
            let mut out = Vec::new();
            loop {
                match channel.recv()? {
                    Some(robotou_server::ChannelEvent::Data(bytes)) => {
                        out.extend_from_slice(&bytes)
                    }
                    Some(robotou_server::ChannelEvent::Closed(how)) => {
                        let info: Option<JobInfo> =
                            how.result.and_then(|v| serde_json::from_value(v).ok());
                        return Ok((out, start, info));
                    }
                    None => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::ConnectionAborted,
                            "the server went",
                        ))
                    }
                }
            }
        })
        .map_err(|e| t!("cannot read job {job}: {e}", job, e))?;
    crate::remote::private_dir(dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{job}.log"));
    let mut text = Vec::new();
    if let Some(info) = &info {
        text.extend_from_slice(
            format!("# {} · {} · {}\n", info.name, job_state(info), info.cwd).as_bytes(),
        );
    }
    if start > 0 {
        text.extend_from_slice(
            t!(
                "… output trimmed: the first {n} bytes are gone …",
                n = start
            )
            .as_bytes(),
        );
        text.push(b'\n');
    }
    text.extend_from_slice(&bytes);
    std::fs::write(&path, text).map_err(|e| e.to_string())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(state: JobState, code: Option<u32>, error: Option<&str>) -> JobInfo {
        JobInfo {
            id: "j1".into(),
            name: "agent: make".into(),
            workspace: "/srv/p".into(),
            argv: vec!["sh".into(), "-c".into(), "make it".into()],
            cwd: "/srv/p".into(),
            env: Default::default(),
            started: 1000,
            state,
            code,
            error: error.map(Into::into),
            ended: code.map(|_| 1030),
            trimmed: 0,
            keeper: None,
            written: 4096,
            usage: None,
        }
    }

    #[test]
    fn a_job_reads_as_how_it_stands() {
        let running = job_row(&info(JobState::Running, None, None), 1100, Some("/srv/p"));
        assert!(running.running && !running.failed && !running.other);
        assert_eq!(
            (running.state.as_str(), running.duration, running.age),
            ("running", 100, 100)
        );
        assert_eq!(running.command, "sh -c 'make it'");
        let failed = job_row(&info(JobState::Ended, Some(2), None), 1100, Some("/other"));
        assert!(failed.failed && failed.other);
        assert_eq!((failed.state.as_str(), failed.duration), ("failed 2", 30));
        let ok = job_row(&info(JobState::Ended, Some(0), None), 1100, None);
        assert!(!ok.failed && ok.state == "exited 0");
        let lost = job_row(
            &info(JobState::Lost, None, Some("ended: host restarted")),
            1100,
            None,
        );
        assert!(lost.failed && lost.state == "ended: host restarted");
    }
}
