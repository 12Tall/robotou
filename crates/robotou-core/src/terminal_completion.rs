//! Shared, bounded terminal-completion values, explicit paths, and native I/O seams.
//!
//! This module is a dormant foundation. It never evaluates shell text, reads the process
//! environment, starts a process, or selects the terminal popup provider.

use std::fmt;
use std::fs::{File, ReadDir};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[cfg(test)]
use std::cell::RefCell;

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use crate::shell_integration::{PathFlavor, ShellKind};

const MAX_PREFIX_BYTES: usize = 4096;
const MAX_VALUE_BYTES: usize = 1024;
const MAX_PATH_BYTES: usize = 4096;
const MAX_RESULTS: usize = 100;
const MAX_BATCH_BYTES: usize = 61_440;
const MAX_SPEC_BYTES: usize = 8192;

#[cfg(test)]
#[derive(Default)]
struct DeserializationObservation {
    active: bool,
    largest_string: usize,
    materialized_candidates: usize,
    candidate_clones: usize,
    largest_allocation: usize,
}
#[cfg(test)]
std::thread_local! {
    static DESERIALIZATION_OBSERVATION: RefCell<DeserializationObservation> = RefCell::default();
}
#[cfg(test)]
struct DeserializationObservationGuard;
#[cfg(test)]
impl DeserializationObservationGuard {
    fn new() -> Self {
        DESERIALIZATION_OBSERVATION.with(|state| {
            *state.borrow_mut() = DeserializationObservation {
                active: true,
                ..DeserializationObservation::default()
            };
        });
        Self
    }
    fn read<T>(&self, f: impl FnOnce(&DeserializationObservation) -> T) -> T {
        DESERIALIZATION_OBSERVATION.with(|state| f(&state.borrow()))
    }
}
#[cfg(test)]
impl Drop for DeserializationObservationGuard {
    fn drop(&mut self) {
        DESERIALIZATION_OBSERVATION.with(|state| {
            *state.borrow_mut() = DeserializationObservation::default();
        });
    }
}
#[cfg(test)]
fn observe_deserialization(f: impl FnOnce(&mut DeserializationObservation)) {
    DESERIALIZATION_OBSERVATION.with(|state| {
        let mut state = state.borrow_mut();
        if state.active {
            f(&mut state);
        }
    });
}
#[cfg(test)]
struct ObservedAllocator;
#[cfg(test)]
unsafe impl std::alloc::GlobalAlloc for ObservedAllocator {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        observe_deserialization(|state| {
            state.largest_allocation = state.largest_allocation.max(layout.size());
        });
        // SAFETY: this wrapper forwards the unchanged allocation request to the system allocator.
        unsafe { std::alloc::System.alloc(layout) }
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: std::alloc::Layout) {
        // SAFETY: `pointer` and `layout` came from the system allocator through `alloc`.
        unsafe { std::alloc::System.dealloc(pointer, layout) }
    }
    unsafe fn realloc(
        &self,
        pointer: *mut u8,
        layout: std::alloc::Layout,
        new_size: usize,
    ) -> *mut u8 {
        observe_deserialization(|state| {
            state.largest_allocation = state.largest_allocation.max(new_size);
        });
        // SAFETY: this wrapper forwards the unchanged reallocation request to the system allocator.
        unsafe { std::alloc::System.realloc(pointer, layout, new_size) }
    }
}
#[cfg(test)]
#[global_allocator]
static OBSERVED_ALLOCATOR: ObservedAllocator = ObservedAllocator;

macro_rules! static_string_enum {
    ($ty:ty, $expecting:literal, {$($name:literal => $value:expr),+ $(,)?}) => {
        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct EnumVisitor;
                impl Visitor<'_> for EnumVisitor {
                    type Value = $ty;
                    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                        formatter.write_str($expecting)
                    }
                    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                        match value {
                            $($name => Ok($value),)+
                            _ => Err(E::custom($expecting)),
                        }
                    }
                }
                deserializer
                    .deserialize_str(EnumVisitor)
                    .map_err(|_| de::Error::custom($expecting))
            }
        }
    };
}

struct BoundedString<const MAX: usize>(String);
impl<'de, const MAX: usize> Deserialize<'de> for BoundedString<MAX> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StringVisitor<const MAX: usize>;
        impl<const MAX: usize> Visitor<'_> for StringVisitor<MAX> {
            type Value = BoundedString<MAX>;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("bounded completion text")
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                if value.len() > MAX {
                    return Err(E::custom("invalid completion text"));
                }
                #[cfg(test)]
                observe_deserialization(|state| {
                    state.largest_string = state.largest_string.max(value.len());
                });
                Ok(BoundedString(value.to_owned()))
            }
            fn visit_borrowed_str<E: de::Error>(self, value: &'_ str) -> Result<Self::Value, E> {
                self.visit_str(value)
            }
            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                if value.len() > MAX {
                    return Err(E::custom("invalid completion text"));
                }
                #[cfg(test)]
                observe_deserialization(|state| {
                    state.largest_string = state.largest_string.max(value.len());
                });
                Ok(BoundedString(value))
            }
        }
        deserializer.deserialize_string(StringVisitor::<MAX>)
    }
}

struct ObjectKey(String);
impl<'de> Deserialize<'de> for ObjectKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct KeyVisitor;
        impl Visitor<'_> for KeyVisitor {
            type Value = ObjectKey;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("completion object field")
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                if value.len() > 16 {
                    return Err(E::custom("invalid completion object field"));
                }
                Ok(ObjectKey(value.to_owned()))
            }
            fn visit_borrowed_str<E: de::Error>(self, value: &'_ str) -> Result<Self::Value, E> {
                self.visit_str(value)
            }
        }
        deserializer.deserialize_identifier(KeyVisitor)
    }
}

