//! Five-dimensional reduced-product Rust semantic facts (`SemanticVal` / `SemanticFacts`).
//!
//! Unifies bitwise `KnownBits`, unsigned range `[umin, umax]`, signed range `[smin, smax]`,
//! enum `variant_mask` + small excluded niche bitmap (`excluded_small`), and pointer/reference
//! provenance (`non_null`, `align_log2`, `deref_bytes`) into a single finite-height lattice
//! with an O(1) reduction closure (`normalize`).

use kfrc_cfg_ir::eval::low_mask;
use kfrc_body::{BinaryOp, ScalarValidRange, TypeShape};

/// Decide a predicate only if every pair from the inclusive input
/// intervals agrees. Equality needs singleton or disjoint intervals.
#[inline]
pub(crate) fn compare_ranges<T: Ord + Copy>(
    op: BinaryOp, (lo, hi): (T, T), (bl, bh): (T, T),
) -> Option<bool> {
    let (yes, no) = match op {
        BinaryOp::Lt => (hi < bl, lo >= bh),
        BinaryOp::Ge => (lo >= bh, hi < bl),
        BinaryOp::Le => (hi <= bl, lo > bh),
        BinaryOp::Gt => (lo > bh, hi <= bl),
        BinaryOp::Eq => (lo == hi && lo == bl && bl == bh, hi < bl || bh < lo),
        BinaryOp::Ne => (hi < bl || bh < lo, lo == hi && lo == bl && bl == bh),
        _ => return None,
    };
    (yes || no).then_some(yes)
}

/// Bounds of a signed 1..=64-bit integer. Avoid overflowing at 64 bits.
#[inline]
pub(crate) const fn signed_limits(bits: u8) -> (i64, i64) {
    let shift = 64 - bits;
    (i64::MIN >> shift, i64::MAX >> shift)
}

/// Unified Rust semantic product lattice element for one SSA value.
///
/// Order: `Top` (unvisited/optimistic) ⊑ `Known(facts)` ⊑ `Bottom` (overdefined).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SemanticVal {
    /// Optimistic unvisited value (no executable path has defined it yet).
    Top,
    /// Five-dimensional reduced product of Rust semantic facts.
    Known(SemanticFacts),
    /// Overdefined (no usable constraints).
    Bottom,
}

/// Five-dimensional Rust semantic facts for one SSA value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SemanticFacts {
    /// Dimension 1: Bitwise known-zero / known-one masks (`1` bit = proven 0 / proven 1).
    pub known_zero: u64,
    pub known_one: u64,
    /// Dimension 2: Unsigned inclusive range `[umin, umax]`.
    pub umin: u64,
    pub umax: u64,
    /// Dimension 3: Signed inclusive range `[smin, smax]` (natively models `Ordering` `[-1, 1]`,
    /// `BinaryOp::Cmp`, and signed `i8..=i64` enums without losing wrap-around information).
    pub smin: i64,
    pub smax: i64,
    /// Dimension 4: Active enum variant bitmask (`0` = unknown/non-enum; bit `v` = variant `v` reachable)
    /// and excluded small values bitmap (`bit k` for `k in 0..8` = value `k` is provably impossible).
    pub variant_mask: u64,
    pub excluded_small: u8,
    /// Dimension 5: Pointer / reference provenance.
    pub non_null: bool,
    /// Guaranteed alignment `2^align_log2` bytes (`0` = 1-byte aligned / unknown).
    pub align_log2: u8,
    /// Guaranteed dereferenceable prefix in bytes (`0` = unknown).
    pub deref_bytes: u32,
}

impl Default for SemanticFacts {
    #[inline]
    fn default() -> Self {
        Self::UNCONSTRAINED
    }
}

impl SemanticFacts {
    pub const UNCONSTRAINED: Self = Self {
        known_zero: 0,
        known_one: 0,
        umin: 0,
        umax: u64::MAX,
        smin: i64::MIN,
        smax: i64::MAX,
        variant_mask: 0,
        excluded_small: 0,
        non_null: false,
        align_log2: 0,
        deref_bytes: 0,
    };

