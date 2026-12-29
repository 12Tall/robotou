//! Bounded VM services for an offline register acquisition pipeline.
mod provider;
mod registers;

use super::Builtin;
use crate::lexer::{Pos, Result as VmResult};
use crate::value::{ArrayConstraintUndo, Type, Value};
pub use registers::Bank;
use registers::{MAX_FRAME, MAX_WORDS};
use std::rc::Rc;

type Result<T> = std::result::Result<T, &'static str>;
const MAX_BYTES: usize = 256 * 1024;
const MAX_GZIP: usize = MAX_BYTES + 1024;

macro_rules! registry {
    ($($module:literal => [$($op:ident => $name:literal ($($arg:ident),*) -> $result:ident),+ $(,)?]),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum Op { $($($op),+),+ }
        pub(crate) fn lookup(module: &str) -> Option<&'static [Builtin]> {
            match module {
                $($module => Some(&[$(Builtin::Industrial(Op::$op)),+]),)+
                _ => None,
            }
        }
        impl Op {
            pub(super) fn name(self) -> &'static str {
                match self {$($(Self::$op => $name),+),+}
            }
            pub(super) fn signature(self) -> (&'static [Type], Type) {
                match self {$($(Self::$op => (&[$(Type::$arg),*], Type::$result)),+),+}
            }
        }
    };
}

registry! {
    "std.crypto" => [Sha256 => "sha256"(Dynamic) -> String],
    "std.compress" => [
        Gzip => "gzip"(Dynamic) -> Dynamic,
        Gunzip => "gunzip"(Dynamic, I32) -> Dynamic,
    ],
    "std.db" => [
        Pack => "sqliteSnapshot"(Device) -> Dynamic,
        Unpack => "openSnapshot"(Dynamic) -> Device,
    ],
    "std.log" => [Log => "logLine"(String, String, I32, I32) -> String],
    "std.modbus" => [
        Request => "readHoldingRequest"(I32, I32, I32, I32) -> Dynamic,
        Response => "decodeHoldingResponse"(Dynamic, Dynamic) -> Dynamic,
    ],
    "std.device" => [
        Bank => "registerBank"(I32, I32, Dynamic) -> Device,
        Info => "bankInfo"(Device) -> Dynamic,
        Read => "readRegisters"(Device, I32, I32) -> Dynamic,
        Exchange => "exchange"(Device, Dynamic) -> Dynamic,
    ],
}

fn unsigned<T: TryFrom<i32>>(v: &Value, reason: &'static str) -> Result<T> {
    if let Value::Int(i) = v {
        return T::try_from(*i).map_err(|_| reason);
    }
    Err(reason)
}

fn unit(v: &Value) -> Result<u8> {
    unsigned(v, "unit must be an i32 in 0..255")
}

fn word(v: &Value) -> Result<u16> {
    unsigned(v, "expected i32 in 0..65535")
}

fn bytes(v: &Value, limit: usize) -> Result<Vec<u8>> {
    let values = v.array_elements().ok_or("expected a byte array")?;
    if values.len() > limit {
        return Err("byte input limit exceeded");
    }
    values
        .iter()
        .map(|x| unsigned(x, "expected i32 bytes in 0..255"))
        .collect()
}

fn bank(v: &Value) -> Result<&Bank> {
    if let Value::Device(device) = v {
        Ok(device)
    } else {
        Err("expected a register bank")
    }
}

fn log_line(args: &[Value]) -> Result<Value> {
    let [Value::Text(level), Value::Text(event), id, n] = args else {
        return Err("expected level, event, unit and count");
    };
    if !matches!(&**level, "info" | "warn" | "error") {
        return Err("level must be info, warn or error");
    }
    // Labels are data, never arbitrary JSON or a dump of the register bank.
    if event.is_empty()
        || event.len() > 64
        || !event
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        return Err("expected a 1..64 byte event label");
    }
    let unit = unit(id)?;
    let count: usize = unsigned(n, "invalid register count")?;
    if count > MAX_WORDS {
        return Err("invalid register count");
    }
    Ok(Value::Text(
        format!(r#"{{"level":"{level}","event":"{event}","unit":{unit},"count":{count}}}"#).into(),
    ))
}

impl Op {
    pub(super) fn call(
        self,
        args: &[Value],
        pos: Pos,
        undo: &ArrayConstraintUndo,
    ) -> VmResult<Value> {
        self.run(args, undo)
            .map_err(|reason| pos.error(format!("{}: {reason}", self.name())))
    }

    fn run(self, args: &[Value], undo: &ArrayConstraintUndo) -> Result<Value> {
        let array = |v: Vec<u8>| undo.array(v.into_iter().map(|b| Value::Int(b.into())).collect());
        let words = |v: &[u16]| undo.array(v.iter().map(|&b| Value::Int(b.into())).collect());
        let a = &args[0];
        match self {
            Self::Sha256 => {
                let raw;
                let input = match a {
                    Value::Text(t) if t.len() <= 1 << 20 => t.as_bytes(),
                    Value::Text(_) => return Err("byte input limit exceeded"),
                    _ => {
                        raw = bytes(a, 1 << 20)?;
                        &raw
                    }
                };
                let digest = provider::run("sha256", input, 64)?;
                if digest.len() != 64 || !digest.iter().all(u8::is_ascii_hexdigit) {
                    return Err("invalid SHA-256 provider response");
                }
                Ok(Value::Text(std::str::from_utf8(&digest).unwrap().into()))
            }
            Self::Gzip => Ok(array(provider::run(
                "gzip",
                &bytes(a, MAX_BYTES)?,
                MAX_GZIP,
            )?)),
            Self::Gunzip => {
                let limit: usize = unsigned(&args[1], "expected byte limit in 0..262144")?;
                if limit > MAX_BYTES {
                    return Err("expected byte limit in 0..262144");
                }
                Ok(array(provider::run("gunzip", &bytes(a, MAX_GZIP)?, limit)?))
            }
            Self::Pack => Ok(array(provider::run("pack", &bank(a)?.encode(), MAX_BYTES)?)),
            Self::Unpack => {
                let raw = provider::run("unpack", &bytes(a, MAX_BYTES)?, 3 + 2 * MAX_WORDS)?;
                Ok(Value::Device(Rc::new(Bank::decode(&raw)?)))
            }
            Self::Log => log_line(args),
            Self::Bank => {
                let values = args[2].array_elements().ok_or("expected register array")?;
                if values.len() > MAX_WORDS {
                    return Err("register count exceeds 4096");
                }
                let data = values.iter().map(word).collect::<Result<_>>()?;
                Ok(Value::Device(Rc::new(Bank::new(
                    unit(a)?,
                    word(&args[1])?,
                    data,
                )?)))
            }
            Self::Info => {
                let b = bank(a)?;
                Ok(Value::object(
                    ["unit", "first", "count"].map(str::to_owned).into(),
                    vec![
                        Value::Int(b.unit.into()),
                        Value::Int(b.first.into()),
                        Value::Int(b.words.len() as i32),
                    ],
                ))
            }
            Self::Read => Ok(words(bank(a)?.read(word(&args[1])?, word(&args[2])?)?)),
            Self::Exchange => Ok(array(bank(a)?.exchange(&bytes(&args[1], MAX_FRAME)?)?)),
            Self::Request => Ok(array(registers::request(
                word(a)?,
                unit(&args[1])?,
                word(&args[2])?,
                word(&args[3])?,
            )?)),
            Self::Response => Ok(words(&registers::response(
                &bytes(a, MAX_FRAME)?,
                &bytes(&args[1], MAX_FRAME)?,
            )?)),
        }
    }
}
