//! Canonical x86-64 target feature representation shared across the frontend,
//! inliner (`InlinePolicy`), IR verifier (`verify_lir`), and backend ISA legality
//! matrix.
//!
//! Replaces hand-rolled `u32` feature bitmasks (which previously had two P0 bugs:
//! `vpclmulqdq` erroneously implied `avx512f`, and all unknown features collided
//! on bit `1 << 31`).

/// Fixed-size copies expanded to loads and stores by the baseline x86-64 selector
/// (also used by `return_relay` to decide when bypassing a shared epilogue avoids
/// an out-of-line `memcpy` call).
pub fn inline_fixed_copy(bytes: u64, cold: bool) -> bool {
    bytes <= if cold { 16 } else { 80 }
}

/// Feature-aware inline copy threshold for the x86-64 instruction selector
/// (`inline_fixed_copy_wide`). Uses wider caps when AVX2 (32B YMM) or AVX-512F
/// (64B ZMM) moves keep code size compact; baseline SSE2 stays at 80B so large
/// copies never bloat `.text` with long 16B XMM sequences.
pub fn inline_fixed_copy_for_features(bytes: u64, cold: bool, tf: &TargetFeatureSet) -> bool {
    if cold {
        return bytes <= 16;
    }
    if crate::PassEnv::get().is_disabled("inline_fixed_copy_wide") {
        return bytes <= 80;
    }
    let cap = if tf.has(TargetFeatureSet::AVX512F) {
        256
    } else if tf.has(TargetFeatureSet::AVX2) {
        160
    } else {
        80
    };
    bytes <= cap
}

/// Exact target feature set for a function or compilation unit.
///
/// Baseline x86-64 (`fxsr`, `sse`, `sse2`, `x87`) is always implicitly present
/// on `x86_64-unknown-linux-gnu` and represented by `known == 0` and empty
/// `unknown`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct TargetFeatureSet {
    known: u64,
    /// Sorted, deduplicated non-baseline feature names not in the known bitset.
    /// Empty for almost all functions (zero heap allocation).
    unknown: Vec<String>,
}

impl TargetFeatureSet {
    pub const SSE3: u64 = 1 << 0;
    pub const SSSE3: u64 = 1 << 1;
    pub const SSE41: u64 = 1 << 2;
    pub const SSE42: u64 = 1 << 3;
    pub const AVX: u64 = 1 << 4;
    pub const AVX2: u64 = 1 << 5;
    pub const AVX512F: u64 = 1 << 6;
    pub const AVX512BW: u64 = 1 << 7;
    pub const AVX512VL: u64 = 1 << 8;
    pub const AVX512DQ: u64 = 1 << 9;
    pub const AVX512CD: u64 = 1 << 10;
    pub const AVX512VBMI: u64 = 1 << 11;
    pub const AVX512VBMI2: u64 = 1 << 12;
    pub const AVX512VNNI: u64 = 1 << 13;
    pub const AVX512BITALG: u64 = 1 << 14;
    pub const AVX512VPOPCNTDQ: u64 = 1 << 15;
    pub const PCLMULQDQ: u64 = 1 << 16;
    pub const VPCLMULQDQ: u64 = 1 << 17;
    pub const BMI1: u64 = 1 << 18;
    pub const BMI2: u64 = 1 << 19;
    pub const POPCNT: u64 = 1 << 20;
    pub const LZCNT: u64 = 1 << 21;
    pub const FMA: u64 = 1 << 22;
    pub const AES: u64 = 1 << 23;
    pub const VAES: u64 = 1 << 24;
    pub const SHA: u64 = 1 << 25;
    pub const F16C: u64 = 1 << 26;
    pub const ADX: u64 = 1 << 27;
    pub const RDSEED: u64 = 1 << 28;
    pub const RDRAND: u64 = 1 << 29;
    pub const SSE4A: u64 = 1 << 30;
    pub const MOVBE: u64 = 1 << 31;
    pub const GFNI: u64 = 1 << 32;
    pub const CMPXCHG16B: u64 = 1 << 33;
    pub const XSAVE: u64 = 1 << 34;
    pub const XSAVEOPT: u64 = 1 << 35;
    pub const XSAVEC: u64 = 1 << 36;
    pub const XSAVES: u64 = 1 << 37;
    pub const ERMSB: u64 = 1 << 38;
    pub const FSGSBASE: u64 = 1 << 39;
    pub const RTM: u64 = 1 << 40;
    pub const TBM: u64 = 1 << 41;
    pub const LAHFSAHF: u64 = 1 << 42;

    /// Baseline x86-64 (`fxsr`, `sse`, `sse2`, `x87`).
    #[inline]
    pub const fn baseline() -> Self {
        Self {
            known: 0,
            unknown: Vec::new(),
        }
    }

    #[inline]
    pub fn is_baseline(&self) -> bool {
        self.known == 0 && self.unknown.is_empty()
    }

    #[inline]
    pub fn has_non_baseline(&self) -> bool {
        !self.is_baseline()
    }

