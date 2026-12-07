#!/usr/bin/env python3
"""Builds a replayable corpus of the Top 500 Linux x86_64 Rust library crates from crates.io."""
import concurrent.futures
import json
import os
import queue
import shutil
import subprocess
import threading
import time
import urllib.request
from pathlib import Path

BASE = Path(os.environ.get("KFRC_TOP500_BASE", "/dev/shm/kfrc-top500"))
CORPUS_DIR = BASE / "corpus"
PKGS_DIR = BASE / "pkgs"
TARGETS_DIR = BASE / "targets"
WRAPPER = BASE / "scripts/capture_wrapper.py"
TOP1000_PATH = BASE / "top1000_cratesio.json"
MANIFEST_PATH = BASE / "top500_manifest.json"
TARGET_COUNT = 500

NON_LINUX_PREFIXES = (
    "winapi", "windows-", "windows_", "winreg", "winrt", "win32", "wasi",
    "wasm-", "js-sys", "web-sys", "core-foundation", "security-framework",
    "system-configuration", "objc", "apple-", "macos-", "redox_", "hermit-",
    "android", "fuchsia", "cloudabi", "schannel", "ntapi", "miow",
    "anstyle-wincon", "mach2", "cocoa", "core-graphics", "core-text",
    "metal", "wasip", "r-efi", "clipboard-win", "concolor-win",
    "winutil", "wincolor", "encode_unicode_win", "uds_windows",
)
NON_LINUX_EXACT = {
    "windows", "winapi", "winreg", "schannel", "ntapi", "miow", "wasi",
    "js-sys", "web-sys", "mach", "mach2", "core-foundation", "core-services",
    "security-framework", "system-configuration", "objc", "objc2", "block2",
    "dispatch2", "icrate", "jni-sys", "ndk-sys", "android_log-sys",
}


def is_non_linux(name: str) -> bool:
    n = name.lower()
    if n in NON_LINUX_EXACT:
        return True
    return n.startswith(NON_LINUX_PREFIXES)


