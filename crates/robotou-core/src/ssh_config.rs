//! Lossless, bounded inspection and preparation of edits to an OpenSSH user config.
//!
//! This module never executes SSH and never writes a file. [`prepare_change`] returns bytes tied
//! to the exact [`Snapshot`] from which they were prepared; publication belongs to a later layer.

mod edit;
mod inventory;
pub mod parse;
mod validation;

pub use edit::{
    draft_for_entry, prepare_change, EntryDraft, FreeOption, Mutation, OccurrenceId, PreparedChange,
};
pub use inventory::{
    load_inventory, load_inventory_with_clock, Diagnostic, DiagnosticKind, IncludeFrame, Inventory,
    InventoryEntry, InventoryKind, InventoryLimits, Provenance, Snapshot,
};
pub use parse::{
    lex_arguments, parse_document, quote_ssh_token, Block, BlockKind, Directive, LineEnding,
    RawDocument, RawLine,
};
pub use validation::{
    validate_alias, validate_free_option, validate_option_name, validate_port, validate_proxy_jump,
    validate_single_argument, validate_value,
};

use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EntryId {
    pub generation: u64,
    pub occurrence: u32,
    pub header_offset: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eligibility {
    Editable,
    ReadOnly(WriteBlock),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteBlock {
    IncludedFile,
    PatternsOrMultipleNames,
    MatchBlock,
    GlobalOptions,
    ContainsInclude,
    DuplicateAlias,
    UnsupportedSyntax,
    WrongOwner,
    UnsafeMode,
    NonRegular,
}

impl WriteBlock {
    pub fn message(self) -> &'static str {
        match self {
            Self::IncludedFile => "included file",
            Self::PatternsOrMultipleNames => "patterns or multiple names",
            Self::MatchBlock => "Match block",
            Self::GlobalOptions => "Global options",
            Self::ContainsInclude => "block contains Include",
            Self::DuplicateAlias => "duplicate alias",
            Self::UnsupportedSyntax => "unsupported syntax",
            Self::WrongOwner | Self::UnsafeMode => {
                "SSH config must be owned by you and not writable by group or others."
            }
            Self::NonRegular => "Symlinks, reparse points and non-regular files are not edited.",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldBlockReason {
    MultipleArguments,
}

impl FieldBlockReason {
    pub fn message(self) -> &'static str {
        match self {
            Self::MultipleArguments => "first occurrence has more than one argument",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Alias,
    HostName,
    User,
    Port,
    IdentityFile,
    ProxyJump,
    OptionValue,
}

impl Field {
    pub fn name(self) -> &'static str {
        match self {
            Self::Alias => "Alias",
            Self::HostName => "HostName",
            Self::User => "User",
            Self::Port => "Port",
            Self::IdentityFile => "IdentityFile",
            Self::ProxyJump => "ProxyJump",
            Self::OptionValue => "Option value",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("Alias must be 1–255 ASCII letters, digits, dots, underscores or hyphens, starting with a letter or digit.")]
    InvalidAlias,
    #[error("Option names must be ASCII alphanumeric words starting with a letter; Host, Match and Include are reserved.")]
    InvalidOptionName,
    #[error("A nonempty option needs a value.")]
    MissingOptionValue,
    #[error("{} must not contain line breaks or control characters.", .field.name())]
    InvalidControl { field: Field },
    #[error("{} must be a single SSH argument.", .field.name())]
    NotSingleArgument { field: Field },
    #[error("Invalid quoting in {}.", .field.name())]
    InvalidQuoting { field: Field },
    #[error("Port must be empty or an integer from 1 to 65535.")]
    InvalidPort,
    #[error("ProxyJump must be none or comma-separated [user@]host[:port] or ssh:// hops; bracket IPv6 addresses with ports.")]
    InvalidProxyJump,
    #[error("Alias names cannot be changed here; add a new alias instead.")]
    RenameNotAllowed,
    #[error("Occurrence IDs are only valid for rows from the entry being edited.")]
    OccurrenceIdNotAllowed,
    #[error("{} is disabled because its first occurrence has multiple arguments.", .field.name())]
    FieldDisabled { field: Field },
    #[error("prepared SSH configuration failed its internal consistency check")]
    InternalConsistency,
    #[error("Alias {alias} already occurs at {provenance:?}.")]
    AliasExists {
        alias: String,
        provenance: Provenance,
    },
    #[error("Discovery is incomplete; editing is disabled.")]
    IncompleteDiscovery,
    #[error("Adding aliases is disabled for canonical/final-pass configuration.")]
    CanonicalFinal,
    #[error("SSH configuration exceeds its limits.")]
    LimitsExceeded,
    #[error("read-only: {}", .0.message())]
    ReadOnly(WriteBlock),
    #[error("the selected SSH entry is stale")]
    StaleEntry,
    #[error("SSH configuration changed on disk; reload before saving. Nothing was overwritten.")]
    SnapshotMismatch,
    #[error("Cannot read SSH configuration at {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// English keys dynamically presented by the SSH configuration model.
impl ConfigError {
    /// The English localization key for presentation; values are substituted by the caller.
    pub fn message_key(&self) -> &'static str {
        match self {
            Self::InvalidAlias => "Alias must be 1–255 ASCII letters, digits, dots, underscores or hyphens, starting with a letter or digit.",
            Self::InvalidOptionName => "Option names must be ASCII alphanumeric words starting with a letter; Host, Match and Include are reserved.",
            Self::MissingOptionValue => "A nonempty option needs a value.",
            Self::InvalidControl { .. } => "{field} must not contain line breaks or control characters.",
            Self::NotSingleArgument { .. } => "{field} must be a single SSH argument.",
            Self::InvalidQuoting { .. } => "Invalid quoting in {field}.",
            Self::InvalidPort => "Port must be empty or an integer from 1 to 65535.",
            Self::InvalidProxyJump => "ProxyJump must be none or comma-separated [user@]host[:port] or ssh:// hops; bracket IPv6 addresses with ports.",
            Self::RenameNotAllowed => "Alias names cannot be changed here; add a new alias instead.",
            Self::OccurrenceIdNotAllowed => "Occurrence IDs are only valid for rows from the entry being edited.",
            Self::FieldDisabled { .. } => "{field} is disabled because its first occurrence has multiple arguments.",
            Self::InternalConsistency => "Prepared SSH configuration failed its internal consistency check.",
            Self::AliasExists { .. } => "Alias {alias} already occurs at {source}.",
            Self::IncompleteDiscovery => "Discovery is incomplete; editing is disabled.",
            Self::CanonicalFinal => "Adding aliases is disabled for canonical/final-pass configuration.",
            Self::LimitsExceeded => "SSH configuration exceeds its limits.",
            Self::ReadOnly(_) => "Read-only: {reason}",
            Self::StaleEntry | Self::SnapshotMismatch => "SSH configuration changed on disk; reload before saving. Nothing was overwritten.",
            Self::Read { .. } => "Cannot read SSH configuration at {path}: {error}",
        }
    }
}

pub fn chrome() -> &'static [&'static str] {
    &[
        "Alias", "HostName", "User", "Port", "IdentityFile", "ProxyJump", "Option value",
        "first occurrence has more than one argument", "included file", "patterns or multiple names", "Match block", "Global options",
        "block contains Include", "duplicate alias", "unsupported syntax",
        "Alias must be 1–255 ASCII letters, digits, dots, underscores or hyphens, starting with a letter or digit.",
        "Option names must be ASCII alphanumeric words starting with a letter; Host, Match and Include are reserved.",
        "A nonempty option needs a value.", "{field} must not contain line breaks or control characters.",
        "{field} must be a single SSH argument.", "Invalid quoting in {field}.",
        "Port must be empty or an integer from 1 to 65535.",
        "ProxyJump must be none or comma-separated [user@]host[:port] or ssh:// hops; bracket IPv6 addresses with ports.",
        "SSH configuration exceeds its limits.", "Discovery is incomplete; editing is disabled.",
        "Adding aliases is disabled for canonical/final-pass configuration.",
        "Alias names cannot be changed here; add a new alias instead.",
        "Occurrence IDs are only valid for rows from the entry being edited.",
        "{field} is disabled because its first occurrence has multiple arguments.",
        "Prepared SSH configuration failed its internal consistency check.",
        "Alias {alias} already occurs at {source}.",
        "Read-only: {reason}",
        "Cannot read SSH configuration at {path}: {error}",
        "SSH config must be owned by you and not writable by group or others.",
        "Symlinks, reparse points and non-regular files are not edited.",
        "SSH configuration changed on disk; reload before saving. Nothing was overwritten.",
    ]
}

#[cfg(test)]
mod tests;