    #[inline]
    pub fn known_bits(&self) -> u64 {
        self.known
    }

    #[inline]
    pub fn unknown_features(&self) -> &[String] {
        &self.unknown
    }

    /// Reconstruct a `TargetFeatureSet` from persisted `(known, unknown)` raw parts.
    pub fn from_raw_parts(known: u64, mut unknown: Vec<String>) -> Self {
        unknown.sort();
        unknown.dedup();
        Self { known, unknown }
    }

    /// True iff every feature in `self` is also enabled in `superset`.
    ///
    /// Used by the inliner (`callee.is_subset_of(caller)`) to guarantee that
    /// inlining never moves target-feature-gated instructions into a caller
    /// lacking those features.
    #[inline]
    pub fn is_subset_of(&self, superset: &Self) -> bool {
        if (self.known & !superset.known) != 0 {
            return false;
        }
        if self.unknown.is_empty() {
            return true;
        }
        if superset.unknown.is_empty() {
            return false;
        }
        self.unknown
            .iter()
            .all(|feat| superset.unknown.binary_search(feat).is_ok())
    }

    /// Returns the union of two feature sets.
    pub fn union(&self, other: &Self) -> Self {
        let mut out = self.clone();
        out.known |= other.known;
        for u in &other.unknown {
            if let Err(pos) = out.unknown.binary_search(u) {
                out.unknown.insert(pos, u.clone());
            }
        }
        out
    }

    /// Returns a copy with additional `known` ISA feature bits (and their implied lower
    /// tiers, e.g. `AVX2` implies `AVX | SSE42 | SSE41 | SSSE3 | SSE3`) enabled.
    /// Used by `BlockFeatureGate` verification (`verify.rs`, S6) for CPUID-guarded blocks.
    pub fn with_known_bits(&self, bits: u64) -> Self {
        let mut out = self.clone();
        let mut expanded = bits;
        if (expanded & (Self::AVX512F | Self::AVX512BW | Self::AVX512VL)) != 0 {
            expanded |= Self::AVX512F | Self::AVX2 | Self::FMA | Self::F16C;
        }
        if (expanded & Self::AVX2) != 0 {
            expanded |= Self::AVX;
        }
        if (expanded & Self::AVX) != 0 {
            expanded |= Self::SSE42;
        }
        if (expanded & Self::SSE42) != 0 {
            expanded |= Self::SSE41;
        }
        if (expanded & Self::SSE41) != 0 {
            expanded |= Self::SSSE3;
        }
        if (expanded & Self::SSSE3) != 0 {
            expanded |= Self::SSE3;
        }
        out.known |= expanded;
        out
    }

