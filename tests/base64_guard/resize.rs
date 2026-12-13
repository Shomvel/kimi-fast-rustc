//! Compile with each backend. Check growth with and without reallocation,
//! a nonempty prefix, shrinking, and dynamic nonzero fill bytes.
use std::hint::black_box;
use std::io::{self, Write};

#[inline(never)]
fn resize(v: &mut Vec<u8>, n: usize, byte: u8) {
    v.resize(n, byte);
}

fn main() {
    let mut out = io::BufWriter::new(io::stdout().lock());
    for old in [0, 1, 2, 7, 33, 127] {
        for n in (0..=128).chain([255, 256, 257, 4095, 4096, 4097]) {
            for cap in [old, old.max(n) + 16] {
                for byte in [0, 1, 0x80, 0xff] {
                    let mut v = Vec::with_capacity(cap);
                    v.extend((0..old).map(|i| (i * 47 + 5) as u8));
                    resize(&mut v, black_box(n), black_box(byte));
                    assert_eq!(v.len(), n);
                    for (i, &b) in v.iter().enumerate() {
                        assert_eq!(b, if i < old { (i * 47 + 5) as u8 } else { byte });
                    }
                    out.write_all(&n.to_le_bytes()).unwrap();
                    out.write_all(&v).unwrap();
                }
            }
        }
    }
}
