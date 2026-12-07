#!/usr/bin/env python3
"""Top-500 Important Rust Crates compilation, .text size, and compile-time benchmark harness.

Replays captured Cargo rustc invocations (exact real dependencies, build.rs OUT_DIR,
proc-macros, feature cfgs) head-to-head: LLVM -O3 vs KFRC_BACKEND=cfg.
"""
import argparse
import concurrent.futures
import json
import math
import os
import re
import struct
import subprocess
import tempfile
import time
from collections import defaultdict
from pathlib import Path

BASE = Path(os.environ.get("KFRC_TOP500_BASE", "/dev/shm/kfrc-top500"))
DEFAULT_BACKEND = BASE / "backend-target/release/librustc_codegen_kfrc.so"
DEFAULT_MANIFEST = BASE / "top500_manifest.json"
LLVM_CACHE = BASE / "llvm_baseline_cache.json"


def elf_text_size(data: bytes) -> int:
    if len(data) < 64 or data[:4] != b"\x7fELF" or data[4] != 2:
        return 0
    e_shoff = struct.unpack_from("<Q", data, 40)[0]
    e_shentsize, e_shnum, _ = struct.unpack_from("<HHH", data, 58)
    if e_shoff == 0 or e_shnum == 0:
        return 0
    total = 0
    for i in range(e_shnum):
        off = e_shoff + i * e_shentsize
        if off + 64 > len(data):
            break
        sh_type, sh_flags, _addr, _foff, sh_size = struct.unpack_from("<IQQQQ", data, off + 4)
        if sh_type == 1 and (sh_flags & 0x4):
            total += sh_size
    return total


def rlib_text_size(rlib_path: Path) -> tuple[int, int]:
    data = rlib_path.read_bytes()
    if not data.startswith(b"!<arch>\n"):
        return (elf_text_size(data), 1)
    pos = 8
    total_text = 0
    obj_count = 0
    while pos + 60 <= len(data):
        hdr = data[pos : pos + 60]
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


def rewrite_args(orig_args: list[str], out_dir: Path) -> list[str]:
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
        if a.startswith("--json=") or a == "--error-format=json":
            i += 1
            continue
        if a == "--error-format" and i + 1 < len(orig_args):
            i += 2
            continue
        out.append(a)
        i += 1
    return out


def normalize_error(stderr: str) -> str:
    lines = [ln.strip() for ln in stderr.splitlines() if ln.strip()]
    for ln in lines:
        if "kfrc-cfg:" in ln:
            s = ln.split("kfrc-cfg:", 1)[1].strip()
            s = re.sub(r"`[^`]+`", "`<SYM>`", s)
            s = re.sub(r"0x[0-9a-fA-F]+", "<HEX>", s)
            s = re.sub(r"\b\d+\b", "<N>", s)
            return "kfrc-cfg: " + s[:140]
        if "panicked at" in ln:
            return ln[:160]
    for ln in reversed(lines):
        if ln.startswith("error:"):
            s = re.sub(r"`[^`]+`", "`<SYM>`", ln)
            return s[:160]
    return " | ".join(lines[-2:])[:160] if lines else "unknown error"


