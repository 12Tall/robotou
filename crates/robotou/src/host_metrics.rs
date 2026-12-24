//! Live target-host telemetry for the second row of the status bar, its tooltip breakdown,
//! and the upward Host Monitor detail card.

use std::collections::VecDeque;
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;
use robotou_core::hitmap::contains;
use robotou_core::i18n::tr;
use robotou_core::t;
use robotou_remote::ConnectionState;
use robotou_server::metrics::MetricsSampler;
use robotou_server::HostMetrics;
use unicode_width::UnicodeWidthStr;

use crate::app::App;
use crate::modes::Mode;

/// Minimum and maximum polling interval in seconds (`[ui] status_metrics_interval`).
pub const MIN_INTERVAL_SECS: u64 = 1;
pub const MAX_INTERVAL_SECS: u64 = 60;
pub const DEFAULT_INTERVAL_SECS: u64 = 2;
const TREND_HISTORY_CAP: usize = 24;

/// User configuration for status bar telemetry (`[ui] status_metrics*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusMetricsConfig {
    pub enabled: bool,
    pub interval_secs: u64,
    pub cpu: bool,
    pub temperature: bool,
    pub disk: bool,
    pub mem: bool,
    pub io: bool,
    pub net: bool,
    pub battery: bool,
    pub rtt: bool,
}

impl Default for StatusMetricsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_secs: DEFAULT_INTERVAL_SECS,
            cpu: true,
            temperature: true,
            disk: true,
            mem: true,
            io: true,
            net: true,
            battery: true,
            rtt: true,
        }
    }
}

/// One collected telemetry reading for the active workspace's target host.
#[derive(Debug, Clone, PartialEq)]
pub struct TelemetrySnapshot {
    pub metrics: HostMetrics,
    /// Measured RPC RTT for remote hosts; always `None` on local workspaces.
    pub rtt: Option<Duration>,
    /// True when sampled from a remote target host.
    pub remote: bool,
    /// Target host label (`"local"` or the remote destination).
    pub target: String,
    /// When the sample was collected.
    pub collected_at: Instant,
}

/// Whether the active target server advertises `CAN_METRICS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MetricsSupport {
    #[default]
    Unknown,
    Supported,
    HostOnly,
    Unsupported,
}

enum PollOutcome {
    Sample(Box<TelemetrySnapshot>, MetricsSupport),
    Unsupported,
    Unavailable,
}

/// Background telemetry polling state owned by [`App`].
pub struct MetricsPoll {
    pub config: StatusMetricsConfig,
    pub snapshot: Option<TelemetrySnapshot>,
    pub support: MetricsSupport,
    target_key: String,
    workspace_root: std::path::PathBuf,
    link_generation: (u64, u64),
    remote_workers: Vec<std::sync::Weak<()>>,
    asking: Option<(String, Receiver<PollOutcome>)>,
    asked: Option<Instant>,
    local_sampler: Arc<Mutex<Option<MetricsSampler>>>,
    legacy_probe: Option<Instant>,
    addresses_checked: Option<Instant>,
    trend_history: VecDeque<(Option<u8>, Option<u8>)>,
}

impl MetricsPoll {
    // Dropping a receiver cannot interrupt a blocking RPC. Leave room for
    // one replacement while the old connection drains, even across rapid switches.
    fn reserve_remote_worker(&mut self) -> Option<Arc<()>> {
        self.remote_workers.retain(|w| w.strong_count() != 0);
        if self.remote_workers.len() >= 2 {
            return None;
        }
        let worker = Arc::new(());
        self.remote_workers.push(Arc::downgrade(&worker));
        Some(worker)
    }
}

impl Default for MetricsPoll {
    fn default() -> Self {
        Self {
            config: StatusMetricsConfig::default(),
            snapshot: None,
            support: MetricsSupport::Unknown,
            target_key: String::from("local"),
            workspace_root: Default::default(),
            link_generation: (0, 0),
            remote_workers: Vec::new(),
            asking: None,
            asked: None,
            local_sampler: Arc::new(Mutex::new(None)),
            legacy_probe: None,
            addresses_checked: None,
            trend_history: VecDeque::with_capacity(TREND_HISTORY_CAP),
        }
    }
}

/// State of the upward Host Monitor detail card (`Mode::Metrics`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MetricsCardState {
    /// Selected footer action: `0` = Refresh now, `1` = Settings….
    pub selected: usize,
    /// Screen column where the user clicked on the status bar.
    pub anchor: (u16, u16),
}

/// Remote latency quality band for display and coloring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RttQuality {
    Good,
    Fair,
    Poor,
    Degraded,
}

impl RttQuality {
    pub fn from_rtt(rtt: Duration) -> Self {
        let ms = rtt.as_millis();
        if ms < 60 {
            Self::Good
        } else if ms < 200 {
            Self::Fair
        } else {
            Self::Poor
        }
    }

    pub fn color(self) -> Color {
        match self {
            Self::Good => Color::Green,
            Self::Fair => Color::Yellow,
            Self::Poor | Self::Degraded => Color::Red,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Good => tr("good"),
            Self::Fair => tr("fair"),
            Self::Poor => tr("poor"),
            Self::Degraded => tr("degraded"),
        }
    }
}

/// Formats a bytes/sec rate compactly (`0B`, `45K`, `1.2M`, `2.4G`).
pub fn format_rate(bps: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bps < 1024 {
        format!("{bps}B")
    } else if (bps as f64) < MIB {
        let k = bps as f64 / KIB;
        if k >= 10.0 {
            format!("{k:.0}K")
        } else {
            format!("{k:.1}K")
        }
    } else if (bps as f64) < GIB {
        let m = bps as f64 / MIB;
        if m >= 10.0 {
            format!("{m:.0}M")
        } else {
            format!("{m:.1}M")
        }
    } else {
        let g = bps as f64 / GIB;
        format!("{g:.1}G")
    }
}

/// Formats memory used/total compactly for the status bar (`MEM 6.2/16G`, `MEM 512/1024M`).
pub fn format_mem(used: u64, total: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if (total as f64) >= GIB {
        let u = used as f64 / GIB;
        let t = total as f64 / GIB;
        let total_s = if (t - t.round()).abs() < 0.05 {
            format!("{t:.0}")
        } else {
            format!("{t:.1}")
        };
        format!("MEM {u:.1}/{total_s}G")
    } else if (total as f64) >= MIB {
        let u = used as f64 / MIB;
        let t = total as f64 / MIB;
        format!("MEM {u:.0}/{t:.0}M")
    } else if (total as f64) >= KIB {
        let u = used as f64 / KIB;
        let t = total as f64 / KIB;
        format!("MEM {u:.0}/{t:.0}K")
    } else {
        format!("MEM {used}/{total}B")
    }
}

/// Formats memory used/total with units and percent for tooltips and the detail card.
pub fn format_mem_detail(used: u64, total: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let pct = mem_percent(used, total);
    if (total as f64) >= GIB {
        format!(
            "{:.1} GiB / {:.1} GiB ({pct}%)",
            used as f64 / GIB,
            total as f64 / GIB
        )
    } else if (total as f64) >= MIB {
        format!(
            "{:.0} MiB / {:.0} MiB ({pct}%)",
            used as f64 / MIB,
            total as f64 / MIB
        )
    } else {
        format!("{used} B / {total} B ({pct}%)")
    }
}

pub fn mem_percent(used: u64, total: u64) -> u32 {
    if total == 0 {
        return 0;
    }
    ((used as f64 / total as f64) * 100.0)
        .round()
        .clamp(0.0, 100.0) as u32
}

/// Formats uptime seconds concisely (`3d 4h 12m`, `4h 12m`, `12m`, `45s`).
pub fn format_uptime(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h {mins}m")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else if mins > 0 {
        format!("{mins}m")
    } else {
        format!("{secs}s")
    }
}

/// One metric pill segment rendered in Row 2's telemetry cluster.
#[derive(Debug, Clone)]
pub struct MetricSegment {
    /// Lower number = higher priority (kept longer on narrow terminals).
    pub priority: u8,
    pub text: String,
    pub style: Style,
    /// Optional shorter form used when width is tight before dropping segments.
    pub compact: Option<String>,
}

fn temperature(m: &HostMetrics) -> Option<i32> {
    m.cpu_temp_c
        .filter(|t| (-40.0..=150.0).contains(t))
        .map(|t| t.round() as i32)
}

fn disk_usage(m: &HostMetrics) -> Option<(u32, robotou_server::DiskSpace)> {
    let d = m.workspace_disk?;
    (d.total > 0 && d.used <= d.total && d.available <= d.total - d.used)
        .then(|| (mem_percent(d.used, d.total), d))
}

