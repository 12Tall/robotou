//! Single-use USB/IP import on a lease-bound data channel. No kernel attachment.
//! Wire layout: https://docs.kernel.org/usb/usbip_protocol.html
use super::{
    transport::{handshake, LoopbackTcpPair, UsbPump},
    ConnectedSocketMetadata,
};
use crate::{
    read_helper_frame, write_helper_frame, BusId, ControlFrame, DescriptorEvidence,
    DeviceIncarnation, HelperFrame, LeaseHandle, SessionId, UsbError, UsbErrorKind, UsbId,
};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Instant;

pub(super) const IMPORT_LEN: usize = 40;
const REPLY_LEN: usize = 320;
const REQUEST_HEADER: [u8; 8] = [1, 0x11, 0x80, 3, 0, 0, 0, 0];
const REPLY_HEADER: [u8; 8] = [1, 0x11, 0, 3, 0, 0, 0, 0];

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Attributes {
    pub speed: u32,
    pub subclass: u8,
    pub protocol: u8,
    pub configuration: u8,
    pub interfaces: u8,
}

/// The control channel carries only facts present in the USB/IP reply and
/// the lease handle. Never serialize the original device incarnation here.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportOffer {
    pub(super) lease: LeaseHandle,
    topology_path: String,
    busid: BusId,
    busnum: u16,
    devnum: u16,
    id: UsbId,
    descriptors: DescriptorEvidence,
    pub(super) attributes: Attributes,
}

impl std::fmt::Debug for ImportOffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportOffer").finish_non_exhaustive()
    }
}

impl ImportOffer {
    pub(crate) fn validate(&self) -> Result<(), UsbError> {
        self.reply().map(|_| ())
    }

    pub(super) fn new(
        device: &DeviceIncarnation,
        attributes: Attributes,
        lease: LeaseHandle,
    ) -> Self {
        Self {
            lease,
            topology_path: device.topology_path.clone(),
            busid: device.busid.clone(),
            busnum: device.busnum,
            devnum: device.devnum,
            id: device.id,
            descriptors: device.descriptors.clone(),
            attributes,
        }
    }

    pub(super) fn request(&self) -> [u8; IMPORT_LEN] {
        let mut bytes = [0; IMPORT_LEN];
        bytes[..8].copy_from_slice(&REQUEST_HEADER);
        let bus = self.busid.as_str().as_bytes();
        bytes[8..8 + bus.len()].copy_from_slice(bus);
        bytes
    }

    pub(super) fn reply(&self) -> Result<[u8; REPLY_LEN], UsbError> {
        let attrs = &self.attributes;
        let mut bytes = [0; REPLY_LEN];
        let path = format!("/sys/devices/{}", self.topology_path);
        let bus = self.busid.as_str().as_bytes();
        if path.len() >= 256
            || !path.is_ascii()
            || path.bytes().any(|b| b.is_ascii_control())
            || bus.len() >= 32
            || self
                .topology_path
                .split('/')
                .any(|part| matches!(part, "" | "." | ".."))
            || self.topology_path.rsplit('/').next() != Some(self.busid.as_str())
            || !self
                .busid
                .as_str()
                .starts_with(&format!("{}-", self.busnum))
            || self.descriptors.configuration_count == 0
            || !matches!(attrs.speed, 1 | 2 | 3 | 5 | 6)
            || attrs.configuration == 0
            || !(1..=crate::MAX_INTERFACES_PER_DEVICE).contains(&usize::from(attrs.interfaces))
            || self.busnum == 0
            || !(1..=127).contains(&self.devnum)
        {
            return Err(UsbError::new(
                UsbErrorKind::Unsupported,
                "USB device does not fit the USB/IP layout",
            ));
        }
        bytes[..8].copy_from_slice(&REPLY_HEADER);
        bytes[8..8 + path.len()].copy_from_slice(path.as_bytes());
        bytes[264..264 + bus.len()].copy_from_slice(bus);
        bytes[296..300].copy_from_slice(&u32::from(self.busnum).to_be_bytes());
        bytes[300..304].copy_from_slice(&u32::from(self.devnum).to_be_bytes());
        bytes[304..308].copy_from_slice(&attrs.speed.to_be_bytes());
        bytes[308..310].copy_from_slice(&self.id.vendor.to_be_bytes());
        bytes[310..312].copy_from_slice(&self.id.product.to_be_bytes());
        bytes[312..314].copy_from_slice(&self.descriptors.bcd_device.to_be_bytes());
        bytes[314..].copy_from_slice(&[
            self.descriptors.device_class,
            attrs.subclass,
            attrs.protocol,
            attrs.configuration,
            self.descriptors.configuration_count,
            attrs.interfaces,
        ]);
        Ok(bytes)
    }

