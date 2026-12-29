use super::*;
use crate::stdlib::worker::Scalar;

// Compare both storage modes, including unaligned ranges, with a sequential
// oracle. On error the consumed part of a private output is unspecified.
fn check(
    input: &[i32],
    expected: Result<Vec<i32>, &'static str>,
    make: impl Fn() -> Box<dyn Block>,
) {
    for borrowed in [false, true] {
        let mut kernel = make();
        let mut cells = vec![0x12345678; input.len() + 2];
        let dst = &mut cells[1..=input.len()];
        if !borrowed {
            dst.copy_from_slice(input);
        }
        let actual = dst
            .chunks_mut(256)
            .zip(input.chunks(256))
            .try_for_each(|(out, src)| kernel.run(out, borrowed.then_some(src)));
        assert_eq!(actual, expected.as_ref().map(|_| ()).map_err(|e| *e));
        if let Ok(values) = &expected {
            assert_eq!(dst, values);
        }
        assert_eq!((cells[0], cells[input.len() + 1]), (0x12345678, 0x12345678));
    }
}

fn scan(input: &[i32]) {
    let mut sum = 0i32;
    let expected = input
        .iter()
        .map(|&x| {
            sum = sum.checked_add(x).ok_or(OVERFLOW)?;
            Ok(sum)
        })
        .collect();
    check(input, expected, || Box::new(prefix()));
}

#[test]
fn scans_check_sequential_prefixes_not_lane_totals_or_tree_intermediates() {
    for (limit, step) in [(i32::MAX, 1), (i32::MIN, -1)] {
        for i in (1..=40).chain([255, 256, 257, 4095, 4096, 4097]) {
            let mut input = vec![0; i + 66];
            input[i - 1..=i + 1].copy_from_slice(&[limit, step, -step]);
            scan(&input);
        }
        // The second half's local subtotal would overflow, but adding the
        // negative offset from the first half makes every prefix legal.
        let mut input = vec![0; 256];
        input[0] = -step;
        input[4] = limit;
        input[5] = step;
        scan(&input);
    }
}

#[test]
fn scans_preserve_carry_through_lanes_checkpoints_and_scalar_tails() {
    let mut state = 7531u32;
    let input: Vec<_> = (0..4200)
        .map(|_| {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            (state as i16) as i32
        })
        .collect();
    for n in (0..=48).chain(248..=266).chain(4088..=4112) {
        scan(&input[1..1 + n]);
    }
}

#[test]
fn maps_match_checked_scalar_for_every_lane_extreme_constants_and_tails() {
    let extremes = [
        i32::MIN,
        i32::MIN + 1,
        -65536,
        -37,
        -2,
        -1,
        0,
        1,
        2,
        37,
        65536,
        i32::MAX - 1,
        i32::MAX,
    ];
    for k in extremes {
        for (operator, op) in [
            (Scalar::Add, Op::Add(k)),
            (Scalar::Sub, Op::Sub(k)),
            (Scalar::Mul, Op::MulAdd(k, 0)),
            (Scalar::And, Op::And(k)),
            (Scalar::Or, Op::Or(k)),
            (Scalar::Xor, Op::Xor(k)),
        ] {
            let scalar = move |x| operator.apply(x, k);
            let make = || Box::new(Map::new(scalar, Some(op))) as Box<dyn Block>;
            let mut input = [0; 41];
            for i in (0..8).chain([31, 32, 39, 40]) {
                for value in extremes {
                    input[i] = value;
                    check(&input, input.iter().copied().map(scalar).collect(), make);
                }
                input[i] = 0;
            }
            let values: Vec<_> = (0..519).map(|i| (i % 67) - 33).collect();
            check(
                &values[1..],
                values[1..].iter().copied().map(scalar).collect(),
                make,
            );
        }
    }
}

#[test]
fn compound_maps_validate_each_intermediate_and_selected_lane() {
    for op in [
        Op::Abs,
        Op::Square,
        Op::Clamp(-25, 128),
        Op::Clamp(9, 9),
        Op::MulAdd(2, -1),
        Op::MulAdd(-3, 7),
        Op::MulAdd(1, i32::MAX),
        Op::MulAdd(-1, i32::MIN),
        Op::MulAdd(0, -7),
    ] {
        let scalar = move |x: i32| {
            match op {
                Op::Abs => x.checked_abs(),
                Op::Square => x.checked_mul(x),
                Op::Clamp(lo, hi) => Some(x.clamp(lo, hi)),
                Op::MulAdd(k, bias) => x
                    .checked_mul(k)
                    .and_then(|product| product.checked_add(bias)),
                _ => unreachable!(),
            }
            .ok_or(OVERFLOW)
        };
        let mut input = [0; 295];
        for i in (0..8).chain([254, 255, 256, 287, 288, 294]) {
            for value in [
                i32::MIN,
                -46341,
                -46340,
                -26,
                -1,
                0,
                1,
                129,
                46340,
                46341,
                1 << 30,
                i32::MAX,
            ] {
                input[i] = value;
                check(&input, input.iter().copied().map(scalar).collect(), || {
                    Box::new(Map::new(scalar, Some(op)))
                });
            }
            input[i] = 0;
        }
    }
}

#[test]
fn fallback_keeps_scalar_evaluation_order_and_stops_at_first_error() {
    let mut data = [0; 256];
    let mut next = 0;
    let mut map = Map::new(
        move |_| {
            next += 1;
            if next == 41 { Err("first") } else { Ok(next) }
        },
        None,
    );
    assert_eq!(map.run(&mut data, None), Err("first"));
    assert_eq!(&data[39..42], &[40, 0, 0]);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn avx2_covers_only_complete_vectors_above_threshold() {
    let mut dst = [0; 63];
    for n in 0..=63 {
        let used = vectors(&mut dst[..n], None, Some(Op::Or(1)), &mut 0).unwrap();
        assert_eq!(
            used,
            if n >= 32 && std::is_x86_feature_detected!("avx2") {
                n / 8 * 8
            } else {
                0
            }
        );
    }
}
