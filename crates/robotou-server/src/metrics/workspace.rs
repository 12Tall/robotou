//! Optional, host-local readings. Never infer a workspace volume from the daemon's cwd.
use crate::proto::DiskSpace;
use std::{
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

/// Limit both latency and the number of outstanding OS calls on stalled network mounts.
pub fn disk_space(root: &Path) -> Option<DiskSpace> {
    static ACTIVE: AtomicUsize = AtomicUsize::new(0);
    if !root.is_absolute() {
        return None;
    }
    struct Probe;
    impl Drop for Probe {
        fn drop(&mut self) {
            ACTIVE.fetch_sub(1, Ordering::Relaxed);
        }
    }
    ACTIVE
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < 4).then_some(n + 1)
        })
        .ok()?;
    let guard = Probe;
    let path = root.to_owned();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("workspace-disk".into())
        .spawn(move || {
            let _guard = guard;
            let _ = tx.send(capacity(&path));
        })
        .ok()?;
    rx.recv_timeout(std::time::Duration::from_millis(300))
        .ok()
        .flatten()
}

#[cfg(unix)]
fn capacity(root: &Path) -> Option<DiskSpace> {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};
    let path = CString::new(root.as_os_str().as_bytes()).ok()?;
    let mut stat = MaybeUninit::uninit();
    // SAFETY: the path is NUL terminated, and statvfs initializes stat on success.
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return None;
        }
        stat.assume_init()
    };
    // The field widths differ across Unix ABIs.
    fn bytes_for(blocks: impl Into<u64>, size: impl Into<u64>) -> Option<u64> {
        blocks.into().checked_mul(size.into())
    }
    let bytes = |blocks| bytes_for(blocks, stat.f_frsize);
    let total = bytes(stat.f_blocks)?;
    let used = total.checked_sub(bytes(stat.f_bfree)?)?;
    let available = bytes(stat.f_bavail)?.min(total - used);
    (total > 0).then_some(DiskSpace {
        total,
        used,
        available,
    })
}

#[cfg(windows)]
fn capacity(root: &Path) -> Option<DiskSpace> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut path: Vec<_> = root.as_os_str().encode_wide().collect();
    if path.contains(&0) {
        return None;
    }
    path.push(0);
    let (mut available, mut total) = (0, 0);
    // SAFETY: valid terminated path and output pointers. Both figures respect caller quotas.
    if unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            &mut total,
            std::ptr::null_mut(),
        )
    } == 0
        || total == 0
    {
        return None;
    }
    Some(DiskSpace {
        total,
        used: total.checked_sub(available)?,
        available,
    })
}

#[cfg(not(any(unix, windows)))]
fn capacity(_: &Path) -> Option<DiskSpace> {
    None
}

#[cfg(not(target_os = "linux"))]
pub(super) fn cpu_temperature() -> Option<f32> {
    None
}

#[cfg(target_os = "linux")]
pub(super) fn cpu_temperature() -> Option<f32> {
    read_temperature(Path::new("/sys/class"))
}

#[cfg(any(target_os = "linux", test))]
fn read_temperature(class: &Path) -> Option<f32> {
    use std::fs;
    fn reading(path: &Path) -> Option<i32> {
        let t = fs::read_to_string(path).ok()?.trim().parse().ok()?;
        (-40_000..=150_000).contains(&t).then_some(t)
    }
    let dirs = |name: &str| {
        fs::read_dir(class.join(name))
            .into_iter()
            .flatten()
            .flatten()
            .map(|d| d.path())
    };
    let mut packages = None;
    let mut fallback = None;
    for dir in dirs("hwmon") {
        let name = fs::read_to_string(dir.join("name")).unwrap_or_default();
        if !matches!(
            name.trim(),
            "coretemp" | "k10temp" | "zenpower" | "cpu_thermal"
        ) {
            continue;
        }
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let file = entry.file_name();
            let Some(key) = file
                .to_str()
                .and_then(|s| s.strip_suffix("_input"))
                .filter(|s| s.starts_with("temp"))
            else {
                continue;
            };
            let label = fs::read_to_string(dir.join(format!("{key}_label"))).unwrap_or_default();
            let is_package = label.starts_with("Package id") || label.trim() == "Tdie";
            // Tctl can include a fan control offset, so prefer Tdie when present.
            if !is_package && !matches!(label.trim(), "" | "Tctl") && !label.starts_with("Core ") {
                continue;
            }
            let value = reading(&entry.path());
            if is_package {
                packages = packages.max(value)
            } else {
                fallback = fallback.max(value)
            }
        }
    }
    let temp = packages.or(fallback).or_else(|| {
        dirs("thermal")
            .filter_map(|dir| {
                let kind = fs::read_to_string(dir.join("type")).ok()?;
                match kind.trim() {
                    "x86_pkg_temp" | "cpu-thermal" | "cpu_thermal" | "cpu-thermal-zone" => {
                        reading(&dir.join("temp"))
                    }
                    _ => None,
                }
            })
            .max()
    })?;
    Some(temp as f32 / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn prefer_package_temperature_and_ignore_unrelated_sensors() {
        let root = tempfile::tempdir().unwrap();
        let class = root.path();
        let chip = class.join("hwmon/hwmon2");
        fs::create_dir_all(&chip).unwrap();
        fs::write(chip.join("name"), "nvme\n").unwrap();
        fs::write(chip.join("temp1_input"), "99000").unwrap();
        assert_eq!(read_temperature(class), None);
        let zone = class.join("thermal/thermal_zone1");
        fs::create_dir_all(&zone).unwrap();
        fs::write(zone.join("type"), "x86_pkg_temp\n").unwrap();
        fs::write(zone.join("temp"), "47000").unwrap();
        assert_eq!(read_temperature(class), Some(47.0));
        fs::write(chip.join("name"), "k10temp").unwrap();
        fs::write(chip.join("temp1_label"), "Tctl").unwrap();
        fs::write(chip.join("temp2_label"), "Tdie").unwrap();
        fs::write(chip.join("temp2_input"), "62500\n").unwrap();
        assert_eq!(read_temperature(class), Some(62.5));
        fs::write(chip.join("name"), "coretemp").unwrap();
        fs::write(chip.join("temp1_label"), "Package id 0").unwrap();
        fs::write(chip.join("temp2_label"), "Package id 1").unwrap();
        assert_eq!(read_temperature(class), Some(99.0));
        fs::write(chip.join("temp1_input"), "bad").unwrap();
        fs::write(chip.join("temp2_input"), "255000").unwrap();
        assert_eq!(read_temperature(class), Some(47.0));
    }

    #[test]
    fn unknown_workspaces_do_not_report_the_server_disk() {
        let dir = tempfile::tempdir().unwrap();
        assert!(disk_space(Path::new(".")).is_none());
        assert!(disk_space(&dir.path().join("missing")).is_none());
        let disk = disk_space(dir.path()).unwrap();
        assert!(disk.total > 0 && disk.available <= disk.total - disk.used);
    }
}
