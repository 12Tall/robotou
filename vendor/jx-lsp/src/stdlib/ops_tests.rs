use super::ops::*;

#[test]
fn collection_hash_folds_each_utf8_byte() {
    assert_eq!(hash_string("") as u32, 0x811c9dc5);
    assert_eq!(hash_string("foobar") as u32, 0xbf9cf968);
    let bytes = [0xe6u8, 0xa2, 0xa8, 0, 0xf0, 0x9f, 0x8e, 0xaf];
    let expected = bytes.into_iter().fold(0x811c9dc5u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x01000193)
    });
    assert_eq!(hash_string("梨\0🎯") as u32, expected);
}

#[test]
fn integer_operations_at_limits() {
    let values = [
        i32::MIN,
        i32::MIN + 1,
        -2,
        -1,
        0,
        1,
        2,
        i32::MAX - 1,
        i32::MAX,
    ];
    for (i, &a) in values.iter().enumerate() {
        for (j, &b) in values.iter().enumerate() {
            assert_eq!(min(a, b), values[if i < j { i } else { j }]);
            assert_eq!(max(a, b), values[if i > j { i } else { j }]);
        }
        let even = [i32::MIN, -2, 0, 2, i32::MAX - 1].contains(&a);
        assert_eq!(is_even(a), even);
        assert_eq!(is_odd(a), !even);
    }
}

#[test]
fn all_ascii_codes_and_case_mappings() {
    let ascii: String = (0u8..=127).map(char::from).collect();
    assert!(is_ascii(&ascii));
    let upper = to_upper(&ascii).unwrap();
    let lower = to_lower(&ascii).unwrap();
    assert_eq!(upper.len(), 128);
    assert_eq!(lower.len(), 128);

    for byte in 0u8..=127 {
        let code = i32::from(byte);
        assert_eq!(code_at(&ascii, code), Ok(code));
        assert_eq!(from_code(code).unwrap().as_bytes(), &[byte]);
        assert_eq!(
            upper.as_bytes()[usize::from(byte)],
            match byte {
                b'a'..=b'z' => byte - 32,
                _ => byte,
            }
        );
        assert_eq!(
            lower.as_bytes()[usize::from(byte)],
            match byte {
                b'A'..=b'Z' => byte + 32,
                _ => byte,
            }
        );
    }
}

#[test]
fn empty_and_out_of_bounds() {
    assert!(is_ascii(""));
    assert_eq!(to_upper(""), Ok(String::new()));
    assert_eq!(to_lower(""), Ok(String::new()));
    assert_eq!(code_at("", 0), Err("ASCII index out of bounds"));
    for i in [i32::MIN, -1, 3, i32::MAX] {
        assert_eq!(code_at("abc", i), Err("ASCII index out of bounds"));
    }
    for code in [i32::MIN, -1, 128, 255, 256, i32::MAX] {
        assert_eq!(from_code(code), Err("ASCII code must be in 0..127"));
    }
}

#[test]
fn rejects_non_ascii_anywhere() {
    let error = "expected an ASCII string";
    for s in ["\u{80}abc", "aébc", "abc🦀"] {
        assert!(!is_ascii(s));
        assert_eq!(to_upper(s), Err(error));
        assert_eq!(to_lower(s), Err(error));
        for i in [-1, 0, i32::MAX] {
            assert_eq!(code_at(s, i), Err(error));
        }
    }
}
