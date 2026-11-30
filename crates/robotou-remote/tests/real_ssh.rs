//! Tests against the real `ssh` program. Ignored by default.
//!
//! - `unresolvable_host_is_unreachable` needs only `ssh` installed.
//! - `connects_and_probes_a_real_host` also needs `ROBOTOU_TEST_SSH_HOST` set to a destination
//!   that accepts non-interactive key login and is already in `known_hosts`.
//!
//! Run with `cargo test -p robotou-remote --test real_ssh -- --ignored`.

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use robotou_remote::{Connection, ConnectionState, OpenSsh};

fn settle(conn: &mut Connection) {
    let start = Instant::now();
    while conn.state() == &ConnectionState::Connecting {
        assert!(start.elapsed() < Duration::from_secs(60), "no result");
        conn.poll();
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "runs the real ssh program"]
fn unresolvable_host_is_unreachable() {
    // `.invalid` never resolves (RFC 2606).
    let mut conn = Connection::new("robotou-test.invalid", Arc::new(OpenSsh::default()));
    conn.connect();
    settle(&mut conn);
    assert!(
        matches!(conn.state(), ConnectionState::Unreachable(_)),
        "{:?}",
        conn.state()
    );
}

#[test]
#[ignore = "needs ROBOTOU_TEST_SSH_HOST"]
fn connects_and_probes_a_real_host() {
    let Ok(host) = std::env::var("ROBOTOU_TEST_SSH_HOST") else {
        eprintln!("ROBOTOU_TEST_SSH_HOST is not set; skipping");
        return;
    };
    let mut conn = Connection::new(&host, Arc::new(OpenSsh::default()));
    conn.connect();
    settle(&mut conn);
    let ConnectionState::Connected(caps) = conn.state() else {
        panic!("{host}: {:?}", conn.state());
    };
    eprintln!("{host}: {}", conn.state().label());
    assert!(!caps.os.is_empty() && !caps.home.is_empty());
    conn.disconnect();
    assert_eq!(conn.state(), &ConnectionState::Disconnected);
}
