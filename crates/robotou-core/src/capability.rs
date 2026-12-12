//! Random opaque text for local capability URLs and request authorities.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;

/// Returns `bytes` of operating-system randomness encoded without URL padding.
///
/// This is an authority, not a user-facing identifier. Failure to obtain secure randomness is
/// fatal because continuing with a predictable local-Web token would be unsafe.
pub fn random_text(bytes: usize) -> String {
    let mut buffer = vec![0_u8; bytes];
    getrandom::getrandom(&mut buffer).expect("the OS gives random bytes");
    URL_SAFE_NO_PAD.encode(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_have_the_requested_entropy_and_are_url_safe() {
        let first = random_text(32);
        let second = random_text(32);
        assert_eq!(first.len(), 43);
        assert_ne!(first, second);
        assert!(first
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')));
    }
}
