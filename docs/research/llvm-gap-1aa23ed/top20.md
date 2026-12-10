# Top20 library compilation and size

Five alternating same-VM pairs per crate, independent of runtime measurement. Each arm compiles the source using the same input libraries and host macros. Runtime includes rustc process wall clock and excludes shell setup. Size = summed executable object sections of the produced rlibs across 20 crates, zero-size entries included. Time = per-crate paired ratio median then equal-weight geometric mean, paired bootstrap CI.

Library text bytes: 1,071,258 → 1,087,635 (+1.529%). Compile time +1.07% [-1.82, +3.73].

| Library | Previous text | Main text | Compile time change |
|---|---:|---:|---:|
|hashbrown|1635|1635|+0.97%|
|syn|524109|528375|-1.43%|
|getrandom|3548|3627|-1.98%|
|bitflags|9822|8917|+5.66%|
|rand_core|56|56|+0.86%|
|rand|16748|16229|+6.95%|
|base64|36458|37559|+4.31%|
|libc|2810|2803|-5.70%|
|quote|25605|25628|+0.99%|
|proc-macro2|141|141|+7.48%|
|indexmap|194|194|+0.44%|
|thiserror|205|205|+11.13%|
|itertools|3984|3908|+4.28%|
|cfg-if|0|0|-13.32%|
|memchr|25345|25325|-1.07%|
|unicode-ident|369|369|-2.80%|
|serde|7366|10093|+2.87%|
|regex-syntax|377670|387234|+1.25%|
|rand_chacha|33083|33277|+5.88%|
|itoa|2110|2060|-2.51%|
