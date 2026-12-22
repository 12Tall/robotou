//! Length-delimited local workspace messages. Both transports authenticate the
//! operating system account before exposing a stream to the protocol.
use std::io::{self, Read, Write};
use std::time::Duration;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::*;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::*;

pub(super) const MAX_MESSAGE: usize = 8 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(3);

fn checked_length(length: usize) -> io::Result<usize> {
    if !(1..=MAX_MESSAGE).contains(&length) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "IPC message length is invalid",
        ));
    }
    Ok(length)
}

pub(crate) fn send<T: serde::Serialize>(stream: &mut Stream, value: &T) -> io::Result<()> {
    let payload = serde_json::to_vec(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let length = checked_length(payload.len())? as u32;
    stream.write_all(&length.to_be_bytes())?;
    stream.write_all(&payload)
}

pub(crate) fn recv<T: serde::de::DeserializeOwned>(stream: &mut Stream) -> io::Result<T> {
    let mut header = [0; 4];
    stream.read_exact(&mut header)?;
    let length = checked_length(u32::from_be_bytes(header) as usize)?;
    let mut payload = vec![0; length];
    stream.read_exact(&mut payload)?;
    serde_json::from_slice(&payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}
