//! Mach host counters, sampled without starting subprocesses or requiring privileges.
use super::{CpuTimes, RawSample};
use std::{mem, ptr, sync::OnceLock};

fn host() -> libc::host_t {
    // Darwin exports this entry point in libSystem.
    extern "C" {
        fn mach_host_self() -> libc::host_t;
    }
    static HOST: OnceLock<libc::host_t> = OnceLock::new();
    // SAFETY: retain one send right for the process lifetime, not one per sample.
    *HOST.get_or_init(|| unsafe { mach_host_self() })
}

pub(super) fn cpu_times() -> Option<CpuTimes> {
    let mut ticks = [0i32; libc::CPU_STATE_MAX as usize];
    let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
    // SAFETY: HOST_CPU_LOAD_INFO returns four integer-sized tick counters.
    let rc = unsafe {
        libc::host_statistics(
            host(),
            libc::HOST_CPU_LOAD_INFO,
            ticks.as_mut_ptr(),
            &mut count,
        )
    };
    if rc != 0 || count as usize != ticks.len() {
        return None;
    }
    let ticks = ticks.map(|n| u64::from(n as u32));
    Some(CpuTimes {
        total: ticks.iter().sum(),
        idle: ticks[libc::CPU_STATE_IDLE as usize],
    })
}

fn memory() -> Option<(u64, u64)> {
    let mut total = 0u64;
    let mut len = mem::size_of_val(&total);
    // SAFETY: hw.memsize is a read-only uint64_t. The VM buffer and word count
    // are the matching Darwin definitions, including on Apple Silicon.
    unsafe {
        if libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            ptr::addr_of_mut!(total).cast(),
            &mut len,
            ptr::null_mut(),
            0,
        ) != 0
            || len != 8
            || total == 0
        {
            return None;
        }
        let mut vm: libc::vm_statistics64 = mem::zeroed();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        if libc::host_statistics64(
            host(),
            libc::HOST_VM_INFO64,
            ptr::addr_of_mut!(vm).cast(),
            &mut count,
        ) != 0
            || count == 0
        {
            return None;
        }
        let size = u64::try_from(libc::sysconf(libc::_SC_PAGESIZE)).ok()?;
        let free = u64::from(vm.free_count).checked_mul(size)?;
        Some((total.checked_sub(free)?, total))
    }
}

pub(super) fn sample() -> RawSample {
    let (mem_used_bytes, mem_total_bytes) = memory().unzip();
    let mut load = [0.; 3];
    let mut clock = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: both calls write into initialized storage with the stated capacity.
    let load_avg =
        (unsafe { libc::getloadavg(load.as_mut_ptr(), 3) } == 3).then(|| load.map(|v| v as f32));
    let uptime_secs = (unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut clock) } == 0)
        .then_some(clock.tv_sec as u64);
    RawSample {
        cpu: cpu_times(),
        cpu_cores: std::thread::available_parallelism()
            .ok()
            .map(|n| n.get() as u32),
        mem_used_bytes,
        mem_total_bytes,
        load_avg,
        uptime_secs,
        ..RawSample::default()
    }
}