    /// Exact 64-bit constant.
    #[inline]
    pub const fn constant(v: u64) -> Self {
        let excluded_small = if v < 8 { !(1u8 << (v as u8)) } else { 0xFF };
        let align_log2 = if v == 0 {
            0
        } else {
            let tz = v.trailing_zeros();
            if tz > 12 { 12 } else { tz as u8 }
        };
        Self {
            known_zero: !v,
            known_one: v,
            umin: v,
            umax: v,
            smin: v as i64,
            smax: v as i64,
            variant_mask: 0,
            excluded_small,
            non_null: v != 0,
            align_log2,
            deref_bytes: 0,
        }
    }

    /// Unsigned closed interval `[umin, umax]` normalized across all 5 dimensions.
    #[inline]
    pub const fn unsigned_range(umin: u64, umax: u64) -> Self {
        let mut f = Self::UNCONSTRAINED;
        f.umin = umin;
        f.umax = umax;
        f.normalize()
    }

    /// Signed closed interval `[smin, smax]` (e.g., `Ordering` `[-1, 1]`) normalized across dimensions.
    #[inline]
    pub const fn signed_range(smin: i64, smax: i64, bits: u8) -> Self {
        let mut f = Self::UNCONSTRAINED;
        f.smin = smin;
        f.smax = smax;
        if bits < 64 {
            let mask = (1u64 << bits) - 1;
            f.known_zero = !mask;
            f.umax = mask;
        }
        // Mark any small values `k in 0..8` outside `[smin, smax]` as excluded!
        if smin <= smax {
            let mut excl = 0u8;
            let mut k = 0i64;
            while k < 8 {
                if k < smin || k > smax {
                    excl |= 1u8 << (k as u8);
                }
                k += 1;
            }
            f.excluded_small = excl;
        }
        f.normalize()
    }

    /// `BinaryOp::Cmp` / `core::cmp::Ordering` exact semantics (`{-1, 0, 1}` in `i8` = `{255, 0, 1}`).
    #[inline]
    pub const fn ordering() -> Self {
        Self::signed_range(-1, 1, 8)
    }

    /// Build `SemanticFacts` from a Rust `ScalarValidRange` (both normal `start <= end` and
    /// wrap-around `start > end`, such as `Ordering` `255..=1` or `NonZeroI8` `1..=255`).
    ///
    /// When `is_signed_ty` is `true` (e.g. `NonZeroI8`/`NonZeroI32` or `#[repr(i8)]` enums),
    /// a sub-64-bit range straddling the sign bit (`end >= 1 << (bits - 1)`) keeps the full
    /// signed range `[-(1<<(bits-1)), (1<<(bits-1))-1]` so `normalize()` never falsely infers
    /// non-negativity from raw unsigned bit-pattern bounds.
    #[inline]
    pub fn from_valid_range_typed(vr: ScalarValidRange, is_signed_ty: bool) -> Self {
        let bits = vr.bits();
        let width_mask = low_mask(bits);
        let mut f = Self::UNCONSTRAINED;
        f.known_zero = !width_mask;
        f.umax = width_mask;

        if vr.start() <= vr.end() {
            f.umin = vr.start() as u64;
            f.umax = (vr.end() as u64) & width_mask;
            if f.umin > f.umax {
                f.umin = 0;
                f.umax = width_mask;
            }
            if is_signed_ty && bits > 0 && bits < 64 {
                let sign_bit = 1u128 << (bits - 1);
                let shift = 64 - bits;
                if vr.end() < sign_bit {
                    // Strictly non-negative even under signed interpretation.
                    f.smin = vr.start() as i64;
                    f.smax = vr.end() as i64;
                } else if vr.start() >= sign_bit {
                    // Strictly negative under signed interpretation.
                    f.smin = ((vr.start() as u64) << shift) as i64 >> shift;
                    f.smax = ((vr.end() as u64) << shift) as i64 >> shift;
                } else {
                    // Straddles the sign bit (e.g. `NonZeroI8` `1..=255`): preserve full signed
                    // bounds so `normalize()` never overwrites `smin` with unsigned `umin`!
                    f.smin = -(1i64 << (bits - 1));
                    f.smax = (1i64 << (bits - 1)) - 1;
                }
            }
        } else if bits <= 64 {
            // Wrap-around valid range `[start..=width_mask] U [0..=end]`:
            // In signed view (sign-extending `start` from `bits`), if `start` is negative and
            // `end` is non-negative, the valid set is a single contiguous signed interval `[smin, smax]`!
            let shift = 64 - bits;
            let s_start = ((vr.start() as u64) << shift) as i64 >> shift;
            let s_end = ((vr.end() as u64) << shift) as i64 >> shift;
            if s_start <= s_end {
                f.smin = s_start;
                f.smax = s_end;
            } else if is_signed_ty && bits > 0 && bits < 64 {
                f.smin = -(1i64 << (bits - 1));
                f.smax = (1i64 << (bits - 1)) - 1;
            }
            // Mark excluded small constants `k in 0..8` strictly in `(end, start)`.
            let mut excl = 0u8;
            let mut k = 0u128;
            while k < 8 {
                if k > vr.end() && k < vr.start() {
                    excl |= 1u8 << (k as u8);
                }
                k += 1;
            }
            f.excluded_small = excl;
        }
        f.normalize()
    }

