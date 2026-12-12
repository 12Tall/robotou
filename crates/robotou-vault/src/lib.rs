//! Neutral encryption and unlock lifecycle shared by robotou's private vaults.
//!
//! The wire format remains Ente Auth compatible. Feature crates may re-export these modules to
//! preserve their public API, but ownership lives here so one feature never has to discover or
//! import another feature's vault.

pub mod ente;
pub mod keyring;
pub mod registry;
pub mod remember;

pub use ente::{Cost, SealKey};
pub use keyring::{ActivityLease, Keyring, KeyringClock, PassphraseStore, Recall, Unlocked};
pub use registry::{register_vault, registered_vaults, registry_generation, VaultRegistration};
pub use remember::{enabled as remember_enabled, SystemStore};

/// The shared OTP vault's conventional location.
pub fn otp_vault_path() -> Option<std::path::PathBuf> {
    robotou_core::config::data_dir().map(|dir| dir.join("otp").join("codes.json"))
}

/// The Mail account vault's conventional location.
pub fn mail_vault_path() -> Option<std::path::PathBuf> {
    robotou_core::config::data_dir().map(|dir| dir.join("mail").join("accounts.json"))
}
