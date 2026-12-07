#!/usr/bin/env python3
"""Hardware PMU runtime & bit-exact correctness benchmark for kfrc-cfg vs LLVM -O3.

Compiles real Top-500 Rust crates (and their full dependency stacks) from our captured
corpus with BOTH `LLVM -O3` and `KFRC_BACKEND=cfg`, links standalone x86-64 Linux
benchmark drivers against each arm's compiled `.rlib`s, verifies 100% bit-exact output
checksum parity, and measures hardware `instructions:u`, `cycles:u`, and `wall_ms` via
`pmu_run` (median of N runs).
"""
import argparse
import json
import math
import os
import statistics
import subprocess
import sys
import tempfile
from pathlib import Path

BASE = Path(os.environ.get("KFRC_TOP500_BASE", "/dev/shm/kfrc-top500"))
CORPUS_DIR = BASE / "corpus"
DEFAULT_BACKEND = BASE / "backend-target/release/librustc_codegen_kfrc.so"
PMU_RUN = Path("/root/kfrc-goal-20261206/pmu_run")
OUT_DIR = BASE / "runtime_bench"

DRIVERS = {
    "itoa": (
        ["itoa"],
        r'''
fn main() {
    let mut buf = itoa::Buffer::new();
    let mut acc: u64 = 0;
    let mut s: u128 = 0x1234_5678_9abc_def0_fedc_ba98_7654_3210;
    for i in 0..80_000u64 {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let st1 = buf.format(s as u64);
        acc = acc.wrapping_mul(31).wrapping_add(st1.len() as u64 + st1.as_bytes()[0] as u64);
        let st2 = buf.format((s >> 64) as i64);
        acc = acc.wrapping_mul(31).wrapping_add(st2.len() as u64 + st2.as_bytes()[0] as u64);
        if i & 3 == 0 {
            let st3 = buf.format(s);
            acc = acc.wrapping_mul(31).wrapping_add(st3.len() as u64 + st3.as_bytes()[st3.len() - 1] as u64);
            let st4 = buf.format(s as i128);
            acc = acc.wrapping_mul(31).wrapping_add(st4.len() as u64 + st4.as_bytes()[0] as u64);
        }
    }
    println!("ITOA_CK={:#018x}", acc);
}
''',
    ),
    "ryu": (
        ["ryu"],
        r'''
fn main() {
    let mut buf = ryu::Buffer::new();
    let mut acc: u64 = 0;
    let mut state: u64 = 0xdead_beef_cafe_babe;
    for i in 0..60_000u64 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let exp = ((state & 0x3ff) as i64) - 512;
        let mant = ((state >> 12) as f64) / ((1u64 << 52) as f64);
        let v = (mant + 1.0) * (2.0f64).powi((exp % 300) as i32) * if (i & 1) == 0 { 1.0 } else { -1.0 };
        if v.is_finite() {
            let s = buf.format_finite(v);
            let b = s.as_bytes();
            acc = acc.wrapping_mul(131).wrapping_add((b.len() as u64) ^ (b[0] as u64) ^ ((b[b.len() - 1] as u64) << 8));
        }
    }
    println!("RYU_CK={:#018x}", acc);
}
''',
    ),
    "shlex": (
        ["shlex"],
        r'''
fn main() {
    let inputs = [
        "gcc -O3 -DFOO='hello world' \"path/with spaces/file.c\" --flag=\"a\\\"b\\\\c\" simple_arg",
        "echo 'single quoted' \"double quoted $VAR\" plain\\ escaped\\ words # comment ignored",
        "cargo test --release -- --nocapture 'filter with spaces' \"another\\narg\"",
        "env FOO=bar BAZ=\"qux quux\" /usr/bin/python3 -c 'print(1 + 2)'",
    ];
    let mut acc: u64 = 0;
    for _ in 0..8_000 {
        for &inp in &inputs {
            if let Some(parts) = shlex::split(inp) {
                acc = acc.wrapping_add(parts.len() as u64);
                for p in &parts {
                    let q = shlex::try_quote(p).unwrap();
                    acc = acc.wrapping_mul(31).wrapping_add(q.len() as u64 ^ q.as_bytes().first().copied().unwrap_or(0) as u64);
                }
            }
        }
    }
    println!("SHLEX_CK={:#018x}", acc);
}
''',
    ),
    "semver": (
        ["semver"],
        r'''
fn main() {
    let versions = [
        "1.2.3", "0.1.0-alpha.1", "2.15.9+build.1234", "10.20.30-rc.2+meta.sha",
        "0.0.1", "1.0.0-beta.11+exp.sha.5114f85", "3.4.5", "1.2.4-pre.0",
    ];
    let reqs = [
        ">=1.0.0, <2.0.0", "^1.2", "~1.2.3", ">=0.1.0-alpha.0", "*", "^2.10, <3.0",
    ];
    let mut acc: u64 = 0;
    for _ in 0..8_000 {
        let parsed_reqs: Vec<semver::VersionReq> = reqs.iter().map(|r| semver::VersionReq::parse(r).unwrap()).collect();
        for &vs in &versions {
            let v = semver::Version::parse(vs).unwrap();
            acc = acc.wrapping_mul(31).wrapping_add(v.major * 100 + v.minor * 10 + v.patch);
            for r in &parsed_reqs {
                if r.matches(&v) {
                    acc = acc.wrapping_add(1);
                }
            }
        }
    }
    println!("SEMVER_CK={:#018x}", acc);
}
''',
    ),
    "base64": (
        ["base64"],
        r'''
use base64::Engine;
fn main() {
    let mut data = vec![0u8; 4096];
    let mut s: u64 = 0x9e3779b97f4a7c15;
    for b in &mut data {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
        *b = (s >> 56) as u8;
    }
    let eng = base64::engine::general_purpose::STANDARD;
    let mut enc = String::new();
    let mut dec = Vec::new();
    let mut acc: u64 = 0;
    for i in 0..3_000usize {
        let len = 512 + (i * 37) % 3500;
        enc.clear();
        eng.encode_string(&data[..len], &mut enc);
        dec.clear();
        eng.decode_vec(&enc, &mut dec).unwrap();
        assert_eq!(&dec[..], &data[..len]);
        acc = acc.wrapping_mul(31).wrapping_add(enc.len() as u64 ^ (enc.as_bytes()[i % enc.len()] as u64));
    }
    println!("BASE64_CK={:#018x}", acc);
}
''',
    ),
    "httparse": (
        ["httparse"],
        r'''
fn main() {
    let req_bytes = b"GET /api/v1/crates/kimi-fast-rustc/versions?page=1&per_page=100 HTTP/1.1\r\nHost: crates.io\r\nUser-Agent: cargo/1.94.1 (linux-gnu)\r\nAccept: application/json\r\nAccept-Encoding: gzip, deflate, br\r\nConnection: keep-alive\r\nX-Request-Id: 91c36649-2091-468b-ac26-b696ebf1465e\r\nCache-Control: no-cache\r\n\r\n";
    let mut acc: u64 = 0;
    for _ in 0..60_000 {
        let mut headers = [httparse::EMPTY_HEADER; 16];
        let mut req = httparse::Request::new(&mut headers);
        let status = req.parse(req_bytes).unwrap();
        if let httparse::Status::Complete(n) = status {
            acc = acc.wrapping_mul(31).wrapping_add(n as u64);
            acc = acc.wrapping_add(req.path.unwrap().len() as u64);
            for h in req.headers.iter() {
                acc = acc.wrapping_add((h.name.len() + h.value.len()) as u64);
            }
        }
    }
    println!("HTTPARSE_CK={:#018x}", acc);
}
''',
    ),
    "adler2": (
        ["adler2"],
        r'''
fn main() {
    let mut data = vec![0u8; 65536];
    for (i, b) in data.iter_mut().enumerate() {
        *b = ((i * 73 + 19) ^ (i >> 3)) as u8;
    }
    let mut acc: u64 = 0;
    for i in 0..2_000usize {
        let slice = &data[(i & 63)..(data.len() - (i & 31))];
        let h = adler2::adler32_slice(slice);
        acc = acc.wrapping_mul(31).wrapping_add(h as u64);
    }
    println!("ADLER2_CK={:#018x}", acc);
}
''',
    ),
    "crc32fast": (
        ["crc32fast"],
        r'''
fn main() {
    let mut data = vec![0u8; 65536];
    for (i, b) in data.iter_mut().enumerate() {
        *b = ((i * 131 + 7) ^ (i >> 5)) as u8;
    }
    let mut acc: u64 = 0;
    for i in 0..1_500usize {
        let mut h = crc32fast::Hasher::new();
        h.update(&data[(i & 63)..(data.len() - (i & 63))]);
        acc = acc.wrapping_mul(31).wrapping_add(h.finalize() as u64);
    }
    println!("CRC32_CK={:#018x}", acc);
}
''',
    ),
    "memchr": (
        ["memchr"],
        r'''
fn main() {
    let mut hay = vec![b'a'; 65536];
    for i in (0..hay.len()).step_by(97) { hay[i] = b'x'; }
    for i in (0..hay.len()).step_by(509) {
        if i + 6 < hay.len() { hay[i..i+6].copy_from_slice(b"needle"); }
    }
    let finder = memchr::memmem::Finder::new(b"needle");
    let mut acc: u64 = 0;
    for _ in 0..600 {
        for pos in memchr::memchr_iter(b'x', &hay) {
            acc = acc.wrapping_add(pos as u64);
        }
        for pos in finder.find_iter(&hay) {
            acc = acc.wrapping_mul(31).wrapping_add(pos as u64);
        }
    }
    println!("MEMCHR_CK={:#018x}", acc);
}
''',
    ),
    "fastrand": (
        ["fastrand"],
        r'''
fn main() {
    let mut rng = fastrand::Rng::with_seed(0x1234_5678_9abc_def0);
    let mut v: Vec<u64> = (0..1024).collect();
    let mut acc: u64 = 0;
    for _ in 0..500 {
        rng.shuffle(&mut v);
        for _ in 0..2000 {
            acc = acc.wrapping_add(rng.u64(0..1_000_000));
            acc = acc.wrapping_add((rng.u128(..) >> 64) as u64);
        }
        acc = acc.wrapping_mul(31).wrapping_add(v[0] ^ v[1023]);
    }
    println!("FASTRAND_CK={:#018x}", acc);
}
''',
    ),
    "percent-encoding": (
        ["percent-encoding"],
        r'''
fn main() {
    let inputs = [
        "hello world/path?a=1&b=hello+world%20foo#frag",
        "https://example.com/search?q=rust+compiler+fast&lang=zh-CN",
        "user:p@ss!word/some file (1) [final].tar.gz",
    ];
    let mut acc: u64 = 0;
    for _ in 0..20_000 {
        for &inp in &inputs {
            let enc: String = percent_encoding::utf8_percent_encode(inp, percent_encoding::NON_ALPHANUMERIC).to_string();
            let dec = percent_encoding::percent_decode_str(&enc).decode_utf8().unwrap();
            assert_eq!(dec, inp);
            acc = acc.wrapping_mul(31).wrapping_add(enc.len() as u64 ^ enc.as_bytes()[0] as u64);
        }
    }
    println!("PCTENC_CK={:#018x}", acc);
}
''',
    ),
    "unicode-segmentation": (
        ["unicode-segmentation"],
        r'''
use unicode_segmentation::UnicodeSegmentation;
fn main() {
    let text = "Hello, 世界! Rust's fast CFG-SSA compiler handles café, naïve, 👨‍👩‍👧‍👦, 🏳️‍🌈, and camelCase_words 123.45 smoothly.\n".repeat(40);
    let mut acc: u64 = 0;
    for _ in 0..300 {
        for g in text.graphemes(true) {
            acc = acc.wrapping_add(g.len() as u64);
        }
        for w in text.unicode_words() {
            acc = acc.wrapping_mul(31).wrapping_add(w.len() as u64);
        }
    }
    println!("UNISEG_CK={:#018x}", acc);
}
''',
    ),
    "hashbrown": (
        ["hashbrown"],
        r'''
use std::hash::{BuildHasher, Hasher};

#[derive(Default, Clone, Copy)]
struct FnvHasher(u64);

impl Hasher for FnvHasher {
    #[inline]
    fn finish(&self) -> u64 { self.0 }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0 ^ 0xcbf29ce484222325;
        for &b in bytes {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        self.0 = h;
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0 ^ i).wrapping_mul(0x9e3779b97f4a7c15);
    }
}

#[derive(Default, Clone, Copy)]
struct FnvBuild;
impl BuildHasher for FnvBuild {
    type Hasher = FnvHasher;
    fn build_hasher(&self) -> FnvHasher { FnvHasher(0x84222325cbf29ce4) }
}

fn main() {
    let mut map: hashbrown::HashMap<u64, u64, FnvBuild> = hashbrown::HashMap::with_hasher(FnvBuild);
    let mut acc: u64 = 0;
    for round in 0..40u64 {
        map.clear();
        for i in 0..4000u64 {
            let k = i.wrapping_mul(0x9e3779b97f4a7c15).wrapping_add(round);
            map.insert(k, i ^ round);
        }
        for i in 0..4000u64 {
            let k = i.wrapping_mul(0x9e3779b97f4a7c15).wrapping_add(round);
            if let Some(&v) = map.get(&k) {
                acc = acc.wrapping_mul(31).wrapping_add(v);
            }
        }
        for i in (0..4000u64).step_by(2) {
            let k = i.wrapping_mul(0x9e3779b97f4a7c15).wrapping_add(round);
            if let Some(v) = map.remove(&k) {
                acc = acc.wrapping_add(v);
            }
        }
    }
    println!("HASHBROWN_CK={:#018x}", acc);
}
''',
    ),
    "serde_json": (
        ["serde_json"],
        r'''
fn main() {
    let doc = r#"{"compiler":"kimi-fast-rustc","version":25,"metrics":[1.25,0.855,-42.5,3.141592653589793,1e-9],"crates":[{"name":"hashbrown","downloads":3416634626,"ok":true},{"name":"syn","downloads":1234567890,"ok":true},{"name":"serde_json","tags":["json","serde","fast\n\"quoted\""],"nested":{"a":1,"b":[true,false,null,0,999999999999]}}]}"#;
    let mut acc: u64 = 0;
    for _ in 0..3_000 {
        let v: serde_json::Value = serde_json::from_str(doc).unwrap();
        let s = serde_json::to_string(&v).unwrap();
        let b = s.as_bytes();
        acc = acc.wrapping_mul(31).wrapping_add(b.len() as u64 ^ b[10] as u64 ^ b[b.len() - 1] as u64);
    }
    println!("SERDEJSON_CK={:#018x}", acc);
}
''',
    ),
    "flate2": (
        ["flate2"],
        r'''
use std::io::{Read, Write};
fn main() {
    let mut payload = Vec::with_capacity(32768);
    for i in 0..1024usize {
        payload.extend_from_slice(b"kimi-fast-rustc semantic CFG-SSA backend benchmark payload ");
        payload.push((b'0' + (i % 10) as u8));
        payload.push((b'a' + ((i / 10) % 26) as u8));
        payload.push(b'\n');
    }
    let mut acc: u64 = 0;
    for _ in 0..40 {
        let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&payload).unwrap();
        let comp = enc.finish().unwrap();
        let mut dec = flate2::read::DeflateDecoder::new(&comp[..]);
        let mut out = Vec::with_capacity(payload.len());
        dec.read_to_end(&mut out).unwrap();
        assert_eq!(out, payload);
        acc = acc.wrapping_mul(31).wrapping_add(comp.len() as u64 ^ comp[comp.len() / 2] as u64);
    }
    println!("FLATE2_CK={:#018x}", acc);
}
''',
    ),
}


