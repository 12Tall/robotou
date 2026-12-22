use super::*;
use crate::linux::export::{Negotiation, PreparedExport};
use std::io::{Read, Write};
use std::time::Instant;

const LEASE: LeaseHandle = LeaseHandle([5; 16]);

fn session() -> SessionId {
    SessionId::parse("0123456789abcdef0123456789abcdef").unwrap()
}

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
    assert!(state.offer_frame(session(), LEASE).is_err());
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
    assert!(state.offer_frame(session(), LEASE).is_err());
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

fn offer_and_reply() -> (crate::linux::import::ImportOffer, Vec<u8>) {
    let (f, _, device) = setup();
    let export = prepare(&f, &device);
    let frame = export.offer_frame(session(), LEASE).unwrap();
    let wire = FrameEncoder::encode(&frame).unwrap();
    let encoded = std::str::from_utf8(&wire[5..]).unwrap();
    for private in ["serial", "boot", "kernel_object", "hidden-serial"] {
        assert!(!encoded.contains(private));
    }
    let mut result = None;
    export
        .serve_import(data(request()), |frame| {
            let HelperFrame::Data {
                lease: LEASE,
                bytes,
            } = frame
            else {
                panic!()
            };
            result = Some(bytes);
            Ok(())
        })
        .unwrap();
    let HelperFrame::Control(control) = read_helper_frame(&mut wire.as_slice()).unwrap() else {
        panic!()
    };
    let ControlFrame::ImportOffer { offer, .. } = *control else {
        panic!()
    };
    (offer, result.unwrap())
}

#[test]
fn import_consumes_exactly_one_offer_and_one_segmented_reply() {
    use crate::linux::import::negotiate_import;
    let (f, _, device) = setup();
    let export = prepare(&f, &device);
    let control = export.offer_frame(session(), LEASE).unwrap();
    let mut wire = FrameEncoder::encode(&control).unwrap();
    assert!(wire.len() <= 5 + MAX_CONTROL_FRAME);
    for at in 1..wire.len() {
        let mut decoder = FrameDecoder::new();
        assert!(decoder.push(&wire[..at]).unwrap().is_empty());
        assert_eq!(
            decoder.push(&wire[at..]).unwrap(),
            std::slice::from_ref(&control)
        );
        decoder.finish().unwrap();
    }
    let (_, reply) = offer_and_reply();
    for chunk in reply.chunks(7) {
        write_helper_frame(&mut wire, &data(chunk.to_vec())).unwrap();
    }
    let after = data(vec![7, 9]);
    write_helper_frame(&mut wire, &after).unwrap();
    let mut reader = wire.as_slice();
    let mut output = Vec::new();
    let ready = negotiate_import(
        &mut reader,
        &mut output,
        &session(),
        LEASE,
        Instant::now() + Duration::from_secs(3),
    )
    .unwrap();
    assert_eq!(ready.device_id(), 0x10003);
    assert_eq!(output, FrameEncoder::encode(&data(request())).unwrap());
    assert_eq!(read_helper_frame(&mut reader).unwrap(), after);
}

#[test]
fn import_rejects_unexpected_or_malformed_offers_before_writing() {
    use crate::linux::import::negotiate_import;
    let (f, _, device) = setup();
    let export = prepare(&f, &device);
    let other = LeaseHandle([8; 16]);
    assert!(export.offer_frame(session(), other).is_err());
    let frame = export.offer_frame(session(), LEASE).unwrap();
    let wire = FrameEncoder::encode(&frame).unwrap();
    let mut reader = wire.as_slice();
    let mut output = Vec::new();
    assert!(negotiate_import(&mut reader, &mut output, &session(), LEASE, Instant::now()).is_err());
    assert!(output.is_empty() && reader.len() == wire.len());
    let until = Instant::now() + Duration::from_secs(5);
    let refuse = |mut input: &[u8], expected: SessionId, lease| {
        let mut output = Vec::new();
        assert!(negotiate_import(&mut input, &mut output, &expected, lease, until).is_err());
        assert!(output.is_empty());
    };
    refuse(&wire, session(), other);
    refuse(&wire, SessionId::parse(&"b".repeat(32)).unwrap(), LEASE);
    refuse(
        &FrameEncoder::encode(&hello_frame()).unwrap(),
        session(),
        LEASE,
    );
    refuse(
        &FrameEncoder::encode(&data(request())).unwrap(),
        session(),
        LEASE,
    );
    for end in 0..wire.len() {
        refuse(&wire[..end], session(), LEASE);
    }
    let json = std::str::from_utf8(&wire[5..]).unwrap();
    for bad in [
        json.replace("\"protocol\":1,", "\"protocol\":99,"),
        json.replace("\"speed\":3", "\"speed\":4"),
        json.replace("\"speed\":3", "\"speed\":3,\"speed\":3"),
        json.replace("\"busnum\":1", "\"busnum\":2"),
        json.replace("\"offer\":{", "\"offer\":{\"serial\":\"unexpected\","),
    ] {
        assert_ne!(bad, json);
        refuse(&raw_control(bad.as_bytes()), session(), LEASE);
    }
    let mut output = Vec::new();
    let repeated = [wire.as_slice(), wire.as_slice()].concat();
    assert!(negotiate_import(
        &mut repeated.as_slice(),
        &mut output,
        &session(),
        LEASE,
        until
    )
    .is_err());
    assert_eq!(output, FrameEncoder::encode(&data(request())).unwrap());
}

