#![feature(core_intrinsics)]
#![allow(internal_features)]

// RangeInclusive updates its cursor through an inlined mutable reference.
// The next iteration must read that field again, including at u8::MAX.
#[no_mangle]
#[inline(never)]
pub fn collect_range(lo: u8, hi: u8) -> Vec<u8> {
    (std::hint::black_box(lo)..=std::hint::black_box(hi)).collect()
}

#[no_mangle]
#[inline(never)]
pub fn full_range() -> Vec<u8> {
    (0u8..=255).collect()
}

#[no_mangle]
#[inline(never)]
pub fn raw_len_mask(p: *const [u64]) -> usize {
    p.len() & isize::MAX as usize
}

// Exercise PtrMetadata even when the standard-library len call is not inlined.
#[no_mangle]
#[inline(never)]
pub fn raw_metadata_mask(p: *const [u64]) -> usize {
    let len: usize = core::intrinsics::ptr_metadata(p);
    len & isize::MAX as usize
}

extern "C" {
    fn my_observer(p: *mut u64) -> u64;
    fn my_exchange_malloc_observer(p: *mut u64) -> u64;
    fn __rust_no_alloc_shim_is_unstable_v2();
}

// In an rlib the empty internal marker must still demand the allocator shim.
#[no_mangle]
pub unsafe fn allocate_word() -> *mut u8 {
    std::alloc::alloc(std::alloc::Layout::new::<u64>())
}

// This ordinary extern shares a spelling with a compiler-internal marker.
// Its definition in the driver has observable effects.
#[inline(never)]
pub unsafe fn call_user_marker() {
    __rust_no_alloc_shim_is_unstable_v2();
}

// The two observers have identical implementations in the separately built driver.
#[no_mangle]
#[inline(never)]
pub unsafe fn ordinary_call(p: *mut u64) -> u64 {
    let before = *p;
    my_observer(p);
    before ^ *p
}

#[no_mangle]
#[inline(never)]
pub unsafe fn substring_call(p: *mut u64) -> u64 {
    let before = *p;
    my_exchange_malloc_observer(p);
    before ^ *p
}

static mut WRITABLE: u64 = 0;

#[no_mangle]
#[inline(never)]
pub unsafe fn static_call(value: u64) -> u64 {
    // A constant address does not imply that its contents survive a call.
    WRITABLE = value;
    my_observer(core::ptr::addr_of_mut!(WRITABLE));
    WRITABLE
}

#[inline(never)]
fn identity(x: u64) -> u64 {
    x
}

#[inline(never)]
#[allow(unnecessary_transmutes)]
fn relay(x: f64, salt: u64) -> u64 {
    // Keep a MIR Transmute on one incoming edge of identity, a constant on the other.
    let bits = unsafe { std::mem::transmute::<f64, u64>(x) };
    identity(bits) + salt
}

#[no_mangle]
#[inline(never)]
pub fn mixed(x: f64, salt: u64) -> u64 {
    identity(7) ^ relay(x, salt)
}

#[inline(never)]
fn sometimes(spin: bool) -> u64 {
    if spin {
        loop {}
    }
    7
}

#[no_mangle]
#[inline(never)]
pub fn counted(spin: bool, mut n: u64) -> u64 {
    let r = sometimes(spin);
    // Keep the caller on the full optimization path after pre_opt_fast.
    let mut acc = 0;
    while n > 0 {
        acc ^= n;
        n -= 1;
    }
    r ^ acc
}

// The optional alternate path builds a format-argument pair outside the loop.
// Keep the consumer in a separately compiled driver, including early fmt errors.
pub struct CauseChain<'a>(pub &'a [&'a str]);

impl std::fmt::Display for CauseChain<'_> {
    #[inline(never)]
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some((first, rest)) = self.0.split_first() {
            write!(f, "{}", first)?;
            if f.alternate() {
                for cause in rest {
                    write!(f, ": {}", cause)?;
                }
            }
        }
        Ok(())
    }
}
