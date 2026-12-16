//! Typed Body: MIR-shaped control flow over places (`docs/design/frontend/body.md`).
//!
//! All local reads and writes go through `Place`s; SSA is built once, by the
//! SoN builder. Statements of all blocks live in one pool and a block is a
//! range of it; projection lists and constants are pooled too.

use std::fmt::{self, Write as _};
use std::ops::Range;

use crate::oracle::{PassMode, RecordedTypes, TypeOracle};
use crate::types::{HeapAllocDecl, Mutability, TyId};

macro_rules! index_type {
    ($($(#[$meta:meta])* $name:ident;)*) => {$(
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub u32);

        impl $name {
            pub fn index(self) -> usize {
                self.0 as usize
            }
        }
    )*};
}

index_type! {
    /// `_0` is the return place, `_1..=arg_count` the arguments.
    LocalId;
    BlockId;
    ConstantId;
    /// Index into the projection-list pool; `ProjectionListId::EMPTY` is `[]`.
    ProjectionListId;
    FieldIndex;
    VariantIndex;
}

impl LocalId {
    pub const RETURN: Self = Self(0);
}

impl ProjectionListId {
    pub const EMPTY: Self = Self(0);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalDecl {
    pub ty: TyId,
    pub mutability: Mutability,
    /// User variable name, for dumps only.
    pub name: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Place {
    pub local: LocalId,
    pub projection: ProjectionListId,
}

impl Place {
    pub fn local(local: LocalId) -> Self {
        Self {
            local,
            projection: ProjectionListId::EMPTY,
        }
    }

    pub fn is_local(self) -> bool {
        self.projection == ProjectionListId::EMPTY
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ProjectionElem {
    Field(FieldIndex, TyId),
    Deref,
    Index(LocalId),
    ConstantIndex {
        offset: u64,
        min_length: u64,
        from_end: bool,
    },
    Subslice {
        from: u64,
        to: u64,
        from_end: bool,
        /// Exact projected type and layout recorded by the producer.
        result_ty: TyId,
    },
    Downcast(VariantIndex),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Operand {
    Copy(Place),
    Move(Place),
    Constant(ConstantId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Constant {
    pub ty: TyId,
    pub kind: ConstantKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConstantKind {
    /// A scalar's bits, zero-extended from its size.
    Scalar(u128),
    /// A relocation to a named data object or function.
    Address { symbol: String, addend: i64 },
    /// Any zero-sized value (unit, function items used as values).
    ZeroSized,
    /// A function item used as a call target.
    Function(Callee),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DataRelocation {
    pub offset: u64,
    pub target: String,
    pub addend: i64,
}

/// Linker identity of a data definition, independent of writable/TLS storage.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DataBinding {
    /// Anonymous allocations belong to this compilation unit.
    #[default]
    Local,
    /// A named static with the visibility selected by its producer.
    Global { hidden: bool },
    /// Weakly bound across objects (`STB_WEAK`), deduplicated by the linker.
    Weak { hidden: bool },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DataObject {
    pub symbol: String,
    pub binding: DataBinding,
    pub bytes: std::sync::Arc<Vec<u8>>,
    pub align: u64,
    /// Writable target storage, including mutable statics and interior mutability.
    /// The default is read-only, even when relocations require load-time fixups.
    pub writable: bool,
    /// Initialization template for storage instantiated separately per thread.
    pub thread_local: bool,
    /// The address carries no identity (LLVM `unnamed_addr`): anonymous
    /// constant memory such as literals, promoted values and vtables. Read-only
    /// local objects with this property may be duplicated into another output.
    pub unnamed_address: bool,
    pub relocations: Vec<DataRelocation>,
}

impl DataObject {
    /// Literal tables have neither observable address identity nor a local
    /// relocation graph to import. Their bytes are shared across inlined IRs.
    pub fn shareable_table(&self) -> bool {
        self.binding == DataBinding::Local && self.unnamed_address
            && !self.writable && !self.thread_local && self.relocations.is_empty()
    }
}

/// What a call resolves to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CalleeHints {
    /// Call target returns an uninhabited type (`!`) and never returns normally.
    pub noreturn: bool,
    /// Call target carries `#[cold]` in Rust source / std metadata.
    pub cold: bool,
    /// Compiler-recognized three-argument Rust deallocation shim.
    pub deallocator: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Callee {
    /// A concrete function instance, by its linker symbol.
    Function { symbol: String, abi: FunctionAbi },
    /// A standard runtime comparison emitted by the intrinsic producer. Both
    /// input ranges must be readable and initialized for the entire length.
    RuntimeComparison(RuntimeComparison),
    /// A compiler intrinsic, by name (`wrapping_add`, `unreachable`, …).
    Intrinsic { name: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RuntimeComparison {
    Memcmp,
    Bcmp,
}

impl RuntimeComparison {
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Memcmp => "memcmp",
            Self::Bcmp => "bcmp",
        }
    }

    pub fn abi(self) -> FunctionAbi {
        FunctionAbi::direct(3)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FunctionAbi {
    /// One entry per MIR argument, in order.
    pub args: Vec<PassMode>,
    pub ret: PassMode,
    pub c_variadic: bool,
}

impl FunctionAbi {
    pub fn fixed(args: Vec<PassMode>, ret: PassMode) -> Self {
        Self { args, ret, c_variadic: false }
    }

    /// Synthetic signature with one direct lane per argument and one for the result.
    pub fn direct(arity: usize) -> Self {
        Self::fixed(vec![PassMode::Direct; arity], PassMode::Direct)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BinaryOp {
    Add,
    AddUnchecked,
    AddWithOverflow,
    Sub,
    SubUnchecked,
    SubWithOverflow,
    Mul,
    MulUnchecked,
    MulWithOverflow,
    Div,
    /// Division with a zero remainder; a violated contract produces poison.
    DivExact,
    Rem,
    BitXor,
    BitAnd,
    BitOr,
    /// Bitwise OR whose operands have no common set bits.
    BitOrDisjoint,
    /// The shift amount is taken modulo the bit width.
    Shl,
    ShlUnchecked,
    Shr,
    ShrUnchecked,
    Eq,
    Lt,
    Le,
    Ne,
    Ge,
    Gt,
    /// Three-way comparison returning `Ordering`.
    Cmp,
    Offset,
}

impl BinaryOp {
    /// The total integer operation with the same result wherever this
    /// operation's extra precondition holds. Excludes trapping operations.
    pub const fn without_precondition(self) -> Option<Self> {
        Some(match self {
            Self::AddUnchecked => Self::Add,
            Self::SubUnchecked => Self::Sub,
            Self::MulUnchecked => Self::Mul,
            Self::ShlUnchecked => Self::Shl,
            Self::ShrUnchecked => Self::Shr,
            Self::BitOrDisjoint => Self::BitOr,
            _ => return None,
        })
    }

    /// Returns true if this binary operation can trap (e.g. `#DE` on divide-by-zero or overflow).
    #[inline]
    pub const fn may_trap(self) -> bool {
        matches!(self, Self::Div | Self::DivExact | Self::Rem)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnaryOp {
    Not,
    Neg,
    PtrMetadata,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CastKind {
    IntToInt,
    IntToFloat,
    FloatToInt,
    FloatToFloat,
    PtrToPtr,
    Transmute,
    /// Any other cast kind, by name (unsized coercions, fn pointers, …).
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BorrowKind {
    Shared,
    Fake,
    Mut,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AggregateKind {
    Tuple,
    Array(TyId),
    Adt {
        ty: TyId,
        variant: VariantIndex,
    },
    /// A union constructor supplies one operand for its selected field.
    Union {
        ty: TyId,
        field: FieldIndex,
    },
    Closure(TyId),
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum IntegerIntrinsic {
    BitCount {
        kind: BitCountKind,
        zero_poison: bool,
    },
    ByteSwap,
    BitReverse,
    FunnelShift {
        direction: FunnelDirection,
        amount_in_range: bool,
    },
    SaturatingAdd,
    SaturatingSub,
}

impl IntegerIntrinsic {
    pub fn arity(&self) -> usize {
        match self {
            Self::BitCount { .. } | Self::ByteSwap | Self::BitReverse => 1,
            Self::FunnelShift { .. } => 3,
            Self::SaturatingAdd | Self::SaturatingSub => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BitCountKind {
    Ones,
    LeadingZeros,
    TrailingZeros,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FunnelDirection {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FloatIntrinsic {
    Abs,
    Sqrt,
    Floor,
    Ceil,
    Trunc,
    Round,
    RoundTiesEven,
    CopySign,
    MinNum,
    MaxNum,
    Minimum,
    Maximum,
    Fma,
    FloatToIntUnchecked,
}

impl FloatIntrinsic {
    pub fn arity(self) -> usize {
        match self {
            Self::Abs
            | Self::Sqrt
            | Self::Floor
            | Self::Ceil
            | Self::Trunc
            | Self::Round
            | Self::RoundTiesEven
            | Self::FloatToIntUnchecked => 1,
            Self::CopySign | Self::MinNum | Self::MaxNum | Self::Minimum | Self::Maximum => 2,
            Self::Fma => 3,
        }
    }
}

/// 128-bit integer SIMD operations operating on `u128` bit representations
/// (lowered directly to native SSE2/XMM instructions in the backend).
/// Unified SIMD operation enum (alias `SimdOp` used by `cfg v2` 3-opcode `VecUnary`/`VecBinOp`/`VecOp3`).
pub type SimdOp = Simd128Op;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Simd128Op {
    BitAnd,
    BitOr,
    BitXor,
    Add8,
    Add16,
    Add32,
    Add64,
    Sub8,
    Sub16,
    Sub32,
    Sub64,
    CmpEq8,
    CmpEq16,
    CmpEq32,
    CmpEq64,
    CmpGtS8,
    CmpGtS16,
    CmpGtS32,
    CmpLtS8,
    CmpLtS16,
    CmpLtS32,
    CmpGtU8,
    CmpGtU16,
    CmpGtU32,
    CmpLtU8,
    CmpLtU16,
    CmpLtU32,
    MinU8,
    MaxU8,
    MinS8,
    MaxS8,
    Bitmask8,
    Bitmask16,
    Bitmask32,
    Bitmask64,
    Pshufb,
    Pclmul00,
    Pclmul01,
    Pclmul10,
    Pclmul11,
    PsadBw,
    PmaddUbSw,
    PmaddWd,
    Shl32,
    Splat8,
    Splat16,
    Splat32,
    Splat64,
    /// Byte-wise align right across `(lhs, rhs)` per 128-bit lane (`vpalignr`/`palignr`).
    Palignr(u8),
    /// 256-bit 128-bit-lane permutation across `(lhs, rhs)` (`vperm2i128`).
    Perm2x128(u8),
    /// Logical right shift of 16-bit lanes by immediate (`vpsrlw`/`psrlw`).
    ShrU16Imm(u8),
    /// Left shift of 16-bit lanes by immediate (`vpsllw`/`psllw`).
    Shl16Imm(u8),
    /// Logical right shift of 32-bit lanes by immediate (`vpsrld`/`psrld`).
    ShrU32Imm(u8),
    /// Logical right shift of 64-bit lanes by immediate (`vpsrlq`/`psrlq`).
    ShrU64Imm(u8),
    /// SHA-NI: `sha1nexte`, `sha1msg1`, `sha1msg2`, `sha1rnds4(imm8)`
    Sha1NextE,
    Sha1Msg1,
    Sha1Msg2,
    Sha1Rnds4(u8),
    /// SHA-NI: `sha256rnds2(cdgh, abef, wk)`, `sha256msg1`, `sha256msg2`
    Sha256Rnds2,
    Sha256Msg1,
    Sha256Msg2,
    /// AES-NI: `aesimc`, `aesenc`, `aesenclast`, `aesdec`, `aesdeclast`, `aeskeygenassist(imm8)`
    AesImc,
    AesEnc,
    AesEncLast,
    AesDec,
    AesDecLast,
    AesKeygenAssist(u8),
    /// F16C: `vcvtph2ps xmm, xmm`, `vcvtps2ph xmm, xmm, imm8`
    VcvtPh2Ps,
    VcvtPs2Ph(u8),
    /// SSE2/AVX2 saturated packing ops (`packssdw`, `packsswb`, `packuswb`, `packusdw`).
    PackSsDw,
    PackSsWb,
    PackUsWb,
    PackUsDw,
    /// SSE2/AVX2 32-bit lane shuffle per 128-bit lane (`pshufd` / `vpshufd`).
    Pshufd(u8),
    /// SSE2/AVX2 byte-shift left per 128-bit lane (`pslldq` / `vpslldq`).
    Pslldq(u8),
    /// SSE2/AVX2 byte-shift right per 128-bit lane (`psrldq` / `vpsrldq`).
    Psrldq(u8),
    /// SSE2/AVX2 interleave low 64-bit lanes per 128-bit lane (`punpcklqdq` / `vpunpcklqdq`).
    PunpcklQdq,
    /// SSE2/AVX2 interleave high 64-bit lanes per 128-bit lane (`punpckhqdq` / `vpunpckhqdq`).
    PunpckhQdq,
    /// Zero-extended scalar-to-lane-0 vector construction (`movd`/`movq` or zero-upper-lanes XMM).
    ScalarToVecZero,
    /// Extract low scalar lane 0 (8/16/32/64-bit int or f32/f64) from a vector register.
    ExtractLane0,
    /// Left shift of 32-bit lanes by immediate (`vpslld`/`pslld`).
    Shl32Imm(u8),
    /// Left shift of 64-bit lanes by immediate (`vpsllq`/`psllq`).
    Shl64Imm(u8),
    /// AVX2 128-bit lane insert into 256-bit vector (`vinserti128 ymm, ymm, xmm, imm8`).
    Insert128(u8),
    /// AVX2 128-bit lane extract from 256-bit vector (`vextracti128 xmm, ymm, imm8`).
    Extract128(u8),
    /// AVX2/AVX-512 zero-extend 128-bit `xmm` into 256/512-bit `ymm`/`zmm` (`vmovdqa xmm, xmm`).
    ZeroExt128To256,
    /// Broadcast 128-bit `xmm` across all 128-bit lanes of a 256/512-bit vector (`vperm2i128`/`vshufi64x2`).
    Broadcast128,
    /// Interleave low bytes or words in each 128-bit lane.
    UnpackLo8,
    UnpackLo16,
    UnpackHi8,
    UnpackHi16,
    /// Low half of each 16x16-bit product (signed or unsigned).
    MulLo16,
    /// High half of each unsigned 16x16-bit product.
    MulHiU16,
    /// Per-lane saturating subtraction, with signedness defined by the opcode.
    SatSubU8,
    SatSubU16,
    SatSubS8,
    SatSubS16,
    /// AVX2 VPERMD: dst[i] = data[indices[i] & 7] across the entire 256-bit vector.
    /// Operand order is (indices, data), allowing the data load to fold into the instruction.
    PermD,
}

impl Simd128Op {
    pub const ALL: [Self; 81] = [
        Self::BitAnd,
        Self::BitOr,
        Self::BitXor,
        Self::Add8,
        Self::Add16,
        Self::Add32,
        Self::Add64,
        Self::Sub8,
        Self::Sub16,
        Self::Sub32,
        Self::Sub64,
        Self::CmpEq8,
        Self::CmpEq16,
        Self::CmpEq32,
        Self::CmpEq64,
        Self::CmpGtS8,
        Self::CmpGtS16,
        Self::CmpGtS32,
        Self::CmpLtS8,
        Self::CmpLtS16,
        Self::CmpLtS32,
        Self::CmpGtU8,
        Self::CmpGtU16,
        Self::CmpGtU32,
        Self::CmpLtU8,
        Self::CmpLtU16,
        Self::CmpLtU32,
        Self::MinU8,
        Self::MaxU8,
        Self::MinS8,
        Self::MaxS8,
        Self::Bitmask8,
        Self::Bitmask16,
        Self::Bitmask32,
        Self::Bitmask64,
        Self::Pshufb,
        Self::Pclmul00,
        Self::Pclmul01,
        Self::Pclmul10,
        Self::Pclmul11,
        Self::PsadBw,
        Self::PmaddUbSw,
        Self::PmaddWd,
        Self::Shl32,
        Self::Splat8,
        Self::Splat16,
        Self::Splat32,
        Self::Splat64,
        Self::Sha1NextE,
        Self::Sha1Msg1,
        Self::Sha1Msg2,
        Self::Sha256Rnds2,
        Self::Sha256Msg1,
        Self::Sha256Msg2,
        Self::AesImc,
        Self::AesEnc,
        Self::AesEncLast,
        Self::AesDec,
        Self::AesDecLast,
        Self::VcvtPh2Ps,
        Self::PackSsDw,
        Self::PackSsWb,
        Self::PackUsWb,
        Self::PackUsDw,
        Self::PunpcklQdq,
        Self::PunpckhQdq,
        Self::ScalarToVecZero,
        Self::ExtractLane0,
        Self::ZeroExt128To256,
        Self::UnpackLo8,
        Self::UnpackLo16,
        Self::UnpackHi8,
        Self::UnpackHi16,
        Self::Broadcast128,
        Self::MulLo16,
        Self::MulHiU16,
        Self::SatSubU8,
        Self::SatSubU16,
        Self::SatSubS8,
        Self::SatSubS16,
        Self::PermD,
    ];

    pub fn to_payload(self) -> u32 {
        match self {
            Self::BitAnd => 0,
            Self::BitOr => 1,
            Self::BitXor => 2,
            Self::Add8 => 3,
            Self::Add16 => 4,
            Self::Add32 => 5,
            Self::Add64 => 6,
            Self::Sub8 => 7,
            Self::Sub16 => 8,
            Self::Sub32 => 9,
            Self::Sub64 => 10,
            Self::CmpEq8 => 11,
            Self::CmpEq16 => 12,
            Self::CmpEq32 => 13,
            Self::CmpEq64 => 14,
            Self::CmpGtS8 => 15,
            Self::CmpGtS16 => 16,
            Self::CmpGtS32 => 17,
            Self::CmpLtS8 => 18,
            Self::CmpLtS16 => 19,
            Self::CmpLtS32 => 20,
            Self::CmpGtU8 => 21,
            Self::CmpGtU16 => 22,
            Self::CmpGtU32 => 23,
            Self::CmpLtU8 => 24,
            Self::CmpLtU16 => 25,
            Self::CmpLtU32 => 26,
            Self::MinU8 => 27,
            Self::MaxU8 => 28,
            Self::MinS8 => 29,
            Self::MaxS8 => 30,
            Self::Bitmask8 => 31,
            Self::Bitmask16 => 32,
            Self::Bitmask32 => 33,
            Self::Bitmask64 => 34,
            Self::Pshufb => 35,
            Self::Pclmul00 => 36,
            Self::Pclmul01 => 37,
            Self::Pclmul10 => 38,
            Self::Pclmul11 => 39,
            Self::PsadBw => 40,
            Self::PmaddUbSw => 41,
            Self::PmaddWd => 42,
            Self::Shl32 => 43,
            Self::Splat8 => 44,
            Self::Splat16 => 45,
            Self::Splat32 => 46,
            Self::Splat64 => 47,
            Self::Sha1NextE => 48,
            Self::Sha1Msg1 => 49,
            Self::Sha1Msg2 => 50,
            Self::Sha256Rnds2 => 51,
            Self::Sha256Msg1 => 52,
            Self::Sha256Msg2 => 53,
            Self::AesImc => 54,
            Self::AesEnc => 55,
            Self::AesEncLast => 56,
            Self::AesDec => 57,
            Self::AesDecLast => 58,
            Self::VcvtPh2Ps => 59,
            Self::PackSsDw => 60,
            Self::PackSsWb => 61,
            Self::PackUsWb => 62,
            Self::PackUsDw => 63,
            Self::PunpcklQdq => 64,
            Self::PunpckhQdq => 65,
            Self::ScalarToVecZero => 66,
            Self::ExtractLane0 => 67,
            Self::ZeroExt128To256 => 68,
            Self::UnpackLo8 => 69,
            Self::UnpackLo16 => 70,
            Self::UnpackHi8 => 71,
            Self::UnpackHi16 => 72,
            Self::Broadcast128 => 73,
            Self::MulLo16 => 74,
            Self::MulHiU16 => 75,
            Self::SatSubU8 => 76,
            Self::SatSubU16 => 77,
            Self::SatSubS8 => 78,
            Self::SatSubS16 => 79,
            Self::PermD => 80,
            Self::Palignr(imm) => 0x0100 | u32::from(imm),
            Self::Perm2x128(imm) => 0x0200 | u32::from(imm),
            Self::ShrU16Imm(imm) => 0x0300 | u32::from(imm),
            Self::Shl16Imm(imm) => 0x0400 | u32::from(imm),
            Self::ShrU32Imm(imm) => 0x0500 | u32::from(imm),
            Self::ShrU64Imm(imm) => 0x0600 | u32::from(imm),
            Self::Sha1Rnds4(imm) => 0x0700 | u32::from(imm),
            Self::AesKeygenAssist(imm) => 0x0800 | u32::from(imm),
            Self::VcvtPs2Ph(imm) => 0x0900 | u32::from(imm),
            Self::Pshufd(imm) => 0x0A00 | u32::from(imm),
            Self::Pslldq(imm) => 0x0B00 | u32::from(imm),
            Self::Psrldq(imm) => 0x0C00 | u32::from(imm),
            Self::Shl32Imm(imm) => 0x0D00 | u32::from(imm),
            Self::Shl64Imm(imm) => 0x0E00 | u32::from(imm),
            Self::Insert128(imm) => 0x0F00 | u32::from(imm),
            Self::Extract128(imm) => 0x1000 | u32::from(imm),
        }
    }

    pub fn from_payload(payload: u32) -> Option<Self> {
        match payload >> 8 {
            0 => Self::ALL.get((payload & 0xFF) as usize).copied(),
            1 => Some(Self::Palignr((payload & 0xFF) as u8)),
            2 => Some(Self::Perm2x128((payload & 0xFF) as u8)),
            3 => Some(Self::ShrU16Imm((payload & 0xFF) as u8)),
            4 => Some(Self::Shl16Imm((payload & 0xFF) as u8)),
            5 => Some(Self::ShrU32Imm((payload & 0xFF) as u8)),
            6 => Some(Self::ShrU64Imm((payload & 0xFF) as u8)),
            7 => Some(Self::Sha1Rnds4((payload & 0xFF) as u8)),
            8 => Some(Self::AesKeygenAssist((payload & 0xFF) as u8)),
            9 => Some(Self::VcvtPs2Ph((payload & 0xFF) as u8)),
            10 => Some(Self::Pshufd((payload & 0xFF) as u8)),
            11 => Some(Self::Pslldq((payload & 0xFF) as u8)),
            12 => Some(Self::Psrldq((payload & 0xFF) as u8)),
            13 => Some(Self::Shl32Imm((payload & 0xFF) as u8)),
            14 => Some(Self::Shl64Imm((payload & 0xFF) as u8)),
            15 => Some(Self::Insert128((payload & 0xFF) as u8)),
            16 => Some(Self::Extract128((payload & 0xFF) as u8)),
            _ => None,
        }
    }

    pub fn is_unary_imm_shift(self) -> bool {
        matches!(
            self,
            Self::ShrU16Imm(_)
                | Self::Shl16Imm(_)
                | Self::ShrU32Imm(_)
                | Self::Shl32Imm(_)
                | Self::ShrU64Imm(_)
                | Self::Shl64Imm(_)
        )
    }

    pub fn arity(self) -> usize {
        match self {
            Self::Bitmask8
            | Self::Bitmask16
            | Self::Bitmask32
            | Self::Bitmask64
            | Self::Splat8
            | Self::Splat16
            | Self::Splat32
            | Self::Splat64
            | Self::ShrU16Imm(_)
            | Self::Shl16Imm(_)
            | Self::ShrU32Imm(_)
            | Self::ShrU64Imm(_)
            | Self::AesImc
            | Self::AesKeygenAssist(_)
            | Self::VcvtPh2Ps
            | Self::VcvtPs2Ph(_)
            | Self::Pshufd(_)
            | Self::Pslldq(_)
            | Self::Psrldq(_)
            | Self::ScalarToVecZero
            | Self::ExtractLane0
            | Self::Shl32Imm(_)
            | Self::Shl64Imm(_)
            | Self::Extract128(_)
            | Self::ZeroExt128To256
            | Self::Broadcast128 => 1,
            Self::Sha256Rnds2 => 3,
            _ => 2,
        }
    }

    pub fn is_bitmask(self) -> bool {
        matches!(
            self,
            Self::Bitmask8 | Self::Bitmask16 | Self::Bitmask32 | Self::Bitmask64
        )
    }

    /// True for vector-to-scalar ops whose SIMD width comes from the input operand.
    pub fn is_scalar_result(self) -> bool {
        self.is_bitmask() || matches!(self, Self::ExtractLane0)
    }

    pub fn splat_bits(self) -> Option<u8> {
        match self {
            Self::Splat8 => Some(8),
            Self::Splat16 => Some(16),
            Self::Splat32 => Some(32),
            Self::Splat64 => Some(64),
            _ => None,
        }
    }

    pub fn from_pclmul_imm(imm: u8) -> Self {
        match imm & 0x11 {
            0x00 => Self::Pclmul00,
            0x01 => Self::Pclmul01,
            0x10 => Self::Pclmul10,
            0x11 => Self::Pclmul11,
            _ => unreachable!(),
        }
    }

    pub fn pclmul_imm(self) -> Option<u8> {
        match self {
            Self::Pclmul00 => Some(0x00),
            Self::Pclmul01 => Some(0x01),
            Self::Pclmul10 => Some(0x10),
            Self::Pclmul11 => Some(0x11),
            _ => None,
        }
    }

    pub fn is_shift_i32(self) -> bool {
        matches!(self, Self::Shl32)
    }

    /// Returns `true` for 1-vector-input ops (`Splat*`, immediate lane shifts, `AesImc`,
    /// `AesKeygenAssist`, `VcvtPh2Ps`, `VcvtPs2Ph`) that ignore `rhs`.
    pub const fn is_unary(self) -> bool {
        matches!(
            self,
            Self::Splat8
                | Self::Splat16
                | Self::Splat32
                | Self::Splat64
                | Self::ShrU16Imm(_)
                | Self::Shl16Imm(_)
                | Self::ShrU32Imm(_)
                | Self::ShrU64Imm(_)
                | Self::AesImc
                | Self::AesKeygenAssist(_)
                | Self::VcvtPh2Ps
                | Self::VcvtPs2Ph(_)
                | Self::Pshufd(_)
                | Self::Pslldq(_)
                | Self::Psrldq(_)
                | Self::ScalarToVecZero
                | Self::ExtractLane0
                | Self::Shl32Imm(_)
                | Self::Shl64Imm(_)
                | Self::Extract128(_)
                | Self::ZeroExt128To256
                | Self::Broadcast128
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rvalue {
    Use(Operand),
    /// Optimization barrier used by black_box; preserves value and effects.
    Opaque(Operand),
    /// Boolean identity with an expected result; carries frequency, never a value fact.
    Expect(Operand, bool),
    /// Resolve the current thread's instance of a TLS symbol at this point.
    ThreadLocalRef {
        symbol: String,
    },
    Ref(BorrowKind, Place),
    RawPointer(Mutability, Place),
    BinaryOp(BinaryOp, Operand, Operand),
    UnaryOp(UnaryOp, Operand),
    /// Integer operations retained until target instruction selection.
    IntegerIntrinsic(IntegerIntrinsic, Vec<Operand>),
    /// Floating-point operations retained until target instruction selection.
    FloatIntrinsic(FloatIntrinsic, Vec<Operand>),
    /// 128-bit integer SIMD operations on `u128` bit patterns.
    Simd128(Simd128Op, Vec<Operand>),
    /// Native 256-bit (AVX2 `ymm`) or 512-bit (AVX-512 `zmm`) integer SIMD operations.
    SimdWide {
        bits: u16,
        op: Simd128Op,
        args: Vec<Operand>,
    },
    Cast(CastKind, Operand, TyId),
    Aggregate(AggregateKind, Vec<Operand>),
    Repeat(Operand, u64),
    Discriminant(Place),
    Len(Place),
    /// A MIR rvalue the converter recognizes but the contract does not model
    /// yet; carried by name so the builder can reject it precisely.
    Unsupported(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatementKind {
    Assign(Place, Rvalue),
    /// The predicate must be defined and true; failure is source UB.
    Assume(Operand),
    CopyNonOverlapping {
        src: Operand,
        dst: Operand,
        count: Operand,
        element_size: u64,
    },
    StorageLive(LocalId),
    StorageDead(LocalId),
    SetDiscriminant(Place, VariantIndex),
    Nop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnwindAction {
    Continue,
    Cleanup(BlockId),
    Terminate,
    Unreachable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssertKind {
    Overflow(BinaryOp),
    OverflowNeg,
    DivisionByZero,
    RemainderByZero,
    BoundsCheck,
    Other(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwitchTargets {
    /// `(value, target)` pairs; values are distinct.
    pub cases: Vec<(u128, BlockId)>,
    pub otherwise: BlockId,
}

/// Register class for x86-64 inline assembly operands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AsmRegClass {
    /// Any general-purpose register (`reg`).
    Reg,
    /// `rax`, `rbx`, `rcx`, `rdx` (`reg_abcd`).
    RegAbcd,
    /// Any GPR usable as an 8-bit register (`reg_byte`).
    RegByte,
    /// Any 128-bit XMM register (`xmm_reg`).
    XmmReg,
    /// Any 256-bit YMM register (`ymm_reg`).
    YmmReg,
    /// Any 512-bit ZMM register (`zmm_reg`).
    ZmmReg,
}

/// Explicit x86-64 register for inline assembly operands or clobbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AsmReg {
    /// Hardware GPR encoding (`0..=15`: Rax..R15).
    Gpr(u8),
    /// 128-bit XMM register (`0..=31`).
    Xmm(u8),
    /// 256-bit YMM register (`0..=31`).
    Ymm(u8),
    /// 512-bit ZMM register (`0..=31`).
    Zmm(u8),
    /// Non-GPR/non-vector architectural register clobbered via `out(...) _` or `clobber_abi`
    /// (e.g. x87 `st0..7`, MMX `mm0..7`, mask `k0..7`, AMX `tmm0..7`).
    OtherClobber,
}

/// Register constraint for an inline assembly operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AsmRegSpec {
    Explicit(AsmReg),
    Class(AsmRegClass),
}

/// Piece of a Rust `asm!` template string.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum AsmTemplatePiece {
    Str(String),
    Placeholder {
        operand_idx: u16,
        modifier: Option<char>,
    },
}

/// Operand of a `Terminator::InlineAsm`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AsmOperand {
    In {
        reg: AsmRegSpec,
        val: Operand,
        ty: TyId,
    },
    Out {
        reg: AsmRegSpec,
        late: bool,
        place: Option<Place>,
        ty: Option<TyId>,
    },
    InOut {
        reg: AsmRegSpec,
        late: bool,
        in_val: Operand,
        out_place: Option<Place>,
        in_ty: TyId,
        out_ty: Option<TyId>,
    },
    Const(String),
    SymFn(String),
    SymStatic(String),
}

/// Options controlling x86-64 inline assembly semantics and syntax.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct AsmOptions {
    pub att_syntax: bool,
    pub preserves_flags: bool,
    pub pure: bool,
    pub nomem: bool,
    pub readonly: bool,
    pub noreturn: bool,
    pub nostack: bool,
    pub clobber_abi_c: bool,
}

/// Structured x86-64 `asm!` terminator payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineAsmStmt {
    pub template: Vec<AsmTemplatePiece>,
    pub operands: Vec<AsmOperand>,
    pub options: AsmOptions,
    pub target: Option<BlockId>,
    pub unwind: UnwindAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Terminator {
    Goto(BlockId),
    SwitchInt {
        discriminant: Operand,
        targets: SwitchTargets,
    },
    Return,
    Unreachable,
    UnwindResume,
    UnwindTerminate,
    Call {
        callee: Operand,
        args: Vec<Operand>,
        destination: Place,
        target: Option<BlockId>,
        unwind: UnwindAction,
    },
    CallIndirect {
        function: Operand,
        abi: FunctionAbi,
        args: Vec<Operand>,
        destination: Place,
        target: Option<BlockId>,
        unwind: UnwindAction,
    },
    Assert {
        condition: Operand,
        expected: bool,
        message: AssertKind,
        target: BlockId,
        unwind: UnwindAction,
    },
    Drop {
        place: Place,
        target: BlockId,
        unwind: UnwindAction,
    },
    InlineAsm(Box<InlineAsmStmt>),
}

impl Terminator {
    /// Normal edges in source order, including parallel switch arms.
    pub fn normal_successors(&self) -> impl Iterator<Item = BlockId> + '_ {
        let mut cases: &[(u128, BlockId)] = &[];
        let last = match self {
            Self::Goto(target) | Self::Assert { target, .. } | Self::Drop { target, .. } => {
                Some(*target)
            }
            Self::SwitchInt { targets, .. } => {
                cases = &targets.cases;
                Some(targets.otherwise)
            }
            Self::Return | Self::Unreachable | Self::UnwindResume | Self::UnwindTerminate => None,
            Self::Call { target, .. } | Self::CallIndirect { target, .. } => *target,
            Self::InlineAsm(asm) => asm.target,
        };
        cases.iter().map(|&(_, target)| target).chain(last)
    }

    /// Normal (non-unwind) successors.
    pub fn successors(&self) -> Vec<BlockId> {
        self.normal_successors().collect()
    }

    pub fn unwind(&self) -> Option<UnwindAction> {
        match self {
            Self::Call { unwind, .. }
            | Self::CallIndirect { unwind, .. }
            | Self::Assert { unwind, .. }
            | Self::Drop { unwind, .. } => Some(*unwind),
            Self::InlineAsm(asm) => Some(asm.unwind),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockData {
    pub cold_path_hint: bool,
    pub statements: Range<u32>,
    pub terminator: Terminator,
    pub is_cleanup: bool,
}

#[derive(Clone, Debug)]
pub struct Body {
    /// Linker symbol of the function instance this body belongs to.
    pub symbol: String,
    pub locals: Vec<LocalDecl>,
    pub arg_count: usize,
    pub blocks: Vec<BlockData>,
    pub statements: Vec<StatementKind>,
    pub projections: Vec<Vec<ProjectionElem>>,
    pub constants: Vec<Constant>,
    pub data_objects: Vec<DataObject>,
    /// Undefined ELF symbols whose addresses can resolve to zero.
    pub weak_extern_symbols: crate::fx_hash::HashSet<String>,
    pub abi: FunctionAbi,
    pub types: RecordedTypes,
    pub callee_hints: std::collections::BTreeMap<String, CalleeHints>,
    /// Authoritative frontend heap-allocation metadata keyed by MIR `BlockId`
    /// (`LangItem::ExchangeMalloc`, `RawVec`/`Vec`/`String` -> `GrowableBuf`,
    /// `elem_ty`, and `Ty::needs_drop(tcx)`).
    pub call_heap_allocs: Vec<(BlockId, HeapAllocDecl)>,
    /// Wave 3-B: Concrete `(elem_ty, elem_needs_drop)` for monomorphized growable container
    /// methods (`RawVec<T>`, `Vec<T>`, `String`), allowing type-erased `RawVecInner` helpers
    /// inlined into this function to inherit exact `T::needs_drop(tcx)`.
    pub container_elem_info: Option<(TyId, bool)>,
    pub is_cold: bool,
}

impl Body {
    pub fn local(&self, local: LocalId) -> &LocalDecl {
        &self.locals[local.index()]
    }

    pub fn block(&self, block: BlockId) -> &BlockData {
        &self.blocks[block.index()]
    }

    pub fn block_statements(&self, block: BlockId) -> &[StatementKind] {
        let range = &self.blocks[block.index()].statements;
        &self.statements[range.start as usize..range.end as usize]
    }

    pub fn projection(&self, id: ProjectionListId) -> &[ProjectionElem] {
        &self.projections[id.index()]
    }

    pub fn constant(&self, id: ConstantId) -> &Constant {
        &self.constants[id.index()]
    }

    pub fn return_ty(&self) -> TyId {
        self.locals[0].ty
    }

    /// Look up frontend-certified `HeapAllocDecl` metadata for the `Terminator::Call`
    /// in `block`, if any.
    pub fn call_heap_alloc(&self, block: BlockId) -> Option<HeapAllocDecl> {
        self.call_heap_allocs
            .iter()
            .find_map(|&(bb, decl)| (bb == block).then_some(decl))
    }

    /// Predecessor lists over normal edges.
    pub fn predecessors(&self) -> Vec<Vec<BlockId>> {
        let mut predecessors = vec![Vec::new(); self.blocks.len()];
        for (index, block) in self.blocks.iter().enumerate() {
            for successor in block.terminator.normal_successors() {
                predecessors[successor.index()].push(BlockId(index as u32));
            }
        }
        predecessors
    }
}

/// Incremental construction with the pools kept consistent.
#[derive(Debug)]
pub struct BodyBuilder {
    body: Body,
    open_statements: Vec<StatementKind>,
    open_cold_path: bool,
}

impl BodyBuilder {
    pub fn new(symbol: impl Into<String>, abi: FunctionAbi, types: RecordedTypes) -> Self {
        Self {
            body: Body {
                symbol: symbol.into(),
                locals: Vec::new(),
                arg_count: 0,
                blocks: Vec::new(),
                statements: Vec::new(),
                projections: vec![Vec::new()],
                constants: Vec::new(),
                data_objects: Vec::new(),
                weak_extern_symbols: Default::default(),
                abi,
                types,
                callee_hints: std::collections::BTreeMap::new(),
                call_heap_allocs: Vec::new(),
                container_elem_info: None,
                is_cold: false,
            },
            open_statements: Vec::new(),
            open_cold_path: false,
        }
    }

    pub fn types(&mut self) -> &mut RecordedTypes {
        &mut self.body.types
    }

    pub fn add_local(&mut self, decl: LocalDecl) -> LocalId {
        self.body.locals.push(decl);
        LocalId(self.body.locals.len() as u32 - 1)
    }

    pub fn set_arg_count(&mut self, count: usize) {
        self.body.arg_count = count;
    }

    pub fn set_cold(&mut self, cold: bool) {
        self.body.is_cold = cold;
    }

    pub fn set_container_elem_info(&mut self, info: Option<(TyId, bool)>) {
        self.body.container_elem_info = info;
    }

    pub fn record_callee_hints(&mut self, symbol: String, hints: CalleeHints) {
        if hints.noreturn || hints.cold || hints.deallocator {
            let entry = self.body.callee_hints.entry(symbol).or_default();
            entry.noreturn |= hints.noreturn;
            entry.cold |= hints.cold;
            entry.deallocator |= hints.deallocator;
        }
    }

    pub fn record_call_heap_alloc(&mut self, block: BlockId, decl: HeapAllocDecl) {
        if let Some((_, existing)) = self
            .body
            .call_heap_allocs
            .iter_mut()
            .find(|(bb, _)| *bb == block)
        {
            *existing = decl;
        } else {
            self.body.call_heap_allocs.push((block, decl));
        }
    }

    pub fn record_weak_extern(&mut self, symbol: String) {
        self.body.weak_extern_symbols.insert(symbol);
    }

    pub fn add_data_object(&mut self, object: DataObject) {
        if !self
            .body
            .data_objects
            .iter()
            .any(|existing| existing.symbol == object.symbol)
        {
            self.body.data_objects.push(object);
        }
    }

    pub fn add_constant(&mut self, constant: Constant) -> ConstantId {
        if let Some(index) = self
            .body
            .constants
            .iter()
            .position(|existing| *existing == constant)
        {
            return ConstantId(index as u32);
        }
        self.body.constants.push(constant);
        ConstantId(self.body.constants.len() as u32 - 1)
    }

    pub fn projection(&self, id: ProjectionListId) -> &[ProjectionElem] {
        &self.body.projections[id.index()]
    }

    pub fn constant(&self, id: ConstantId) -> Constant {
        self.body.constants[id.index()].clone()
    }

    pub fn add_projection(&mut self, elements: Vec<ProjectionElem>) -> ProjectionListId {
        if elements.is_empty() {
            return ProjectionListId::EMPTY;
        }
        if let Some(index) = self
            .body
            .projections
            .iter()
            .position(|existing| *existing == elements)
        {
            return ProjectionListId(index as u32);
        }
        self.body.projections.push(elements);
        ProjectionListId(self.body.projections.len() as u32 - 1)
    }

    pub fn push_statement(&mut self, statement: StatementKind) {
        self.open_statements.push(statement);
    }

    pub fn open_statements(&self) -> &[StatementKind] {
        &self.open_statements
    }

    pub fn mark_cold_path(&mut self) {
        self.open_cold_path = true;
    }

    /// Closes the open block. Blocks must be finished in `BlockId` order.
    pub fn finish_block(&mut self, terminator: Terminator, is_cleanup: bool) -> BlockId {
        let start = self.body.statements.len() as u32;
        self.body.statements.append(&mut self.open_statements);
        let end = self.body.statements.len() as u32;
        self.body.blocks.push(BlockData {
            cold_path_hint: std::mem::take(&mut self.open_cold_path),
            statements: start..end,
            terminator,
            is_cleanup,
        });
        BlockId(self.body.blocks.len() as u32 - 1)
    }

    pub fn finish(self) -> Body {
        self.body
    }
}

impl fmt::Display for Body {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = String::new();
        let _ = write!(out, "fn {}(", self.symbol);
        for index in 1..=self.arg_count {
            if index > 1 {
                out.push_str(", ");
            }
            let _ = write!(
                out,
                "_{index}: {}",
                self.types.describe(self.locals[index].ty)
            );
        }
        let _ = writeln!(out, ") -> {} {{", self.types.describe(self.return_ty()));
        for (index, local) in self.locals.iter().enumerate().skip(self.arg_count + 1) {
            let name = local
                .name
                .as_deref()
                .map(|name| format!(" // {name}"))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "    let _{index}: {};{name}",
                self.types.describe(local.ty)
            );
        }
        for (index, block) in self.blocks.iter().enumerate() {
            let cleanup = if block.is_cleanup { " (cleanup)" } else { "" };
            let _ = writeln!(out, "  bb{index}{cleanup}: {{");
            for statement in self.block_statements(BlockId(index as u32)) {
                let _ = writeln!(out, "    {};", self.statement_text(statement));
            }
            let _ = writeln!(out, "    {};", self.terminator_text(&block.terminator));
            let _ = writeln!(out, "  }}");
        }
        out.push('}');
        formatter.write_str(&out)
    }
}

impl Body {
    pub fn place_text(&self, place: Place) -> String {
        let mut text = format!("_{}", place.local.0);
        for element in self.projection(place.projection) {
            text = match element {
                ProjectionElem::Field(field, _) => format!("{text}.{}", field.0),
                ProjectionElem::Deref => format!("(*{text})"),
                ProjectionElem::Index(local) => format!("{text}[_{}]", local.0),
                ProjectionElem::ConstantIndex { offset, .. } => format!("{text}[{offset}]"),
                ProjectionElem::Subslice { from, to, .. } => format!("{text}[{from}..{to}]"),
                ProjectionElem::Downcast(variant) => format!("({text} as variant#{})", variant.0),
            };
        }
        text
    }

    pub fn operand_text(&self, operand: &Operand) -> String {
        match operand {
            Operand::Copy(place) => self.place_text(*place),
            Operand::Move(place) => format!("move {}", self.place_text(*place)),
            Operand::Constant(id) => {
                let constant = self.constant(*id);
                match &constant.kind {
                    ConstantKind::Address { symbol, addend } => format!("&{symbol}{addend:+}"),
                    ConstantKind::Scalar(bits) => {
                        format!("const {bits}_{}", self.types.describe(constant.ty))
                    }
                    ConstantKind::ZeroSized => {
                        format!("const ZST::{}", self.types.describe(constant.ty))
                    }
                    ConstantKind::Function(Callee::Function { symbol, .. }) => {
                        format!("const fn {symbol}")
                    }
                    ConstantKind::Function(Callee::RuntimeComparison(comparison)) => {
                        format!("const runtime {}", comparison.symbol())
                    }
                    ConstantKind::Function(Callee::Intrinsic { name }) => {
                        format!("const intrinsic {name}")
                    }
                }
            }
        }
    }

    fn statement_text(&self, statement: &StatementKind) -> String {
        match statement {
            StatementKind::Assign(place, rvalue) => {
                let rvalue = match rvalue {
                    Rvalue::Use(operand) => self.operand_text(operand),
                    Rvalue::Expect(op, value) => format!("Expect({}, {value})", self.operand_text(op)),
                    Rvalue::Opaque(operand) => format!("Opaque({})", self.operand_text(operand)),
                    Rvalue::Ref(kind, place) => format!("&{kind:?} {}", self.place_text(*place)),
                    Rvalue::RawPointer(mutability, place) => {
                        format!("&raw {mutability:?} {}", self.place_text(*place))
                    }
                    Rvalue::BinaryOp(op, lhs, rhs) => {
                        format!(
                            "{op:?}({}, {})",
                            self.operand_text(lhs),
                            self.operand_text(rhs)
                        )
                    }
                    Rvalue::UnaryOp(op, operand) => {
                        format!("{op:?}({})", self.operand_text(operand))
                    }
                    Rvalue::IntegerIntrinsic(op, operands) => {
                        let operands: Vec<_> = operands
                            .iter()
                            .map(|operand| self.operand_text(operand))
                            .collect();
                        format!("{op:?}({})", operands.join(", "))
                    }
                    Rvalue::FloatIntrinsic(op, operands) => {
                        let operands: Vec<_> = operands
                            .iter()
                            .map(|operand| self.operand_text(operand))
                            .collect();
                        format!("{op:?}({})", operands.join(", "))
                    }
                    Rvalue::Simd128(op, operands) => {
                        let operands: Vec<_> = operands
                            .iter()
                            .map(|operand| self.operand_text(operand))
                            .collect();
                        format!("simd128.{op:?}({})", operands.join(", "))
                    }
                    Rvalue::SimdWide { bits, op, args } => {
                        let operands: Vec<_> = args
                            .iter()
                            .map(|operand| self.operand_text(operand))
                            .collect();
                        format!("simd{bits}.{op:?}({})", operands.join(", "))
                    }
                    Rvalue::Cast(kind, operand, ty) => {
                        format!(
                            "{} as {} ({kind:?})",
                            self.operand_text(operand),
                            self.types.describe(*ty)
                        )
                    }
                    Rvalue::Repeat(operand, length) => {
                        format!("[{}; {length}]", self.operand_text(operand))
                    }
                    Rvalue::Aggregate(kind, operands) => {
                        let operands: Vec<String> = operands
                            .iter()
                            .map(|operand| self.operand_text(operand))
                            .collect();
                        format!("{kind:?}({})", operands.join(", "))
                    }
                    Rvalue::Discriminant(place) => {
                        format!("discriminant({})", self.place_text(*place))
                    }
                    Rvalue::Len(place) => format!("Len({})", self.place_text(*place)),
                    Rvalue::ThreadLocalRef { symbol } => format!("thread_local_address({symbol})"),
                    Rvalue::Unsupported(what) => format!("<unsupported {what}>"),
                };
                format!("{} = {rvalue}", self.place_text(*place))
            }
            StatementKind::Assume(predicate) => format!("assume({})", self.operand_text(predicate)),
            StatementKind::CopyNonOverlapping {
                src,
                dst,
                count,
                element_size,
            } => format!(
                "copy_nonoverlapping({}, {}, {}, element_size={element_size})",
                self.operand_text(src),
                self.operand_text(dst),
                self.operand_text(count)
            ),
            StatementKind::StorageLive(local) => format!("StorageLive(_{})", local.0),
            StatementKind::StorageDead(local) => format!("StorageDead(_{})", local.0),
            StatementKind::SetDiscriminant(place, variant) => {
                format!("discriminant({}) = {}", self.place_text(*place), variant.0)
            }
            StatementKind::Nop => "nop".to_owned(),
        }
    }

    fn terminator_text(&self, terminator: &Terminator) -> String {
        match terminator {
            Terminator::Goto(target) => format!("goto -> bb{}", target.0),
            Terminator::SwitchInt {
                discriminant,
                targets,
            } => {
                let cases: Vec<String> = targets
                    .cases
                    .iter()
                    .map(|(value, target)| format!("{value}: bb{}", target.0))
                    .collect();
                format!(
                    "switchInt({}) -> [{}, otherwise: bb{}]",
                    self.operand_text(discriminant),
                    cases.join(", "),
                    targets.otherwise.0
                )
            }
            Terminator::Return => "return".to_owned(),
            Terminator::Unreachable => "unreachable".to_owned(),
            Terminator::UnwindResume => "resume".to_owned(),
            Terminator::UnwindTerminate => "terminate".to_owned(),
            Terminator::Call {
                callee,
                args,
                destination,
                target,
                unwind,
            } => {
                let args: Vec<String> = args.iter().map(|arg| self.operand_text(arg)).collect();
                let target =
                    target.map_or("diverges".to_owned(), |target| format!("bb{}", target.0));
                format!(
                    "{} = {}({}) -> [return: {target}, unwind: {unwind:?}]",
                    self.place_text(*destination),
                    self.operand_text(callee),
                    args.join(", ")
                )
            }
            Terminator::CallIndirect {
                function,
                abi,
                args,
                destination,
                target,
                unwind,
            } => {
                let args: Vec<String> = args.iter().map(|arg| self.operand_text(arg)).collect();
                let target =
                    target.map_or("diverges".to_owned(), |target| format!("bb{}", target.0));
                format!(
                    "{} = indirect {}({}) [{abi:?}] -> [return: {target}, unwind: {unwind:?}]",
                    self.place_text(*destination),
                    self.operand_text(function),
                    args.join(", ")
                )
            }
            Terminator::Assert {
                condition,
                expected,
                message,
                target,
                unwind,
            } => format!(
                "assert({}{}, {message:?}) -> [success: bb{}, unwind: {unwind:?}]",
                if *expected { "" } else { "!" },
                self.operand_text(condition),
                target.0
            ),
            Terminator::Drop {
                place,
                target,
                unwind,
            } => {
                format!(
                    "drop({}) -> [return: bb{}, unwind: {unwind:?}]",
                    self.place_text(*place),
                    target.0
                )
            }
            Terminator::InlineAsm(asm) => {
                let target = asm
                    .target
                    .map_or("diverges".to_owned(), |target| format!("bb{}", target.0));
                format!(
                    "asm!(ops={}, att={}) -> [return: {target}, unwind: {:?}]",
                    asm.operands.len(),
                    asm.options.att_syntax,
                    asm.unwind
                )
            }
        }
    }
}