#[test]
fn import_checks_every_split_and_only_then_opens_a_loopback_pair() {
    use crate::linux::import::ImportProgress;
    let (offer, reply) = offer_and_reply();
    for at in 1..reply.len() {
        let pending = offer
            .clone()
            .begin(LEASE, |frame| {
                assert_eq!(frame, data(request()));
                Ok(())
            })
            .unwrap();
        let ImportProgress::Pending(part) = pending.accept(data(reply[..at].to_vec())).unwrap()
        else {
            panic!("accepted incomplete descriptor")
        };
        let ImportProgress::Ready(done) = part.accept(data(reply[at..].to_vec())).unwrap() else {
            panic!("did not accept complete descriptor")
        };
        assert_eq!(done.device_id(), 0x10003);
        assert_eq!(done.speed(), 3);
        let metadata = done.socket_metadata().clone();
        let (mut kernel, mut pump) = done.into_endpoints();
        assert_eq!(kernel.local_addr().unwrap().port(), metadata.local_port);
        assert_eq!(kernel.peer_addr().unwrap().port(), metadata.peer_port);
        assert!(kernel.peer_addr().unwrap().ip().is_loopback());
        assert_eq!(pump.lease(), LEASE);
        pump.shutdown();
        kernel
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        assert_eq!(kernel.read(&mut [0; 1]).unwrap(), 0);
        assert!(pump.queue(data(vec![1])).is_err());
    }
}

#[test]
fn import_rejects_changed_descriptor_bytes_extra_data_wrong_lease_and_failed_send() {
    let (offer, reply) = offer_and_reply();
    let other = LeaseHandle([3; 16]);
    assert!(offer
        .clone()
        .begin(other, |_| panic!("wrong lease sent"))
        .is_err());
    let err = offer
        .clone()
        .begin(LEASE, |_| {
            Err(UsbError::new(UsbErrorKind::ConnectionLost, "cut"))
        })
        .err()
        .unwrap();
    assert_eq!(err.kind, UsbErrorKind::ConnectionLost);
    let start = || offer.clone().begin(LEASE, |_| Ok(())).unwrap();
    for i in 0..reply.len() {
        let mut wrong = reply.clone();
        wrong[i] ^= 1;
        assert!(start().accept(data(wrong)).is_err(), "byte {i}");
    }
    assert!(start().accept(data(vec![])).is_err());
    assert!(start().accept(data(reply.repeat(2))).is_err());
    assert!(start()
        .accept(HelperFrame::Data {
            lease: other,
            bytes: reply
        })
        .is_err());
}

#[test]
fn import_rejects_inconsistent_offers_before_writing_a_request() {
    use crate::linux::import::ImportOffer;
    let (offer, _) = offer_and_reply();
    for (pointer, value) in [
        ("/topology_path", serde_json::json!("pci/../1-2")),
        ("/topology_path", serde_json::json!("pci/usb1/1-3")),
        ("/busnum", serde_json::json!(2)),
        ("/devnum", serde_json::json!(128)),
        ("/attributes/speed", serde_json::json!(0)),
        ("/attributes/interfaces", serde_json::json!(0)),
        ("/attributes/configuration", serde_json::json!(0)),
    ] {
        let mut wire = serde_json::to_value(&offer).unwrap();
        *wire.pointer_mut(pointer).unwrap() = value;
        let invalid: ImportOffer = serde_json::from_value(wire).unwrap();
        assert!(invalid.begin(LEASE, |_| panic!("sent {pointer}")).is_err());
    }
}