    /// Build `SemanticFacts` from a Rust `ScalarValidRange` (default unsigned-or-wraparound view).
    #[inline]
    pub fn from_valid_range(vr: ScalarValidRange) -> Self {
        Self::from_valid_range_typed(vr, false)
    }

    /// Active enum variant singleton fact.
    #[inline]
    pub const fn variant(v: u32) -> Self {
        let mut f = Self::UNCONSTRAINED;
        f.variant_mask = if v < 64 { 1u64 << v } else { u64::MAX };
        f
    }

    /// If exactly one enum variant bit is set, returns that active variant index.
    #[inline]
    pub const fn as_single_variant(self) -> Option<u32> {
        if self.variant_mask.is_power_of_two() {
            Some(self.variant_mask.trailing_zeros())
        } else {
            None
        }
    }

    /// Extract signed inclusive bounds `[smin, smax]` at integer width `bits` (`1..=64`),
    /// properly sign-extending exact constants stored in zero-extended form.
    #[inline]
    pub const fn signed_bounds(self, bits: u8) -> (i64, i64) {
        if bits == 0 || bits > 64 {
            return (i64::MIN, i64::MAX);
        }
        let shift = 64 - bits;
        if let Some(c) = self.as_const() {
            let sc = ((c << shift) as i64) >> shift;
            return (sc, sc);
        }
        let (ty_min, ty_max) = signed_limits(bits);
        let lo = if self.smin > ty_min { self.smin } else { ty_min };
        let hi = if self.smax < ty_max { self.smax } else { ty_max };
        if lo <= hi { (lo, hi) } else { (ty_min, ty_max) }
    }

    /// Lightweight projection to `kfrc_cfg_ir::ir::ValueFact` for IR side-column & x64 backend.
    ///
    /// L19: Only emits `ValueFact::UnsignedRange` when `allow_unsigned_range` is `true`
    /// (unsigned scalar types / pointers), because narrow signed integers sign-extend in 64-bit regs.
    #[inline]
    pub const fn to_value_fact(self, allow_unsigned_range: bool) -> kfrc_cfg_ir::ir::ValueFact {
        if let Some(c) = self.as_const() {
            return kfrc_cfg_ir::ir::ValueFact::Const(c);
        }
        if let Some(v) = self.as_single_variant() {
            return kfrc_cfg_ir::ir::ValueFact::KnownVariant(v);
        }
        if allow_unsigned_range && (self.umin > 0 || self.umax < u64::MAX) {
            return kfrc_cfg_ir::ir::ValueFact::UnsignedRange {
                min: self.umin,
                max: self.umax,
            };
        }
        if self.non_null {
            return kfrc_cfg_ir::ir::ValueFact::NonNull;
        }
        kfrc_cfg_ir::ir::ValueFact::Unknown
    }

    /// Reference / non-null pointer facts (`&T`, `&mut T`, `Box<T>`).
    #[inline]
    pub const fn non_null_ref(align: u64, deref_bytes: u32) -> Self {
        let align_log2 = if align.is_power_of_two() && align > 1 {
            let tz = align.trailing_zeros();
            if tz > 12 { 12 } else { tz as u8 }
        } else {
            0
        };
        let mut f = Self::UNCONSTRAINED;
        f.non_null = true;
        f.align_log2 = align_log2;
        f.deref_bytes = deref_bytes;
        f.normalize()
    }

