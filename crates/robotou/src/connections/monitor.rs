//! Periodic, non-modal route comparisons for the current SSH workspace.
use super::App;
use robotou_core::t;
use robotou_remote::route::Measurement;
use std::net::IpAddr;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_secs(300);
const SILENCE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Default)]
pub(crate) struct Monitor {
    generation: Option<u64>,
    last: Option<Instant>,
    pending: Option<Receiver<Option<Measurement>>>,
    winning: Option<IpAddr>,
    streak: u8,
    best: Option<Measurement>,
    notified: Option<(IpAddr, Instant)>,
    round: usize,
}

impl Monitor {
    pub(super) fn suggestion(&self) -> Option<String> {
        let m = self.best.as_ref()?;
        Some(t!(
            "Faster route · {ip} · {old} → {new} ms",
            ip = m.candidate,
            old = m.current_ms,
            new = m.candidate_ms
        ))
    }

    fn record(&mut self, candidate: Option<IpAddr>, now: Instant) -> bool {
        if self.winning != candidate {
            self.winning = candidate;
            self.streak = 0;
        }
        let Some(ip) = candidate else { return false };
        self.streak = self.streak.saturating_add(1);
        if self.streak < 3
            || self
                .notified
                .is_some_and(|(old, time)| old == ip && now.duration_since(time) < SILENCE)
        {
            return false;
        }
        self.notified = Some((ip, now));
        true
    }
}

impl App {
    pub(crate) fn poll_route_monitor(&mut self) -> bool {
        let generation = self
            .remote
            .connection
            .as_ref()
            .map(|conn| conn.generation());
        let Some((host, caps)) = self.remote.connected_host() else {
            if self.route_monitor.generation.is_some() {
                self.route_monitor = Monitor::default();
            }
            return false;
        };
        if self.route_monitor.generation != generation {
            self.route_monitor = Monitor {
                generation,
                ..Default::default()
            };
        }
        let Some(current) = caps.network.ssh_address else {
            return false;
        };
        if self.remote.workspace.is_none()
            || caps.network.interface.is_some()
            || self.remote.transport.open_ssh().is_none()
        {
            return false;
        }
        let now = Instant::now();
        if let Some(rx) = &self.route_monitor.pending {
            let result = match rx.try_recv() {
                Ok(m) => m,
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => None,
            };
            let valid = result.filter(|m| {
                m.current == current
                    && m.significantly_faster()
                    && self
                        .host_addresses()
                        .iter()
                        .any(|(_, ip)| *ip == m.candidate)
            });
            let monitor = &mut self.route_monitor;
            monitor.pending = None;
            let notify = monitor.record(valid.as_ref().map(|m| m.candidate), now);
            monitor.best = valid.filter(|_| monitor.streak >= 3);
            self.remote.ssh.prefer_route(monitor.best.clone());
            if let Some(route) = monitor.suggestion().filter(|_| notify) {
                self.record_notice_from(
                    t!(
                        "{host} · {route} · Open Connection center to reconnect",
                        host,
                        route
                    ),
                    false,
                    "ssh".into(),
                    "SSH".into(),
                    "SSH",
                );
            }
            return true;
        }
        if self
            .route_monitor
            .last
            .is_some_and(|last| now.duration_since(last) < INTERVAL)
        {
            return false;
        }
        self.route_monitor.last = Some(now);
        let addresses: Vec<_> = self
            .host_addresses()
            .into_iter()
            .map(|(_, ip)| ip)
            .collect();
        if addresses.len() < 2 {
            let monitor = &mut self.route_monitor;
            monitor.record(None, now);
            if monitor.best.take().is_some() {
                self.remote.ssh.prefer_route(None);
                return true;
            }
            return false;
        }
        let network = caps.network.clone();
        let host = host.to_owned();
        let ssh = self.remote.ssh.clone();
        let round = self.route_monitor.round;
        self.route_monitor.round += 1;
        let (tx, rx) = mpsc::channel();
        if std::thread::Builder::new()
            .name("ssh-route".into())
            .spawn(move || {
                let _ = tx.send(ssh.compare_routes(&host, &network, &addresses, round));
            })
            .is_ok()
        {
            self.route_monitor.pending = Some(rx);
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn suggestions_require_consistency_and_do_not_repeat_for_a_day() {
        let mut monitor = Monitor::default();
        let ip = Some("192.0.2.8".parse().unwrap());
        let now = Instant::now();
        for result in [
            ip,
            ip,
            None,
            ip,
            ip,
            Some("192.0.2.9".parse().unwrap()),
            ip,
            ip,
        ] {
            assert!(!monitor.record(result, now));
        }
        assert!(monitor.record(ip, now));
        assert!(!monitor.record(ip, now + INTERVAL));
        assert!(monitor.record(ip, now + SILENCE));
    }
}
