use semantic_facts as subject;
use std::ptr::{null, slice_from_raw_parts};
use std::sync::atomic::{AtomicUsize, Ordering};

static MARKERS: AtomicUsize = AtomicUsize::new(0);

#[no_mangle]
pub extern "C" fn __rust_no_alloc_shim_is_unstable_v2() {
    MARKERS.fetch_add(1, Ordering::Relaxed);
}

#[no_mangle]
#[inline(never)]
pub unsafe extern "C" fn my_observer(p: *mut u64) -> u64 {
    *p = 99;
    99
}

#[no_mangle]
#[inline(never)]
pub unsafe extern "C" fn my_exchange_malloc_observer(p: *mut u64) -> u64 {
    *p = 99;
    99
}

fn check_formatting() {
    use std::fmt::{self, Write};

    struct Limited(String, usize);
    impl Write for Limited {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            if self.0.len() + s.len() > self.1 {
                return Err(fmt::Error);
            }
            self.0.push_str(s);
            Ok(())
        }
    }

    let cases = ["invalid flag", "bad style", "", "λ", "内层"];
    for n in 0..=cases.len() {
        let values = &cases[..n];
        let chain = subject::CauseChain(values);
        assert_eq!(format!("{chain}"), values.first().copied().unwrap_or(""));
        let expected = values.join(": ");
        assert_eq!(format!("{chain:#}"), expected);
        for limit in 0..=expected.len() {
            let mut output = Limited(String::new(), limit);
            let result = write!(output, "{chain:#}");
            assert_eq!(result.is_ok(), limit == expected.len());
            assert!(output.0.len() <= limit && expected.starts_with(&output.0));
        }
        println!("chain {n}: {expected}");
    }
}

fn check_inclusive_ranges() {
    let bytes: [u8; 256] = std::array::from_fn(|i| i as u8);
    assert_eq!(subject::full_range(), bytes);
    for lo in 0..=255usize {
        for hi in 0..=255usize {
            let expected = &bytes[lo..(hi + 1).max(lo)];
            assert_eq!(
                subject::collect_range(lo as u8, hi as u8),
                expected,
                "{lo}..={hi}"
            );
        }
    }
    println!("all inclusive byte ranges");
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("spin") {
        eprintln!("entering spin");
        println!("unexpected return: {}", subject::counted(true, 3));
        return;
    }
    check_formatting();
    check_inclusive_ranges();
    let mask = isize::MAX as usize;
    for len in [0, 7, mask, mask + 1, usize::MAX] {
        // Metadata inspection neither dereferences p nor constructs a reference.
        let p = slice_from_raw_parts(null::<u64>(), len);
        let result = (subject::raw_len_mask(p), subject::raw_metadata_mask(p));
        assert_eq!(result, (len & mask, len & mask), "len={len:#x}");
        println!("raw len {len:#x}: {result:?}");
    }
    let (mut a, mut b) = (10, 10);
    unsafe { subject::call_user_marker() };
    assert_eq!(MARKERS.load(Ordering::Relaxed), 1);
    let ordinary = unsafe { subject::ordinary_call(&mut a) };
    let substring = unsafe { subject::substring_call(&mut b) };
    assert_eq!((ordinary, a, substring, b), (105, 99, 105, 99));
    println!("observer: {ordinary} {a} {substring} {b}");
    let reloaded = unsafe { subject::static_call(42) };
    assert_eq!(reloaded, 99);
    println!("static after observer: {reloaded}");
    for x in [0.0_f64, 1.0, 2.5] {
        let actual = subject::mixed(x, 1);
        assert_eq!(actual, 7 ^ (x.to_bits() + 1), "x={x}");
        println!("mixed {x}: {actual:#x}");
    }
    let result = subject::counted(false, 3);
    assert_eq!(result, 7);
    println!("returned: {result}");
}