    /// Maps a single feature name to `(self_bit, implied_bits)`.
    ///
    /// Returns `Some((0, 0))` for always-on x86-64 baseline features
    /// (`sse`, `sse2`, `fxsr`, `x87`).
    /// Returns `None` for unknown features (tracked by exact name in `unknown`).
    fn known_bit_and_implies(name: &str) -> Option<(u64, u64)> {
        const TIER_SSE3: u64 = TargetFeatureSet::SSE3;
        const TIER_SSSE3: u64 = TargetFeatureSet::SSSE3 | TIER_SSE3;
        const TIER_SSE41: u64 = TargetFeatureSet::SSE41 | TIER_SSSE3;
        const TIER_SSE42: u64 = TargetFeatureSet::SSE42 | TIER_SSE41;
        const TIER_AVX: u64 = TargetFeatureSet::AVX | TIER_SSE42;
        const TIER_AVX2: u64 = TargetFeatureSet::AVX2 | TIER_AVX;
        const TIER_AVX512F: u64 = TargetFeatureSet::AVX512F | TIER_AVX2 | TargetFeatureSet::FMA | TargetFeatureSet::F16C;

        Some(match name {
            // x86-64 SysV baseline features (always enabled).
            "sse" | "sse2" | "fxsr" | "x87" => (0, 0),

            "sse3" => (Self::SSE3, TIER_SSE3),
            "ssse3" => (Self::SSSE3, TIER_SSSE3),
            "sse4.1" => (Self::SSE41, TIER_SSE41),
            "sse4.2" => (Self::SSE42, TIER_SSE42),
            "avx" => (Self::AVX, TIER_AVX),
            "avx2" => (Self::AVX2, TIER_AVX2),
            "avx512f" => (Self::AVX512F, TIER_AVX512F),
            "avx512bw" => (Self::AVX512BW, Self::AVX512BW | TIER_AVX512F),
            "avx512vl" => (Self::AVX512VL, Self::AVX512VL | TIER_AVX512F),
            "avx512dq" => (Self::AVX512DQ, Self::AVX512DQ | TIER_AVX512F),
            "avx512cd" => (Self::AVX512CD, Self::AVX512CD | TIER_AVX512F),
            "avx512vbmi" => (
                Self::AVX512VBMI,
                Self::AVX512VBMI | Self::AVX512BW | TIER_AVX512F,
            ),
            "avx512vbmi2" => (
                Self::AVX512VBMI2,
                Self::AVX512VBMI2 | Self::AVX512BW | TIER_AVX512F,
            ),
            "avx512vnni" => (Self::AVX512VNNI, Self::AVX512VNNI | TIER_AVX512F),
            "avx512bitalg" => (
                Self::AVX512BITALG,
                Self::AVX512BITALG | Self::AVX512BW | TIER_AVX512F,
            ),
            "avx512vpopcntdq" => (
                Self::AVX512VPOPCNTDQ,
                Self::AVX512VPOPCNTDQ | TIER_AVX512F,
            ),

            "pclmulqdq" => (Self::PCLMULQDQ, Self::PCLMULQDQ),
            // IMPORTANT: `vpclmulqdq` does NOT imply `avx512f`! Zen 3 (`znver3`)
            // supports 256-bit `vpclmulqdq` without `avx512f`.
            "vpclmulqdq" => (Self::VPCLMULQDQ, Self::VPCLMULQDQ | Self::PCLMULQDQ | TIER_AVX),
            "bmi1" => (Self::BMI1, Self::BMI1),
            "bmi2" => (Self::BMI2, Self::BMI2),
            "popcnt" => (Self::POPCNT, Self::POPCNT),
            "lzcnt" => (Self::LZCNT, Self::LZCNT),
            "fma" => (Self::FMA, Self::FMA | TIER_AVX),
            "aes" => (Self::AES, Self::AES),
            "vaes" => (Self::VAES, Self::VAES | Self::AES | TIER_AVX),
            "sha" => (Self::SHA, Self::SHA),
            "f16c" => (Self::F16C, Self::F16C | TIER_AVX),
            "adx" => (Self::ADX, Self::ADX),
            "rdseed" => (Self::RDSEED, Self::RDSEED),
            "rdrand" => (Self::RDRAND, Self::RDRAND),
            "sse4a" => (Self::SSE4A, Self::SSE4A | TIER_SSE3),
            "movbe" => (Self::MOVBE, Self::MOVBE),
            "gfni" => (Self::GFNI, Self::GFNI),
            "cmpxchg16b" => (Self::CMPXCHG16B, Self::CMPXCHG16B),
            "xsave" => (Self::XSAVE, Self::XSAVE),
            "xsaveopt" => (Self::XSAVEOPT, Self::XSAVEOPT | Self::XSAVE),
            "xsavec" => (Self::XSAVEC, Self::XSAVEC | Self::XSAVE),
            "xsaves" => (Self::XSAVES, Self::XSAVES | Self::XSAVE),
            "ermsb" => (Self::ERMSB, Self::ERMSB),
            "fsgsbase" => (Self::FSGSBASE, Self::FSGSBASE),
            "rtm" => (Self::RTM, Self::RTM),
            "tbm" => (Self::TBM, Self::TBM),
            "lahfsahf" => (Self::LAHFSAHF, Self::LAHFSAHF),
            _ => return None,
        })
    }

    /// Enables a single feature along with its hardware/rustc-implied prerequisites.
    pub fn enable(&mut self, name: &str) {
        if let Some((_, implied)) = Self::known_bit_and_implies(name) {
            self.known |= implied;
        } else if let Err(pos) = self.unknown.binary_search_by(|s| s.as_str().cmp(name)) {
            self.unknown.insert(pos, name.to_owned());
        }
    }

    /// Disables a single feature along with any known features that require it.
    pub fn disable(&mut self, name: &str) {
        if let Some((bit, _)) = Self::known_bit_and_implies(name) {
            if bit == 0 {
                return;
            }
            let mut to_clear = bit;
            // Transitive reverse-implication closure: any known feature whose
            // implied mask includes `bit` must also be cleared.
            for &(fname, fbit) in KNOWN_FEATURE_NAMES {
                if let Some((_, implied)) = Self::known_bit_and_implies(fname)
                    && (implied & bit) != 0
                {
                    to_clear |= fbit;
                }
            }
            self.known &= !to_clear;
        } else if let Ok(pos) = self.unknown.binary_search_by(|s| s.as_str().cmp(name)) {
            self.unknown.remove(pos);
        }
    }

    /// Builds a `TargetFeatureSet` from `-C target-cpu` and `-C target-feature`.
    pub fn from_cpu_and_features(cpu: Option<&str>, cli_features: &str) -> Self {
        let mut set = Self::baseline();
        if let Some(cpu_name) = cpu {
            set.enable_cpu_preset(cpu_name);
        }
        for tok in cli_features.split(',') {
            let tok = tok.trim();
            if let Some(feat) = tok.strip_prefix('+') {
                if !feat.is_empty() {
                    set.enable(feat);
                }
            } else if let Some(feat) = tok.strip_prefix('-') {
                if !feat.is_empty() {
                    set.disable(feat);
                }
            }
        }
        set
    }

