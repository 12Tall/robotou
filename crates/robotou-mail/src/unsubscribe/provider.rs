//! Optional detached provider attestation. The verifier never reads
//! Authentication-Results or a signing key from the message.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use ring::signature::{UnparsedPublicKey, ED25519};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    payload: String,
    signature: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Assertion {
    purpose: String,
    owner_sha256: String,
    message_sha256: String,
    expires_at: i64,
    untrusted_results_excluded: bool,
    dkim: Dkim,
}
/// Both names must occur in this one verified DKIM signature.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Dkim {
    valid: bool,
    signed_headers: Vec<String>,
}

fn read(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}
pub(super) fn sidecar(local: &Local, suffix: &str) -> PathBuf {
    let mut path = local.client.vault_path().as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

pub(super) fn authenticate(local: &Local, digest: &str) -> UnsubscribeAuthentication {
    if verified(local, digest).is_some() {
        UnsubscribeAuthentication::Verified
    } else {
        UnsubscribeAuthentication::MissingEvidence
    }
}
fn verified(local: &Local, digest: &str) -> Option<()> {
    let key = read(&sidecar(local, ".unsubscribe-provider"), 128)?;
    let key = STANDARD
        .decode(std::str::from_utf8(&key).ok()?.trim())
        .ok()?;
    if key.len() != 32 {
        return None;
    }
    let dir = sidecar(local, ".unsubscribe-proofs");
    if !dir.symlink_metadata().ok()?.is_dir() {
        return None;
    }
    let proof: Envelope =
        serde_json::from_slice(&read(&dir.join(format!("{digest}.json")), 8192)?).ok()?;
    let data = STANDARD.decode(proof.payload).ok()?;
    let signature = STANDARD.decode(proof.signature).ok()?;
    UnparsedPublicKey::new(&ED25519, key)
        .verify(&data, &signature)
        .ok()?;
    let a: Assertion = serde_json::from_slice(&data).ok()?;
    let covers = |name: &str| {
        a.dkim
            .signed_headers
            .iter()
            .any(|h| h.eq_ignore_ascii_case(name))
    };
    (a.purpose == "robotou/mail/one-click/v1"
        && a.expires_at > chrono::Utc::now().timestamp()
        && a.message_sha256 == digest
        && a.owner_sha256 == fingerprint(&serde_json::to_vec(&local.owner).ok()?)
        && a.untrusted_results_excluded
        && a.dkim.valid
        && covers("List-Unsubscribe")
        && covers("List-Unsubscribe-Post"))
    .then_some(())
}