struct StaticBool(bool);
impl<'de> Deserialize<'de> for StaticBool {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BoolVisitor;
        impl Visitor<'_> for BoolVisitor {
            type Value = StaticBool;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("completion boolean")
            }
            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(StaticBool(value))
            }
        }
        deserializer
            .deserialize_bool(BoolVisitor)
            .map_err(|_| de::Error::custom("invalid completion boolean"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PathFilter {
    Any,
    Directories,
    Executables,
}
static_string_enum!(PathFilter, "invalid path filter", {
    "any" => PathFilter::Any,
    "directories" => PathFilter::Directories,
    "executables" => PathFilter::Executables,
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostStyle {
    SshDestination,
    BracketedDestination,
    HostPath,
}
static_string_enum!(HostStyle, "invalid host style", {
    "ssh_destination" => HostStyle::SshDestination,
    "bracketed_destination" => HostStyle::BracketedDestination,
    "host_path" => HostStyle::HostPath,
});

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionSource {
    Commands,
    Paths { filter: PathFilter },
    Branches,
    Hosts { style: HostStyle },
}

impl<'de> Deserialize<'de> for CompletionSource {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SourceVisitor;
        impl<'de> Visitor<'de> for SourceVisitor {
            type Value = CompletionSource;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("completion source")
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "commands" => Ok(CompletionSource::Commands),
                    "branches" => Ok(CompletionSource::Branches),
                    _ => Err(E::custom("invalid completion source")),
                }
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                struct SourceKey;
                impl<'de> Deserialize<'de> for SourceKey {
                    fn deserialize<D2: Deserializer<'de>>(d: D2) -> Result<Self, D2::Error> {
                        struct KeyVisitor;
                        impl Visitor<'_> for KeyVisitor {
                            type Value = SourceKey;
                            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                                f.write_str("completion source field")
                            }
                            fn visit_str<E: de::Error>(
                                self,
                                value: &str,
                            ) -> Result<Self::Value, E> {
                                matches!(value, "paths" | "hosts")
                                    .then_some(SourceKey)
                                    .ok_or_else(|| E::custom("invalid completion source"))
                            }
                        }
                        d.deserialize_identifier(KeyVisitor)
                    }
                }
                struct Payload<T>(T);
                impl<'de> Deserialize<'de> for Payload<PathFilter> {
                    fn deserialize<D2: Deserializer<'de>>(d: D2) -> Result<Self, D2::Error> {
                        struct PayloadVisitor;
                        impl<'de> Visitor<'de> for PayloadVisitor {
                            type Value = Payload<PathFilter>;
                            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                                f.write_str("path source object")
                            }
                            fn visit_map<A: MapAccess<'de>>(
                                self,
                                mut map: A,
                            ) -> Result<Self::Value, A::Error> {
                                let Some(key) = map.next_key::<ObjectKey>()? else {
                                    return Err(de::Error::custom("invalid completion source"));
                                };
                                if key.0 != "filter" {
                                    return Err(de::Error::custom("invalid completion source"));
                                }
                                let value = map.next_value::<PathFilter>()?;
                                if map.next_key::<de::IgnoredAny>()?.is_some() {
                                    return Err(de::Error::custom("invalid completion source"));
                                }
                                Ok(Payload(value))
                            }
                        }
                        d.deserialize_map(PayloadVisitor)
                    }
                }
                impl<'de> Deserialize<'de> for Payload<HostStyle> {
                    fn deserialize<D2: Deserializer<'de>>(d: D2) -> Result<Self, D2::Error> {
                        struct PayloadVisitor;
                        impl<'de> Visitor<'de> for PayloadVisitor {
                            type Value = Payload<HostStyle>;
                            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                                f.write_str("host source object")
                            }
                            fn visit_map<A: MapAccess<'de>>(
                                self,
                                mut map: A,
                            ) -> Result<Self::Value, A::Error> {
                                let Some(key) = map.next_key::<ObjectKey>()? else {
                                    return Err(de::Error::custom("invalid completion source"));
                                };
                                if key.0 != "style" {
                                    return Err(de::Error::custom("invalid completion source"));
                                }
                                let value = map.next_value::<HostStyle>()?;
                                if map.next_key::<de::IgnoredAny>()?.is_some() {
                                    return Err(de::Error::custom("invalid completion source"));
                                }
                                Ok(Payload(value))
                            }
                        }
                        d.deserialize_map(PayloadVisitor)
                    }
                }
                let Some(key) = map.next_key::<ObjectKey>()? else {
                    return Err(de::Error::custom("invalid completion source"));
                };
                let source = match key.0.as_str() {
                    "paths" => CompletionSource::Paths {
                        filter: map.next_value::<Payload<PathFilter>>()?.0,
                    },
                    "hosts" => CompletionSource::Hosts {
                        style: map.next_value::<Payload<HostStyle>>()?.0,
                    },
                    _ => return Err(de::Error::custom("invalid completion source")),
                };
                if map.next_key::<SourceKey>()?.is_some() {
                    return Err(de::Error::custom("invalid completion source"));
                }
                Ok(source)
            }
        }
        deserializer
            .deserialize_any(SourceVisitor)
            .map_err(|_| de::Error::custom("invalid completion source"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ValidationError {
    TooLong,
    ForbiddenCharacter,
    InvalidShape,
    UnsupportedFlavor,
    TooMany,
    TooLarge,
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLong => "value too long",
            Self::ForbiddenCharacter => "forbidden character",
            Self::InvalidShape => "invalid shape",
            Self::UnsupportedFlavor => "unsupported flavor",
            Self::TooMany => "too many values",
            Self::TooLarge => "encoded value too large",
        })
    }
}

impl std::error::Error for ValidationError {}

fn valid_text(text: &str) -> bool {
    !text.chars().any(|c| {
        c.is_control()
            || matches!(
                c,
                '\u{2028}'
                    | '\u{2029}'
                    | '\u{202a}'
                    | '\u{202b}'
                    | '\u{202c}'
                    | '\u{202d}'
                    | '\u{202e}'
                    | '\u{2066}'
                    | '\u{2067}'
                    | '\u{2068}'
                    | '\u{2069}'
            )
    })
}

fn validate_text(text: &str, max: usize, empty_ok: bool) -> Result<(), ValidationError> {
    if text.len() > max {
        return Err(ValidationError::TooLong);
    }
    if !empty_ok && text.is_empty() {
        return Err(ValidationError::InvalidShape);
    }
    if !valid_text(text) {
        return Err(ValidationError::ForbiddenCharacter);
    }
    Ok(())
}

#[derive(Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompletionSpec {
    source: CompletionSource,
    prefix: String,
}

impl CompletionSpec {
    /// Decode an untrusted JSON spec. Check the frame before serde_json can allocate
    /// scratch space for escaped text; a serde visitor only sees the decoded value.
    pub fn from_json_slice(bytes: &[u8]) -> Result<Self, ValidationError> {
        if bytes.len() > MAX_SPEC_BYTES {
            return Err(ValidationError::TooLarge);
        }
        serde_json::from_slice(bytes).map_err(|_| ValidationError::InvalidShape)
    }

    pub fn new(source: CompletionSource, prefix: String) -> Result<Self, ValidationError> {
        let value = Self { source, prefix };
        value.validate()?;
        Ok(value)
    }

    pub fn source(&self) -> &CompletionSource {
        &self.source
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        validate_text(&self.prefix, MAX_PREFIX_BYTES, true)?;
        if candidate_json_bytes(self) > MAX_SPEC_BYTES {
            return Err(ValidationError::TooLarge);
        }
        Ok(())
    }