def parse_externs(args: list[str]) -> dict[str, Path]:
    ext = {}
    i = 0
    while i < len(args):
        a = args[i]
        if a == "--extern" and i + 1 < len(args):
            spec = args[i + 1]
            i += 2
        elif a.startswith("--extern="):
            spec = a.split("=", 1)[1]
            i += 1
        else:
            i += 1
            continue
        if "=" in spec:
            k, p = spec.split("=", 1)
            k = k.split(":", 1)[-1]
            ext[k] = Path(p)
    return ext


def rewrite_compile_args(orig_args: list[str], out_dir: Path, rlib_map: dict[str, Path], dep_dirs: list[Path]) -> list[str]:
    out = []
    i = 0
    while i < len(orig_args):
        a = orig_args[i]
        if a == "--out-dir" and i + 1 < len(orig_args):
            out += ["--out-dir", str(out_dir)]
            i += 2
            continue
        if a.startswith("--out-dir="):
            out.append(f"--out-dir={out_dir}")
            i += 1
            continue
        if a.startswith("--emit="):
            out.append("--emit=link")
            i += 1
            continue
        if a == "--emit" and i + 1 < len(orig_args):
            out += ["--emit", "link"]
            i += 2
            continue
        if a == "--extern" and i + 1 < len(orig_args):
            spec = orig_args[i + 1]
            if "=" in spec:
                k_raw, p = spec.split("=", 1)
                k = k_raw.split(":", 1)[-1]
                if k in rlib_map:
                    out += ["--extern", f"{k_raw}={rlib_map[k]}"]
                    i += 2
                    continue
            out += ["--extern", spec]
            i += 2
            continue
        if a.startswith("--extern="):
            spec = a.split("=", 1)[1]
            if "=" in spec:
                k_raw, p = spec.split("=", 1)
                k = k_raw.split(":", 1)[-1]
                if k in rlib_map:
                    out.append(f"--extern={k_raw}={rlib_map[k]}")
                    i += 1
                    continue
            out.append(a)
            i += 1
            continue
        if a.startswith("--json=") or a == "--error-format=json":
            i += 1
            continue
        if a == "--error-format" and i + 1 < len(orig_args):
            i += 2
            continue
        out.append(a)
        i += 1
    for dd in dep_dirs:
        out += ["-L", f"dependency={dd}"]
    return out


