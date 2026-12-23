//! Workspace connection center. The desk owns every session and transports
//! stay with their original App. The center only holds a selection and draft.
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::style::Color;
use robotou_core::t;
use robotou_remote::{
    route::{self, Endpoint, Interface, Workspace},
    ConnectionState,
};
use std::time::Duration;

use crate::{app::App, desk::Tab, modes::Mode};

mod monitor;
mod view;
pub(crate) use monitor::Monitor;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Summary {
    host: String,
    scope: Option<Workspace>,
    state: &'static str,
    color: Color,
    device: Option<String>,
    family: Option<&'static str>,
    rtt: Option<Duration>,
    endpoint: Option<Endpoint>,
    error: Option<String>,
    addresses: Vec<(String, std::net::IpAddr)>,
    current: Option<std::net::IpAddr>,
    suggestion: Option<String>,
}

impl Summary {
    pub(crate) fn from_app(app: &App) -> Option<Self> {
        let conn = app.remote.connection.as_ref()?;
        let (state, color) = match conn.state() {
            ConnectionState::Connected(_) => ("Connected", Color::Green),
            ConnectionState::Connecting => ("Connecting", Color::Yellow),
            ConnectionState::Disconnected => ("Disconnected", Color::Red),
            ConnectionState::AuthRequired(_) => ("Sign-in needed", Color::Yellow),
            ConnectionState::NoServer(_) | ConnectionState::OldServer { .. } => {
                ("Check server", Color::Yellow)
            }
            ConnectionState::Unreachable(_) => ("Offline", Color::Red),
            ConnectionState::Failed(_) => ("Failed", Color::Red),
        };
        let net = app.remote.connected_host().map(|(_, caps)| &caps.network);
        let rtt = app
            .metrics
            .snapshot
            .as_ref()
            .filter(|s| {
                s.remote
                    && app.metrics.config.enabled
                    && app.metrics.config.rtt
                    && s.target == conn.destination()
                    && net.is_some()
                    && s.collected_at.elapsed() < Duration::from_secs(30)
            })
            .and_then(|s| s.rtt);
        Some(Self {
            host: conn.destination().into(),
            scope: app.remote.workspace_route(),
            state,
            color,
            addresses: app.host_addresses(),
            suggestion: app.route_monitor.suggestion(),
            current: net.and_then(|n| n.ssh_address),
            device: net.and_then(|n| n.interface.clone()),
            family: net
                .and_then(|n| n.ssh_address)
                .map(|ip| if ip.is_ipv6() { "IPv6" } else { "IPv4" }),
            rtt,
            endpoint: net.and_then(|n| n.endpoint.clone()),
            error: matches!(
                conn.state(),
                ConnectionState::Unreachable(_)
                    | ConnectionState::Failed(_)
                    | ConnectionState::AuthRequired(_)
            )
            .then(|| conn.state().label()),
        })
    }
}

#[derive(Debug)]
struct Draft {
    scope: Option<Workspace>,
    names: Vec<String>,
    devices: Vec<Interface>,
    cursor: usize,
}

impl Draft {
    fn toggle(&mut self) {
        let Some(device) = self.devices.get(self.cursor) else {
            return;
        };
        if self.names.contains(&device.name) {
            self.names.retain(|s| *s != device.name);
        } else {
            self.names.push(device.name.clone());
        }
    }
}

fn policy(names: &[String]) -> String {
    match names {
        [] => t!("System default"),
        [name] => t!("Use only {name}", name),
        _ => t!("Balance · {names}", names = names.join(", ")),
    }
}

#[derive(Debug)]
pub(crate) struct Center {
    slot: u64,
    global: Vec<String>,
    automatic: bool,
    advanced: Option<usize>,
    custom: Option<Vec<String>>,
    draft: Option<Draft>,
    note: Option<(String, Color)>,
}

