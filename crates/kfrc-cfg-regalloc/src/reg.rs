// Ported from 0xtlt/forge (https://github.com/0xtlt/forge), crates/forge-codegen.
// Licensed under MIT OR Apache-2.0.

//! Register handles shared by every ISA and the register allocator.
//!
//! A [`Reg`] is either a physical register ([`PReg`], numbered by the ISA in
//! `0..PREG_LIMIT`) or a virtual register ([`VReg`]). Machine instructions
//! are created with virtual registers (plus a few physical ones for ABI
//! constraints); the allocator rewrites every virtual register into a
//! physical one.

use std::fmt;

/// Physical register numbers are below this limit; virtual registers above.
pub const PREG_LIMIT: u32 = 128;

/// Register class of a virtual register: which register bank it lives in
/// and how wide its value is.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
#[repr(u8)]
pub enum RegClass {
    /// General-purpose integer / pointer register (8B, 1 spill unit, bank 0).
    Int = 0,
    /// Scalar float (at most 64 significant bits; 8B, 1 spill unit, bank 1).
    Float = 1,
    /// 128-bit vector value in bank 1 (16B, 2 spill units, 16-byte aligned).
    Vec128 = 2,
    /// 256-bit vector value in bank 1 (32B, 4 spill units, 16-byte aligned, unaligned load/store).
    Vec256 = 3,
    /// 512-bit vector value in bank 1 (64B, 8 spill units, 16-byte aligned, unaligned load/store).
    Vec512 = 4,
}

impl RegClass {
    pub const ALL: [RegClass; 5] = [
        RegClass::Int,
        RegClass::Float,
        RegClass::Vec128,
        RegClass::Vec256,
        RegClass::Vec512,
    ];
    /// Number of register banks.
    pub const NUM_BANKS: usize = 2;
    /// Spill-slot width buckets (in 8-byte units): `{1, 2, 4, 8}`.
    pub const BUCKET_UNITS: [u32; 4] = [1, 2, 4, 8];

    #[inline]
    pub fn index(self) -> usize {
        self as usize
    }
    /// Register bank (index into [`super::regalloc::RegEnv::allocatable`]). Classes of
    /// one bank share physical registers and are allocated together.
    #[inline]
    pub fn bank(self) -> usize {
        usize::from(self != RegClass::Int)
    }
    /// Spill-slot size in 8-byte units (`1 | 2 | 4 | 8`).
    #[inline]
    pub fn slot_units(self) -> u32 {
        match self {
            RegClass::Int | RegClass::Float => 1,
            RegClass::Vec128 => 2,
            RegClass::Vec256 => 4,
            RegClass::Vec512 => 8,
        }
    }
    /// Spill-slot width bucket index (`0 => 1u`, `1 => 2u`, `2 => 4u`, `3 => 8u`).
    #[inline]
    pub fn slot_bucket(self) -> usize {
        match self {
            RegClass::Int | RegClass::Float => 0,
            RegClass::Vec128 => 1,
            RegClass::Vec256 => 2,
            RegClass::Vec512 => 3,
        }
    }
    /// True for multi-unit SIMD vector classes (`Vec128 | Vec256 | Vec512`).
    /// On AArch64 these count as clobbered across `env.partially_saved` calls.
    #[inline]
    pub fn is_vector(self) -> bool {
        matches!(self, RegClass::Vec128 | RegClass::Vec256 | RegClass::Vec512)
    }
    /// True for any Bank-1 class (`Float | Vec128 | Vec256 | Vec512`).
    #[inline]
    pub fn is_bank1(self) -> bool {
        self.bank() == 1
    }
    /// Spill-slot byte size (`8 | 16 | 32 | 64`).
    #[inline]
    pub fn bytes(self) -> u32 {
        self.slot_units() * 8
    }
}

/// A physical register, numbered by the ISA.
#[derive(Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PReg(pub u8);

impl PReg {
    #[inline]
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

impl fmt::Debug for PReg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "p{}", self.0)
    }
}

/// A virtual register.
#[derive(Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VReg(pub u32);

impl VReg {
    #[inline]
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

impl fmt::Debug for VReg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "%{}", self.0)
    }
}

