#[cfg(define_optional)]
#[no_mangle]
pub static kfrc_optional_value: u64 = 99;

fn main() {
    let absent = weak::optional_is_null();
    assert_eq!(absent, !cfg!(define_optional));
    println!("optional_is_null: {absent}");
}
