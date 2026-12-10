//! Compile twice, linking either backend's semver and serde_json libraries. Compare stdout.
use std::fmt::Write;

fn semver_cases() {
    use semver::{Version, VersionReq};
    let requirements = [
        "*",
        "^0.1.2",
        "~1.0.0",
        ">=1.0.0, <2",
        "1.0.*",
        "=1.0.0-alpha",
        ">18446744073709551615",
        "",
        "1..0",
        ">=01.2.3",
        "1.0.x-extra",
    ];
    for major in [
        "0",
        "00",
        "1",
        "9",
        "10",
        "18446744073709551615",
        "18446744073709551616",
        "١",
    ] {
        for minor in ["0", "01", "9", "255", "18446744073709551616"] {
            for suffix in [
                "", "-a.1", "-x-9.0", "-01", "-a..z", "+build.7", "-α", "+", "\0",
            ] {
                let input = format!("{major}.{minor}.0{suffix}");
                let version = Version::parse(&input);
                print!("{input:?} {version:?}");
                for req in requirements {
                    match VersionReq::parse(req) {
                        Ok(req) => {
                            print!(" {req}:{}", version.as_ref().is_ok_and(|v| req.matches(v)))
                        }
                        Err(e) => print!(" {e}"),
                    }
                }
                println!();
            }
        }
    }
}

fn json_cases() {
    use serde_json::{from_slice, to_string, Value};
    fn check(input: &[u8]) {
        match from_slice::<Value>(input) {
            Ok(value) => println!("{input:?} => {}", to_string(&value).unwrap()),
            Err(e) => println!(
                "{input:?} => {:?}:{}:{}",
                e.classify(),
                e.line(),
                e.column()
            ),
        }
    }
    for n in [0, 1, 7, 8, 15, 16, 17, 31, 32, 63, 64, 127] {
        for suffix in ["", "\\n", "\\u0000", "\\\\x", "\\uD800", "é水", "\0"] {
            let json = format!(
                " \n{{\"key\":[null,true,{},\"{}{suffix}\"]}}\t",
                u64::MAX,
                "x".repeat(n)
            );
            check(json.as_bytes());
            for cut in [0, 1, n, json.len() - 1] {
                check(&json.as_bytes()[..cut]);
            }
        }
    }
    let mut digits = String::new();
    for n in 0..40 {
        write!(&mut digits, "{}", n % 10).unwrap();
        for s in [
            format!("-1{digits}"),
            format!("1.{digits}e+20"),
            format!("0{digits}"),
            format!("+{digits}"),
        ] {
            check(s.as_bytes());
        }
    }
    for b in 0..=255 {
        check(&[b'"', b, b'"']);
    }
}

fn main() {
    semver_cases();
    json_cases();
}
