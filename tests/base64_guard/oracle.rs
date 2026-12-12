//! Stock caller for each base64 0.22.1 rlib, Linux x86-64.
//! Compare both the precise error and all writes before the error.
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use std::ffi::c_void;
use std::io::{self, Write};

unsafe extern "C" {
    fn mmap(p: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn mprotect(p: *mut u8, len: usize, prot: i32) -> i32;
    fn munmap(p: *mut c_void, len: usize) -> i32;
}

fn main() {
    const PAGE: usize = 4096;
    let p = unsafe { mmap(std::ptr::null_mut(), 4 * PAGE, 3, 0x22, -1, 0) };
    assert_ne!(p as isize, -1);
    for end in [PAGE, 3 * PAGE] {
        assert_eq!(unsafe { mprotect(p.add(end), PAGE, 0) }, 0);
    }
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    for engine in [STANDARD, URL_SAFE_NO_PAD] {
        let mut check = |s: &[u8], cap: usize| {
            assert!(s.len() <= PAGE && cap + 8 <= PAGE);
            // Disjoint pages. Include an eight-byte canary before the destination.
            let (src, dst) = unsafe {
                let src = std::slice::from_raw_parts_mut(p.add(PAGE - s.len()), s.len());
                src.copy_from_slice(s);
                let dst = std::slice::from_raw_parts_mut(p.add(3 * PAGE - cap - 8), cap + 8);
                dst.fill(0xa5);
                (src, dst)
            };
            let status = engine.decode_slice(src, &mut dst[8..]);
            writeln!(stdout, "{status:?} {dst:02x?}").unwrap();
        };
        for n in 0usize..=80 {
            let input: Vec<_> = (0..n).map(|i| (i * 73 + n) as u8).collect();
            let mut s = engine.encode(input).into_bytes();
            for cap in [0, n.saturating_sub(1), n, n + 1] {
                check(&s, cap);
            }
            for pos in 0..s.len() {
                let saved = s[pos];
                for byte in [0xff, b'='] {
                    s[pos] = byte;
                    check(&s, n + 3);
                }
                s[pos] = saved;
                check(&s[..pos], n);
            }
        }
    }
    assert_eq!(unsafe { munmap(p.cast(), 4 * PAGE) }, 0);
}
