use std::io::{self, Write};
use std::time::UNIX_EPOCH;
fn main() -> io::Result<()> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    let mut run = |s: &str| -> io::Result<()> {
        for f in [humantime::parse_rfc3339, humantime::parse_rfc3339_weak] {
            match f(s) {
                Ok(t) => {
                    let d = t.duration_since(UNIX_EPOCH).unwrap();
                    writeln!(out, "{} {}", d.as_secs(), d.subsec_nanos())?;
                }
                Err(e) => writeln!(out, "{:?}", e)?,
            }
        }
        Ok(())
    };
    for base in [
        "2000-02-29T01:02:03Z",
        "1970-01-01 00:00:00.000000001",
        "9999-12-31T23:59:60.123456789Z",
    ] {
        let b = base.as_bytes();
        for i in 0..=b.len() {
            run(&base[..i])?;
        }
        for i in 0..b.len() {
            for x in ['é', '中', '０', '\0'] {
                let mut z = base.to_string();
                z.replace_range(i..i + 1, &x.to_string());
                run(&z)?;
            }
            for x in 0u8..128 {
                let mut z = b.to_vec();
                z[i] = x;
                run(std::str::from_utf8(&z).unwrap())?;
            }
        }
        for i in [0, 2, 5, 8, 11, 14, 17] {
            for x in 0u8..128 {
                for y in 0u8..128 {
                    let mut z = b.to_vec();
                    z[i] = x;
                    z[i + 1] = y;
                    run(std::str::from_utf8(&z).unwrap())?;
                }
            }
        }
    }
    Ok(())
}
