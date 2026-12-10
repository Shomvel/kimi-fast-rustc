# Which shared SIMD loop calls were refused by Stage B?

The residual and diagnostic compiler share the exact production code. The latter records the computed summary fields and reachable loop block count for the callee at a Stage B loop refusal. All 15 final driver ELF SHA256 digests were identical between the two backends. Diagnostic compiles were separate from every timed run. Raw logs cover both the library and driver of each of the 15 primary crates; repeated forward rounds revisit some edges.

On all local-loop, non-cold shared SIMD Stage B refusals, there is exactly one distinct caller/callee pair: hashbrown driver main to RawTable::find. Four evaluations all have 41 estimated body instructions, 5 reachable marked loop blocks (of 5 total), 2 sites from 2 distinct callers, and single_natural_loop=false. The 48-instruction cutoff did not cause this refusal. The other three distinct hashbrown callers had the same loop shape and were outside local loops. The remaining refusals are outside local loops in memchr (47 body instructions, 4 or 6 reachable marked loop blocks).

The current single_natural_loop flag is false both for different loop headers and for a predecessor route bypassing the header. These diagnostics distinguish this flag from the encoded size cap; they do not discriminate between the two possible CFG causes. [Unique-edge data](diag-shared-simd.json).
