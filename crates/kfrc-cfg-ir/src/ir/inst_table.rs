//! Side-column semantic facts and instruction table definitions (16B `InstRec` + `tys` + `facts` SoA).

use kfrc_body::TyId;

use super::{InstRec, ValueId};

// Backend v3 S8: compile-time invariant guaranteeing 16-byte `InstRec` cache-line density.
const _: () = assert!(std::mem::size_of::<InstRec>() == 16);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ValueFact {
    #[default]
    Unknown,
    /// Exact constant scalar bits.
    Const(u64),
    /// Unsigned inclusive integer range `[min, max]`.
    UnsignedRange { min: u64, max: u64 },
    /// Enum value is statically known to hold this active variant index.
    KnownVariant(u32),
    /// Pointer or reference is proven non-null.
    NonNull,
}

impl ValueFact {
    /// A wide scalar must not be represented by its low word alone.
    #[inline]
    pub fn from_scalar(bits: u128) -> Self {
        u64::try_from(bits).map_or(Self::Unknown, Self::Const)
    }
}

/// Encapsulates the 16-byte `InstRec` + `tys` + `facts` SoA columnar pools so their
/// lengths can never diverge. Strictly preserves the 16-byte cache-line density of
/// `InstRec` (never merged into an AoS struct).
#[derive(Clone, Debug, Default)]
pub struct InstTable {
    insts: Vec<InstRec>,
    tys: Vec<TyId>,
    facts: Vec<ValueFact>,
}

impl InstTable {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            insts: Vec::with_capacity(cap),
            tys: Vec::with_capacity(cap),
            facts: Vec::with_capacity(cap),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.insts.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.insts.is_empty()
    }

    #[inline]
    pub fn push(&mut self, rec: InstRec, ty: TyId, fact: ValueFact) -> ValueId {
        let id = ValueId(self.insts.len() as u32);
        self.insts.push(rec);
        self.tys.push(ty);
        self.facts.push(fact);
        id
    }

    #[inline]
    pub fn get(&self, v: ValueId) -> InstRec {
        self.insts[v.index()]
    }

    #[inline]
    pub fn get_mut(&mut self, v: ValueId) -> &mut InstRec {
        &mut self.insts[v.index()]
    }

    #[inline]
    pub fn ty(&self, v: ValueId) -> TyId {
        self.tys[v.index()]
    }

    #[inline]
    pub fn set_ty(&mut self, v: ValueId, ty: TyId) {
        self.tys[v.index()] = ty;
    }

    #[inline]
    pub fn fact(&self, v: ValueId) -> ValueFact {
        self.facts[v.index()]
    }

    #[inline]
    pub fn set_fact(&mut self, v: ValueId, fact: ValueFact) {
        self.facts[v.index()] = fact;
    }

    #[inline]
    pub fn recs(&self) -> &[InstRec] {
        &self.insts
    }

    #[inline]
    pub fn recs_mut(&mut self) -> &mut [InstRec] {
        &mut self.insts
    }

    #[inline]
    pub fn tys(&self) -> &[TyId] {
        &self.tys
    }

    #[inline]
    pub fn facts(&self) -> &[ValueFact] {
        &self.facts
    }

    #[inline]
    pub fn facts_mut(&mut self) -> &mut [ValueFact] {
        &mut self.facts
    }

    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.insts.reserve(additional);
        self.tys.reserve(additional);
        self.facts.reserve(additional);
    }
}
