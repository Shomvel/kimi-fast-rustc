# Removing unobserved block arguments

On main at 1aa23ed, the compiler inlines the four calls in the base64 decoder's 32-character loop. Each call leaves a conditional branch with two edges to the same block. On the success edge it passes the success tag and four zero payload words. The block tests the same tag again. Only the error successor reads those words.

At optimized L-IR lowering, 1519926 replaces the first branch by its original payload-carrying edge when both conditions compare the same underlying integer to the same constant, and every differing argument is unobservable on equality. The join, its lifetime markers, the second test, and every error-path use are retained. This applies to any integer guard that meets the proof. [Five rewrites in the production decoder](guarded-ir.diff).

In the Linux x86-64 driver the old success edge ran four times per 32 valid characters. The new loop executes 308 instructions instead of 340, and performs 30 stack writes instead of 41. All 11 writes of zero disappear. Stack reads stay at 34 and the fourth group's OR accumulator still spills six times and reloads six times. [Main path](base-valid32.asm), [candidate path](guarded-valid32.asm), [per-group counts](groups.json), [stack PCs](attribution.json), [binary identities](symbols.json).

In 18 matched pairs on the decode workload, cycles fell 9.24% (paired 95% interval −10.17% to −8.39%) and retired instructions fell 9.32%. Independently timed wall time fell 7.29% (−10.12% to −1.11%). These are targeted results. All 491 corpus lines and three checksums agreed with the LLVM driver. [Raw pairs and build arguments](target.json), [input and backend hashes](inputs.sha256). The instrumented build yielded the same final ELF as the production candidate.

Two earlier controls, disabling edge sinking of struct-return loads and disabling cold-result marking separately, each yielded the baseline ELF byte for byte. A separate attempt to thread block arguments earlier (5684181) changed code outside the valid path but left its 340 instructions and 41 stack writes intact; that attempt is not part of this patch.

The workspace passed 467 tests including evaluation before and after lowering on six CFGs with multiple inputs, equality polarity, alternate constants, a shared successor and saturated use counts. [Test run](workspace.json).

[Full 31-workload suite, independent regression repeat and Top20 compilation measurements](suite/report.md). In the same three-arm experiment, only base64 produced a changed executable. The other 27 workload entries had byte-identical ELFs; timing fluctuations in those programs do not measure an optimization effect.
