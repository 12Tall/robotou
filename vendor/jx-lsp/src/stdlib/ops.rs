// Private bucket hash. Keep the wrapping UTF-8 loop in sync with x64.
pub fn hash_string(s: &str) -> i32 {
    s.bytes().fold(2166136261u32, |h, byte| {
        (h ^ u32::from(byte)).wrapping_mul(16777619)
    }) as i32
}

pub fn min(a: i32, b: i32) -> i32 {
    a.min(b)
}

pub fn max(a: i32, b: i32) -> i32 {
    a.max(b)
}

#[allow(dead_code)]
pub fn min_i64(a: i64, b: i64) -> i64 {
    a.min(b)
}

#[allow(dead_code)]
pub fn max_i64(a: i64, b: i64) -> i64 {
    a.max(b)
}

pub fn is_even(x: i32) -> bool {
    x % 2 == 0
}

pub fn is_odd(x: i32) -> bool {
    !is_even(x)
}

pub fn abs(x: i32) -> Result<i32, &'static str> {
    x.checked_abs().ok_or("i32 overflow")
}

pub fn abs_i64(x: i64) -> Result<i64, &'static str> {
    x.checked_abs().ok_or("i64 overflow")
}

pub fn clamp<T: PartialOrd>(x: T, low: T, high: T) -> Result<T, &'static str> {
    // An unordered bound is invalid. An unordered value or a signed zero
    // equal to a bound must be returned unchanged.
    if low <= high {
        Ok(if x < low {
            low
        } else if x > high {
            high
        } else {
            x
        })
    } else {
        Err("invalid clamp bounds")
    }
}

pub fn is_negative_zero(x: f64) -> bool {
    x.to_bits() == (-0.0f64).to_bits()
}

// Use the same Unicode tables as the compiler, including in Rust AOT.
pub fn is_alphabetic(s: &str) -> bool {
    !s.is_empty() && s.chars().all(char::is_alphabetic)
}

pub fn is_alphanumeric(s: &str) -> bool {
    !s.is_empty() && s.chars().all(char::is_alphanumeric)
}

pub fn is_whitespace(s: &str) -> bool {
    !s.is_empty() && s.chars().all(char::is_whitespace)
}

pub fn quote_char(s: &str) -> Result<String, &'static str> {
    let mut chars = s.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Ok(format!("{c:?}")),
        _ => Err("expected a single Unicode scalar"),
    }
}

pub fn is_ascii(s: &str) -> bool {
    s.is_ascii()
}

fn require_ascii(s: &str) -> Result<(), &'static str> {
    if is_ascii(s) {
        Ok(())
    } else {
        Err("expected an ASCII string")
    }
}

pub fn to_upper(s: &str) -> Result<String, &'static str> {
    require_ascii(s)?;
    Ok(s.to_ascii_uppercase())
}

pub fn to_lower(s: &str) -> Result<String, &'static str> {
    require_ascii(s)?;
    Ok(s.to_ascii_lowercase())
}

pub fn code_at(s: &str, i: i32) -> Result<i32, &'static str> {
    require_ascii(s)?;
    if i < 0 {
        return Err("ASCII index out of bounds");
    }
    s.as_bytes()
        .get(i as usize)
        .map(|&byte| i32::from(byte))
        .ok_or("ASCII index out of bounds")
}

pub fn from_code(code: i32) -> Result<String, &'static str> {
    if !(0..=127).contains(&code) {
        return Err("ASCII code must be in 0..127");
    }
    Ok((code as u8 as char).to_string())
}

pub fn byte_at(s: &str, i: i32) -> Result<i32, &'static str> {
    s.as_bytes()
        .get(i as usize)
        .copied()
        .map(i32::from)
        .ok_or("byte index out of bounds")
}

pub fn utf8_char(word: i32, size: i32) -> Result<String, &'static str> {
    word.to_le_bytes()
        .get(..size as usize)
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .filter(|s| s.chars().count() == 1)
        .map(str::to_owned)
        .ok_or("invalid UTF-8 character")
}
