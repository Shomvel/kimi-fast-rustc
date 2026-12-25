//! Canonical x86-64 target feature representation shared across the frontend,
//! inliner (`InlinePolicy`), IR verifier (`verify_lir`), and backend ISA legality
//! matrix.
//!
//! Replaces hand-rolled `u32` feature bitmasks (which previously had two P0 bugs:
//! `vpclmulqdq` erroneously implied `avx512f`, and all unknown features collided
//! on bit `1 << 31`).

/// Partition a fixed-size access into disjoint words, widest first.
/// The selector also uses a four-byte cap for sub-register fragments.
#[inline]
pub fn scalar_chunks(len: u32, cap: u32) -> impl Iterator<Item = (u32, u32)> {
    debug_assert!(matches!(cap, 1 | 2 | 4 | 8));
    let mut off = 0;
    std::iter::from_fn(move || {
        if off == len { return None; }
        let start = off;
        let n = 1 << (len - off).min(cap).ilog2();
        off += n;
        Some((start, n))
    })
}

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

// Keep serialized bits, rustc names, prerequisites and host probes together.
// A manual entry is recognized in CLI flags but has no native probe.
macro_rules! features {
    (@probe $name:tt manual) => { false };
    (@probe $name:tt) => { std::arch::is_x86_feature_detected!($name) };
    ($($index:literal $bit:ident $name:tt $($manual:ident)? $(=> $requires:expr)?),+ $(,)?) => {
        $(pub const $bit: u64 = 1 << $index;)+
        const FEATURES: &[(&str, u64, u64)] = &[
            $(($name, Self::$bit, Self::$bit $(| $requires)?)),+
        ];

        fn known_bit_and_implies(name: &str) -> Option<(u64, u64)> {
            Some(match name {
                "sse" | "sse2" | "fxsr" | "x87" => (0, 0),
                $($name => (Self::$bit, Self::$bit $(| $requires)?),)+
                _ => return None,
            })
        }

        fn enable_native_host(&mut self) {
            $(#[cfg(target_arch = "x86_64")]
            if features!(@probe $name $($manual)?) {
                self.known |= Self::$bit $(| $requires)?;
            })+
        }
    };
}

impl TargetFeatureSet {
    const TIER_SSE3: u64 = Self::SSE3;
    const TIER_SSSE3: u64 = Self::SSSE3 | Self::TIER_SSE3;
    const TIER_SSE41: u64 = Self::SSE41 | Self::TIER_SSSE3;
    const TIER_SSE42: u64 = Self::SSE42 | Self::TIER_SSE41;
    const TIER_AVX: u64 = Self::AVX | Self::TIER_SSE42;
    const TIER_AVX2: u64 = Self::AVX2 | Self::TIER_AVX;
    const TIER_AVX512F: u64 = Self::AVX512F | Self::TIER_AVX2 | Self::FMA | Self::F16C;

