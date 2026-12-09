use storage_representation::{
    checked_range, forward_parameter, forward_raw, forward_result, mixed_width, overlapping_copy,
    partial_copy, raw_snapshot, signed_order_tag,
};

fn bytes(words: [u64; 2]) -> [u8; 16] {
    let mut result = [0; 16];
    result[..8].copy_from_slice(&words[0].to_le_bytes());
    result[8..].copy_from_slice(&words[1].to_le_bytes());
    result
}

fn checked_storage_matrix() {
    macro_rules! check {
        ($(($module:ident, $ty:ident)),*) => {$(
            for a in [$ty::MIN, $ty::MAX, 0, 1, 7, 17, 0x55u8 as $ty] {
                for b in [$ty::MIN, $ty::MAX, 0, 1, 3, 17, 0xaau8 as $ty] {
                    for (store, expected) in [
                        (storage_representation::$module::add as fn(&mut ($ty, bool), $ty, $ty), a.overflowing_add(b)),
                        (storage_representation::$module::sub, a.overflowing_sub(b)),
                        (storage_representation::$module::mul, a.overflowing_mul(b)),
                    ] {
                        let mut out = (0, !expected.1);
                        store(&mut out, a, b);
                        // Check the raw byte, including noncanonical values, without
                        // interpreting a potentially miscompiled flag as a Rust bool.
                        let flag = unsafe { (&raw const out.1).cast::<u8>().read() };
                        assert_eq!((out.0, flag), (expected.0, u8::from(expected.1)));
                    }
                }
            }
        )*};
    }
    check!(
        (i8_ops, i8),
        (u8_ops, u8),
        (i16_ops, i16),
        (u16_ops, u16),
        (i32_ops, i32),
        (u32_ops, u32),
        (i64_ops, i64),
        (u64_ops, u64)
    );
}

fn main() {
    checked_storage_matrix();
    let mut state = 0x0123_4567_89ab_cdefu64;
    let mut checksum = 0u64;
    for key in [0, 1, 10, 11, 17, u32::MAX] {
        let expected = if key < 1 {
            -1
        } else if key > 10 {
            1
        } else {
            0
        };
        assert_eq!(signed_order_tag(key, 1, 10), expected);
    }
    for start in [i32::MIN, -9, 0, 7, i32::MAX] {
        for step in [i32::MIN, -1, 0, i32::MAX] {
            for count in [0, 1, 2, 5, 37] {
                let (mut a, mut overflow) = (17i32, false);
                for _ in 0..count {
                    let wide = i64::from(a) + i64::from(start);
                    overflow |= i32::try_from(wide).is_err();
                    a = wide as i32;
                }
                let b = (-31i64 - i64::from(step) * i64::from(count)) as i32;
                assert_eq!(checked_range(start, step, count), (a, overflow, b));
            }
        }
    }
    for _ in 0..4096 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let a = state;
        let b = !state.rotate_left(19);
        let replacement = (b >> 5) as u32;
        let byte = (b >> 37) as u8;
        let mut expected = a.to_le_bytes();
        expected[2..6].copy_from_slice(&replacement.to_le_bytes());
        expected[5] = byte;
        assert_eq!(
            mixed_width(a, replacement, byte),
            u64::from_le_bytes(expected)
        );
        let source: [u8; 7] = b.to_le_bytes()[..7].try_into().unwrap();
        let mut expected = bytes([a, b]);
        expected[3..10].copy_from_slice(&source);
        assert_eq!(bytes(partial_copy([a, b], &source)), expected);
        for reverse in [false, true] {
            let mut expected = bytes([a, b]);
            if reverse {
                expected.copy_within(3..14, 0);
            } else {
                expected.copy_within(0..11, 3);
            }
            let actual = overlapping_copy(a, b, reverse);
            assert_eq!(bytes(actual), expected);
            checksum = checksum.wrapping_add(actual[0] ^ actual[1]);
            let expected = if reverse {
                Err((a, (a >> 8) as u8))
            } else {
                Ok([a, a.wrapping_add(1), a.wrapping_mul(7)])
            };
            assert_eq!(forward_result(a, reverse), expected);
            assert_eq!(forward_parameter(expected), expected);
        }
        assert_eq!(raw_snapshot(a), a);
        let mut raw = std::mem::MaybeUninit::<[u64; 3]>::uninit();
        // Transport must preserve the initialized word without requiring the
        // remaining object bytes to be initialized or valid integers.
        unsafe {
            raw.as_mut_ptr().cast::<u64>().write(b);
            let returned = forward_raw(raw);
            assert_eq!(returned.as_ptr().cast::<u64>().read(), b);
        }
    }
    println!("storage-representation {checksum}");
}
