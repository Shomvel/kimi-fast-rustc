//! Compile this caller with stock rustc against each semver 1.0.28 rlib.
//! Compare stdout byte-for-byte. Every input ends at a guard page on Linux x86-64.
use semver::{BuildMetadata, Comparator, Prerelease, Version, VersionReq};
use std::ffi::c_void;
use std::io::{self, Write};

unsafe extern "C" {
    fn mmap(p: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn mprotect(p: *mut u8, len: usize, prot: i32) -> i32;
    fn munmap(p: *mut u8, len: usize) -> i32;
}

fn main() {
    const PAGE: usize = 4096;
    let page = unsafe { mmap(std::ptr::null_mut(), PAGE * 2, 3, 0x22, -1, 0) };
    assert_ne!(page as isize, -1);
    assert_eq!(unsafe { mprotect(page.add(PAGE), PAGE, 0) }, 0);
    let mut out = io::BufWriter::new(io::stdout().lock());
    let mut check = |input: &str| {
        assert!(input.len() <= PAGE);
        let s = unsafe {
            let start = page.add(PAGE - input.len());
            std::ptr::copy_nonoverlapping(input.as_ptr(), start, input.len());
            std::str::from_utf8_unchecked(std::slice::from_raw_parts(start, input.len()))
        };
        writeln!(
            out,
            "{s:?} {:?} {:?} {:?} {:?} {:?}",
            VersionReq::parse(s),
            Comparator::parse(s),
            Version::parse(s),
            Prerelease::new(s),
            BuildMetadata::new(s)
        )
        .unwrap();
    };
    for input in [
        " >= 1.2.3-alpha.7, <3 ",
        "^1.0.x",
        "1.02.3-a.b+meta",
        "0.0.0",
    ] {
        for i in 0..input.len() {
            check(&input[..i]);
            for c in (0u8..=127).map(char::from).chain(['é', '１', '🦀']) {
                let mut s = input.to_owned();
                s.replace_range(i..=i, &c.to_string());
                check(&s);
            }
        }
        check(input);
    }
    for n in [0, 1, 7, 8, 9, 15, 16, 31, 32, 127, 128, 1024, PAGE - 4] {
        for suffix in ["", ".", ".0", ".01", "-9", "é", "🦀"] {
            check(&format!("{}{suffix}", "a".repeat(n)));
        }
    }
    assert_eq!(unsafe { munmap(page, PAGE * 2) }, 0);
}