    features! {
        0 SSE3 "sse3" => Self::TIER_SSE3,
        1 SSSE3 "ssse3" => Self::TIER_SSSE3,
        2 SSE41 "sse4.1" => Self::TIER_SSE41,
        3 SSE42 "sse4.2" => Self::TIER_SSE42,
        4 AVX "avx" => Self::TIER_AVX,
        5 AVX2 "avx2" => Self::TIER_AVX2,
        6 AVX512F "avx512f" => Self::TIER_AVX512F,
        7 AVX512BW "avx512bw" => Self::TIER_AVX512F,
        8 AVX512VL "avx512vl" => Self::TIER_AVX512F,
        9 AVX512DQ "avx512dq" => Self::TIER_AVX512F,
        10 AVX512CD "avx512cd" => Self::TIER_AVX512F,
        11 AVX512VBMI "avx512vbmi" => Self::AVX512BW | Self::TIER_AVX512F,
        12 AVX512VBMI2 "avx512vbmi2" => Self::AVX512BW | Self::TIER_AVX512F,
        13 AVX512VNNI "avx512vnni" => Self::TIER_AVX512F,
        14 AVX512BITALG "avx512bitalg" => Self::AVX512BW | Self::TIER_AVX512F,
        15 AVX512VPOPCNTDQ "avx512vpopcntdq" => Self::TIER_AVX512F,
        16 PCLMULQDQ "pclmulqdq",
        // Zen 3 supports 256-bit VPCLMULQDQ without AVX-512F.
        17 VPCLMULQDQ "vpclmulqdq" => Self::PCLMULQDQ | Self::TIER_AVX,
        18 BMI1 "bmi1",
        19 BMI2 "bmi2",
        20 POPCNT "popcnt",
        21 LZCNT "lzcnt",
        22 FMA "fma" => Self::TIER_AVX,
        23 AES "aes",
        24 VAES "vaes" => Self::AES | Self::TIER_AVX,
        25 SHA "sha",
        26 F16C "f16c" => Self::TIER_AVX,
        27 ADX "adx",
        28 RDSEED "rdseed",
        29 RDRAND "rdrand",
        30 SSE4A "sse4a" manual => Self::TIER_SSE3,
        31 MOVBE "movbe",
        32 GFNI "gfni",
        33 CMPXCHG16B "cmpxchg16b",
        34 XSAVE "xsave",
        35 XSAVEOPT "xsaveopt" => Self::XSAVE,
        36 XSAVEC "xsavec" => Self::XSAVE,
        37 XSAVES "xsaves" => Self::XSAVE,
        38 ERMSB "ermsb",
        39 FSGSBASE "fsgsbase" manual,
        40 RTM "rtm",
        41 TBM "tbm" manual,
        42 LAHFSAHF "lahfsahf" manual,
    }

    /// Baseline x86-64 (`fxsr`, `sse`, `sse2`, `x87`).
    #[inline]
    pub const fn baseline() -> Self {
        Self { known: 0, unknown: Vec::new() }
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
        if (self.known & !superset.known) != 0 { return false; }
        if self.unknown.is_empty() { return true; }
        if superset.unknown.is_empty() { return false; }
        self.unknown.iter().all(|feat| superset.unknown.binary_search(feat).is_ok())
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
        // CPUID guards expand only the tiers accepted by the verifier.
        // Named CLI features can have additional prerequisites.
        let tier = match bits {
            b if b & (Self::AVX512F | Self::AVX512BW | Self::AVX512VL) != 0 => Self::TIER_AVX512F,
            b if b & Self::AVX2 != 0 => Self::TIER_AVX2,
            b if b & Self::AVX != 0 => Self::TIER_AVX,
            b if b & Self::SSE42 != 0 => Self::TIER_SSE42,
            b if b & Self::SSE41 != 0 => Self::TIER_SSE41,
            b if b & Self::SSSE3 != 0 => Self::TIER_SSSE3,
            _ => 0,
        };
        out.known |= bits | tier;
        out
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
            if bit == 0 { return; }
            // Masks already include transitive prerequisites.
            for &(_, dependent, implied) in Self::FEATURES {
                if implied & bit != 0 {
                    self.known &= !dependent;
                }
            }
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
        let v2 = Self::TIER_SSE42 | Self::POPCNT | Self::CMPXCHG16B | Self::LAHFSAHF;
        let v3 = v2
            | Self::TIER_AVX2
            | Self::BMI1
            | Self::BMI2
            | Self::F16C
            | Self::FMA
            | Self::LZCNT
            | Self::MOVBE
            | Self::XSAVE;
        let v4 = v3 | Self::AVX512F | Self::AVX512BW | Self::AVX512CD | Self::AVX512DQ | Self::AVX512VL;
        let common = Self::AES | Self::PCLMULQDQ | Self::RDRAND | Self::FSGSBASE | Self::XSAVEOPT;
        let intel = common | Self::ADX | Self::RDSEED;
        let crypto = Self::VPCLMULQDQ | Self::VAES;
        let vector = Self::AVX512VBMI
            | Self::AVX512VBMI2
            | Self::AVX512VNNI
            | Self::AVX512BITALG
            | Self::AVX512VPOPCNTDQ
            | Self::GFNI;
        let zen = intel | Self::SHA | Self::SSE4A | Self::XSAVEC | Self::XSAVES;
        self.known |= match cpu {
            "x86-64-v2" => v2,
            "x86-64-v3" => v3,
            "x86-64-v4" => v4,
            "haswell" => v3 | common,
            "broadwell" | "skylake" | "kabylake" | "coffeelake" | "alderlake" => v3 | intel,
            "skylake-avx512" | "cascadelake" | "cooperlake" => v4 | intel,
            "icelake-client" | "icelake-server" | "tigerlake" | "sapphirerapids" => {
                v4 | intel | vector | crypto | Self::SHA
            }
            "znver1" | "znver2" => v3 | zen,
            "znver3" => v3 | zen | crypto | Self::ERMSB,
            "znver4" | "znver5" => v4 | zen | crypto | Self::ERMSB | vector,
            "native" => return self.enable_native_host(),
            _ => 0,
        };
    }

