//! The Sessions tab's data and actions: the workspace's terminal sessions kept in tmux, here (its
//! kept shells) and on its host (its terminals there, and any left under robotou's old names),
//! its kept jobs on the host (M8-5c: shown, interrupted, ended, run again, forgotten) and what
//! runs for it while connected; listed off the UI thread every few seconds while the tab is
//! open. A job of the workspace that ends while the tab is not in front is told on the status
//! line.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context as _};
use robotou_core::t;
use robotou_core::tmux::{
    parse_list, AttachedRow, JobRow, SessionPlace, SessionRow, SessionsView, TmuxSession,
};
use robotou_core::{PaneEvent, PaneKind};
use robotou_remote::quote::sh_quote;
use robotou_remote::{Capabilities, ConnectionState};
use robotou_server::jobs::{JobInfo, JobState};
use robotou_term::kept;

use crate::app::{App, DockKind, Focus};

/// How often the open tab lists the sessions again.
const EVERY: Duration = Duration::from_secs(3);

/// What one listing found: the kept shells here (or why not), and the host's sessions with
/// the host's clock (`None`: no remote workspace).
struct Listing {
    local: Result<Vec<TmuxSession>, String>,
    now: u64,
    host: Option<Result<(u64, Vec<TmuxSession>), String>>,
    /// The host's kept jobs; `None` when it has no robotou server.
    jobs: Option<Result<Vec<JobInfo>, String>>,
}

/// How often the workspace's jobs are looked at for ends to tell, when the tab is not open.
const NOTICE_EVERY: Duration = Duration::from_secs(10);

/// The listing on its way, and when the last one was asked for.
#[derive(Default)]
pub struct SessionsState {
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
    unseen: usize,
    /// What the actions on their own threads have to say, for the status line.
    told: Option<(Sender<String>, Receiver<String>)>,
}

/// The line run on the host: ends `end` (exact names), then prints the host's clock and its
/// kept terminals, tmux's and the robotou server's (nothing for one that is not there).
fn host_line(end: &[String], caps: &Capabilities) -> String {
    if caps.is_windows() {
        // `cmd` has no Unix clock; PowerShell, on every Windows, has.
        let clock = r#"powershell -NoProfile -NonInteractive -Command "[DateTimeOffset]::UtcNow.ToUnixTimeSeconds()""#;
        return [
            crate::remote::host_end_line(caps, end),
            clock.to_string(),
            crate::remote::host_list_line(caps),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" & ");
    }
    format!(
        "{}date +%s; {}true",
        crate::remote::host_end_line(caps, end),
        crate::remote::host_list_line(caps)
    )
}

/// Reads the host's answer to [`host_line`]: its clock, then its sessions.
fn parse_host(text: &str) -> Result<(u64, Vec<TmuxSession>), String> {
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    let now = first.trim().parse().map_err(|_| {
        t!(
            "unexpected answer from the host: {first}",
            first = first.trim()
        )
    })?;
    Ok((now, parse_list(rest)))
}

