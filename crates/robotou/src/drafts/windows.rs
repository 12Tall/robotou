//! A draft key on Windows is a user-DPAPI envelope, never a raw key or a
//! stored vault password. No UI, credential prompts, or plaintext fallback.
use super::{File, Path, Secret};
use anyhow::{ensure, Result};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Component, Prefix};
use std::ptr::{null, null_mut};
use std::{io, io::Read};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::Cryptography::{CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB},
    Storage::FileSystem::{
        GetFileType, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_TYPE_DISK,
    },
};
use zeroize::{Zeroize, Zeroizing};

const MAX_ENVELOPE: u64 = 16 * 1024;
// Public purpose binding, not a password. Keep in sync with the PowerShell example.
const PURPOSE: &[u8] = b"robotou/editor-draft-key/v1";

pub(super) fn check_store_path(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute()
            && matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))),
        "expected an absolute drive path"
    );
    ensure!(
        path.components().all(|c| match c {
            Component::Normal(name) => name.to_str().is_some_and(super::safe_name),
            Component::Prefix(_) | Component::RootDir => true,
            _ => false,
        }),
        "invalid draft store path"
    );
    Ok(())
}

pub(super) fn open_regular(path: &Path) -> Result<File> {
    check_store_path(path)?;
    let file = File::options()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    // SAFETY: file owns the handle until after the synchronous type check.
    ensure!(
        meta.is_file()
            && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && unsafe { GetFileType(file.as_raw_handle()) } == FILE_TYPE_DISK,
        "expected a regular disk file"
    );
    Ok(file)
}

/// DPAPI allocates its own output, including on a successful unwrap with the
/// wrong key length. Wipe that memory before freeing it on every return path.
struct Output(CRYPT_INTEGER_BLOB);

impl Output {
    fn bytes(&mut self) -> &mut [u8] {
        if self.0.pbData.is_null() {
            return &mut [];
        }
        // SAFETY: only successful DPAPI calls construct a populated Output.
        unsafe { std::slice::from_raw_parts_mut(self.0.pbData, self.0.cbData as usize) }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.bytes().zeroize();
        // SAFETY: DPAPI returned this allocation for LocalFree; null is allowed.
        unsafe {
            LocalFree(self.0.pbData.cast());
        }
    }
}

fn blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr().cast_mut(),
    }
}

pub(super) fn load_key(path: &Path) -> Result<Secret> {
    let mut envelope = Zeroizing::new(Vec::new());
    open_regular(path)?
        .take(MAX_ENVELOPE + 1)
        .read_to_end(&mut envelope)?;
    ensure!(
        (33..=MAX_ENVELOPE).contains(&(envelope.len() as u64)),
        "invalid DPAPI envelope"
    );
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: both bounded input slices remain live and are read-only. Output
    // ownership transfers only on success. Neither UI nor a description is requested.
    if unsafe {
        CryptUnprotectData(
            &blob(&envelope),
            null_mut(),
            &blob(PURPOSE),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    } == 0
    {
        return Err(io::Error::last_os_error().into());
    }
    let mut output = Output(output);
    let mut key = Secret::default();
    ensure!(output.bytes().len() == key.len(), "expected a 32-byte key");
    key.copy_from_slice(output.bytes());
    Ok(key)
}

#[cfg(test)]
pub(super) fn protect(bytes: &[u8]) -> Vec<u8> {
    use windows_sys::Win32::Security::Cryptography::CryptProtectData;
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: live input slices, current user scope, and a valid output pointer.
    let ok = unsafe {
        CryptProtectData(
            &blob(bytes),
            null(),
            &blob(PURPOSE),
            null(),
            null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    assert_ne!(ok, 0, "{}", io::Error::last_os_error());
    Output(output).bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_names_exclude_device_streams_and_reserve_windows_aliases() {
        use super::super::{reservation_key, safe_relative};
        for name in [
            r"dir\nul.txt",
            "dir/COM1",
            "draft:stream",
            "trail. ",
            r"C:\outside",
        ] {
            assert!(!safe_relative(Path::new(name)), "{name}");
        }
        assert_eq!(
            reservation_key(r"\\?\C:\work\notes.txt".into()),
            reservation_key(r"C:\WORK\NOTES.TXT".into())
        );
        assert!(check_store_path(Path::new(r"\\remote\share\key")).is_err());
    }

    #[test]
    fn only_a_valid_dpapi_envelope_for_a_32_byte_key_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key.dpapi");
        assert!(load_key(Path::new("relative")).is_err());
        assert!(open_regular(Path::new(r"\\.\pipe\not-a-file")).is_err());
        assert!(open_regular(Path::new(r"C:\file:stream")).is_err());
        for invalid in [
            vec![5; 32],
            vec![0; MAX_ENVELOPE as usize + 1],
            protect(&[7; 31]),
        ] {
            std::fs::write(&path, invalid).unwrap();
            assert!(load_key(&path).is_err());
        }
        let mut sealed = protect(&[9; 32]);
        std::fs::write(&path, &sealed).unwrap();
        assert_eq!(*load_key(&path).unwrap(), [9; 32]);
        sealed.truncate(sealed.len() / 2);
        std::fs::write(&path, sealed).unwrap();
        assert!(load_key(&path).is_err());
    }
}
