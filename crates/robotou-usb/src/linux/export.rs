//! Single-device Linux USB/IP export transport. Preparing a socket is
//! unprivileged. It neither changes a driver nor establishes kernel ownership.
//! Wire layout: https://docs.kernel.org/usb/usbip_protocol.html
pub use super::transport::UsbPump as ExportPump;
use super::{
    import::{ImportOffer, IMPORT_LEN},
    sysfs::PinnedDevice,
    transport::{handshake, LoopbackTcpPair},
    ConnectedSocketMetadata, LinuxSysfs,
};
use crate::{
    ControlFrame, DeviceIncarnation, HelperFrame, LeaseHandle, SessionId, UsbError, UsbErrorKind,
    HELPER_PROTOCOL,
};
use std::net::TcpStream;

/// A pending, single-use negotiation. No listener remains when this is returned.
pub struct PreparedExport {
    sysfs: LinuxSysfs,
    pin: PinnedDevice,
    offer: ImportOffer,
    pair: LoopbackTcpPair,
    expected: [u8; IMPORT_LEN],
    received: usize,
}

impl PreparedExport {
    /// Must precede binding. The bridge is ready here without waiting for an importer.
    pub fn prepare(
        sysfs: &LinuxSysfs,
        device: &DeviceIncarnation,
        lease: LeaseHandle,
    ) -> Result<Self, UsbError> {
        let pin = sysfs.pin_device(&device.busid)?;
        if !device.reusable() || pin.incarnation != *device {
            return Err(UsbError::new(
                UsbErrorKind::IncarnationChanged,
                "USB device changed before export",
            ));
        }
        let attributes = sysfs.export_attributes(&pin)?;
        sysfs.check_export_source(&pin, &attributes)?;
        // Refuse an unrepresentable descriptor before reserving a kernel endpoint.
        let offer = ImportOffer::new(&pin.incarnation, attributes, lease);
        offer.reply()?;
        let expected = offer.request();
        let pair = LoopbackTcpPair::open()?;
        Ok(Self {
            sysfs: sysfs.clone(),
            pin,
            offer,
            pair,
            expected,
            received: 0,
        })
    }

    /// Recheck the selected device before advertising it on the bound channel.
    pub fn offer_frame(
        &self,
        session_id: SessionId,
        lease: LeaseHandle,
    ) -> Result<HelperFrame, UsbError> {
        if lease != self.offer.lease || self.received != 0 {
            return Err(handshake());
        }
        self.revalidate()?;
        Ok(HelperFrame::Control(Box::new(ControlFrame::ImportOffer {
            protocol: HELPER_PROTOCOL,
            session_id,
            offer: self.offer.clone(),
        })))
    }

    pub fn socket_metadata(&self) -> &ConnectedSocketMetadata {
        &self.pair.metadata
    }

    fn revalidate(&self) -> Result<(), UsbError> {
        if self.sysfs.export_attributes(&self.pin)? != self.offer.attributes {
            return Err(UsbError::new(
                UsbErrorKind::IncarnationChanged,
                "USB configuration changed during import",
            ));
        }
        Ok(())
    }

    /// Consume one fragment. Any error permanently closes both ends. The reply
    /// is emitted only once and must be delivered before a handoff can proceed.
    pub fn serve_import(
        mut self,
        frame: HelperFrame,
        send: impl FnOnce(HelperFrame) -> Result<(), UsbError>,
    ) -> Result<Negotiation, UsbError> {
        let HelperFrame::Data { lease, bytes } = frame else {
            return Err(handshake());
        };
        if lease != self.offer.lease
            || bytes.is_empty()
            || !self.expected[self.received..].starts_with(&bytes)
        {
            return Err(handshake());
        }
        self.received += bytes.len();
        if self.received < IMPORT_LEN {
            return Ok(Negotiation::Pending(self));
        }
        self.revalidate()?;
        let bytes = self.offer.reply()?.to_vec();
        send(HelperFrame::Data { lease, bytes })?;
        self.revalidate()?;
        Ok(Negotiation::Ready(NegotiatedExport(self)))
    }
}

pub enum Negotiation {
    Pending(PreparedExport),
    Ready(NegotiatedExport),
}

/// The transport accepted the device descriptor. A driver handoff and
/// verification still require the local guardian's journaled transaction.
pub struct NegotiatedExport(PreparedExport);

impl NegotiatedExport {
    /// The consumer owns the connected kernel endpoint. Neither a returned
    /// socket nor a successful negotiation is evidence of a driver change.
    pub fn into_endpoints(self) -> Result<(TcpStream, ExportPump), UsbError> {
        self.0.revalidate()?;
        Ok(self.0.pair.split(self.0.offer.lease))
    }
}
