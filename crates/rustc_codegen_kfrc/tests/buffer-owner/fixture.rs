use std::alloc::{Layout, alloc, alloc_zeroed};
use std::vec::Vec as Buf;

trait Factory<T> {
    fn build(&self) -> Option<Buf<u8>>;
}

struct Foo;

impl Factory<Buf<String>> for Foo {
    fn build(&self) -> Option<Buf<u8>> {
        None
    }
}

pub unsafe fn sample(
    strings: &mut Buf<String>,
    nested: &mut Buf<Buf<u8>>,
    bytes: &mut Buf<u8>,
    words: &mut Buf<u32>,
    item: String,
    layout: Layout,
) -> (Box<String>, *mut u8, *mut u8) {
    let _ = strings.pop();
    let _ = nested.pop();
    let _ = bytes.pop();
    let _ = words.pop();
    let _ = <Foo as Factory<Buf<String>>>::build(&Foo);
    unsafe { (Box::new(item), alloc(layout), alloc_zeroed(layout)) }
}