def compile_arm(
    rec: dict,
    arm: str,
    backend: Path,
    threads: int,
    runs: int,
    verify: bool,
    verify_passes: bool,
    timeout: int,
):
    rustc = rec["rustc"]
    cwd = rec["cwd"]
    env = os.environ.copy()
    env.update(rec["env"])
    env["RUSTC_BOOTSTRAP"] = "1"
    env.pop("RUSTC_WRAPPER", None)

    times = []
    last_stderr = ""
    text_bytes = 0
    obj_count = 0
    rlib_bytes = 0

    with tempfile.TemporaryDirectory(prefix=f"kfrc-{arm}-", dir="/dev/shm") as td:
        td_path = Path(td)
        args = rewrite_args(rec["args"], td_path)
        if arm == "cfg":
            args += [f"-Zcodegen-backend={backend}", f"-Cllvm-args=threads={threads}"]
            env["KFRC_BACKEND"] = "cfg"
            env["KFRC_CODEGEN_THREADS"] = str(threads)
            env["KFRC_PHASE_TIMINGS"] = "1"
            if verify:
                env["KFRC_VERIFY"] = "1"
            if verify_passes:
                env["KFRC_VERIFY_PASSES"] = "1"
        elif arm == "son":
            args += [f"-Zcodegen-backend={backend}", f"-Cllvm-args=threads={threads}"]
            env["KFRC_BACKEND"] = "son"
            env["KFRC_PHASE_TIMINGS"] = "1"

        for _ in range(runs):
            for p in td_path.glob("*"):
                p.unlink(missing_ok=True)
            t0 = time.perf_counter()
            try:
                proc = subprocess.run(
                    [rustc] + args,
                    cwd=cwd,
                    env=env,
                    stdin=subprocess.DEVNULL,
                    capture_output=True,
                    text=True,
                    timeout=timeout,
                )
            except subprocess.TimeoutExpired:
                return {"ok": False, "error": f"timeout({timeout}s)", "bucket": f"timeout({timeout}s)"}
            dt_ms = (time.perf_counter() - t0) * 1000.0
            if proc.returncode != 0:
                err_txt = (proc.stderr or proc.stdout or "").strip()
                err_lines = err_txt.splitlines()
                key = [
                    l
                    for l in err_lines
                    if "kfrc-cfg:" in l or "panicked at" in l or l.startswith("error:")
                ]
                short_err = " | ".join(key[:3]) if key else " | ".join(err_lines[-3:])
                return {
                    "ok": False,
                    "rc": proc.returncode,
                    "error": short_err[:300],
                    "bucket": normalize_error(err_txt),
                }
            times.append(dt_ms)
            last_stderr = proc.stderr

        rlibs = list(td_path.glob("*.rlib"))
        if not rlibs:
            return {"ok": False, "error": "no .rlib emitted", "bucket": "no .rlib emitted"}
        rlib = rlibs[0]
        rlib_bytes = rlib.stat().st_size
        text_bytes, obj_count = rlib_text_size(rlib)

    times.sort()
    median_ms = times[len(times) // 2]
    phase = ""
    for ln in last_stderr.splitlines():
        if ln.startswith("kfrc-cfg ") or ln.startswith("kfrc-phases "):
            phase = ln.strip()
            break
    return {
        "ok": True,
        "ms": round(median_ms, 2),
        "text": text_bytes,
        "rlib_bytes": rlib_bytes,
        "objs": obj_count,
        "phase": phase,
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--manifest", default=str(DEFAULT_MANIFEST))
    ap.add_argument("--backend", default=str(DEFAULT_BACKEND))
    ap.add_argument("--mode", choices=["sweep", "bench"], default="sweep")
    ap.add_argument("--workers", type=int, default=0)
    ap.add_argument("--threads", type=int, default=0)
    ap.add_argument("--runs", type=int, default=1)
    ap.add_argument("--timeout", type=int, default=60)
    ap.add_argument("--verify", action="store_true")
    ap.add_argument("--verify-passes", action="store_true")
    ap.add_argument("--filter", default="")
    ap.add_argument("--limit", type=int, default=500)
    ap.add_argument("--refresh-llvm", action="store_true")
    ap.add_argument("--out", default="")
    args = ap.parse_args()

    manifest = json.loads(Path(args.manifest).read_text())
    entries = manifest["crates"]
    if args.filter:
        pats = [p.strip() for p in args.filter.split(",") if p.strip()]
        entries = [e for e in entries if any(p in e["name"] for p in pats)]
    entries = entries[: args.limit]

    workers = args.workers or (16 if args.mode == "sweep" else 1)
    threads = args.threads or (4 if args.mode == "sweep" else 12)
    backend = Path(args.backend)

    llvm_cache = {}
    if LLVM_CACHE.exists() and not args.refresh_llvm and args.mode == "sweep":
        llvm_cache = json.loads(LLVM_CACHE.read_text())

    print(
        f"Running Top-{len(entries)} {args.mode} | workers={workers} threads={threads} "
        f"runs={args.runs} verify={args.verify} backend={backend}",
        flush=True,
    )
    t_start = time.time()

    def run_entry(e):
        rec = json.loads(Path(e["corpus_file"]).read_text())
        name = e["name"]
        if args.mode == "sweep" and name in llvm_cache and llvm_cache[name].get("ok"):
            r_llvm = llvm_cache[name]
        else:
            r_llvm = compile_arm(rec, "llvm", backend, threads, args.runs, False, False, args.timeout)
        r_cfg = compile_arm(
            rec, "cfg", backend, threads, args.runs, args.verify, args.verify_passes, args.timeout
        )
        return {
            "rank": e["rank"],
            "name": name,
            "version": e.get("captured_version", e.get("version", "")),
            "downloads": e.get("downloads", 0),
            "llvm": r_llvm,
            "cfg": r_cfg,
        }

    results = []
    if workers == 1:
        for idx, e in enumerate(entries, 1):
            res = run_entry(e)
            results.append(res)
            if idx % 25 == 0 or idx == len(entries):
                ok_c = sum(1 for r in results if r["cfg"]["ok"])
                print(
                    f"[{time.time()-t_start:5.1f}s] {idx}/{len(entries)} done | cfg_pass={ok_c}/{idx}",
                    flush=True,
                )
    else:
        with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as ex:
            futs = {ex.submit(run_entry, e): e for e in entries}
            done = 0
            for f in concurrent.futures.as_completed(futs):
                res = f.result()
                results.append(res)
                done += 1
                if done % 50 == 0 or done == len(entries):
                    ok_c = sum(1 for r in results if r["cfg"]["ok"])
                    print(
                        f"[{time.time()-t_start:5.1f}s] {done}/{len(entries)} done | cfg_pass={ok_c}/{done}",
                        flush=True,
                    )

    results.sort(key=lambda r: (r["rank"], r["name"]))

    if args.mode == "sweep" or args.refresh_llvm:
        for r in results:
            if r["llvm"].get("ok"):
                llvm_cache[r["name"]] = r["llvm"]
        LLVM_CACHE.write_text(json.dumps(llvm_cache))

    llvm_ok = [r for r in results if r["llvm"].get("ok")]
    both_ok = [r for r in llvm_ok if r["cfg"].get("ok")]
    cfg_fail = [r for r in llvm_ok if not r["cfg"].get("ok")]

    print("\n" + "=" * 100)
    print(f"TOP-{len(results)} SUMMARY ({args.mode}, {time.time()-t_start:.1f}s)")
    print(f"  LLVM ok : {len(llvm_ok)}/{len(results)}")
    print(f"  CFG  ok : {len(both_ok)}/{len(llvm_ok)} ({100.0*len(both_ok)/max(1,len(llvm_ok)):.1f}%)")
    print(f"  CFG fail: {len(cfg_fail)}")

    summary = {
        "mode": args.mode,
        "total": len(results),
        "llvm_ok": len(llvm_ok),
        "cfg_ok": len(both_ok),
        "cfg_fail": len(cfg_fail),
    }

    if both_ok:
        tot_llvm_ms = sum(r["llvm"]["ms"] for r in both_ok)
        tot_cfg_ms = sum(r["cfg"]["ms"] for r in both_ok)
        tot_llvm_txt = sum(r["llvm"]["text"] for r in both_ok)
        tot_cfg_txt = sum(r["cfg"]["text"] for r in both_ok)

        wall_ratios = [r["cfg"]["ms"] / max(0.1, r["llvm"]["ms"]) for r in both_ok]
        nontriv = [r for r in both_ok if r["llvm"]["text"] >= 256]
        txt_ratios = [r["cfg"]["text"] / r["llvm"]["text"] for r in nontriv]
        geomean_wall = math.exp(sum(math.log(max(1e-6, x)) for x in wall_ratios) / len(wall_ratios))
        geomean_txt = (
            math.exp(sum(math.log(max(1e-6, x)) for x in txt_ratios) / len(txt_ratios))
            if txt_ratios
            else 1.0
        )
        smaller_cnt = sum(1 for r in nontriv if r["cfg"]["text"] <= r["llvm"]["text"])
        faster_cnt = sum(1 for r in both_ok if r["cfg"]["ms"] <= r["llvm"]["ms"])

        print(
            f"  TOTAL wall : LLVM {tot_llvm_ms/1000:.2f}s  vs  CFG {tot_cfg_ms/1000:.2f}s  "
            f"({tot_cfg_ms/max(1,tot_llvm_ms):.3f}x, geomean {geomean_wall:.3f}x, faster on {faster_cnt}/{len(both_ok)})"
        )
        print(
            f"  TOTAL .text: LLVM {tot_llvm_txt:,} B  vs  CFG {tot_cfg_txt:,} B  "
            f"({tot_cfg_txt/max(1,tot_llvm_txt):.3f}x, geomean {geomean_txt:.3f}x on {len(nontriv)} crates >=256B, <=LLVM on {smaller_cnt}/{len(nontriv)})"
        )

        summary.update({
            "tot_llvm_ms": round(tot_llvm_ms, 2),
            "tot_cfg_ms": round(tot_cfg_ms, 2),
            "wall_ratio": round(tot_cfg_ms / max(1, tot_llvm_ms), 4),
            "geomean_wall": round(geomean_wall, 4),
            "tot_llvm_text": tot_llvm_txt,
            "tot_cfg_text": tot_cfg_txt,
            "text_ratio": round(tot_cfg_txt / max(1, tot_llvm_txt), 4),
            "geomean_text": round(geomean_txt, 4),
        })

        print("\n--- Top 15 .text excess bytes (CFG - LLVM) ---")
        by_excess = sorted(both_ok, key=lambda r: r["cfg"]["text"] - r["llvm"]["text"], reverse=True)[:15]
        for r in by_excess:
            diff = r["cfg"]["text"] - r["llvm"]["text"]
            ratio = r["cfg"]["text"] / max(1, r["llvm"]["text"])
            rk = r["rank"]
            nm = r["name"]
            lt = r["llvm"]["text"]
            ct = r["cfg"]["text"]
            print(f"  #{rk:3d} {nm:28} LLVM={lt:8,d}B  CFG={ct:8,d}B  diff={diff:+8,d}B ({ratio:.2f}x)")

        print("\n--- Top 15 slowest CFG crates (wall ms) ---")
        by_slow = sorted(both_ok, key=lambda r: r["cfg"]["ms"], reverse=True)[:15]
        for r in by_slow:
            ratio = r["cfg"]["ms"] / max(0.1, r["llvm"]["ms"])
            rk = r["rank"]
            nm = r["name"]
            lm = r["llvm"]["ms"]
            cm = r["cfg"]["ms"]
            ph = r["cfg"].get("phase", "")[:90]
            print(f"  #{rk:3d} {nm:28} LLVM={lm:7.1f}ms  CFG={cm:7.1f}ms ({ratio:.2f}x)  {ph}")

    if cfg_fail:
        buckets = defaultdict(list)
        for r in cfg_fail:
            buckets[r["cfg"].get("bucket", "unknown")].append(r["name"])
        print("\n--- Failure Buckets ---")
        for bucket, names in sorted(buckets.items(), key=lambda kv: -len(kv[1]))[:25]:
            ex_str = ", ".join(names[:8])
            print(f"  [{len(names):3d}] {bucket}")
            print(f"        e.g. {ex_str}")
        summary["failure_buckets"] = [
            {"count": len(names), "bucket": b, "examples": names[:10]}
            for b, names in sorted(buckets.items(), key=lambda kv: -len(kv[1]))
        ]

    if args.out:
        Path(args.out).parent.mkdir(parents=True, exist_ok=True)
        Path(args.out).write_text(json.dumps({"summary": summary, "results": results}, indent=2))
        print(f"\nSaved report -> {args.out}")


if __name__ == "__main__":
    main()
