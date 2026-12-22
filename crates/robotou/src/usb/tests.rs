use super::*;
use robotou_usb::{
    BootIdentityValue, BusId, DescriptorEvidence, DeviceIncarnation, FakeSysfs,
    KernelObjectIdentity, SysfsRead,
};

fn device(port: u16) -> UsbDevice {
    let id = UsbId::parse("0483:374B").unwrap();
    let busid = BusId::parse(&format!("1-{port}")).unwrap();
    UsbDevice {
        busid: busid.clone(),
        busnum: 1,
        devnum: port,
        id,
        manufacturer: Some("Example".into()),
        product: Some("Probe".into()),
        serial_display: Some("private".into()),
        driver: Some("cdc_acm".into()),
        interfaces: vec![],
        device_class: Some(0),
        safety: Safety::Eligible,
        incarnation: DeviceIncarnation {
            boot: BootIdentityValue::Known("boot".into()),
            topology_path: format!("pci/usb/{busid}"),
            busid,
            busnum: 1,
            devnum: port,
            id,
            serial: Some(b"private".to_vec()),
            serial_truncated: false,
            descriptors: DescriptorEvidence {
                bcd_device: 256,
                device_class: 0,
                configuration_count: 1,
            },
            kernel_object: KernelObjectIdentity {
                device: 1,
                inode: port.into(),
            },
        },
    }
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn usb_list_filters_shows_drivers_and_matching_hosts_without_serial() {
    let hosts = robotou_remote::hosts::profiles_from_toml(
        "[[remote.hosts]]\nid='lab'\ndestination='host'\nroot='/p'\nusb=['0483:374B']\n[[remote.hosts]]\nid='other'\ndestination='host2'\nroot='/p'\n").unwrap();
    let mut state = Picker {
        hosts: Some(hosts),
        devices: vec![device(2), device(3)],
        ..Default::default()
    };
    state.key(key(KeyCode::End));
    assert_eq!(state.selected, 1);
    state.paste("1-3\n");
    assert_eq!(state.rows().len(), 1);
    assert!(state.rows()[0].contains("Probe"));
    state.key(key(KeyCode::Enter));
    let detail = state.rows().join(" ");
    for item in [
        "1-3",
        "0483:374b",
        "cdc_acm",
        "lab",
        tr("Multiple devices share this VID:PID"),
    ] {
        assert!(detail.contains(item), "{detail}");
    }
    assert!(!detail.contains("other"));
    assert!(!format!("{state:?} {detail}").contains("private"));
    assert!(!state.key(key(KeyCode::Esc)));
    assert!(!state.details);
    assert!(!state.key(key(KeyCode::Esc)));
    assert!(state.query.is_empty());
    assert!(state.key(key(KeyCode::Esc)));
}

fn complete(state: &mut Picker, result: Result<Vec<UsbDevice>, ()>) {
    let (tx, rx) = mpsc::channel();
    state.pending = Some(rx);
    tx.send(result.map(|devices| (devices, None))).unwrap();
    assert!(state.poll());
    assert!(!state.poll());
}

#[test]
fn usb_refresh_keeps_only_the_same_incarnation_and_clears_on_failure() {
    let mut state = Picker::default();
    complete(&mut state, Ok(vec![device(2), device(3)]));
    state.inspect();
    complete(&mut state, Ok(vec![device(3), device(2)]));
    assert!(state.details);
    assert_eq!(state.selected, 1);
    let mut swapped = device(2);
    swapped.incarnation.kernel_object.inode += 1;
    complete(&mut state, Ok(vec![device(3), swapped]));
    assert!(!state.details);
    state.inspect();
    complete(&mut state, Err(()));
    assert!(state.failed && !state.details && state.devices.is_empty());
    if cfg!(target_os = "linux") {
        assert!(state.rows()[0].contains("F5"));
    }
}

#[test]
fn usb_worker_ignores_repeated_refresh_until_polled() {
    let fake = FakeSysfs::default();
    fake.push_inventory(Ok(vec![device(2)]));
    let mut state = Picker::default();
    state.scan(move || {
        fake.inventory()
            .map(|devices| (devices, None))
            .map_err(|_| ())
    });
    state.key(key(KeyCode::F(5)));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !state.poll() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(state.devices, vec![device(2)]);
}

#[test]
fn usb_completion_appends_one_model_and_excludes_ineligible_devices() {
    let devices = [device(2), device(3)];
    for typed in ["2341:0043", "2341:0043 04", "2341:0043 prob"] {
        let items = candidates(typed, &devices);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].value, "2341:0043 0483:374b");
        assert!(!items[0].label.contains("private"));
    }
    assert!(candidates("0483:374B", &devices).is_empty());
    let mut foreign = device(4);
    foreign.safety = Safety::ForeignExport;
    let mut uncertain = device(5);
    uncertain.incarnation.serial_truncated = true;
    assert!(candidates("", &[foreign, uncertain]).is_empty());
}