fn disk_detail(pct: u32, d: robotou_server::DiskSpace) -> String {
    format!(
        "{pct}% · {}/{} · {} {}",
        format_rate(d.used),
        format_rate(d.total),
        format_rate(d.available),
        tr("available")
    )
}

fn reading_style(base: Style, value: i32, warning: i32, high: i32) -> Style {
    if value >= high {
        base.fg(Color::Red).add_modifier(Modifier::BOLD)
    } else if value >= warning {
        base.fg(Color::Yellow)
    } else {
        base
    }
}

impl App {
    fn metrics_link(&self) -> Option<Arc<robotou_remote::HostLink>> {
        self.remote
            .workspace
            .as_ref()?
            .host_link()
            .or_else(|| self.remote.connection.as_ref().and_then(|c| c.link()))
    }

    // A replacement SSH link can have the same destination, root and generation.
    fn metrics_target(
        &self,
        link: Option<&robotou_remote::HostLink>,
    ) -> (String, bool, (u64, u64)) {
        if let Some(ws) = &self.remote.workspace {
            let identity = link.map_or_else(
                || {
                    (
                        0,
                        self.remote
                            .connection
                            .as_ref()
                            .map_or(0, |c| c.generation()),
                    )
                },
                |l| (l.instance_id(), l.generation()),
            );
            (ws.destination.clone(), true, identity)
        } else {
            (String::from("local"), false, (0, 0))
        }
    }

    /// Whether the active remote connection is degraded or not connected.
    pub(crate) fn remote_connection_degraded(&self) -> bool {
        if self.remote.workspace.is_none() {
            return false;
        }
        !self
            .remote
            .connection
            .as_ref()
            .is_some_and(|c| matches!(c.state(), ConnectionState::Connected(_)))
    }

    /// Current remote latency quality band, including [`RttQuality::Degraded`] when the
    /// remote connection is offline or reconnecting.
    pub(crate) fn remote_rtt_quality(&self, rtt: Option<Duration>) -> Option<RttQuality> {
        if self.remote_connection_degraded() {
            Some(RttQuality::Degraded)
        } else {
            rtt.map(RttQuality::from_rtt)
        }
    }

    /// Applies updated `[ui] status_metrics*` configuration live.
    pub(crate) fn apply_status_metrics_config(&mut self, config: StatusMetricsConfig) {
        let changed = self.metrics.config != config;
        self.metrics.config = config;
        if !config.enabled {
            self.metrics.asking = None;
            self.metrics.asked = None;
            self.metrics.snapshot = None;
            self.metrics.trend_history.clear();
        } else if changed {
            self.metrics.asked = None;
        }
        if changed {
            self.metrics.legacy_probe = None;
            self.metrics.addresses_checked = None;
            self.metrics.support = MetricsSupport::Unknown;
            self.redraw = true;
        }
    }

    /// Forces an immediate background telemetry refresh on the next tick.
    pub(crate) fn refresh_host_metrics(&mut self) {
        self.metrics.asked = None;
        self.metrics.legacy_probe = None;
        self.metrics.support = MetricsSupport::Unknown;
        self.redraw = true;
    }

    /// Polls target-host telemetry without blocking the UI thread.
    /// Returns `true` when telemetry state changed and the screen should redraw.
    pub(crate) fn poll_host_metrics(&mut self) -> bool {
        let link = self.metrics_link();
        let (target_key, is_remote, generation) = self.metrics_target(link.as_deref());
        let root = self.remote.workspace.as_ref().map_or_else(
            || self.files_root(),
            |ws| std::path::PathBuf::from(&ws.root),
        );
        let mut dirty = false;

        if self.metrics.target_key != target_key
            || self.metrics.workspace_root != root
            || self
                .metrics
                .snapshot
                .as_ref()
                .is_some_and(|s| s.remote != is_remote)
            || (is_remote && self.metrics.link_generation != generation)
        {
            self.metrics.target_key = target_key.clone();
            self.metrics.workspace_root.clone_from(&root);
            self.metrics.link_generation = generation;
            self.metrics.snapshot = None;
            self.metrics.legacy_probe = None;
            self.metrics.addresses_checked = None;
            self.metrics.support = MetricsSupport::Unknown;
            self.metrics.asking = None;
            self.metrics.asked = None;
            self.metrics.trend_history.clear();
            dirty = true;
        }

        if !self.metrics.config.enabled {
            self.metrics.asking = None;
            return dirty;
        }

        // Do not present an old temperature or disk reading as live after missed polls.
        let max_age = Duration::from_secs(
            self.metrics
                .config
                .interval_secs
                .clamp(MIN_INTERVAL_SECS, MAX_INTERVAL_SECS)
                * 3,
        );
        if self
            .metrics
            .snapshot
            .as_ref()
            .is_some_and(|s| s.collected_at.elapsed() > max_age)
        {
            self.metrics.snapshot = None;
            self.metrics.trend_history.clear();
            dirty = true;
        }

        if let Some((asked_for, rx)) = &self.metrics.asking {
            match rx.try_recv() {
                Ok(outcome) => {
                    let matches_target = *asked_for == target_key;
                    self.metrics.asking = None;
                    if matches_target {
                        match outcome {
                            PollOutcome::Sample(mut snap, support) => {
                                if snap.remote && snap.metrics.network_addresses.is_none() {
                                    snap.metrics.network_addresses = self
                                        .metrics
                                        .snapshot
                                        .as_mut()
                                        .and_then(|s| s.metrics.network_addresses.take());
                                }
                                self.metrics.support = support;
                                push_trend_sample(&mut self.metrics.trend_history, &snap.metrics);
                                self.metrics.snapshot = Some(*snap);
                                dirty = true;
                            }
                            PollOutcome::Unsupported => {
                                self.metrics.legacy_probe = Some(Instant::now());
                                self.metrics.trend_history.clear();
                                if self.metrics.support != MetricsSupport::Unsupported
                                    || self.metrics.snapshot.is_some()
                                {
                                    self.metrics.support = MetricsSupport::Unsupported;
                                    self.metrics.snapshot = None;
                                    dirty = true;
                                }
                            }
                            PollOutcome::Unavailable => {}
                        }
                    }
                    return dirty;
                }
                // A dropped receiver does not cancel the worker. Keep at most one
                // outstanding sample until it finishes or the link generation changes.
                Err(TryRecvError::Empty) => return dirty,
                Err(TryRecvError::Disconnected) => self.metrics.asking = None,
            }
        }

        if is_remote
            && self.metrics.support == MetricsSupport::Unsupported
            && self
                .metrics
                .legacy_probe
                .is_some_and(|at| at.elapsed() < Duration::from_secs(15))
        {
            return dirty;
        }

        let interval = Duration::from_secs(
            self.metrics
                .config
                .interval_secs
                .clamp(MIN_INTERVAL_SECS, MAX_INTERVAL_SECS),
        );
        if self.metrics.asked.is_some_and(|at| at.elapsed() < interval) {
            return dirty;
        }

        if is_remote {
            let Some(client) = link.and_then(|l| l.connected()) else {
                return dirty;
            };
            let Some(worker) = self.metrics.reserve_remote_worker() else {
                return dirty;
            };
            self.metrics.asked = Some(Instant::now());
            let (tx, rx) = channel();
            let dest = target_key.clone();
            let native = client.can(robotou_server::proto::CAN_WORKSPACE_METRICS);
            let config = self.metrics.config;
            let legacy = !client.can(robotou_server::proto::CAN_WORKSPACE_METRICS_V2);
            let probe = legacy
                && (config.disk || config.temperature)
                && self
                    .metrics
                    .legacy_probe
                    .is_none_or(|at| at.elapsed() >= Duration::from_secs(15));
            if probe {
                self.metrics.legacy_probe = Some(Instant::now());
            }
            let known = (cfg!(target_os = "linux")
                && client.can(robotou_server::proto::CAN_NETWORK_ADDRESSES)
                && self
                    .metrics
                    .addresses_checked
                    .is_none_or(|last| last.elapsed() >= Duration::from_secs(60)))
            .then(|| {
                self.metrics.addresses_checked = Some(Instant::now());
                self.metrics
                    .snapshot
                    .as_ref()
                    .map_or(0, |s| s.metrics.address_version())
            });
            let cached = self
                .metrics
                .snapshot
                .as_ref()
                .map(|s| (s.metrics.workspace_disk, s.metrics.cpu_temp_c));
            std::thread::spawn(move || {
                let _worker = worker;
                let started = Instant::now();
                let reading = client.workspace_metrics_since(root.to_str(), known);
                let outcome = match reading {
                    Err(_) => PollOutcome::Unavailable,
                    Ok(reading) => {
                        let has_counters = reading.is_some();
                        let (mut metrics, rtt) = reading.unwrap_or_default();
                        let mut support = if native {
                            MetricsSupport::Supported
                        } else {
                            MetricsSupport::HostOnly
                        };
                        // Some earlier servers know the RPC but report only a subset of
                        // Linux CPU sensors. Never replace a successful native reading.
                        if legacy
                            && ((config.disk && metrics.workspace_disk.is_none())
                                || (config.temperature && metrics.cpu_temp_c.is_none()))
                        {
                            let fields = if probe {
                                root.to_str()
                                    .and_then(|path| client.legacy_linux_readings(path))
                            } else {
                                cached
                            };
                            if let Some((disk, temp)) = fields {
                                metrics.workspace_disk = metrics.workspace_disk.or(disk);
                                metrics.cpu_temp_c = metrics.cpu_temp_c.or(temp);
                                if metrics.workspace_disk.is_some() {
                                    support = MetricsSupport::Supported;
                                }
                            }
                        }
                        if !has_counters
                            && metrics.workspace_disk.is_none()
                            && metrics.cpu_temp_c.is_none()
                        {
                            PollOutcome::Unsupported
                        } else {
                            PollOutcome::Sample(
                                Box::new(TelemetrySnapshot {
                                    metrics,
                                    rtt: Some(if has_counters { rtt } else { started.elapsed() }),
                                    remote: true,
                                    target: dest,
                                    collected_at: Instant::now(),
                                }),
                                support,
                            )
                        }
                    }
                };
                let _ = tx.send(outcome);
            });
            self.metrics.asking = Some((target_key, rx));
        } else {
            let client = self
                .local_link
                .as_ref()
                .and_then(|link| link.connected())
                // Older local daemons omit CPU temperature. Sample locally instead.
                .filter(|c| c.can(robotou_server::proto::CAN_WORKSPACE_METRICS));
            self.metrics.asked = Some(Instant::now());
            let sampler = Arc::clone(&self.metrics.local_sampler);
            let (tx, rx) = channel();
            std::thread::spawn(move || {
                let mut sampled = client
                    .and_then(|c| c.metrics().ok().flatten().map(|(m, _)| m))
                    .unwrap_or_else(|| {
                        let mut guard = sampler.lock().unwrap_or_else(|e| e.into_inner());
                        let fresh = guard.is_none();
                        let s = guard.get_or_insert_with(MetricsSampler::new);
                        if fresh {
                            // One short baseline delay on the background worker so the very first
                            // sample already includes CPU and I/O deltas without blocking the UI.
                            std::thread::sleep(Duration::from_millis(60));
                        }
                        s.sample()
                    });
                sampled.workspace_disk = robotou_server::metrics::disk_space(&root);
                let _ = tx.send(PollOutcome::Sample(
                    Box::new(TelemetrySnapshot {
                        metrics: sampled,
                        rtt: None,
                        remote: false,
                        target: String::from("local"),
                        collected_at: Instant::now(),
                    }),
                    MetricsSupport::Supported,
                ));
            });
            self.metrics.asking = Some((target_key, rx));
        }

        dirty
    }