impl Center {
    fn tab<'a>(&self, app: &'a App) -> Option<&'a Tab> {
        app.desk.tabs.iter().find(|tab| tab.id == self.slot)
    }

    fn network<'a>(&self, app: &'a App) -> Option<&'a Summary> {
        self.tab(app)?.network.as_ref()
    }

    fn load(&mut self, app: &App) -> std::io::Result<()> {
        self.custom = None;
        self.global = route::selected()?;
        self.automatic = route::automatic()?;
        if let Some(scope) = self.network(app).and_then(|s| s.scope.as_ref()) {
            self.custom = scope.selected()?;
        }
        Ok(())
    }

    fn refresh(&mut self, app: &App) {
        self.note = self.load(app).err().map(|e| (e.to_string(), Color::Red));
    }

    fn edit(&mut self, app: &App, global: bool) -> anyhow::Result<()> {
        self.load(app)?;
        let scope = if global {
            None
        } else {
            Some(
                self.network(app)
                    .and_then(|s| s.scope.clone())
                    .ok_or_else(|| anyhow::anyhow!(t!("Choose an SSH workspace first")))?,
            )
        };
        let names = if global {
            self.global.clone()
        } else {
            self.custom.clone().unwrap_or_default()
        };
        let endpoint = self.network(app).and_then(|s| s.endpoint.as_ref());
        let devices = route::inspect(&names, endpoint)?;
        self.draft = Some(Draft {
            scope,
            names,
            devices,
            cursor: 0,
        });
        self.note = None;
        Ok(())
    }

    fn save(&mut self, app: &App) -> anyhow::Result<()> {
        let Some(draft) = &self.draft else {
            return Ok(());
        };
        if let Some(scope) = &draft.scope {
            if !self
                .network(app)
                .and_then(|s| s.scope.as_ref())
                .is_some_and(|s| s.same_folder(scope))
            {
                anyhow::bail!(t!("Workspace changed. Reopen the route picker."));
            }
            scope.save(&draft.names)?;
        } else if draft.names.is_empty() {
            route::reset_automatic()?;
        } else {
            route::save(&draft.names)?;
        }
        self.draft = None;
        self.load(app)?;
        self.note = Some((
            t!("Saved for new connections. Live sessions are unchanged."),
            Color::Green,
        ));
        Ok(())
    }

    fn select(&mut self, app: &App, index: usize) {
        if let Some(draft) = &mut self.draft {
            draft.cursor = index.min(draft.devices.len().saturating_sub(1));
        } else if self.advanced.is_some() {
            self.advanced = Some(index);
        } else if let Some(tab) = app.desk.tabs.get(index) {
            self.slot = tab.id;
            self.refresh(app);
        }
    }

    fn selection(&self, app: &App) -> (usize, usize) {
        if let Some(draft) = &self.draft {
            (draft.cursor, draft.devices.len())
        } else if let Some(i) = self.advanced {
            let n = self.network(app).map_or(0, |net| net.addresses.len());
            (i.min(n.saturating_sub(1)), n)
        } else {
            (
                app.desk
                    .tabs
                    .iter()
                    .position(|tab| tab.id == self.slot)
                    .unwrap_or(0),
                app.desk.tabs.len(),
            )
        }
    }

    pub fn keys(&self) -> Vec<(&'static str, &'static str)> {
        if self.draft.is_some() {
            vec![
                ("↑↓", "choose"),
                ("Space", "Toggle interface"),
                ("Ctrl+S", "Save"),
                ("Esc", "cancel"),
            ]
        } else if self.advanced.is_some() {
            vec![
                ("↑↓", "choose"),
                ("E", "Workspace route"),
                ("G", "Global route"),
                ("Esc", "back"),
            ]
        } else {
            vec![
                ("↑↓", "choose"),
                ("Enter", "Open session"),
                ("A", "Advanced network settings"),
                ("R", "Reconnect"),
                ("F5", "refresh"),
                ("Esc", "close"),
            ]
        }
    }
}