/// A physical or virtual register.
#[derive(Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Reg(u32);

impl Reg {
    #[inline]
    pub const fn preg(p: PReg) -> Reg {
        Reg(p.0 as u32)
    }
    #[inline]
    pub const fn vreg(v: VReg) -> Reg {
        Reg(v.0 + PREG_LIMIT)
    }
    #[inline]
    pub fn is_virtual(self) -> bool {
        self.0 >= PREG_LIMIT
    }
    #[inline]
    pub fn as_preg(self) -> Option<PReg> {
        (self.0 < PREG_LIMIT).then_some(PReg(self.0 as u8))
    }
    #[inline]
    pub fn as_vreg(self) -> Option<VReg> {
        (self.0 >= PREG_LIMIT).then(|| VReg(self.0 - PREG_LIMIT))
    }
    /// Physical register number; panics on a virtual register.
    #[inline]
    pub fn to_preg(self) -> PReg {
        debug_assert!(!self.is_virtual(), "unallocated virtual register {self:?}");
        PReg(self.0 as u8)
    }
    #[inline]
    pub fn bits(self) -> u32 {
        self.0
    }
}

impl fmt::Debug for Reg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.as_vreg() {
            Some(v) => write!(f, "{v:?}"),
            None => write!(f, "{:?}", self.to_preg()),
        }
    }
}

impl From<PReg> for Reg {
    fn from(p: PReg) -> Reg {
        Reg::preg(p)
    }
}
impl From<VReg> for Reg {
    fn from(v: VReg) -> Reg {
        Reg::vreg(v)
    }
}

/// A set of physical registers.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Default)]
pub struct PRegSet(pub [u64; 2]);

impl PRegSet {
    pub const EMPTY: PRegSet = PRegSet([0, 0]);
    #[inline]
    pub const fn with(self, p: PReg) -> PRegSet {
        let mut s = self;
        s.0[(p.0 >> 6) as usize] |= 1 << (p.0 & 63);
        s
    }
    #[inline]
    pub fn insert(&mut self, p: PReg) {
        self.0[(p.0 >> 6) as usize] |= 1 << (p.0 & 63);
    }
    #[inline]
    pub fn remove(&mut self, p: PReg) {
        self.0[(p.0 >> 6) as usize] &= !(1 << (p.0 & 63));
    }
    #[inline]
    pub fn contains(&self, p: PReg) -> bool {
        self.0[(p.0 >> 6) as usize] & (1 << (p.0 & 63)) != 0
    }
    #[inline]
    pub fn union(self, o: PRegSet) -> PRegSet {
        PRegSet([self.0[0] | o.0[0], self.0[1] | o.0[1]])
    }
    #[inline]
    pub fn intersect(self, o: PRegSet) -> PRegSet {
        PRegSet([self.0[0] & o.0[0], self.0[1] & o.0[1]])
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0[0] == 0 && self.0[1] == 0
    }
    pub fn iter(self) -> impl Iterator<Item = PReg> {
        (0..2usize).flat_map(move |w| {
            let mut bits = self.0[w];
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let t = bits.trailing_zeros();
                bits &= bits - 1;
                Some(PReg((w as u32 * 64 + t) as u8))
            })
        })
    }
}

impl fmt::Debug for PRegSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

/// How an instruction accesses a register operand.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub enum OperandKind {
    /// Read at the start of the instruction.
    Use,
    /// Written at the end of the instruction; may share a register with a
    /// `Use` whose live range ends here.
    Def,
    /// Written before all uses are read: never shares a register with a use.
    EarlyDef,
    /// Two-address tied definition (Backend v3 M2): prefers the register of
    /// operand `k` (a `Use`, typically `lhs`), while strictly conflicting with
    /// every other same-bank `Use` (`j != k` whose reg != `ops[k].reg`, e.g. `rhs`).
    TiedDef(u8),
}

/// A register operand of a machine instruction, as seen by the allocator.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct Operand {
    pub reg: Reg,
    pub kind: OperandKind,
}

impl Operand {
    #[inline]
    pub fn new(reg: Reg, kind: OperandKind) -> Self {
        Operand { reg, kind }
    }
}