    fn enable_cpu_preset(&mut self, cpu: &str) {
        match cpu {
            "" | "generic" | "x86-64" => {}
            "x86-64-v2" => {
                for f in ["sse4.2", "popcnt", "cmpxchg16b", "lahfsahf"] {
                    self.enable(f);
                }
            }
            "x86-64-v3" => {
                self.enable_cpu_preset("x86-64-v2");
                for f in ["avx2", "bmi1", "bmi2", "f16c", "fma", "lzcnt", "movbe", "xsave"] {
                    self.enable(f);
                }
            }
            "x86-64-v4" => {
                self.enable_cpu_preset("x86-64-v3");
                for f in ["avx512f", "avx512bw", "avx512cd", "avx512dq", "avx512vl"] {
                    self.enable(f);
                }
            }
            "haswell" | "broadwell" | "skylake" | "kabylake" | "coffeelake" | "alderlake" => {
                self.enable_cpu_preset("x86-64-v3");
                for f in ["aes", "pclmulqdq", "rdrand", "fsgsbase", "xsaveopt"] {
                    self.enable(f);
                }
                if !matches!(cpu, "haswell") {
                    for f in ["adx", "rdseed"] {
                        self.enable(f);
                    }
                }
            }
            "skylake-avx512" | "cascadelake" | "cooperlake" | "icelake-client"
            | "icelake-server" | "tigerlake" | "sapphirerapids" => {
                self.enable_cpu_preset("x86-64-v4");
                for f in ["aes", "pclmulqdq", "adx", "rdseed", "rdrand", "fsgsbase", "xsaveopt"] {
                    self.enable(f);
                }
                if matches!(
                    cpu,
                    "icelake-client" | "icelake-server" | "tigerlake" | "sapphirerapids"
                ) {
                    for f in [
                        "avx512vbmi",
                        "avx512vbmi2",
                        "avx512vnni",
                        "avx512bitalg",
                        "avx512vpopcntdq",
                        "vpclmulqdq",
                        "vaes",
                        "gfni",
                        "sha",
                    ] {
                        self.enable(f);
                    }
                }
            }
            "znver1" | "znver2" => {
                self.enable_cpu_preset("x86-64-v3");
                for f in [
                    "aes", "pclmulqdq", "sha", "adx", "rdseed", "rdrand", "sse4a", "fsgsbase",
                    "xsaveopt", "xsavec", "xsaves",
                ] {
                    self.enable(f);
                }
            }
            "znver3" => {
                self.enable_cpu_preset("znver2");
                for f in ["vpclmulqdq", "vaes", "ermsb"] {
                    self.enable(f);
                }
            }
            "znver4" | "znver5" => {
                self.enable_cpu_preset("znver3");
                for f in [
                    "avx512f",
                    "avx512bw",
                    "avx512cd",
                    "avx512dq",
                    "avx512vl",
                    "avx512vbmi",
                    "avx512vbmi2",
                    "avx512vnni",
                    "avx512bitalg",
                    "avx512vpopcntdq",
                    "gfni",
                ] {
                    self.enable(f);
                }
            }
            "native" => {
                self.enable_native_host();
            }
            _ => {}
        }
    }

