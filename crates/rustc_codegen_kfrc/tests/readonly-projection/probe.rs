// Three immutable records in .data.rel.ro point to writable storage. Index and
// field offsets are both dynamic. Writes through alias must invalidate loads
// through table[idx].cell; they cannot invalidate table[idx].words.
#![no_std]
use core::cell::UnsafeCell;
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! { loop {} }

#[repr(transparent)]
struct Global(UnsafeCell<u32>);
// The harness is single-threaded and holds no other references to the contents.
unsafe impl Sync for Global {}
static A: Global = Global(UnsafeCell::new(3));
static B: Global = Global(UnsafeCell::new(7));

#[repr(C)]
struct Entry {
    salt: u32,
    words: [u32; 4],
    cell: &'static Global,
}

static TABLE: [Entry; 3] = [
    Entry { salt: 19, words: [3, 11, 17, 41], cell: &A },
    Entry { salt: 23, words: [2, 7, 37, 31], cell: &B },
    Entry { salt: 43, words: [5, 13, 29, 47], cell: &A },
];

#[no_mangle]
#[inline(never)]
pub unsafe extern "C" fn exercise(ix: usize, jx: usize, wx: usize, n: u32) -> u64 {
    let source = &TABLE[ix];
    let alias = &TABLE[jx];
    let p = source.cell.0.get();
    let q = alias.cell.0.get();
    let old = *p;
    let v = old.wrapping_mul(3).wrapping_add(n).wrapping_add(source.words[wx]);
    *q = v;
    // If ix and jx name different records pointing to A, the load below still
    // has to see v. If they point to different storage, it must retain old.
    let new = *source.cell.0.get();
    ((new as u64) << 32) | (old.wrapping_add(source.salt) as u64)
}
