//! Native host telemetry collector for [`crate::proto::Op::Metrics`].
//!
//! Uses zero external dependencies beyond `std` and OS-native APIs (`/proc` and
//! `/sys/class/power_supply` on Linux; `kernel32` FFI on Windows) so static Linux musl builds and
//! offline builds stay clean.

use std::time::{Duration, Instant};

use crate::proto::HostMetrics;
mod workspace;
pub use workspace::disk_space;
pub(crate) use workspace::legacy_readings;

/// Minimum elapsed time between two counter snapshots for computing delta rates.
const MIN_SAMPLE_DT: Duration = Duration::from_millis(50);

/// Aggregate CPU time counters (jiffies on Linux, 100ns ticks on Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct CpuTimes {
    total: u64,
    idle: u64,
}

/// Cumulative disk I/O byte counters across real block devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct DiskTotals {
    read_bytes: u64,
    write_bytes: u64,
}

/// Cumulative network I/O byte counters across non-loopback interfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct NetTotals {
    rx_bytes: u64,
    tx_bytes: u64,
}

/// Raw instantaneous + cumulative readings captured on one poll.
#[derive(Debug, Clone, Default)]
struct RawSample {
    cpu: Option<CpuTimes>,
    cpu_cores: Option<u32>,
    mem_used_bytes: Option<u64>,
    mem_total_bytes: Option<u64>,
    disk: Option<DiskTotals>,
    net: Option<NetTotals>,
    battery_percent: Option<u8>,
    battery_charging: Option<bool>,
    load_avg: Option<[f32; 3]>,
    hostname: Option<String>,
    uptime_secs: Option<u64>,
}

/// Stored counter baseline from the previous accepted sample.
#[derive(Debug, Clone, Copy)]
struct CounterSnapshot {
    at: Instant,
    cpu: Option<CpuTimes>,
    disk: Option<DiskTotals>,
    net: Option<NetTotals>,
}

/// Last computed rate metrics, reused if a subsequent poll arrives sooner than [`MIN_SAMPLE_DT`].
#[derive(Debug, Clone, Copy, Default)]
struct CachedRates {
    cpu_percent: Option<f32>,
    disk_read_bps: Option<u64>,
    disk_write_bps: Option<u64>,
    net_rx_bps: Option<u64>,
    net_tx_bps: Option<u64>,
}

/// Stateful host telemetry sampler that keeps previous raw counters so each poll returns accurate
/// delta CPU utilization and disk/network byte rates.
#[derive(Debug)]
pub struct MetricsSampler {
    prev: Option<CounterSnapshot>,
    cached: CachedRates,
}

#[cfg(unix)]
type Addresses = Vec<(String, std::net::IpAddr)>;

#[cfg(unix)]
pub(crate) fn interface_addresses() -> Option<Addresses> {
    use std::net::IpAddr;
    let mut addresses = Vec::new();
    for entry in nix::ifaddrs::getifaddrs().ok()? {
        let Some(addr) = entry.address else { continue };
        let ip = if let Some(v4) = addr.as_sockaddr_in() {
            IpAddr::V4(v4.ip())
        } else if let Some(v6) = addr.as_sockaddr_in6() {
            IpAddr::V6(v6.ip())
        } else {
            continue;
        };
        if !ip.is_unspecified() && !ip.is_multicast() {
            addresses.push((entry.interface_name, ip));
        }
    }
    addresses.sort_unstable();
    addresses.dedup();
    addresses.truncate(256);
    Some(addresses)
}

impl Default for MetricsSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricsSampler {
    /// Creates a sampler seeded with an immediate baseline counter snapshot.
    pub fn new() -> Self {
        let (cpu, disk, net) = collect_counters();
        Self {
            prev: Some(CounterSnapshot {
                at: Instant::now(),
                cpu,
                disk,
                net,
            }),
            cached: CachedRates::default(),
        }
    }

    /// Collects current host telemetry, computing delta rates against the previous snapshot.
    pub fn sample(&mut self) -> HostMetrics {
        let mut sample = self.sample_at(Instant::now(), collect_raw());
        sample.cpu_temp_c = workspace::cpu_temperature();
        sample
    }