#[test]
fn usb_popup_is_read_only_and_rejects_action_arguments() {
    let mut app = App::new_default();
    app.execute(
        "addons.configure",
        vec!["[advanced]\nusb_mapping=true".into()],
    )
    .unwrap();
    for command in ["remote.usb", "remote.usb.list"] {
        assert!(app.execute(command, vec!["attach".into()]).is_err());
    }
    app.mode = Mode::Usb(Picker {
        devices: vec![device(2)],
        ..Default::default()
    });
    let screen = crate::tests::screen(&mut app);
    assert!(screen.contains("0483:374b") && !screen.contains("private"));
    app.handle_usb_key(key(KeyCode::Enter));
    assert!(crate::tests::screen(&mut app).contains("cdc_acm"));
    app.handle_usb_key(key(KeyCode::Esc));
    app.handle_usb_key(key(KeyCode::Esc));
    assert!(matches!(app.mode, Mode::Normal));
}

#[test]
fn usb_overlay_scroll_survives_redraw_and_click_opens_visible_device() {
    use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    let mut app = App::new_default();
    app.mode = Mode::Usb(Picker {
        devices: (1..=25).map(device).collect(),
        ..Default::default()
    });
    let _ = crate::tests::screen(&mut app);
    let bar = app.overlay_scrollbar.unwrap();
    let event = |kind| MouseEvent {
        kind,
        column: bar.track.x - 2,
        row: bar.track.y + bar.track.height - 1,
        modifiers: KeyModifiers::NONE,
    };
    for _ in 0..20 {
        app.handle_mouse(event(MouseEventKind::ScrollDown));
    }
    assert!(crate::tests::screen(&mut app).contains("1-21 "));
    app.handle_mouse(event(MouseEventKind::Down(MouseButton::Left)));
    assert!(matches!(&app.mode,Mode::Usb(state) if state.details && state.selected==20));
}

#[test]
fn usb_preview_reads_current_settings_and_distinguishes_invalid_from_unconfigured() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    assert!(saved_hosts(&path).unwrap().is_empty());
    std::fs::write(
        &path,
        "[[remote.hosts]]\nid='dev'\ndestination='lab'\nroot='/p'\nusb=['1234:ABCD']\n",
    )
    .unwrap();
    assert_eq!(saved_hosts(&path).unwrap()[0].usb, ["1234:abcd"]);
    std::fs::write(&path, "bad=[").unwrap();
    assert!(saved_hosts(&path).is_none());
}

