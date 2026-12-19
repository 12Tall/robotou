//! Run only a fixed local helper. No shell, no copied command lines.
use super::*;
use std::process::{Command, Stdio};

fn command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear();
    for name in [
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_RUNTIME_DIR",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "LANG",
        "LC_ALL",
    ] {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    cmd
}

fn run(
    cmd: &mut Command,
    timeout: Duration,
    valid: &dyn Fn() -> bool,
    on_cancel: fn(&[u8]),
) -> Option<Vec<u8>> {
    if !valid() {
        return None;
    }
    let mut child = cmd.spawn().ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if valid() && start.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(50))
            }
            _ => {
                let _ = child.kill();
                if let Ok(output) = child.wait_with_output() {
                    on_cancel(&output.stdout);
                }
                return None;
            }
        }
    }
    let output = child.wait_with_output().ok()?;
    output.status.success().then_some(output.stdout)
}

#[cfg(target_os = "linux")]
fn linux(notice: &Notice) -> Command {
    let mut cmd = command("/usr/bin/notify-send");
    cmd.args([
        "--app-name=robotou",
        "--expire-time=5000",
        "--transient",
        "--wait",
        "--print-id",
        &format!("--action=default={}", notice.open),
        "--",
        "robotou",
        &notice.body,
    ]);
    cmd
}

#[cfg(target_os = "linux")]
fn response(bytes: &[u8]) -> Option<(u32, bool)> {
    let (id, action) = std::str::from_utf8(bytes).ok()?.split_once('\n')?;
    let id = id.parse::<u32>().ok()?;
    (id != 0).then_some((id, action == "default\n"))
}

#[cfg(target_os = "linux")]
fn close_command(bytes: &[u8]) -> Option<Command> {
    // notify-send prints the id before waiting for an action. Only forward
    // that numeric id, and only for a notification we stopped waiting on.
    let (id, false) = response(bytes)? else {
        return None;
    };
    let mut cmd = command("/usr/bin/gdbus");
    cmd.args([
        "call",
        "--session",
        "--dest",
        "org.freedesktop.Notifications",
        "--object-path",
        "/org/freedesktop/Notifications",
        "--method",
        "org.freedesktop.Notifications.CloseNotification",
        &id.to_string(),
    ]);
    Some(cmd)
}

#[cfg(all(target_os = "linux", not(test)))]
pub(super) fn show(notice: &Notice, valid: &dyn Fn() -> bool) -> Delivery {
    let output = run(&mut linux(notice), Duration::from_secs(9), valid, |bytes| {
        if let Some(mut cmd) = close_command(bytes) {
            let _ = run(&mut cmd, Duration::from_secs(1), &|| true, |_| {});
        }
    });
    match output.as_deref().and_then(response) {
        Some((_, true)) if valid() => Delivery::Open,
        Some(_) => Delivery::Complete,
        None => Delivery::Unavailable,
    }
}

#[cfg(all(target_os = "macos", not(test)))]
pub(super) fn show(notice: &Notice, valid: &dyn Fn() -> bool) -> Delivery {
    let mut cmd = command("/usr/bin/osascript");
    cmd.args([
        "-e",
        "on run argv",
        "-e",
        "display notification (item 1 of argv) with title \"robotou\"",
        "-e",
        "end run",
        &notice.body,
    ]);
    if run(&mut cmd, Duration::from_secs(3), valid, |_| {}).is_some() {
        Delivery::Complete
    } else {
        Delivery::Unavailable
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    #[test]
    fn linux_argv_is_fixed_and_missing_or_stalled_helpers_are_bounded() {
        let cmd = linux(&Notice {
            body: "New mail received".into(),
            open: "Open Mail".into(),
        });
        assert_eq!(cmd.get_program(), "/usr/bin/notify-send");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            [
                "--app-name=robotou",
                "--expire-time=5000",
                "--transient",
                "--wait",
                "--print-id",
                "--action=default=Open Mail",
                "--",
                "robotou",
                "New mail received"
            ]
        );
        assert!(run(
            &mut command("/nonexistent/robotou-mail-fixture"),
            Duration::from_secs(1),
            &|| true,
            |_| {}
        )
        .is_none());
        assert!(run(
            command("/bin/sleep").arg("5"),
            Duration::from_millis(20),
            &|| true,
            |_| {}
        )
        .is_none());
        assert!(run(
            &mut command("/bin/false"),
            Duration::from_secs(1),
            &|| true,
            |_| {}
        )
        .is_none());
    }

    #[test]
    fn linux_only_accepts_the_default_action_and_closes_by_numeric_id() {
        assert_eq!(response(b"42\ndefault\n"), Some((42, true)));
        assert!(close_command(b"42\ndefault\n").is_none());
        for bytes in [b"0\n".as_slice(), b"bad id\n", b"42 --extra\n", b"42"] {
            assert!(close_command(bytes).is_none());
        }
        let cmd = close_command(b"42\n").unwrap();
        assert_eq!(cmd.get_program(), "/usr/bin/gdbus");
        assert_eq!(cmd.get_args().last().unwrap(), "42");
    }

    #[test]
    fn cancellation_reaps_the_helper_and_attempts_cleanup() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static CALLED: AtomicBool = AtomicBool::new(false);
        let admit = AtomicBool::new(true);
        assert!(run(
            command("/bin/sleep").arg("5"),
            Duration::from_secs(1),
            &|| admit.swap(false, Ordering::SeqCst),
            |_| CALLED.store(true, Ordering::SeqCst)
        )
        .is_none());
        assert!(CALLED.load(Ordering::SeqCst));
    }
}