    fn enable_native_host(&mut self) {
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("sse3") { self.enable("sse3"); }
            if std::arch::is_x86_feature_detected!("ssse3") { self.enable("ssse3"); }
            if std::arch::is_x86_feature_detected!("sse4.1") { self.enable("sse4.1"); }
            if std::arch::is_x86_feature_detected!("sse4.2") { self.enable("sse4.2"); }
            if std::arch::is_x86_feature_detected!("avx") { self.enable("avx"); }
            if std::arch::is_x86_feature_detected!("avx2") { self.enable("avx2"); }
            if std::arch::is_x86_feature_detected!("avx512f") { self.enable("avx512f"); }
            if std::arch::is_x86_feature_detected!("avx512bw") { self.enable("avx512bw"); }
            if std::arch::is_x86_feature_detected!("avx512vl") { self.enable("avx512vl"); }
            if std::arch::is_x86_feature_detected!("avx512dq") { self.enable("avx512dq"); }
            if std::arch::is_x86_feature_detected!("avx512cd") { self.enable("avx512cd"); }
            if std::arch::is_x86_feature_detected!("avx512vbmi") { self.enable("avx512vbmi"); }
            if std::arch::is_x86_feature_detected!("avx512vbmi2") { self.enable("avx512vbmi2"); }
            if std::arch::is_x86_feature_detected!("avx512vnni") { self.enable("avx512vnni"); }
            if std::arch::is_x86_feature_detected!("avx512bitalg") { self.enable("avx512bitalg"); }
            if std::arch::is_x86_feature_detected!("avx512vpopcntdq") { self.enable("avx512vpopcntdq"); }
            if std::arch::is_x86_feature_detected!("pclmulqdq") { self.enable("pclmulqdq"); }
            if std::arch::is_x86_feature_detected!("vpclmulqdq") { self.enable("vpclmulqdq"); }
            if std::arch::is_x86_feature_detected!("bmi1") { self.enable("bmi1"); }
            if std::arch::is_x86_feature_detected!("bmi2") { self.enable("bmi2"); }
            if std::arch::is_x86_feature_detected!("popcnt") { self.enable("popcnt"); }
            if std::arch::is_x86_feature_detected!("lzcnt") { self.enable("lzcnt"); }
            if std::arch::is_x86_feature_detected!("fma") { self.enable("fma"); }
            if std::arch::is_x86_feature_detected!("aes") { self.enable("aes"); }
            if std::arch::is_x86_feature_detected!("vaes") { self.enable("vaes"); }
            if std::arch::is_x86_feature_detected!("sha") { self.enable("sha"); }
            if std::arch::is_x86_feature_detected!("f16c") { self.enable("f16c"); }
            if std::arch::is_x86_feature_detected!("adx") { self.enable("adx"); }
            if std::arch::is_x86_feature_detected!("rdseed") { self.enable("rdseed"); }
            if std::arch::is_x86_feature_detected!("rdrand") { self.enable("rdrand"); }
            if std::arch::is_x86_feature_detected!("movbe") { self.enable("movbe"); }
            if std::arch::is_x86_feature_detected!("gfni") { self.enable("gfni"); }
            if std::arch::is_x86_feature_detected!("cmpxchg16b") { self.enable("cmpxchg16b"); }
            if std::arch::is_x86_feature_detected!("xsave") { self.enable("xsave"); }
            if std::arch::is_x86_feature_detected!("xsaveopt") { self.enable("xsaveopt"); }
            if std::arch::is_x86_feature_detected!("xsavec") { self.enable("xsavec"); }
            if std::arch::is_x86_feature_detected!("xsaves") { self.enable("xsaves"); }
            if std::arch::is_x86_feature_detected!("ermsb") { self.enable("ermsb"); }
            if std::arch::is_x86_feature_detected!("rtm") { self.enable("rtm"); }
        }
    }

    /// Returns all enabled rustc feature names (including x86-64 baseline features)
    /// for `CodegenBackend::target_config`.
    pub fn enabled_rustc_feature_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = vec!["fxsr", "sse", "sse2", "x87"];
        for &(name, bit) in KNOWN_FEATURE_NAMES {
            if (self.known & bit) != 0 {
                names.push(name);
            }
        }
        for u in &self.unknown {
            names.push(u.as_str());
        }
        names
    }

    #[inline] pub fn has(&self, bit: u64) -> bool { (self.known & bit) == bit }
    #[inline] pub fn has_ssse3(&self) -> bool { self.has(Self::SSSE3) }
    #[inline] pub fn has_sse4_1(&self) -> bool { self.has(Self::SSE41) }
    #[inline] pub fn has_sse4_2(&self) -> bool { self.has(Self::SSE42) }
    #[inline] pub fn allows_avx(&self) -> bool { self.has(Self::AVX) }
    #[inline] pub fn has_avx2(&self) -> bool { self.has(Self::AVX2) }
    #[inline] pub fn has_avx512f(&self) -> bool { self.has(Self::AVX512F) }
    #[inline] pub fn has_avx512bw(&self) -> bool { self.has(Self::AVX512BW) }
    #[inline] pub fn has_avx512vl(&self) -> bool { self.has(Self::AVX512VL) }
    #[inline] pub fn has_aes(&self) -> bool { self.has(Self::AES) }
    #[inline] pub fn has_vaes(&self) -> bool { self.has(Self::VAES) }
    #[inline] pub fn has_pclmulqdq(&self) -> bool { self.has(Self::PCLMULQDQ) }
    #[inline] pub fn has_vpclmulqdq(&self) -> bool { self.has(Self::VPCLMULQDQ) }
    #[inline] pub fn has_f16c(&self) -> bool { self.has(Self::F16C) }
    #[inline] pub fn has_sha(&self) -> bool { self.has(Self::SHA) }
    #[inline] pub fn has_fma(&self) -> bool { self.has(Self::FMA) }
}

