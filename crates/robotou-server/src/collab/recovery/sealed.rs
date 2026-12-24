//! Keep the legacy record name so older servers see an occupied slot.
//! Authenticate the file identity along with the complete recovery record.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use crypto_secretstream::{Header, Key as StreamKey, PullStream, PushStream, Tag};
use zeroize::Zeroizing;

pub(in crate::collab) type Secret = Zeroizing<[u8; StreamKey::BYTES]>;
pub(super) const KEY_FILE: &str = "collab-recovery-v2.key";
const MAX: u64 = 2 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    sealed_v2: String,
}

fn binding(file: &Path) -> io::Result<&[u8]> {
    file.file_name()
        .and_then(|name| name.to_str())
        .map(str::as_bytes)
        .ok_or_else(|| invalid("invalid checkpoint name"))
}

pub(super) fn write(file: &Path, record: &Record, secret: &Secret) -> io::Result<()> {
    let mut packet = Zeroizing::new(serde_json::to_vec(record)?);
    let (header, mut stream) = PushStream::init(rand_core::OsRng, &StreamKey::from(**secret));
    stream
        .push(&mut *packet, binding(file)?, Tag::Final)
        .map_err(|_| io::Error::other("cannot seal draft"))?;
    let mut ciphertext = header.as_ref().to_vec();
    ciphertext.extend_from_slice(&packet);
    let bytes = serde_json::to_vec(&Envelope {
        sealed_v2: STANDARD.encode(ciphertext),
    })?;
    if bytes.len() as u64 > MAX {
        return Err(invalid("oversized collaboration checkpoint"));
    }
    replace_private(file, &bytes)
}

fn bounded_bytes(file: &Path) -> io::Result<Zeroizing<Vec<u8>>> {
    let meta = file.symlink_metadata()?;
    if !meta.is_file() || meta.len() > MAX {
        return Err(invalid("invalid collaboration checkpoint"));
    }
    let mut bytes = Zeroizing::new(Vec::new());
    fs::File::open(file)?
        .take(MAX + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX {
        return Err(invalid("oversized collaboration checkpoint"));
    }
    Ok(bytes)
}

// The daemon holds the directory lock. Never create a replacement key over
// existing encrypted records and never fall back to writing plaintext.
pub(super) fn key(dir: &Path, files: &[PathBuf]) -> io::Result<Secret> {
    let path = dir.join(KEY_FILE);
    let mut secret = Secret::default();
    match path.symlink_metadata() {
        Ok(meta) => {
            if !meta.is_file() || meta.len() != StreamKey::BYTES as u64 {
                return Err(invalid("invalid recovery key"));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if meta.mode() & 0o077 != 0 || meta.uid() != nix::unistd::geteuid().as_raw() {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
            }
            fs::File::open(path)?.read_exact(secret.as_mut())?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            for file in files {
                if serde_json::from_slice::<Envelope>(&bounded_bytes(file)?).is_ok() {
                    return Err(invalid("missing collaboration recovery key"));
                }
            }
            getrandom::getrandom(secret.as_mut())
                .map_err(|_| io::Error::other("cannot generate recovery key"))?;
            replace_private(&path, secret.as_ref())?;
        }
        Err(e) => return Err(e),
    }
    Ok(secret)
}

pub(super) fn read(file: &Path, secret: &Secret) -> io::Result<(Record, bool)> {
    let bytes = bounded_bytes(file)?;
    let Ok(envelope) = serde_json::from_slice::<Envelope>(&bytes) else {
        return Ok((serde_json::from_slice(&bytes)?, true));
    };
    let data = STANDARD
        .decode(envelope.sealed_v2)
        .map_err(|_| invalid("invalid sealed draft"))?;
    let (head, body) = data
        .split_at_checked(Header::BYTES)
        .ok_or_else(|| invalid("missing draft header"))?;
    let mut header = [0; Header::BYTES];
    header.copy_from_slice(head);
    let mut stream = PullStream::init(Header::from(header), &StreamKey::from(**secret));
    let mut packet = Zeroizing::new(body.to_vec());
    if !matches!(stream.pull(&mut *packet, binding(file)?), Ok(Tag::Final)) {
        return Err(invalid("cannot unlock collaboration draft"));
    }
    Ok((serde_json::from_slice(&packet)?, false))
}
