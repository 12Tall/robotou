//! Versioned, bounded incremental uploads. All offsets refer to the installed
//! executable. The patch cannot name a path or modify the live binary.
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

const INDEX: &[u8; 8] = b"RBTIDX01";
const PATCH: &[u8; 8] = b"RBTPAT01";
pub(super) const LIMIT: usize = 256 * 1024 * 1024;
pub(super) const MIN: usize = 4096;
const MAX: usize = 32768;
const LITERAL: u32 = u32::MAX;
const RECORD: usize = 4 + 32;

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

// Gear rolling hash for content-defined boundaries. An insertion near the
// start of an executable should not invalidate every subsequent block.
const GEAR: [u32; 256] = {
    let mut table = [0; 256];
    let mut x = 0x31415926u32;
    let mut i = 0;
    while i < 256 {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        table[i] = x;
        i += 1;
    }
    table
};

fn boundary(bytes: &[u8]) -> usize {
    let mut fingerprint = 0u32;
    for (i, &byte) in bytes.iter().take(MAX).enumerate().skip(MIN - 1) {
        fingerprint = (fingerprint << 1).wrapping_add(GEAR[usize::from(byte)]);
        if fingerprint & 8191 == 0 {
            return i + 1;
        }
    }
    bytes.len().min(MAX)
}