const KNOWN_FEATURE_NAMES: &[(&str, u64)] = &[
    ("sse3", TargetFeatureSet::SSE3),
    ("ssse3", TargetFeatureSet::SSSE3),
    ("sse4.1", TargetFeatureSet::SSE41),
    ("sse4.2", TargetFeatureSet::SSE42),
    ("avx", TargetFeatureSet::AVX),
    ("avx2", TargetFeatureSet::AVX2),
    ("avx512f", TargetFeatureSet::AVX512F),
    ("avx512bw", TargetFeatureSet::AVX512BW),
    ("avx512vl", TargetFeatureSet::AVX512VL),
    ("avx512dq", TargetFeatureSet::AVX512DQ),
    ("avx512cd", TargetFeatureSet::AVX512CD),
    ("avx512vbmi", TargetFeatureSet::AVX512VBMI),
    ("avx512vbmi2", TargetFeatureSet::AVX512VBMI2),
    ("avx512vnni", TargetFeatureSet::AVX512VNNI),
    ("avx512bitalg", TargetFeatureSet::AVX512BITALG),
    ("avx512vpopcntdq", TargetFeatureSet::AVX512VPOPCNTDQ),
    ("pclmulqdq", TargetFeatureSet::PCLMULQDQ),
    ("vpclmulqdq", TargetFeatureSet::VPCLMULQDQ),
    ("bmi1", TargetFeatureSet::BMI1),
    ("bmi2", TargetFeatureSet::BMI2),
    ("popcnt", TargetFeatureSet::POPCNT),
    ("lzcnt", TargetFeatureSet::LZCNT),
    ("fma", TargetFeatureSet::FMA),
    ("aes", TargetFeatureSet::AES),
    ("vaes", TargetFeatureSet::VAES),
    ("sha", TargetFeatureSet::SHA),
    ("f16c", TargetFeatureSet::F16C),
    ("adx", TargetFeatureSet::ADX),
    ("rdseed", TargetFeatureSet::RDSEED),
    ("rdrand", TargetFeatureSet::RDRAND),
    ("sse4a", TargetFeatureSet::SSE4A),
    ("movbe", TargetFeatureSet::MOVBE),
    ("gfni", TargetFeatureSet::GFNI),
    ("cmpxchg16b", TargetFeatureSet::CMPXCHG16B),
    ("xsave", TargetFeatureSet::XSAVE),
    ("xsaveopt", TargetFeatureSet::XSAVEOPT),
    ("xsavec", TargetFeatureSet::XSAVEC),
    ("xsaves", TargetFeatureSet::XSAVES),
    ("ermsb", TargetFeatureSet::ERMSB),
    ("fsgsbase", TargetFeatureSet::FSGSBASE),
    ("rtm", TargetFeatureSet::RTM),
    ("tbm", TargetFeatureSet::TBM),
    ("lahfsahf", TargetFeatureSet::LAHFSAHF),
];

/// Three-state x86-64 ISA legality result for `(Simd128Op, width_bits, TargetFeatureSet)`.
///
/// Shared truth source between `verify_lir` (Stage 3), frontend lowering, and
/// `kfrc-cfg-x64::encode` (eradicating silent `#UD` and `unreachable!`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SimdLegality {
    /// Supported natively at `width_bits` with the given effective target features.
    Native,
    /// Not natively supported at `width_bits`, but legal when split into narrower
    /// lanes (`128` or `256` bits).
    SplitToNarrower(u16),
    /// Unsupported under the given target features at any width.
    Reject,
}

/// True for the 7 SHA-NI instructions, which have no VEX encoding and must always
/// be emitted in legacy `0F 38`/`0F 3A` form.
#[inline]
pub const fn is_sha_ni_op(op: kfrc_body::Simd128Op) -> bool {
    use kfrc_body::Simd128Op::*;
    matches!(
        op,
        Sha1NextE | Sha1Msg1 | Sha1Msg2 | Sha1Rnds4(_) | Sha256Rnds2 | Sha256Msg1 | Sha256Msg2
    )
}

