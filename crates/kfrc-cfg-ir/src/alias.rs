//! O(1) static Rust alias domains and flow-sensitive escape bitsets.
//!
//! Instead of reconstructing alias information from erased byte pointers (LLVM BasicAA)
//! or threading dynamic effect-token chains through a Sea-of-Nodes graph, `kfrc-cfg`
//! encodes borrow-checker provenance directly into a 1-byte `AliasDomain` tag on every
//! instruction, paired with a flow-sensitive per-block escape bitset (`EscapeState`).
//!
//! Soundness properties (addressing kfrc F11/F13/F15/F46/F47/F48):
//! - Escape is flow-sensitive: if a `Local` or `Unique` domain escapes along any
//!   reaching path (including a cold branch), its bit is set in the join block's
//!   `escape_in` mask, immediately promoting it to alias with `SharedUnknown`.
//! - `Frozen` domains are strictly read-only (valid only for `&T` where `T: Freeze`,
//!   never for `!Freeze` / `UnsafeCell` / raw pointers).
//! - Release/AcqRel/SeqCst fences act as explicit block-local ordering barriers in the
//!   linear CFG instruction stream rather than requiring artificial edges to every token.

use std::fmt;

/// Compact 1-byte static Rust alias domain embedded directly in `InstRec`.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct AliasDomain(pub u8);

// Backend v3 S8: compile-time invariant guaranteeing 1-byte AliasDomain (byte-identical to
// Shomvel/rustc `borrowck_facts::AliasDomainTag(u8)` and preserving 16-byte `InstRec`).
const _: () = assert!(std::mem::size_of::<AliasDomain>() == 1);

impl AliasDomain {
    /// Pure value: does not touch memory.
    pub const NONE: Self = Self(0);
    /// First local stack slot domain (`1..=63` encode `Local(0..=62)`).
    const LOCAL_BASE: u8 = 1;
    pub const MAX_TRACKED_LOCALS: u32 = 63;
    /// Unescaped local slot with index >= 63 (still disjoint from Unique/Frozen/Shared).
    pub const LOCAL_OVERFLOW: Self = Self(64);
    /// First unique borrow / fresh heap allocation (`65..=127` encode `Unique(0..=62)`).
    const UNIQUE_BASE: u8 = 65;
    pub const MAX_TRACKED_UNIQUES: u32 = 63;
    /// First frozen shared borrow (`128..=191` encode `Frozen(0..=63)`).
    const FROZEN_BASE: u8 = 128;
    pub const MAX_TRACKED_FROZENS: u32 = 64;
    /// Immutable static rodata / unnamed_addr constant memory.
    pub const READONLY_CONST: Self = Self(192);
    /// Arbitrary / escaped / raw-pointer / interior-mutable memory.
    pub const SHARED_UNKNOWN: Self = Self(255);

    #[inline]
    pub const fn local(slot: u32) -> Self {
        if slot < Self::MAX_TRACKED_LOCALS {
            Self(Self::LOCAL_BASE + slot as u8)
        } else {
            Self::LOCAL_OVERFLOW
        }
    }

    #[inline]
    pub const fn unique(id: u32) -> Self {
        if id < Self::MAX_TRACKED_UNIQUES {
            Self(Self::UNIQUE_BASE + id as u8)
        } else {
            Self::SHARED_UNKNOWN
        }
    }

    #[inline]
    pub const fn frozen(id: u32) -> Self {
        if id < Self::MAX_TRACKED_FROZENS {
            Self(Self::FROZEN_BASE + id as u8)
        } else {
            Self::READONLY_CONST
        }
    }

