//! USB inventory and user-selected sharing. Opening a picker or matching a host selector never
//! grants a lease or runs a privileged helper.
#[cfg(target_os = "linux")]
pub(crate) mod share;
use crate::{app::App, modes::Mode};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use robotou_core::i18n::tr;
use robotou_core::suggest::Candidate;
use robotou_remote::usb::{ProbeStatus, UsbProbe};
use robotou_remote::HostProfile;
use robotou_usb::{Safety, UsbDevice, UsbId};
use std::sync::mpsc::{self, Receiver, TryRecvError};

type Scan = Result<(Vec<UsbDevice>, Option<Vec<HostProfile>>), ()>;

// Read saved selectors for this preview only. Never change an open SSH session.
fn saved_hosts(path: &std::path::Path) -> Option<Vec<HostProfile>> {
    if !path.try_exists().ok()? {
        return Some(Vec::new());
    }
    let text = crate::completions::bounded_text(path, 1024 * 1024)?;
    robotou_remote::hosts::profiles_from_toml(&text).ok()
}

#[derive(Default)]
pub(crate) struct Picker {
    pub probe: UsbProbe,
    #[cfg(target_os = "linux")]
    share: share::Controls,
    devices: Vec<UsbDevice>,
    hosts: Option<Vec<HostProfile>>,
    detail_row: usize,
    pending: Option<Receiver<Scan>>,
    failed: bool,
    pub query: String,
    pub selected: usize,
    pub details: bool,
}

// DeviceIncarnation includes raw serial bytes and topology. Keep them out of
// mode diagnostics, including errors printed by the application.
impl std::fmt::Debug for Picker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("USB")
            .field("devices", &self.devices.len())
            .field("scanning", &self.pending.is_some())
            .finish()
    }
}

fn status(device: &UsbDevice) -> &'static str {
    match device.safety {
        Safety::ForeignExport => tr("Exported elsewhere"),
        Safety::Unavailable(_) => tr("Device is unavailable"),
        Safety::Unknown(_) => tr("Unknown safety"),
        Safety::Eligible if !device.incarnation.reusable() => tr("Uncertain device identity"),
        Safety::Eligible => tr("Not verified"),
    }
}

fn drivers(device: &UsbDevice) -> String {
    let mut drivers: Vec<_> = device
        .driver
        .iter()
        .chain(device.interfaces.iter().filter_map(|i| i.driver.as_ref()))
        .map(String::as_str)
        .collect();
    drivers.sort_unstable();
    drivers.dedup();
    if drivers.is_empty() {
        tr("unknown").to_owned()
    } else {
        drivers.join(", ")
    }
}

