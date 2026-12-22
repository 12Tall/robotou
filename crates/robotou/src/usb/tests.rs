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
