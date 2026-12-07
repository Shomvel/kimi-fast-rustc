#!/usr/bin/env python3
"""RUSTC_WRAPPER that captures exact Cargo rustc invocations for Linux x86_64 target libs."""
import json
import os
import subprocess
import sys
from pathlib import Path

CORPUS_DIR = Path(os.environ.get("KFRC_CORPUS_DIR", "/dev/shm/kfrc-top500/corpus"))


def parse_args(argv):
    crate_name = None
    crate_types = []
    target = None
    out_dir = None
    i = 0
    while i < len(argv):
        a = argv[i]
        if a == "--crate-name" and i + 1 < len(argv):
            crate_name = argv[i + 1]
            i += 2
            continue
        elif a.startswith("--crate-name="):
            crate_name = a.split("=", 1)[1]
        elif a == "--crate-type" and i + 1 < len(argv):
            crate_types.append(argv[i + 1])
            i += 2
            continue
        elif a.startswith("--crate-type="):
            crate_types.append(a.split("=", 1)[1])
        elif a == "--target" and i + 1 < len(argv):
            target = argv[i + 1]
            i += 2
            continue
        elif a.startswith("--target="):
            target = a.split("=", 1)[1]
        elif a == "--out-dir" and i + 1 < len(argv):
            out_dir = argv[i + 1]
            i += 2
            continue
        elif a.startswith("--out-dir="):
            out_dir = a.split("=", 1)[1]
        i += 1
    return crate_name, crate_types, target, out_dir


def main():
    rustc = sys.argv[1]
    args = sys.argv[2:]
    proc = subprocess.run([rustc] + args)
    if proc.returncode != 0:
        sys.exit(proc.returncode)

    crate_name, crate_types, target, out_dir = parse_args(args)
    pkg_name = os.environ.get("CARGO_PKG_NAME", "")
    pkg_ver = os.environ.get("CARGO_PKG_VERSION", "")

    if (
        target == "x86_64-unknown-linux-gnu"
        and pkg_name
        and crate_name
        and crate_name not in ("build_script_build", "kfrc_harness_root", "___")
        and not crate_name.startswith("autocfg_")
        and "-" not in args
        and pkg_name != "kfrc_harness_root"
        and "proc-macro" not in crate_types
        and any(ct in ("lib", "rlib") for ct in crate_types)
        and out_dir
    ):
        CORPUS_DIR.mkdir(parents=True, exist_ok=True)
        out_file = CORPUS_DIR / f"{pkg_name}.json"
        if not out_file.exists():
            skip_keys = {
                "RUSTC_WRAPPER", "SHLVL", "_", "PWD", "OLDPWD", "TMPDIR", "LS_COLORS",
                "TERM", "HOME", "USER", "LOGNAME", "SHELL", "MAIL", "LANG", "LC_ALL",
            }
            saved_env = {
                k: v
                for k, v in os.environ.items()
                if k not in skip_keys
                and not k.startswith(("SSH_", "TMUX", "XDG_", "LESS", "KFRC_"))
            }
            rec = {
                "pkg_name": pkg_name,
                "pkg_version": pkg_ver,
                "crate_name": crate_name,
                "rustc": rustc,
                "args": args,
                "cwd": os.getcwd(),
                "env": saved_env,
                "out_dir": out_dir,
            }
            tmp_file = CORPUS_DIR / f".{pkg_name}.{os.getpid()}.tmp"
            try:
                tmp_file.write_text(json.dumps(rec))
                os.replace(tmp_file, out_file)
            except OSError:
                try:
                    tmp_file.unlink()
                except OSError:
                    pass

    sys.exit(0)


if __name__ == "__main__":
    main()