    /// Builds ordered metric segments for Row 2 right side according to settings and workspace mode.
    pub(crate) fn status_metric_segments(&self, base: Style) -> Vec<MetricSegment> {
        let cfg = self.metrics.config;
        if !cfg.enabled {
            return Vec::new();
        }
        let is_remote = self.remote.workspace.is_some();
        let snap = self
            .metrics
            .snapshot
            .as_ref()
            .filter(|s| s.remote == is_remote);

        let mut segments = Vec::new();

        if is_remote && snap.is_none() {
            for (enabled, text) in [(cfg.temperature, "♨ —°C"), (cfg.disk, "▤ —%")] {
                if enabled {
                    segments.push(MetricSegment {
                        priority: 2,
                        text: text.into(),
                        style: base.fg(Color::Gray),
                        compact: None,
                    });
                }
            }
            if self.metrics.support == MetricsSupport::Unsupported {
                return segments;
            }
        }

        if let Some(snap) = snap {
            let m = &snap.metrics;
            if cfg.cpu {
                if let Some(pct) = m.cpu_percent {
                    let rounded = pct.clamp(0.0, 100.0).round() as u32;
                    let style = if pct >= 90.0 {
                        base.fg(Color::Red).add_modifier(Modifier::BOLD)
                    } else if pct >= 75.0 {
                        base.fg(Color::Yellow).add_modifier(Modifier::BOLD)
                    } else {
                        base.fg(Color::Green)
                    };
                    segments.push(MetricSegment {
                        priority: 1,
                        text: format!("CPU {rounded}%"),
                        style,
                        compact: None,
                    });
                }
            }

            if cfg.temperature {
                let temp = temperature(m);
                let value = temp.map_or_else(|| "—".into(), |t| t.to_string());
                segments.push(MetricSegment {
                    priority: 2,
                    text: format!("♨ {value}°C"),
                    style: temp.map_or(base.fg(Color::Gray), |t| reading_style(base, t, 85, 95)),
                    compact: Some(format!("♨ {value}°")),
                });
            }
            if cfg.mem {
                if let (Some(used), Some(total)) = (m.mem_used_bytes, m.mem_total_bytes) {
                    if total > 0 {
                        let pct = mem_percent(used, total);
                        let style = if pct >= 90 {
                            base.fg(Color::Red).add_modifier(Modifier::BOLD)
                        } else if pct >= 80 {
                            base.fg(Color::Yellow)
                        } else {
                            base.fg(Color::White)
                        };
                        segments.push(MetricSegment {
                            priority: 3,
                            text: format_mem(used, total),
                            style,
                            compact: Some(format!("MEM {pct}%")),
                        });
                    }
                }
            }

            if cfg.disk {
                let disk = disk_usage(m).map(|(pct, _)| pct);
                let value = disk.map_or_else(|| "—".into(), |d| d.to_string());
                segments.push(MetricSegment {
                    priority: 2,
                    text: format!("▤ {} {value}%", tr("Disk")),
                    style: disk.map_or(base.fg(Color::Gray), |pct| {
                        reading_style(base, pct as i32, 90, 95)
                    }),
                    compact: Some(format!("▤ {value}%")),
                });
            }
            if cfg.io && (m.disk_read_bps.is_some() || m.disk_write_bps.is_some()) {
                let r = format_rate(m.disk_read_bps.unwrap_or(0));
                let w = format_rate(m.disk_write_bps.unwrap_or(0));
                segments.push(MetricSegment {
                    priority: 8,
                    text: format!("R {r} W {w}"),
                    style: base.fg(Color::Gray),
                    compact: None,
                });
            }

            if cfg.net && (m.net_rx_bps.is_some() || m.net_tx_bps.is_some()) {
                let rx = format_rate(m.net_rx_bps.unwrap_or(0));
                let tx = format_rate(m.net_tx_bps.unwrap_or(0));
                segments.push(MetricSegment {
                    priority: 7,
                    text: format!("↓{rx} ↑{tx}"),
                    style: base.fg(Color::Cyan),
                    compact: None,
                });
            }
        }

        // Remote connection latency & quality: ONLY shown on remote workspaces; hidden on local.
        if is_remote && cfg.rtt {
            let rtt = snap.and_then(|s| s.rtt);
            if let Some(quality) = self.remote_rtt_quality(rtt) {
                let mut style = base.fg(quality.color());
                if matches!(quality, RttQuality::Poor | RttQuality::Degraded) {
                    style = style.add_modifier(Modifier::BOLD);
                }
                let text = match quality {
                    RttQuality::Degraded => format!("● {}", tr("offline")),
                    _ => format!("● RTT {}ms", rtt.unwrap_or_default().as_millis()),
                };
                segments.push(MetricSegment {
                    priority: 3,
                    text,
                    style,
                    compact: None,
                });
            }
        }

        // Battery: auto-hidden when battery_percent is None.
        if let Some(snap) = snap {
            if cfg.battery {
                if let Some(pct) = snap.metrics.battery_percent {
                    let charging = snap.metrics.battery_charging == Some(true);
                    let bolt = if charging { "⚡" } else { "" };
                    let style = if !charging && pct <= 15 {
                        base.fg(Color::Red).add_modifier(Modifier::BOLD)
                    } else if !charging && pct <= 30 {
                        base.fg(Color::Yellow)
                    } else if charging {
                        base.fg(Color::Green)
                    } else {
                        base.fg(Color::White)
                    };
                    segments.push(MetricSegment {
                        priority: 4,
                        text: format!("BAT {pct}%{bolt}"),
                        style,
                        compact: None,
                    });
                }
            }
        }

        segments
    }

