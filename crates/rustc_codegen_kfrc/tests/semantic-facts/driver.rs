use semantic_facts as subject;
use std::ptr::{null, slice_from_raw_parts};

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

fn main() {
    if std::env::args().nth(1).as_deref() == Some("spin") {
        eprintln!("entering spin");
        println!("unexpected return: {}", subject::counted(true, 3));
        return;
    }
    let mask = isize::MAX as usize;
    for len in [0, 7, mask, mask + 1, usize::MAX] {
        // Metadata inspection neither dereferences p nor constructs a reference.
        let p = slice_from_raw_parts(null::<u64>(), len);
        let result = (subject::raw_len_mask(p), subject::raw_metadata_mask(p));
        assert_eq!(result, (len & mask, len & mask), "len={len:#x}");
        println!("raw len {len:#x}: {result:?}");
    }
    let (mut a, mut b) = (10, 10);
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