    /// O(1) reduced-product closure (`normalize`): cross-propagates facts across all 5 dimensions.
    #[inline]
    pub const fn normalize(mut self) -> Self {
        // Guard against inconsistent bitmasks (never fabricate contradictory facts).
        if (self.known_zero & self.known_one) != 0 {
            return Self::UNCONSTRAINED;
        }

        // 4. Alignment -> KnownBits low zeros.
        if self.align_log2 > 0 {
            let shift = if self.align_log2 > 12 {
                12
            } else {
                self.align_log2
            };
            let align_mask = (1u64 << shift) - 1;
            if (self.known_one & align_mask) == 0 {
                self.known_zero |= align_mask;
            }
        }

        // 1. KnownBits <-> Unsigned range.
        let kb_min = self.known_one;
        let kb_max = !self.known_zero;
        if kb_min > self.umin && kb_min <= self.umax {
            self.umin = kb_min;
        }
        if kb_max < self.umax && kb_max >= self.umin {
            self.umax = kb_max;
        }
        if self.umin > self.umax {
            self.umin = kb_min;
            self.umax = kb_max;
        }

        // Derive common leading prefix bits from `[umin, umax]`.
        if self.umin == self.umax {
            let c = self.umin;
            self.known_zero = !c;
            self.known_one = c;
            self.smin = c as i64;
            self.smax = c as i64;
            self.non_null = c != 0;
            self.excluded_small = if c < 8 { !(1u8 << (c as u8)) } else { 0xFF };
            return self;
        } else if (self.known_zero | self.known_one) == u64::MAX {
            let c = self.known_one;
            self.umin = c;
            self.umax = c;
            self.smin = c as i64;
            self.smax = c as i64;
            self.non_null = c != 0;
            self.excluded_small = if c < 8 { !(1u8 << (c as u8)) } else { 0xFF };
            return self;
        } else if self.umax < u64::MAX {
            let common = (self.umin ^ self.umax).leading_zeros();
            if common > 0 && common < 64 {
                let prefix_mask = !((1u64 << (64 - common)) - 1);
                let new_z = (!self.umax) & prefix_mask;
                let new_o = self.umin & prefix_mask;
                if ((self.known_zero | new_z) & (self.known_one | new_o)) == 0 {
                    self.known_zero |= new_z;
                    self.known_one |= new_o;
                }
            }
        }

        // 2. Signed <-> Unsigned synchronization.
        if self.smin >= 0 && self.smin <= self.smax {
            let su_min = self.smin as u64;
            let su_max = self.smax as u64;
            if su_min > self.umin && su_min <= self.umax {
                self.umin = su_min;
            }
            if su_max < self.umax && su_max >= self.umin {
                self.umax = su_max;
            }
        }
        if self.umax <= i64::MAX as u64
            && ((self.smin == i64::MIN && self.smax == i64::MAX) || self.smin >= 0)
        {
            let us_min = self.umin as i64;
            let us_max = self.umax as i64;
            if us_min > self.smin && us_min <= self.smax {
                self.smin = us_min;
            }
            if us_max < self.smax && us_max >= self.smin {
                self.smax = us_max;
            }
        }

        // 3. Niche / excluded_small <-> NonNull & range.
        if self.umin >= 1 || self.known_one != 0 {
            self.non_null = true;
        }
        if self.non_null {
            self.excluded_small |= 1;
            if self.umin == 0 && self.umax >= 1 {
                self.umin = 1;
            }
        }
        if (self.excluded_small & 1) != 0 {
            self.non_null = true;
        }
        // Populate `excluded_small` from `[umin, umax]` and `[smin, smax]`.
        let mut k = 0u64;
        while k < 8 {
            if k < self.umin || k > self.umax {
                self.excluded_small |= 1u8 << (k as u8);
            } else if self.smin <= self.smax {
                let ki = k as i64;
                if ki < self.smin || ki > self.smax {
                    self.excluded_small |= 1u8 << (k as u8);
                }
            }
            k += 1;
        }
        // Advance `umin` past excluded small values if contiguous from `umin`.
        while self.umin < 8
            && self.umin < self.umax
            && (self.excluded_small & (1u8 << (self.umin as u8))) != 0
        {
            self.umin += 1;
        }

        self
    }