    #[doc(hidden)]
    pub fn retained_bytes(&self) -> usize {
        self.prefix.capacity()
    }

    #[doc(hidden)]
    pub fn prefix_capacity(&self) -> usize {
        self.prefix.capacity()
    }
}

impl fmt::Debug for CompletionSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompletionSpec")
            .field("source", &self.source)
            .field("prefix_bytes", &self.prefix.len())
            .finish()
    }
}

impl<'de> Deserialize<'de> for CompletionSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SpecVisitor;
        impl<'de> Visitor<'de> for SpecVisitor {
            type Value = CompletionSpec;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("completion spec object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut source = None;
                let mut prefix = None;
                while let Some(key) = map.next_key::<ObjectKey>()? {
                    match key.0.as_str() {
                        "source" if source.is_none() => source = Some(map.next_value()?),
                        "prefix" if prefix.is_none() => {
                            prefix = Some(map.next_value::<BoundedString<MAX_PREFIX_BYTES>>()?.0)
                        }
                        _ => return Err(de::Error::custom("invalid completion spec")),
                    }
                }
                CompletionSpec::new(
                    source.ok_or_else(|| de::Error::custom("invalid completion spec"))?,
                    prefix.ok_or_else(|| de::Error::custom("invalid completion spec"))?,
                )
                .map_err(|_| de::Error::custom("invalid completion spec"))
            }
        }
        deserializer
            .deserialize_map(SpecVisitor)
            .map_err(|_| de::Error::custom("invalid completion spec"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    Command,
    Directory,
    File,
    Branch,
    Host,
}
static_string_enum!(CandidateKind, "invalid candidate kind", {
    "command" => CandidateKind::Command,
    "directory" => CandidateKind::Directory,
    "file" => CandidateKind::File,
    "branch" => CandidateKind::Branch,
    "host" => CandidateKind::Host,
});

#[derive(PartialEq, Eq, Hash, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompletionCandidate {
    value: String,
    kind: CandidateKind,
}

impl Clone for CompletionCandidate {
    fn clone(&self) -> Self {
        #[cfg(test)]
        observe_deserialization(|state| state.candidate_clones += 1);
        Self {
            value: self.value.clone(),
            kind: self.kind,
        }
    }
}

impl CompletionCandidate {
    pub fn new(value: String, kind: CandidateKind) -> Result<Self, ValidationError> {
        validate_text(&value, MAX_VALUE_BYTES, false)?;
        if kind == CandidateKind::Directory && !value.ends_with(['/', '\\']) {
            return Err(ValidationError::InvalidShape);
        }
        Ok(Self { value, kind })
    }

    pub fn value(&self) -> &str {
        &self.value
    }

    pub fn kind(&self) -> CandidateKind {
        self.kind
    }

    #[doc(hidden)]
    pub fn retained_bytes(&self) -> usize {
        self.value.capacity()
    }

    #[doc(hidden)]
    pub fn value_capacity(&self) -> usize {
        self.value.capacity()
    }
}

impl fmt::Debug for CompletionCandidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompletionCandidate")
            .field("kind", &self.kind)
            .field("value_bytes", &self.value.len())
            .finish()
    }
}

impl<'de> Deserialize<'de> for CompletionCandidate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CandidateVisitor;
        impl<'de> Visitor<'de> for CandidateVisitor {
            type Value = CompletionCandidate;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("completion candidate object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut value = None;
                let mut kind = None;
                while let Some(key) = map.next_key::<ObjectKey>()? {
                    match key.0.as_str() {
                        "value" if value.is_none() => {
                            value = Some(map.next_value::<BoundedString<MAX_VALUE_BYTES>>()?.0)
                        }
                        "kind" if kind.is_none() => kind = Some(map.next_value()?),
                        _ => return Err(de::Error::custom("invalid completion candidate")),
                    }
                }
                let candidate = CompletionCandidate::new(
                    value.ok_or_else(|| de::Error::custom("invalid completion candidate"))?,
                    kind.ok_or_else(|| de::Error::custom("invalid completion candidate"))?,
                )
                .map_err(|_| de::Error::custom("invalid completion candidate"))?;
                #[cfg(test)]
                observe_deserialization(|state| state.materialized_candidates += 1);
                Ok(candidate)
            }
        }
        deserializer
            .deserialize_map(CandidateVisitor)
            .map_err(|_| de::Error::custom("invalid completion candidate"))
    }
}

#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CompletionBatch {
    candidates: Vec<CompletionCandidate>,
    truncated: bool,
}

impl CompletionBatch {
    /// Decode an untrusted JSON batch. Check the frame before serde_json can allocate
    /// scratch space for escaped text; a serde visitor only sees the decoded value.
    pub fn from_json_slice(bytes: &[u8]) -> Result<Self, ValidationError> {
        if bytes.len() > MAX_BATCH_BYTES {
            return Err(ValidationError::TooLarge);
        }
        serde_json::from_slice(bytes).map_err(|_| ValidationError::InvalidShape)
    }

    pub fn new(
        candidates: Vec<CompletionCandidate>,
        truncated: bool,
    ) -> Result<Self, ValidationError> {
        let value = Self {
            candidates,
            truncated,
        };
        value.validate()?;
        Ok(value)
    }

    pub fn candidates(&self) -> &[CompletionCandidate] {
        &self.candidates
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.candidates.len() > MAX_RESULTS {
            return Err(ValidationError::TooMany);
        }
        let mut previous: Option<(&str, CandidateKind)> = None;
        for candidate in &self.candidates {
            validate_text(candidate.value(), MAX_VALUE_BYTES, false)?;
            let current = (candidate.value(), candidate.kind());
            if previous.is_some_and(|old| old >= current) {
                return Err(ValidationError::InvalidShape);
            }
            previous = Some(current);
        }
        if candidate_json_bytes(self) > MAX_BATCH_BYTES {
            return Err(ValidationError::TooLarge);
        }
        Ok(())
    }

    #[doc(hidden)]
    pub fn retained_bytes(&self) -> usize {
        self.candidates.capacity() * std::mem::size_of::<CompletionCandidate>()
            + self
                .candidates
                .iter()
                .map(CompletionCandidate::retained_bytes)
                .sum::<usize>()
    }

    #[doc(hidden)]
    pub fn candidates_capacity(&self) -> usize {
        self.candidates.capacity()
    }
}

impl fmt::Debug for CompletionBatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompletionBatch")
            .field("candidate_count", &self.candidates.len())
            .field("encoded_bytes", &candidate_json_bytes(self))
            .field("truncated", &self.truncated)
            .finish()
    }
}