    fn sample_at(&mut self, now: Instant, raw: RawSample) -> HostMetrics {
        let rates =
            match self.prev {
                None => {
                    self.prev = Some(CounterSnapshot {
                        at: now,
                        cpu: raw.cpu,
                        disk: raw.disk,
                        net: raw.net,
                    });
                    CachedRates::default()
                }
                Some(prev) => {
                    let dt = now.saturating_duration_since(prev.at);
                    if dt < MIN_SAMPLE_DT {
                        // Keep the baseline untouched so rapid polling cannot starve the delta window.
                        self.cached
                    } else {
                        let rates =
                            CachedRates {
                                cpu_percent: prev
                                    .cpu
                                    .zip(raw.cpu)
                                    .and_then(|(p, c)| compute_cpu_percent(p, c)),
                                disk_read_bps: prev.disk.zip(raw.disk).and_then(|(p, c)| {
                                    compute_rate_bps(p.read_bytes, c.read_bytes, dt)
                                }),
                                disk_write_bps: prev.disk.zip(raw.disk).and_then(|(p, c)| {
                                    compute_rate_bps(p.write_bytes, c.write_bytes, dt)
                                }),
                                net_rx_bps: prev.net.zip(raw.net).and_then(|(p, c)| {
                                    compute_rate_bps(p.rx_bytes, c.rx_bytes, dt)
                                }),
                                net_tx_bps: prev.net.zip(raw.net).and_then(|(p, c)| {
                                    compute_rate_bps(p.tx_bytes, c.tx_bytes, dt)
                                }),
                            };
                        self.prev = Some(CounterSnapshot {
                            at: now,
                            cpu: raw.cpu,
                            disk: raw.disk,
                            net: raw.net,
                        });
                        self.cached = rates;
                        rates
                    }
                }
            };

        HostMetrics {
            network_addresses: None,
            workspace_disk: None,
            cpu_temp_c: None,
            cpu_percent: rates.cpu_percent,
            cpu_cores: raw.cpu_cores,
            mem_used_bytes: raw.mem_used_bytes,
            mem_total_bytes: raw.mem_total_bytes,
            disk_read_bps: rates.disk_read_bps,
            disk_write_bps: rates.disk_write_bps,
            net_rx_bps: rates.net_rx_bps,
            net_tx_bps: rates.net_tx_bps,
            battery_percent: raw.battery_percent,
            battery_charging: raw.battery_charging,
            load_avg: raw.load_avg,
            hostname: raw.hostname,
            uptime_secs: raw.uptime_secs,
        }
    }
}

/// Computes CPU utilization percentage in `0.0..=100.0` from two cumulative snapshots.
/// Returns `None` when counters did not advance or wrapped/reset.
fn compute_cpu_percent(prev: CpuTimes, curr: CpuTimes) -> Option<f32> {
    if curr.total <= prev.total {
        return None;
    }
    let total_delta = curr.total - prev.total;
    // Linux iowait can occasionally dip by a tick; clamp idle_delta to [0, total_delta].
    let idle_delta = curr.idle.saturating_sub(prev.idle).min(total_delta);
    let busy_delta = total_delta - idle_delta;
    let pct = (busy_delta as f64 / total_delta as f64) * 100.0;
    if !pct.is_finite() {
        return None;
    }
    Some((pct as f32).clamp(0.0, 100.0))
}

/// Computes bytes/sec from two cumulative byte counters over `dt`.
/// Returns `None` if `dt < MIN_SAMPLE_DT` or if the counter wrapped/reset (`curr < prev`).
fn compute_rate_bps(prev: u64, curr: u64, dt: Duration) -> Option<u64> {
    if dt < MIN_SAMPLE_DT {
        return None;
    }
    let delta = curr.checked_sub(prev)?;
    let secs = dt.as_secs_f64();
    if secs <= 0.0 || !secs.is_finite() {
        return None;
    }
    let rate = (delta as f64 / secs).round();
    if !rate.is_finite() || rate < 0.0 {
        return None;
    }
    Some(rate.min(u64::MAX as f64) as u64)
}

#[cfg(any(target_os = "linux", test))]
mod linux_parse {
    use std::collections::HashSet;
    use std::path::Path;

    use super::{CpuTimes, DiskTotals, NetTotals};

    /// Linux `/proc/diskstats` always reports sectors in 512-byte units.
    const SECTOR_BYTES: u64 = 512;

    /// Parses `/proc/stat`, returning aggregate [`CpuTimes`] and logical core count (`cpu0..`).
    pub(super) fn parse_proc_stat(text: &str) -> (Option<CpuTimes>, Option<u32>) {
        let mut cpu = None;
        let mut cores: u32 = 0;

        for line in text.lines() {
            let mut fields = line.split_whitespace();
            let Some(label) = fields.next() else {
                continue;
            };
            if label == "cpu" {
                // Linux includes guest in user and guest_nice in nice, so sum only the first 8
                // fields: user, nice, system, idle, iowait, irq, softirq, steal.
                let mut values = [0u64; 8];
                let mut count = 0;
                for field in fields.take(8) {
                    let Ok(n) = field.parse::<u64>() else {
                        break;
                    };
                    values[count] = n;
                    count += 1;
                }
                if count >= 4 {
                    let total = values[..count]
                        .iter()
                        .copied()
                        .fold(0u64, u64::saturating_add);
                    let idle = values[3].saturating_add(if count >= 5 { values[4] } else { 0 });
                    cpu = Some(CpuTimes { total, idle });
                }
            } else if let Some(rest) = label.strip_prefix("cpu") {
                if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                    cores = cores.saturating_add(1);
                }
            }
        }

