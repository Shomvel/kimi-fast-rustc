# x86-64 runtime follow-ups after #55

The baseline (B) is #55 plus the previously measured stored-tag optimization,
`a8c1706`. The six follow-ups reuse local integer comparisons, forward byte
prefixes of integer stores, inline fixed hot copies through 80 B, specialize
short equality-only byte comparisons, simplify comparison switches and paired
integer ranges, and carry a scaled induction variable across proven backedges.
The last change applies to the base64 decoder: on the observed loop, two
multiplies by 24 become an increment. The original bounds checks remain.

On Linux x86-64, Rust 1.94.1, each of 15 primary and 16 holdout workloads
ran in 18 matched triples (B, candidate, stock LLVM), pinned to the same CPU
and executable path. Wall time and PMU were collected separately. The
paired bootstrap intervals use workload medians and equal weight per library.
Some holdout workloads informed candidate selection.

|Candidate / B|Cycles (95% interval)|Instructions|Wall time|
|---|---:|---:|---:|
|Primary|-0.72% [-1.15, -0.44]|-0.72% [-0.72, -0.72]|-0.67% [-1.31, -0.06]|
|Holdout|-4.20% [-4.45, -4.04]|-2.88% [-2.88, -2.88]|-4.17% [-4.97, -3.39]|
|Long semver identifier|-30.79% [-32.61, -30.25]|-20.58% [-20.58, -20.58]|-29.72% [-31.33, -25.20]|
|base64 decode|-4.36% [-5.22, -3.88]|-0.72% [-0.72, -0.72]|-4.57% [-5.79, -1.71]|
|humantime duration parse|-1.06% [-1.23, -0.10]|-1.41% [-1.41, -1.41]|-1.51% [-3.48, +1.49]|

Top20 executable sections: 1,086,024 → 1,099,869 B
(+1.27%); compile time, five pairs per crate:
-1.39% [-4.65, +2.47]. See [per-workload results, repeat intervals
and artifact hashes](validation.json). Top500 replayed 500 captured compiler
invocations: 497 produced libraries. The same three crates failed on B:
`darling_core`, `zerotrie` and `image`. The independent p1-memory fixture
also exposes a pre-existing fat-pointer comparison error for equal addresses
and different slice lengths; the shared-compare probe agrees with LLVM.

The 128 B copy policy, affine bound folding and join-block aggregate
forwarding were left out: they respectively slowed serde_json, slowed short
base64 inputs, or grew a hot stack frame. A separate stack-literal experiment
mainly improved semver. Disabling layout globally improved memchr but regressed
httparse; the earlier memchr regression is still open.

Independent repeat of holdout:humantime:dur-format (48 pairs): cycles +1.07% [+0.29, +1.73], wall +0.03% [-1.40, +1.08].

[Follow-up experiments against this six-change baseline](post-six.md) cover the memchr regression, timestamp parsing, narrow stores and rejected candidates.
