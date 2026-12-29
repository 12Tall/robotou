//! Linux x86-64 LP64 services for the compiler and VM. Generated Rust keeps
//! the standard-library implementations as an independent reference.
pub(crate) mod file;
mod memory;
pub(crate) mod stream;
pub(crate) mod task;

use std::io;

// SAFETY: callers select the syscall and supply all live buffers, descriptors
// and lengths. The kernel may read and write memory, including atomic words.
unsafe fn syscall(n: usize, args: [usize; 6]) -> io::Result<usize> {
    let result: usize;
    unsafe {
        std::arch::asm!("syscall", inlateout("rax") n => result,
            in("rdi") args[0], in("rsi") args[1], in("rdx") args[2],
            in("r10") args[3], in("r8") args[4], in("r9") args[5],
            lateout("rcx") _, lateout("r11") _, options(nostack));
    }
    if result >= (-4095isize) as usize {
        Err(io::Error::from_raw_os_error(result.wrapping_neg() as i32))
    } else {
        Ok(result)
    }
}
