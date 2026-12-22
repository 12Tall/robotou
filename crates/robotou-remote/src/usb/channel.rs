//! Bounded data lane on the existing SSH server transport. The owning worker
//! supplies a channel for one operation. No connection or process is opened here.
use super::{HostLink, Pin};
use robotou_server::client::{Channel, ChannelEvent};
#[cfg(target_os = "linux")]
use robotou_usb::linux::{
    export::{NegotiatedExport, Negotiation, PreparedExport},
    UsbPump,
};
use robotou_usb::{FrameDecoder, FrameEncoder, HelperFrame, LeaseHandle, UsbError, UsbErrorKind};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct UsbDataChannel {
    pin: Pin,
    channel: Channel,
    lease: LeaseHandle,
    decoder: FrameDecoder,
    phase: Phase,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Fresh,
    Data,
    Closed,
}

fn lost() -> UsbError {
    UsbError::new(UsbErrorKind::ConnectionLost, "USB transport ended")
}

fn invalid() -> UsbError {
    UsbError::new(UsbErrorKind::Protocol, "unexpected USB data frame")
}

impl UsbDataChannel {
    /// The generation must be the original HostLink generation of this lease.
    /// A connection replacement must never inherit an earlier channel.
    pub fn bind(
        link: &Arc<HostLink>,
        generation: u64,
        channel: Channel,
        lease: LeaseHandle,
    ) -> Result<Self, UsbError> {
        let pin = Pin {
            link: Arc::downgrade(link),
            generation,
            client: channel.client().clone(),
        };
        if !pin.current() {
            return Err(lost());
        }
        Ok(Self {
            pin,
            channel,
            lease,
            decoder: FrameDecoder::new(),
            phase: Phase::Fresh,
        })
    }

    fn validate(&self, frame: &HelperFrame) -> Result<(), UsbError> {
        match frame {
            HelperFrame::Data { lease, bytes } if *lease == self.lease && !bytes.is_empty() => {
                Ok(())
            }
            _ => Err(invalid()),
        }
    }

    /// Only the worker owning this lane writes to it. Stop on cancellation
    /// even if part of a frame has already been delivered.
    pub fn send(&mut self, frame: &HelperFrame, deadline: Instant) -> Result<(), UsbError> {
        if self.phase == Phase::Closed {
            return Err(lost());
        }
        self.phase = Phase::Data;
        let result = self.send_frame(frame, deadline);
        if result.is_err() {
            self.close();
        }
        result
    }

    fn send_frame(&self, frame: &HelperFrame, deadline: Instant) -> Result<(), UsbError> {
        self.validate(frame)?;
        self.write_frame(frame, deadline)
    }

    fn write_frame(&self, frame: &HelperFrame, deadline: Instant) -> Result<(), UsbError> {
        let encoded = FrameEncoder::encode(frame)?;
        let active = || Instant::now() < deadline && self.pin.current();
        if !active() {
            return Err(lost());
        }
        let sent = self
            .channel
            .send_interruptibly(&encoded, active, |_| {})
            .map_err(|_| lost())?;
        if !sent || !active() {
            return Err(lost());
        }
        Ok(())
    }

    /// Process at most one server chunk before returning to the owner's
    /// control loop. The callback must deliver each frame or fail the lane.
    /// Partial frames consume at most the decoder's bounded capacity.
    pub fn receive(
        &mut self,
        wait: Duration,
        mut deliver: impl FnMut(HelperFrame) -> Result<(), UsbError>,
    ) -> Result<(), UsbError> {
        if self.phase == Phase::Closed {
            return Err(lost());
        }
        self.phase = Phase::Data;
        let result = self.receive_chunk(wait, |_, frame| deliver(frame));
        if result.is_err() {
            self.close();
        }
        result
    }