        (cpu, (cores > 0).then_some(cores))
    }

    /// Parses `/proc/meminfo`, returning `(mem_used_bytes, mem_total_bytes)`.
    pub(super) fn parse_meminfo(text: &str) -> Option<(u64, u64)> {
        let mut total_kib = None;
        let mut available_kib = None;
        let mut free_kib = None;
        let mut buffers_kib = None;
        let mut cached_kib = None;
        let mut sreclaimable_kib = None;

        for line in text.lines() {
            let Some((key, rest)) = line.split_once(':') else {
                continue;
            };
            let Some(val) = rest
                .split_whitespace()
                .next()
                .and_then(|n| n.parse::<u64>().ok())
            else {
                continue;
            };
            match key.trim() {
                "MemTotal" => total_kib = Some(val),
                "MemAvailable" => available_kib = Some(val),
                "MemFree" => free_kib = Some(val),
                "Buffers" => buffers_kib = Some(val),
                "Cached" => cached_kib = Some(val),
                "SReclaimable" => sreclaimable_kib = Some(val),
                _ => {}
            }
        }

        let total_kib = total_kib?;
        if total_kib == 0 {
            return None;
        }
        let avail_kib = available_kib
            .or_else(|| {
                let free = free_kib?;
                Some(
                    free.saturating_add(buffers_kib.unwrap_or(0))
                        .saturating_add(cached_kib.unwrap_or(0))
                        .saturating_add(sreclaimable_kib.unwrap_or(0)),
                )
            })?
            .min(total_kib);

        let total_bytes = total_kib.saturating_mul(1024);
        let avail_bytes = avail_kib.saturating_mul(1024);
        let used_bytes = total_bytes.saturating_sub(avail_bytes);
        Some((used_bytes, total_bytes))
    }

    fn is_ignored_block_device(name: &str) -> bool {
        name.starts_with("loop")
            || name.starts_with("ram")
            || name.starts_with("zram")
            || name.starts_with("sr")
            || name.starts_with("fd")
    }

    fn is_partition(name: &str, all_names: &HashSet<&str>) -> bool {
        let stem = name.trim_end_matches(|c: char| c.is_ascii_digit());
        if stem.len() == name.len() || stem.is_empty() {
            return false;
        }
        if all_names.contains(stem) {
            return true;
        }
        if let Some(before_p) = stem.strip_suffix('p') {
            if before_p.ends_with(|c: char| c.is_ascii_digit()) && all_names.contains(before_p) {
                return true;
            }
        }
        false
    }

    fn is_stacked_device(name: &str) -> bool {
        name.starts_with("dm-")
            || name
                .strip_prefix("md")
                .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
    }

    /// Parses `/proc/diskstats`, returning cumulative `(read_bytes, write_bytes)` across real block
    /// devices without double-counting partitions or stacked device-mapper/RAID layers.
    pub(super) fn parse_diskstats(text: &str) -> Option<DiskTotals> {
        let mut rows: Vec<(&str, u64, u64)> = Vec::new();
        for line in text.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 10 {
                continue;
            }
            let name = parts[2];
            if is_ignored_block_device(name) {
                continue;
            }
            let (Ok(sectors_read), Ok(sectors_written)) =
                (parts[5].parse::<u64>(), parts[9].parse::<u64>())
            else {
                continue;
            };
            rows.push((name, sectors_read, sectors_written));
        }

        if rows.is_empty() {
            return None;
        }

        let all_names: HashSet<&str> = rows.iter().map(|(name, _, _)| *name).collect();
        let whole: Vec<(&str, u64, u64)> = rows
            .into_iter()
            .filter(|(name, _, _)| !is_partition(name, &all_names))
            .collect();

        if whole.is_empty() {
            return None;
        }

        let has_base_disk = whole.iter().any(|(name, _, _)| !is_stacked_device(name));
        let mut read_bytes: u64 = 0;
        let mut write_bytes: u64 = 0;
        let mut counted = false;

        for (name, sectors_read, sectors_written) in whole {
            if has_base_disk && is_stacked_device(name) {
                continue;
            }
            read_bytes = read_bytes.saturating_add(sectors_read.saturating_mul(SECTOR_BYTES));
            write_bytes = write_bytes.saturating_add(sectors_written.saturating_mul(SECTOR_BYTES));
            counted = true;
        }

        counted.then_some(DiskTotals {
            read_bytes,
            write_bytes,
        })
    }

    /// Parses `/proc/net/dev`, summing RX/TX bytes across all non-loopback interfaces.
    pub(super) fn parse_net_dev(text: &str) -> Option<NetTotals> {
        let mut rx_bytes: u64 = 0;
        let mut tx_bytes: u64 = 0;
        let mut counted = false;

        for line in text.lines() {
            let Some((iface, rest)) = line.split_once(':') else {
                continue;
            };
            let iface = iface.trim();
            if iface.is_empty() || iface == "lo" {
                continue;
            }
            let mut fields = rest.split_whitespace();
            let Some(rx) = fields.next().and_then(|n| n.parse::<u64>().ok()) else {
                continue;
            };
            // Fields 1..=7 are rx packets/errs/drop/fifo/frame/compressed/multicast; field 8 is tx bytes.
            let Some(tx) = fields.nth(7).and_then(|n| n.parse::<u64>().ok()) else {
                continue;
            };
            rx_bytes = rx_bytes.saturating_add(rx);
            tx_bytes = tx_bytes.saturating_add(tx);
            counted = true;
        }

        counted.then_some(NetTotals { rx_bytes, tx_bytes })
    }

    /// Parses `/proc/loadavg`, returning `[1m, 5m, 15m]` load averages.
    pub(super) fn parse_loadavg(text: &str) -> Option<[f32; 3]> {
        let mut fields = text.split_whitespace();
        let l1 = fields.next()?.parse::<f32>().ok()?;
        let l5 = fields.next()?.parse::<f32>().ok()?;
        let l15 = fields.next()?.parse::<f32>().ok()?;
        if !(l1.is_finite() && l5.is_finite() && l15.is_finite()) {
            return None;
        }
        Some([l1, l5, l15])
    }

    /// Parses `/proc/uptime`, returning whole uptime seconds.
    pub(super) fn parse_uptime(text: &str) -> Option<u64> {
        let secs = text.split_whitespace().next()?.parse::<f64>().ok()?;
        if !secs.is_finite() || secs < 0.0 {
            return None;
        }
        Some(secs.min(u64::MAX as f64) as u64)
    }

    fn read_trimmed(path: &Path) -> Option<String> {
        std::fs::read_to_string(path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn read_u64(path: &Path) -> Option<u64> {
        read_trimmed(path)?.parse::<u64>().ok()
    }

    fn ratio_percent(now: u64, full: u64) -> u8 {
        if full == 0 {
            return 0;
        }
        ((now as f64 / full as f64) * 100.0)
            .round()
            .clamp(0.0, 100.0) as u8
    }

    struct BatteryEntry {
        capacity: Option<u8>,
        energy: Option<(u64, u64)>,
        charge: Option<(u64, u64)>,
        status: Option<String>,
    }

    impl BatteryEntry {
        fn percent(&self) -> Option<u8> {
            self.capacity
                .or_else(|| self.energy.map(|(now, full)| ratio_percent(now, full)))
                .or_else(|| self.charge.map(|(now, full)| ratio_percent(now, full)))
        }
    }

    /// Reads battery percentage and charging status from a sysfs power_supply directory
    /// (`/sys/class/power_supply`). Returns `(None, None)` when no system battery is present.
    pub(super) fn read_power_supply_dir(dir: &Path) -> (Option<u8>, Option<bool>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return (None, None);
        };

        let mut batteries = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if read_trimmed(&path.join("type")).as_deref() != Some("Battery") {
                continue;
            }
            // Skip peripheral batteries (e.g. wireless mouse/keyboard) which report scope=Device.
            if read_trimmed(&path.join("scope")).as_deref() == Some("Device") {
                continue;
            }
            if read_trimmed(&path.join("present")).as_deref() == Some("0") {
                continue;
            }

            let capacity = read_trimmed(&path.join("capacity"))
                .and_then(|s| s.parse::<u8>().ok())
                .map(|c| c.min(100));
            let energy = read_u64(&path.join("energy_now"))
                .zip(read_u64(&path.join("energy_full")).filter(|&f| f > 0));
            let charge = read_u64(&path.join("charge_now"))
                .zip(read_u64(&path.join("charge_full")).filter(|&f| f > 0));
            let status = read_trimmed(&path.join("status"));

            batteries.push(BatteryEntry {
                capacity,
                energy,
                charge,
                status,
            });
        }

        if batteries.is_empty() {
            return (None, None);
        }

        let percent = if batteries.len() == 1 {
            batteries[0].percent()
        } else if batteries.iter().all(|b| b.energy.is_some()) {
            let (now, full) = batteries
                .iter()
                .filter_map(|b| b.energy)
                .fold((0u64, 0u64), |(an, af), (n, f)| {
                    (an.saturating_add(n), af.saturating_add(f))
                });
            (full > 0).then(|| ratio_percent(now, full))
        } else if batteries.iter().all(|b| b.charge.is_some()) {
            let (now, full) = batteries
                .iter()
                .filter_map(|b| b.charge)
                .fold((0u64, 0u64), |(an, af), (n, f)| {
                    (an.saturating_add(n), af.saturating_add(f))
                });
            (full > 0).then(|| ratio_percent(now, full))
        } else {
            let values: Vec<u64> = batteries
                .iter()
                .filter_map(|b| b.percent().map(u64::from))
                .collect();
            if values.is_empty() {
                None
            } else {
                let sum: u64 = values.iter().sum();
                Some(((sum as f64 / values.len() as f64).round().clamp(0.0, 100.0)) as u8)
            }
        };

        let has_status = |expected: &str| {
            batteries
                .iter()
                .any(|b| b.status.as_deref() == Some(expected))
        };
        let charging = if has_status("Charging") {
            Some(true)
        } else if has_status("Discharging") {
            Some(false)
        } else if has_status("Full") {
            Some(true)
        } else if has_status("Not charging") {
            Some(false)
        } else {
            None
        };

        (percent, charging)
    }
}