    /// Exact constant if all bits determined or `umin == umax`.
    #[inline]
    pub const fn as_const(self) -> Option<u64> {
        if self.umin == self.umax {
            Some(self.umin)
        } else if (self.known_zero | self.known_one) == u64::MAX {
            Some(self.known_one)
        } else {
            None
        }
    }

    /// True if `self` proves `val != k`.
    #[inline]
    pub const fn excludes_const(self, k: u64) -> bool {
        if k < self.umin || k > self.umax {
            return true;
        }
        if (k & self.known_zero) != 0 || ((!k) & self.known_one) != 0 {
            return true;
        }
        if k < 8 && (self.excluded_small & (1u8 << (k as u8))) != 0 {
            return true;
        }
        if self.smin <= self.smax && self.smin >= -128 && self.smax <= 127 && k < 128 {
            let ki = k as i64;
            if ki < self.smin || ki > self.smax {
                return true;
            }
        }
        false
    }

    /// True if `val & mask == val` (every bit outside `mask` is already proven 0).
    #[inline]
    pub const fn is_mask_redundant(self, mask: u64) -> bool {
        (!mask & !self.known_zero) == 0
    }

    /// True if this value is proven to be a valid `Ordering` (`{-1, 0, 1}` / `excluded_small` excludes `2`).
    #[inline]
    pub const fn is_ordering_non_none(self) -> bool {
        (self.excluded_small & (1u8 << 2)) != 0 || (self.smin >= -1 && self.smax <= 1)
    }

    /// Self-consistency assertion (`verify.rs` / `KFRC_VERIFY=1` defense §6.2).
    #[inline]
    pub const fn is_consistent(self) -> bool {
        (self.known_zero & self.known_one) == 0
            && self.umin <= self.umax
            && self.smin <= self.smax
    }

    /// Self-consistency check with IR type (Floats must never carry integer range / NonNull facts).
    #[inline]
    pub fn is_consistent_for_shape(self, shape: &TypeShape) -> bool {
        if !self.is_consistent() {
            return false;
        }
        if matches!(shape, TypeShape::Float { .. }) {
            return self.known_zero == 0
                && self.known_one == 0
                && self.umin == 0
                && self.umax == u64::MAX
                && !self.non_null
                && self.excluded_small == 0;
        }
        true
    }

    /// Monotone join (`⊔`) at CFG merge points.
    #[inline]
    pub const fn join(self, other: Self) -> Self {
        let vm = if self.variant_mask != 0 && other.variant_mask != 0 {
            self.variant_mask | other.variant_mask
        } else {
            0
        };
        let umin = if self.umin < other.umin {
            self.umin
        } else {
            other.umin
        };
        let umax = if self.umax > other.umax {
            self.umax
        } else {
            other.umax
        };
        let smin = if self.smin < other.smin {
            self.smin
        } else {
            other.smin
        };
        let smax = if self.smax > other.smax {
            self.smax
        } else {
            other.smax
        };
        let align_log2 = if self.align_log2 < other.align_log2 {
            self.align_log2
        } else {
            other.align_log2
        };
        let deref_bytes = if self.deref_bytes < other.deref_bytes {
            self.deref_bytes
        } else {
            other.deref_bytes
        };
        Self {
            known_zero: self.known_zero & other.known_zero,
            known_one: self.known_one & other.known_one,
            umin,
            umax,
            smin,
            smax,
            variant_mask: vm,
            excluded_small: self.excluded_small & other.excluded_small,
            non_null: self.non_null && other.non_null,
            align_log2,
            deref_bytes,
        }
        .normalize()
    }

