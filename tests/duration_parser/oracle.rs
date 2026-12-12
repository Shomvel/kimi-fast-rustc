//! Run the same stock-rustc caller against the two humantime 2.4.0 builds.
//! Include timestamp errors and fractional/overflow paths absent from the timing loop.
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
    let mut check = |input: &str, timestamp: bool| {
        assert!(input.len() <= PAGE);
        let s = unsafe {
            let start = page.add(PAGE - input.len());
            std::ptr::copy_nonoverlapping(input.as_ptr(), start, input.len());
            std::str::from_utf8_unchecked(std::slice::from_raw_parts(start, input.len()))
        };
        if timestamp {
            let strict = humantime::parse_rfc3339(s);
            let weak = humantime::parse_rfc3339_weak(s);
            writeln!(out, "{s:?} {strict:?} {weak:?}").unwrap();
        } else {
            writeln!(out, "{s:?} {:?}", humantime::parse_duration(s)).unwrap();
        }
    };
    for stamp in [
        "2000-02-29T23:59:59.123456789Z",
        "1970-01-01 00:00:00",
        "9999-12-31T23:59:59Z",
    ] {
        for i in 0..stamp.len() {
            check(&stamp[..i], true);
            for c in (0u8..=127).map(char::from).chain(['é', '１', '🕛']) {
                let mut s = stamp.to_owned();
                s.replace_range(i..=i, &c.to_string());
                check(&s, true);
            }
        }
        check(stamp, true);
    }
    for start in [0, 2, 5, 8, 11, 14, 17] {
        for n in 0..100 {
            let mut s = "2000-02-29T23:59:59Z".to_owned();
            s.replace_range(start..start + 2, &format!("{n:02}"));
            check(&s, true);
        }
    }
    for date in ["1969-12-31", "1900-02-29", "2100-02-29", "2400-02-29"] {
        for time in ["23:59:60Z", "12:00:00.0000000001Z", "00:00:00+00:00"] {
            check(&format!("{date}T{time}"), true);
        }
    }
    let mut check = |s: &str| check(s, false);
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
    // Reuse the same success slot many times, then hit None, Some or
    // a residual (including multi-byte whitespace and invalid units).
    for count in [0, 1, 2, 7, 31, 127, 511] {
        let prefix = "1s ".repeat(count);
        for sep in ["", " ", "\t\n", "\u{2003}", "\u{3000}"] {
            for tail in ["", "4ms", "!", "x", "µ", "💧", "6wrong", "2.3s 8ns", "4s 5ms !"] {
                check(&format!("{prefix}{sep}{tail}"));
            }
        }
    }
    out.flush().unwrap();
    assert_eq!(unsafe { munmap(page, PAGE * 2) }, 0);
}
