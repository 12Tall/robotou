//! Closed registry of standard modules. File paths cannot match these names.
#[cfg(feature = "c-abi-probe")]
mod abi_probe;
pub(crate) mod compare;
pub(crate) mod elementary;
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
use crate::host::{file as file_io, task as scheduling};
#[cfg(not(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
)))]
mod file_io;
pub(crate) mod fs;
pub(crate) mod help;
pub(crate) mod industrial;
pub(crate) mod net;
pub(crate) mod numeric;
mod ops;
pub(crate) mod regex;
mod system;
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
use crate::host::task as system_io;
#[cfg(test)]
mod ops_tests;
pub(crate) mod resource;
#[cfg(not(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
)))]
mod scheduling;
pub(crate) mod simd;
#[cfg(not(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
)))]
mod system_io;
pub(crate) mod task;
#[cfg(test)]
mod task_tests;
pub(crate) mod tui;
mod waits;
pub(crate) mod worker;

use crate::lexer::{Pos, Result};
use crate::value::{ArrayConstraintUndo, Type, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Builtin {
    #[cfg(feature = "c-abi-probe")]
    ProbeMix,
    #[cfg(feature = "c-abi-probe")]
    ProbeSum,
    Net(net::Op),
    Industrial(industrial::Op),
    Tui(tui::Op),
    Numeric(numeric::Op),
    Regex(regex::Op),
    Elementary(elementary::Op),
    ReadText,
    WriteTextNew,
    ReplaceTextIfUnchanged,
    MakeDir,
    RemoveDir,
    ReadDir,
    CurrentDir,
    GetEnv,
    ProcessId,
    UnixMillis,
    MonotonicNanos,
    SecureI32,
    RunProcess,
    JoinPath,
    ReadStdin,
    WriteStdout,
    WriteStderr,
    ArgCount,
    Arg,
    SetExitCode,
    DeepEqual,
    Min,
    Max,
    IsEven,
    IsOdd,
    Abs,
    AbsI64,
    AbsF64,
    Clamp,
    ClampI64,
    ClampF64,
    IsNaN,
    IsFinite,
    IsInfinite,
    IsNormal,
    IsSubnormal,
    IsNegativeZero,
    Floor,
    Ceil,
    Trunc,
    Round,
    Sqrt,
    IsAlphabetic,
    IsAlphanumeric,
    IsWhitespace,
    QuoteChar,
    Utf8Length,
    Utf8ByteAt,
    IsAscii,
    ByteLength,
    ByteAt,
    Utf8Char,
    HashString,
    ToUpper,
    ToLower,
    CodeAt,
    FromCode,
    Buffer,
    BorrowRead,
    BorrowWrite,
    Read,
    Write,
    Release,
    Close,
    TryClose,
    Transfer,
    TryTransfer,
    State,
    Slot,
    Submit,
    Pending,
    Receive,
    Cancel,
    Status,
    Shutdown,
    StartScan,
    StartMap,
    PlanScan,
    PlanReadScan,
    PlanRangeScan,
    PlanWriteMap,
    PlanMap,
    After,
    AfterBoth,
    AfterEither,
    RunPlan,
    RequestStop,
    Join,
    JoinFor,
    SetDeadline,
    CancelGroup,
    Joined,
    ResultBuffer,
}

pub(crate) enum StandardModule {
    Builtins(&'static [Builtin]),
    Source(&'static str, &'static [Builtin]),
    Collections,
}

pub(crate) fn lookup(module: &str) -> Option<StandardModule> {
    use Builtin::*;
    use StandardModule::{Builtins, Source};
    if let Some(ops) = industrial::lookup(module) {
        return Some(Builtins(ops));
    }
    Some(match module {
        #[cfg(feature = "c-abi-probe")]
        "std.abiProbe" => Builtins(&[ProbeMix, ProbeSum]),
        "std.collections" => StandardModule::Collections,
        "std.json" => Source(include_str!("stdlib/json.jx"), &[]),
        "std.bytes" => Source(include_str!("stdlib/bytes.jx"), &[]),
        "std.string" => Source(include_str!("stdlib/string.jx"), &[]),
        "std.time" => Source(
            include_str!("stdlib/time.jx"),
            &[UnixMillis, MonotonicNanos],
        ),
        "std.random" => Source(include_str!("stdlib/random.jx"), &[SecureI32]),
        "std.net" => Builtins(net::EXPORTS),
        "std.tui" => Builtins(tui::EXPORTS),
        "std.numeric" => Builtins(numeric::EXPORTS),
        "std.regex" => Builtins(regex::EXPORTS),
        "std.fs" => Builtins(&[
            ReadText,
            WriteTextNew,
            ReplaceTextIfUnchanged,
            MakeDir,
            RemoveDir,
            ReadDir,
        ]),
        "std.os" => Builtins(&[CurrentDir, GetEnv, ProcessId, RunProcess]),
        "std.path" => Builtins(&[JoinPath]),
        "std.io" => Builtins(&[ReadStdin, WriteStdout, WriteStderr]),
        "std.process" => Builtins(&[ArgCount, Arg, SetExitCode]),
        "std.compare" => Builtins(&[DeepEqual]),
        "std.math" => Builtins(&[
            Min,
            Max,
            IsEven,
            IsOdd,
            Abs,
            Clamp,
            IsNaN,
            IsFinite,
            IsInfinite,
            IsNormal,
            IsSubnormal,
            IsNegativeZero,
            Floor,
            Ceil,
            Trunc,
            Round,
            Sqrt,
            Elementary(elementary::Op::Sin),
            Elementary(elementary::Op::Cos),
            Elementary(elementary::Op::Tan),
            Elementary(elementary::Op::Asin),
            Elementary(elementary::Op::Acos),
            Elementary(elementary::Op::Atan),
            Elementary(elementary::Op::Atan2),
            Elementary(elementary::Op::Exp),
            Elementary(elementary::Op::Exp2),
            Elementary(elementary::Op::Expm1),
            Elementary(elementary::Op::Log),
            Elementary(elementary::Op::Log2),
            Elementary(elementary::Op::Log10),
            Elementary(elementary::Op::Log1p),
            Elementary(elementary::Op::Ln),
        ]),
        "std.unicode" => Builtins(&[
            IsAlphabetic,
            IsAlphanumeric,
            IsWhitespace,
            QuoteChar,
            Utf8Length,
            Utf8ByteAt,
        ]),
        "std.ascii" => Builtins(&[IsAscii, ToUpper, ToLower, CodeAt, FromCode]),
        "std.task" => Builtins(&[
            Slot,
            Submit,
            Pending,
            Receive,
            Cancel,
            Status,
            Shutdown,
            StartScan,
            StartMap,
            PlanScan,
            PlanReadScan,
            PlanRangeScan,
            PlanWriteMap,
            PlanMap,
            After,
            AfterBoth,
            AfterEither,
            RunPlan,
            RequestStop,
            Join,
            JoinFor,
            SetDeadline,
            CancelGroup,
            Joined,
            ResultBuffer,
        ]),
        "std.resource" => Builtins(&[
            Buffer,
            BorrowRead,
            BorrowWrite,
            Read,
            Write,
            Release,
            Close,
            TryClose,
            Transfer,
            TryTransfer,
            State,
        ]),
        _ => return None,
    })
}

impl Builtin {
    pub(crate) fn pair(self) -> Option<crate::syntax::PairValue> {
        use crate::syntax::PairValue;
        match self {
            Self::ReadText
            | Self::JoinPath
            | Self::ReadStdin
            | Self::Arg
            | Self::MakeDir
            | Self::RemoveDir
            | Self::ReadDir
            | Self::CurrentDir
            | Self::GetEnv => Some(PairValue::Text),
            Self::WriteTextNew
            | Self::ReplaceTextIfUnchanged
            | Self::WriteStdout
            | Self::WriteStderr
            | Self::RunProcess => Some(PairValue::ByteLength),
            _ => None,
        }
    }

    pub(crate) fn binding_error(self, pos: Pos) -> crate::lexer::Error {
        if self == Self::ReadText {
            pos.error("readText requires const value, err = readText(path, limit)")
        } else {
            pos.error(format!(
                "{} requires const value, err = {}(...)",
                self.name(),
                self.name()
            ))
        }
    }

    /// The boundary a call crosses, or `None` for computation that stays
    /// inside the JX runtime. Simulated devices and pure formatting stay in.
    pub(crate) fn trust(self) -> Option<&'static str> {
        Some(match self {
            #[cfg(feature = "c-abi-probe")]
            Self::ProbeMix | Self::ProbeSum => "C ABI",
            Self::Net(_) => "network",
            Self::Tui(op) if op.interactive() => "terminal",
            Self::ReadText
            | Self::WriteTextNew
            | Self::ReplaceTextIfUnchanged
            | Self::MakeDir
            | Self::RemoveDir
            | Self::ReadDir
            | Self::CurrentDir => "file system",
            Self::GetEnv => "environment",
            Self::ProcessId | Self::ArgCount | Self::Arg | Self::SetExitCode => "process",
            Self::RunProcess => "child process",
            Self::ReadStdin | Self::WriteStdout | Self::WriteStderr => "standard streams",
            Self::UnixMillis | Self::MonotonicNanos => "clock",
            Self::SecureI32 => "OS random",
            _ => return None,
        })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            #[cfg(feature = "c-abi-probe")]
            Self::ProbeMix => "mix",
            #[cfg(feature = "c-abi-probe")]
            Self::ProbeSum => "byteSum",
            Self::Net(op) => op.name(),
            Self::Industrial(op) => op.name(),
            Self::Tui(op) => op.name(),
            Self::Numeric(op) => op.name(),
            Self::Regex(op) => op.name(),
            Self::Elementary(op) => op.name(),
            Self::ReadText => "readText",
            Self::MakeDir => "makeDir",
            Self::RemoveDir => "removeDir",
            Self::ReadDir => "readDir",
            Self::CurrentDir => "currentDir",
            Self::GetEnv => "getEnv",
            Self::UnixMillis => "unixMillis",
            Self::MonotonicNanos => "monotonicNanos",
            Self::SecureI32 => "secureI32",
            Self::ProcessId => "processId",
            Self::RunProcess => "runProcess",
            Self::WriteTextNew => "writeTextNew",
            Self::ReplaceTextIfUnchanged => "replaceTextIfUnchanged",
            Self::JoinPath => "joinPath",
            Self::ReadStdin => "readStdin",
            Self::WriteStdout => "writeStdout",
            Self::WriteStderr => "writeStderr",
            Self::ArgCount => "argCount",
            Self::Arg => "arg",
            Self::SetExitCode => "setExitCode",
            Self::DeepEqual => "deepEqual",
            Self::Min => "min",
            Self::Max => "max",
            Self::IsEven => "isEven",
            Self::IsOdd => "isOdd",
            Self::Abs | Self::AbsI64 | Self::AbsF64 => "abs",
            Self::Clamp | Self::ClampI64 | Self::ClampF64 => "clamp",
            Self::IsNaN => "isNaN",
            Self::IsFinite => "isFinite",
            Self::IsInfinite => "isInfinite",
            Self::IsNormal => "isNormal",
            Self::IsSubnormal => "isSubnormal",
            Self::IsNegativeZero => "isNegativeZero",
            Self::Floor => "floor",
            Self::Ceil => "ceil",
            Self::Trunc => "trunc",
            Self::Round => "round",
            Self::Sqrt => "sqrt",
            Self::IsAlphabetic => "isAlphabetic",
            Self::IsAlphanumeric => "isAlphanumeric",
            Self::IsWhitespace => "isWhitespace",
            Self::QuoteChar => "quoteChar",
            Self::Utf8Length => "utf8Length",
            Self::Utf8ByteAt => "utf8ByteAt",
            Self::IsAscii => "isAscii",
            Self::ByteLength => "$byteLength",
            Self::ByteAt => "$byteAt",
            Self::Utf8Char => "$utf8Char",
            Self::HashString => "hashKey",
            Self::ToUpper => "toUpper",
            Self::ToLower => "toLower",
            Self::CodeAt => "codeAt",
            Self::FromCode => "fromCode",
            Self::Buffer => "buffer",
            Self::BorrowRead => "borrowRead",
            Self::BorrowWrite => "borrowWrite",
            Self::Read => "read",
            Self::Write => "write",
            Self::Release => "release",
            Self::Close => "close",
            Self::TryClose => "tryClose",
            Self::Transfer => "transfer",
            Self::TryTransfer => "tryTransfer",
            Self::State => "state",
            Self::Slot => "slot",
            Self::Submit => "submit",
            Self::Pending => "pending",
            Self::Receive => "receive",
            Self::Cancel => "cancel",
            Self::Status => "status",
            Self::Shutdown => "shutdown",
            Self::StartScan => "startScan",
            Self::StartMap => "startMap",
            Self::PlanScan => "planScan",
            Self::PlanReadScan => "planReadScan",
            Self::PlanRangeScan => "planRangeScan",
            Self::PlanWriteMap => "planWriteMap",
            Self::PlanMap => "planMap",
            Self::After => "after",
            Self::AfterBoth => "afterBoth",
            Self::AfterEither => "afterEither",
            Self::RunPlan => "runPlan",
            Self::RequestStop => "requestStop",
            Self::Join => "join",
            Self::JoinFor => "joinFor",
            Self::SetDeadline => "setDeadline",
            Self::CancelGroup => "cancelGroup",
            Self::Joined => "joined",
            Self::ResultBuffer => "resultBuffer",
        }
    }

    // Only the public names are registered. Resolve an internal fixed
    // signature once the caller knows the original types of all arguments.
    pub(crate) fn math_overload(self, types: &[Type], pos: Pos) -> Result<Self> {
        if !matches!(self, Self::Abs | Self::Clamp) {
            return Ok(self);
        }
        if types
            .iter()
            .any(|t| !matches!(t, Type::I32 | Type::I64 | Type::Number | Type::Dynamic))
        {
            return Err(self.wrong_type(pos));
        }
        match (types.contains(&Type::I64), types.contains(&Type::Number)) {
            (true, true) => Err(pos.error("i64 and f64 require an explicit conversion")),
            (true, false) => Ok(if self == Self::Abs {
                Self::AbsI64
            } else {
                Self::ClampI64
            }),
            (false, true) => Ok(if self == Self::Abs {
                Self::AbsF64
            } else {
                Self::ClampF64
            }),
            (false, false) => Ok(self),
        }
    }

    // Integer min/max select i64 when needed. The VM also selects a floating
    // overload for min/max if either operand is a floating-point value.
    pub(crate) fn signature(self) -> (&'static [Type], Type) {
        use Type::{Bool, I32, I64, Number, String};
        match self {
            Self::Net(op) => op.signature(),
            Self::Industrial(op) => op.signature(),
            Self::Tui(op) => op.signature(),
            Self::Numeric(op) => op.signature(),
            Self::Regex(op) => op.signature(),
            Self::Elementary(elementary::Op::Atan2) => (&[Number, Number], Number),
            Self::Elementary(_) => (&[Number], Number),
            // The internal pair never escapes its binding. A successful write
            // carries the input text so both AOTs can project its byte count.
            Self::ReadText | Self::ReadDir => (&[String, I32], Type::Array(Box::new(String), 2)),
            Self::ReplaceTextIfUnchanged => {
                (&[String, String, String], Type::Array(Box::new(String), 2))
            }
            Self::JoinPath | Self::WriteTextNew => {
                (&[String, String], Type::Array(Box::new(String), 2))
            }
            Self::ReadStdin | Self::Arg => (&[I32], Type::Array(Box::new(String), 2)),
            Self::MakeDir
            | Self::RemoveDir
            | Self::GetEnv
            | Self::WriteStdout
            | Self::WriteStderr => (&[String], Type::Array(Box::new(String), 2)),
            Self::CurrentDir => (&[], Type::Array(Box::new(String), 2)),
            Self::RunProcess => {
                static INPUTS: std::sync::LazyLock<[Type; 2]> = std::sync::LazyLock::new(|| {
                    [Type::String, Type::DynArray(Box::new(Type::String))]
                });
                (&*INPUTS, Type::Array(Box::new(String), 2))
            }
            Self::UnixMillis | Self::MonotonicNanos => (&[], I64),
            Self::SecureI32 | Self::ProcessId | Self::ArgCount => (&[], I32),
            Self::SetExitCode => (&[I32], I32),
            // Dynamic here means either argument keeps its own type.
            Self::DeepEqual => (&[Type::Dynamic, Type::Dynamic], Bool),
            #[cfg(feature = "c-abi-probe")]
            Self::ProbeMix => (&[I32, I64, I32], I64),
            #[cfg(feature = "c-abi-probe")]
            Self::ProbeSum => (&[String, I32], I64),
            Self::Min | Self::Max => (&[I32, I32], I32),
            Self::IsEven | Self::IsOdd => (&[I32], Bool),
            Self::Abs => (&[I32], I32),
            Self::AbsI64 => (&[I64], I64),
            Self::Clamp => (&[I32, I32, I32], I32),
            Self::ClampI64 => (&[I64, I64, I64], I64),
            Self::ClampF64 => (&[Number, Number, Number], Number),
            Self::IsNaN
            | Self::IsFinite
            | Self::IsInfinite
            | Self::IsNormal
            | Self::IsSubnormal
            | Self::IsNegativeZero => (&[Number], Bool),
            Self::AbsF64 | Self::Floor | Self::Ceil | Self::Trunc | Self::Round | Self::Sqrt => {
                (&[Number], Number)
            }
            Self::IsAlphabetic | Self::IsAlphanumeric | Self::IsWhitespace | Self::IsAscii => {
                (&[String], Bool)
            }
            Self::Utf8Length | Self::ByteLength | Self::HashString => (&[String], I32),
            Self::QuoteChar | Self::ToUpper | Self::ToLower => (&[String], String),
            Self::Utf8ByteAt | Self::ByteAt | Self::CodeAt => (&[String, I32], I32),
            Self::Utf8Char => (&[I32, I32], String),
            Self::FromCode => (&[I32], String),
            Self::Buffer => (&[I32], Type::Buffer),
            Self::BorrowRead | Self::BorrowWrite => (&[Type::Buffer], Type::Lease),
            Self::Read => (&[Type::Lease, I32], I32),
            Self::Write => (&[Type::Lease, I32, I32], I32),
            Self::Release => (&[Type::Lease], Bool),
            Self::Close | Self::TryClose => (&[Type::Buffer], Bool),
            Self::Transfer | Self::TryTransfer => (&[Type::Buffer], Type::Buffer),
            Self::State => (&[Type::Buffer], String),
            Self::Slot => (&[], Type::TaskSlot),
            Self::Submit => (&[Type::TaskSlot, Type::Buffer], Type::Ticket),
            Self::Receive => (&[Type::TaskSlot], Type::Buffer),
            Self::Pending | Self::Shutdown => (&[Type::TaskSlot], Bool),
            Self::Cancel => (&[Type::Ticket], Bool),
            Self::Status => (&[Type::Ticket], String),
            Self::StartScan | Self::PlanScan => (&[Type::TaskSlot], Type::Work),
            Self::PlanReadScan => (&[Type::Buffer], Type::Work),
            Self::PlanRangeScan => (&[Type::Buffer, I32, I32], Type::Work),
            Self::PlanWriteMap => (&[Type::Buffer, I32, I32, Type::Kernel], Type::Work),
            Self::StartMap | Self::PlanMap => (&[Type::TaskSlot, Type::Kernel], Type::Work),
            Self::After => (&[Type::Work, Type::Work], Bool),
            Self::AfterBoth | Self::AfterEither => (&[Type::Work, Type::Work, Type::Work], Bool),
            Self::RequestStop | Self::Joined => (&[Type::Work], Bool),
            Self::Join => (&[Type::Work], String),
            Self::JoinFor => (&[Type::Work, I32], String),
            Self::SetDeadline => (&[I32], Bool),
            Self::CancelGroup | Self::RunPlan => (&[], Bool),
            Self::ResultBuffer => (&[Type::Work], Type::Buffer),
        }
    }

    pub(crate) fn check(self, argc: usize, named: bool, pos: Pos) -> Result<Type> {
        let (params, result) = self.signature();
        if named {
            return Err(pos.error(format!("{} does not accept named arguments", self.name())));
        }
        if argc != params.len() {
            let count = match params.len() {
                0 => "no arguments",
                1 => "one argument",
                2 => "two arguments",
                3 => "three arguments",
                4 => "four arguments",
                5 => "five arguments",
                6 => "six arguments",
                _ => unreachable!(),
            };
            return Err(pos.error(format!("{} expects {count}", self.name())));
        }
        Ok(result)
    }

    pub(crate) fn wrong_type(self, pos: Pos) -> crate::lexer::Error {
        pos.error(format!("{} expects {}", self.name(), self.expects()))
    }

    /// The arguments this builtin accepts, in words, for errors and help.
    pub(crate) fn expects(self) -> &'static str {
        match self {
            Self::Net(_) => "valid std.net arguments",
            Self::Industrial(_) => "valid industrial module arguments",
            Self::Tui(_) => "valid std.tui arguments",
            Self::Numeric(_) => "valid std.numeric arguments",
            Self::Regex(_) => "valid std.regex arguments",
            Self::Elementary(elementary::Op::Atan2) => "two f64 or i32 arguments",
            Self::Elementary(_) => "an f64 or i32",
            Self::ReadText | Self::ReadDir => "a string path and an i32 limit",
            Self::ReplaceTextIfUnchanged => "a path, expected text and replacement text",
            Self::JoinPath | Self::WriteTextNew => "two strings",
            Self::ReadStdin | Self::Arg | Self::SetExitCode => "an i32",
            Self::MakeDir
            | Self::RemoveDir
            | Self::GetEnv
            | Self::WriteStdout
            | Self::WriteStderr => "a string",
            Self::UnixMillis
            | Self::MonotonicNanos
            | Self::SecureI32
            | Self::CurrentDir
            | Self::ProcessId
            | Self::ArgCount => "no arguments",
            Self::RunProcess => "a string path and a string[] argument list",
            Self::DeepEqual => "two values",
            #[cfg(feature = "c-abi-probe")]
            Self::ProbeMix => "an i32, an i64 and an i32",
            #[cfg(feature = "c-abi-probe")]
            Self::ProbeSum => "a string and an i32 byte length",
            Self::Min | Self::Max => "two numbers",
            Self::Abs | Self::AbsI64 | Self::AbsF64 => "a number",
            Self::Clamp | Self::ClampI64 | Self::ClampF64 => "three numbers",
            Self::IsNaN
            | Self::IsFinite
            | Self::IsInfinite
            | Self::IsNormal
            | Self::IsSubnormal
            | Self::IsNegativeZero
            | Self::Floor
            | Self::Ceil
            | Self::Trunc
            | Self::Round
            | Self::Sqrt => "an f64 or i32",
            Self::IsEven | Self::IsOdd | Self::FromCode => "an i32",
            Self::IsAlphabetic
            | Self::IsAlphanumeric
            | Self::IsWhitespace
            | Self::QuoteChar
            | Self::IsAscii
            | Self::ToUpper
            | Self::ToLower
            | Self::Utf8Length
            | Self::ByteLength
            | Self::HashString => "a string",
            Self::Utf8ByteAt | Self::ByteAt | Self::CodeAt => "a string and an i32 index",
            Self::Utf8Char => "a UTF-8 word and its size",
            Self::Buffer => "an i32 size",
            Self::Slot | Self::CancelGroup | Self::RunPlan => "no arguments",
            Self::After => "two worker handles",
            Self::AfterBoth | Self::AfterEither => "three worker handles",
            Self::JoinFor => "a worker handle and an i32 timeout",
            Self::SetDeadline => "an i32 timeout",
            Self::Submit => "a task slot and a buffer",
            Self::StartMap | Self::PlanMap => "a task slot and a scalar function",
            Self::PlanRangeScan => "a buffer and two i32 bounds",
            Self::PlanWriteMap => "a buffer, two i32 bounds and a scalar function",
            Self::Receive | Self::Pending | Self::Shutdown | Self::StartScan | Self::PlanScan => {
                "a task slot"
            }
            Self::RequestStop | Self::Joined | Self::Join | Self::ResultBuffer => "a worker handle",
            Self::Cancel | Self::Status => "a task ticket",
            Self::PlanReadScan
            | Self::BorrowRead
            | Self::BorrowWrite
            | Self::Close
            | Self::TryClose
            | Self::Transfer
            | Self::TryTransfer
            | Self::State => "a buffer",
            Self::Release => "a buffer lease",
            Self::Read => "a buffer lease and an i32 index",
            Self::Write => "a buffer lease, an i32 index and an i32 value",
        }
    }

    pub(crate) fn call(
        self,
        args: &[Value],
        named: bool,
        pos: Pos,
        source: &str,
        undo: &ArrayConstraintUndo,
    ) -> Result<Value> {
        use Value::{Bool, Int, Long, Number, Text, ULong};
        self.check(args.len(), named, pos)?;
        if let Self::Regex(op) = self {
            return op.call(args, pos, undo);
        }
        if let Self::Net(op) = self {
            return op.call(args, pos, undo);
        }
        if let Self::Industrial(op) = self {
            return op.call(args, pos, undo);
        }
        if let Self::Tui(op) = self {
            return op.call(args, pos);
        }
        if let Self::Numeric(op) = self {
            return op.call(args, pos, undo);
        }
        let error = |message| pos.error(message);
        if let Some(kind) = self.pair() {
            let [text, error] = match (self, args) {
                (Self::MakeDir | Self::RemoveDir, [Text(path)]) => {
                    fs::edit_dir(path, self == Self::MakeDir)
                }
                (Self::ReadDir, [Text(path), Int(limit)]) => fs::read_dir(path, *limit),
                (Self::CurrentDir, []) => fs::current_dir(),
                (Self::GetEnv, [Text(name)]) => fs::get_env(name),
                (Self::RunProcess, [Text(path), args]) => {
                    // One extra entry detects overflow without copying an unbounded array.
                    let args = args
                        .text_array_prefix(fs::MAX_ARGS + 1)
                        .ok_or_else(|| self.wrong_type(pos))?;
                    fs::run_process(path, &args)
                }
                (Self::ReadText, [Text(path), Int(limit)]) => fs::read_text(path, *limit),
                (Self::JoinPath, [Text(base), Text(part)]) => fs::join_path(base, part),
                (Self::ReadStdin, [Int(limit)]) => fs::read_stdin(*limit),
                (Self::Arg, [Int(index)]) => fs::arg(*index),
                (Self::WriteTextNew, [Text(path), Text(text)]) => fs::write_text_new(path, text),
                (Self::ReplaceTextIfUnchanged, [Text(path), Text(old), Text(text)]) => {
                    // Reuse the same inode, content and metadata checks as jx fmt.
                    if path.is_empty() || path.len() > fs::MAX_PATH_BYTES || path.contains('\0') {
                        ["".into(), fs::INVALID_PATH.into()]
                    } else if old.len().max(text.len()) > fs::MAX_LIMIT as usize {
                        ["".into(), fs::TOO_LARGE.into()]
                    } else {
                        match crate::formatter::replace_text(
                            std::path::Path::new(path.as_ref()),
                            old,
                            text,
                        ) {
                            Ok(()) => [text.clone(), "".into()],
                            Err(e) => ["".into(), e.to_string().into()],
                        }
                    }
                }
                (Self::WriteStdout, [Text(text)]) => fs::write_stdout(text),
                (Self::WriteStderr, [Text(text)]) => fs::write_stderr(text),
                _ => return Err(self.wrong_type(pos)),
            };
            let data = if !error.is_empty() {
                Value::Null
            } else if kind == crate::syntax::PairValue::ByteLength {
                Int(text.len() as i32)
            } else {
                Text(text)
            };
            return Ok(undo.array(vec![data, Text(error)]));
        }
        let number = |v: &Value| match v {
            Int(i) => Ok(f64::from(*i)),
            Number(n) => Ok(*n),
            Long(_) => Err(pos.error("i64 and f64 require an explicit conversion")),
            ULong(_) => Err(pos.error("u64 and f64 require an explicit conversion")),
            _ => Err(self.wrong_type(pos)),
        };
        Ok(match (self, args) {
            #[cfg(feature = "c-abi-probe")]
            (Self::ProbeMix, [Int(a), Long(b), Int(c)]) => Long(abi_probe::mix(*a, *b, *c)),
            #[cfg(feature = "c-abi-probe")]
            (Self::ProbeMix, [Int(a), Int(b), Int(c)]) => {
                Long(abi_probe::mix(*a, i64::from(*b), *c))
            }
            #[cfg(feature = "c-abi-probe")]
            (Self::ProbeSum, [Text(text), Int(len)]) => Long(abi_probe::byte_sum(text, *len)),
            (Self::UnixMillis, []) => Long(system::unix_millis().map_err(error)?),
            (Self::MonotonicNanos, []) => Long(system::monotonic_nanos().map_err(error)?),
            (Self::SecureI32, []) => Int(system::secure_i32().map_err(error)?),
            (Self::ProcessId, []) => Int(std::process::id() as i32),
            (Self::ArgCount, []) => Int(fs::arg_count()),
            (Self::SetExitCode, [Int(code)]) => Int(fs::set_exit_code(*code).map_err(error)?),
            (Self::DeepEqual, [a, b]) => {
                Bool(compare::deep_equal(a.clone(), b.clone()).map_err(error)?)
            }
            (Self::Min, [Int(a), Int(b)]) => Int(ops::min(*a, *b)),
            (Self::Max, [Int(a), Int(b)]) => Int(ops::max(*a, *b)),
            (Self::Min, [Int(a), Long(b)] | [Long(b), Int(a)]) => Long(i64::from(*a).min(*b)),
            (Self::Max, [Int(a), Long(b)] | [Long(b), Int(a)]) => Long(i64::from(*a).max(*b)),
            (Self::Min, [Long(a), Long(b)]) => Long((*a).min(*b)),
            (Self::Max, [Long(a), Long(b)]) => Long((*a).max(*b)),
            (Self::Min, [ULong(a), ULong(b)]) => ULong((*a).min(*b)),
            (Self::Max, [ULong(a), ULong(b)]) => ULong((*a).max(*b)),
            (Self::Min | Self::Max, [a, b]) => {
                let (a, b) = (number(a)?, number(b)?);
                // Propagate NaN, and distinguish -0 from +0 on ties.
                Number(if a.is_nan() || b.is_nan() {
                    f64::NAN
                } else if matches!(self, Self::Min) {
                    if a.total_cmp(&b).is_lt() { a } else { b }
                } else if a.total_cmp(&b).is_gt() {
                    a
                } else {
                    b
                })
            }
            (Self::IsEven, [Int(x)]) => Bool(ops::is_even(*x)),
            (Self::IsOdd, [Int(x)]) => Bool(ops::is_odd(*x)),
            (Self::Abs, [Int(x)]) => Int(ops::abs(*x).map_err(error)?),
            (Self::Abs | Self::AbsI64, [Long(x)]) => Long(ops::abs_i64(*x).map_err(error)?),
            (Self::Abs | Self::AbsF64, [Number(x)]) => Number(x.abs()),
            (Self::Clamp, [Int(x), Int(lo), Int(hi)]) => {
                Int(ops::clamp(*x, *lo, *hi).map_err(error)?)
            }
            (Self::Clamp | Self::ClampI64 | Self::ClampF64, [x, lo, hi]) => {
                if args.iter().any(|v| matches!(v, Number(_))) {
                    Number(ops::clamp(number(x)?, number(lo)?, number(hi)?).map_err(error)?)
                } else {
                    let long = |v: &Value| match v {
                        Int(i) => Ok(i64::from(*i)),
                        Long(n) => Ok(*n),
                        _ => Err(self.wrong_type(pos)),
                    };
                    Long(ops::clamp(long(x)?, long(lo)?, long(hi)?).map_err(error)?)
                }
            }
            (Self::IsNaN, [x]) => Bool(number(x)?.is_nan()),
            (Self::IsFinite, [x]) => Bool(number(x)?.is_finite()),
            (Self::IsInfinite, [x]) => Bool(number(x)?.is_infinite()),
            (Self::IsNormal, [x]) => Bool(number(x)?.is_normal()),
            (Self::IsSubnormal, [x]) => Bool(number(x)?.is_subnormal()),
            (Self::IsNegativeZero, [x]) => Bool(ops::is_negative_zero(number(x)?)),
            (Self::Floor, [x]) => Number(number(x)?.floor()),
            (Self::Ceil, [x]) => Number(number(x)?.ceil()),
            (Self::Trunc, [x]) => Number(number(x)?.trunc()),
            (Self::Round, [x]) => Number(number(x)?.round_ties_even()),
            (Self::Sqrt, [x]) => Number(number(x)?.sqrt()),
            (Self::Elementary(op), [x]) if op != elementary::Op::Atan2 => {
                Number(op.apply(number(x)?, 0.0))
            }
            (Self::Elementary(op @ elementary::Op::Atan2), [x, y]) => {
                Number(op.apply(number(x)?, number(y)?))
            }
            (Self::IsAlphabetic, [Text(s)]) => Bool(ops::is_alphabetic(s)),
            (Self::IsAlphanumeric, [Text(s)]) => Bool(ops::is_alphanumeric(s)),
            (Self::IsWhitespace, [Text(s)]) => Bool(ops::is_whitespace(s)),
            (Self::QuoteChar, [Text(s)]) => Text(ops::quote_char(s).map_err(error)?.into()),
            (Self::IsAscii, [Text(s)]) => Bool(ops::is_ascii(s)),
            (Self::Utf8Length | Self::ByteLength, [Text(s)]) => Int(s.len() as i32),
            (Self::Utf8ByteAt | Self::ByteAt, [Text(s), Int(i)]) => {
                Int(ops::byte_at(s, *i).map_err(error)?)
            }
            (Self::Utf8Char, [Int(word), Int(size)]) => {
                Text(ops::utf8_char(*word, *size).map_err(error)?.into())
            }
            (Self::HashString, [Text(s)]) => Int(ops::hash_string(s)),
            (Self::ToUpper, [Text(s)]) => Text(ops::to_upper(s).map_err(error)?.into()),
            (Self::ToLower, [Text(s)]) => Text(ops::to_lower(s).map_err(error)?.into()),
            (Self::CodeAt, [Text(s), Int(i)]) => Int(ops::code_at(s, *i).map_err(error)?),
            (Self::FromCode, [Int(x)]) => Text(ops::from_code(*x).map_err(error)?.into()),
            (Self::Buffer, [Int(n)]) => Value::Buffer(resource::Buffer::new(*n).map_err(error)?),
            (Self::BorrowRead | Self::BorrowWrite, [Value::Buffer(b)]) => Value::Lease(
                b.acquire(matches!(self, Self::BorrowWrite))
                    .map_err(error)?,
            ),
            (Self::Read, [Value::Lease(l), Int(i)]) => Int(l.read(*i).map_err(error)?),
            (Self::Write, [Value::Lease(l), Int(i), Int(v)]) => {
                Int(l.write(*i, *v).map_err(error)?)
            }
            (Self::Release, [Value::Lease(l)]) => Bool(l.release()),
            (Self::Close, [Value::Buffer(b)]) => Bool(b.close()),
            (Self::TryClose, [Value::Buffer(b)]) => Bool(b.try_close()),
            (Self::Transfer, [Value::Buffer(b)]) => Value::Buffer(b.transfer().map_err(error)?),
            (Self::TryTransfer, [Value::Buffer(b)]) => Value::Buffer(b.try_transfer()),
            (Self::State, [Value::Buffer(b)]) => Text(b.state().into()),
            (Self::Slot, []) => Value::TaskSlot(task::Slot::default()),
            (Self::Submit, [Value::TaskSlot(s), Value::Buffer(b)]) => Value::Ticket(s.submit(b)),
            (Self::Pending, [Value::TaskSlot(s)]) => Bool(s.pending()),
            (Self::Receive, [Value::TaskSlot(s)]) => Value::Buffer(s.receive().map_err(error)?),
            (Self::Shutdown, [Value::TaskSlot(s)]) => Bool(s.shutdown()),
            (Self::Cancel, [Value::Ticket(t)]) => Bool(t.cancel()),
            (Self::Status, [Value::Ticket(t)]) => Text(t.status().into()),
            (Self::StartScan, [Value::TaskSlot(s)]) => {
                Value::Work(worker::start_scan(s).map_err(error)?)
            }
            (Self::PlanRangeScan, [Value::Buffer(b), Int(lo), Int(hi)]) => {
                Value::Work(worker::plan_range_scan(b, *lo, *hi).map_err(error)?)
            }
            (Self::PlanReadScan, [Value::Buffer(b)]) => {
                Value::Work(worker::plan_read_scan(b).map_err(error)?)
            }
            (Self::PlanWriteMap, [Value::Buffer(b), Int(lo), Int(hi), Value::Kernel(kernel)]) => {
                Value::Work(worker::plan_write_map(b, *lo, *hi, kernel.map()).map_err(error)?)
            }
            (Self::PlanScan, [Value::TaskSlot(s)]) => {
                Value::Work(worker::plan_scan(s).map_err(error)?)
            }
            (Self::PlanMap, [Value::TaskSlot(s), Value::Kernel(kernel)]) => {
                Value::Work(worker::plan_map(s, kernel.map()).map_err(error)?)
            }
            (Self::RunPlan, []) => Bool(worker::run_plan().map_err(error)?),
            (Self::After, [Value::Work(w), Value::Work(a)]) => Bool(
                worker::after(w, a, None, false, &format!("{source}:{pos}"))
                    .map_err(|e| pos.error(e))?,
            ),
            (
                Self::AfterBoth | Self::AfterEither,
                [Value::Work(w), Value::Work(a), Value::Work(b)],
            ) => Bool(
                worker::after(
                    w,
                    a,
                    Some(b),
                    self == Self::AfterEither,
                    &format!("{source}:{pos}"),
                )
                .map_err(|e| pos.error(e))?,
            ),
            (Self::StartMap, [Value::TaskSlot(s), Value::Kernel(kernel)]) => {
                Value::Work(worker::start_map(s, kernel.map()).map_err(error)?)
            }
            (Self::RequestStop, [Value::Work(w)]) => Bool(w.request_stop()),
            (Self::Joined, [Value::Work(w)]) => Bool(w.joined()),
            (Self::Join, [Value::Work(w)]) => Text(w.join().map_err(error)?.into()),
            (Self::JoinFor, [Value::Work(w), Int(ms)]) => {
                Text(w.join_for(*ms).map_err(error)?.into())
            }
            (Self::SetDeadline, [Int(ms)]) => Bool(worker::set_deadline(*ms).map_err(error)?),
            (Self::CancelGroup, []) => Bool(worker::cancel_group().map_err(error)?),
            (Self::ResultBuffer, [Value::Work(w)]) => Value::Buffer(w.result().map_err(error)?),
            _ => return Err(self.wrong_type(pos)),
        })
    }

    // One occurrence of each already-lowered argument, in source order. The
    // only Rust identifiers substituted here are selected by the registry.
    pub(crate) fn lower(self, args: &[(Type, String)], location: &str, pos: Pos) -> Result<String> {
        let (params, _) = self.signature();
        if args.len() != params.len()
            || args
                .iter()
                .zip(params)
                .any(|((ty, _), expected)| *expected != Type::Dynamic && ty != expected)
        {
            return Err(self.wrong_type(pos));
        }
        let a = args.first().map_or("", |(_, text)| text.as_str());
        let b = || &args[1].1;
        let checked = |call: String| format!("{call}.unwrap_or_else(|e| fail({location}, e))");
        let text = |call| format!("Rc::<str>::from({})", checked(call));
        Ok(match self {
            Self::Net(_) => return Err(pos.error("std.net requires the VM")),
            Self::Industrial(_) => return Err(pos.error("industrial module requires the VM")),
            Self::Tui(_) => return Err(pos.error("std.tui requires the VM")),
            Self::Numeric(_) => return Err(pos.error("std.numeric requires the VM")),
            Self::Regex(_) => return Err(pos.error("std.regex requires the VM")),
            Self::MakeDir | Self::RemoveDir => format!(
                "Array::new(jx_fs::edit_dir(&({a}), {}))",
                self == Self::MakeDir
            ),
            Self::ReadDir => format!("Array::new(jx_fs::read_dir(&({a}), {}))", b()),
            Self::CurrentDir => "Array::new(jx_fs::current_dir())".into(),
            Self::GetEnv => format!("Array::new(jx_fs::get_env(&({a})))"),
            Self::UnixMillis => checked("jx_system::unix_millis()".into()),
            Self::MonotonicNanos => checked("jx_system::monotonic_nanos()".into()),
            Self::SecureI32 => checked("jx_system::secure_i32()".into()),
            Self::ProcessId => "(std::process::id() as i32)".into(),
            Self::RunProcess => format!(
                "Array::new(jx_fs::run_process(&({a}), &({}).0.borrow().data().0))",
                b()
            ),
            Self::ReadText => format!("Array::new(jx_fs::read_text(&({a}), {}))", b()),
            Self::JoinPath => format!("Array::new(jx_fs::join_path(&({a}), &({})))", b()),
            Self::ReplaceTextIfUnchanged => {
                return Err(pos.error("replaceTextIfUnchanged requires the VM"));
            }
            Self::WriteTextNew => format!("Array::new(jx_fs::write_text_new(&({a}), &({})))", b()),
            Self::ReadStdin => format!("Array::new(jx_fs::read_stdin({a}))"),
            Self::WriteStdout => format!("Array::new(jx_fs::write_stdout(&({a})))"),
            Self::WriteStderr => format!("Array::new(jx_fs::write_stderr(&({a})))"),
            Self::ArgCount => "jx_fs::arg_count()".into(),
            Self::Arg => format!("Array::new(jx_fs::arg({a}))"),
            Self::SetExitCode => checked(format!("jx_fs::set_exit_code({a})")),
            Self::DeepEqual => format!("deep_equal({a}, {}, {location})", b()),
            #[cfg(feature = "c-abi-probe")]
            Self::ProbeMix => format!("jx_abi::mix({a}, {}, {})", b(), args[2].1),
            #[cfg(feature = "c-abi-probe")]
            Self::ProbeSum => format!("jx_abi::byte_sum(&({a}), {})", b()),
            Self::Min => format!("jx_std::min({a}, {})", b()),
            Self::Max => format!("jx_std::max({a}, {})", b()),
            Self::IsEven => format!("jx_std::is_even({a})"),
            Self::IsOdd => format!("jx_std::is_odd({a})"),
            Self::Abs => checked(format!("jx_std::abs({a})")),
            Self::AbsI64 => checked(format!("jx_std::abs_i64({a})")),
            Self::AbsF64 => format!("f64::abs({a})"),
            Self::Clamp | Self::ClampI64 | Self::ClampF64 => {
                checked(format!("jx_std::clamp({a}, {}, {})", b(), args[2].1))
            }
            Self::IsNaN => format!("f64::is_nan({a})"),
            Self::IsFinite => format!("f64::is_finite({a})"),
            Self::IsInfinite => format!("f64::is_infinite({a})"),
            Self::IsNormal => format!("f64::is_normal({a})"),
            Self::IsSubnormal => format!("f64::is_subnormal({a})"),
            Self::IsNegativeZero => format!("jx_std::is_negative_zero({a})"),
            Self::Floor => format!("f64::floor({a})"),
            Self::Ceil => format!("f64::ceil({a})"),
            Self::Trunc => format!("f64::trunc({a})"),
            Self::Round => format!("f64::round_ties_even({a})"),
            Self::Sqrt => format!("f64::sqrt({a})"),
            Self::Elementary(op) => {
                let second = if op == elementary::Op::Atan2 {
                    b().as_str()
                } else {
                    "0.0"
                };
                format!("jx_elementary::eval({}, {a}, {second})", op as u32)
            }
            Self::IsAlphabetic => format!("jx_std::is_alphabetic(&({a}))"),
            Self::IsAlphanumeric => format!("jx_std::is_alphanumeric(&({a}))"),
            Self::IsWhitespace => format!("jx_std::is_whitespace(&({a}))"),
            Self::QuoteChar => text(format!("jx_std::quote_char(&({a}))")),
            Self::IsAscii => format!("jx_std::is_ascii(&({a}))"),
            Self::Utf8Length | Self::ByteLength => format!("(({a}).len() as i32)"),
            Self::Utf8ByteAt | Self::ByteAt => checked(format!("jx_std::byte_at(&({a}), {})", b())),
            Self::Utf8Char => text(format!("jx_std::utf8_char({a}, {})", b())),
            Self::HashString => format!("jx_std::hash_string(&({a}))"),
            Self::ToUpper => text(format!("jx_std::to_upper(&({a}))")),
            Self::ToLower => text(format!("jx_std::to_lower(&({a}))")),
            Self::CodeAt => checked(format!("jx_std::code_at(&({a}), {})", b())),
            Self::FromCode => text(format!("jx_std::from_code({a})")),
            Self::Buffer => checked(format!("resource::Buffer::new({a})")),
            Self::BorrowRead | Self::BorrowWrite => checked(format!(
                "({a}).acquire({})",
                matches!(self, Self::BorrowWrite)
            )),
            // An owned receiver local ends at this call, even in a larger
            // expression. A temporary lease must not survive into the next argument.
            Self::Read => checked(format!("{{ let lease = {a}; lease.read({}) }}", b())),
            Self::Write => checked(format!(
                "{{ let lease = {a}; lease.write({}, {}) }}",
                b(),
                args[2].1
            )),
            Self::Release => format!("({a}).release()"),
            Self::Close => format!("({a}).close()"),
            Self::TryClose => format!("({a}).try_close()"),
            Self::Transfer => checked(format!("({a}).transfer()")),
            Self::TryTransfer => format!("({a}).try_transfer()"),
            Self::State => format!("Rc::<str>::from(({a}).state())"),
            Self::Slot => "task::Slot::default()".into(),
            // End temporary slot ownership at the call, not at the end of
            // an outer print, argument list, or expression.
            Self::Submit => format!("{{ let slot = {a}; slot.submit(&({})) }}", b()),
            Self::Receive => checked(format!("{{ let slot = {a}; slot.receive() }}")),
            Self::Pending => format!("{{ let slot = {a}; slot.pending() }}"),
            Self::Shutdown => format!("{{ let slot = {a}; slot.shutdown() }}"),
            Self::Cancel => format!("({a}).cancel()"),
            Self::Status => format!("Rc::<str>::from(({a}).status())"),
            Self::StartScan => checked(format!("{{ let slot = {a}; worker::start_scan(&slot) }}")),
            Self::PlanScan => checked(format!("{{ let slot = {a}; worker::plan_scan(&slot) }}")),
            Self::PlanReadScan => checked(format!("worker::plan_read_scan(&({a}))")),
            Self::PlanRangeScan => checked(format!(
                "worker::plan_range_scan(&({a}), {}, {})",
                b(),
                args[2].1
            )),
            Self::PlanWriteMap => checked(format!(
                "worker::plan_write_map(&({a}), {}, {}, {})",
                b(),
                args[2].1,
                args[3].1
            )),
            Self::PlanMap => checked(format!(
                "{{ let slot = {a}; worker::plan_map(&slot, {}) }}",
                b()
            )),
            Self::RunPlan => checked("worker::run_plan()".into()),
            Self::After | Self::AfterBoth | Self::AfterEither => {
                let other = args
                    .get(2)
                    .map_or_else(|| "None".into(), |(_, c)| format!("Some(&({c}))"));
                format!(
                    "worker::after(&({a}), &({}), {other}, {}, {location}).unwrap_or_else(|e| fail({location}, &e))",
                    b(),
                    self == Self::AfterEither
                )
            }
            Self::StartMap => checked(format!(
                "{{ let slot = {a}; worker::start_map(&slot, {}) }}",
                b()
            )),
            Self::RequestStop => format!("({a}).request_stop()"),
            Self::Joined => format!("({a}).joined()"),
            Self::Join => text(format!("({a}).join()")),
            Self::JoinFor => text(format!("({a}).join_for({})", b())),
            Self::SetDeadline => checked(format!("worker::set_deadline({a})")),
            Self::CancelGroup => checked("worker::cancel_group()".into()),
            Self::ResultBuffer => checked(format!("({a}).result()")),
        })
    }
}