    /// Monotone meet (`⊓`) for combining branch/Assume refinements with type validity facts.
    /// Returns `None` if the conjunction is unsatisfiable (provably dead branch!).
    #[inline]
    pub const fn meet(self, other: Self) -> Option<Self> {
        let kz = self.known_zero | other.known_zero;
        let ko = self.known_one | other.known_one;
        if (kz & ko) != 0 {
            return None;
        }
        let umin = if self.umin > other.umin {
            self.umin
        } else {
            other.umin
        };
        let umax = if self.umax < other.umax {
            self.umax
        } else {
            other.umax
        };
        if umin > umax {
            return None;
        }
        let smin = if self.smin > other.smin {
            self.smin
        } else {
            other.smin
        };
        let smax = if self.smax < other.smax {
            self.smax
        } else {
            other.smax
        };
        if smin > smax {
            return None;
        }
        let vm = match (self.variant_mask, other.variant_mask) {
            (0, x) | (x, 0) => x,
            (a, b) => {
                let inter = a & b;
                if inter == 0 {
                    return None;
                }
                inter
            }
        };
        let align_log2 = if self.align_log2 > other.align_log2 {
            self.align_log2
        } else {
            other.align_log2
        };
        let deref_bytes = if self.deref_bytes > other.deref_bytes {
            self.deref_bytes
        } else {
            other.deref_bytes
        };
        let res = Self {
            known_zero: kz,
            known_one: ko,
            umin,
            umax,
            smin,
            smax,
            variant_mask: vm,
            excluded_small: self.excluded_small | other.excluded_small,
            non_null: self.non_null || other.non_null,
            align_log2,
            deref_bytes,
        }
        .normalize();
        if let Some(c) = res.as_const()
            && ((c < 8 && (res.excluded_small & (1u8 << (c as u8))) != 0)
                || (res.non_null && c == 0))
        {
            return None;
        }
        Some(res)
    }

    /// Validity-bounded widening for loop-header `BlockParam`s: widens unstable range and bitmask
    /// dimensions directly to at least `type_bound` in a single step while preserving strict
    /// lattice monotonicity (`self.join(new_val) ⊑ result`).
    #[inline]
    pub const fn widen(self, new_val: Self, type_bound: Self) -> Self {
        let mut out = self.join(new_val);
        let range_grew = new_val.umin < self.umin
            || new_val.umax > self.umax
            || new_val.smin < self.smin
            || new_val.smax > self.smax;
        if new_val.umin < self.umin && type_bound.umin < out.umin {
            out.umin = type_bound.umin;
        }
        if new_val.umax > self.umax && type_bound.umax > out.umax {
            out.umax = type_bound.umax;
        }
        if new_val.smin < self.smin && type_bound.smin < out.smin {
            out.smin = type_bound.smin;
        }
        if new_val.smax > self.smax && type_bound.smax > out.smax {
            out.smax = type_bound.smax;
        }
        if range_grew {
            out.non_null &= type_bound.non_null;
        }
        if range_grew || (self.known_zero & new_val.known_zero) != self.known_zero {
            let shared_zero = self.known_zero & new_val.known_zero;
            let low_shift = shared_zero.trailing_ones();
            let low_stable_zeros = if low_shift >= 12 {
                (1u64 << 12) - 1
            } else {
                (1u64 << low_shift) - 1
            };
            out.known_zero = shared_zero & (type_bound.known_zero | low_stable_zeros);
        }
        if range_grew || (self.known_one & new_val.known_one) != self.known_one {
            out.known_one &= type_bound.known_one;
        }
        if range_grew || (self.excluded_small & new_val.excluded_small) != self.excluded_small {
            out.excluded_small &= type_bound.excluded_small;
        }
        out.normalize()
    }
}

impl SemanticVal {
    #[inline]
    pub const fn from_facts(f: SemanticFacts) -> Self {
        let f = f.normalize();
        if f.known_zero == 0
            && f.known_one == 0
            && f.umin == 0
            && f.umax == u64::MAX
            && f.smin == i64::MIN
            && f.smax == i64::MAX
            && (f.variant_mask == 0 || f.variant_mask == u64::MAX)
            && f.excluded_small == 0
            && !f.non_null
            && f.align_log2 == 0
            && f.deref_bytes == 0
        {
            Self::Bottom
        } else {
            Self::Known(f)
        }
    }

    #[inline]
    pub const fn constant(v: u64) -> Self {
        Self::Known(SemanticFacts::constant(v))
    }

