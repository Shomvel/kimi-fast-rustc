use crc32fast::Hasher;
fn reference(init: u32, data: &[u8]) -> u32 {
    let mut crc = !init;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb88320 & (0u32.wrapping_sub(crc & 1)));
        }
    }
    !crc
}
fn main() {
    assert_eq!(reference(0, b"123456789"), 0xcbf43926);
    let data: Vec<u8> = (0..65792)
        .map(|i: usize| ((i * 131 + 7) ^ (i >> 5) ^ (i.wrapping_mul(601) >> 7)) as u8)
        .collect();
    let mut corpus: Vec<(usize, usize)> = (0..=2049).map(|n| (n, 17 * n % 64)).collect();
    for off in 0..64 {
        for &k in &[
            1, 8, 16, 32, 64, 128, 256, 512, 1024, 2048, 4096, 16384, 65536,
        ] {
            for d in [k - 1, k, k + 1] {
                corpus.push((d, off));
            }
        }
    }
    corpus.sort_unstable();
    corpus.dedup();
    let mut cases = 0u64;
    let mut hash = 0u64;
    for &(n, off) in &corpus {
        let x = &data[off..off + n];
        let expected = reference(0, x);
        assert_eq!(crc32fast::hash(x), expected, "one-shot n={n}, offset={off}");
        for init in [0, u32::MAX, 0x13579bdf] {
            let want = if init == 0 {
                expected
            } else {
                reference(init, x)
            };
            for (mode, mut h) in [
                ("auto", Some(Hasher::new_with_initial(init))),
                ("scalar", Some(Hasher::internal_new_baseline(init, 0))),
                ("special", Hasher::internal_new_specialized(init, 0)),
            ] {
                let Some(mut h) = h.take() else {
                    panic!("missing SIMD feature for {mode}");
                };
                h.update(x);
                assert_eq!(h.total_len(), n as u64);
                assert_eq!(h.finalize(), want, "{mode} n={n} off={off} init={init}");
                cases += 1;
            }
            let split = (off.wrapping_mul(31) + n / 2) % (n + 1);
            let mut first = Hasher::new_with_initial(init);
            first.update(&x[..split]);
            let mut tail = Hasher::new();
            tail.update(&x[split..]);
            let mut combined = first.clone();
            combined.combine(&tail);
            assert_eq!(combined.total_len(), n as u64);
            assert_eq!(combined.finalize(), want);
            first.update(&[]);
            first.update(&x[split..]);
            assert_eq!(first.finalize(), want);
            let prefix_crc = reference(init, &x[..split]);
            let mut restarted = Hasher::new_with_initial_len(prefix_crc, split as u64);
            restarted.update(&x[split..]);
            assert_eq!(restarted.total_len(), n as u64);
            assert_eq!(restarted.finalize(), want);
            cases += 3;
            hash = hash.wrapping_mul(31) ^ u64::from(want);
        }
    }
    println!(
        "IEEE input_pairs={} crc_checks={} digest={hash:016x}",
        corpus.len(),
        cases + corpus.len() as u64
    );
}