impl App {
    fn host_addresses(&self) -> Vec<(String, std::net::IpAddr)> {
        let Some((host, caps)) = self.remote.connected_host() else {
            return vec![];
        };
        let mut rows: Vec<_> = self
            .metrics
            .snapshot
            .as_ref()
            .filter(|s| {
                s.remote && s.target == host && s.collected_at.elapsed() < Duration::from_secs(120)
            })
            .and_then(|s| s.metrics.network_addresses.as_ref())
            .unwrap_or(&caps.network.addresses)
            .iter()
            .take(256)
            .map(|(name, ip)| {
                (
                    name.chars()
                        .filter(|c| !c.is_control())
                        .take(48)
                        .collect::<String>(),
                    *ip,
                )
            })
            .collect();
        if let Some(ip) = caps.network.ssh_address {
            if !rows.iter().any(|(_, a)| *a == ip) {
                rows.push(("SSH".into(), ip));
            }
        }
        rows.sort_unstable_by_key(|(_, ip)| (Some(*ip) != caps.network.ssh_address, *ip));
        rows.dedup();
        rows
    }

    pub(crate) fn ssh_route_menu(&mut self, args: &[String]) -> anyhow::Result<()> {
        match args {
            [] => {
                self.open_connections();
                if let Mode::Connections(mut center) = std::mem::take(&mut self.mode) {
                    center.advanced = Some(0);
                    let result = center.edit(self, true);
                    self.mode = Mode::Connections(center);
                    result?;
                }
            }
            [op] if op == "system" => {
                route::save(&[])?;
                self.notify(t!("New SSH connections will use the system route"));
            }
            [op] if op == "auto" => {
                route::reset_automatic()?;
                self.notify(t!("Automatic routing"));
            }
            [op, names @ ..] if op == "use" && !names.is_empty() => {
                route::save(names)?;
                self.notify(t!(
                    "New SSH connections will only use {names}",
                    names = names.join(", ")
                ));
            }
            _ => anyhow::bail!(t!("Usage: ssh route [auto | system | use <interface>…]")),
        }
        if !args.is_empty() {
            self.route_monitor = Monitor::default();
            self.remote.ssh.prefer_route(None);
        }
        Ok(())
    }

    pub(crate) fn open_connections(&mut self) {
        let mut center = Center {
            slot: self.desk.id,
            global: vec![],
            automatic: false,
            advanced: None,
            custom: None,
            draft: None,
            note: None,
        };
        center.refresh(self);
        self.mode = Mode::Connections(Box::new(center));
    }