    #[inline]
    pub const fn variant(v: u32) -> Self {
        Self::Known(SemanticFacts::variant(v))
    }

    #[inline]
    pub const fn range(umin: u64, umax: u64) -> Self {
        Self::from_facts(SemanticFacts::unsigned_range(umin, umax))
    }

    #[inline]
    pub const fn signed_range(smin: i64, smax: i64, bits: u8) -> Self {
        Self::from_facts(SemanticFacts::signed_range(smin, smax, bits))
    }

    #[inline]
    pub const fn ordering() -> Self {
        Self::Known(SemanticFacts::ordering())
    }

    #[inline]
    pub const fn non_null() -> Self {
        Self::Known(SemanticFacts::non_null_ref(1, 0))
    }

    #[inline]
    pub const fn non_null_ref(align: u64, deref_bytes: u32) -> Self {
        Self::Known(SemanticFacts::non_null_ref(align, deref_bytes))
    }

    #[inline]
    pub const fn facts(self) -> SemanticFacts {
        match self {
            Self::Known(f) => f,
            Self::Top | Self::Bottom => SemanticFacts::UNCONSTRAINED,
        }
    }

    #[inline]
    pub const fn as_const(self) -> Option<u64> {
        match self {
            Self::Known(f) => f.as_const(),
            _ => None,
        }
    }

    #[inline]
    pub const fn as_single_variant(self) -> Option<u32> {
        match self {
            Self::Known(f) => f.as_single_variant(),
            _ => None,
        }
    }

    #[inline]
    pub const fn is_non_null(self) -> bool {
        match self {
            Self::Known(f) => f.non_null || f.umin >= 1,
            _ => false,
        }
    }

    #[inline]
    pub const fn to_value_fact(self, allow_unsigned_range: bool) -> kfrc_cfg_ir::ir::ValueFact {
        match self {
            Self::Known(f) => f.to_value_fact(allow_unsigned_range),
            Self::Top | Self::Bottom => kfrc_cfg_ir::ir::ValueFact::Unknown,
        }
    }

    /// Monotone meet (`⊓`), falling back to `self` on unsatisfiable contradictions.
    #[inline]
    pub const fn meet(self, other: Self) -> Self {
        match (self, other) {
            (Self::Top, x) | (x, Self::Top) => x,
            (Self::Bottom, x) | (x, Self::Bottom) => x,
            (Self::Known(a), Self::Known(b)) => match a.meet(b) {
                Some(m) => Self::from_facts(m),
                None => Self::Known(a),
            },
        }
    }

    /// Validity-bounded widening for loop-header `BlockParam`s and converging fixpoint values.
    /// Strictly monotone: `self ⊑ result` and `incoming ⊑ result`.
    #[inline]
    pub const fn widen(self, incoming: Self, type_bound: Option<SemanticFacts>) -> Self {
        match (self, incoming) {
            (Self::Top, x) | (x, Self::Top) => x,
            (Self::Bottom, _) | (_, Self::Bottom) => Self::Bottom,
            (Self::Known(a), Self::Known(b)) => {
                let tb = match type_bound {
                    Some(t) => t,
                    None => SemanticFacts::UNCONSTRAINED,
                };
                Self::from_facts(a.widen(b, tb))
            }
        }
    }

    #[inline]
    pub const fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Top, x) | (x, Self::Top) => x,
            (Self::Bottom, _) | (_, Self::Bottom) => Self::Bottom,
            (Self::Known(a), Self::Known(b)) => Self::from_facts(a.join(b)),
        }
    }
}

#[test]
fn interval_comparison_agrees_with_every_endpoint_and_interior_pair() {
    use BinaryOp::*;
    for op in [Lt, Le, Gt, Ge, Eq, Ne] {
        for lo in -3..=3 {
            for hi in lo..=3 {
                for bl in -3..=3 {
                    for bh in bl..=3 {
                        let expected = op.compare(lo, bl);
                        let known = (lo..=hi).all(|x| (bl..=bh).all(|y| op.compare(x, y) == expected));
                        assert_eq!(compare_ranges(op, (lo, hi), (bl, bh)), expected.filter(|_| known));
                    }
                }
            }
        }
    }
}