#[test]
fn usb_remote_status_names_only_missing_tools() {
    let status = remote_status(ProbeStatus::Tools {
        sudo: true,
        usbip: false,
        modprobe: false,
    });
    assert!(status.contains("usbip, modprobe") && !status.contains("sudo"));
    assert!(remote_status(ProbeStatus::Lost).contains("F5"));
    assert!(remote_status(ProbeStatus::Upgrade).contains("remote server install"));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs a built robotou and isolated loopback OpenSSH server"]
fn usb_import_over_ssh_checks_both_directions_and_stops_on_disconnect() {
    use robotou_remote::usb::UsbDataChannel;
    use robotou_usb::{
        linux::{export::PreparedExport, import::negotiate_import, LinuxSysfs},
        read_helper_frame, write_helper_frame, LeaseHandle, SessionId, UsbErrorKind,
    };
    use std::{
        fs,
        io::{Read, Write},
        net::TcpListener,
        os::unix::fs::symlink,
        time::{Duration, Instant},
    };

    crate::remote_tests::with_hosted_outage(|link, project, cut, mend| {
        // All device facts belong to this fixture. Neither host accesses a
        // USB driver, and the two TCP endpoints stand in for the kernel.
        let sys = project.join("sys");
        let bus = sys.join("bus/usb/devices");
        let devices = sys.join("devices");
        let device = devices.join("pci/usb1/1-2");
        let interface = device.join("1-2:1.0");
        fs::create_dir_all(&bus).unwrap();
        fs::create_dir_all(sys.join("bus/usb/drivers")).unwrap();
        fs::create_dir_all(&interface).unwrap();
        for path in [&device, &interface] {
            symlink(sys.join("bus/usb"), path.join("subsystem")).unwrap();
            symlink(path, bus.join(path.file_name().unwrap())).unwrap();
        }
        fs::write(interface.join("bInterfaceClass"), "ff").unwrap();
        for (name, value) in [
            ("idVendor", "0483"),
            ("idProduct", "374b"),
            ("busnum", "1"),
            ("devnum", "9"),
            ("speed", "480"),
            ("bDeviceClass", "00"),
            ("bcdDevice", "0100"),
            ("bNumConfigurations", "1"),
            ("bDeviceSubClass", "00"),
            ("bDeviceProtocol", "00"),
            ("bConfigurationValue", "1"),
            ("bNumInterfaces", "1"),
        ] {
            fs::write(device.join(name), value).unwrap();
        }
        let sysfs =
            LinuxSysfs::with_roots(bus, devices, sys, BootIdentityValue::Known("test".into()));
        let lease = LeaseHandle([23; 16]);
        let device = sysfs.inventory().unwrap().remove(0).incarnation;
        let export = PreparedExport::prepare(&sysfs, &device, lease).unwrap();
        let session = SessionId::parse("0123456789abcdef0123456789abcdef").unwrap();

        // The test-only listener lets the test drive the remote helper's
        // framed input and output through a real SSH server channel.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = link.connected().unwrap();
        let channel = client
            .tcp("127.0.0.1", listener.local_addr().unwrap().port())
            .unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        drop(listener);
        let timeout = Duration::from_secs(5);
        peer.set_read_timeout(Some(timeout)).unwrap();
        peer.set_write_timeout(Some(timeout)).unwrap();
        let mut lane = UsbDataChannel::bind(&link, link.generation(), channel, lease).unwrap();
        // Only the expected session and lease are known at both ends.
        // The importer gets the device description exclusively over SSH.
        let (ready, import) = std::thread::scope(|scope| {
            let session_id = session.clone();
            let until = Instant::now() + timeout;
            let peer_stream = &mut peer;
            let importer = scope.spawn(move || {
                let mut writer = peer_stream.try_clone().unwrap();
                negotiate_import(peer_stream, &mut writer, &session, lease, until).unwrap()
            });
            let ready = lane.negotiate(session_id, export, until).unwrap();
            (ready, importer.join().unwrap())
        });
        assert_eq!(import.device_id(), 0x10009);
        let (mut local, mut source) = ready.into_endpoints().unwrap();
        let (mut remote, mut sink) = import.into_endpoints();
        local.set_read_timeout(Some(timeout)).unwrap();
        remote.set_read_timeout(Some(timeout)).unwrap();

        // A lane for a different lease must leave the pending bytes and
        // the actual owner of this endpoint alone.
        let unrelated = client
            .spawn(&["/bin/cat".into()], "/", &Default::default())
            .unwrap();
        let mut wrong = UsbDataChannel::bind(
            &link,
            link.generation(),
            unrelated.channel,
            LeaseHandle([42; 16]),
        )
        .unwrap();
        let until = Instant::now() + timeout;
        remote.write_all(b"request").unwrap();
        local.write_all(b"answer!").unwrap();
        assert_eq!(
            wrong.pump_once(&mut source, until).unwrap_err().kind,
            UsbErrorKind::Protocol
        );
        let mut sent = 0;
        while sent < 7 {
            assert!(Instant::now() < until);
            if let Some(frame) = sink.receive().unwrap() {
                let robotou_usb::HelperFrame::Data { ref bytes, .. } = frame else {
                    unreachable!()
                };
                sent += bytes.len();
                write_helper_frame(&mut peer, &frame).unwrap();
            }
        }
        let mut buf = [0; 7];
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|pump_scope| {
            pump_scope.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Acquire) {
                    lane.pump_once(&mut source, until).unwrap();
                }
            });
            local.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"request");
            let mut delivered = 0;
            while delivered < buf.len() {
                let frame = read_helper_frame(&mut peer).unwrap();
                let robotou_usb::HelperFrame::Data { ref bytes, .. } = frame else {
                    unreachable!()
                };
                delivered += bytes.len();
                sink.queue(frame).unwrap();
                while !sink.flush().unwrap() {
                    assert!(Instant::now() < until);
                }
            }
            remote.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"answer!");
            done.store(true, std::sync::atomic::Ordering::Release);
        });
        cut();
        let until = Instant::now() + Duration::from_secs(10);
        while !client.is_closed() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(client.is_closed());
        mend();
        let (new, _) = link.client().unwrap();
        assert_ne!(new.connection_id(), client.connection_id());
        assert_eq!(
            lane.pump_once(&mut source, Instant::now() + timeout)
                .unwrap_err()
                .kind,
            UsbErrorKind::ConnectionLost
        );
        assert_eq!(local.read(&mut buf).unwrap(), 0);
        assert!(new.info().is_ok());
    });
}
