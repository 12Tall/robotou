//! Page-owned storage independent of the Rust heap.
use super::syscall;
use std::io;
use std::ptr::NonNull;

pub(super) const PAGE: usize = 4096;

#[derive(Debug)]
pub(super) struct Region {
    base: NonNull<u8>,
    len: usize,
}

// SAFETY: a Region uniquely owns its anonymous memory. Mutation requires
// exclusive access and no pointers are retained after ownership is returned.
unsafe impl Send for Region {}
unsafe impl Sync for Region {}

impl Region {
    pub(super) fn new(bytes: usize) -> io::Result<Self> {
        let len = bytes
            .checked_next_multiple_of(PAGE)
            .filter(|&n| n != 0 && n <= isize::MAX as usize)
            .ok_or(io::ErrorKind::OutOfMemory)?;
        // SAFETY: anonymous private pages without MAP_FIXED. No executable permission.
        let addr = unsafe { syscall(9, [0, len, 3, 0x22, usize::MAX, 0]) }?;
        let Some(base) = NonNull::new(addr as *mut u8) else {
            // SAFETY: even address zero would be an owned mapping.
            unsafe { syscall(11, [addr, len, 0, 0, 0, 0]) }?;
            return Err(io::ErrorKind::OutOfMemory.into());
        };
        Ok(Self { base, len })
    }

    pub(super) fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping is initialized by the kernel and lives through the borrow.
        unsafe { std::slice::from_raw_parts(self.base.as_ptr(), self.len) }
    }

    pub(super) fn grow(&mut self, needed: usize) -> io::Result<()> {
        if needed <= self.len {
            return Ok(());
        }
        let mut next = Self::new(needed.max(self.len.saturating_mul(2)))?;
        next.bytes_mut()[..self.len].copy_from_slice(self.bytes());
        *self = next;
        Ok(())
    }

    pub(super) fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: exclusive borrow of this writable private mapping.
        unsafe { std::slice::from_raw_parts_mut(self.base.as_ptr(), self.len) }
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: unmap the complete owned region once, after the last borrow.
        unsafe {
            let _ = syscall(11, [self.base.as_ptr() as usize, self.len, 0, 0, 0, 0]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_preserves_content_and_failure_keeps_the_previous_mapping() {
        assert!(Region::new(0).is_err());
        let mut region = Region::new(1).unwrap();
        assert_eq!(region.bytes().as_ptr() as usize % PAGE, 0);
        region.bytes_mut()[0] = 37;
        region.grow(PAGE + 1).unwrap();
        assert_eq!(region.bytes().len(), 2 * PAGE);
        let old = region.bytes().as_ptr();
        assert!(region.grow(usize::MAX).is_err());
        assert_eq!(old, region.bytes().as_ptr());
        assert_eq!(region.bytes()[0], 37);
        assert_eq!(region.bytes()[PAGE], 0);
    }
}