    /// The caller provides the independently established lease. Never send
    /// bytes for an unsolicited offer or retry after a partial send.
    pub(crate) fn begin(
        self,
        lease: LeaseHandle,
        send: impl FnOnce(HelperFrame) -> Result<(), UsbError>,
    ) -> Result<PendingImport, UsbError> {
        if self.lease != lease {
            return Err(handshake());
        }
        let expected = self.reply()?;
        send(HelperFrame::Data {
            lease,
            bytes: self.request().to_vec(),
        })?;
        Ok(PendingImport {
            lease,
            expected: Box::new(expected),
            received: 0,
            device_id: (u32::from(self.busnum) << 16) | u32::from(self.devnum),
            speed: self.attributes.speed,
        })
    }
}

/// Consume one offer and its reply on an already established helper stream.
/// The caller supplies independent session and lease identities and bounds
/// blocking I/O. On any failure it must retire this stream without retrying.
pub fn negotiate_import(
    reader: &mut dyn Read,
    writer: &mut dyn Write,
    expected_session: &SessionId,
    lease: LeaseHandle,
    deadline: Instant,
) -> Result<NegotiatedImport, UsbError> {
    let check_time = || {
        if Instant::now() >= deadline {
            return Err(UsbError::new(
                UsbErrorKind::ConnectionLost,
                "USB import timed out",
            ));
        }
        Ok(())
    };
    check_time()?;
    let HelperFrame::Control(control) = read_helper_frame(reader)? else {
        return Err(handshake());
    };
    let ControlFrame::ImportOffer {
        session_id, offer, ..
    } = *control
    else {
        return Err(handshake());
    };
    if session_id != *expected_session {
        return Err(handshake());
    }
    let mut pending = offer.begin(lease, |frame| {
        check_time()?;
        write_helper_frame(writer, &frame)?;
        writer.flush().map_err(|_| {
            UsbError::new(
                UsbErrorKind::ConnectionLost,
                "USB import request flush failed",
            )
        })
    })?;
    // Each accepted fragment advances the fixed-length descriptor by at least one byte.
    loop {
        check_time()?;
        let frame = read_helper_frame(reader)?;
        check_time()?;
        match pending.accept(frame)? {
            ImportProgress::Pending(next) => pending = next,
            ImportProgress::Ready(ready) => {
                check_time()?;
                return Ok(ready);
            }
        }
    }
}

pub struct PendingImport {
    lease: LeaseHandle,
    expected: Box<[u8; REPLY_LEN]>,
    received: usize,
    device_id: u32,
    speed: u32,
}

pub enum ImportProgress {
    Pending(PendingImport),
    Ready(NegotiatedImport),
}

impl PendingImport {
    /// Match the entire canonical descriptor, including padding, before
    /// reserving a socket. An invalid fragment consumes the negotiation.
    pub fn accept(mut self, frame: HelperFrame) -> Result<ImportProgress, UsbError> {
        let HelperFrame::Data { lease, bytes } = frame else {
            return Err(handshake());
        };
        if lease != self.lease
            || bytes.is_empty()
            || !self.expected[self.received..].starts_with(&bytes)
        {
            return Err(handshake());
        }
        self.received += bytes.len();
        if self.received < REPLY_LEN {
            return Ok(ImportProgress::Pending(self));
        }
        Ok(ImportProgress::Ready(NegotiatedImport {
            pair: LoopbackTcpPair::open()?,
            lease,
            device_id: self.device_id,
            speed: self.speed,
        }))
    }
}

/// A verified transport only. VHCI ownership must be established separately.
pub struct NegotiatedImport {
    pair: LoopbackTcpPair,
    lease: LeaseHandle,
    device_id: u32,
    speed: u32,
}

impl NegotiatedImport {
    pub fn socket_metadata(&self) -> &ConnectedSocketMetadata {
        &self.pair.metadata
    }
    pub fn device_id(&self) -> u32 {
        self.device_id
    }
    pub fn speed(&self) -> u32 {
        self.speed
    }
    pub fn into_endpoints(self) -> (TcpStream, UsbPump) {
        self.pair.split(self.lease)
    }
}
