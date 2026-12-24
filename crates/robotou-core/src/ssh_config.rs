//! Lossless, bounded inspection and preparation of edits to an OpenSSH user config.
//!
//! This module never executes SSH. [`prepare_change`] binds edits to the original
//! [`Snapshot`]. Only [`save_checked`] can publish the prepared configuration.

mod edit;
mod inventory;
pub mod parse;
mod store;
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
pub use store::{save_checked, SaveOutcome};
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
    MultipleHardLinks,
    ReadOnlyFile,
    PosixAcl,
    SpecialMode,
    UnsafeParent,
    UnsafeSshDirectory,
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
            Self::MultipleHardLinks => "Files with multiple hard links are not edited.",
            Self::ReadOnlyFile => "Read-only SSH config files are not edited.",
            Self::PosixAcl => "SSH config files with a POSIX access ACL are not edited.",
            Self::SpecialMode => "SSH config files with special permission bits are not edited.",
            Self::UnsafeParent => "The SSH configuration directory must not be writable by others.",
            Self::UnsafeSshDirectory => {
                "The SSH configuration directory must be owned by you and not writable by group or others."
            }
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

#[derive(thiserror::Error)]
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
    #[error("Cannot save SSH configuration at {path}: {source}")]
    Save {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Cannot preserve SSH file ownership or permissions.")]
    CannotPreserveMetadata,
    #[error("An Include would read the temporary file; editing is disabled.")]
    TempIncluded,
    #[error("Cannot delete {alias}; used by profiles: {profiles}.")]
    ProfilesUsingAlias { alias: String, profiles: String },
    #[error("Cannot check host profiles; review config.toml before deleting an alias.")]
    ProfileGuard,
    #[error("Private ACLs and atomic replacement are unavailable on this filesystem.")]
    Unsupported,
    #[error("Cannot check SSH security metadata on this platform.")]
    CannotCheckSecurityMetadata,
    #[error(
        "Cannot determine whether the save completed; reload {path} before retrying.{cleanup}"
    )]
    Indeterminate {
        path: PathBuf,
        cleanup: CleanupReport,
    },
    #[error("Cannot finish cleaning the SSH staging file at {path}: {cleanup}. Original error: {original}")]
    StagingCleanup {
        path: PathBuf,
        cleanup: CleanupReport,
        original: Box<ConfigError>,
    },
    #[error("The .ssh directory created for this save was replaced or is not empty; it was left in place at {path}.")]
    CreatedDirectoryChanged { path: PathBuf },
}

#[derive(Default)]
pub struct CleanupReport {
    detail: Option<std::io::Error>,
    retained_directory: Option<PathBuf>,
}

impl CleanupReport {
    #[cfg(target_os = "linux")]
    pub(crate) fn none() -> Self {
        Self::default()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn leftover(detail: std::io::Error) -> Self {
        Self::from(detail)
    }

    /// Error returned when a staging entry could not be removed.
    pub fn detail(&self) -> Option<&std::io::Error> {
        self.detail.as_ref()
    }

    /// A newly created directory could not be verified as ours and empty.
    /// Never retry removal based solely on this path.
    pub fn retained_directory(&self) -> Option<&std::path::Path> {
        self.retained_directory.as_deref()
    }

    /// Supplement a localized save outcome without interpreting paths or errors as templates.
    pub fn localized_details(&self) -> String {
        let mut lines = Vec::new();
        if let Some(error) = self.detail() {
            lines.push(crate::t!(
                "An SSH staging file may remain. Cleanup failed with {error}.",
                error = error
            ));
        }
        if let Some(path) = self.retained_directory() {
            lines.push(crate::t!(
                "The .ssh directory created for this save was replaced or is not empty; it was left in place at {path}.",
                path = path.display()
            ));
        }
        lines.join("\n")
    }

    fn error_kind(&self) -> Option<std::io::ErrorKind> {
        self.detail.as_ref().map(std::io::Error::kind)
    }
}

impl From<std::io::Error> for CleanupReport {
    fn from(detail: std::io::Error) -> Self {
        Self {
            detail: Some(detail),
            ..Self::default()
        }
    }
}

impl std::fmt::Display for CleanupReport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(detail) = &self.detail {
            write!(
                formatter,
                " Staging cleanup also failed and a temporary entry may remain: {detail}"
            )?;
        }
        if let Some(path) = self.retained_directory() {
            write!(
                formatter,
                " {}",
                ConfigError::CreatedDirectoryChanged {
                    path: path.to_owned()
                }
            )?;
        }
        Ok(())
    }
}

