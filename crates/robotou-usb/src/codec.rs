use crate::{ControlFrame, HelperFrame, LeaseHandle, UsbError, UsbErrorKind};
use crate::{MAX_CONTROL_FRAME, MAX_DATA_FRAME};
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use serde_json::{Map, Number, Value};
use std::fmt;
use std::io::{Read, Write};

const HEADER_LEN: usize = 5;
const KIND_CONTROL: u8 = 1;
const KIND_DATA: u8 = 2;
const LEASE_HANDLE_LEN: usize = 16;

#[cfg(test)]
thread_local! {
    // A parallel handshake test must not count against the oversized-frame test.
    static PAYLOAD_ALLOCATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug, Default)]
pub struct FrameEncoder;

impl FrameEncoder {
    pub fn encode(frame: &HelperFrame) -> Result<Vec<u8>, UsbError> {
        let (kind, payload) = match frame {
            HelperFrame::Control(control) => {
                control.validate()?;
                let payload = serde_json::to_vec(control).map_err(codec_error)?;
                if payload.len() > MAX_CONTROL_FRAME {
                    return Err(frame_error("control frame exceeds maximum length"));
                }
                (KIND_CONTROL, payload)
            }
            HelperFrame::Data { lease, bytes } => {
                if bytes.len() > MAX_DATA_FRAME {
                    return Err(frame_error("data frame exceeds maximum length"));
                }
                let mut payload = Vec::with_capacity(LEASE_HANDLE_LEN + bytes.len());
                payload.extend_from_slice(&lease.0);
                payload.extend_from_slice(bytes);
                (KIND_DATA, payload)
            }
        };
        let length = u32::try_from(payload.len())
            .map_err(|_| frame_error("frame length cannot be represented"))?;
        let mut encoded = Vec::with_capacity(HEADER_LEN + payload.len());
        encoded.extend_from_slice(&length.to_be_bytes());
        encoded.push(kind);
        encoded.extend_from_slice(&payload);
        Ok(encoded)
    }
}

#[derive(Debug, Default)]
pub struct FrameDecoder {
    buffer: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<HelperFrame>, UsbError> {
        let mut frames = Vec::new();
        let mut offset = 0;
        while offset < chunk.len() {
            if self.buffer.len() < HEADER_LEN {
                let take = (HEADER_LEN - self.buffer.len()).min(chunk.len() - offset);
                self.buffer.extend_from_slice(&chunk[offset..offset + take]);
                offset += take;
                if self.buffer.len() < HEADER_LEN {
                    break;
                }
                checked_payload_len(&self.buffer[..HEADER_LEN])?;
            }

            let payload_len = checked_payload_len(&self.buffer[..HEADER_LEN])?;
            let total = HEADER_LEN + payload_len;
            let take = (total - self.buffer.len()).min(chunk.len() - offset);
            self.buffer.extend_from_slice(&chunk[offset..offset + take]);
            offset += take;
            if self.buffer.len() == total {
                frames.push(decode_complete(&self.buffer)?);
                self.buffer.clear();
            }
        }
        Ok(frames)
    }

    pub fn finish(self) -> Result<(), UsbError> {
        if self.buffer.is_empty() {
            Ok(())
        } else {
            Err(frame_error("truncated helper frame"))
        }
    }
}

pub fn write_helper_frame(writer: &mut dyn Write, frame: &HelperFrame) -> Result<(), UsbError> {
    let encoded = FrameEncoder::encode(frame)?;
    writer.write_all(&encoded).map_err(codec_error)
}

pub fn read_helper_frame(reader: &mut dyn Read) -> Result<HelperFrame, UsbError> {
    let mut header = [0_u8; HEADER_LEN];
    reader.read_exact(&mut header).map_err(codec_error)?;
    let payload_len = checked_payload_len(&header)?;
    // The declared length is checked before this allocation. Keep this ordering security-critical.
    let mut payload = allocate_payload(payload_len);
    reader.read_exact(&mut payload).map_err(codec_error)?;
    let mut complete = Vec::with_capacity(HEADER_LEN + payload_len);
    complete.extend_from_slice(&header);
    complete.extend_from_slice(&payload);
    decode_complete(&complete)
}