#[cfg(target_os = "linux")]
fn collect_counters() -> (Option<CpuTimes>, Option<DiskTotals>, Option<NetTotals>) {
    let cpu = std::fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|s| linux_parse::parse_proc_stat(&s).0);
    let disk = std::fs::read_to_string("/proc/diskstats")
        .ok()
        .and_then(|s| linux_parse::parse_diskstats(&s));
    let net = std::fs::read_to_string("/proc/net/dev")
        .ok()
        .and_then(|s| linux_parse::parse_net_dev(&s));
    (cpu, disk, net)
}

#[cfg(target_os = "linux")]
fn collect_raw() -> RawSample {
    let (cpu, stat_cores) = std::fs::read_to_string("/proc/stat")
        .ok()
        .map(|s| linux_parse::parse_proc_stat(&s))
        .unwrap_or((None, None));
    let cpu_cores = stat_cores.or_else(|| {
        std::thread::available_parallelism()
            .ok()
            .and_then(|n| u32::try_from(n.get()).ok())
    });
    let (mem_used_bytes, mem_total_bytes) = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| linux_parse::parse_meminfo(&s))
        .map_or((None, None), |(u, t)| (Some(u), Some(t)));
    let disk = std::fs::read_to_string("/proc/diskstats")
        .ok()
        .and_then(|s| linux_parse::parse_diskstats(&s));
    let net = std::fs::read_to_string("/proc/net/dev")
        .ok()
        .and_then(|s| linux_parse::parse_net_dev(&s));
    let (battery_percent, battery_charging) =
        linux_parse::read_power_supply_dir(std::path::Path::new("/sys/class/power_supply"));
    let load_avg = std::fs::read_to_string("/proc/loadavg")
        .ok()
        .and_then(|s| linux_parse::parse_loadavg(&s));
    let uptime_secs = std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|s| linux_parse::parse_uptime(&s));
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    RawSample {
        cpu,
        cpu_cores,
        mem_used_bytes,
        mem_total_bytes,
        disk,
        net,
        battery_percent,
        battery_charging,
        load_avg,
        hostname,
        uptime_secs,
    }
}