    pub(crate) fn connection_mouse(&mut self, ev: MouseEvent) {
        let Mode::Connections(center) = &self.mode else {
            return;
        };
        let key = match ev.kind {
            MouseEventKind::ScrollUp => KeyCode::Up.into(),
            MouseEventKind::ScrollDown => KeyCode::Down.into(),
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(hit) = center.hit(self, ev.column, ev.row) else {
                    return;
                };
                match hit {
                    view::Hit::Row(i) => {
                        let Mode::Connections(mut center) = std::mem::take(&mut self.mode) else {
                            return;
                        };
                        center.select(self, i);
                        if let Some(d) = &mut center.draft {
                            d.toggle();
                        }
                        self.mode = Mode::Connections(center);
                        self.changed = true;
                        return;
                    }
                    view::Hit::Key(key) => key,
                }
            }
            _ => return,
        };
        self.connection_key(key)
    }

    pub(crate) fn connection_key(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press
            && !(key.kind == KeyEventKind::Repeat
                && matches!(key.code, KeyCode::Up | KeyCode::Down))
        {
            return;
        }
        let Mode::Connections(mut center) = std::mem::take(&mut self.mode) else {
            return;
        };
        if key.code != KeyCode::Esc && !center.readable(self) {
            self.mode = Mode::Connections(center);
            return;
        }
        let editing = center.draft.is_some();
        let (i, n) = center.selection(self);
        let result = if key.modifiers == KeyModifiers::CONTROL
            && key.code == KeyCode::Char('s')
            && editing
        {
            center.save(self).map(|()| {
                self.route_monitor = Monitor::default();
                self.remote.ssh.prefer_route(None);
            })
        } else if key.modifiers.is_empty() {
            match key.code {
                KeyCode::Esc if !editing && center.advanced.is_some() => {
                    center.advanced = None;
                    center.refresh(self);
                    Ok(())
                }
                KeyCode::Esc if !editing => return,
                KeyCode::Esc => {
                    center.draft = None;
                    center.refresh(self);
                    Ok(())
                }
                KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End => {
                    let end = n.saturating_sub(1);
                    let next = match key.code {
                        KeyCode::Up => i.saturating_sub(1),
                        KeyCode::Down => (i + 1).min(end),
                        KeyCode::Home => 0,
                        _ => end,
                    };
                    center.select(self, next);
                    Ok(())
                }
                KeyCode::Enter | KeyCode::Char(' ') if editing => {
                    if let Some(d) = &mut center.draft {
                        d.toggle();
                    }
                    Ok(())
                }
                _ if editing => Ok(()),
                KeyCode::Char('e') if center.advanced.is_some() => center.edit(self, false),
                KeyCode::Char('g') if center.advanced.is_some() => center.edit(self, true),
                _ if center.advanced.is_some() => Ok(()),
                KeyCode::Char('a') => {
                    center.advanced = Some(0);
                    center.note = None;
                    Ok(())
                }
                KeyCode::Enter if center.tab(self).is_some() => {
                    self.request_slot(center.slot, None);
                    return;
                }
                KeyCode::Char('r') if center.network(self).is_some() => {
                    self.request_slot(center.slot, Some("redial"));
                    return;
                }
                KeyCode::F(5) => {
                    center.refresh(self);
                    Ok(())
                }
                _ => Ok(()),
            }
        } else {
            Ok(())
        };
        if let Err(error) = result {
            center.note = Some((error.to_string(), Color::Red));
        }
        self.mode = Mode::Connections(center);
        self.changed = true;
    }

    pub(crate) fn confirm_redial(&mut self, args: &mut Vec<String>) -> anyhow::Result<()> {
        let confirmed = robotou_core::take_confirmed(args);
        self.remote_file_ops_ready_to_leave()
            .map_err(anyhow::Error::msg)?;
        let Some(conn) = self.remote.connection.as_ref() else {
            anyhow::bail!(t!("SSH: not connected"));
        };
        if matches!(conn.state(), ConnectionState::Connecting) || self.remote.listing_workspace() {
            anyhow::bail!(t!("wait for the operation to finish first"));
        }
        let host = conn.destination().to_owned();
        let scope = self.remote.workspace_route();
        if scope
            .as_ref()
            .zip(self.remote.ssh.workspace_route.as_ref())
            .is_some_and(|(ws, route)| !ws.same_folder(route))
        {
            anyhow::bail!(t!("Workspace changed. Reopen the route picker."));
        }
        let names = match scope
            .as_ref()
            .map(Workspace::selected)
            .transpose()?
            .flatten()
        {
            Some(names) => names,
            None => route::selected()?,
        };
        let suggestion = self.route_monitor.suggestion().unwrap_or_default();
        let guard = vec![
            suggestion.clone(),
            self.desk.id.to_string(),
            host.clone(),
            conn.generation().to_string(),
            names.join(" "),
        ];
        if confirmed {
            if *args != guard {
                anyhow::bail!(t!("Workspace changed. Reopen the route picker."));
            }
            if scope.is_none() {
                self.ssh_connect(&host);
            } else if let Some(conn) = self.remote.connection.as_mut() {
                conn.redial();
            }
        } else {
            self.ask(robotou_core::Confirm {
                title: t!("Reconnect {host}?", host),
                message: t!("Terminals, port forwards and running tasks may be interrupted."),
                items: vec![
                    self.workspace_place().label(),
                    if suggestion.is_empty() {
                        if names.is_empty() && route::automatic()? {
                            t!("Automatic routing")
                        } else {
                            policy(&names)
                        }
                    } else {
                        suggestion
                    },
                ],
                yes: t!("Reconnect"),
                command: "ssh.redial".into(),
                args: guard,
            });
        }
        Ok(())
    }
}