impl<'de> Deserialize<'de> for CompletionBatch {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        enum Field {
            Candidates,
            Truncated,
        }
        impl<'de> Deserialize<'de> for Field {
            fn deserialize<D2: Deserializer<'de>>(d: D2) -> Result<Self, D2::Error> {
                struct FV;
                impl Visitor<'_> for FV {
                    type Value = Field;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        f.write_str("completion batch field")
                    }
                    fn visit_str<E: de::Error>(self, v: &str) -> Result<Field, E> {
                        match v {
                            "candidates" => Ok(Field::Candidates),
                            "truncated" => Ok(Field::Truncated),
                            _ => Err(E::custom("unknown completion batch field")),
                        }
                    }
                }
                d.deserialize_identifier(FV)
            }
        }
        struct BatchVisitor;
        impl<'de> Visitor<'de> for BatchVisitor {
            type Value = CompletionBatch;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("completion batch")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut candidates = None;
                let mut truncated = None;
                while let Some(field) = map.next_key::<Field>()? {
                    match field {
                        Field::Candidates => {
                            if candidates.is_some() {
                                return Err(de::Error::custom("duplicate completion batch field"));
                            }
                            candidates = Some(map.next_value::<BoundedCandidates>()?.0);
                        }
                        Field::Truncated => {
                            if truncated.is_some() {
                                return Err(de::Error::custom("duplicate completion batch field"));
                            }
                            truncated = Some(
                                map.next_value::<StaticBool>()
                                    .map_err(|_| de::Error::custom("invalid completion batch"))?
                                    .0,
                            );
                        }
                    }
                }
                CompletionBatch::new(
                    candidates
                        .ok_or_else(|| de::Error::custom("missing completion batch field"))?,
                    truncated.ok_or_else(|| de::Error::custom("missing completion batch field"))?,
                )
                .map_err(|_| de::Error::custom("invalid completion batch"))
            }
        }
        struct BoundedCandidates(Vec<CompletionCandidate>);
        impl<'de> Deserialize<'de> for BoundedCandidates {
            fn deserialize<D2: Deserializer<'de>>(d: D2) -> Result<Self, D2::Error> {
                struct V;
                impl<'de> Visitor<'de> for V {
                    type Value = BoundedCandidates;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        f.write_str("bounded candidates")
                    }
                    fn visit_seq<S: SeqAccess<'de>>(
                        self,
                        mut seq: S,
                    ) -> Result<Self::Value, S::Error> {
                        if seq.size_hint().is_some_and(|n| n > MAX_RESULTS) {
                            return Err(de::Error::custom("too many completion candidates"));
                        }
                        let mut out =
                            Vec::with_capacity(seq.size_hint().unwrap_or(0).min(MAX_RESULTS));
                        while out.len() < MAX_RESULTS {
                            let Some(value) = seq
                                .next_element::<CompletionCandidate>()
                                .map_err(|_| de::Error::custom("invalid completion batch"))?
                            else {
                                return Ok(BoundedCandidates(out));
                            };
                            out.push(value);
                        }
                        struct RejectElement;
                        impl<'de> DeserializeSeed<'de> for RejectElement {
                            type Value = ();
                            fn deserialize<D3: Deserializer<'de>>(
                                self,
                                _deserializer: D3,
                            ) -> Result<Self::Value, D3::Error> {
                                Err(de::Error::custom("too many completion candidates"))
                            }
                        }
                        match seq.next_element_seed(RejectElement) {
                            Ok(None) => Ok(BoundedCandidates(out)),
                            Ok(Some(())) => unreachable!(),
                            Err(_) => Err(de::Error::custom("too many completion candidates")),
                        }
                    }
                }
                d.deserialize_seq(V)
                    .map_err(|_| de::Error::custom("invalid completion candidates"))
            }
        }
        deserializer
            .deserialize_struct(
                "CompletionBatch",
                &["candidates", "truncated"],
                BatchVisitor,
            )
            .map_err(|_| de::Error::custom("invalid completion batch"))
    }
}

fn candidate_json_bytes<T: Serialize>(value: &T) -> usize {
    struct Count(usize);
    impl io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    if serde_json::to_writer(&mut count, value).is_err() {
        usize::MAX
    } else {
        count.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativePathFlavor {
    Unix,
    Windows,
}
static_string_enum!(NativePathFlavor, "invalid native path flavor", {
    "unix" => NativePathFlavor::Unix,
    "windows" => NativePathFlavor::Windows,
});

#[derive(Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShellPath {
    flavor: PathFlavor,
    text: String,
}
impl ShellPath {
    pub fn new(flavor: PathFlavor, text: String) -> Result<Self, ValidationError> {
        validate_text(&text, MAX_PATH_BYTES, true)?;
        Ok(Self { flavor, text })
    }
    pub fn flavor(&self) -> PathFlavor {
        self.flavor
    }
    pub fn text(&self) -> &str {
        &self.text
    }
    #[doc(hidden)]
    pub fn retained_bytes(&self) -> usize {
        self.text.capacity()
    }
    #[doc(hidden)]
    pub fn text_capacity(&self) -> usize {
        self.text.capacity()
    }
}
impl fmt::Debug for ShellPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShellPath")
            .field("flavor", &self.flavor)
            .field("text_bytes", &self.text.len())
            .finish()
    }
}
impl<'de> Deserialize<'de> for ShellPath {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct PathVisitor;
        impl<'de> Visitor<'de> for PathVisitor {
            type Value = ShellPath;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("shell path object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut flavor = None;
                let mut text = None;
                while let Some(key) = map.next_key::<ObjectKey>()? {
                    match key.0.as_str() {
                        "flavor" if flavor.is_none() => flavor = Some(map.next_value()?),
                        "text" if text.is_none() => {
                            text = Some(map.next_value::<BoundedString<MAX_PATH_BYTES>>()?.0)
                        }
                        _ => return Err(de::Error::custom("invalid shell path")),
                    }
                }
                ShellPath::new(
                    flavor.ok_or_else(|| de::Error::custom("invalid shell path"))?,
                    text.ok_or_else(|| de::Error::custom("invalid shell path"))?,
                )
                .map_err(|_| de::Error::custom("invalid shell path"))
            }
        }
        d.deserialize_map(PathVisitor)
            .map_err(|_| de::Error::custom("invalid shell path"))
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativePath {
    flavor: NativePathFlavor,
    text: String,
}
impl NativePath {
    pub fn new(flavor: NativePathFlavor, text: String) -> Result<Self, ValidationError> {
        validate_text(&text, MAX_PATH_BYTES, false)?;
        if !native_absolute(flavor, &text) {
            return Err(ValidationError::InvalidShape);
        }
        Ok(Self { flavor, text })
    }
    pub fn flavor(&self) -> NativePathFlavor {
        self.flavor
    }
    pub fn text(&self) -> &str {
        &self.text
    }
    #[doc(hidden)]
    pub fn retained_bytes(&self) -> usize {
        self.text.capacity()
    }
    #[doc(hidden)]
    pub fn text_capacity(&self) -> usize {
        self.text.capacity()
    }
}
impl fmt::Debug for NativePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativePath")
            .field("flavor", &self.flavor)
            .field("text_bytes", &self.text.len())
            .finish()
    }
}
impl<'de> Deserialize<'de> for NativePath {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct PathVisitor;
        impl<'de> Visitor<'de> for PathVisitor {
            type Value = NativePath;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("native path object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut flavor = None;
                let mut text = None;
                while let Some(key) = map.next_key::<ObjectKey>()? {
                    match key.0.as_str() {
                        "flavor" if flavor.is_none() => flavor = Some(map.next_value()?),
                        "text" if text.is_none() => {
                            text = Some(map.next_value::<BoundedString<MAX_PATH_BYTES>>()?.0)
                        }
                        _ => return Err(de::Error::custom("invalid native path")),
                    }
                }
                NativePath::new(
                    flavor.ok_or_else(|| de::Error::custom("invalid native path"))?,
                    text.ok_or_else(|| de::Error::custom("invalid native path"))?,
                )
                .map_err(|_| de::Error::custom("invalid native path"))
            }
        }
        d.deserialize_map(PathVisitor)
            .map_err(|_| de::Error::custom("invalid native path"))
    }
}
fn native_absolute(flavor: NativePathFlavor, text: &str) -> bool {
    match flavor {
        NativePathFlavor::Unix => text.starts_with('/'),
        NativePathFlavor::Windows => {
            is_windows_absolute(text)
                && !text.starts_with("\\\\")
                && !text.starts_with("//")
                && !text.starts_with("\\\\?\\")
        }
    }
}
fn is_windows_absolute(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\')
}

