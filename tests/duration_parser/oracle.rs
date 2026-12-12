//! Run the same stock-rustc caller against the two humantime 2.4.0 builds.
//! Include errors and fractional/overflow paths absent from the timing loop.
use std::ffi::c_void;
use std::io::{self, Write};

unsafe extern "C" {
    fn mmap(p: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn mprotect(p: *mut u8, len: usize, prot: i32) -> i32;
    fn munmap(p: *mut u8, len: usize) -> i32;
}

const PAGE: usize = 4096;

fn main() {
    // Linux x86-64: a writable page followed by a completely inaccessible one.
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
        writeln!(out, "{s:?} {:?}", humantime::parse_duration(s)).unwrap();
    };
    for unit in [
        "nanos",
        "nsec",
        "ns",
        "usec",
        "us",
        "µs",
        "millis",
        "msec",
        "ms",
        "seconds",
        "second",
        "secs",
        "sec",
        "s",
        "minutes",
        "minute",
        "min",
        "mins",
        "m",
        "hours",
        "hour",
        "hr",
        "hrs",
        "h",
        "days",
        "day",
        "d",
        "weeks",
        "week",
        "wk",
        "wks",
        "w",
        "months",
        "month",
        "M",
        "years",
        "year",
        "yr",
        "yrs",
        "y",
        "",
        "µ",
        "fortnight",
        "nanosecs",
        "µsec",
        "μs",
        "秒",
    ] {
        for n in [
            "0",
            "1",
            "1.1",
            "0.000000001",
            "1.",
            "999999999",
            "1000000000",
            "18446744073709551614",
            "18446744073709551615",
            "18446744073709551616",
        ] {
            check(&format!("{n}{unit}"));
            check(&format!("3s {n}{unit}"));
            check(&format!("{n}{unit}4ms"));
        }
        // Every position, including insertion at the end; mutate at Unicode boundaries.
        for (i, c) in unit.char_indices() {
            check(&format!("3{}", &unit[..i]));
            for b in (b'a'..=b'z').chain(b'A'..=b'Z') {
                let mut word = unit.to_owned();
                word.replace_range(i..i + c.len_utf8(), &(b as char).to_string());
                check(&format!("3{word}"));
            }
        }
        check(&format!("3{unit}x"));
    }
    out.flush().unwrap();
    assert_eq!(unsafe { munmap(page, PAGE * 2) }, 0);
}