/// Exhaustive `op × width × target_features` legality matrix.
pub fn simd_legality(
    op: kfrc_body::Simd128Op,
    width_bits: u16,
    tf: &TargetFeatureSet,
) -> SimdLegality {
    use kfrc_body::Simd128Op::*;

    let legal_128 = || -> bool {
        match op {
            // Always legal on x86-64 SSE2 baseline (CmpEq64/MinS8/MaxS8/CmpGtU*/CmpLtU*
            // have SSE2 sequences in `encode.rs`).
            BitAnd | BitOr | BitXor | Add8 | Add16 | Add32 | Add64 | Sub8 | Sub16 | Sub32
            | MulLo16 | MulHiU16 | SatSubU8 | SatSubU16 | SatSubS8 | SatSubS16
            | Sub64 | CmpEq8 | CmpEq16 | CmpEq32 | CmpEq64 | CmpGtS8 | CmpGtS16 | CmpGtS32
            | CmpLtS8 | CmpLtS16 | CmpLtS32 | CmpGtU8 | CmpGtU16 | CmpGtU32 | CmpLtU8
            | CmpLtU16 | CmpLtU32 | MinU8 | MaxU8 | MinS8 | MaxS8 | Bitmask8 | Bitmask16
            | Bitmask32 | Bitmask64 | PsadBw | PmaddWd | Shl32 | Splat8 | Splat16 | Splat32
            | Splat64 | ShrU16Imm(_) | Shl16Imm(_) | ShrU32Imm(_) | Shl32Imm(_) | ShrU64Imm(_)
            | Shl64Imm(_) | PackSsDw | PackSsWb | PackUsWb | Pshufd(_) | Pslldq(_) | Psrldq(_)
            | UnpackLo8 | UnpackLo16 | UnpackHi8 | UnpackHi16 | PunpcklQdq | PunpckhQdq | ScalarToVecZero | ExtractLane0 => true,
            // SSSE3
            Pshufb | PmaddUbSw | Palignr(_) => tf.has_ssse3(),
            // SSE4.1
            PackUsDw => tf.has_sse4_1(),
            // AES-NI
            AesImc | AesEnc | AesEncLast | AesDec | AesDecLast | AesKeygenAssist(_) => tf.has_aes(),
            // PCLMULQDQ
            Pclmul00 | Pclmul01 | Pclmul10 | Pclmul11 => tf.has_pclmulqdq(),
            // F16C (requires AVX + F16C)
            VcvtPh2Ps | VcvtPs2Ph(_) => tf.has_f16c() && tf.allows_avx(),
            // SHA-NI (legacy 0F 38 / 0F 3A only)
            Sha1NextE | Sha1Msg1 | Sha1Msg2 | Sha1Rnds4(_) | Sha256Rnds2 | Sha256Msg1
            | Sha256Msg2 => tf.has_sha(),
            // 256/512-bit only
            PermD | Perm2x128(_) | Insert128(_) | Extract128(_) | ZeroExt128To256 | Broadcast128 => false,
        }
    };

    let legal_256 = || -> bool {
        if !tf.allows_avx() {
            return false;
        }
        if !tf.has_avx2() {
            // AVX1-only: integer 256-bit VEX ops (including vpbroadcastb) require AVX2.
            return false;
        }
        match op {
            BitAnd | BitOr | BitXor | Add8 | Add16 | Add32 | Add64 | Sub8 | Sub16 | Sub32
            | MulLo16 | MulHiU16 | SatSubU8 | SatSubU16 | SatSubS8 | SatSubS16
            | Sub64 | CmpEq8 | CmpEq16 | CmpEq32 | CmpEq64 | CmpGtS8 | CmpGtS16 | CmpGtS32
            | CmpLtS8 | CmpLtS16 | CmpLtS32 | CmpGtU8 | CmpLtU8 | MinU8 | MaxU8 | MinS8 | MaxS8
            | PmaddUbSw | PmaddWd | PsadBw
            | Pshufb | Bitmask8 | Splat8 | Palignr(_) | PermD | Perm2x128(_) | ShrU16Imm(_)
            | Shl16Imm(_) | ShrU32Imm(_) | Shl32Imm(_) | ShrU64Imm(_) | Shl64Imm(_) | Pshufd(_)
            | Pslldq(_) | Psrldq(_) | UnpackLo8 | UnpackLo16 | UnpackHi8 | UnpackHi16 | PunpcklQdq | PunpckhQdq | ExtractLane0 | Insert128(_)
            | Extract128(_) | ZeroExt128To256 | Broadcast128 => true,
            // 256-bit VPCLMULQDQ explicitly requires `vpclmulqdq` (NOT implied by avx2+pclmulqdq!).
            Pclmul00 | Pclmul01 | Pclmul10 | Pclmul11 => tf.has_vpclmulqdq(),
            // Not natively encoded at 256-bit in `encode.rs`: must split to 128-bit or reject.
            CmpGtU16 | CmpGtU32 | CmpLtU16 | CmpLtU32 | Bitmask16 | Bitmask32 | Bitmask64
            | Shl32 | Splat16 | Splat32 | Splat64 | Sha1NextE
            | Sha1Msg1 | Sha1Msg2 | Sha1Rnds4(_) | Sha256Rnds2 | Sha256Msg1 | Sha256Msg2
            | AesImc | AesEnc | AesEncLast | AesDec | AesDecLast | AesKeygenAssist(_)
            | VcvtPh2Ps | VcvtPs2Ph(_) | PackSsDw | PackSsWb | PackUsWb | PackUsDw
            | ScalarToVecZero => false,
        }
    };

    let legal_512 = || -> bool {
        if !tf.has_avx512f() {
            return false;
        }
        match op {
            // Native AVX-512F 32/64-bit integer, bitwise & 128-bit lane ops implemented in `encode.rs`.
            BitAnd | BitOr | BitXor | Add32 | Add64 | Sub32 | Sub64 => true,
            Extract128(_) | ZeroExt128To256 | Broadcast128 => true,
            // 512-bit VPCLMULQDQ requires both `avx512f` and `vpclmulqdq`.
            Pclmul00 | Pclmul01 | Pclmul10 | Pclmul11 => tf.has_vpclmulqdq(),
            // 8/16-bit and remaining ops are not natively encoded at 512-bit (split to 256/128).
            _ => false,
        }
    };

    match width_bits {
        128 => {
            if legal_128() {
                SimdLegality::Native
            } else {
                SimdLegality::Reject
            }
        }
        256 => {
            if legal_256() {
                SimdLegality::Native
            } else if legal_128() {
                SimdLegality::SplitToNarrower(128)
            } else {
                SimdLegality::Reject
            }
        }
        512 => {
            if legal_512() {
                SimdLegality::Native
            } else if legal_256() {
                SimdLegality::SplitToNarrower(256)
            } else if legal_128() {
                SimdLegality::SplitToNarrower(128)
            } else {
                SimdLegality::Reject
            }
        }
        _ => SimdLegality::Reject,
    }
}

#[cfg(test)]
mod tests {
    use super::{SimdLegality, TargetFeatureSet, simd_legality};

