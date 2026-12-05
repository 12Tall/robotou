//! The Sessions tab's data and actions: the workspace's terminal sessions kept in tmux, here (its
//! kept shells) and on its host (its terminals there, and any left under robotou's old names),
//! listed off the UI thread every few seconds while the tab is open.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context as _};
use robotou_core::t;
use robotou_core::tmux::{parse_list, SessionPlace, SessionRow, SessionsView, TmuxSession};
use robotou_core::{PaneEvent, PaneKind};
use robotou_remote::quote::sh_quote;
use robotou_remote::{Capabilities, ConnectionState};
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
}

/// The listing on its way, and when the last one was asked for.
#[derive(Default)]
pub struct SessionsState {
    pending: Option<Receiver<Listing>>,
    asked: Option<Instant>,
    /// Asked again while a listing was on its way.
    again: bool,
    /// Host sessions to end before the next listing.
    end_on_host: Vec<String>,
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
            let _ = tx.send(Listing {
                local,
                now: now_here(),
                host,
            });
        });
        self.sessions.pending = Some(rx);
    }

    /// Takes a listing that arrived and shows it; lists again every few seconds while the tab
    /// is open. True when the tab changed.
    pub(crate) fn poll_sessions(&mut self) -> bool {
        let Some(id) = self.find_center_pane(&PaneKind::Sessions) else {
            self.sessions.pending = None;
            return false;
        };
        let listing = match self.sessions.pending.as_ref().map(Receiver::try_recv) {
            Some(Ok(listing)) => listing,
            Some(Err(TryRecvError::Empty)) => return false,
            Some(Err(TryRecvError::Disconnected)) => {
                self.sessions.pending = None;
                return false;
            }
            None => {
                let due = self.sessions.asked.is_none_or(|at| at.elapsed() >= EVERY);
                if due {
                    self.refresh_sessions();
                }
                return false;
            }
        };
        self.sessions.pending = None;
        let view = self.sessions_view(listing);
        self.deliver(id, &PaneEvent::Sessions(Arc::new(view)));
        if std::mem::take(&mut self.sessions.again) {
            self.refresh_sessions();
        }
        true
    }

    /// What the tab shows of a listing: the workspace's sessions, each with the sub-tab that
    /// shows it here.
    fn sessions_view(&self, listing: Listing) -> SessionsView {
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
        view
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

#[cfg(test)]
mod tests {
    use super::*;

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