    #[inline]
    pub const fn is_none(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub const fn local_index(self) -> Option<u8> {
        if self.0 >= Self::LOCAL_BASE && self.0 < Self::LOCAL_OVERFLOW.0 {
            Some(self.0 - Self::LOCAL_BASE)
        } else {
            None
        }
    }

    #[inline]
    pub const fn is_local(self) -> bool {
        self.0 >= Self::LOCAL_BASE && self.0 <= Self::LOCAL_OVERFLOW.0
    }

    #[inline]
    pub const fn unique_index(self) -> Option<u8> {
        if self.0 >= Self::UNIQUE_BASE && self.0 < Self::FROZEN_BASE {
            Some(self.0 - Self::UNIQUE_BASE)
        } else {
            None
        }
    }

    #[inline]
    pub const fn frozen_index(self) -> Option<u8> {
        if self.0 >= Self::FROZEN_BASE && self.0 < Self::READONLY_CONST.0 {
            Some(self.0 - Self::FROZEN_BASE)
        } else {
            None
        }
    }

    #[inline]
    pub const fn is_frozen_or_const(self) -> bool {
        self.0 >= Self::FROZEN_BASE && self.0 <= Self::READONLY_CONST.0
    }

    #[inline]
    pub const fn is_shared_unknown(self) -> bool {
        self.0 == Self::SHARED_UNKNOWN.0
    }

    /// A raw callee access can acquire a concrete address when inlined.
    /// Recover only mutable storage domains, never a new freeze guarantee.
    /// The address domain must come from `value_ptr_alias`, not a Load's tag.
    #[inline]
    pub const fn through(self, address: Self) -> Self {
        if !self.is_none() && !self.is_shared_unknown() {
            self
        } else if address.is_local() || address.unique_index().is_some() {
            address
        } else {
            Self::SHARED_UNKNOWN
        }
    }

    /// Returns whether this domain has escaped (either mutably or read-only) under `escape`.
    /// Conservative for store elimination (DSE) and slot liveness: a read-only escaped local
    /// must still preserve prior stores visible to readers.
    #[inline]
    pub const fn is_escaped(self, escape: EscapeState) -> bool {
        if let Some(idx) = self.local_index() {
            ((escape.locals | escape.ro_locals) & (1u64 << idx)) != 0
        } else if self.0 == Self::LOCAL_OVERFLOW.0 {
            escape.local_overflow
        } else if let Some(idx) = self.unique_index() {
            (escape.uniques & (1u64 << idx)) != 0
        } else {
            self.is_shared_unknown()
        }
    }

    /// Returns whether a mutable or unknown alias to this domain has escaped (`rust-semantics.md` §B1).
    /// A `Local(k)` that only escaped via immutable `&T` (`T: Freeze`) is in `ro_locals` and NOT
    /// in `locals`, so external `SHARED_UNKNOWN` writes cannot clobber loads from `Local(k)`.
    #[inline]
    pub const fn is_mut_escaped(self, escape: EscapeState) -> bool {
        if let Some(idx) = self.local_index() {
            (escape.locals & (1u64 << idx)) != 0
        } else if self.0 == Self::LOCAL_OVERFLOW.0 {
            escape.local_overflow
        } else if let Some(idx) = self.unique_index() {
            (escape.uniques & (1u64 << idx)) != 0
        } else {
            self.is_shared_unknown()
        }
    }
}

impl fmt::Debug for AliasDomain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for AliasDomain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_none() {
            f.write_str("none")
        } else if let Some(i) = self.local_index() {
            write!(f, "local({i})")
        } else if self.0 == Self::LOCAL_OVERFLOW.0 {
            f.write_str("local(*)")
        } else if let Some(i) = self.unique_index() {
            write!(f, "unique({i})")
        } else if self.0 >= Self::FROZEN_BASE && self.0 < Self::READONLY_CONST.0 {
            write!(f, "frozen({})", self.0 - Self::FROZEN_BASE)
        } else if self.0 == Self::READONLY_CONST.0 {
            f.write_str("const")
        } else {
            f.write_str("shared")
        }
    }
}

/// Flow-sensitive escape bitset tracked per basic block.
///
/// Join is bitwise OR (`merge`), forming a finite monotone lattice of height <= 127.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct EscapeState {
    /// Bit `i` is set if `Local(i)` has escaped mutably or to an unknown/non-Freeze alias.
    pub locals: u64,
    /// Bit `i` is set if `Local(i)` has escaped ONLY via immutable `&T` (`T: Freeze`, `ReadOnlyEscaped`).
    pub ro_locals: u64,
    /// Bit `i` is set if `Unique(i)` has escaped on some reaching path.
    pub uniques: u64,
    /// True if any overflow local slot (`>= 63`) has escaped.
    pub local_overflow: bool,
}

impl EscapeState {
    pub const EMPTY: Self = Self {
        locals: 0,
        ro_locals: 0,
        uniques: 0,
        local_overflow: false,
    };

    #[inline]
    pub const fn mark_escaped(&mut self, domain: AliasDomain) {
        if let Some(i) = domain.local_index() {
            self.locals |= 1u64 << i;
        } else if domain.0 == AliasDomain::LOCAL_OVERFLOW.0 {
            self.local_overflow = true;
        } else if let Some(i) = domain.unique_index() {
            self.uniques |= 1u64 << i;
        }
    }

