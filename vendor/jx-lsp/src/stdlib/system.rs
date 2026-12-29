// The VM uses host syscalls. Generated Rust supplies the same two primitive
// operations via libc. No time or entropy is sampled at compilation.
pub fn unix_millis() -> Result<i64, &'static str> {
    let (seconds, nanos) = super::system_io::clock(0).ok_or("wall clock unavailable")?;
    seconds
        .checked_mul(1000)
        .and_then(|ms| ms.checked_add(nanos / 1_000_000))
        .ok_or("wall clock out of range")
}

pub fn monotonic_nanos() -> Result<i64, &'static str> {
    let (seconds, nanos) = super::system_io::clock(1).ok_or("monotonic clock unavailable")?;
    if seconds < 0 {
        return Err("monotonic clock unavailable");
    }
    seconds
        .checked_mul(1_000_000_000)
        .and_then(|n| n.checked_add(nanos))
        .ok_or("monotonic clock out of range")
}

pub fn secure_i32() -> Result<i32, &'static str> {
    let mut bytes = [0; 4];
    let mut rest = &mut bytes[..];
    while !rest.is_empty() {
        match super::system_io::random(rest) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(n) if n > 0 && n <= rest.len() => rest = &mut rest[n..],
            _ => return Err("system random source unavailable"),
        }
    }
    Ok(i32::from_le_bytes(bytes))
}
