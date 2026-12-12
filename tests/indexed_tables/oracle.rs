use std::io::{self, Write};

fn main() {
    let mut buf = itoa::Buffer::new();
    let mut check = |n: u64| {
        assert_eq!(buf.format(n), n.to_string());
        assert_eq!(buf.format(n as i64), (n as i64).to_string());
        let wide = (u128::from(n) << 64) | u128::from(!n);
        assert_eq!(buf.format(wide), wide.to_string());
        assert_eq!(buf.format(wide as i128), (wide as i128).to_string());
    };
    for n in 0..=99_999 {
        check(n);
    }
    for p in (0..=19).map(|i| 10u64.pow(i)).chain([1 << 63, u64::MAX]) {
        for n in [p - 1, p, p.wrapping_add(1)] {
            check(n);
        }
    }
    let mut n = 0x743e_a92d_5bf1_0c67u64;
    for _ in 0..100_000 {
        n ^= n << 13;
        n ^= n >> 7;
        n ^= n << 17;
        check(n);
    }

    // Hit every table index at every position, including both sides of
    // word boundaries. Compare the consumed length, fields and exact errors.
    let mut out = io::BufWriter::new(io::stdout().lock());
    for len in [1, 7, 8, 9, 15, 16, 17, 31, 32, 33] {
        let mut input = vec![b'x'; len];
        input.extend_from_slice(b": value\r\n\r\n");
        for pos in 0..len {
            for byte in 0..=255 {
                input[pos] = byte;
                let mut headers = [httparse::EMPTY_HEADER; 2];
                writeln!(out, "{:?}", httparse::parse_headers(&input, &mut headers)).unwrap();
            }
            input[pos] = b'x';
        }
    }
    out.flush().unwrap();
}
