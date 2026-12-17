//! Restrict both ends to the process account. Do not use the default pipe ACL
//! (which can grant read access to other users) or trust the endpoint name.
use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null_mut, NonNull};
use windows_sys::Win32::{
    Foundation::{LocalFree, HANDLE},
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            GetSecurityInfo, SDDL_REVISION_1, SE_KERNEL_OBJECT,
        },
        GetTokenInformation, TokenUser, OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES,
        SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

/// Owned allocation returned by a Windows security API.
pub(super) struct Descriptor(NonNull<c_void>);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: each successful conversion/query transfers exactly one LocalAlloc block.
        unsafe {
            LocalFree(self.0.as_ptr());
        }
    }
}

fn allocation(ptr: *mut c_void) -> io::Result<Descriptor> {
    NonNull::new(ptr)
        .map(Descriptor)
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

/// SAFETY: sid must remain a valid SID through the conversion.
unsafe fn sid_text(sid: PSID) -> io::Result<String> {
    let mut text = null_mut();
    if sid.is_null() || unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _owner = allocation(text.cast())?;
    // SAFETY: on success the returned string is NUL-terminated and owned above.
    let mut len = 0;
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    String::from_utf16(unsafe { std::slice::from_raw_parts(text, len) })
        .map_err(|_| io::ErrorKind::InvalidData.into())
}

pub(super) fn account() -> io::Result<String> {
    // The variable-length SID follows the aligned TOKEN_USER in the same block.
    #[repr(C)]
    struct User {
        token: TOKEN_USER,
        sid: [u8; SECURITY_MAX_SID_SIZE as usize],
    }
    let mut user = std::mem::MaybeUninit::<User>::uninit();
    let mut raw = null_mut();
    let mut len = 0;
    // SAFETY: the token is owned on success. The query writes to an aligned
    // buffer of the supplied length; the SID is used only while that buffer lives.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle::from_raw_handle(raw);
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            user.as_mut_ptr().cast(),
            size_of::<User>() as u32,
            &mut len,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        sid_text((*user.as_ptr()).token.User.Sid)
    }
}

impl Descriptor {
    pub(super) fn private(sid: &str) -> io::Result<Self> {
        // Set the owner explicitly as well: elevated tokens may otherwise use
        // Administrators as the default owner. No inherited permissions.
        let sddl: Vec<_> = format!("O:{sid}D:P(A;;GA;;;{sid})\0")
            .encode_utf16()
            .collect();
        let mut descriptor = null_mut();
        // SAFETY: sddl is NUL-terminated and descriptor receives a LocalAlloc block.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        allocation(descriptor)
    }

    pub(super) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.as_ptr(),
            bInheritHandle: 0,
        }
    }
}

pub(super) fn verify_owner(pipe: HANDLE, expected: &str) -> io::Result<()> {
    let mut owner = null_mut();
    let mut block = null_mut();
    // SAFETY: pipe is open; only the owner and its backing descriptor are requested.
    let status = unsafe {
        GetSecurityInfo(
            pipe,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut block,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let _descriptor = allocation(block)?;
    // SAFETY: owner points into the descriptor held above.
    if unsafe { sid_text(owner)? } != expected {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}
