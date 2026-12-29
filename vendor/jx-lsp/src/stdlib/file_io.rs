// Reference implementation, also embedded by the Rust backend.
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

pub fn open_read(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(0o4000);
    }
    options.open(path)
}

pub fn regular(file: &File) -> io::Result<bool> {
    file.metadata().map(|m| m.is_file())
}

#[cfg(unix)]
pub fn close(file: File) -> io::Result<()> {
    use std::os::fd::IntoRawFd;
    // SAFETY: consume the descriptor once. musl close masks EINTR.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let status = unsafe { linux::syscall(3, file.into_raw_fd()) };
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let status = {
        unsafe extern "C" {
            fn close(fd: i32) -> i32;
        }
        unsafe { close(file.into_raw_fd()) }
    };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
pub fn close(file: File) -> io::Result<()> {
    drop(file);
    Ok(())
}

pub fn read(fd: i32, buf: &mut [u8]) -> io::Result<usize> {
    unsafe extern "C" {
        fn read(fd: i32, buf: *mut std::ffi::c_void, count: usize) -> isize;
    }
    // SAFETY: the slice remains writable throughout the call.
    let n = unsafe { read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    usize::try_from(n).map_err(|_| io::Error::last_os_error())
}

pub fn write(fd: i32, buf: &[u8]) -> io::Result<usize> {
    unsafe extern "C" {
        fn write(fd: i32, buf: *const std::ffi::c_void, count: usize) -> isize;
    }
    // SAFETY: the slice remains readable throughout the call.
    let n = unsafe { write(fd, buf.as_ptr().cast(), buf.len()) };
    usize::try_from(n).map_err(|_| io::Error::last_os_error())
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub use linux::*;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux {
    use super::*;
    use std::ffi::{CStr, c_char, c_long};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::fs::OpenOptionsExt;
    unsafe extern "C" {
        pub(super) fn syscall(n: c_long, ...) -> c_long;
        fn openat(dir: i32, path: *const c_char, flags: i32, ...) -> i32;
        fn unlinkat(dir: i32, path: *const c_char, flags: i32) -> i32;
    }

    pub fn directory(parent: &str) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .custom_flags(0o10200000)
            .open(parent)
    }

    pub fn create(dir: &File, name: &CStr) -> io::Result<File> {
        // SAFETY: openat borrows name and transfers a fresh fd on success.
        let fd = unsafe { openat(dir.as_raw_fd(), name.as_ptr(), 0o2000301, 0o600u32) };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(unsafe { File::from_raw_fd(fd) })
        }
    }

    pub fn rename_new(dir: &File, temp: &CStr, dest: &CStr) -> io::Result<()> {
        let fd = dir.as_raw_fd();
        // SAFETY: renameat2 with RENAME_NOREPLACE on the pinned directory.
        let status = unsafe { syscall(316, fd, temp.as_ptr(), fd, dest.as_ptr(), 1u32) };
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub fn unlink(dir: &File, temp: &CStr) -> io::Result<()> {
        // SAFETY: the directory and name remain valid throughout the call.
        let status = unsafe { unlinkat(dir.as_raw_fd(), temp.as_ptr(), 0) };
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}