    fn missing_reading(&self, temp: bool) -> &'static str {
        if self.remote.workspace.is_some()
            && matches!(
                self.metrics.support,
                MetricsSupport::HostOnly | MetricsSupport::Unsupported
            )
        {
            tr("Update robotou-server and reconnect")
        } else if temp {
            tr("No readable CPU sensor")
        } else {
            tr("Check workspace access or retry")
        }
    }

    fn server_diagnostic(&self) -> String {
        let Some(client) = self.metrics_link().and_then(|l| l.connected()) else {
            return tr("offline").into();
        };
        let hello = client.welcome();
        let version = hello
            .server
            .chars()
            .take(40)
            .filter(|c| c.is_ascii_alphanumeric() || ".+-".contains(*c))
            .collect::<String>();
        let status = if client.can(robotou_server::proto::CAN_WORKSPACE_METRICS_V2) {
            tr("Workspace metrics")
        } else if client.can(robotou_server::proto::CAN_WORKSPACE_METRICS) {
            tr("Legacy metrics")
        } else {
            tr("Fallback probe")
        };
        format!(
            "{} · {} {} · {status}",
            if version.is_empty() { "—" } else { &version },
            tr("Protocol"),
            hello.version
        )
    }

    /// Detailed multi-line tooltip for `StatusItem::Metrics`.
    pub(crate) fn metrics_tooltip_lines(&self) -> Vec<String> {
        let is_remote = self.remote.workspace.is_some();
        let snap = self
            .metrics
            .snapshot
            .as_ref()
            .filter(|s| s.remote == is_remote);

        let host_label = self.metrics_host_title(snap);
        let mut lines = vec![host_label];
        if is_remote {
            lines.push(format!("robotou-server · {}", self.server_diagnostic()));
        }

        if is_remote && self.metrics.support == MetricsSupport::Unsupported {
            lines.push(tr("Host telemetry unavailable on this server").to_string());
            lines.push(self.missing_reading(false).into());
        } else if let Some(snap) = snap {
            let m = &snap.metrics;
            if let Some(pct) = m.cpu_percent {
                let mut cpu = format!("CPU: {:.0}%", pct.clamp(0.0, 100.0));
                if let Some(cores) = m.cpu_cores {
                    cpu.push_str(&format!(" · {}", t!("{n} cores", n = cores)));
                }
                if let Some([l1, l5, l15]) = m.load_avg {
                    cpu.push_str(&format!(" · {} {l1:.2} {l5:.2} {l15:.2}", tr("load")));
                }
                lines.push(cpu);
            }
            if let Some(t) = temperature(m) {
                lines.push(format!("{}: {t}°C", tr("CPU temp")));
            } else {
                lines.push(format!(
                    "{}: {}",
                    tr("CPU temp"),
                    self.missing_reading(true)
                ));
            }
            if let Some((pct, disk)) = disk_usage(m) {
                lines.push(format!(
                    "{}: {}",
                    tr("Workspace disk"),
                    disk_detail(pct, disk)
                ));
            } else {
                lines.push(format!(
                    "{}: {}",
                    tr("Workspace disk"),
                    self.missing_reading(false)
                ));
            }
            if let (Some(used), Some(total)) = (m.mem_used_bytes, m.mem_total_bytes) {
                if total > 0 {
                    lines.push(format!("MEM: {}", format_mem_detail(used, total)));
                }
            }
            if m.disk_read_bps.is_some() || m.disk_write_bps.is_some() {
                lines.push(format!(
                    "{}: R {}/s · W {}/s",
                    tr("Disk"),
                    format_rate(m.disk_read_bps.unwrap_or(0)),
                    format_rate(m.disk_write_bps.unwrap_or(0)),
                ));
            }
            if m.net_rx_bps.is_some() || m.net_tx_bps.is_some() {
                lines.push(format!(
                    "{}: ↓{}/s · ↑{}/s",
                    tr("Net"),
                    format_rate(m.net_rx_bps.unwrap_or(0)),
                    format_rate(m.net_tx_bps.unwrap_or(0)),
                ));
            }
            if let Some(pct) = m.battery_percent {
                let state = match m.battery_charging {
                    Some(true) => format!(" ({})", tr("charging")),
                    Some(false) => format!(" ({})", tr("on battery")),
                    None => String::new(),
                };
                lines.push(format!("{}: {pct}%{state}", tr("Battery")));
            }
            if is_remote {
                if let Some(q) = self.remote_rtt_quality(snap.rtt) {
                    if q == RttQuality::Degraded {
                        lines.push(format!("RTT: {} ({})", tr("offline"), q.label()));
                    } else if let Some(rtt) = snap.rtt {
                        lines.push(format!("RTT: {}ms ({})", rtt.as_millis(), q.label()));
                    }
                }
            }
        } else if is_remote && self.remote_connection_degraded() {
            lines.push(format!(
                "RTT: {} ({})",
                tr("offline"),
                RttQuality::Degraded.label()
            ));
        } else {
            lines.push(tr("Collecting host telemetry…").to_string());
        }

        lines.push(tr("Click opens host monitor card").to_string());
        lines
    }

    pub(crate) fn metrics_host_title(&self, snap: Option<&TelemetrySnapshot>) -> String {
        let base = if let Some(ws) = &self.remote.workspace {
            match snap.and_then(|s| s.metrics.hostname.as_deref()) {
                Some(host) if host != ws.destination => format!("{} ({host})", ws.destination),
                _ => ws.destination.clone(),
            }
        } else {
            match snap.and_then(|s| s.metrics.hostname.as_deref()) {
                Some(host) => format!("{} ({host})", tr("local")),
                None => tr("local").to_string(),
            }
        };
        let mut header = format!("{}: {base}", tr("Host"));
        if let Some(up) = snap.and_then(|s| s.metrics.uptime_secs) {
            header.push_str(&format!(" · {} {}", tr("up"), format_uptime(up)));
        }
        header
    }

    /// Opens the upward Host Monitor detail card anchored above the status bar.
    pub(crate) fn open_metrics_card(&mut self, anchor: (u16, u16)) {
        self.mode = Mode::Metrics(MetricsCardState {
            selected: 0,
            anchor,
        });
    }

    /// Keyboard handling for the Host Monitor detail card.
    pub(crate) fn handle_metrics_card_key(&mut self, key: KeyEvent) {
        let Mode::Metrics(mut state) = std::mem::take(&mut self.mode) else {
            return;
        };
        match key.code {
            KeyCode::Esc => {}
            KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::Up | KeyCode::Down => {
                state.selected = 1 - (state.selected % 2);
                self.mode = Mode::Metrics(state);
            }
            KeyCode::F(5) => {
                self.refresh_host_metrics();
                self.mode = Mode::Metrics(MetricsCardState {
                    selected: 0,
                    ..state
                });
            }
            KeyCode::Char('s') => {
                self.run_command("settings.show", vec!["ui.status_metrics".into()]);
            }
            KeyCode::Enter => {
                if state.selected == 0 {
                    self.refresh_host_metrics();
                    self.mode = Mode::Metrics(state);
                } else {
                    self.run_command("settings.show", vec!["ui.status_metrics".into()]);
                }
            }
            _ => {
                self.mode = Mode::Metrics(state);
            }
        }
    }

    /// Mouse handling for the Host Monitor detail card.
    pub(crate) fn handle_metrics_card_mouse(&mut self, ev: MouseEvent) {
        if ev.kind != MouseEventKind::Down(MouseButton::Left) {
            return;
        }
        let Mode::Metrics(state) = self.mode else {
            return;
        };
        let layout = card_layout(self.screen, self, &state);
        if contains(layout.refresh_btn, ev.column, ev.row) {
            self.refresh_host_metrics();
            self.mode = Mode::Metrics(MetricsCardState {
                selected: 0,
                ..state
            });
        } else if contains(layout.settings_btn, ev.column, ev.row) {
            self.mode = Mode::Normal;
            self.run_command("settings.show", vec!["ui.status_metrics".into()]);
        } else if !contains(layout.area, ev.column, ev.row) {
            self.mode = Mode::Normal;
        }
    }

    /// Test helper: injects a deterministic telemetry snapshot.
    #[cfg(test)]
    pub(crate) fn set_metrics_snapshot_for_test(&mut self, snapshot: TelemetrySnapshot) {
        self.metrics.target_key = if snapshot.remote {
            snapshot.target.clone()
        } else {
            String::from("local")
        };
        self.metrics.support = MetricsSupport::Supported;
        push_trend_sample(&mut self.metrics.trend_history, &snapshot.metrics);
        self.metrics.snapshot = Some(snapshot);
        self.metrics.asked = Some(Instant::now());
    }

    /// Test helper: marks the current target server as not supporting `CAN_METRICS`.
    #[cfg(test)]
    pub(crate) fn set_metrics_unsupported_for_test(&mut self) {
        let (target_key, _, generation) = self.metrics_target(self.metrics_link().as_deref());
        self.metrics.target_key = target_key;
        self.metrics.link_generation = generation;
        self.metrics.support = MetricsSupport::Unsupported;
        self.metrics.snapshot = None;
        self.metrics.trend_history.clear();
        self.metrics.asked = Some(Instant::now());
    }
}

