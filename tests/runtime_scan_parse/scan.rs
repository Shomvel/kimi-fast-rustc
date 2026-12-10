use memchr::arch::x86_64::{avx2, sse2};
use std::hint::black_box;
fn main() {
    if std::env::args().any(|v| v == "no-avx") {
        assert!(!std::is_x86_feature_detected!("avx2"));
    }
    let (mut hashed, mut vectors, mut avx_calls, mut sse_calls) = (0u64, 0usize, 0usize, 0usize);
    for needle in [
        &b"ab"[..],
        b"needle",
        b"\x00A\x80z\xff",
        b"aaaaaaaaaab",
        b"qwertyQWERTY_qwerty",
    ] {
        let sf = sse2::packedpair::Finder::new(needle).unwrap();
        let af = avx2::packedpair::Finder::new(needle);
        let auto = memchr::memmem::Finder::new(needle);
        let one = sse2::memchr::One::new(needle[0]).unwrap();
        let two = sse2::memchr::Two::new(needle[0], needle[1]).unwrap();
        let three = sse2::memchr::Three::new(needle[0], needle[1], 0xfb).unwrap();
        for len in [
            0, 1, 2, 3, 5, 7, 15, 16, 17, 31, 32, 33, 47, 63, 64, 65, 95, 127, 128, 129, 255, 1023,
        ] {
            for off in 0..64 {
                for pattern in 0..8 {
                    let mut storage = vec![0xfbu8; off + len];
                    let mut state = (len + off + pattern + 7) as u32;
                    let data = &mut storage[off..];
                    for (j, x) in data.iter_mut().enumerate() {
                        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                        *x = match pattern {
                            0 | 1 | 2 | 3 => 0xf1,
                            4 | 5 => {
                                if j % needle.len() == needle.len() / 2 {
                                    0xf1
                                } else {
                                    needle[j % needle.len()]
                                }
                            }
                            6 => [0, needle[0], needle[1], 0xfb][(state >> 30) as usize],
                            _ => (state >> 24) as u8,
                        };
                    }
                    if len >= needle.len() && [1, 2, 3, 5, 7].contains(&pattern) {
                        let last = len - needle.len();
                        let pos = match pattern {
                            1 => 0,
                            2 | 5 => last,
                            _ => (state as usize) % (last + 1),
                        };
                        data[pos..pos + needle.len()].copy_from_slice(needle);
                    }
                    let h = black_box(&*data);
                    let expected = h.windows(needle.len()).position(|w| w == needle);
                    let back = h.windows(needle.len()).rposition(|w| w == needle);
                    let id = (needle, len, off, pattern);
                    assert_eq!(auto.find(h), expected, "auto {id:?}");
                    assert_eq!(memchr::memmem::rfind(h, needle), back, "back {id:?}");
                    if len >= sf.min_haystack_len() {
                        assert_eq!(sf.find(h, needle), expected, "sse2 {id:?}");
                        sse_calls += 1;
                    }
                    if let Some(af) = &af {
                        if len >= af.min_haystack_len() {
                            assert_eq!(af.find(h, needle), expected, "avx2 {id:?}");
                            avx_calls += 1;
                        }
                    }
                    for (cnt, actual) in [(1, one.find(h)), (2, two.find(h)), (3, three.find(h))] {
                        let ks = [needle[0], needle[1], 0xfb];
                        let want = h.iter().position(|b| ks[..cnt].contains(b));
                        assert_eq!(actual, want, "sse2 byte search {id:?}");
                    }
                    hashed = hashed.rotate_left(7)
                        ^ expected.map_or(u64::MAX, |x| x as u64)
                        ^ ((back.unwrap_or(99999) as u64) << 32);
                    vectors += 1;
                }
            }
        }
    }
    println!("cases={vectors} sse2={sse_calls} avx2={avx_calls} digest={hashed:016x}");
}