    /// Returns all enabled rustc feature names (including x86-64 baseline features)
    /// for `CodegenBackend::target_config`.
    pub fn enabled_rustc_feature_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = vec!["fxsr", "sse", "sse2", "x87"];
        for &(name, bit, _) in Self::FEATURES {
            if (self.known & bit) != 0 {
                names.push(name);
            }
        }
        for u in &self.unknown {
            names.push(u.as_str());
        }
        names
    }

    #[inline]
    pub fn has(&self, bit: u64) -> bool {
        (self.known & bit) == bit
    }
    #[inline]
    pub fn has_ssse3(&self) -> bool {
        self.has(Self::SSSE3)
    }
    #[inline]
    pub fn has_sse4_1(&self) -> bool {
        self.has(Self::SSE41)
    }
    #[inline]
    pub fn has_sse4_2(&self) -> bool {
        self.has(Self::SSE42)
    }
    #[inline]
    pub fn allows_avx(&self) -> bool {
        self.has(Self::AVX)
    }
    #[inline]
    pub fn has_avx2(&self) -> bool {
        self.has(Self::AVX2)
    }
    #[inline]
    pub fn has_avx512f(&self) -> bool {
        self.has(Self::AVX512F)
    }
    #[inline]
    pub fn has_avx512bw(&self) -> bool {
        self.has(Self::AVX512BW)
    }
    #[inline]
    pub fn has_avx512vl(&self) -> bool {
        self.has(Self::AVX512VL)
    }
    #[inline]
    pub fn has_aes(&self) -> bool {
        self.has(Self::AES)
    }
    #[inline]
    pub fn has_vaes(&self) -> bool {
        self.has(Self::VAES)
    }
    #[inline]
    pub fn has_pclmulqdq(&self) -> bool {
        self.has(Self::PCLMULQDQ)
    }
    #[inline]
    pub fn has_vpclmulqdq(&self) -> bool {
        self.has(Self::VPCLMULQDQ)
    }
    #[inline]
    pub fn has_f16c(&self) -> bool {
        self.has(Self::F16C)
    }
    #[inline]
    pub fn has_sha(&self) -> bool {
        self.has(Self::SHA)
    }
    #[inline]
    pub fn has_fma(&self) -> bool {
        self.has(Self::FMA)
    }
}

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
    matches!(op, Sha1NextE | Sha1Msg1 | Sha1Msg2 | Sha1Rnds4(_) | Sha256Rnds2 | Sha256Msg1 | Sha256Msg2)
}

