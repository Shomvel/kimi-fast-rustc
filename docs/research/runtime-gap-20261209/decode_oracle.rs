use base64::{engine::general_purpose::STANDARD, Engine};
fn main() {
    for n in [
        0usize, 1, 2, 3, 5, 6, 7, 8, 15, 16, 23, 24, 25, 31, 32, 33, 47, 48, 49, 63, 64, 65, 191,
    ] {
        let raw: Vec<u8> = (0..n).map(|i| (i * 73 + 19) as u8).collect();
        let canonical = STANDARD.encode(&raw).into_bytes();
        for pos in 0..=canonical.len() {
            let mut input = canonical.clone();
            if pos < input.len() {
                input[pos] = b'!';
            }
            for capacity in [n.saturating_sub(1usize), n, n + 3] {
                let mut out = vec![0xaa; capacity + 2];
                let r = STANDARD.decode_slice(&input, &mut out[1..capacity + 1]);
                if pos == canonical.len() && capacity >= n {
                    assert_eq!(r, Ok(n));
                    assert_eq!(&out[1..n + 1], &raw);
                }
                if pos < canonical.len() && capacity >= n {
                    assert!(r.is_err());
                }
                if pos < canonical.len() && capacity >= n && !canonical[..pos].contains(&b'=') {
                    assert_eq!(
                        r,
                        Err(base64::DecodeSliceError::DecodeError(
                            base64::DecodeError::InvalidByte(pos, b'!')
                        ))
                    );
                }
                assert_eq!(out[0], 0xaa);
                assert_eq!(out[capacity + 1], 0xaa);
                println!("{n} {pos} {capacity} {r:?} {out:x?}");
            }
        }
    }
}