fn push_trend_sample(history: &mut VecDeque<(Option<u8>, Option<u8>)>, metrics: &HostMetrics) {
    let cpu = metrics
        .cpu_percent
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(0.0, 100.0).round() as u8);
    let mem = match (metrics.mem_used_bytes, metrics.mem_total_bytes) {
        (Some(used), Some(total)) if total > 0 => Some(mem_percent(used, total).min(100) as u8),
        _ => None,
    };
    if history.len() >= TREND_HISTORY_CAP {
        history.pop_front();
    }
    history.push_back((cpu, mem));
}

fn format_trend_row(
    history: &VecDeque<(Option<u8>, Option<u8>)>,
    select_mem: bool,
    max_bars: usize,
    base: Style,
) -> Option<(String, Style)> {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    if max_bars < 4 {
        return None;
    }
    let skip = history.len().saturating_sub(max_bars);
    let mut min_v = u8::MAX;
    let mut max_v = 0u8;
    let mut last_v = None;
    let mut valid_count = 0usize;
    let mut spark = String::with_capacity(max_bars);

    for &(cpu, mem) in history.iter().skip(skip) {
        let val = if select_mem { mem } else { cpu };
        match val {
            Some(v) => {
                valid_count += 1;
                min_v = min_v.min(v);
                max_v = max_v.max(v);
                last_v = Some(v);
                let idx = ((v as usize) * (BARS.len() - 1) + 50) / 100;
                spark.push(BARS[idx.min(BARS.len() - 1)]);
            }
            None => spark.push('·'),
        }
    }

    if valid_count < 2 {
        return None;
    }

    let style = match last_v.unwrap_or(0) {
        v if v >= 90 => base.fg(Color::Red).add_modifier(Modifier::BOLD),
        v if v >= 75 => base.fg(Color::Yellow),
        _ if select_mem => base.fg(Color::Cyan),
        _ => base.fg(Color::Green),
    };
    Some((format!("{spark} {min_v}–{max_v}%"), style))
}

pub(crate) struct CardLayout {
    pub area: Rect,
    pub refresh_btn: Rect,
    pub settings_btn: Rect,
    rows: Vec<Line<'static>>,
}