def compile_crate_recursive(pkg_name: str, arm: str, backend: Path, arm_dir: Path, compiled: dict[str, Path], by_crate_name: dict[str, dict]) -> Path:
    rec_path = CORPUS_DIR / f"{pkg_name}.json"
    if not rec_path.exists():
        # Try matching crate_name
        if pkg_name.replace("-", "_") in by_crate_name:
            rec = by_crate_name[pkg_name.replace("-", "_")]
        else:
            raise RuntimeError(f"Crate {pkg_name} not found in corpus")
    else:
        rec = json.loads(rec_path.read_text())

    cname = rec["crate_name"]
    if cname in compiled:
        return compiled[cname]

    # First compile any non-proc-macro rlib dependencies that are in our corpus
    ext = parse_externs(rec["args"])
    for dep_cname, dep_path in ext.items():
        if dep_path.suffix == ".rlib" and dep_cname in by_crate_name and dep_cname not in compiled:
            compile_crate_recursive(by_crate_name[dep_cname]["pkg_name"], arm, backend, arm_dir, compiled, by_crate_name)

    crate_out = arm_dir / f"c_{cname}"
    crate_out.mkdir(parents=True, exist_ok=True)
    dep_dirs = [p.parent for p in compiled.values()]
    args = rewrite_compile_args(rec["args"], crate_out, compiled, dep_dirs)

    env = os.environ.copy()
    env.update(rec["env"])
    env["RUSTC_BOOTSTRAP"] = "1"
    env.pop("RUSTC_WRAPPER", None)

    if arm == "cfg":
        args += [f"-Zcodegen-backend={backend}"]
        env["KFRC_BACKEND"] = "cfg"
        env["KFRC_CODEGEN_THREADS"] = "8"

    proc = subprocess.run(
        [rec["rustc"]] + args,
        cwd=rec["cwd"],
        env=env,
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=90,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"compile {pkg_name} ({arm}) failed:\n{proc.stderr[-1500:]}")
    rlibs = list(crate_out.glob("*.rlib"))
    if not rlibs:
        raise RuntimeError(f"compile {pkg_name} ({arm}) produced no .rlib")
    compiled[cname] = rlibs[0]
    return rlibs[0]


