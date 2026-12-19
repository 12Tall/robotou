use super::*;
use crate::linux::export::{Negotiation, PreparedExport};
use std::io::{Read, Write};
use std::time::Instant;

const LEASE: LeaseHandle = LeaseHandle([5; 16]);

fn setup() -> (Fixture, PathBuf, DeviceIncarnation) {
    let f = Fixture::new();
    let path = f.device("1-2", "0483", "374b", 3);
    f.interface("1-2", "1.0", "ff", "cdc_acm");
    for (name, value) in [
        ("speed", "480\n"),
        ("bDeviceSubClass", "0a\n"),
        ("bDeviceProtocol", "02\n"),
        ("bConfigurationValue", "1\n"),
        ("bNumInterfaces", " 1\n"),
        ("serial", "hidden-serial"),
        ("product", "not a wire descriptor"),
    ] {
        fs::write(path.join(name), value).unwrap();
    }
    let device = f.backend().inventory().unwrap().remove(0).incarnation;
    (f, path, device)
}

fn prepare(f: &Fixture, device: &DeviceIncarnation) -> PreparedExport {
    PreparedExport::prepare(&f.backend(), device, LEASE).unwrap()
}

fn request() -> Vec<u8> {
    let mut bytes = vec![1, 0x11, 0x80, 3, 0, 0, 0, 0, b'1', b'-', b'2'];
    bytes.resize(40, 0);
    bytes
}

fn data(bytes: Vec<u8>) -> HelperFrame {
    HelperFrame::Data {
        lease: LEASE,
        bytes,
    }
}

#[test]
fn export_import_request_split_at_every_boundary_produces_exact_linux_wire_layout() {
    let (f, _, device) = setup();
    let mut expected = vec![1, 0x11, 0, 3, 0, 0, 0, 0];
    expected.extend_from_slice(b"/sys/devices/pci0000/usb1/1-2");
    expected.resize(264, 0);
    expected.extend_from_slice(b"1-2");
    expected.resize(296, 0);
    expected.extend_from_slice(&[
        0, 0, 0, 1, 0, 0, 0, 3, 0, 0, 0, 3, 4, 0x83, 0x37, 0x4b, 1, 0, 0, 10, 2, 1, 1, 1,
    ]);
    let req = request();
    for i in 1..req.len() {
        let state = prepare(&f, &device);
        let Negotiation::Pending(state) = state
            .serve_import(data(req[..i].to_vec()), |_| panic!("early reply"))
            .unwrap()
        else {
            panic!()
        };
        let mut reply = None;
        let Negotiation::Ready(_) = state
            .serve_import(data(req[i..].to_vec()), |frame| {
                reply = Some(frame);
                Ok(())
            })
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(reply, Some(data(expected.clone())));
    }
}

#[test]
fn export_bad_version_opcode_status_padding_bus_lease_or_extra_request_never_gets_descriptors() {
    let (f, _, device) = setup();
    let mut cases = vec![
        data(vec![]),
        data(request().repeat(2)),
        HelperFrame::Data {
            lease: LeaseHandle([7; 16]),
            bytes: request(),
        },
    ];
    for offset in [0, 1, 2, 3, 4, 7, 8, 10, 11, 39] {
        let mut req = request();
        req[offset] ^= 1;
        cases.push(data(req));
    }
    for case in cases {
        let failure = prepare(&f, &device)
            .serve_import(case, |_| panic!("bad request was accepted"))
            .err()
            .unwrap();
        assert_eq!(failure.kind, UsbErrorKind::Handshake);
    }
}

#[test]
fn export_rechecks_configuration_and_replacement_before_and_after_reply() {
    let (f, path, device) = setup();
    let state = prepare(&f, &device);
    fs::write(path.join("speed"), "12").unwrap();
    assert!(state.serve_import(data(request()), |_| panic!()).is_err());
    fs::write(path.join("speed"), "480").unwrap();
    let state = prepare(&f, &device);
    let changed = state.serve_import(data(request()), |_| {
        fs::write(path.join("bConfigurationValue"), "2").unwrap();
        Ok(())
    });
    assert!(changed.is_err());
    fs::write(path.join("bConfigurationValue"), "1").unwrap();
    let state = prepare(&f, &device);
    fs::remove_file(f.bus.join("1-2")).unwrap();
    fs::rename(&path, path.with_file_name("old")).unwrap();
    f.device("1-2", "0483", "374b", 3);
    assert!(state.serve_import(data(request()), |_| panic!()).is_err());
}

#[test]
fn export_rejects_unrepresentable_or_incomplete_facts_before_opening_transport() {
    for (name, value) in [
        ("speed", "unknown"),
        ("bNumInterfaces", "2"),
        ("bDeviceSubClass", "xx"),
        ("bConfigurationValue", "0"),
        ("bDeviceProtocol", "0"),
        ("bNumInterfaces", "33"),
    ] {
        let (f, path, device) = setup();
        fs::write(path.join(name), value).unwrap();
        assert!(
            PreparedExport::prepare(&f.backend(), &device, LEASE).is_err(),
            "{name}"
        );
    }
}

#[test]
fn export_real_loopback_frames_in_both_directions_are_bounded_and_detect_eof() {
    let (f, _, device) = setup();
    let state = prepare(&f, &device);
    let port = state.socket_metadata().local_port;
    let Negotiation::Ready(ready) = state.serve_import(data(request()), |_| Ok(())).unwrap() else {
        panic!()
    };
    let (mut kernel, mut pump) = ready.into_endpoints().unwrap();
    assert_eq!(kernel.local_addr().unwrap().port(), port);
    kernel
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    kernel
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    assert!(pump.queue(data(vec![0; MAX_DATA_FRAME + 1])).is_err());
    assert!(pump
        .queue(HelperFrame::Data {
            lease: LeaseHandle([3; 16]),
            bytes: vec![42]
        })
        .is_err());
    let payload = (0..MAX_DATA_FRAME).map(|i| i as u8).collect::<Vec<_>>();
    pump.queue(data(payload.clone())).unwrap();
    assert!(pump.queue(data(vec![1])).is_err());
    let until = Instant::now() + Duration::from_secs(4);
    while !pump.flush().unwrap() {
        assert!(Instant::now() < until);
    }
    let mut read = vec![0; payload.len()];
    kernel.read_exact(&mut read).unwrap();
    assert_eq!(read, payload);
    kernel.write_all(&payload).unwrap();
    drop(kernel);
    let mut received = vec![];
    loop {
        assert!(Instant::now() < until);
        match pump.receive() {
            Ok(Some(HelperFrame::Data { lease, bytes })) => {
                assert_eq!(lease, LEASE);
                assert!(!bytes.is_empty() && bytes.len() <= MAX_DATA_FRAME);
                received.extend_from_slice(&bytes);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(1)),
            Err(e) => {
                assert_eq!(e.kind, UsbErrorKind::ConnectionLost);
                break;
            }
            _ => panic!(),
        }
    }
    assert_eq!(received, payload);
}
