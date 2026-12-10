#![no_std]
#![feature(core_intrinsics)]
#![allow(internal_features)]
use core::intrinsics::compare_bytes;

// Keep the length dynamic at each call but known on its incoming edge.
macro_rules! bounded {
    ($n:ident, $k:ident, $cmp:expr) => {{
        macro_rules! arm {
            ($size:expr) => {
                if $n == $size { $cmp } else { 3 }
            };
        }
        match $k {
            0 => arm!(0),
            1 => arm!(1),
            2 => arm!(2),
            3 => arm!(3),
            4 => arm!(4),
            5 => arm!(5),
            6 => arm!(6),
            7 => arm!(7),
            8 => arm!(8),
            9 => arm!(9),
            10 => arm!(10),
            _ => 3,
        }
    }};
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn equal(a: *const u8, b: *const u8, n: usize, k: usize) -> i32 {
    bounded!(n, k, (unsafe { compare_bytes(a, b, n) } == 0) as i32)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn ordered(a: *const u8, b: *const u8, n: usize, k: usize) -> i32 {
    bounded!(n, k, unsafe { compare_bytes(a, b, n) }.signum())
}