def fetch_top1100():
    if TOP1000_PATH.exists():
        data = json.loads(TOP1000_PATH.read_text())
        if len(data) >= 1000:
            return data
    crates = []
    p700 = BASE / "top700_cratesio.json"
    start_page = 1
    if p700.exists():
        crates = json.loads(p700.read_text())
        start_page = (len(crates) // 100) + 1
    for page in range(start_page, 12):
        url = f"https://crates.io/api/v1/crates?sort=downloads&per_page=100&page={page}"
        req = urllib.request.Request(url, headers={"User-Agent": "kimi-fast-rustc-top500-bench/1.0"})
        with urllib.request.urlopen(req, timeout=20) as resp:
            data = json.loads(resp.read().decode())
        for c in data["crates"]:
            crates.append({
                "rank": len(crates) + 1,
                "name": c["name"],
                "version": c["max_stable_version"] or c["newest_version"],
                "downloads": c["downloads"],
                "recent_downloads": c.get("recent_downloads", 0),
            })
        time.sleep(0.6)
    TOP1000_PATH.write_text(json.dumps(crates, indent=2))
    return crates


RUSTFLAGS = (
    "-Cpanic=abort -Copt-level=3 -Ccodegen-units=16 "
    "-Cembed-bitcode=no -Cdebuginfo=0 -Coverflow-checks=off "
    "-Cdebug-assertions=off -Zmir-opt-level=0 --cap-lints=allow"
)


def build_one(crate, worker_id):
    name = crate["name"]
    ver = crate["version"]
    if (CORPUS_DIR / f"{name}.json").exists():
        return ("cached", name, "")
    pkg_dir = PKGS_DIR / f"w{worker_id}_{name}"
    if pkg_dir.exists():
        shutil.rmtree(pkg_dir, ignore_errors=True)
    (pkg_dir / "src").mkdir(parents=True, exist_ok=True)
    (pkg_dir / "src/lib.rs").write_text("// harness root\n")

    target_dir = TARGETS_DIR / f"w{worker_id}"
    target_dir.mkdir(parents=True, exist_ok=True)

    env = os.environ.copy()
    env["RUSTC_BOOTSTRAP"] = "1"
    env["RUSTC_WRAPPER"] = str(WRAPPER)
    env["CARGO_TARGET_DIR"] = str(target_dir)
    env["CARGO_BUILD_JOBS"] = "4"
    env["CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"] = RUSTFLAGS
    env["CARGO_TERM_COLOR"] = "never"

    err_tail = ""
    for spec in (f'"{ver}"', '"*"'):
        toml = f"""[package]
name = "kfrc_harness_root"
version = "0.1.0"
edition = "2021"

[profile.release]
panic = "abort"
opt-level = 3
codegen-units = 16
debug = 0
overflow-checks = false
debug-assertions = false

[dependencies]
{name} = {spec}
"""
        (pkg_dir / "Cargo.toml").write_text(toml)
        try:
            r = subprocess.run(
                ["cargo", "+1.94.1", "build", "--release", "--target", "x86_64-unknown-linux-gnu"],
                cwd=str(pkg_dir),
                env=env,
                capture_output=True,
                text=True,
                timeout=90,
            )
            if (CORPUS_DIR / f"{name}.json").exists():
                shutil.rmtree(pkg_dir, ignore_errors=True)
                return ("built", name, "")
            if r.returncode == 0:
                shutil.rmtree(pkg_dir, ignore_errors=True)
                return ("non_lib", name, "")
            err_tail = " | ".join((r.stderr or "").strip().splitlines()[-3:])
        except subprocess.TimeoutExpired:
            err_tail = "timeout(90s)"
    shutil.rmtree(pkg_dir, ignore_errors=True)
    return ("failed", name, err_tail[:180])


def main():
    CORPUS_DIR.mkdir(parents=True, exist_ok=True)
    PKGS_DIR.mkdir(parents=True, exist_ok=True)
    TARGETS_DIR.mkdir(parents=True, exist_ok=True)

    crates = fetch_top1100()
    rank_map = {c["name"]: c for c in crates}
    candidates = [c for c in crates if not is_non_linux(c["name"])]
    print(f"Loaded {len(crates)} crates.io entries -> {len(candidates)} Linux candidates", flush=True)

    q = queue.Queue()
    for c in candidates:
        q.put(c)

    stop_event = threading.Event()
    stats = {"built": 0, "cached": 0, "non_lib": 0, "failed": 0}
    failed_list = []
    lock = threading.Lock()
    t0 = time.time()

    def captured_ranked_count():
        files = [p.stem for p in CORPUS_DIR.glob("*.json") if not p.name.startswith(".")]
        in_top = sum(1 for n in files if n in rank_map)
        return in_top, len(files)

    def worker(wid):
        while not stop_event.is_set():
            try:
                c = q.get_nowait()
            except queue.Empty:
                break
            status, name, err = build_one(c, wid)
            with lock:
                stats[status] += 1
                if status == "failed":
                    failed_list.append((c["rank"], name, err))
                in_top, total_cap = captured_ranked_count()
                done = sum(stats.values())
                if done % 25 == 0 or (status == "failed" and len(failed_list) <= 10):
                    b_cnt = stats["built"]
                    c_cnt = stats["cached"]
                    n_cnt = stats["non_lib"]
                    f_cnt = stats["failed"]
                    extra = f" (last fail: {name}: {err[:80]})" if status == "failed" else ""
                    print(
                        f"[{time.time()-t0:5.1f}s] processed={done} captured_top={in_top} total_captured={total_cap} "
                        f"built={b_cnt} cached={c_cnt} non_lib={n_cnt} failed={f_cnt}{extra}",
                        flush=True,
                    )
                if in_top >= TARGET_COUNT + 20:
                    stop_event.set()
            q.task_done()

    num_workers = 16
    with concurrent.futures.ThreadPoolExecutor(max_workers=num_workers) as ex:
        futs = [ex.submit(worker, wid) for wid in range(num_workers)]
        for f in futs:
            f.result()

    captured = {}
    for p in CORPUS_DIR.glob("*.json"):
        if p.name.startswith("."):
            continue
        rec = json.loads(p.read_text())
        captured[rec["pkg_name"]] = rec

    ranked = []
    for c in crates:
        if c["name"] in captured:
            entry = dict(c)
            entry["corpus_file"] = str(CORPUS_DIR / f"{c['name']}.json")
            entry["crate_name"] = captured[c["name"]]["crate_name"]
            entry["captured_version"] = captured[c["name"]]["pkg_version"]
            ranked.append(entry)
    if len(ranked) < TARGET_COUNT:
        seen = {e["name"] for e in ranked}
        for name, rec in sorted(captured.items()):
            if name not in seen:
                ranked.append({
                    "rank": 9999,
                    "name": name,
                    "version": rec["pkg_version"],
                    "downloads": 0,
                    "corpus_file": str(CORPUS_DIR / f"{name}.json"),
                    "crate_name": rec["crate_name"],
                    "captured_version": rec["pkg_version"],
                })

    top500 = ranked[:TARGET_COUNT]
    MANIFEST_PATH.write_text(json.dumps({
        "total_captured": len(captured),
        "ranked_captured": len(ranked),
        "top500_count": len(top500),
        "stats": stats,
        "failed_sample": failed_list[:50],
        "crates": top500,
    }, indent=2))
    in_top_final = sum(1 for e in top500 if e["rank"] < 9999)
    max_rank = top500[-1]["rank"] if top500 else 0
    print(
        f"DONE in {time.time()-t0:.1f}s! total_captured={len(captured)}, "
        f"ranked_in_top1100={in_top_final}, top500_count={len(top500)}, max_rank={max_rank}",
        flush=True,
    )


if __name__ == "__main__":
    main()