#[derive(Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MappedPath {
    shell: ShellPath,
    native: NativePath,
}
impl MappedPath {
    pub fn new(shell: ShellPath, native: NativePath) -> Result<Self, ValidationError> {
        let compatible = matches!(
            (shell.flavor, native.flavor),
            (PathFlavor::Unix, NativePathFlavor::Unix)
                | (
                    PathFlavor::Windows | PathFlavor::Msys,
                    NativePathFlavor::Windows
                )
        );
        if !compatible {
            return Err(ValidationError::UnsupportedFlavor);
        };
        Ok(Self { shell, native })
    }
    pub fn shell(&self) -> &ShellPath {
        &self.shell
    }
    pub fn native(&self) -> &NativePath {
        &self.native
    }
    #[doc(hidden)]
    pub fn retained_bytes(&self) -> usize {
        self.shell.retained_bytes() + self.native.retained_bytes()
    }
}
impl fmt::Debug for MappedPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MappedPath")
            .field("shell_flavor", &self.shell.flavor)
            .field("native_flavor", &self.native.flavor)
            .field("shell_bytes", &self.shell.text.len())
            .field("native_bytes", &self.native.text.len())
            .finish()
    }
}
impl<'de> Deserialize<'de> for MappedPath {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct PathVisitor;
        impl<'de> Visitor<'de> for PathVisitor {
            type Value = MappedPath;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("mapped path object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut shell = None;
                let mut native = None;
                while let Some(key) = map.next_key::<ObjectKey>()? {
                    match key.0.as_str() {
                        "shell" if shell.is_none() => shell = Some(map.next_value()?),
                        "native" if native.is_none() => native = Some(map.next_value()?),
                        _ => return Err(de::Error::custom("invalid mapped path")),
                    }
                }
                MappedPath::new(
                    shell.ok_or_else(|| de::Error::custom("invalid mapped path"))?,
                    native.ok_or_else(|| de::Error::custom("invalid mapped path"))?,
                )
                .map_err(|_| de::Error::custom("invalid mapped path"))
            }
        }
        d.deserialize_map(PathVisitor)
            .map_err(|_| de::Error::custom("invalid mapped path"))
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct PathPrefix {
    parent: ShellPath,
    leaf: String,
    separator: char,
}
impl PathPrefix {
    pub fn parent(&self) -> &ShellPath {
        &self.parent
    }
    pub fn leaf(&self) -> &str {
        &self.leaf
    }
    pub fn separator(&self) -> char {
        self.separator
    }
}
impl fmt::Debug for PathPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PathPrefix")
            .field("parent", &self.parent)
            .field("leaf_bytes", &self.leaf.len())
            .field("separator", &self.separator)
            .finish()
    }
}

pub fn split_path_prefix(path: &ShellPath) -> Result<PathPrefix, ValidationError> {
    let (index, separator) = match path.flavor {
        PathFlavor::Unix | PathFlavor::Msys => path.text.rfind('/').map(|i| (i, '/')),
        PathFlavor::Windows => path
            .text
            .char_indices()
            .rev()
            .find(|(_, c)| matches!(c, '/' | '\\')),
    }
    .unwrap_or((
        usize::MAX,
        match path.flavor {
            PathFlavor::Windows => '\\',
            _ => '/',
        },
    ));
    let (parent, leaf) = if index == usize::MAX {
        ("", path.text.as_str())
    } else {
        (
            &path.text[..=index],
            &path.text[index + separator.len_utf8()..],
        )
    };
    Ok(PathPrefix {
        parent: ShellPath::new(path.flavor, parent.to_string())?,
        leaf: leaf.to_string(),
        separator,
    })
}

pub fn split_search_path(
    flavor: PathFlavor,
    value: &str,
) -> Result<(Vec<ShellPath>, bool), ValidationError> {
    validate_text(value, 32_768, true)?;
    if flavor == PathFlavor::Msys {
        let bytes = value.as_bytes();
        let native_drive_at_start = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/');
        let native_drive_after_separator = bytes.windows(4).any(|w| {
            w[0] == b':'
                && w[1].is_ascii_alphabetic()
                && w[2] == b':'
                && matches!(w[3], b'\\' | b'/')
        });
        if value.contains(';') || native_drive_at_start || native_drive_after_separator {
            return Err(ValidationError::UnsupportedFlavor);
        }
    }
    let separator = if flavor == PathFlavor::Windows {
        ';'
    } else {
        ':'
    };
    let mut result = Vec::new();
    let mut limited = false;
    for raw in value.split(separator) {
        if result.len() == 64 {
            limited = true;
            break;
        }
        let component = if flavor == PathFlavor::Windows {
            if raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2 {
                let x = &raw[1..raw.len() - 1];
                if x.contains('"') {
                    return Err(ValidationError::InvalidShape);
                };
                x
            } else {
                if raw.contains('"') {
                    return Err(ValidationError::InvalidShape);
                };
                raw
            }
        } else {
            raw
        };
        if flavor == PathFlavor::Windows
            && (!component.is_empty()
                && (component.starts_with("\\\\")
                    || component.starts_with("//")
                    || component.contains(':') && !is_windows_absolute(component)))
        {
            return Err(ValidationError::InvalidShape);
        };
        result.push(ShellPath::new(flavor, component.to_string())?)
    }
    Ok((result, limited))
}