fn model(device: &UsbDevice) -> String {
    [device.manufacturer.as_deref(), device.product.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn suggestions(typed: &str) -> Vec<Candidate> {
    let devices = robotou_usb::platform_inventory()
        .inventory()
        .unwrap_or_default();
    candidates(typed, &devices)
}

fn candidates(typed: &str, devices: &[UsbDevice]) -> Vec<Candidate> {
    let mut words: Vec<_> = typed.split_whitespace().collect();
    let partial = if !typed.ends_with(char::is_whitespace)
        && words.last().is_some_and(|s| UsbId::parse(s).is_err())
    {
        words.pop().unwrap_or_default().to_lowercase()
    } else {
        String::new()
    };
    let mut seen = std::collections::HashSet::new();
    for word in &words {
        let Ok(id) = UsbId::parse(word) else {
            return Vec::new();
        };
        seen.insert(id);
    }
    let prefix = words.join(" ");
    devices
        .iter()
        .filter(|d| d.attachable())
        .filter_map(|device| {
            let label = format!("{}  {}", device.id, model(device));
            if !label.to_lowercase().contains(&partial) || !seen.insert(device.id) {
                return None;
            }
            Some(Candidate {
                label,
                value: format!("{prefix} {}", device.id).trim_start().to_string(),
                folder: false,
            })
        })
        .collect()
}

fn label(device: &UsbDevice) -> String {
    format!(
        "{}  {}  {}  {}",
        device.busid,
        device.id,
        status(device),
        model(device)
    )
}

fn remote_status(status: ProbeStatus) -> String {
    match status {
        ProbeStatus::Offline => tr("USB: no active SSH connection").into(),
        ProbeStatus::Checking => tr("Checking USB tools over SSH…").into(),
        ProbeStatus::Unsupported => {
            tr("USB forwarding is available only from Linux to Linux").into()
        }
        ProbeStatus::Upgrade => {
            tr("USB check needs an updated server: remote server install").into()
        }
        ProbeStatus::Lost => tr("SSH connection changed. Press F5 to check again.").into(),
        ProbeStatus::Failed => tr("Could not check remote USB tools. Press F5 to retry.").into(),
        ProbeStatus::Tools {
            sudo,
            usbip,
            modprobe,
        } => {
            let missing = [("usbip", usbip), ("sudo", sudo), ("modprobe", modprobe)]
                .into_iter()
                .filter_map(|(name, found)| (!found).then_some(name))
                .collect::<Vec<_>>();
            if missing.is_empty() {
                tr("SSH: remote USB tools found").into()
            } else {
                format!("{} {}", tr("SSH: missing remote tools"), missing.join(", "))
            }
        }
    }
}

impl Picker {
    pub fn open(connection: Option<&robotou_remote::Connection>) -> Self {
        let mut picker = Self {
            probe: UsbProbe::start(connection),
            ..Self::default()
        };
        picker.refresh();
        picker
    }

    fn refresh(&mut self) {
        if self.pending.is_some() {
            return;
        }
        self.scan(|| {
            let devices = robotou_usb::platform_inventory()
                .inventory()
                .map_err(|_| ())?;
            let hosts = robotou_core::config::config_path()
                .as_deref()
                .and_then(saved_hosts);
            Ok((devices, hosts))
        });
    }

    fn scan(&mut self, load: impl FnOnce() -> Scan + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        // A dropped sender also covers failure to start the worker.
        let _ = std::thread::Builder::new()
            .name("usb-list".into())
            .spawn(move || {
                let _ = tx.send(load());
            });
    }

    pub fn poll(&mut self) -> bool {
        let result = match self.pending.as_ref().map(Receiver::try_recv) {
            None | Some(Err(TryRecvError::Empty)) => return false,
            Some(Ok(result)) => result,
            Some(Err(TryRecvError::Disconnected)) => Err(()),
        };
        self.pending = None;
        self.failed = result.is_err();
        let (devices, hosts) = result.unwrap_or_default();
        self.hosts = hosts;
        self.detail_row = 0;
        let old = std::mem::replace(&mut self.devices, devices);
        let previous = old
            .iter()
            .filter(|dev| self.matches(dev))
            .nth(self.selected);
        let same = previous
            .filter(|dev| dev.incarnation.reusable())
            .and_then(|dev| {
                self.filtered()
                    .position(|d| d.incarnation == dev.incarnation)
            });
        self.details &= same.is_some();
        self.selected = same.unwrap_or_default();
        #[cfg(target_os = "linux")]
        self.setup_sources();
        true
    }

    fn matches(&self, device: &UsbDevice) -> bool {
        self.query.is_empty()
            || label(device)
                .to_lowercase()
                .contains(&self.query.to_lowercase())
    }

    fn filtered(&self) -> impl Iterator<Item = &UsbDevice> {
        self.devices.iter().filter(|d| self.matches(d))
    }

    pub fn rows(&self) -> Vec<String> {
        #[cfg(target_os = "linux")]
        {
            if self.share.active.is_some() || self.share.confirming.is_some() {
                return self.share.rows();
            }
        }
        let note = if !cfg!(target_os = "linux") && self.devices.is_empty() {
            Some("USB forwarding is available only from Linux to Linux")
        } else if self.pending.is_some() {
            Some("Reading local USB devices…")
        } else if self.failed {
            Some("Cannot read USB devices. Press F5 to retry.")
        } else if self.devices.is_empty() {
            Some("No local USB devices found")
        } else {
            None
        };
        if let Some(text) = note {
            let mut rows = vec![tr(text).to_owned()];
            if cfg!(target_os = "linux") {
                rows.push(remote_status(self.probe.status()));
            }
            return rows;
        }
        if self.details {
            if let Some(device) = self.filtered().nth(self.selected) {
                let id = device.id.to_string();
                let profiles: Vec<_> = self
                    .hosts
                    .iter()
                    .flatten()
                    .filter(|host| host.usb.contains(&id))
                    .map(|host| host.id.as_str())
                    .collect();
                let mut rows = vec![
                    label(device),
                    format!("{}  {}", tr("USB drivers"), drivers(device)),
                    remote_status(self.probe.status()),
                    tr("Select a serial port or mounted drive to share.").into(),
                ];
                #[cfg(target_os = "linux")]
                {
                    let mut options = self.share.rows();
                    if let Some(note) = self.share.note {
                        options.push(note.into());
                    }
                    if self.share.options.is_empty() {
                        options.push(tr("No USB serial port or mounted drive found.").into());
                    }
                    options.append(&mut rows);
                    rows = options;
                }
                if self.devices.iter().filter(|d| d.id == device.id).count() > 1 {
                    rows.push(tr("Multiple devices share this VID:PID").into());
                }
                if self.hosts.is_none() {
                    rows.push(tr("Cannot read saved USB host profiles").into());
                } else if profiles.is_empty() {
                    rows.push(tr("No matching host profiles").into());
                } else {
                    rows.push(tr("Matching host profiles").into());
                    rows.extend(profiles.into_iter().map(|id| format!("  {id}")));
                }
                return rows;
            }
        }
        let mut rows: Vec<_> = self.filtered().map(label).collect();
        if rows.is_empty() {
            rows.push(tr("No matches").into());
        }
        rows
    }

    pub fn sharing_active(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.share.active.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
    pub fn confirming_share(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.share.confirming.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
    pub fn cursor(&self) -> usize {
        if self.sharing_active() {
            self.detail_row.min(1)
        } else if self.pending.is_some() {
            0
        } else if self.details {
            self.detail_row
        } else {
            self.selected
        }
    }

    pub fn choose(&mut self, index: usize) {
        if self.sharing_active() {
            self.detail_row = index.min(1);
            return;
        }
        if self.pending.is_some() {
            return;
        }
        if self.details {
            self.detail_row = index.min(self.rows().len().saturating_sub(1));
        } else {
            self.selected = index.min(self.filtered().count().saturating_sub(1));
        }
    }

    pub fn inspect(&mut self) {
        if self.pending.is_none() && self.filtered().nth(self.selected).is_some() {
            self.detail_row = 0;
            self.details = !self.details;
            #[cfg(target_os = "linux")]
            self.setup_sources();
        }
    }

    pub fn paste(&mut self, text: &str) {
        if !self.details {
            let left = 96usize.saturating_sub(self.query.chars().count());
            self.query
                .extend(text.chars().filter(|ch| !ch.is_control()).take(left));
            self.selected = 0;
        }
    }

    fn key(&mut self, key: KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release {
            return false;
        }
        if key.code == KeyCode::Esc {
            if key.kind == KeyEventKind::Repeat {
                return false;
            }
            if self.details {
                self.details = false;
            } else if !self.query.is_empty() {
                self.query.clear();
                self.selected = 0;
            } else {
                return true;
            }
        } else if key.code == KeyCode::F(5)
            && key.modifiers.is_empty()
            && key.kind == KeyEventKind::Press
        {
            self.refresh();
        } else if key.code == KeyCode::Enter
            && key.modifiers.is_empty()
            && key.kind == KeyEventKind::Press
        {
            self.inspect();
        } else if !self.details
            && (robotou_core::keymap::control(&key, 'u')
                || robotou_core::keymap::control(&key, 'f'))
        {
            self.query.clear();
            self.selected = 0;
        } else if !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            match key.code {
                KeyCode::Up => self.choose(self.cursor().saturating_sub(1)),
                KeyCode::Down => self.choose(self.cursor().saturating_add(1)),
                KeyCode::Home => self.choose(0),
                KeyCode::End => self.choose(usize::MAX),
                KeyCode::Backspace if !self.details => {
                    self.query.pop();
                    self.selected = 0;
                }
                KeyCode::Char(c) => self.paste(&c.to_string()),
                _ => {}
            }
        }
        false
    }
}

impl App {
    #[cfg(not(target_os = "linux"))]
    pub(crate) fn usb_picker(&self) -> Picker {
        Picker::open(self.remote.connection.as_ref())
    }

    pub(crate) fn handle_usb_key(&mut self, key: KeyEvent) {
        if let Mode::Usb(state) = &mut self.mode {
            if state.sharing_active() && key.code == KeyCode::Esc && key.kind == KeyEventKind::Press
            {
                self.mode = Mode::Normal;
                return;
            }
            if (state.sharing_active() || state.confirming_share())
                && key.kind != KeyEventKind::Press
            {
                return;
            }
            #[cfg(target_os = "linux")]
            if state.sharing_keys(key, self.remote.connection.as_ref(), &mut self.usb_share) {
                self.overlay_scrollbar_content.changed();
                return;
            }
            if key.code == KeyCode::F(5)
                && key.modifiers.is_empty()
                && key.kind == KeyEventKind::Press
                && state.probe.status() != ProbeStatus::Checking
            {
                state.probe = UsbProbe::start(self.remote.connection.as_ref());
            }
            let previous = (state.details, state.query.clone());
            if state.key(key) {
                self.mode = Mode::Normal;
            } else if previous.0 != state.details || previous.1 != state.query {
                self.overlay_scrollbar_content.changed();
            }
        }
    }
}

#[cfg(test)]
mod tests;
