#!/usr/bin/env python3
"""10-crate real-world Rust compiler benchmark & gap harness: LLVM -O3 vs kfrc-son vs kfrc-cfg.

Compiles 10 real production Rust crates targeting `x86_64-unknown-linux-gnu` (`--crate-type rlib`)
and measures:
  - End-to-end compile wall time (median of N runs)
  - Exact ELF `.text*` total byte size parsed directly from `.rlib` object members
  - `kfrc-cfg` semantic telemetry (inlined calls, shape dedups, cache hits, backend phase ms)
"""

import argparse
import glob
import os
import re
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path

CRATES = [
    ("semver", "semver-1.0.28", "semver", "2021", ["--cfg", 'feature="std"']),
    ("base64", "base64-0.13.1", "base64", "2018", ["--cfg", 'feature="alloc"', "--cfg", 'feature="std"']),
    ("httparse", "httparse-1.10.1", "httparse", "2018", ["--cfg", 'feature="std"']),
    ("bumpalo", "bumpalo-3.20.4", "bumpalo", "2021", ["--cfg", 'feature="collections"']),
    ("anyhow", "anyhow-1.0.105", "anyhow", "2018", ["--cfg", 'feature="std"']),
    ("matchit", "matchit-0.8.4", "matchit", "2021", []),
    ("mime", "mime-0.3.18", "mime", "2015", []),
    ("bitflags", "bitflags-2.13.2", "bitflags", "2021", ["--cfg", 'feature="std"']),
    ("shlex", "shlex-2.0.1", "shlex", "2015", ["--cfg", 'feature="std"']),
    ("percent-encoding", "percent-encoding-2.3.2", "percent_encoding", "2018", ["--cfg", 'feature="alloc"']),
    ("minimal-lexical", "minimal-lexical-0.2.1", "minimal_lexical", "2018", ["--cfg", 'feature="std"']),
    ("unicode-segmentation", "unicode-segmentation-1.13.3", "unicode_segmentation", "2018", []),
    ("unicode-width", "unicode-width-0.2.3", "unicode_width", "2021", ["--cfg", 'feature="default"']),
    ("unicode-ident", "unicode-ident-1.0.27", "unicode_ident", "2018", []),
    ("unicode-xid", "unicode-xid-0.2.6", "unicode_xid", "2015", []),
    ("unicode_categories", "unicode_categories-0.1.1", "unicode_categories", "2015", []),
    ("log", "log-0.4.35", "log", "2021", ["--cfg", 'feature="std"']),
    ("once_cell", "once_cell-1.21.4", "once_cell", "2021", ["--cfg", 'feature="std"', "--cfg", 'feature="alloc"', "--cfg", 'feature="race"']),
    ("smallvec", "smallvec-1.16.5", "smallvec", "2021", []),
    ("byteorder", "byteorder-1.5.1", "byteorder", "2021", ["--cfg", 'feature="std"']),
]

COMMON_FLAGS = [
    "--target", "x86_64-unknown-linux-gnu",
    "--crate-type", "rlib",
    "-Cpanic=abort",
    "-Copt-level=3",
    "-Ccodegen-units=16",
    "-Cembed-bitcode=no",
    "-Cdebuginfo=0",
    "-Coverflow-checks=off",
    "-Cdebug-assertions=off",
    "-Zmir-opt-level=0",
    "--cap-lints=allow",
]


def elf_text_size(data: bytes) -> int:
    """Sum sh_size of all executable SHT_PROGBITS sections (SHF_EXECINSTR) in an ELF64 object."""
    if len(data) < 64 or data[:4] != b"\x7fELF" or data[4] != 2:
        return 0
    e_shoff = struct.unpack_from("<Q", data, 40)[0]
    e_shentsize, e_shnum, e_shstrndx = struct.unpack_from("<HHH", data, 58)
    if e_shoff == 0 or e_shnum == 0:
        return 0
    total = 0
    for i in range(e_shnum):
        off = e_shoff + i * e_shentsize
        if off + 64 > len(data):
            break
        sh_type, sh_flags, _addr, _foff, sh_size = struct.unpack_from("<IQQQQ", data, off + 4)
        # SHT_PROGBITS == 1, SHF_EXECINSTR == 0x4
        if sh_type == 1 and (sh_flags & 0x4):
            total += sh_size
    return total