/// Exhaustive `op × width × target_features` legality matrix.
pub fn simd_legality(op: kfrc_body::Simd128Op, width_bits: u16, tf: &TargetFeatureSet) -> SimdLegality {
    use kfrc_body::Simd128Op::*;

    let legal_128 = || -> bool {
        match op {
            // Always legal on x86-64 SSE2 baseline (CmpEq64/MinS8/MaxS8/CmpGtU*/CmpLtU*
            // have SSE2 sequences in `encode.rs`).
            BitAnd | BitOr | BitXor | Add8 | Add16 | Add32 | Add64 | Sub8 | Sub16 | Sub32 | MulLo16 | MulHiU16
            | SatSubU8 | SatSubU16 | SatSubS8 | SatSubS16 | Sub64 | CmpEq8 | CmpEq16 | CmpEq32 | CmpEq64 | CmpGtS8
            | CmpGtS16 | CmpGtS32 | CmpLtS8 | CmpLtS16 | CmpLtS32 | CmpGtU8 | CmpGtU16 | CmpGtU32 | CmpLtU8
            | CmpLtU16 | CmpLtU32 | MinU8 | MaxU8 | MinS8 | MaxS8 | Bitmask8 | Bitmask16 | Bitmask32 | Bitmask64
            | PsadBw | PmaddWd | Shl32 | Splat8 | Splat16 | Splat32 | Splat64 | ShrU16Imm(_) | Shl16Imm(_)
            | ShrU32Imm(_) | Shl32Imm(_) | ShrU64Imm(_) | Shl64Imm(_) | PackSsDw | PackSsWb | PackUsWb | Pshufd(_)
            | Pslldq(_) | Psrldq(_) | UnpackLo8 | UnpackLo16 | UnpackHi8 | UnpackHi16 | PunpcklQdq | PunpckhQdq
            | ScalarToVecZero | ExtractLane0 => true,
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
            Sha1NextE | Sha1Msg1 | Sha1Msg2 | Sha1Rnds4(_) | Sha256Rnds2 | Sha256Msg1 | Sha256Msg2 => tf.has_sha(),
            // 256/512-bit only
            PermD | Perm2x128(_) | Insert128(_) | Extract128(_) | ZeroExt128To256 | Broadcast128 => false,
        }
    };

    let legal_256 = || -> bool {
        if !tf.allows_avx() { return false; }
        if !tf.has_avx2() {
            // AVX1-only: integer 256-bit VEX ops (including vpbroadcastb) require AVX2.
            return false;
        }
        match op {
            BitAnd | BitOr | BitXor | Add8 | Add16 | Add32 | Add64 | Sub8 | Sub16 | Sub32 | MulLo16 | MulHiU16
            | SatSubU8 | SatSubU16 | SatSubS8 | SatSubS16 | Sub64 | CmpEq8 | CmpEq16 | CmpEq32 | CmpEq64 | CmpGtS8
            | CmpGtS16 | CmpGtS32 | CmpLtS8 | CmpLtS16 | CmpLtS32 | CmpGtU8 | CmpLtU8 | MinU8 | MaxU8 | MinS8
            | MaxS8 | PmaddUbSw | PmaddWd | PsadBw | Pshufb | Bitmask8 | Splat8 | Palignr(_) | PermD | Perm2x128(_)
            | ShrU16Imm(_) | Shl16Imm(_) | ShrU32Imm(_) | Shl32Imm(_) | ShrU64Imm(_) | Shl64Imm(_) | Pshufd(_)
            | Pslldq(_) | Psrldq(_) | UnpackLo8 | UnpackLo16 | UnpackHi8 | UnpackHi16 | PunpcklQdq | PunpckhQdq
            | ExtractLane0 | Insert128(_) | Extract128(_) | ZeroExt128To256 | Broadcast128 => true,
            // 256-bit VPCLMULQDQ explicitly requires `vpclmulqdq` (NOT implied by avx2+pclmulqdq!).
            Pclmul00 | Pclmul01 | Pclmul10 | Pclmul11 => tf.has_vpclmulqdq(),
            // Not natively encoded at 256-bit in `encode.rs`: must split to 128-bit or reject.
            CmpGtU16 | CmpGtU32 | CmpLtU16 | CmpLtU32 | Bitmask16 | Bitmask32 | Bitmask64 | Shl32 | Splat16 | Splat32
            | Splat64 | Sha1NextE | Sha1Msg1 | Sha1Msg2 | Sha1Rnds4(_)
            | Sha256Rnds2 | Sha256Msg1 | Sha256Msg2 | AesImc | AesEnc | AesEncLast | AesDec | AesDecLast
            | AesKeygenAssist(_) | VcvtPh2Ps | VcvtPs2Ph(_) | PackSsDw | PackSsWb | PackUsWb | PackUsDw
            | ScalarToVecZero => false,
        }
    };

    let legal_512 = || -> bool {
        if !tf.has_avx512f() { return false; }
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
    fn scalar_chunks_cover_each_byte_once_without_crossing_the_end() {
        for cap in [1, 2, 4, 8] {
            for len in 0..=256 {
                let mut pos = 0;
                for (off, n) in super::scalar_chunks(len, cap) {
                    assert_eq!(off, pos);
                    assert!(n.is_power_of_two() && n <= cap);
                    assert!(n == cap || n * 2 > len - pos);
                    pos += n;
                }
                assert_eq!(pos, len);
            }
        }
    }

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