#[cfg(windows)]
mod windows_native {
    use super::{CpuTimes, RawSample};

    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }

    impl FileTime {
        fn as_u64(&self) -> u64 {
            (u64::from(self.dw_high_date_time) << 32) | u64::from(self.dw_low_date_time)
        }
    }

    #[repr(C)]
    struct MemoryStatusEx {
        dw_length: u32,
        dw_memory_load: u32,
        ull_total_phys: u64,
        ull_avail_phys: u64,
        ull_total_page_file: u64,
        ull_avail_page_file: u64,
        ull_total_virtual: u64,
        ull_avail_virtual: u64,
        ull_avail_extended_virtual: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct SystemPowerStatus {
        ac_line_status: u8,
        battery_flag: u8,
        battery_life_percent: u8,
        system_status_flag: u8,
        battery_life_time: u32,
        battery_full_life_time: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetSystemTimes(
            lp_idle_time: *mut FileTime,
            lp_kernel_time: *mut FileTime,
            lp_user_time: *mut FileTime,
        ) -> i32;
        fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
        fn GetSystemPowerStatus(lp_system_power_status: *mut SystemPowerStatus) -> i32;
        fn GetTickCount64() -> u64;
    }

    pub(super) fn cpu_times() -> Option<CpuTimes> {
        let mut idle = FileTime::default();
        let mut kernel = FileTime::default();
        let mut user = FileTime::default();
        // SAFETY: all three pointers refer to valid initialized local structs.
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
        if ok == 0 {
            return None;
        }
        // On Windows, `kernel` already includes `idle`.
        let total = kernel.as_u64().saturating_add(user.as_u64());
        Some(CpuTimes {
            total,
            idle: idle.as_u64(),
        })
    }

    fn memory_bytes() -> Option<(u64, u64)> {
        let mut status = MemoryStatusEx {
            dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
            dw_memory_load: 0,
            ull_total_phys: 0,
            ull_avail_phys: 0,
            ull_total_page_file: 0,
            ull_avail_page_file: 0,
            ull_total_virtual: 0,
            ull_avail_virtual: 0,
            ull_avail_extended_virtual: 0,
        };
        // SAFETY: `dw_length` is set to the exact struct size and `status` is valid for writes.
        let ok = unsafe { GlobalMemoryStatusEx(&mut status) };
        if ok == 0 || status.ull_total_phys == 0 {
            return None;
        }
        let total = status.ull_total_phys;
        let used = total.saturating_sub(status.ull_avail_phys);
        Some((used, total))
    }

    fn power_status() -> (Option<u8>, Option<bool>) {
        let mut status = SystemPowerStatus::default();
        // SAFETY: `status` is a valid initialized local struct.
        let ok = unsafe { GetSystemPowerStatus(&mut status) };
        if ok == 0 {
            return (None, None);
        }
        // Bit 7 (128) = no system battery; 255 = unknown status / percentage.
        if (status.battery_flag & 128) != 0
            || status.battery_flag == 255
            || status.battery_life_percent == 255
        {
            return (None, None);
        }
        let percent = Some(status.battery_life_percent.min(100));
        let charging = if (status.battery_flag & 8) != 0 || status.ac_line_status == 1 {
            Some(true)
        } else if status.ac_line_status == 0 {
            Some(false)
        } else {
            None
        };
        (percent, charging)
    }

    pub(super) fn collect_raw() -> RawSample {
        let cpu = cpu_times();
        let cpu_cores = std::thread::available_parallelism()
            .ok()
            .and_then(|n| u32::try_from(n.get()).ok());
        let (mem_used_bytes, mem_total_bytes) =
            memory_bytes().map_or((None, None), |(u, t)| (Some(u), Some(t)));
        let (battery_percent, battery_charging) = power_status();
        // SAFETY: `GetTickCount64` takes no arguments and has no preconditions.
        let uptime_secs = Some(unsafe { GetTickCount64() } / 1000);
        let hostname = std::env::var("COMPUTERNAME")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        RawSample {
            cpu,
            cpu_cores,
            mem_used_bytes,
            mem_total_bytes,
            disk: None,
            net: None,
            battery_percent,
            battery_charging,
            load_avg: None,
            hostname,
            uptime_secs,
        }
    }
}

