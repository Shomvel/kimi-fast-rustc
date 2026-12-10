# Holdout fixed before candidate generation

All 5 pinned llvm-parity-suite libraries and all 16 original named workloads, iteration counts and corpora are included without selection. Drivers are unchanged, compiled with LLVM; each library is built with the LLVM reference or the selected KFRC backend. Unlike the older signed comparison using a rebuilt MIR-0 std, this run uses the same released 1.94.1 Linux sysroot as the 15 primary drivers; the workload and corpus references are freshly computed with that sysroot. The holdout archives and driver sources are SHA-verified against suite.json and inputs.json. For every arm, each corpus byte and every workload checksum must match LLVM. CPU 2; 18 AB/BA wall pairs (driver internal elapsed_ns), separately 12 AB/BA cycles/instructions pairs (pmu wraps whole process). Aggregate by geometric mean within each crate, then by geometric mean over the 5 crates.

semver 1.0.28: parse, req, identifier.
regex-syntax 0.8.8: hir, ast, unicode.
base64 0.22.1: encode, decode, short.
unicode-segmentation 1.13.3: graphemes-mixed, graphemes-ascii, graphemes-rev.
humantime 2.4.0: dur-parse, dur-format, ts-parse, ts-format.
