//! Neutral encryption and unlock lifecycle shared by robotou's private vaults.
//!
//! The wire format remains Ente Auth compatible. Feature crates may re-export these modules to
//! preserve their public API, but ownership lives here so one feature never has to discover or
//! import another feature's vault.

pub mod ente;
pub mod keyring;
pub mod registry;

pub use ente::{Cost, SealKey};
pub use keyring::{ActivityLease, Keyring, KeyringClock, PassphraseStore, Recall, Unlocked};
pub use registry::{register_vault, registered_vaults, VaultRegistration};