fn now_here() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl App {
    /// `sessions`: shows the Sessions tab, opening it when it is not there, and lists now.
    pub(crate) fn open_sessions(&mut self) {
        let id = match self.find_center_pane(&PaneKind::Sessions) {
            Some(id) => id,
            None => self.open_center_pane(PaneKind::Sessions),
        };
        self.focus_pane(id);
        self.refresh_sessions();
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
            "sessions.open" => self.open_sessions(),
            "sessions.refresh" => self.refresh_sessions(),
            "sessions.show" => {
                let (place, name) = target()?;
                self.show_session(place, &name)?;
            }
            "sessions.end" => {
                let (place, name) = target()?;
                self.end_session(place, &name);
            }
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
                    .host_jobs_link()
                    .context(t!("jobs are kept only on a host with robotou's server"))?;
                let tell = self.teller();
                std::thread::spawn(move || {
                    if let Err(e) = link.with(|c| c.job_rename(&job, &name)) {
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

    /// The terminal sub-tabs that show the host's sessions: tmux name → sub-tab.
    fn host_sessions_shown(&self) -> HashMap<String, String> {
        let Some(ws) = self.remote.workspace.as_ref() else {
            return HashMap::new();
        };
        ws.terminals
            .iter()
            .filter(|tab| self.terminal_has(tab))
            .filter_map(|tab| {
                let extra = crate::remote::terminal_extra(&ws.key, tab)?;
                let extra = (!extra.is_empty()).then_some(extra.as_str());
                let name = crate::remote::host_tmux_name(&ws.key, &ws.root, extra);
                Some((name, tab.clone()))
            })
            .collect()
    }

    /// The kept shells shown here: tmux name → sub-tab.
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
        let prefix = self
            .panes
            .get(&self.docks.terminal)
            .and_then(|pane| pane.kept_prefix());
        let host = self
            .remote
            .workspace
            .as_ref()
            .map(|ws| ws.destination.clone());
        let caps = match self.remote.connection.as_ref().map(|c| c.state()) {
            Some(ConnectionState::Connected(caps)) => Some(caps.clone()),
            _ => None,
        };
        let end = std::mem::take(&mut self.sessions.end_on_host);
        let transport = Arc::clone(&self.remote.transport);
        let jobs_of = self.host_jobs_link();
        let others = self.sessions.others;
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let local = if !kept::available() {
                Err(t!("no tmux here: terminals end with robotou"))
            } else {
                let prefix = prefix.unwrap_or_default();
                Ok(kept::list()
                    .into_iter()
                    .filter(|s| !prefix.is_empty() && s.name.starts_with(&prefix))
                    .collect())
            };
            let host = host.map(|destination| {
                let Some(caps) = caps else {
                    return Err(t!("not connected to the host"));
                };
                let cancel = AtomicBool::new(false);
                let out = transport
                    .run(
                        &destination,
                        &host_line(&end, &caps),
                        Duration::from_secs(10),
                        &cancel,
                    )
                    .map_err(|e| e.to_string())?;
                parse_host(&String::from_utf8_lossy(&out.stdout))
            });
            let jobs = jobs_of.map(|(link, root)| {
                let workspace = (!others).then_some(root.as_str());
                link.with(|c| c.jobs(workspace)).map_err(|e| e.to_string())
            });
            let _ = tx.send(Listing {
                local,
                now: now_here(),
                host,
                jobs,
            });
        });
        self.sessions.pending = Some(rx);
    }

    /// Takes a listing that arrived and shows it; lists again every few seconds while the tab
    /// is open. True when the tab changed.
    pub(crate) fn poll_sessions(&mut self) -> bool {
        let told = self.poll_job_output() | self.poll_job_notices() | self.poll_told();
        let Some(id) = self.find_center_pane(&PaneKind::Sessions) else {
            self.sessions.pending = None;
            return told;
        };
        let listing = match self.sessions.pending.as_ref().map(Receiver::try_recv) {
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
        if let Some(Ok(jobs)) = &listing.jobs {
            self.note_job_ends(jobs);
            self.sessions.jobs = jobs.clone();
        }
        if self.sessions_in_front() {
            self.sessions.unseen = 0;
        }
        let mut view = self.sessions_view(listing);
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
            Some(Ok((now, _))) => *now,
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
                Some(Ok((now, list))) => {
                    for session in list {
                        let own = crate::remote::host_tmux_extra(&ws.key, &ws.root, &session.name)
                            .is_some();
                        let old = crate::remote::old_host_tmux_name(&ws.key, &session.name);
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
                            idle: now.saturating_sub(session.activity),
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
                let root = self.remote.workspace.as_ref().map(|ws| ws.root.clone());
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

    /// Whether the Sessions tab is what the user looks at.
    fn sessions_in_front(&self) -> bool {
        self.find_center_pane(&PaneKind::Sessions)
            .is_some_and(|id| self.focus == Focus::Center && self.ws.active_tab().focus == id)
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
                let link = self.host_jobs_link().map(|(link, _)| link);
                let tmux = self.host_tmux_line(&format!(
                    "tmux send-keys -t {} C-c",
                    sh_quote(&format!("={name}"))
                ));
                if link.is_none() && tmux.is_none() {
                    bail!(t!("not connected to the host"));
                }
                let transport = Arc::clone(&self.remote.transport);
                let tell = self.teller();
                std::thread::spawn(move || {
                    let by_server = link.map(|link| link.with(|c| c.interrupt(&name)));
                    let result = match (by_server, tmux) {
                        (Some(Ok(())), _) => Ok(()),
                        // A tmux session (or an older server): tmux types it.
                        (_, Some((destination, line))) => {
                            let cancel = AtomicBool::new(false);
                            transport
                                .run(&destination, &line, Duration::from_secs(10), &cancel)
                                .map(drop)
                                .map_err(|e| e.to_string())
                        }
                        (Some(Err(e)), None) => Err(e.to_string()),
                        (None, None) => Err(t!("not connected to the host")),
                    };
                    let _ = tell.send(match result {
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
            SessionPlace::Host => match self.host_jobs_link() {
                Some((link, _)) => {
                    let detached = name.clone();
                    let tell = self.teller();
                    std::thread::spawn(move || {
                        let _ = tell.send(match link.with(|c| c.detach_others(&detached)) {
                            Ok(0) => t!("no other terminal showed {name}", name = detached),
                            Ok(n) => {
                                t!("{name}: other terminals detached ({n})", n, name = detached)
                            }
                            Err(e) => t!("cannot detach {name}: {e}", name = detached, e),
                        });
                    });
                }
                None => {
                    if shown_here {
                        return Err(refuse());
                    }
                    let (destination, line) = self
                        .host_tmux_line(&format!(
                            "tmux detach-client -s {}",
                            sh_quote(&format!("={name}"))
                        ))
                        .context(t!("not connected to the host"))?;
                    let transport = Arc::clone(&self.remote.transport);
                    let tell = self.teller();
                    let detached = name.clone();
                    std::thread::spawn(move || {
                        let cancel = AtomicBool::new(false);
                        let ran =
                            transport.run(&destination, &line, Duration::from_secs(10), &cancel);
                        let _ = tell.send(match ran {
                            Ok(_) => t!(
                                "detached the other terminals showing {name}",
                                name = detached
                            ),
                            Err(e) => t!("cannot detach {name}: {e}", name = detached, e),
                        });
                    });
                }
            },
        }
        self.list_again_soon();
        Ok(())
    }

    /// The host and `line` to run there, when it is connected and has tmux.
    fn host_tmux_line(&self, line: &str) -> Option<(String, String)> {
        let ws = self.remote.workspace.as_ref()?;
        match self.remote.connection.as_ref().map(|c| c.state()) {
            Some(ConnectionState::Connected(caps)) if caps.tmux.is_some() && !caps.is_windows() => {
                Some((ws.destination.clone(), format!("{line} 2>/dev/null; true")))
            }
            _ => None,
        }
    }

    /// `sessions.restart <id>`: starts an attached program again (a language server).
    fn restart_attached(&mut self, id: &str) -> anyhow::Result<()> {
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
        Some((ws.files().host_link()?, ws.root.clone()))
    }

    /// What runs for this robotou while connected to the workspace's host: language servers,
    /// the debugger, forwards. Nothing in a local workspace.
    fn attached_rows(&self) -> Vec<AttachedRow> {
        if self.remote.workspace.is_none() {
            return Vec::new();
        }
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
        if self.debug.session.is_some() {
            rows.push(AttachedRow {
                kind: t!("debugger"),
                what: self.debug.adapter.join(" "),
                state: t!("running"),
                restart: None,
            });
        }
        let now = Instant::now();
        rows.extend(self.remote.forwards.iter().map(|f| AttachedRow {
            kind: t!("port forward"),
            what: f.rule.label(),
            state: f.state().label(now),
            restart: None,
        }));
        rows
    }

    /// Tells the workspace's jobs that were seen running and have ended now, unless the tab is
    /// in front (its rows say so).
    fn note_job_ends(&mut self, jobs: &[JobInfo]) {
        let Some(root) = self.remote.workspace.as_ref().map(|ws| ws.root.clone()) else {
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

    /// Looks at the workspace's jobs every [`NOTICE_EVERY`] while some run and the tab is not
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
            || self.find_center_pane(&PaneKind::Sessions).is_some()
            || self
                .sessions
                .notices_asked
                .is_some_and(|at| at.elapsed() < NOTICE_EVERY)
        {
            return false;
        }
        let Some((link, root)) = self.host_jobs_link() else {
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
            .host_jobs_link()
            .context(t!("jobs are kept only on a host with robotou's server"))?;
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
                    if let Err(e) = link.with(|c| c.job_signal(&job, Signal::Interrupt)) {
                        let _ = tell.send(t!("cannot interrupt job {job}: {e}", job, e));
                    }
                });
            }
            "sessions.job_end" => {
                // Asked to end, then made to after 5 s.
                let tell = self.teller();
                std::thread::spawn(move || {
                    if let Err(e) = link.with(|c| c.job_signal(&job, Signal::Terminate)) {
                        let _ = tell.send(t!("cannot end job {job}: {e}", job, e));
                        return;
                    }
                    std::thread::sleep(Duration::from_secs(5));
                    let _ = link.with(|c| c.job_signal(&job, Signal::Kill));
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
                    let started = link.with(|c| {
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
                        Err(e) => t!("cannot start {name} again: {e}", name = info.name, e),
                    });
                });
            }
            "sessions.job_forget" => {
                // Every finished job of this workspace (only: others' are forgotten one at a
                // time, from their rows).
                let root = self.remote.workspace.as_ref().map(|ws| ws.root.clone());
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
                        if let Err(e) = link.with(|c| c.job_forget(&job)) {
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
        if self.focus != Focus::Dock(DockKind::Terminal) {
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
                } else if let Some(extra) = crate::remote::host_tmux_extra(&key, &root, name) {
                    let extra = (!extra.is_empty()).then_some(extra);
                    self.open_remote_terminal_named(extra, true)
                        .map_err(anyhow::Error::msg)?;
                } else {
                    // Under an old name: attached as it is, not started again if it ends.
                    let destination = ws.destination.clone();
                    let attach = format!("tmux attach -t {}", sh_quote(&format!("={name}")));
                    let mut args = vec![
                        format!("{name} (host)"),
                        self.remote
                            .ssh
                            .options
                            .program
                            .to_string_lossy()
                            .into_owned(),
                    ];
                    args.extend(self.remote.ssh.terminal_args(&destination, &attach));
                    self.run_on_terminal("term.open_command", &args);
                }
            }
        }
        self.focus_terminal_panel();
        self.refresh_sessions();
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
                let tab = self.host_sessions_shown().get(name).cloned().or_else(|| {
                    let tab = format!("{name} (host)");
                    self.terminal_has(&tab).then_some(tab)
                });
                if let Some(tab) = tab {
                    self.run_on_terminal("term.close_named", std::slice::from_ref(&tab));
                    if let Some(ws) = self.remote.workspace.as_mut() {
                        ws.terminals.retain(|t| *t != tab);
                    }
                }
                self.sessions.end_on_host.push(name.to_string());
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

    #[test]
    fn a_windows_host_is_asked_through_cmd() {
        let caps = Capabilities {
            os: "Windows".into(),
            server: Some(r"C:\r.exe".into()),
            ..Capabilities::default()
        };
        let line = host_line(&["s".into()], &caps);
        assert!(
            line.starts_with(r"call C:\r.exe server kill s 2>nul & powershell "),
            "{line}"
        );
        assert!(
            line.ends_with(r" & call C:\r.exe server list 2>nul"),
            "{line}"
        );
        assert!(!line.contains("date"), "{line}");
    }

    #[test]
    fn the_host_is_asked_for_its_clock_and_sessions_after_ending_any() {
        let tmux = Capabilities {
            tmux: Some("tmux 3.5a".into()),
            ..Default::default()
        };
        let line = host_line(&["robotou-dev".into()], &tmux);
        assert!(
            line.starts_with("tmux kill-session -t =robotou-dev 2>/dev/null; date +%s; "),
            "{line}"
        );
        assert!(
            line.contains("tmux list-sessions -F '#{session_attached}"),
            "{line}"
        );
        assert!(!line.contains("server"), "{line}");
        let both = Capabilities {
            server: Some("/home/deb/.robotou/bin/robotou".into()),
            ..tmux
        };
        let line = host_line(&["robotou-dev".into()], &both);
        assert!(
            line.contains("/home/deb/.robotou/bin/robotou server kill robotou-dev 2>/dev/null; "),
            "{line}"
        );
        assert!(
            line.ends_with("/home/deb/.robotou/bin/robotou server list 2>/dev/null; true"),
            "{line}"
        );
        let (now, list) =
            parse_host("1700000100\n1\t1700000000\tbash\trobotou-dev-p-00aa11bb\t/home/deb/p\n")
                .unwrap();
        assert_eq!(now, 1_700_000_100);
        assert_eq!(list[0].name, "robotou-dev-p-00aa11bb");
        assert!(parse_host("").is_err());
    }
}