#[cfg(windows)]
fn collect_counters() -> (Option<CpuTimes>, Option<DiskTotals>, Option<NetTotals>) {
    (windows_native::cpu_times(), None, None)
}

#[cfg(windows)]
fn collect_raw() -> RawSample {
    windows_native::collect_raw()
}

#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "macos")]
fn collect_counters() -> (Option<CpuTimes>, Option<DiskTotals>, Option<NetTotals>) {
    (macos::cpu_times(), None, None)
}

#[cfg(target_os = "macos")]
fn collect_raw() -> RawSample {
    macos::sample()
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn collect_counters() -> (Option<CpuTimes>, Option<DiskTotals>, Option<NetTotals>) {
    (None, None, None)
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn collect_raw() -> RawSample {
    RawSample::default()
}

#[cfg(test)]
mod tests {
    use super::linux_parse::*;
    use super::*;

    #[test]
    fn proc_stat_parses_cpu_totals_cores_and_delta_percent() {
        let s1 = "\
cpu  100 10 50 800 40 0 0 0 5 1
cpu0 50 5 25 400 20 0 0 0 2 0
cpu1 50 5 25 400 20 0 0 0 3 1
intr 12345
";
        let s2 = "\
cpu  130 10 70 845 45 0 0 0 8 1
cpu0 65 5 35 422 22 0 0 0 4 0
cpu1 65 5 35 423 23 0 0 0 4 1
";
        let (t1, cores1) = parse_proc_stat(s1);
        let (t2, cores2) = parse_proc_stat(s2);
        assert_eq!(cores1, Some(2));
        assert_eq!(cores2, Some(2));
        // Guest columns (5, 1) must NOT be added again: total1 = 100+10+50+800+40 = 1000, idle1 = 840.
        assert_eq!(
            t1,
            Some(CpuTimes {
                total: 1000,
                idle: 840
            })
        );
        // total2 = 130+10+70+845+45 = 1100, idle2 = 890 => delta total=100, delta idle=50 => 50%.
        assert_eq!(
            t2,
            Some(CpuTimes {
                total: 1100,
                idle: 890
            })
        );
        let pct = compute_cpu_percent(t1.unwrap(), t2.unwrap()).unwrap();
        assert!((pct - 50.0).abs() < 0.01, "expected 50%, got {pct}");
    }

    #[test]
    fn meminfo_uses_mem_available_and_falls_back_cleanly() {
        let with_avail = "\
MemTotal:       16384000 kB
MemFree:         1000000 kB
MemAvailable:    6144000 kB
Buffers:          500000 kB
Cached:          4000000 kB
";
        let (used, total) = parse_meminfo(with_avail).unwrap();
        assert_eq!(total, 16_384_000 * 1024);
        assert_eq!(used, (16_384_000 - 6_144_000) * 1024);

        let without_avail = "\
MemTotal:       8000000 kB
MemFree:        1000000 kB
Buffers:         500000 kB
Cached:         1500000 kB
SReclaimable:    500000 kB
";
        let (used, total) = parse_meminfo(without_avail).unwrap();
        assert_eq!(total, 8_000_000 * 1024);
        assert_eq!(used, (8_000_000 - 3_500_000) * 1024);
    }

    #[test]
    fn diskstats_skips_loop_ram_partitions_and_stacked_duplicates() {
        let sample = "\
   7       0 loop0 100 0 2000 10 50 0 1000 5 0 0 0
   1       0 ram0 50 0 1000 5 20 0 500 2 0 0 0
 252       0 zram0 10 0 400 1 10 0 400 1 0 0 0
   8       0 sda 100 0 1000 10 50 0 2000 5 0 0 0
   8       1 sda1 90 0 900 9 40 0 1800 4 0 0 0
   8       2 sda2 10 0 100 1 10 0 200 1 0 0 0
 259       0 nvme0n1 200 0 3000 20 100 0 4000 10 0 0 0
 259       1 nvme0n1p1 180 0 2800 18 90 0 3800 9 0 0 0
 253       0 dm-0 200 0 3000 20 100 0 4000 10 0 0 0
   9       0 md0 50 0 500 5 25 0 500 5 0 0 0
";
        let totals = parse_diskstats(sample).unwrap();
        // Only sda (1000r, 2000w) + nvme0n1 (3000r, 4000w) => 4000r, 6000w sectors.
        assert_eq!(totals.read_bytes, 4000 * 512);
        assert_eq!(totals.write_bytes, 6000 * 512);

        // Fallback when only dm-0 exists (e.g. container): still counted!
        let dm_only = " 253 0 dm-0 200 0 500 20 100 0 700 10 0 0 0\n";
        let dm_totals = parse_diskstats(dm_only).unwrap();
        assert_eq!(dm_totals.read_bytes, 500 * 512);
        assert_eq!(dm_totals.write_bytes, 700 * 512);
    }

    #[test]
    fn net_dev_excludes_loopback_and_handles_no_space_after_colon() {
        let sample = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 9999999   10000    0    0    0     0          0         0  9999999   10000    0    0    0     0       0          0
  eth0:    1000      10    0    0    0     0          0         0     2000      20    0    0    0     0       0          0
wlan0:123456789  100000    0    0    0     0          0         0 87654321   50000    0    0    0     0       0          0
";
        let totals = parse_net_dev(sample).unwrap();
        assert_eq!(totals.rx_bytes, 1000 + 123_456_789);
        assert_eq!(totals.tx_bytes, 2000 + 87_654_321);

        let lo_only = "\
Inter-|   Receive |  Transmit
 face |bytes packets errs drop fifo frame compressed multicast|bytes packets errs drop fifo colls carrier compressed
    lo: 100 1 0 0 0 0 0 0 100 1 0 0 0 0 0 0
";
        assert_eq!(parse_net_dev(lo_only), None);
    }

    #[test]
    fn power_supply_handles_charging_discharging_fallback_and_absent() {
        // Desktop / VM: AC only, no battery.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("AC")).unwrap();
        std::fs::write(dir.path().join("AC/type"), "Mains\n").unwrap();
        assert_eq!(read_power_supply_dir(dir.path()), (None, None));

        // Peripheral mouse battery (scope=Device) must be ignored.
        let mouse = dir.path().join("hidpp_battery_0");
        std::fs::create_dir(&mouse).unwrap();
        std::fs::write(mouse.join("type"), "Battery\n").unwrap();
        std::fs::write(mouse.join("scope"), "Device\n").unwrap();
        std::fs::write(mouse.join("capacity"), "55\n").unwrap();
        std::fs::write(mouse.join("status"), "Discharging\n").unwrap();
        assert_eq!(read_power_supply_dir(dir.path()), (None, None));

        // Real laptop battery charging.
        let bat0 = dir.path().join("BAT0");
        std::fs::create_dir(&bat0).unwrap();
        std::fs::write(bat0.join("type"), "Battery\n").unwrap();
        std::fs::write(bat0.join("capacity"), "78\n").unwrap();
        std::fs::write(bat0.join("status"), "Charging\n").unwrap();
        assert_eq!(read_power_supply_dir(dir.path()), (Some(78), Some(true)));

        // Discharging with energy_now/energy_full fallback (no capacity file).
        std::fs::remove_file(bat0.join("capacity")).unwrap();
        std::fs::write(bat0.join("energy_now"), "25000000\n").unwrap();
        std::fs::write(bat0.join("energy_full"), "50000000\n").unwrap();
        std::fs::write(bat0.join("status"), "Discharging\n").unwrap();
        assert_eq!(read_power_supply_dir(dir.path()), (Some(50), Some(false)));

        // Charge fallback when energy files are absent and status is Full.
        std::fs::remove_file(bat0.join("energy_now")).unwrap();
        std::fs::remove_file(bat0.join("energy_full")).unwrap();
        std::fs::write(bat0.join("charge_now"), "4000\n").unwrap();
        std::fs::write(bat0.join("charge_full"), "4000\n").unwrap();
        std::fs::write(bat0.join("status"), "Full\n").unwrap();
        assert_eq!(read_power_supply_dir(dir.path()), (Some(100), Some(true)));
    }

    #[test]
    fn loadavg_and_uptime_parse_cleanly() {
        assert_eq!(
            parse_loadavg("0.42 0.31 0.25 1/512 12345\n"),
            Some([0.42, 0.31, 0.25])
        );
        assert_eq!(parse_loadavg("bad"), None);
        assert_eq!(parse_uptime("12345.67 98765.43\n"), Some(12345));
        assert_eq!(parse_uptime("-5.0 0.0\n"), None);
    }

    #[test]
    fn sampler_handles_deltas_tiny_dt_and_counter_reset() {
        let t0 = Instant::now();
        let mut sampler = MetricsSampler {
            prev: None,
            cached: CachedRates::default(),
        };

        let make_raw = |total, idle, r, w, rx, tx| RawSample {
            cpu: Some(CpuTimes { total, idle }),
            cpu_cores: Some(4),
            mem_used_bytes: Some(1024),
            mem_total_bytes: Some(4096),
            disk: Some(DiskTotals {
                read_bytes: r,
                write_bytes: w,
            }),
            net: Some(NetTotals {
                rx_bytes: rx,
                tx_bytes: tx,
            }),
            ..RawSample::default()
        };

        // First call establishes baseline: instantaneous fields present, rates None.
        let m0 = sampler.sample_at(t0, make_raw(1000, 800, 10_000, 20_000, 5_000, 1_000));
        assert_eq!(m0.cpu_percent, None);
        assert_eq!(m0.disk_read_bps, None);
        assert_eq!(m0.mem_used_bytes, Some(1024));

        // Too soon (< 50ms): baseline untouched, returns None cached rates.
        let m_soon = sampler.sample_at(
            t0 + Duration::from_millis(10),
            make_raw(1020, 810, 11_000, 21_000, 6_000, 1_500),
        );
        assert_eq!(m_soon.cpu_percent, None);
        assert_eq!(m_soon.net_rx_bps, None);

        // 2s after t0: delta computed against t0 (not t0+10ms!).
        let m1 = sampler.sample_at(
            t0 + Duration::from_secs(2),
            make_raw(1200, 950, 14_000, 26_000, 9_000, 3_000),
        );
        // CPU: total delta=200, idle delta=150 => busy=50 => 25%.
        assert!((m1.cpu_percent.unwrap() - 25.0).abs() < 0.01);
        assert_eq!(m1.disk_read_bps, Some(2_000));
        assert_eq!(m1.disk_write_bps, Some(3_000));
        assert_eq!(m1.net_rx_bps, Some(2_000));
        assert_eq!(m1.net_tx_bps, Some(1_000));

        // Another rapid poll (< 50ms) reuses cached rates instead of blanking out.
        let m_rapid = sampler.sample_at(
            t0 + Duration::from_millis(2020),
            make_raw(1205, 955, 14_100, 26_100, 9_100, 3_100),
        );
        assert_eq!(m_rapid.disk_read_bps, Some(2_000));
        assert!((m_rapid.cpu_percent.unwrap() - 25.0).abs() < 0.01);

        // Counter reset/wrap: produces None safely without overflow/panic and resets baseline.
        let m_reset = sampler.sample_at(
            t0 + Duration::from_secs(4),
            make_raw(500, 400, 100, 200, 50, 10),
        );
        assert_eq!(m_reset.cpu_percent, None);
        assert_eq!(m_reset.disk_read_bps, None);
        assert_eq!(m_reset.disk_write_bps, None);
        assert_eq!(m_reset.net_rx_bps, None);
        assert_eq!(m_reset.net_tx_bps, None);

        // Next poll after reset recovers cleanly.
        let m_recover = sampler.sample_at(
            t0 + Duration::from_secs(5),
            make_raw(600, 420, 1_100, 2_200, 550, 110),
        );
        assert!((m_recover.cpu_percent.unwrap() - 80.0).abs() < 0.01);
        assert_eq!(m_recover.disk_read_bps, Some(1_000));
        assert_eq!(m_recover.disk_write_bps, Some(2_000));
        assert_eq!(m_recover.net_rx_bps, Some(500));
        assert_eq!(m_recover.net_tx_bps, Some(100));
    }
}