impl std::fmt::Debug for CleanupReport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CleanupReport")
            .field("error_kind", &self.error_kind())
            .field("directory_retained", &self.retained_directory.is_some())
            .finish()
    }
}

impl std::fmt::Debug for ConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::InvalidAlias => "InvalidAlias",
            Self::InvalidOptionName => "InvalidOptionName",
            Self::MissingOptionValue => "MissingOptionValue",
            Self::InvalidControl { .. } => "InvalidControl",
            Self::NotSingleArgument { .. } => "NotSingleArgument",
            Self::InvalidQuoting { .. } => "InvalidQuoting",
            Self::InvalidPort => "InvalidPort",
            Self::InvalidProxyJump => "InvalidProxyJump",
            Self::RenameNotAllowed => "RenameNotAllowed",
            Self::OccurrenceIdNotAllowed => "OccurrenceIdNotAllowed",
            Self::FieldDisabled { .. } => "FieldDisabled",
            Self::InternalConsistency => "InternalConsistency",
            Self::AliasExists { .. } => "AliasExists",
            Self::IncompleteDiscovery => "IncompleteDiscovery",
            Self::CanonicalFinal => "CanonicalFinal",
            Self::LimitsExceeded => "LimitsExceeded",
            Self::ReadOnly(_) => "ReadOnly",
            Self::StaleEntry => "StaleEntry",
            Self::SnapshotMismatch => "SnapshotMismatch",
            Self::Read { .. } => "Read",
            Self::Save { .. } => "Save",
            Self::CannotPreserveMetadata => "CannotPreserveMetadata",
            Self::TempIncluded => "TempIncluded",
            Self::ProfilesUsingAlias { .. } => "ProfilesUsingAlias",
            Self::ProfileGuard => "ProfileGuard",
            Self::Unsupported => "Unsupported",
            Self::CannotCheckSecurityMetadata => "CannotCheckSecurityMetadata",
            Self::Indeterminate { .. } => "Indeterminate",
            Self::StagingCleanup { .. } => "StagingCleanup",
            Self::CreatedDirectoryChanged { .. } => "CreatedDirectoryChanged",
        };
        formatter.write_str(name)
    }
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
            Self::Save { .. } => "Cannot save SSH configuration at {path}: {error}",
            Self::CannotPreserveMetadata => "Cannot preserve SSH file ownership or permissions.",
            Self::TempIncluded => "An Include would read the temporary file; editing is disabled.",
            Self::ProfilesUsingAlias { .. } => "Cannot delete {alias}; used by profiles: {profiles}.",
            Self::ProfileGuard => "Cannot check host profiles; review config.toml before deleting an alias.",
            Self::Unsupported => "Private ACLs and atomic replacement are unavailable on this filesystem.",
            Self::CannotCheckSecurityMetadata => "Cannot check SSH security metadata on this platform.",
            Self::Indeterminate { .. } => "Cannot determine whether the save completed; reload {path} before retrying.",
            Self::StagingCleanup { .. } => "Cannot finish cleaning the SSH staging file at {path}: {error}",
            Self::CreatedDirectoryChanged { .. } => "The .ssh directory created for this save was replaced or is not empty; it was left in place at {path}.",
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
        "Files with multiple hard links are not edited.",
        "Read-only SSH config files are not edited.",
        "SSH config files with a POSIX access ACL are not edited.",
        "SSH config files with special permission bits are not edited.",
        "The SSH configuration directory must not be writable by others.",
        "The SSH configuration directory must be owned by you and not writable by group or others.",
        "Cannot preserve SSH file ownership or permissions.",
        "An Include would read the temporary file; editing is disabled.",
        "Private ACLs and atomic replacement are unavailable on this filesystem.",
        "Cannot check SSH security metadata on this platform.",
        "Cannot save SSH configuration at {path}: {error}",
        "Saved, but durability could not be confirmed: {error}",
        "Cannot determine whether the save completed; reload {path} before retrying.",
        "Cannot finish cleaning the SSH staging file at {path}: {error}",
        "An SSH staging file may remain. Cleanup failed with {error}.",
        "The .ssh directory created for this save was replaced or is not empty; it was left in place at {path}.",
        "Cannot delete {alias}; used by profiles: {profiles}.",
        "Cannot check host profiles; review config.toml before deleting an alias.",
        "SSH configuration changed on disk; reload before saving. Nothing was overwritten.",
    ]
}

#[cfg(test)]
mod tests;
