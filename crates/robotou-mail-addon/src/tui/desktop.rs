//! Content-free desktop alerts. A platform adapter receives fixed UI text,
//! never an address, message, credential, URL or vault path.
use super::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Weak,
};

#[cfg(any(target_os = "linux", all(target_os = "macos", not(test))))]
mod process;
pub(super) mod quiet;
#[cfg(any(windows, test))]
mod windows;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Delivery {
    Complete,
    Open,
    Unavailable,
}

pub(super) struct Notice {
    pub(super) body: String,
    #[cfg_attr(all(target_os = "macos", not(test)), allow(dead_code))]
    pub(super) open: String,
}

type NotificationSink = fn(&Notice, &dyn Fn() -> bool) -> Delivery;

#[derive(Default)]
pub(super) struct Desktop {
    enabled: Option<Arc<AtomicBool>>,
    pending: Option<(u64, Receiver<Delivery>)>,
    warned: bool,
    #[cfg(test)]
    pub(super) sink: Option<NotificationSink>,
}

/// Account workers deduplicate UIDs. This second, process-local guard coalesces
/// a burst across accounts and survives switching the active Mail pane.
fn claim(ring: &Arc<Keyring>, generation: u64, now: Instant) -> bool {
    static RECENT: Mutex<Vec<(Weak<Keyring>, u64, Instant)>> = Mutex::new(Vec::new());
    let mut entries = RECENT.lock().unwrap();
    entries.retain(|(r, _, at)| {
        r.strong_count() != 0 && now.saturating_duration_since(*at) < Duration::from_secs(10)
    });
    let weak = Arc::downgrade(ring);
    if entries
        .iter()
        .any(|(r, g, _)| r.ptr_eq(&weak) && *g == generation)
    {
        return false;
    }
    entries.push((weak, generation, now));
    true
}

impl Drop for Desktop {
    fn drop(&mut self) {
        self.enable(false);
    }
}

impl Desktop {
    pub(super) fn enable(&mut self, on: bool) {
        if on {
            self.enabled
                .get_or_insert_with(|| Arc::new(AtomicBool::new(true)));
        } else if let Some(enabled) = self.enabled.take() {
            enabled.store(false, Ordering::Release);
            self.pending = None;
            self.warned = false;
        }
    }

    pub(super) fn notify(&mut self, ring: &Arc<Keyring>, generation: u64, path: Option<PathBuf>) {
        let (Some(enabled), Some(path)) = (self.enabled.clone(), path) else {
            return;
        };
        if self.pending.is_some() || !ring.is_generation_unlocked(generation) {
            return;
        }
        let weak = Arc::downgrade(ring);
        let (tx, rx) = channel();
        self.pending = Some((generation, rx));
        let notice = Notice {
            body: t!("New mail received"),
            open: t!("Open Mail"),
        };
        #[cfg(test)]
        let sink = self.sink.unwrap_or(|_, _| Delivery::Unavailable);
        #[cfg(not(test))]
        let sink: NotificationSink = deliver;
        let _ = std::thread::Builder::new()
            .name("mail notification".into())
            .spawn(move || {
                let Some(ring) = weak.upgrade() else {
                    return;
                };
                let valid =
                    || enabled.load(Ordering::Acquire) && ring.is_generation_unlocked(generation);
                let result = match quiet::active(&path, &ring, generation) {
                    None => Delivery::Unavailable,
                    Some(true) => Delivery::Complete,
                    Some(false)
                        if valid() && claim(&ring, generation, Instant::now()) && valid() =>
                    {
                        sink(&notice, &valid)
                    }
                    _ => Delivery::Complete,
                };
                if valid() {
                    let _ = tx.send(result);
                }
            });
    }

    pub(super) fn poll(&mut self, ring: &Keyring, generation: u64) -> Option<Delivery> {
        let (sent, rx) = self.pending.as_ref()?;
        if *sent != generation || !ring.is_generation_unlocked(generation) {
            self.pending = None;
            return None;
        }
        let result = match rx.try_recv() {
            Err(TryRecvError::Empty) => return None,
            Err(_) => Delivery::Unavailable,
            Ok(status) => status,
        };
        self.pending = None;
        if result == Delivery::Unavailable {
            if self.warned {
                return None;
            }
            self.warned = true;
        }
        Some(result)
    }
}

fn interactive(env: impl Fn(&str) -> Option<String>) -> bool {
    if ["SSH_TTY", "SSH_CONNECTION", "SSH_CLIENT"]
        .iter()
        .any(|k| env(k).is_some_and(|s| !s.is_empty()))
    {
        return false;
    }
    // Browser launch overrides must not redirect alerts to a remote display.
    crate::web::detect_gui_available_with(|key| {
        if key == "ROBOTOU_MAIL_WEB_GUI" {
            None
        } else {
            env(key)
        }
    })
}

#[cfg(not(test))]
fn deliver(notice: &Notice, valid: &dyn Fn() -> bool) -> Delivery {
    if !interactive(|k| std::env::var(k).ok()) || !valid() {
        return Delivery::Unavailable;
    }
    #[cfg(windows)]
    {
        windows::show(notice, valid)
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        process::show(notice, valid)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = notice;
        Delivery::Unavailable
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn never_forward_desktop_notifications_over_ssh_or_in_headless_mode() {
        for key in [
            "SSH_CLIENT",
            "SSH_TTY",
            "SSH_CONNECTION",
            "ROBOTOU_MAIL_WEB_HEADLESS",
        ] {
            assert!(!interactive(
                |k| (k == key || k == "DISPLAY").then(|| "1".into())
            ));
        }
        #[cfg(target_os = "linux")]
        assert!(!interactive(
            |k| (k == "ROBOTOU_MAIL_WEB_GUI").then(|| "1".into())
        ));
        assert!(interactive(|k| (k == "DISPLAY").then(|| ":0".into())));
    }
    #[test]
    fn a_queued_click_cannot_cross_a_lock_or_disabled_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = super::super::tests::opened(dir.path());
        for disable in [true, false] {
            p.desktop.enable(true);
            let (tx, rx) = channel();
            p.desktop.pending = Some((p.seen, rx));
            tx.send(Delivery::Open).unwrap();
            if disable {
                p.desktop.enable(false);
                p.desktop.enable(true);
            } else {
                p.keyring.lock();
            }
            assert_eq!(p.desktop.poll(&p.keyring, p.seen), None);
        }
    }

    #[test]
    fn bursts_are_scoped_to_one_unlocked_generation_across_windows() {
        let ring = Arc::new(Keyring::default());
        let start = Instant::now();
        assert!(claim(&ring, 1, start));
        assert!(!claim(&ring, 1, start + Duration::from_secs(9)));
        assert!(claim(&ring, 1, start + Duration::from_secs(10)));
        assert!(claim(&ring, 2, start + Duration::from_secs(11)));
    }
}