def measure_pmu(exe: Path, rounds: int):
    r0 = subprocess.run([str(PMU_RUN), str(exe)], capture_output=True, text=True, timeout=15)
    if r0.returncode != 0:
        raise RuntimeError(f"run {exe.name} failed rc={r0.returncode}\nSTDOUT:{r0.stdout}\nSTDERR:{r0.stderr}")
    ck = r0.stdout.strip().splitlines()[0]
    insns, cycs, walls = [], [], []
    for _ in range(rounds):
        r = subprocess.run([str(PMU_RUN), str(exe)], capture_output=True, text=True, timeout=15)
        if r.returncode != 0:
            raise RuntimeError(f"run {exe.name} failed rc={r.returncode}")
        assert r.stdout.strip().splitlines()[0] == ck
        pmu_line = [ln for ln in r.stderr.splitlines() if ln.startswith("PMU_JSON=")][-1]
        m = json.loads(pmu_line.split("=", 1)[1])
        insns.append(m["instructions"])
        cycs.append(m["cycles"])
        walls.append(m["wall_ns"] / 1e6)
    return {
        "ck": ck,
        "instructions": int(statistics.median(insns)),
        "cycles": int(statistics.median(cycs)),
        "wall_ms": round(statistics.median(walls), 3),
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--backend", default=str(DEFAULT_BACKEND))
    ap.add_argument("--rounds", type=int, default=5)
    ap.add_argument("--filter", default="")
    ap.add_argument("--out", default=str(BASE / "results/runtime_bench.json"))
    args = ap.parse_args()

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    backend = Path(args.backend)

    # Index all corpus crates by crate_name
    by_crate_name = {}
    for p in CORPUS_DIR.glob("*.json"):
        if p.name.startswith("."):
            continue
        rec = json.loads(p.read_text())
        by_crate_name[rec["crate_name"]] = rec

    rustc_bin = next(iter(by_crate_name.values()))["rustc"]
    selected = list(DRIVERS.keys())
    if args.filter:
        pats = [x.strip() for x in args.filter.split(",") if x.strip()]
        selected = [k for k in selected if any(p in k for p in pats)]

    results = {}
    insn_ratios, cyc_ratios, wall_ratios = [], [], []
    print(f"Runtime PMU Benchmark ({len(selected)} Top-500 crates, median of {args.rounds} runs):", flush=True)
    print(f"{'Crate':22s} | {'Status':8s} | {'CFG/LLVM insn':14s} | {'CFG/LLVM cyc':13s} | {'CFG / LLVM wall_ms':22s}", flush=True)
    print("-" * 92, flush=True)

    for name in selected:
        pkgs, src_code = DRIVERS[name]
        drv_rs = OUT_DIR / f"drv_{name}.rs"
        drv_rs.write_text(src_code)
        try:
            exes = {}
            for arm in ("llvm", "cfg"):
                arm_dir = OUT_DIR / f"build_{name}_{arm}"
                arm_dir.mkdir(parents=True, exist_ok=True)
                compiled: dict[str, Path] = {}
                for pkg in pkgs:
                    compile_crate_recursive(pkg, arm, backend, arm_dir, compiled, by_crate_name)
                exe = OUT_DIR / f"exe_{name}_{arm}"
                cmd = [
                    rustc_bin, "--edition=2021", "--target", "x86_64-unknown-linux-gnu",
                    "-Cpanic=abort", "-Copt-level=3", "-Ccodegen-units=16", "-Zmir-opt-level=0",
                ]
                for cname, rlib in compiled.items():
                    cmd += ["--extern", f"{cname}={rlib}", "-L", f"dependency={rlib.parent}"]
                # Also include original target dirs for any transitive non-corpus deps (e.g. proc-macros/sys)
                orig_rec = json.loads((CORPUS_DIR / f"{pkgs[0]}.json").read_text())
                for idx, a in enumerate(orig_rec["args"]):
                    if a == "-L" and idx + 1 < len(orig_rec["args"]):
                        cmd += ["-L", orig_rec["args"][idx + 1]]
                if arm == "cfg":
                    cmd += [f"-Zcodegen-backend={backend}"]
                cmd += [str(drv_rs), "-o", str(exe)]
                env = os.environ.copy()
                env["RUSTC_BOOTSTRAP"] = "1"
                if arm == "cfg":
                    env["KFRC_BACKEND"] = "cfg"
                    env["KFRC_CODEGEN_THREADS"] = "8"
                r = subprocess.run(cmd, env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=90)
                if r.returncode != 0:
                    raise RuntimeError(f"link {name} ({arm}) failed:\n{r.stderr[-1500:]}")
                exes[arm] = exe

            ml = measure_pmu(exes["llvm"], args.rounds)
            mc = measure_pmu(exes["cfg"], args.rounds)
            if mc["ck"] != ml["ck"]:
                raise RuntimeError(f"CHECKSUM MISMATCH: cfg={mc['ck']} vs llvm={ml['ck']}")
            ir = mc["instructions"] / max(1, ml["instructions"])
            cr = mc["cycles"] / max(1, ml["cycles"])
            wr = mc["wall_ms"] / max(0.001, ml["wall_ms"])
            insn_ratios.append(ir)
            cyc_ratios.append(cr)
            wall_ratios.append(wr)
            results[name] = {
                "ok": True,
                "ck": mc["ck"],
                "llvm": ml,
                "cfg": mc,
                "insn_ratio": round(ir, 4),
                "cyc_ratio": round(cr, 4),
                "wall_ratio": round(wr, 4),
            }
            print(
                f"{name:22s} | {'PASS':8s} | {ir:13.3f}x | {cr:12.3f}x | {mc['wall_ms']:7.2f} / {ml['wall_ms']:7.2f} ms ({wr:.3f}x)",
                flush=True,
            )
        except Exception as e:
            lines = str(e).splitlines()
            err = (lines[-1] if lines else repr(e))[:140]
            results[name] = {"ok": False, "error": str(e)[-800:]}
            print(f"{name:22s} | {'FAIL':8s} | {err}", flush=True)

    passed = sum(1 for r in results.values() if r.get("ok"))
    print("-" * 92)
    summary = {"passed": passed, "total": len(selected)}
    if insn_ratios:
        gm_i = math.exp(sum(math.log(x) for x in insn_ratios) / len(insn_ratios))
        gm_c = math.exp(sum(math.log(x) for x in cyc_ratios) / len(cyc_ratios))
        gm_w = math.exp(sum(math.log(x) for x in wall_ratios) / len(wall_ratios))
        summary.update({
            "geomean_insn": round(gm_i, 4),
            "geomean_cyc": round(gm_c, 4),
            "geomean_wall": round(gm_w, 4),
        })
        print(f"PASSED {passed}/{len(selected)} | GEOMEAN: insn={gm_i:.3f}x  cycles={gm_c:.3f}x  wall={gm_w:.3f}x", flush=True)
    Path(args.out).parent.mkdir(parents=True, exist_ok=True)
    Path(args.out).write_text(json.dumps({"summary": summary, "crates": results}, indent=2))
    print(f"Saved -> {args.out}", flush=True)


if __name__ == "__main__":
    main()