    /// Record a read-only (`&T` where `T: Freeze`) escape of `Local(i)` (`rust-semantics.md` §B1):
    /// blocks DSE from deleting writes visible to readers, while allowing LoadElim & LICM
    /// to know external writes cannot mutate `Local(i)`.
    #[inline]
    pub const fn mark_ro_escaped(&mut self, domain: AliasDomain) {
        if let Some(i) = domain.local_index() {
            self.ro_locals |= 1u64 << i;
        } else if domain.0 == AliasDomain::LOCAL_OVERFLOW.0 {
            self.local_overflow = true;
        } else if let Some(i) = domain.unique_index() {
            self.uniques |= 1u64 << i;
        }
    }

    #[inline]
    pub const fn merge(self, other: Self) -> Self {
        Self {
            locals: self.locals | other.locals,
            ro_locals: self.ro_locals | other.ro_locals,
            uniques: self.uniques | other.uniques,
            local_overflow: self.local_overflow || other.local_overflow,
        }
    }
}

/// O(1) alias query under the current flow-sensitive escape state.
///
/// Returns `false` only when Rust's ownership/borrowing rules guarantee the two
/// accesses refer to disjoint memory (or at least one is pure).
#[inline]
pub const fn may_alias(a: AliasDomain, b: AliasDomain, escape: EscapeState) -> bool {
    if a.is_none() || b.is_none() {
        return false;
    }
    // Same exact domain always aliases (unless pure, already filtered).
    if a.0 == b.0 {
        return true;
    }
    let a_esc = a.is_escaped(escape);
    let b_esc = b.is_escaped(escape);

    // Unescaped locals only alias themselves (already handled by `a.0 == b.0`).
    if a.is_local() && !a_esc {
        return false;
    }
    if b.is_local() && !b_esc {
        return false;
    }

    // Unescaped Unique borrows are mutually disjoint from all other domains,
    // including Frozen borrows and SharedUnknown.
    if a.unique_index().is_some() && !a_esc {
        return false;
    }
    if b.unique_index().is_some() && !b_esc {
        return false;
    }

    // Frozen/Const domains can alias each other or SharedUnknown for reads,
    // never unescaped Local or unescaped Unique (already ruled out above).
    true
}

/// Returns `true` if a store to `writer` can clobber a load from `reader`.
#[inline]
pub const fn write_may_clobber_read(
    writer: AliasDomain,
    reader: AliasDomain,
    escape: EscapeState,
) -> bool {
    if writer.is_none() || reader.is_none() {
        return false;
    }
    // Read-only domains can never be legally written through any valid alias.
    if reader.is_frozen_or_const() || writer.is_frozen_or_const() {
        return false;
    }
    if writer.0 == reader.0 {
        return true;
    }
    // B1 (`ReadOnlyEscaped`): a `Local(k)` that only escaped via `&T` (`T: Freeze`) has
    // no escaped mutable alias, so no distinct writer (including `SHARED_UNKNOWN`) can clobber it!
    if reader.is_local() && !reader.is_mut_escaped(escape) {
        return false;
    }
    may_alias(writer, reader, escape)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unescaped_locals_and_uniques_never_alias_each_other_or_shared() {
        let esc = EscapeState::EMPTY;
        let l0 = AliasDomain::local(0);
        let l1 = AliasDomain::local(1);
        let u0 = AliasDomain::unique(0);
        let u1 = AliasDomain::unique(1);
        let f0 = AliasDomain::frozen(0);
        let unk = AliasDomain::SHARED_UNKNOWN;

        assert!(may_alias(l0, l0, esc));
        assert!(!may_alias(l0, l1, esc));
        assert!(!may_alias(l0, u0, esc));
        assert!(!may_alias(l0, unk, esc));
        assert!(!may_alias(u0, u1, esc));
        assert!(!may_alias(u0, f0, esc));
        assert!(!may_alias(u0, unk, esc));
        assert!(!write_may_clobber_read(unk, f0, esc));
    }

    #[test]
    fn flow_sensitive_escape_promotes_domain_to_alias_shared() {
        let mut esc = EscapeState::EMPTY;
        let l0 = AliasDomain::local(0);
        let u0 = AliasDomain::unique(0);
        let unk = AliasDomain::SHARED_UNKNOWN;

        assert!(!may_alias(l0, unk, esc));
        esc.mark_escaped(l0);
        assert!(may_alias(l0, unk, esc));
        // Escaping l0 does not make u0 alias l0!
        assert!(!may_alias(l0, u0, esc));
        esc.mark_escaped(u0);
        assert!(may_alias(l0, u0, esc));
        assert!(may_alias(u0, unk, esc));
    }
}