    #[test]
    fn vpclmulqdq_does_not_imply_avx512f() {
        let mut caller = TargetFeatureSet::baseline();
        caller.enable("vpclmulqdq");
        let mut callee = TargetFeatureSet::baseline();
        callee.enable("avx512f");

        assert!(caller.has_vpclmulqdq());
        assert!(caller.has_pclmulqdq());
        assert!(caller.allows_avx());
        assert!(!caller.has_avx512f());
        assert!(!callee.is_subset_of(&caller));
    }

    #[test]
    fn distinct_unknown_features_do_not_collide() {
        let mut caller = TargetFeatureSet::baseline();
        caller.enable("custom_feat_a");
        let mut callee_b = TargetFeatureSet::baseline();
        callee_b.enable("custom_feat_b");
        let mut callee_a = TargetFeatureSet::baseline();
        callee_a.enable("custom_feat_a");

        assert!(!callee_b.is_subset_of(&caller));
        assert!(callee_a.is_subset_of(&caller));
    }

    #[test]
    fn cpu_preset_and_cli_feature_overrides() {
        let znver3 = TargetFeatureSet::from_cpu_and_features(Some("znver3"), "");
        assert!(znver3.has_avx2());
        assert!(znver3.has_vpclmulqdq());
        assert!(znver3.has_sha());
        assert!(!znver3.has_avx512f());

        let znver4_no_bw = TargetFeatureSet::from_cpu_and_features(Some("znver4"), "-avx512bw");
        assert!(znver4_no_bw.has_avx512f());
        assert!(!znver4_no_bw.has_avx512bw());
        assert!(!znver4_no_bw.has(TargetFeatureSet::AVX512VBMI));

        let no_avx = TargetFeatureSet::from_cpu_and_features(Some("x86-64-v3"), "-avx");
        assert!(!no_avx.allows_avx());
        assert!(!no_avx.has_avx2());
        assert!(!no_avx.has_fma());
        assert!(!no_avx.has_f16c());
        assert!(no_avx.has_sse4_2());
    }

    #[test]
    fn simd_legality_matrix_enforces_isa_boundaries() {
        use kfrc_body::Simd128Op;

        let sse2 = TargetFeatureSet::baseline();
        assert_eq!(simd_legality(Simd128Op::Add8, 128, &sse2), SimdLegality::Native);
        assert_eq!(simd_legality(Simd128Op::Pshufb, 128, &sse2), SimdLegality::Reject);
        assert_eq!(simd_legality(Simd128Op::PackUsDw, 128, &sse2), SimdLegality::Reject);
        assert_eq!(simd_legality(Simd128Op::Add8, 256, &sse2), SimdLegality::SplitToNarrower(128));

        let mut avx1 = TargetFeatureSet::baseline();
        avx1.enable("avx");
        assert_eq!(simd_legality(Simd128Op::Pshufb, 128, &avx1), SimdLegality::Native);
        assert_eq!(simd_legality(Simd128Op::Add8, 256, &avx1), SimdLegality::SplitToNarrower(128));
        assert_eq!(simd_legality(Simd128Op::Splat8, 256, &avx1), SimdLegality::SplitToNarrower(128));

        let mut avx2_pclmul = TargetFeatureSet::baseline();
        avx2_pclmul.enable("avx2");
        avx2_pclmul.enable("pclmulqdq");
        assert_eq!(simd_legality(Simd128Op::Add8, 256, &avx2_pclmul), SimdLegality::Native);
        assert_eq!(simd_legality(Simd128Op::Pclmul00, 128, &avx2_pclmul), SimdLegality::Native);
        // 256-bit Pclmul requires vpclmulqdq, NOT avx2+pclmulqdq!
        assert_eq!(
            simd_legality(Simd128Op::Pclmul00, 256, &avx2_pclmul),
            SimdLegality::SplitToNarrower(128)
        );
        // Unsupported 256-bit op splits instead of hitting encode.rs unreachable!
        assert_eq!(
            simd_legality(Simd128Op::Bitmask16, 256, &avx2_pclmul),
            SimdLegality::SplitToNarrower(128)
        );

        let mut avx512f_only = TargetFeatureSet::baseline();
        avx512f_only.enable("avx512f");
        assert_eq!(simd_legality(Simd128Op::Add64, 512, &avx512f_only), SimdLegality::Native);
        assert_eq!(
            simd_legality(Simd128Op::Add8, 512, &avx512f_only),
            SimdLegality::SplitToNarrower(256)
        );
        assert_eq!(
            simd_legality(Simd128Op::Pclmul00, 512, &avx512f_only),
            SimdLegality::Reject
        );

        let mut zen4 = TargetFeatureSet::from_cpu_and_features(Some("znver4"), "");
        assert_eq!(simd_legality(Simd128Op::Pclmul00, 256, &zen4), SimdLegality::Native);
        assert_eq!(simd_legality(Simd128Op::Pclmul00, 512, &zen4), SimdLegality::Native);
        zen4.disable("vpclmulqdq");
        assert_eq!(
            simd_legality(Simd128Op::Pclmul00, 512, &zen4),
            SimdLegality::SplitToNarrower(128)
        );
    }
}
