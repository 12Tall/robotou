//! The app's side of remote hosts (M7.1): the host picker, connecting and disconnecting, and the
//! connection shown on the status line. The workspace stays local for now: remote files arrive in
//! M7.2, and a session marked as remote could not be reopened until then.

use std::sync::Arc;
use std::time::Instant;

use robotou_remote::{Connection, ConnectionState, HostProfile, Transport};

use crate::app::App;
use crate::modes::{HostChoice, HostPickerState, Mode};

/// Remote-host state the app keeps.
pub struct RemoteState {
    /// Profiles from `config.toml`'s `[[remote.hosts]]`.
    pub hosts: Vec<HostProfile>,
    /// Lists the SSH config's host aliases; replaced in tests.
    pub ssh_aliases: fn() -> Vec<String>,
    /// How `ssh` is run; a fake in tests.
    pub transport: Arc<dyn Transport>,
    /// The connection, once one was asked for.
    pub connection: Option<Connection>,
    /// The status text drawn last, so a redraw happens only when it changes.
    shown: Option<String>,
}

impl RemoteState {
    /// No profiles, the user's SSH config, and the system `ssh`.
    pub fn new() -> RemoteState {
        RemoteState {
            hosts: Vec::new(),
            ssh_aliases: robotou_remote::hosts::user_ssh_config_hosts,
            transport: Arc::new(robotou_remote::OpenSsh::default()),
            connection: None,
            shown: None,
        }
    }

    /// The picker's entries: profiles first, then SSH config aliases no profile uses.
    pub fn choices(&self) -> Vec<HostChoice> {
        let mut out: Vec<HostChoice> = self
            .hosts
            .iter()
            .map(|host| HostChoice {
                label: format!("{}  ({}:{})", host.label(), host.destination, host.root),
                destination: host.destination.clone(),
            })
            .collect();
        for alias in (self.ssh_aliases)() {
            if !self.hosts.iter().any(|h| h.destination == alias) {
                out.push(HostChoice {
                    label: format!("{alias}  (~/.ssh/config)"),
                    destination: alias,
                });
            }
        }
        out
    }

    /// The status-line text for the connection, e.g. `SSH dev: connected · Linux x86_64 · …`.
    pub fn status(&self, now: Instant) -> Option<String> {
        let conn = self.connection.as_ref()?;
        if conn.state() == &ConnectionState::Disconnected {
            return None;
        }
        let mut text = format!("SSH {}: {}", conn.destination(), conn.state().label());
        if let Some(wait) = conn.retry_in(now) {
            text.push_str(&format!(" · retry in {}s", wait.as_secs() + 1));
        }
        Some(text)
    }
}

impl Default for RemoteState {
    fn default() -> RemoteState {
        RemoteState::new()
    }
}

impl App {
    /// Opens the host picker, or explains how to add hosts when there are none.
    pub(crate) fn open_host_picker(&mut self) {
        let hosts = self.remote.choices();
        if hosts.is_empty() {
            self.notify(
                "no remote hosts: add [[remote.hosts]] to config.toml or a Host to ~/.ssh/config, \
                 or use /ssh connect <user@host>",
            );
            return;
        }
        self.mode = Mode::HostPicker(HostPickerState::new(hosts));
    }

    /// Connects to `destination`, replacing (and cancelling) any earlier connection.
    pub(crate) fn ssh_connect(&mut self, destination: &str) {
        let mut conn = Connection::new(destination, Arc::clone(&self.remote.transport));
        conn.connect();
        // The status line shows the connection from now on, so no separate message.
        self.remote.connection = Some(conn);
    }

    /// Disconnects, cancelling an attempt or retry in progress.
    pub(crate) fn ssh_disconnect(&mut self) {
        match self.remote.connection.take() {
            Some(mut conn) => {
                conn.disconnect();
                self.notify(format!("SSH {}: disconnected", conn.destination()));
            }
            None => self.notify("SSH: not connected"),
        }
    }

    /// Applies connection results and reports whether the status line must be redrawn.
    pub(crate) fn poll_remote(&mut self) -> bool {
        if let Some(conn) = self.remote.connection.as_mut() {
            conn.poll();
        }
        let text = self.remote.status(Instant::now());
        if text != self.remote.shown {
            self.remote.shown = text;
            return true;
        }
        false
    }
}