    fn receive_chunk(
        &mut self,
        wait: Duration,
        mut deliver: impl FnMut(&Self, HelperFrame) -> Result<(), UsbError>,
    ) -> Result<(), UsbError> {
        if !self.pin.current() {
            return Err(lost());
        }
        match self
            .channel
            .recv_timeout_uncredited(wait.min(Duration::from_millis(25)))
        {
            Ok(Some(ChannelEvent::Data(chunk))) => {
                if chunk.is_empty() || chunk.len() > robotou_server::proto::CHUNK {
                    return Err(invalid());
                }
                for frame in self.decoder.push(&chunk)? {
                    if !self.pin.current() {
                        return Err(lost());
                    }
                    self.validate(&frame)?;
                    deliver(self, frame)?;
                }
                if !self.pin.current() {
                    return Err(lost());
                }
                self.channel.confirm(chunk.len()).map_err(|_| lost())
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut && self.pin.current() => Ok(()),
            _ => {
                std::mem::take(&mut self.decoder).finish()?;
                Err(lost())
            }
        }
    }

    /// Send the only permitted control frame before data on this channel.
    /// The caller must still verify journal ownership before kernel handoff.
    #[cfg(target_os = "linux")]
    pub fn negotiate(
        &mut self,
        session: robotou_usb::SessionId,
        export: PreparedExport,
        deadline: Instant,
    ) -> Result<NegotiatedExport, UsbError> {
        if self.phase != Phase::Fresh {
            self.close();
            return Err(invalid());
        }
        self.phase = Phase::Data;
        if let Err(error) = export
            .offer_frame(session, self.lease)
            .and_then(|frame| self.write_frame(&frame, deadline))
        {
            self.close();
            return Err(error);
        }
        let mut pending = Some(export);
        let mut ready = None;
        while Instant::now() < deadline {
            let result = self.receive_chunk(
                deadline.saturating_duration_since(Instant::now()),
                |lane, frame| {
                    let state = pending.take().ok_or_else(invalid)?;
                    match state.serve_import(frame, |reply| lane.send_frame(&reply, deadline))? {
                        Negotiation::Pending(next) => pending = Some(next),
                        Negotiation::Ready(done) => ready = Some(done),
                    }
                    Ok(())
                },
            );
            if let Err(err) = result {
                self.close();
                return Err(err);
            }
            if let Some(done) = ready {
                // No partial next request may be buffered before the reply.
                if std::mem::take(&mut self.decoder).finish().is_err() {
                    self.close();
                    return Err(invalid());
                }
                if Instant::now() < deadline && self.pin.current() {
                    return Ok(done);
                }
                break;
            }
        }
        self.close();
        Err(lost())
    }

    /// One worker iteration. Service the reverse direction during a
    /// short kernel write so a busy USB device cannot stall both directions.
    #[cfg(target_os = "linux")]
    pub fn pump_once(&mut self, pump: &mut UsbPump, deadline: Instant) -> Result<(), UsbError> {
        if pump.lease() != self.lease {
            // A mismatched endpoint belongs to another operation. Do not
            // consume its bytes or shut it down on this lane's behalf.
            self.close();
            return Err(invalid());
        }
        let result = self.pump_inner(pump, deadline);
        if result.is_err() {
            pump.shutdown();
            self.close();
        }
        result
    }

    #[cfg(target_os = "linux")]
    fn pump_inner(&mut self, pump: &mut UsbPump, deadline: Instant) -> Result<(), UsbError> {
        if self.phase == Phase::Closed || !self.pin.current() || Instant::now() >= deadline {
            return Err(lost());
        }
        self.phase = Phase::Data;
        let wait = if let Some(frame) = pump.receive()? {
            self.send_frame(&frame, deadline)?;
            Duration::ZERO
        } else {
            Duration::from_millis(1)
        };
        self.receive_chunk(wait, |lane, frame| {
            if Instant::now() >= deadline {
                return Err(lost());
            }
            pump.queue(frame)?;
            while !pump.flush()? {
                if !lane.pin.current() || Instant::now() >= deadline {
                    return Err(lost());
                }
                if let Some(reply) = pump.receive()? {
                    lane.send_frame(&reply, deadline)?;
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            Ok(())
        })
    }

    pub fn close(&mut self) {
        if self.phase != Phase::Closed {
            self.phase = Phase::Closed;
            let _ = self.channel.close();
        }
    }
}

impl Drop for UsbDataChannel {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::server_files::{tests::Server, Link};
    use robotou_server::{client::Client, Place};
    use robotou_usb::MAX_DATA_FRAME;
    use std::time::Duration;

    #[test]
    fn usb_frames_cross_an_existing_process_channel_and_failure_leaves_the_server_usable() {
        let dir = tempfile::tempdir().unwrap();
        let place = Place::at(dir.path().join("run"));
        let _server = Server::start(&place);
        let link = Arc::new(HostLink::new(move || {
            Client::connect(&place).map(Link::client)
        }));
        let (client, _) = link.client().unwrap();
        let (_, generation) = link.pin_connected().unwrap();
        // Echo the actual wire bytes. The remote USB helper and kernel are
        // deliberately not involved in this unprivileged transport test.
        let process = client
            .spawn(&["/bin/cat".to_string()], "/", &Default::default())
            .unwrap();
        let lease = LeaseHandle([7; 16]);
        assert!(
            UsbDataChannel::bind(&link, generation + 1, process.channel.clone(), lease).is_err()
        );
        let mut channel =
            UsbDataChannel::bind(&link, generation, process.channel.clone(), lease).unwrap();
        for i in 0..8 {
            let frame = HelperFrame::Data {
                lease,
                bytes: vec![i; MAX_DATA_FRAME],
            };
            let deadline = Instant::now() + Duration::from_secs(3);
            channel.send(&frame, deadline).unwrap();
            let mut got = None;
            while got.is_none() {
                assert!(Instant::now() < deadline);
                channel
                    .receive(Duration::from_millis(10), |f| {
                        got = Some(f);
                        Ok(())
                    })
                    .unwrap();
            }
            assert_eq!(got, Some(frame));
        }
        let other = HelperFrame::Data {
            lease: LeaseHandle([9; 16]),
            bytes: vec![1],
        };
        process
            .channel
            .send(&FrameEncoder::encode(&other).unwrap())
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            assert!(Instant::now() < deadline);
            if let Err(err) = channel.receive(Duration::from_millis(10), |_| {
                panic!("wrong lease delivered")
            }) {
                assert_eq!(err.kind, UsbErrorKind::Protocol);
                break;
            }
        }
        assert!(channel.phase == Phase::Closed);
        assert!(client.info().is_ok());
        assert_eq!(link.generation(), generation);
    }

    // A real ordinary server channel and TCP pair, with synthetic sysfs and
    // unprivileged substitutes at the two kernel boundaries.
    #[test]
    fn usb_export_negotiates_and_pumps_on_the_same_process_channel() {
        use robotou_usb::{linux::LinuxSysfs, BootIdentityValue, SysfsRead};
        use std::{
            fs,
            io::{Read, Write},
            os::unix::fs::symlink,
        };
        let dir = tempfile::tempdir().unwrap();
        let sys = dir.path().join("sys");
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
            ("idVendor", "1234"),
            ("idProduct", "5678"),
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
        let sysfs = LinuxSysfs::with_roots(
            bus,
            devices,
            sys,
            BootIdentityValue::Known("fixture".into()),
        );
        let lease = LeaseHandle([11; 16]);
        let identity = sysfs.inventory().unwrap().remove(0).incarnation;
        let state = PreparedExport::prepare(&sysfs, &identity, lease).unwrap();
        let session = robotou_usb::SessionId::parse("abababababababababababababababab").unwrap();
        let offer =
            FrameEncoder::encode(&state.offer_frame(session.clone(), lease).unwrap()).unwrap();
        let mut request = vec![1, 17, 128, 3, 0, 0, 0, 0, b'1', b'-', b'2'];
        request.resize(40, 0);
        let path = dir.path().join("request");
        fs::write(
            &path,
            FrameEncoder::encode(&HelperFrame::Data {
                lease,
                bytes: request,
            })
            .unwrap(),
        )
        .unwrap();
        let place = Place::at(dir.path().join("run"));
        let _server = Server::start(&place);
        let link = Arc::new(HostLink::new(move || {
            Client::connect(&place).map(Link::client)
        }));
        let (client, _) = link.client().unwrap();
        let generation = link.generation();
        // Only a fresh channel for this lease may advertise the device.
        for (handle, started, expired, expected) in [
            (LeaseHandle([22; 16]), false, false, UsbErrorKind::Handshake),
            (lease, true, false, UsbErrorKind::Protocol),
            (lease, false, true, UsbErrorKind::ConnectionLost),
        ] {
            let process = client
                .spawn(&["/bin/cat".into()], "/", &Default::default())
                .unwrap();
            let mut lane =
                UsbDataChannel::bind(&link, generation, process.channel, handle).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            if started {
                lane.send(
                    &HelperFrame::Data {
                        lease,
                        bytes: vec![42],
                    },
                    deadline,
                )
                .unwrap();
            }
            let export = PreparedExport::prepare(&sysfs, &identity, lease).unwrap();
            let until = if expired { Instant::now() } else { deadline };
            let error = lane
                .negotiate(session.clone(), export, until)
                .err()
                .unwrap();
            assert_eq!(error.kind, expected);
            assert!(lane.phase == Phase::Closed);
            assert!(client.info().is_ok());
        }
        // Consume the initial control frame before requesting the USB/IP
        // descriptor. Echo only the data following the descriptor.
        let process = client
            .spawn(
                &[
                    "/bin/sh".into(),
                    "-c".into(),
                    format!("dd bs=1 count={} of=offer 2>/dev/null && cat request && dd bs=1 count=341 of=reply 2>/dev/null && exec /bin/cat", offer.len()),
                ],
                dir.path().to_str().unwrap(),
                &Default::default(),
            )
            .unwrap();
        let mut lane = UsbDataChannel::bind(&link, generation, process.channel, lease).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        let ready = lane.negotiate(session, state, deadline).unwrap();
        assert_eq!(fs::read(dir.path().join("offer")).unwrap(), offer);
        let (mut endpoint, mut pump) = ready.into_endpoints().unwrap();
        endpoint.write_all(b"device data").unwrap();
        endpoint.set_nonblocking(true).unwrap();
        let mut buf = [0; 11];
        let mut offset = 0;
        while offset < buf.len() {
            lane.pump_once(&mut pump, deadline).unwrap();
            match endpoint.read(&mut buf[offset..]) {
                Ok(0) => panic!("unexpected EOF"),
                Ok(n) => offset += n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("{e}"),
            }
        }
        assert_eq!(&buf, b"device data");
        let reply = fs::read(dir.path().join("reply")).unwrap();
        let HelperFrame::Data { lease: seen, bytes } =
            robotou_usb::read_helper_frame(&mut &reply[..]).unwrap()
        else {
            panic!()
        };
        assert_eq!(seen, lease);
        assert_eq!(bytes.len(), 320);
        assert_eq!(&bytes[264..268], b"1-2\0");
        assert_eq!(&bytes[308..312], &[0x12, 0x34, 0x56, 0x78]);
        drop(endpoint);
        while lane.pump_once(&mut pump, deadline).is_ok() {
            assert!(Instant::now() < deadline);
        }
        assert!(lane.phase == Phase::Closed && Instant::now() < deadline);
        assert!(client.info().is_ok());
        assert_eq!(link.generation(), generation);
    }
}
