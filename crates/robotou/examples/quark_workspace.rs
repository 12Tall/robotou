//! Small standalone version of the Linux workspace mount for older SSH hosts.
//! It shares the FUSE implementation. No API client, profile or credentials.
#[cfg(all(target_os = "linux", not(test)))]
#[allow(dead_code)]
#[path = "../src/quark/mount/linux.rs"]
mod linux;
#[cfg(all(target_os = "linux", not(test)))]
#[allow(dead_code)]
#[path = "../src/quark/mount/wire.rs"]
mod wire;

#[cfg(all(target_os = "linux", not(test)))]
fn main() -> std::io::Result<()> {
    if std::env::args_os().nth(1).is_some_and(|s| s == "--probe") {
        return Ok(());
    }
    linux::workspace()
}

#[cfg(any(not(target_os = "linux"), test))]
fn main() {}
