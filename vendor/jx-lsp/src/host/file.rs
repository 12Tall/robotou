//! Descriptor ownership stays with File until the single checked close.
use super::{memory::Region, syscall};
use std::ffi::{CStr, CString};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const CWD: usize = (-100isize) as usize;
const CLOEXEC: usize = 0o2000000;
const EXCLUSIVE: usize = 0o301; // WRONLY | CREAT | EXCL

fn retry<T>(mut call: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match call() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

pub(crate) struct File(OwnedFd);

impl AsFd for File {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl File {
    fn fd(&self) -> usize {
        self.0.as_raw_fd() as usize
    }

    fn open_at(dir: usize, name: &CStr, flags: usize, mode: usize) -> io::Result<Self> {
        // SAFETY: openat borrows name and returns a fresh descriptor on success.
        let fd = retry(|| unsafe {
            syscall(
                257,
                [dir, name.as_ptr() as usize, flags | CLOEXEC, mode, 0, 0],
            )
        })?;
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd as i32) }))
    }

    fn regular(&self) -> io::Result<bool> {
        // Linux x86-64 struct stat is 144 bytes, st_mode at offset 24.
        let mut stat = [0u64; 18];
        // SAFETY: fstat has exclusive access to this full, aligned buffer.
        retry(|| unsafe { syscall(5, [self.fd(), stat.as_mut_ptr() as usize, 0, 0, 0, 0]) })?;
        Ok(stat[3] & 0o170000 == 0o100000)
    }
}

pub(crate) fn open_read(path: &Path) -> io::Result<File> {
    // Do not wait for a FIFO writer before checking the opened descriptor.
    File::open_at(CWD, &CString::new(path.as_os_str().as_bytes())?, 0o4000, 0)
}

pub(crate) fn close(file: File) -> io::Result<()> {
    // SAFETY: consume ownership even on EINTR. Retrying risks closing a reused fd.
    unsafe { syscall(3, [file.0.into_raw_fd() as usize, 0, 0, 0, 0, 0]) }.map(drop)
}

pub(crate) fn read(fd: i32, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: read borrows a writable slice, never the descriptor's ownership.
    unsafe {
        syscall(
            0,
            [fd as usize, buf.as_mut_ptr() as usize, buf.len(), 0, 0, 0],
        )
    }
}

pub(crate) fn write(fd: i32, buf: &[u8]) -> io::Result<usize> {
    // SAFETY: write borrows the initialized bytes only for this call.
    unsafe { syscall(1, [fd as usize, buf.as_ptr() as usize, buf.len(), 0, 0, 0]) }
}

impl Read for &File {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        read(self.0.as_raw_fd(), buf)
    }
}

impl Write for File {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        write(self.0.as_raw_fd(), buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn directory(parent: &str) -> io::Result<File> {
    // O_PATH | O_DIRECTORY keeps search-only directories usable.
    File::open_at(CWD, &CString::new(parent)?, 0o10200000, 0)
}

pub(crate) fn create(dir: &File, name: &CStr) -> io::Result<File> {
    File::open_at(dir.fd(), name, EXCLUSIVE, 0o600)
}

pub(crate) fn rename_new(dir: &File, temp: &CStr, dest: &CStr) -> io::Result<()> {
    // SAFETY: renameat2 borrows both names and the same pinned directory.
    retry(|| unsafe {
        syscall(
            316,
            [
                dir.fd(),
                temp.as_ptr() as usize,
                dir.fd(),
                dest.as_ptr() as usize,
                1,
                0,
            ],
        )
    })
    .map(drop)
}

pub(crate) fn unlink(dir: &File, temp: &CStr) -> io::Result<()> {
    unlink_at(dir.fd(), temp)
}

pub(crate) fn remove_temp(temp: &CStr) -> io::Result<()> {
    unlink_at(CWD, temp)
}

fn unlink_at(dir: usize, temp: &CStr) -> io::Result<()> {
    // SAFETY: unlinkat borrows the name, relative to a live directory or CWD.
    retry(|| unsafe { syscall(263, [dir, temp.as_ptr() as usize, 0, 0, 0, 0]) }).map(drop)
}

pub(crate) fn executable(temp: &CStr) -> io::Result<File> {
    File::open_at(CWD, temp, EXCLUSIVE, 0o755)
}

pub(crate) fn link(temp: &CStr, output: &CStr) -> io::Result<()> {
    // SAFETY: linkat borrows two terminated names and cannot replace output.
    retry(|| unsafe {
        syscall(
            265,
            [
                CWD,
                temp.as_ptr() as usize,
                CWD,
                output.as_ptr() as usize,
                0,
                0,
            ],
        )
    })
    .map(drop)
}

pub(crate) fn regular(file: &File) -> io::Result<bool> {
    file.regular()
}

// A private snapshot avoids SIGBUS and changing bytes if another process
// truncates or replaces a source during parsing. Never trust st_size for EOF.
pub(crate) struct Source {
    storage: Region,
    len: usize,
}

impl Source {
    pub(crate) fn read(path: &Path) -> io::Result<Self> {
        let file = open_read(path)?;
        let result = file.regular().and_then(|regular| {
            if regular {
                Self::load(&file)
            } else {
                Err(io::Error::other("not a regular source file"))
            }
        });
        let closed = close(file);
        let source = result?;
        closed?;
        Ok(source)
    }

    fn load(mut reader: impl Read) -> io::Result<Self> {
        let mut storage = Region::new(1)?;
        let mut len = 0;
        loop {
            if len == storage.bytes().len() {
                let mut extra = [0];
                if retry(|| reader.read(&mut extra))? == 0 {
                    break;
                }
                storage.grow(len + 1)?;
                storage.bytes_mut()[len] = extra[0];
                len += 1;
            }
            let n = retry(|| reader.read(&mut storage.bytes_mut()[len..]))?;
            if n == 0 {
                break;
            }
            len += n;
        }
        std::str::from_utf8(&storage.bytes()[..len]).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "stream did not contain valid UTF-8",
            )
        })?;
        Ok(Self { storage, len })
    }
}

impl std::ops::Deref for Source {
    type Target = str;
    fn deref(&self) -> &str {
        // SAFETY: validated exactly this prefix before freezing the snapshot.
        unsafe { std::str::from_utf8_unchecked(&self.storage.bytes()[..self.len]) }
    }
}

pub(crate) fn sync(fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: fsync borrows a live fd and takes no pointer arguments.
    retry(|| unsafe { syscall(74, [fd.as_raw_fd() as usize, 0, 0, 0, 0, 0]) }).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::tests::Fixture;

    #[test]
    fn source_freezes_bytes_across_page_boundaries_and_rejects_invalid_text() {
        let dir = Fixture::new();
        for n in [0, 4095, 4096, 4097, 8192, 65536] {
            let input = "a".repeat(n);
            let path = dir.write("input.jx", &input);
            let snapshot = Source::read(&path).unwrap();
            std::fs::write(&path, [0xff]).unwrap();
            assert_eq!(&*snapshot, input);
            assert_eq!(
                Source::read(&path).err().unwrap().kind(),
                io::ErrorKind::InvalidData
            );
        }
        assert_eq!(
            Source::read(&dir.0).err().unwrap().to_string(),
            "not a regular source file"
        );
    }
}
