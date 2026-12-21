use super::*;
use crate::{session::UserInputKind, TerminalPane};
use robotou_core::Pane;
use std::{net::TcpListener, thread};

fn wait(check: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(4);
    while !check() {
        assert!(
            Instant::now() < until,
            "device did not reach expected state"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn split_telnet_commands_and_nvt_data_never_mix() {
    let mut codec = telnet::Codec::default();
    let (mut data, mut out) = (vec![], vec![]);
    for b in [
        65, 13, 0, 255, 255, 255, 251, 1, 255, 251, 1, 255, 253, 42, 255, 253, 24, 255, 250, 24, 1,
        255, 240, 66,
    ] {
        codec.read(&[b], (24, 80), &mut data, &mut out);
    }
    assert_eq!(data, [65, 13, 255, 66]);
    assert_eq!(
        &out[..12],
        &[255, 253, 1, 255, 252, 42, 255, 251, 24, 255, 250, 24]
    );
    assert!(out.ends_with(b"\0xterm-256color\xff\xf0"));
    assert_eq!(
        telnet::encode(b"a\r\nb\rc\n\xff"),
        b"a\r\nb\r\nc\r\n\xff\xff"
    );
    out.clear();
    codec.read(&[255, 253, 31], (25, 255), &mut data, &mut out);
    assert_eq!(
        out,
        [255, 251, 31, 255, 250, 31, 0, 255, 255, 0, 25, 255, 240]
    );
    out.clear();
    codec.read(&[255, 254, 31], (25, 255), &mut data, &mut out);
    codec.resize((30, 90), &mut out);
    assert_eq!(out, [255, 252, 31]);
}

#[test]
fn telnet_tab_reuses_connection_handles_resize_disconnect_and_manual_reconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = Endpoint::Telnet {
        host: "127.0.0.1".into(),
        port: listener.local_addr().unwrap().port(),
    };
    let mut pane = TerminalPane::new(std::env::temp_dir());
    pane.open_device("router", endpoint.clone()).unwrap();
    pane.open_device("router", endpoint.clone()).unwrap();
    assert_eq!(pane.sessions.len(), 1);
    assert!(!pane.save_state().to_string().contains("router"));
    let (mut server, _) = listener.accept().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    server.write_all(b"\xff\xfd\x1fREADY").unwrap();
    let mut hello = [0; 12];
    server.read_exact(&mut hello).unwrap();
    assert_eq!(hello, [255, 251, 31, 255, 250, 31, 0, 80, 0, 24, 255, 240]);
    wait(|| pane.sessions[0].screen_with(|s| s.contents().contains("READY")));
    pane.sessions[0].resize((30, 100));
    let mut resize = [0; 9];
    server.read_exact(&mut resize).unwrap();
    assert_eq!(resize, [255, 250, 31, 0, 100, 0, 30, 255, 240]);
    assert!(pane.run_text("do not forward shell commands").is_err());
    pane.sessions[0]
        .write_user(b"Hello\r", UserInputKind::Enter, false)
        .unwrap();
    let mut data = [0; 7];
    server.read_exact(&mut data).unwrap();
    assert_eq!(&data, b"Hello\r\n");
    drop(server);
    wait(|| pane.sessions[0].exited());
    pane.open_device("router", endpoint).unwrap();
    let (mut server, _) = listener.accept().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    pane.close_named("router");
    assert!(pane.device_sessions().is_empty());
    assert_eq!(server.read(&mut data).unwrap(), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn serial_pty_exchanges_bytes_without_telnet_or_shell_translation() {
    use std::os::fd::AsRawFd;
    let (mut peer, slave) = SerialPort::pair().unwrap();
    peer.set_read_timeout(Duration::from_secs(3)).unwrap();
    let name = std::fs::read_link(format!("/proc/self/fd/{}", slave.as_raw_fd())).unwrap();
    let endpoint = Endpoint::Serial {
        device: name.to_string_lossy().into_owned(),
        baud: 115200,
        bits: 8,
        parity: "none".into(),
        stop: 1,
        flow: "none".into(),
    };
    let mut term =
        TermSession::connect_device("serial", Path::new("/"), (24, 80), endpoint).unwrap();
    wait(|| {
        term.device
            .as_ref()
            .unwrap()
            .shared
            .ready
            .load(Ordering::Acquire)
            || term.exited()
    });
    assert!(!term.exited(), "{:?}", term.recent_lines(8));
    peer.write_all(b"HELLO\r\n").unwrap();
    wait(|| term.screen_with(|s| s.contents().contains("HELLO")));
    term.write_user(b"\x01\xff\r", UserInputKind::Unsafe, false)
        .unwrap();
    let mut buf = [0; 3];
    peer.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"\x01\xff\r");
    drop(peer);
    wait(|| term.exited());
}

#[test]
fn endpoints_reject_invalid_hosts_and_files() {
    for host in ["", "a@b", "host:23", "name\n", "127.0.0.1/"] {
        assert!(!Endpoint::Telnet {
            host: host.into(),
            port: 23
        }
        .valid());
    }
    assert!(Endpoint::Telnet {
        host: "::1".into(),
        port: 23
    }
    .valid());
    assert!(!valid_device("/tmp/regular"));
    assert!(!valid_device("/dev/../tmp/regular"));
}
