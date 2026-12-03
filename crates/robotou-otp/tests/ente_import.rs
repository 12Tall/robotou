//! Ente Auth exports made outside robotou: `ente-encrypted.json` was written with libsodium
//! (PyNaCl: `crypto_pwhash` Argon2id13 and `crypto_secretstream_xchacha20poly1305`, as Ente
//! does) from `ente-plain.txt`, with the password `correct horse`. The expected codes were
//! worked out separately with Python's `hmac`.

use robotou_otp::{ImportFile, Kind};
use std::path::Path;

const AT: u64 = 1_700_000_000;

fn fixture(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn check(entries: &[robotou_otp::Entry]) {
    let got: Vec<(String, Kind, String)> = entries
        .iter()
        .map(|e| (e.label(), e.params.kind, e.params.code(AT)))
        .collect();
    assert_eq!(
        got,
        vec![
            (
                "Example (alice@example.com)".into(),
                Kind::Totp,
                "324550".into()
            ),
            ("GitHub (bob)".into(), Kind::Totp, "34855935".into()),
            ("Steam (carol)".into(), Kind::Steam, "2KM2P".into()),
            ("Bank (dave)".into(), Kind::Hotp, "254676".into()),
        ]
    );
}

#[test]
fn plain_export() {
    let file = ImportFile::read(&fixture("ente-plain.txt")).unwrap();
    assert!(matches!(file, ImportFile::Plain(_)));
    let (entries, errors) = file.entries("").unwrap();
    assert!(errors.is_empty());
    check(&entries);
}

#[test]
fn encrypted_export_made_by_libsodium() {
    let file = ImportFile::read(&fixture("ente-encrypted.json")).unwrap();
    assert!(matches!(file, ImportFile::Encrypted(_)));
    assert!(file.entries("wrong").is_err());
    let (entries, errors) = file.entries("correct horse").unwrap();
    assert!(errors.is_empty());
    check(&entries);
}
