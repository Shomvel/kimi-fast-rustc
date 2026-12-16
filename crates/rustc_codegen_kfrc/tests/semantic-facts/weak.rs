#![feature(linkage)]

extern "C" {
    #[linkage = "extern_weak"]
    static kfrc_optional_value: *const u64;
}

#[no_mangle]
#[inline(never)]
pub fn optional_is_null() -> bool {
    // The symbol may be missing. Only inspect its address, never its contents.
    unsafe { kfrc_optional_value.is_null() }
}
