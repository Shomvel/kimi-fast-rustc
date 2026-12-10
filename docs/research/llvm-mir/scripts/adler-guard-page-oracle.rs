const MOD: u64 = 65521;
unsafe extern "C" {
    fn mmap(p: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn mprotect(p: *mut u8, len: usize, prot: i32) -> i32;
}
fn main() {
    let size = 16384;
    // No access before or after storage. Vary input alignment through its length.
    let raw = unsafe { mmap(std::ptr::null_mut(), size + 8192, 0, 0x22, -1, 0) };
    assert_ne!(raw as isize, -1);
    let mem = unsafe { raw.add(4096) };
    assert_eq!(unsafe { mprotect(mem, size, 3) }, 0);
    let buf = unsafe { std::slice::from_raw_parts_mut(mem, size) };
    let mut ncase = 0;
    for pat in 0..4 {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = match pat {
                0 => 0,
                1 => 255,
                2 => i as u8,
                _ => ((i as u32 * 0x2459) ^ (i as u32 >> 5)) as u8,
            };
        }
        for len in (0..193)
            .chain(5536..5569)
            .chain(11100..11128)
            .chain([16384])
        {
            for data in [&buf[..len], &buf[size - len..]] {
                let (a, b) = data.iter().fold((1, 0), |(a, b), &v| {
                    let a = (a + u64::from(v)) % MOD;
                    (a, (b + a) % MOD)
                });
                let want = ((b << 16) | a) as u32;
                let got = adler2::adler32_slice(data);
                assert_eq!(got, want, "pat={pat} len={len}");
                ncase += 1;
            }
        }
    }
    println!("PASS {ncase} independent scalar comparisons");
}
