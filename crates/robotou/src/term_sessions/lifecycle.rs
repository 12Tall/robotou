//! Only the active listing can nominate a server. Approval pins the exact connection.
//! The daemon, never the listing, decides when it is safe to exit.
use super::*;
use robotou_remote::ConnectionState;
use robotou_server::{proto::Lifecycle, Client};

pub(super) struct Snapshot {
    client: Client,
    generation: u64,
    remote: bool,
    state: Option<Lifecycle>,
    attached: u64,
}

impl Snapshot {
    pub(super) fn read(
        client: &Client,
        generation: u64,
        remote: bool,
        rows: &[KeptSession],
    ) -> Self {
        Self {
            client: client.clone(),
            generation,
            remote,
            state: client.lifecycle(false).ok(),
            attached: rows.iter().map(|row| u64::from(row.clients)).sum(),
        }
    }

    pub(super) fn local_client(&self) -> Option<Client> {
        (!self.remote).then(|| self.client.clone())
    }

    pub(super) fn description(&self, app: &App) -> String {
        let welcome = self.client.welcome();
        let running = welcome.server.as_str();
        let mut pending = false;
        let mut parts = vec![t!("Running {version}", version = running)];
        if self.remote {
            let conn = app.remote.connection.as_ref().filter(|c| {
                app.remote
                    .workspace
                    .as_ref()
                    .is_some_and(|ws| ws.destination == c.destination())
            });
            let disk = conn
                .and_then(|conn| {
                    let ConnectionState::Connected(caps) = conn.state() else {
                        return None;
                    };
                    if caps.server_updated {
                        pending = true;
                        return Some(t!("Updated on disk"));
                    }
                    let build = caps.installed.as_ref()?;
                    pending = build.version != running
                        || welcome.commit.as_ref().is_some_and(|hash| {
                            build.commit.is_some() && !build.matches_commit(hash)
                        });
                    Some(t!("Installed {version}", version = build.version))
                })
                .unwrap_or_else(|| t!("Installed {version}", version = t!("unknown")));
            parts.push(disk);
        } else {
            let version = env!("CARGO_PKG_VERSION");
            pending = !running.is_empty() && running != version;
            parts.push(t!("Client {version}", version));
        }
        if let Some(state) = &self.state {
            parts.push(t!("{count} connections", count = state.connections));
        } else if self.remote {
            parts.push(t!("{count} terminal links", count = self.attached));
        } else {
            parts.push(t!("Connections unknown"));
        }
        if self.state.as_ref().is_some_and(|s| s.restarting) {
            parts.insert(0, t!("Restart queued"));
        } else if pending {
            parts.insert(0, t!("Restart pending"));
        }
        parts.join(" · ")
    }
}

pub(crate) struct Restart {
    client: Client,
    generation: u64,
}

impl std::fmt::Debug for Restart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Restart")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl App {
    pub(super) fn ask_server_restart(&mut self) {
        let Some(server) = self.sessions.server.as_ref() else {
            self.notify(t!("Refresh the session manager first."));
            return;
        };
        let Some(state) = &server.state else {
            self.alert(t!(
                "Safe restart unavailable. Save drafts, finish all terminals (including detached ones) and kept processes, disconnect every client, then wait 60 idle seconds before reconnecting."
            ));
            return;
        };
        if state.restarting {
            self.notify(t!("Restart queued"));
            return;
        }
        let target = Restart {
            client: server.client.clone(),
            generation: server.generation,
        };
        let host = self
            .remote
            .workspace
            .as_ref()
            .map(|w| w.destination.clone())
            .unwrap_or_else(|| t!("This machine"));
        let mut items = vec![
            host,
            server.description(self),
            t!(
                "{terminals} terminals including detached · {processes} kept processes",
                terminals = state.terminals,
                processes = state.processes
            ),
        ];
        if state.dirty {
            items.push(t!("Unsaved shared drafts"));
        }
        let message = if server
            .client
            .can(robotou_server::proto::CAN_TERMINAL_MANAGER)
        {
            t!("Terminals stay running. Save shared drafts, finish kept processes and disconnect all clients. The next connection starts the installed manager. Queue restart?")
        } else {
            t!(
            "Wait for all terminals and kept processes to end, shared drafts to be saved and all clients to disconnect. The next connection starts the installed server. Queue restart?"
        )
        };
        self.ask_then(
            robotou_core::Confirm {
                title: t!("Safe restart"),
                message,
                items,
                yes: t!("Queue restart"),
                command: "sessions.server_restart".into(),
                args: vec![],
            },
            crate::confirm::Then::RestartServer(target),
        );
    }

    pub(crate) fn schedule_server_restart(&mut self, target: Restart) {
        let same_host = self.remote.workspace.as_ref().is_none_or(|ws| {
            ws.host_link()
                .and_then(|link| link.connected())
                .is_some_and(|client| client.connection_id() == target.client.connection_id())
        });
        let current = self.sessions.server.as_mut().filter(|s| {
            same_host
                && s.generation == self.workspace_generation
                && s.generation == target.generation
                && s.client.connection_id() == target.client.connection_id()
                && !target.client.is_closed()
                && s.remote == self.remote.workspace.is_some()
        });
        let Some(state) = current.and_then(|s| s.state.as_mut()) else {
            self.notify(t!("Refresh the session manager first."));
            return;
        };
        if state.restarting {
            return;
        }
        state.restarting = true;
        let tell = self.teller();
        std::thread::spawn(move || {
            let result = match target.client.lifecycle(true) {
                Ok(_) => t!("Restart queued"),
                Err(e) => t!("Could not confirm restart: {error}", error = e),
            };
            let _ = tell.send(result);
        });
    }
}