/// A constant-size read buffer on the host, including for very large builds.
fn signatures(mut base: impl Read, mut out: impl Write) -> io::Result<()> {
    out.write_all(INDEX)?;
    let mut buf = [0u8; MAX];
    let mut filled = 0;
    let mut total = 0;
    loop {
        while filled < MAX {
            let n = base.read(&mut buf[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
            total += n;
            if total > LIMIT {
                return Err(invalid());
            }
        }
        if filled == 0 {
            return Ok(());
        }
        let n = boundary(&buf[..filled]);
        out.write_all(&(n as u32).to_be_bytes())?;
        out.write_all(&Sha256::digest(&buf[..n]))?;
        buf.copy_within(n..filled, 0);
        filled -= n;
    }
}

/// Emit (source offset, length) or (LITERAL, length, bytes). If the index
/// and patch together would save less than 10%, prefer a normal upload.
pub(super) fn plan(index: &[u8], binary: &[u8], cancel: &AtomicBool) -> Option<Vec<u8>> {
    if !(MIN..=LIMIT).contains(&binary.len()) {
        return None;
    }
    let budget = binary.len() * 9 / 10;
    let (rows, trailing) = index.strip_prefix(INDEX)?.as_chunks::<RECORD>();
    if rows.is_empty() || !trailing.is_empty() || rows.len() > LIMIT / MIN || index.len() >= budget
    {
        return None;
    }
    let mut known = HashMap::new();
    let mut offset = 0usize;
    for (i, row) in rows.iter().enumerate() {
        let n = u32::from_be_bytes(row[..4].try_into().ok()?) as usize;
        if n == 0 || n > MAX || n < MIN && i + 1 != rows.len() || offset + n > LIMIT {
            return None;
        }
        known.insert((&row[4..], n), offset as u32);
        offset += n;
    }
    let mut patch = PATCH.to_vec();
    patch.extend_from_slice(&(binary.len() as u32).to_be_bytes());
    let mut rest = binary;
    while !rest.is_empty() {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let n = boundary(rest);
        let digest = Sha256::digest(&rest[..n]);
        let from = known.get(&(&digest[..], n)).copied().unwrap_or(LITERAL);
        patch.extend_from_slice(&from.to_be_bytes());
        patch.extend_from_slice(&(n as u32).to_be_bytes());
        if from == LITERAL {
            patch.extend_from_slice(&rest[..n]);
        }
        if patch.len() + index.len() >= budget {
            return None;
        }
        rest = &rest[n..];
    }
    Some(patch)
}

fn number(input: &mut impl Read) -> io::Result<usize> {
    let mut buf = [0; 4];
    input.read_exact(&mut buf)?;
    Ok(u32::from_be_bytes(buf) as usize)
}

fn assemble(
    mut base: impl Read + Seek,
    mut patch: impl Read,
    mut dest: impl Write,
) -> io::Result<()> {
    let mut magic = [0; 8];
    patch.read_exact(&mut magic)?;
    let mut left = number(&mut patch)?;
    if &magic != PATCH || !(MIN..=LIMIT).contains(&left) {
        return Err(invalid());
    }
    let mut buf = [0; MAX];
    while left > 0 {
        let from = number(&mut patch)?;
        let n = number(&mut patch)?;
        if n == 0 || n > MAX || n > left || (n < MIN && n != left) {
            return Err(invalid());
        }
        if from == LITERAL as usize {
            patch.read_exact(&mut buf[..n])?;
        } else {
            if from > LIMIT - n {
                return Err(invalid());
            }
            base.seek(SeekFrom::Start(from as u64))?;
            base.read_exact(&mut buf[..n])?;
        }
        dest.write_all(&buf[..n])?;
        left -= n;
    }
    if patch.read(&mut buf[..1])? != 0 {
        return Err(invalid());
    }
    Ok(())
}

/// Internal SSH role. No daemon connection or private session state is needed.
pub fn serve(args: &[String]) -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let base = File::open(&exe)?;
    if base.metadata()?.len() > LIMIT as u64 {
        return Err(invalid());
    }
    match args {
        [] => {
            let mut out = io::BufWriter::new(io::stdout().lock());
            signatures(base, &mut out)?;
            out.flush()
        }
        [nonce] => stage(&exe, base, nonce),
        _ => Err(invalid()),
    }
}

fn stage(exe: &Path, base: File, nonce: &str) -> io::Result<()> {
    if nonce.is_empty() || nonce.len() > 40 || !nonce.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    let dir = exe.parent().ok_or_else(invalid)?;
    let file = dir.join(format!(".robotou.delta-{nonce}"));
    let meta = fs::symlink_metadata(&file)?;
    if !meta.is_file() || meta.len() > LIMIT as u64 {
        return Err(invalid());
    }
    let patch = BufReader::new(File::open(file)?);
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    assemble(base, patch, &mut tmp)?;
    tmp.as_file().sync_all()?;
    let out = dir.join(format!(
        ".robotou.upload-{nonce}{}",
        std::env::consts::EXE_SUFFIX
    ));
    tmp.persist_noclobber(out).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    fn fixture() -> Vec<u8> {
        let mut x = 123456789u32;
        (0..1024 * 1024)
            .map(|_| {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                (x >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn inserted_and_removed_bytes_do_not_force_a_full_upload() {
        let old = fixture();
        let mut index = Vec::new();
        signatures(&old[..], &mut index).unwrap();
        let cancel = AtomicBool::new(false);
        let mut new = old.clone();
        new.splice(100..102, b"longer replacement".iter().copied());
        new.drain(600000..600033);
        new.extend_from_slice(b"tail");
        let patch = plan(&index, &new, &cancel).unwrap();
        assert!(patch.len() + index.len() < new.len() / 5);
        let mut out = Vec::new();
        assemble(Cursor::new(&old), &patch[..], &mut out).unwrap();
        assert_eq!(out, new);
        assert!(plan(&index, &vec![1; old.len()], &cancel).is_none());
        assert!(plan(&index[..index.len() - 1], &old, &cancel).is_none());
        cancel.store(true, Ordering::Relaxed);
        assert!(plan(&index, &old, &cancel).is_none());
    }

    #[test]
    fn partial_or_invalid_patch_never_publishes_an_executable() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("robotou");
        let bytes = fixture();
        fs::write(&exe, &bytes).unwrap();
        let mut index = Vec::new();
        signatures(&bytes[..], &mut index).unwrap();
        let good = plan(&index, &bytes, &AtomicBool::new(false)).unwrap();
        let patch = dir.path().join(".robotou.delta-10");
        let dest = dir.path().join(format!(
            ".robotou.upload-10{}",
            std::env::consts::EXE_SUFFIX
        ));
        for bad in [
            good[..good.len() - 1].to_vec(),
            [good.clone(), vec![0]].concat(),
            vec![0; 32],
        ] {
            fs::write(&patch, bad).unwrap();
            assert!(stage(&exe, File::open(&exe).unwrap(), "10").is_err());
            assert!(!dest.exists());
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        }
        fs::write(&patch, &good).unwrap();
        assert!(stage(&exe, File::open(&exe).unwrap(), "../10").is_err());
        stage(&exe, File::open(&exe).unwrap(), "10").unwrap();
        assert_eq!(fs::read(&dest).unwrap(), bytes);
        assert!(stage(&exe, File::open(&exe).unwrap(), "10").is_err());
        assert_eq!(fs::read(&exe).unwrap(), bytes);
    }
}