def rlib_text_size(rlib_path: Path) -> tuple[int, int]:
    """Parse Unix `ar` archive (.rlib) and sum ELF `.text*` bytes across all `.o` members."""
    data = rlib_path.read_bytes()
    if not data.startswith(b"!<arch>\n"):
        return (elf_text_size(data), 1)
    pos = 8
    total_text = 0
    obj_count = 0
    while pos + 60 <= len(data):
        hdr = data[pos : pos + 60]
        name = hdr[:16].decode("latin1").strip()
        size_str = hdr[48:58].decode("latin1").strip()
        try:
            size = int(size_str)
        except ValueError:
            break
        pos += 60
        member = data[pos : pos + size]
        pos += size + (size & 1)
        if member[:4] == b"\x7fELF":
            total_text += elf_text_size(member)
            obj_count += 1
    return (total_text, obj_count)


def find_crate_src(registry_glob: str, dir_name: str) -> Path | None:
    for root in glob.glob(registry_glob):
        for rel in ("src/lib.rs", "lib.rs"):
            candidate = Path(root) / dir_name / rel
            if candidate.is_file():
                return candidate
    return None


def compile_one(rustc: str, backend: str | None, arm: str, crate_name: str, lib_name: str,
                edition: str, extra_flags: list[str], src: Path, out_rlib: Path, runs: int):
    cmd = [
        rustc,
        "--crate-name", lib_name,
        f"--edition={edition}",
        str(src),
        *COMMON_FLAGS,
        *extra_flags,
        "-o", str(out_rlib),
    ]
    env = os.environ.copy()
    env["RUSTC_BOOTSTRAP"] = "1"
    if backend is not None:
        cmd.append(f"-Zcodegen-backend={backend}")
        env["KFRC_BACKEND"] = arm
        env["KFRC_PHASE_TIMINGS"] = "1"

    times = []
    last_stderr = ""
    for _ in range(runs):
        if out_rlib.exists():
            out_rlib.unlink()
        t0 = time.perf_counter()
        proc = subprocess.run(cmd, env=env, capture_output=True, text=True)
        dt_ms = (time.perf_counter() - t0) * 1000.0
        if proc.returncode != 0:
            err = (proc.stderr or proc.stdout).strip().splitlines()
            msg = " | ".join(err[-3:]) if err else f"exit {proc.returncode}"
            return {"ok": False, "error": msg}
        times.append(dt_ms)
        last_stderr = proc.stderr

    times.sort()
    median_ms = times[len(times) // 2]
    text_bytes, obj_count = rlib_text_size(out_rlib)

    # Parse `kfrc-cfg` phase line if present.
    cfg_info = ""
    for line in last_stderr.splitlines():
        if line.startswith("kfrc-cfg ") or line.startswith("kfrc-phases "):
            cfg_info = line.strip()
            break

    return {
        "ok": True,
        "ms": median_ms,
        "text": text_bytes,
        "objs": obj_count,
        "info": cfg_info,
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--backend", required=True, help="Path to librustc_codegen_kfrc.dylib/.so")
    ap.add_argument("--rustc", default=os.path.expanduser("~/.rustup/toolchains/1.94.1-aarch64-apple-darwin/bin/rustc"))
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--arms", default="llvm,son,cfg")
    ap.add_argument("--filter", default="")
    args = ap.parse_args()

    arms = [a.strip() for a in args.arms.split(",") if a.strip()]
    reg_glob = os.path.expanduser("~/.cargo/registry/src/*")

    results = {}
    with tempfile.TemporaryDirectory(prefix="kfrc-10crate-") as tmp:
        tmp_path = Path(tmp)
        print(f"Benchmarking {len(CRATES)} real crates | arms={arms} | runs={args.runs}")
        print(f"{'Crate':22} | {'LLVM ms / text':20} | {'SoN ms / text':20} | {'CFG ms / text':22} | {'CFG/LLVM ms':11} | {'CFG/LLVM txt':12}")
        print("-" * 120)

        for name, dirname, lib_name, edition, extra in CRATES:
            if args.filter and args.filter not in name:
                continue
            src = find_crate_src(reg_glob, dirname)
            if src is None:
                print(f"{name:22} | MISSING ({dirname})")
                continue

            row = {}
            for arm in arms:
                out_rlib = tmp_path / f"lib{lib_name}_{arm}.rlib"
                backend = None if arm == "llvm" else args.backend
                row[arm] = compile_one(args.rustc, backend, arm, name, lib_name, edition, extra, src, out_rlib, args.runs)
            results[name] = row

            def fmt_arm(r):
                if r is None:
                    return "-"
                if not r["ok"]:
                    return "FAIL"
                return f"{r['ms']:6.1f}ms / {r['text']:7d}B"

            r_llvm = row.get("llvm")
            r_son = row.get("son")
            r_cfg = row.get("cfg")
            ms_ratio = "-"
            txt_ratio = "-"
            if r_llvm and r_llvm["ok"] and r_cfg and r_cfg["ok"]:
                ms_ratio = f"{r_cfg['ms'] / r_llvm['ms']:.2f}x"
                txt_ratio = f"{r_cfg['text'] / max(1, r_llvm['text']):.2f}x"

            print(f"{name:22} | {fmt_arm(r_llvm):20} | {fmt_arm(r_son):20} | {fmt_arm(r_cfg):22} | {ms_ratio:11} | {txt_ratio:12}")
            for arm in arms:
                r = row.get(arm)
                if r and not r["ok"]:
                    print(f"    [{arm} ERR] {r['error'][:160]}")
                elif r and r.get("info"):
                    print(f"    [{arm}] {r['info']}")

        # Summary aggregates over crates where both LLVM and CFG passed.
        both = [n for n, r in results.items() if r.get("llvm", {}).get("ok") and r.get("cfg", {}).get("ok")]
        if both:
            tot_llvm_ms = sum(results[n]["llvm"]["ms"] for n in both)
            tot_cfg_ms = sum(results[n]["cfg"]["ms"] for n in both)
            tot_llvm_txt = sum(results[n]["llvm"]["text"] for n in both)
            tot_cfg_txt = sum(results[n]["cfg"]["text"] for n in both)
            print("-" * 120)
            print(
                f"TOTAL ({len(both)}/{len(results)} crates passed CFG): "
                f"LLVM {tot_llvm_ms:.1f}ms / {tot_llvm_txt}B  vs  CFG {tot_cfg_ms:.1f}ms / {tot_cfg_txt}B "
                f"(wall {tot_cfg_ms/tot_llvm_ms:.2f}x, text {tot_cfg_txt/max(1,tot_llvm_txt):.2f}x)"
            )
            both_son = [n for n in both if results[n].get("son", {}).get("ok")]
            if both_son:
                tot_son_ms = sum(results[n]["son"]["ms"] for n in both_son)
                tot_son_txt = sum(results[n]["son"]["text"] for n in both_son)
                cfg_on_son_ms = sum(results[n]["cfg"]["ms"] for n in both_son)
                cfg_on_son_txt = sum(results[n]["cfg"]["text"] for n in both_son)
                print(
                    f"VS SoN ({len(both_son)} crates): "
                    f"SoN {tot_son_ms:.1f}ms / {tot_son_txt}B  vs  CFG {cfg_on_son_ms:.1f}ms / {cfg_on_son_txt}B "
                    f"(wall {cfg_on_son_ms/tot_son_ms:.2f}x, text {cfg_on_son_txt/max(1,tot_son_txt):.2f}x)"
                )


if __name__ == "__main__":
    main()