pub trait CompletionClock: Send + Sync {
    fn now(&self) -> Instant;
}
#[derive(Clone, Copy, Default, Debug)]
pub struct SystemCompletionClock;
impl CompletionClock for SystemCompletionClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

pub trait CompletionFs: Send + Sync {
    fn flavor(&self) -> NativePathFlavor;
    fn supports_terminal_collection(&self, shell: ShellKind, spelling: PathFlavor) -> bool;
    fn read_dir(&self, path: &Path) -> io::Result<Box<dyn CompletionDir>>;
    fn metadata(&self, path: &Path, follow: bool) -> io::Result<CompletionMetadata>;
    /// Open a candidate for reading. The caller must check the opened handle's metadata
    /// at a separate cancellation checkpoint and reject non-regular files before reading.
    fn open_regular(&self, path: &Path) -> io::Result<Box<dyn CompletionFile>>;
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>;
}
pub trait CompletionDir: Send {
    fn next(&mut self) -> Option<io::Result<CompletionEntry>>;
}
pub trait CompletionFile: Read + Send {
    fn metadata(&self) -> io::Result<CompletionMetadata>;
}

pub struct CompletionEntry {
    name: Option<String>,
}
impl CompletionEntry {
    pub fn new(name: Option<String>) -> Self {
        Self { name }
    }
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
    pub fn into_name(self) -> Option<String> {
        self.name
    }
}
impl fmt::Debug for CompletionEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompletionEntry")
            .field("has_name", &self.name.is_some())
            .finish()
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionFileKind {
    File,
    Directory,
    Symlink,
    Other,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompletionMetadata {
    pub kind: CompletionFileKind,
    pub len: u64,
    pub executable: bool,
}
#[derive(Clone, Copy, Default, Debug)]
pub struct NativeCompletionFs;

struct NativeCompletionDir {
    entries: ReadDir,
}
fn strict_entry_name(name: std::ffi::OsString) -> Option<String> {
    name.into_string()
        .ok()
        .filter(|name| name.len() <= MAX_VALUE_BYTES)
}

impl CompletionDir for NativeCompletionDir {
    fn next(&mut self) -> Option<io::Result<CompletionEntry>> {
        self.entries
            .next()
            .map(|r| r.map(|e| CompletionEntry::new(strict_entry_name(e.file_name()))))
    }
}
struct NativeCompletionFile {
    file: File,
}
impl Read for NativeCompletionFile {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.file.read(b)
    }
}
impl CompletionFile for NativeCompletionFile {
    fn metadata(&self) -> io::Result<CompletionMetadata> {
        self.file.metadata().map(|m| native_metadata(&m))
    }
}
#[cfg(unix)]
fn native_metadata(m: &std::fs::Metadata) -> CompletionMetadata {
    use std::os::unix::fs::PermissionsExt as _;
    let ft = m.file_type();
    CompletionMetadata {
        kind: if ft.is_file() {
            CompletionFileKind::File
        } else if ft.is_dir() {
            CompletionFileKind::Directory
        } else if ft.is_symlink() {
            CompletionFileKind::Symlink
        } else {
            CompletionFileKind::Other
        },
        len: m.len(),
        executable: ft.is_file() && m.permissions().mode() & 0o111 != 0,
    }
}
#[cfg(not(unix))]
fn native_metadata(m: &std::fs::Metadata) -> CompletionMetadata {
    let ft = m.file_type();
    CompletionMetadata {
        kind: if ft.is_file() {
            CompletionFileKind::File
        } else if ft.is_dir() {
            CompletionFileKind::Directory
        } else if ft.is_symlink() {
            CompletionFileKind::Symlink
        } else {
            CompletionFileKind::Other
        },
        len: m.len(),
        executable: false,
    }
}
impl CompletionFs for NativeCompletionFs {
    fn flavor(&self) -> NativePathFlavor {
        if cfg!(windows) {
            NativePathFlavor::Windows
        } else {
            NativePathFlavor::Unix
        }
    }
    fn supports_terminal_collection(&self, shell: ShellKind, spelling: PathFlavor) -> bool {
        cfg!(unix) && shell == ShellKind::Bash && spelling == PathFlavor::Unix
    }
    fn read_dir(&self, path: &Path) -> io::Result<Box<dyn CompletionDir>> {
        Ok(Box::new(NativeCompletionDir {
            entries: std::fs::read_dir(path)?,
        }))
    }
    fn metadata(&self, path: &Path, follow: bool) -> io::Result<CompletionMetadata> {
        let m = if follow {
            std::fs::metadata(path)
        } else {
            std::fs::symlink_metadata(path)
        }?;
        Ok(native_metadata(&m))
    }
    fn open_regular(&self, path: &Path) -> io::Result<Box<dyn CompletionFile>> {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.custom_flags(libc::O_NONBLOCK);
        }
        Ok(Box::new(NativeCompletionFile {
            file: options.open(path)?,
        }))
    }
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        std::fs::canonicalize(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn candidate(value: &str, kind: CandidateKind) -> CompletionCandidate {
        CompletionCandidate::new(value.into(), kind).unwrap()
    }
    #[test]
    fn reject_oversized_completion_frames_before_decoding_escapes() {
        let oversized = format!(
            r#"{{"source":"commands","prefix":"{}"}}"#,
            r"\u0078".repeat(MAX_PREFIX_BYTES + 1)
        );
        let batch = format!(
            r#"{{"candidates":[{{"value":"{}","kind":"command"}}],"truncated":false}}"#,
            r"\u0078".repeat(MAX_BATCH_BYTES / 6 + 1)
        );
        let observation = DeserializationObservationGuard::new();
        assert_eq!(
            CompletionSpec::from_json_slice(oversized.as_bytes()),
            Err(ValidationError::TooLarge)
        );
        assert_eq!(
            CompletionBatch::from_json_slice(batch.as_bytes()),
            Err(ValidationError::TooLarge)
        );
        assert_eq!(observation.read(|state| state.largest_allocation), 0);
        drop(observation);

        let valid = br#"{"source":"commands","prefix":"\u0078"}"#;
        assert_eq!(
            CompletionSpec::from_json_slice(valid).unwrap().prefix(),
            "x"
        );
        let empty = br#"{"candidates":[],"truncated":false}"#;
        assert!(CompletionBatch::from_json_slice(empty).is_ok());
        assert_eq!(
            CompletionSpec::from_json_slice(b"not json"),
            Err(ValidationError::InvalidShape)
        );
    }

    #[test]
    fn deserialization_observation_resets_and_clears_on_unwind() {
        let assert_cleared = || {
            let cleared = DESERIALIZATION_OBSERVATION.with(|state| {
                let state = state.borrow();
                (
                    state.active,
                    state.materialized_candidates,
                    state.largest_string,
                )
            });
            assert_eq!(cleared, (false, 0, 0));
            observe_deserialization(|state| state.materialized_candidates = 11);
            DESERIALIZATION_OBSERVATION
                .with(|state| assert_eq!(state.borrow().materialized_candidates, 0));
        };

        {
            let observation = DeserializationObservationGuard::new();
            observe_deserialization(|state| state.materialized_candidates = 7);
            assert_eq!(observation.read(|state| state.materialized_candidates), 7);
        }
        assert_cleared();

        DESERIALIZATION_OBSERVATION.with(|state| {
            state.borrow_mut().materialized_candidates = 5;
        });
        let reset = DeserializationObservationGuard::new();
        assert_eq!(reset.read(|state| state.materialized_candidates), 0);
        drop(reset);
        assert_cleared();

        let caught = std::panic::catch_unwind(|| {
            let _observation = DeserializationObservationGuard::new();
            observe_deserialization(|state| state.materialized_candidates = 9);
            panic!("observation unwind");
        });
        assert!(caught.is_err());
        assert_cleared();
    }

    #[test]
    fn completion_values_validate_and_redact() {
        let sentinel = "SECRET-SENTINEL";
        let spec = CompletionSpec::new(CompletionSource::Commands, sentinel.into()).unwrap();
        assert!(!format!("{spec:?}").contains(sentinel));
        assert!(CompletionSpec::new(CompletionSource::Commands, "x".repeat(4096)).is_ok());
        assert!(CompletionSpec::new(CompletionSource::Commands, "x".repeat(4097)).is_err());
        assert!(CompletionCandidate::new("x".repeat(1024), CandidateKind::File).is_ok());
        assert!(CompletionCandidate::new("x".repeat(1025), CandidateKind::File).is_err());
        for forbidden in [
            '\0', '\t', '\r', '\n', '\u{1b}', '\u{7f}', '\u{85}', '\u{202e}',
        ] {
            assert!(
                CompletionCandidate::new(format!("x{forbidden}"), CandidateKind::File).is_err()
            );
        }
        for json in [
            r#"{"source":"SECRET-SENTINEL","prefix":"ok"}"#,
            r#"{"source":"commands","prefix":"ok","SECRET-SENTINEL":1}"#,
            r#"{"source":{"paths":{"filter":"any","SECRET-SENTINEL":"SECRET-SENTINEL"}},"prefix":"ok"}"#,
            r#"{"source":{"hosts":{"style":"host_path","SECRET-SENTINEL":"SECRET-SENTINEL"}},"prefix":"ok"}"#,
        ] {
            assert!(!serde_json::from_str::<CompletionSpec>(json)
                .unwrap_err()
                .to_string()
                .contains(sentinel));
        }
        for error in [
            serde_json::from_str::<CompletionSpec>(r#"["commands","ok"]"#)
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<CompletionSpec>(r#""SECRET-SENTINEL""#)
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<CompletionSpec>("987654321")
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<CompletionCandidate>(r#""SECRET-SENTINEL""#)
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<CompletionCandidate>("987654321")
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<ShellPath>(r#""SECRET-SENTINEL""#)
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<ShellPath>("987654321")
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<NativePath>(r#""SECRET-SENTINEL""#)
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<NativePath>("987654321")
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<MappedPath>(r#""SECRET-SENTINEL""#)
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<MappedPath>("987654321")
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<CompletionSource>(r#"{"paths":["any"]}"#)
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<CompletionSource>(r#"{"hosts":["host_path"]}"#)
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<CompletionCandidate>(r#"["ok","command"]"#)
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<ShellPath>(r#"["unix","/tmp"]"#)
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<NativePath>(r#"["unix","/tmp"]"#)
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<MappedPath>(
                r#"[{"flavor":"unix","text":"/tmp"},{"flavor":"unix","text":"/tmp"}]"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<CandidateKind>(r#""SECRET-SENTINEL""#)
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<CandidateKind>("987654321")
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<PathFilter>("987654321")
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<HostStyle>("987654321")
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<CompletionSource>("987654321")
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<CompletionBatch>(r#""SECRET-SENTINEL""#)
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<CompletionBatch>("987654321")
                .unwrap_err()
                .to_string(),
            serde_json::from_str::<CompletionBatch>(
                r#"{"candidates":"SECRET-SENTINEL","truncated":false}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<CompletionBatch>(
                r#"{"candidates":987654321,"truncated":false}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<CompletionCandidate>(
                r#"{"value":"ok","kind":"SECRET-SENTINEL"}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<CompletionCandidate>(
                r#"{"value":987654321,"kind":"command"}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<CompletionCandidate>(
                r#"{"value":"ok","kind":"command","SECRET-SENTINEL":1}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<CompletionCandidate>(
                r#"{"value":"ok","value":"ok","kind":"command"}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<CompletionCandidate>(
                r#"{"value":"ok","kind":"command","kind":"command"}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<CompletionBatch>(
                r#"{"candidates":[{"value":"ok","kind":"SECRET-SENTINEL"}],"truncated":false}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<CompletionBatch>(
                r#"{"candidates":[],"truncated":"SECRET-SENTINEL"}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<ShellPath>(
                r#"{"flavor":987654321,"text":"/tmp"}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<ShellPath>(
                r#"{"flavor":"unix","text":987654321}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<ShellPath>(
                r#"{"flavor":"unix","text":"/tmp","SECRET-SENTINEL":1}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<ShellPath>(
                r#"{"flavor":"unix","flavor":"unix","text":"/tmp"}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<ShellPath>(
                r#"{"flavor":"unix","text":"/tmp","text":"/tmp"}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<NativePath>(
                r#"{"flavor":987654321,"text":"/tmp"}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<NativePath>(
                r#"{"flavor":"unix","text":987654321}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<NativePath>(
                r#"{"flavor":"unix","text":"/tmp","SECRET-SENTINEL":1}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<NativePath>(
                r#"{"flavor":"unix","flavor":"unix","text":"/tmp"}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<NativePath>(
                r#"{"flavor":"unix","text":"/tmp","text":"/tmp"}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<MappedPath>(
                r#"{"shell":"SECRET-SENTINEL","native":{"flavor":"unix","text":"/tmp"}}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<MappedPath>(
                r#"{"shell":{"flavor":"unix","text":"/tmp"},"native":987654321}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<MappedPath>(
                r#"{"shell":{"flavor":"unix","text":"/tmp"},"native":{"flavor":"unix","text":"/tmp"},"SECRET-SENTINEL":1}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<MappedPath>(
                r#"{"shell":{"flavor":"unix","text":"/tmp"},"shell":{"flavor":"unix","text":"/tmp"},"native":{"flavor":"unix","text":"/tmp"}}"#,
            )
            .unwrap_err()
            .to_string(),
            serde_json::from_str::<MappedPath>(
                r#"{"shell":{"flavor":"unix","text":"/tmp"},"native":{"flavor":"unix","text":"/tmp"},"native":{"flavor":"unix","text":"/tmp"}}"#,
            )
            .unwrap_err()
            .to_string(),
        ] {
            assert!(!error.contains(sentinel), "untrusted text escaped: {error}");
            assert!(
                !error.contains("987654321"),
                "untrusted number escaped: {error}"
            );
        }
        let oversized = format!(
            r#"{{"source":"commands","prefix":"{}"}}"#,
            "x".repeat(MAX_PREFIX_BYTES + 1)
        );
        let observation = DeserializationObservationGuard::new();
        let oversized_result = serde_json::from_str::<CompletionSpec>(&oversized);
        assert!(oversized_result.is_err());
        assert_eq!(
            observation.read(|state| state.largest_string),
            0,
            "oversized completion text was allocated by the bounded visitor"
        );
        assert!(
            observation.read(|state| state.largest_allocation) < MAX_PREFIX_BYTES + 1,
            "ordinary String deserialization allocated the oversized prefix"
        );
        let encoded_candidates = (0..101)
            .map(|index| format!(r#"{{"value":"c{index:03}","kind":"command"}}"#))
            .collect::<Vec<_>>()
            .join(",");
        let encoded_batch = format!(r#"{{"candidates":[{encoded_candidates}],"truncated":false}}"#);
        assert!(serde_json::from_str::<CompletionBatch>(&encoded_batch).is_err());
        assert_eq!(
            observation.read(|state| state.materialized_candidates),
            100,
            "candidate 101 was materialized before the sequence bound refused it"
        );
        let hundred = (0..100)
            .map(|index| candidate(&format!("c{index:03}"), CandidateKind::Command))
            .collect::<Vec<_>>();
        assert!(CompletionBatch::new(hundred.clone(), false).is_ok());
        let mut hundred_one = hundred;
        hundred_one.push(candidate("c100", CandidateKind::Command));
        assert_eq!(
            CompletionBatch::new(hundred_one, false),
            Err(ValidationError::TooMany)
        );
        let live_candidate = candidate(sentinel, CandidateKind::File);
        assert!(!format!("{live_candidate:?}").contains(sentinel));
        let live_batch = CompletionBatch::new(vec![live_candidate], false).unwrap();
        assert!(!format!("{live_batch:?}").contains(sentinel));
        let shell = ShellPath::new(PathFlavor::Unix, format!("/{sentinel}")).unwrap();
        let native = NativePath::new(NativePathFlavor::Unix, format!("/{sentinel}")).unwrap();
        let mapped = MappedPath::new(shell, native).unwrap();
        assert!(!format!("{mapped:?}").contains(sentinel));
    }
    #[cfg(unix)]
    #[test]
    fn native_directory_rejects_invalid_unicode_without_losing_the_visit() {
        use std::os::unix::ffi::OsStringExt as _;
        let dir = tempfile::tempdir().unwrap();
        let bad = std::ffi::OsString::from_vec(vec![b'x', 0xff]);
        std::fs::write(dir.path().join(bad), b"fixture").unwrap();
        let mut entries = NativeCompletionFs.read_dir(dir.path()).unwrap();
        let entry = entries.next().expect("one iterator visit").unwrap();
        assert_eq!(entry.name(), None);
        assert!(entries.next().is_none());
    }

    #[cfg(windows)]
    #[test]
    fn native_windows_name_rejects_unpaired_surrogate() {
        use std::os::windows::ffi::OsStringExt as _;
        let bad = std::ffi::OsString::from_wide(&[b'x' as u16, 0xd800]);
        assert_eq!(strict_entry_name(bad), None);
    }

    #[test]
    fn path_splits_are_flavor_explicit() {
        let p = ShellPath::new(PathFlavor::Windows, "sub/fi".into()).unwrap();
        let x = split_path_prefix(&p).unwrap();
        assert_eq!(x.parent.text(), "sub/");
        assert_eq!(x.leaf(), "fi");
        assert_eq!(x.separator(), '/');
        let (p, limited) = split_search_path(
            PathFlavor::Windows,
            r#"C:\bin;"D:\Program Files\bin";;tools"#,
        )
        .unwrap();
        assert_eq!(p.len(), 4);
        assert!(!limited);
        assert_eq!(p[2].text(), "");
    }

    #[test]
    fn msys_search_path_detects_drives_only_at_component_starts() {
        for value in ["/usr/bin:/c/tools:", "/bin:/usr/bin"] {
            let (paths, limited) = split_search_path(PathFlavor::Msys, value).unwrap();
            assert!(!limited);
            assert_eq!(
                paths.iter().map(ShellPath::text).collect::<Vec<_>>(),
                value.split(':').collect::<Vec<_>>()
            );
        }
        for value in [r"C:/x", r"C:\x", r"/bin;C:/x"] {
            assert_eq!(
                split_search_path(PathFlavor::Msys, value),
                Err(ValidationError::UnsupportedFlavor)
            );
        }
    }

    #[test]
    fn search_path_quotes_are_windows_only_syntax() {
        for flavor in [PathFlavor::Unix, PathFlavor::Msys] {
            let (paths, limited) = split_search_path(flavor, "/work/a\"b:/bin").unwrap();
            assert!(!limited);
            assert_eq!(
                paths.iter().map(ShellPath::text).collect::<Vec<_>>(),
                ["/work/a\"b", "/bin"]
            );
        }

        for value in [r#"C:\bin;"D:\bad"quote""#, r#"C:\bin;"D:\unbalanced"#] {
            assert_eq!(
                split_search_path(PathFlavor::Windows, value),
                Err(ValidationError::InvalidShape)
            );
        }
    }
}