fn allocate_payload(length: usize) -> Vec<u8> {
    #[cfg(test)]
    PAYLOAD_ALLOCATIONS.set(PAYLOAD_ALLOCATIONS.get() + 1);
    vec![0_u8; length]
}

#[cfg(test)]
pub(crate) fn reset_payload_allocation_count() {
    PAYLOAD_ALLOCATIONS.set(0);
}

#[cfg(test)]
pub(crate) fn payload_allocation_count() -> usize {
    PAYLOAD_ALLOCATIONS.get()
}

fn checked_payload_len(header: &[u8]) -> Result<usize, UsbError> {
    let length = u32::from_be_bytes(header[..4].try_into().expect("fixed header")) as usize;
    match header[4] {
        KIND_CONTROL if length <= MAX_CONTROL_FRAME => Ok(length),
        KIND_DATA if (LEASE_HANDLE_LEN..=LEASE_HANDLE_LEN + MAX_DATA_FRAME).contains(&length) => {
            Ok(length)
        }
        KIND_CONTROL => Err(frame_error("control frame exceeds maximum length")),
        KIND_DATA => Err(frame_error("invalid data frame length")),
        _ => Err(frame_error("invalid helper frame kind")),
    }
}

fn decode_complete(encoded: &[u8]) -> Result<HelperFrame, UsbError> {
    let payload_len = checked_payload_len(&encoded[..HEADER_LEN])?;
    if encoded.len() != HEADER_LEN + payload_len {
        return Err(frame_error("helper frame has trailing or missing bytes"));
    }
    let payload = &encoded[HEADER_LEN..];
    match encoded[4] {
        KIND_CONTROL => {
            let value = parse_json_without_duplicates(payload)?;
            let control: ControlFrame = serde_json::from_value(value).map_err(codec_error)?;
            control.validate()?;
            Ok(HelperFrame::Control(Box::new(control)))
        }
        KIND_DATA => {
            let lease = LeaseHandle(
                payload[..LEASE_HANDLE_LEN]
                    .try_into()
                    .expect("checked length"),
            );
            Ok(HelperFrame::Data {
                lease,
                bytes: payload[LEASE_HANDLE_LEN..].to_vec(),
            })
        }
        _ => unreachable!("kind checked above"),
    }
}

fn parse_json_without_duplicates(bytes: &[u8]) -> Result<Value, UsbError> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let value = NoDuplicates::deserialize(&mut deserializer).map_err(codec_error)?;
    deserializer.end().map_err(codec_error)?;
    Ok(value.0)
}

struct NoDuplicates(Value);

impl<'de> Deserialize<'de> for NoDuplicates {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(NoDuplicatesVisitor)
    }
}

struct NoDuplicatesVisitor;

impl<'de> Visitor<'de> for NoDuplicatesVisitor {
    type Value = NoDuplicates;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("JSON without duplicate object fields")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(NoDuplicates(Value::Bool(value)))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(NoDuplicates(Value::Number(Number::from(value))))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(NoDuplicates(Value::Number(Number::from(value))))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        Number::from_f64(value)
            .map(Value::Number)
            .map(NoDuplicates)
            .ok_or_else(|| E::custom("non-finite JSON number"))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(NoDuplicates(Value::String(value.to_owned())))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(NoDuplicates(Value::String(value)))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(NoDuplicates(Value::Null))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(NoDuplicates(Value::Null))
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        NoDuplicates::deserialize(deserializer)
    }

    fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut values = Vec::new();
        while let Some(value) = sequence.next_element::<NoDuplicates>()? {
            values.push(value.0);
        }
        Ok(NoDuplicates(Value::Array(values)))
    }

    fn visit_map<A>(self, mut object: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut values = Map::new();
        while let Some(key) = object.next_key::<String>()? {
            if values.contains_key(&key) {
                return Err(de::Error::custom(format!("duplicate JSON field {key:?}")));
            }
            let value = object.next_value::<NoDuplicates>()?;
            values.insert(key, value.0);
        }
        Ok(NoDuplicates(Value::Object(values)))
    }
}

fn frame_error(message: impl Into<String>) -> UsbError {
    UsbError::new(UsbErrorKind::Handshake, message)
}

fn codec_error(error: impl fmt::Display) -> UsbError {
    frame_error(format!("invalid helper frame: {error}"))
}
