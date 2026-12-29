use super::{matrix, transform};

#[test]
fn matrix_dispatch_preserves_each_scalar_bit_on_rectangular_tails() {
    for rows in 1..=9 {
        for inner in [1, 7, 8, 9, 17] {
            for cols in 1..=23 {
                let a: Vec<_> = (0..rows * inner)
                    .map(|i| ((i * 7 % 29) as f64 - 15.0) / 17.0)
                    .collect();
                let b: Vec<_> = (0..inner * cols)
                    .map(|i| ((i * 3 % 17) as f64 - 9.0) / 11.0)
                    .collect();
                let mut expected = vec![0.0; rows * cols];
                matrix::scalar(&a, &b, &mut expected, inner, cols);
                let actual = matrix::multiply(&a, &b, rows, inner, cols).unwrap();
                for i in 0..rows {
                    for j in 0..cols {
                        let mut sum = 0.0_f64;
                        for k in 0..inner {
                            sum += a[i * inner + k] * b[k * cols + j];
                        }
                        let at = i * cols + j;
                        assert_eq!(sum.to_bits(), expected[at].to_bits());
                        assert_eq!(
                            sum.to_bits(),
                            actual[at].to_bits(),
                            "{rows} {inner} {cols} [{i},{j}]"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn fft_round_trip_covers_the_largest_workspaces() {
    for n in [
        1, 2, 3, 17, 33, 63, 65, 97, 127, 128, 257, 1024, 65535, 65536,
    ] {
        let r: Vec<_> = (0..n).map(|i| (i % 37) as f64 / 37.0 - 0.5).collect();
        let s: Vec<_> = (0..n).map(|i| (i % 19) as f64 / 19.0 - 0.5).collect();
        let (a, b) = transform::transform(&r, &s, false).unwrap();
        let (x, y) = transform::transform(&a, &b, true).unwrap();
        for (actual, expected) in x.iter().chain(&y).zip(r.iter().chain(&s)) {
            assert!(
                (actual - expected).abs() < 5e-12,
                "{n}: {actual} vs {expected}"
            );
        }
    }
}