pub(crate) fn card_layout(screen: Rect, app: &App, state: &MetricsCardState) -> CardLayout {
    let is_remote = app.remote.workspace.is_some();
    let snap = app
        .metrics
        .snapshot
        .as_ref()
        .filter(|s| s.remote == is_remote);

    let bg = Style::default().fg(Color::White).bg(Color::Black);
    let label_style = Style::default().fg(Color::Gray).bg(Color::Black);
    let header_style = Style::default()
        .fg(Color::Cyan)
        .bg(Color::Black)
        .add_modifier(Modifier::BOLD);

    let mut rows: Vec<Line<'static>> = Vec::new();
    rows.push(Line::from(Span::styled(
        format!(" {}", app.metrics_host_title(snap)),
        header_style,
    )));

    let label_width = tr("Workspace disk").width().max(9);
    let kv = |key: &str, val: String, val_style: Style| -> Line<'static> {
        let pad = " ".repeat(label_width.saturating_sub(key.width()));
        Line::from(vec![
            Span::styled(format!(" {key}{pad} "), label_style),
            Span::styled(val, val_style),
        ])
    };

    if is_remote {
        rows.push(kv("Server", app.server_diagnostic(), label_style));
    }
    if is_remote && app.metrics.support == MetricsSupport::Unsupported {
        rows.push(Line::from(Span::styled(
            format!(" {}", tr("Host telemetry unavailable on this server")),
            label_style,
        )));
        rows.push(Line::from(format!(" {}", app.missing_reading(false))));
    } else if let Some(snap) = snap {
        let m = &snap.metrics;
        let cpu_val = match m.cpu_percent {
            Some(pct) => {
                let mut s = format!("{:.0}%", pct.clamp(0.0, 100.0));
                if let Some(cores) = m.cpu_cores {
                    s.push_str(&format!(" · {}", t!("{n} cores", n = cores)));
                }
                if let Some([l1, l5, l15]) = m.load_avg {
                    s.push_str(&format!(" · {} {l1:.2} {l5:.2} {l15:.2}", tr("load")));
                }
                let style = if pct >= 90.0 {
                    bg.fg(Color::Red).add_modifier(Modifier::BOLD)
                } else if pct >= 75.0 {
                    bg.fg(Color::Yellow).add_modifier(Modifier::BOLD)
                } else {
                    bg.fg(Color::Green)
                };
                (s, style)
            }
            None => ("—".into(), label_style),
        };
        rows.push(kv("CPU", cpu_val.0, cpu_val.1));

        let (temp, style) = temperature(m).map_or_else(
            || (app.missing_reading(true).into(), label_style),
            |t| (format!("{t}°C"), reading_style(bg, t, 85, 95)),
        );
        rows.push(kv(tr("CPU temp"), temp, style));
        let (disk, style) = disk_usage(m).map_or_else(
            || (app.missing_reading(false).into(), label_style),
            |(pct, d)| (disk_detail(pct, d), reading_style(bg, pct as i32, 90, 95)),
        );
        rows.push(kv(tr("Workspace disk"), disk, style));

        let mem_val = match (m.mem_used_bytes, m.mem_total_bytes) {
            (Some(used), Some(total)) if total > 0 => {
                let pct = mem_percent(used, total);
                let style = if pct >= 90 {
                    bg.fg(Color::Red).add_modifier(Modifier::BOLD)
                } else if pct >= 80 {
                    bg.fg(Color::Yellow)
                } else {
                    bg
                };
                (format_mem_detail(used, total), style)
            }
            _ => ("—".into(), label_style),
        };
        rows.push(kv(tr("Memory"), mem_val.0, mem_val.1));

        let io_val = if m.disk_read_bps.is_some() || m.disk_write_bps.is_some() {
            format!(
                "R {}/s · W {}/s",
                format_rate(m.disk_read_bps.unwrap_or(0)),
                format_rate(m.disk_write_bps.unwrap_or(0)),
            )
        } else {
            "—".into()
        };
        rows.push(kv(tr("Disk I/O"), io_val, bg));

        let net_val = if m.net_rx_bps.is_some() || m.net_tx_bps.is_some() {
            format!(
                "↓{}/s · ↑{}/s",
                format_rate(m.net_rx_bps.unwrap_or(0)),
                format_rate(m.net_tx_bps.unwrap_or(0)),
            )
        } else {
            "—".into()
        };
        rows.push(kv(tr("Network"), net_val, bg.fg(Color::Cyan)));

        if let Some(pct) = m.battery_percent {
            let charging = m.battery_charging == Some(true);
            let state_text = match m.battery_charging {
                Some(true) => format!(" ({})", tr("charging")),
                Some(false) => format!(" ({})", tr("on battery")),
                None => String::new(),
            };
            let style = if !charging && pct <= 15 {
                bg.fg(Color::Red).add_modifier(Modifier::BOLD)
            } else if charging {
                bg.fg(Color::Green)
            } else {
                bg
            };
            rows.push(kv(tr("Battery"), format!("{pct}%{state_text}"), style));
        }

        if is_remote {
            let (lat_val, lat_style) = match app.remote_rtt_quality(snap.rtt) {
                Some(RttQuality::Degraded) => (
                    format!("● {} ({})", tr("offline"), RttQuality::Degraded.label()),
                    bg.fg(RttQuality::Degraded.color())
                        .add_modifier(Modifier::BOLD),
                ),
                Some(q) => {
                    let mut st = bg.fg(q.color());
                    if matches!(q, RttQuality::Poor) {
                        st = st.add_modifier(Modifier::BOLD);
                    }
                    let ms = snap.rtt.unwrap_or_default().as_millis();
                    (format!("● {ms}ms ({})", q.label()), st)
                }
                None => ("—".into(), label_style),
            };
            rows.push(kv(tr("Latency"), lat_val, lat_style));
        }

        // Keep room for borders, footer and status bar even on short displays.
        if rows.len() + 8 <= usize::from(screen.height) {
            for (enabled, memory, label) in [
                (app.metrics.config.cpu, false, tr("CPU trend")),
                (app.metrics.config.mem, true, tr("Memory trend")),
            ] {
                let bars = usize::from(screen.width)
                    .saturating_sub(label_width.max(label.width()) + 15)
                    .min(TREND_HISTORY_CAP);
                if enabled {
                    if let Some((value, style)) =
                        format_trend_row(&app.metrics.trend_history, memory, bars, bg)
                    {
                        rows.push(kv(label, value, style));
                    }
                }
            }
        }
    } else if is_remote && app.remote_connection_degraded() {
        rows.push(kv(
            tr("Latency"),
            format!("● {} ({})", tr("offline"), RttQuality::Degraded.label()),
            bg.fg(RttQuality::Degraded.color())
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        rows.push(Line::from(Span::styled(
            format!(" {}", tr("Collecting host telemetry…")),
            label_style,
        )));
    }

    let refresh_label = format!(" [ {} ] ", tr("Refresh now"));
    let settings_label = format!(" [ {} ] ", tr("Settings…"));
    let btn_sel = Style::default()
        .fg(Color::Black)
        .bg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let btn_norm = Style::default().fg(Color::Cyan).bg(Color::Black);
    let refresh_style = if state.selected == 0 {
        btn_sel
    } else {
        btn_norm
    };
    let settings_style = if state.selected == 1 {
        btn_sel
    } else {
        btn_norm
    };

    rows.push(Line::raw(""));
    rows.push(Line::from(vec![
        Span::styled(" ", bg),
        Span::styled(refresh_label.clone(), refresh_style),
        Span::styled("  ", bg),
        Span::styled(settings_label.clone(), settings_style),
    ]));

    // Keep the visible footer aligned with its mouse targets on short screens.
    let capacity = screen.height.saturating_sub(2) as usize;
    if rows.len() > capacity && capacity > 0 {
        let footer = rows.pop().unwrap();
        rows.truncate(capacity - 1);
        rows.push(footer);
    }
    let content_width = rows
        .iter()
        .map(Line::width)
        .max()
        .unwrap_or(28)
        .max(tr("Host monitor").width() + 4);
    let width = ((content_width + 3) as u16).min(screen.width);
    let height = ((rows.len() + 2) as u16).min(screen.height);

    let status_top = crate::ui::regions(screen, app.hint_row()).status.y;
    let y = status_top.saturating_sub(height);
    let right_x = screen.right().saturating_sub(width);
    // Anchor near the clicked column when possible, clamped inside the screen and biased right.
    let x = if state.anchor.0 > 0 {
        state
            .anchor
            .0
            .saturating_sub(width / 2)
            .min(right_x)
            .max(screen.x)
    } else {
        right_x
    };
    let area = Rect::new(x, y, width, height);

    let btn_y = area.y + area.height.saturating_sub(2);
    let inner_x = area.x.saturating_add(1);
    let refresh_x = inner_x.saturating_add(1);
    let refresh_w = (refresh_label.width() as u16).min(area.right().saturating_sub(refresh_x));
    let settings_x = refresh_x.saturating_add(refresh_w).saturating_add(2);
    let settings_w = (settings_label.width() as u16).min(area.right().saturating_sub(settings_x));

    let refresh_btn = if area.height >= 3 && refresh_w > 0 {
        Rect::new(refresh_x, btn_y, refresh_w, 1)
    } else {
        Rect::default()
    };
    let settings_btn = if area.height >= 3 && settings_w > 0 {
        Rect::new(settings_x, btn_y, settings_w, 1)
    } else {
        Rect::default()
    };

    CardLayout {
        area,
        refresh_btn,
        settings_btn,
        rows,
    }
}

/// Renders the upward Host Monitor detail card above the status bar.
pub fn render_card(frame: &mut Frame, screen: Rect, app: &App, state: &MetricsCardState) {
    let layout = card_layout(screen, app, state);
    if layout.area.width < 3 || layout.area.height < 3 {
        return;
    }
    let bg = Style::default().fg(Color::White).bg(Color::Black);
    let border = Style::default().fg(Color::Cyan).bg(Color::Black);
    frame.render_widget(Clear, layout.area);
    let block = robotou_core::theme::window_block()
        .title(format!(" {} ", tr("Host monitor")))
        .style(bg)
        .border_style(border);
    frame.render_widget(
        Paragraph::new(layout.rows).style(bg).block(block),
        layout.area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::crossterm::event::KeyModifiers;
    use ratatui::Terminal;
    use robotou_core::PaneKind;

    use crate::statusbar::{StatusItem, HOVER_STYLE};
    use crate::tooltip::REST;
    use crate::ui;

    fn sample_metrics(battery: Option<(u8, bool)>) -> HostMetrics {
        HostMetrics {
            network_addresses: None,
            workspace_disk: None,
            cpu_temp_c: None,
            cpu_percent: Some(42.4),
            cpu_cores: Some(8),
            load_avg: Some([1.25, 0.90, 0.75]),
            mem_used_bytes: Some(6_442_450_944),   // 6.0 GiB
            mem_total_bytes: Some(17_179_869_184), // 16.0 GiB
            disk_read_bps: Some(12 * 1024),
            disk_write_bps: Some(4 * 1024 * 1024),
            net_rx_bps: Some(120 * 1024),
            net_tx_bps: Some(45 * 1024),
            battery_percent: battery.map(|(pct, _)| pct),
            battery_charging: battery.map(|(_, charging)| charging),
            hostname: Some("devbox".into()),
            uptime_secs: Some(3 * 86_400 + 4 * 3_600 + 12 * 60),
        }
    }

    fn local_snapshot(battery: Option<(u8, bool)>) -> TelemetrySnapshot {
        TelemetrySnapshot {
            metrics: sample_metrics(battery),
            rtt: Some(Duration::from_millis(24)), // must stay hidden on local workspaces
            remote: false,
            target: "local".into(),
            collected_at: Instant::now(),
        }
    }

    fn draw_size(app: &mut App, width: u16, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| ui::render(frame, app)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn row_text(buf: &Buffer, y: u16) -> String {
        (0..buf.area.width)
            .map(|x| buf[(x, y)].symbol().to_string())
            .collect()
    }

    fn target_rect(app: &App, item: StatusItem) -> Rect {
        app.status_targets
            .iter()
            .find(|(_, kind)| *kind == item)
            .map(|(rect, _)| *rect)
            .unwrap_or_else(|| panic!("missing {item:?} in {:?}", app.status_targets))
    }

    fn mouse_event(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn trend_is_bounded_and_never_treats_missing_readings_as_zero() {
        let mut app = App::new_default();
        for _ in 0..32 {
            app.set_metrics_snapshot_for_test(local_snapshot(None));
        }
        let mut missing = local_snapshot(None);
        missing.metrics.cpu_percent = None;
        missing.metrics.mem_total_bytes = Some(0);
        app.set_metrics_snapshot_for_test(missing);
        let history = &app.metrics.trend_history;
        assert_eq!(history.len(), TREND_HISTORY_CAP);
        assert_eq!(history.back(), Some(&(None, None)));
        assert!(format_trend_row(history, false, 4, Style::default())
            .unwrap()
            .0
            .contains('·'));
        assert!(format_trend_row(history, true, 3, Style::default()).is_none());
        let card = MetricsCardState {
            selected: 0,
            anchor: (0, 0),
        };
        for (width, height, visible) in [(120, 40, true), (26, 40, false), (80, 9, false)] {
            let layout = card_layout(Rect::new(0, 0, width, height), &app, &card);
            assert_eq!(
                layout
                    .rows
                    .iter()
                    .any(|row| row.to_string().contains(tr("CPU trend"))),
                visible
            );
        }
        app.apply_status_metrics_config(StatusMetricsConfig {
            enabled: false,
            ..Default::default()
        });
        assert!(app.metrics.trend_history.is_empty() && app.metrics.snapshot.is_none());
    }

    #[test]
    fn remote_workers_stay_bounded_while_an_old_rpc_drains() {
        let mut metrics = MetricsPoll::default();
        let old = metrics.reserve_remote_worker().unwrap();
        let current = metrics.reserve_remote_worker().unwrap();
        assert!(metrics.reserve_remote_worker().is_none());
        drop(old);
        assert!(metrics.reserve_remote_worker().is_some());
        drop(current);
    }

    #[test]
    fn delayed_sample_cannot_repopulate_a_changed_workspace() {
        let mut app = App::new_default();
        app.metrics.workspace_root = app.files_root().join("previous");
        let (tx, rx) = channel();
        app.metrics.asking = Some(("local".into(), rx));
        assert!(app.poll_host_metrics());
        assert!(tx
            .send(PollOutcome::Sample(
                Box::new(local_snapshot(None)),
                MetricsSupport::Supported
            ))
            .is_err());
        assert!(app.metrics.snapshot.is_none());
    }

    #[test]
    fn telemetry_deletes_old_trends_before_a_workspace_change_can_draw() {
        let mut app = App::new_default();
        app.set_metrics_snapshot_for_test(local_snapshot(None));
        app.metrics.workspace_root = app.files_root().join("previous-root");
        assert!(app.poll_host_metrics());
        assert!(app.metrics.snapshot.is_none());
        assert!(app.metrics.trend_history.is_empty());
    }

    #[test]
    fn disk_and_temperature_have_independent_toggles_and_fallbacks() {
        let mut app = App::new_default();
        let mut snap = local_snapshot(None);
        snap.metrics.workspace_disk = Some(robotou_server::DiskSpace {
            total: 100 << 30,
            used: 91 << 30,
            available: 7 << 30,
        });
        snap.metrics.cpu_temp_c = Some(62.6);
        app.set_metrics_snapshot_for_test(snap);
        let row = row_text(&draw_size(&mut app, 160, 25), 24);
        assert!(row.contains("63°C") && row.contains("Disk 91%"), "{row}");
        let tip = app.metrics_tooltip_lines().join(" ");
        assert!(
            tip.contains("7.0G available") && tip.contains("CPU temp: 63°C"),
            "{tip}"
        );
        app.apply_status_metrics_config(
            crate::persist::ui_status_metrics(
                "[ui]\nstatus_metrics_disk=false\nstatus_metrics_temperature=false",
            )
            .unwrap(),
        );
        let row = row_text(&draw_size(&mut app, 160, 25), 24);
        assert!(
            !row.contains("°C") && !row.contains("Disk 91%") && row.contains("CPU 42%"),
            "{row}"
        );
        app.open_metrics_card((20, 9));
        let short = draw_size(&mut app, 40, 10);
        assert!(row_text(&short, 8).contains("Refresh now"));
        let full = draw_size(&mut app, 100, 24);
        assert!((0..24).any(|y| row_text(&full, y).contains("91%")));
        let m = &mut app.metrics.snapshot.as_mut().unwrap().metrics;
        m.workspace_disk.as_mut().unwrap().total = 0;
        m.cpu_temp_c = Some(f32::NAN);
        assert!(disk_usage(m).is_none() && temperature(m).is_none());
    }

    #[test]
    fn two_row_layout_renders_wide_narrow_and_tiny_gracefully() {
        let mut app = App::new_default();
        app.set_metrics_snapshot_for_test(local_snapshot(Some((85, true))));

        // Wide terminal: Row 1 has workspace/editor context; Row 2 has host label + full telemetry
        // (and hides RTT on local workspaces even if snapshot carried a Duration).
        let wide = draw_size(&mut app, 120, 24);
        let row1 = row_text(&wide, 22);
        let row2 = row_text(&wide, 23);
        assert!(row1.contains("⌂ local"), "{row1}");
        assert!(row2.contains("⌂ devbox"), "{row2}");
        assert!(row2.contains("CPU 42%"), "{row2}");
        assert!(row2.contains("MEM 6.0/16G"), "{row2}");
        assert!(row2.contains("R 12K W 4.0M"), "{row2}");
        assert!(row2.contains("↓120K ↑45K"), "{row2}");
        assert!(row2.contains("BAT 85%⚡"), "{row2}");
        assert!(!row2.contains("RTT"), "local must hide RTT: {row2}");

        // Narrow terminal (34 cols): drops low-priority disk/net and compacts MEM without overflow.
        let narrow = draw_size(&mut app, 34, 24);
        let nrow2 = row_text(&narrow, 23);
        assert!(nrow2.contains("CPU 42%"), "{nrow2}");
        assert!(
            !nrow2.contains("R 12K"),
            "disk I/O should drop first: {nrow2}"
        );
        assert!(
            !nrow2.contains("↓120K"),
            "net should drop on narrow: {nrow2}"
        );

        // Ultra-narrow (12 cols): still keeps CPU without panicking or overflowing.
        let ultra = draw_size(&mut app, 12, 24);
        let urow2 = row_text(&ultra, 23);
        assert!(urow2.contains("CPU 42%"), "{urow2}");

        // Tiny height (< 5 rows): degrades gracefully to 1-row status bar.
        let regs = ui::regions(Rect::new(0, 0, 80, 4), true);
        assert_eq!(regs.status.height, 1);
    }

    #[test]
    fn battery_auto_hides_when_absent_and_formats_charging_vs_discharging() {
        let mut app = App::new_default();
        app.set_metrics_snapshot_for_test(local_snapshot(None));
        let buf = draw_size(&mut app, 120, 24);
        let row2 = row_text(&buf, 23);
        assert!(!row2.contains("BAT"), "absent battery must hide: {row2}");

        app.set_metrics_snapshot_for_test(local_snapshot(Some((64, false))));
        let buf = draw_size(&mut app, 120, 24);
        let row2 = row_text(&buf, 23);
        assert!(row2.contains("BAT 64%"), "{row2}");
        assert!(!row2.contains("⚡"), "{row2}");

        app.set_metrics_snapshot_for_test(local_snapshot(Some((64, true))));
        let buf = draw_size(&mut app, 120, 24);
        let row2 = row_text(&buf, 23);
        assert!(row2.contains("BAT 64%⚡"), "{row2}");
    }

    #[test]
    fn settings_toggles_and_config_parsing_control_status_metrics() {
        // TOML parsing & validation.
        let parsed = crate::persist::ui_status_metrics(
            "[ui]\nstatus_metrics = true\nstatus_metrics_interval = 5\nstatus_metrics_io = false\nstatus_metrics_net = false\n",
        )
        .unwrap();
        assert!(parsed.enabled);
        assert_eq!(parsed.interval_secs, 5);
        assert!(parsed.cpu && parsed.mem && parsed.battery && parsed.rtt);
        assert!(!parsed.io && !parsed.net);

        assert!(crate::persist::ui_status_metrics("[ui]\nstatus_metrics_interval = 0\n").is_err());
        assert!(crate::persist::ui_status_metrics("[ui]\nstatus_metrics_interval = 61\n").is_err());
        assert!(crate::persist::ui_status_metrics("[ui]\nstatus_metrics = \"yes\"\n").is_err());

        // Per-metric toggles applied live via `ui.reload_status_metrics`.
        let mut app = App::new_default();
        app.set_metrics_snapshot_for_test(local_snapshot(Some((70, false))));
        app.execute(
            "ui.reload_status_metrics",
            vec!["[ui]\nstatus_metrics_io = false\nstatus_metrics_net = false\nstatus_metrics_battery = false\n".into()],
        )
        .unwrap();
        let buf = draw_size(&mut app, 120, 24);
        let row2 = row_text(&buf, 23);
        assert!(
            row2.contains("CPU 42%") && row2.contains("MEM 6.0/16G"),
            "{row2}"
        );
        assert!(
            !row2.contains("R 12K") && !row2.contains("↓120K") && !row2.contains("BAT"),
            "{row2}"
        );

        // Master toggle off hides metrics pill and removes Metrics hit target.
        app.execute(
            "ui.reload_status_metrics",
            vec!["[ui]\nstatus_metrics = false\n".into()],
        )
        .unwrap();
        let buf = draw_size(&mut app, 120, 24);
        let row2 = row_text(&buf, 23);
        assert!(!row2.contains("CPU") && !row2.contains("MEM"), "{row2}");
        assert!(app
            .status_targets
            .iter()
            .all(|(_, k)| *k != StatusItem::Metrics));
    }

    #[test]
    fn immediate_hover_highlight_redraws_before_rest_and_tooltips_are_high_contrast() {
        let mut app = App::new_default();
        app.set_metrics_snapshot_for_test(local_snapshot(Some((85, true))));
        draw_size(&mut app, 120, 24);

        let place = target_rect(&app, StatusItem::Place);
        let metrics = target_rect(&app, StatusItem::Metrics);
        let t0 = Instant::now();

        // Moving onto Place immediately requests redraw (before 600ms REST) and renders HOVER_STYLE.
        app.redraw = false;
        app.handle_mouse_at(mouse_event(MouseEventKind::Moved, place.x + 1, place.y), t0);
        assert!(
            app.redraw,
            "entering a status item must trigger immediate redraw"
        );
        assert!(
            !app.hover_tick(t0 + Duration::from_millis(100)),
            "tooltip must wait for REST"
        );
        let buf = draw_size(&mut app, 120, 24);
        let cell = &buf[(place.x + 1, place.y)];
        assert_eq!(cell.fg, HOVER_STYLE.fg.unwrap());
        assert_eq!(cell.bg, HOVER_STYLE.bg.unwrap());
        assert!(cell.modifier.contains(Modifier::BOLD));

        // After REST, detailed local Place tooltip appears with high-contrast styling.
        assert!(app.hover_tick(t0 + REST));
        let tip = app.hover.as_ref().and_then(|h| h.shown.as_ref()).unwrap();
        let joined = tip.join("\n");
        assert!(
            joined.contains("Workspace:") && joined.contains("Click opens workspace menu"),
            "{joined}"
        );
        let buf_tip = draw_size(&mut app, 120, 24);
        // Tooltip renders above the status bar with Cyan border on Black background.
        let has_high_contrast_border = (0..buf_tip.area.width).any(|x| {
            (0..place.y).any(|y| {
                let c = &buf_tip[(x, y)];
                c.symbol() == "┌" && c.fg == Color::Cyan && c.bg == Color::Black
            })
        });
        assert!(
            has_high_contrast_border,
            "tooltip should use high-contrast cyan-on-black box"
        );

        // Moving to Metrics triggers immediate redraw and switches highlight to Row 2.
        app.redraw = false;
        let t1 = t0 + REST + Duration::from_millis(50);
        app.handle_mouse_at(
            mouse_event(MouseEventKind::Moved, metrics.x + 1, metrics.y),
            t1,
        );
        assert!(app.redraw);
        let buf2 = draw_size(&mut app, 120, 24);
        assert_eq!(buf2[(metrics.x + 1, metrics.y)].bg, Color::Cyan);
        assert_ne!(buf2[(place.x + 1, place.y)].bg, Color::Cyan);

        // After REST on Metrics, detailed host telemetry tooltip appears.
        assert!(app.hover_tick(t1 + REST));
        let mtip = app
            .hover
            .as_ref()
            .and_then(|h| h.shown.as_ref())
            .unwrap()
            .join("\n");
        assert!(
            mtip.contains("Host: local (devbox)") && mtip.contains("up 3d 4h 12m"),
            "{mtip}"
        );
        assert!(
            mtip.contains("CPU: 42%") && mtip.contains("8 cores") && mtip.contains("load 1.25"),
            "{mtip}"
        );
        assert!(mtip.contains("MEM: 6.0 GiB / 16.0 GiB (38%)"), "{mtip}");
        assert!(mtip.contains("Disk: R 12K/s · W 4.0M/s"), "{mtip}");
        assert!(mtip.contains("Net: ↓120K/s · ↑45K/s"), "{mtip}");
        assert!(mtip.contains("Battery: 85% (charging)"), "{mtip}");
        assert!(
            !mtip.contains("RTT:"),
            "local metrics tooltip must not show RTT: {mtip}"
        );
        assert!(mtip.contains("Click opens host monitor card"), "{mtip}");

        // Moving away clears hover highlight immediately.
        app.redraw = false;
        app.handle_mouse_at(
            mouse_event(MouseEventKind::Moved, 0, 5),
            t1 + REST + Duration::from_millis(10),
        );
        assert!(app.redraw);
        let buf3 = draw_size(&mut app, 120, 24);
        assert_ne!(buf3[(metrics.x + 1, metrics.y)].bg, Color::Cyan);
    }

    #[test]
    fn click_routing_toggles_git_and_problems_and_opens_upward_popovers() {
        let mut app = App::new_default();
        app.set_metrics_snapshot_for_test(local_snapshot(Some((85, true))));
        app.git_badge.badge = Some(crate::statusbar::GitBadge {
            branch: "main".into(),
            ahead: 1,
            behind: 0,
        });
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("demo.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        app.execute("editor.open", vec![file.to_string_lossy().into_owned()])
            .unwrap();
        app.status = None;
        draw_size(&mut app, 120, 24);
        let status_top = ui::regions(app.screen, app.hint_row()).status.y;

        // 1. Git click directly toggles the Git dock panel (open -> close).
        let git_rect = target_rect(&app, StatusItem::Git);
        assert!(!crate::app::DockKind::Git.visible(app.ws.active_tab()));
        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            git_rect.x + 1,
            git_rect.y,
        ));
        assert!(
            crate::app::DockKind::Git.visible(app.ws.active_tab())
                && matches!(app.mode, Mode::Normal)
        );
        draw_size(&mut app, 120, 24);
        let git_rect = target_rect(&app, StatusItem::Git);
        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            git_rect.x + 1,
            git_rect.y,
        ));
        assert!(!crate::app::DockKind::Git.visible(app.ws.active_tab()));

        // 2. Problems click directly toggles the Problems pane (open -> close).
        draw_size(&mut app, 120, 24);
        let prob_rect = target_rect(&app, StatusItem::Problems);
        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            prob_rect.x + 1,
            prob_rect.y,
        ));
        assert_eq!(app.focused_kind(), PaneKind::Problems);
        draw_size(&mut app, 120, 24);
        let prob_rect = target_rect(&app, StatusItem::Problems);
        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            prob_rect.x + 1,
            prob_rect.y,
        ));
        assert_ne!(app.focused_kind(), PaneKind::Problems);

        // 3. Place click opens upward Workspace menu; Esc and click-outside dismiss it.
        draw_size(&mut app, 120, 24);
        let place_rect = target_rect(&app, StatusItem::Place);
        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            place_rect.x + 1,
            place_rect.y,
        ));
        let Mode::Context(menu) = &app.mode else {
            panic!("Place click should open upward Workspace menu");
        };
        assert_eq!(menu.question.as_deref(), Some("Workspace"));
        assert!(menu.area(app.screen).bottom() <= status_top);
        assert!(menu.items.iter().any(|i| i.label == "Switch workspace…"));
        assert!(menu
            .items
            .iter()
            .any(|i| i.label == "Open remote workspace…"));
        assert!(menu.items.iter().any(|i| i.label == "Connect to SSH host…"));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Normal));

        // 4. Language click opens upward Language server menu.
        draw_size(&mut app, 120, 24);
        let lang_rect = target_rect(&app, StatusItem::Language);
        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            lang_rect.x + 1,
            lang_rect.y,
        ));
        let Mode::Context(menu) = &app.mode else {
            panic!("Language click should open upward Language server menu");
        };
        assert_eq!(menu.question.as_deref(), Some("Language server"));
        assert!(menu.area(app.screen).bottom() <= status_top);
        assert!(menu.items.iter().any(|i| i.command.0 == "lsp.status"));
        assert!(menu
            .items
            .iter()
            .any(|i| i.command.0 == "lsp.status restart"));
        // Click outside dismisses menu.
        app.handle_mouse(mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 2));
        assert!(matches!(app.mode, Mode::Normal));

        // 5. Metrics click opens upward Host Monitor detail card; Refresh & Settings & Esc & click-outside work.
        draw_size(&mut app, 120, 24);
        let metrics_rect = target_rect(&app, StatusItem::Metrics);
        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            metrics_rect.x + 1,
            metrics_rect.y,
        ));
        let Mode::Metrics(state) = app.mode else {
            panic!("Metrics click should open Mode::Metrics card");
        };
        let layout = card_layout(app.screen, &app, &state);
        assert!(layout.area.bottom() <= status_top);
        // Click Refresh now keeps card open and clears `asked` so next tick refreshes.
        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            layout.refresh_btn.x + 1,
            layout.refresh_btn.y,
        ));
        assert!(matches!(app.mode, Mode::Metrics(_)));
        assert!(app.metrics.asked.is_none());
        // Click outside dismisses card.
        app.handle_mouse(mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 2));
        assert!(matches!(app.mode, Mode::Normal));
        // Reopen and press `s` to jump to Settings.
        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            metrics_rect.x + 1,
            metrics_rect.y,
        ));
        assert!(matches!(app.mode, Mode::Metrics(_)));
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.focused_kind(), PaneKind::Settings);
        // Close settings modal back to editor.
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // 6. Message click opens upward Notifications popover.
        app.notify("build succeeded");
        draw_size(&mut app, 120, 24);
        let msg_rect = target_rect(&app, StatusItem::Message);
        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            msg_rect.x + 1,
            msg_rect.y,
        ));
        let Mode::Context(menu) = &app.mode else {
            panic!("Message click should open upward Notifications popover");
        };
        assert_eq!(menu.question.as_deref(), Some("Notifications"));
        assert!(menu.area(app.screen).bottom() <= status_top);
        assert!(menu
            .items
            .iter()
            .any(|i| i.label.contains("build succeeded")));
        assert!(menu.items.iter().any(|i| i.label == "Open full messages…"));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Normal));

        // 7. Clicking Jobs opens the same centered list as the command.
        let _job = robotou_core::jobs::Job::cancellable("Indexing project");
        app.add_job(_job.watch());
        app.status = None;
        draw_size(&mut app, 120, 24);
        let jobs_rect = target_rect(&app, StatusItem::Jobs);
        app.handle_mouse(mouse_event(
            MouseEventKind::Down(MouseButton::Left),
            jobs_rect.x + 1,
            jobs_rect.y,
        ));
        assert!(matches!(app.mode, Mode::Jobs(_)));
        let clicked = draw_size(&mut app, 120, 24);
        let area = ui::popup_area(app.screen);
        assert!(row_text(&clicked, area.y).contains("Jobs"));
        app.open_jobs();
        let commanded = draw_size(&mut app, 120, 24);
        assert_eq!(row_text(&clicked, area.y), row_text(&commanded, area.y));
        // Click outside dismisses Jobs popover.
        app.handle_mouse(mouse_event(MouseEventKind::Down(MouseButton::Left), 0, 2));
        assert!(matches!(app.mode, Mode::Normal));
    }
}
