use kfrc_body::{BinaryOp, CastKind, FloatIntrinsic, SimdOp, UnaryOp};

use crate::alias::AliasDomain;

/// Instruction flags packed into 1 byte inside `InstRec`.
pub mod inst_flags {
    pub const NONE: u8 = 0;
    /// Marked dead; skipped during compaction and lowering.
    pub const DEAD: u8 = 1 << 0;
    /// Has observable side effects or cannot be speculatively hoisted/removed.
    pub const PINNED: u8 = 1 << 1;
    /// Integer operation is signed (for Div/Rem/Shr/Cmp/SExt).
    pub const SIGNED: u8 = 1 << 2;
    /// Same-type MIR assignment. Never set on a raw memory intrinsic.
    pub const TYPED_COPY: u8 = 1 << 3;
    /// The typed assignment consumed its source place (not a physical lifetime end).
    pub const MOVED_SOURCE: u8 = 1 << 4;
}

/// All semantic (S-IR) and layout-ready (L-IR) opcodes. Fits in 1 byte.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Opcode {
    /// Entry function parameter (`aux` = param index).
    Param = 0,
    /// Block argument (`aux` = param index within its owning block).
    BlockParam = 1,
    /// Constant scalar/unit (`aux` = `ConstId`).
    Const = 2,
    /// Address of a named symbol (`aux` = `SymbolId`).
    SymbolAddr = 3,
    /// Address of a thread-local symbol (`aux` = `SymbolId`).
    TlsAddr = 4,
    /// Pure value copy / identity (eliminated during forward reduction).
    Copy = 5,
    /// Optimization barrier (`black_box`); pinned.
    Opaque = 6,

    // --- Scalar arithmetic, bitwise, comparison, casts ---
    /// Binary op (`aux` = encoded `BinaryOp` discriminant, `a` = lhs, `b` = rhs).
    BinOp = 10,
    /// Unary op (`aux` = encoded `UnaryOp` discriminant, `a` = operand).
    UnaryOp = 11,
    /// Checked binary op producing a 2-field tuple `(result, overflowed: bool)`.
    CheckedBinOp = 12,
    /// Scalar / pointer / transmute cast (`aux` = encoded `CastKind`, `a` = operand).
    Cast = 13,
    /// Integer intrinsic (`aux` = `IntrinsicId`, `a`/`b` = extra range).
    IntIntrinsic = 14,
    /// Conditional select (`aux` = cond `ValueId`, `a` = then_val, `b` = else_val).
    Select = 15,
    /// Floating-point intrinsic (`aux` = encoded `FloatIntrinsic`, `a`/`b` = extra range).
    FloatIntrinsic = 16,
    /// 1-operand pure SSA SIMD vector op (`aux` = `SimdOp::to_payload()`, `a` = src, `b` = 0).
    /// Covers `Splat8..64`, `Bitmask8..64`, `ShrU*Imm`, `Shl16Imm`, `AesImc`, `AesKeygenAssist`,
    /// `VcvtPh2Ps`, `VcvtPs2Ph`.
    VecUnary = 17,
    /// 2-operand pure SSA SIMD vector op (`aux` = `SimdOp::to_payload()`, `a` = lhs, `b` = rhs).
    /// Covers bitwise/arithmetic/cmp/min/max/shuffle/pclmul/aes/pack/perm2x128/shl32.
    VecBinOp = 18,
    /// 3-operand pure SSA SIMD vector op (`aux` = `SimdOp::to_payload()`, `extra[a..a+3]`).
    /// Covers `Sha256Rnds2(cdgh, abef, wk)`.
    VecOp3 = 19,

    // --- First-class Rust semantic values (eliminated before machine codegen) ---
    /// Construct a product/tuple/struct/array value (`a` = extra_start, `b` = field_count).
    MakeAggregate = 20,
    /// Extract logical field `aux` from product value `a`.
    Field = 21,
    /// Pure functional update: product `a` with field `aux` replaced by `b`.
    UpdateField = 22,
    /// Construct an enum value of variant `aux` with payload fields in `extra[a..a+b]`.
    MakeVariant = 23,
    /// Read logical source discriminant of enum value `a`.
    Discriminant = 24,
    /// Extract payload field `b` of known active variant `aux` from enum `a`.
    VariantPayload = 25,
    /// Construct a fat slice pointer `(ptr: a, len: b)`.
    MakeSlice = 26,
    /// Extract data pointer from fat slice `a`.
    SlicePtr = 27,
    /// Extract element length from fat slice `a`.
    SliceLen = 28,

    // --- Addressable memory & Rust borrow / bounds / heap semantics ---
    /// Address of stack slot `aux` (`SlotId`).
    SlotAddr = 30,
    /// Address of field at byte offset `aux` (or logical field in S-IR) from base `a`.
    FieldAddr = 31,
    /// Address of element `b` (index) with element stride `aux` from base `a`.
    IndexAddr = 32,
    /// Typed load from address `a` (byte offset `aux`, alias domain in `rec.alias`).
    Load = 33,
    /// Typed store of value `b` to address `a` (byte offset `aux`, alias domain in `rec.alias`).
    Store = 34,
    /// Non-overlapping typed copy (`aux` = elem_size, `extra[a..a+3]` = `[dst, src, count]`).
    CopyBytes = 35,
    /// Explicit escape marker: records that domain `rec.alias` escapes to `SharedUnknown`.
    Escape = 37,
    /// Semantic bounds check: traps if unsigned `a >= b` (index `a`, len `b`).
    BoundsCheck = 38,
    /// Assumption: `a` is guaranteed true (UB otherwise); feeds `ValueFact` propagation.
    Assume = 39,
    /// Semantic heap allocation (`a` = byte size, `b` = align); eligible for heap-to-stack elision.
    HeapAlloc = 40,
    /// Semantic heap deallocation (`a` = ptr, `b` = size).
    HeapFree = 41,
    /// S-IR local stack slot lifetime start (`aux` = `SlotId`, `rust-semantics.md` §A5).
    StorageLive = 47,
    /// S-IR local stack slot lifetime end (`aux` = `SlotId`, `rust-semantics.md` §A5).
    StorageDead = 48,

    // --- Calls ---
    /// Direct call to `CalleeId(aux)`, arguments in `extra[a..a+b]`.
    Call = 50,
    /// Indirect call through function pointer `extra[a]`, args in `extra[a+1..a+b]`, `aux` = abi idx.
    CallIndirect = 51,
    /// Inline x86-64 assembly (`aux` = index into `Function::inline_asms`, operands in `extra[a..a+b]`).
    InlineAsm = 52,

    // --- Low-level layout / machine helper ops (introduced during layout lowering) ---
    /// Extract physical 64-bit word `aux` from a multi-word SSA aggregate/pair `a`.
    ExtractWord = 60,
    /// Pack 2 physical 64-bit words `(a, b)` into a ScalarPair / 128-bit value.
    PackWords = 61,
}

/// Which fields in a packed instruction are value IDs, not immediates or pool indices.
#[derive(Clone, Copy)]
pub(super) enum OperandLayout {
    None,
    Unary,
    Binary,
    Select,
    Extra,
}

impl Opcode {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Param),
            1 => Some(Self::BlockParam),
            2 => Some(Self::Const),
            3 => Some(Self::SymbolAddr),
            4 => Some(Self::TlsAddr),
            5 => Some(Self::Copy),
            6 => Some(Self::Opaque),
            10 => Some(Self::BinOp),
            11 => Some(Self::UnaryOp),
            12 => Some(Self::CheckedBinOp),
            13 => Some(Self::Cast),
            14 => Some(Self::IntIntrinsic),
            15 => Some(Self::Select),
            16 => Some(Self::FloatIntrinsic),
            17 => Some(Self::VecUnary),
            18 => Some(Self::VecBinOp),
            19 => Some(Self::VecOp3),
            20 => Some(Self::MakeAggregate),
            21 => Some(Self::Field),
            22 => Some(Self::UpdateField),
            23 => Some(Self::MakeVariant),
            24 => Some(Self::Discriminant),
            25 => Some(Self::VariantPayload),
            26 => Some(Self::MakeSlice),
            27 => Some(Self::SlicePtr),
            28 => Some(Self::SliceLen),
            30 => Some(Self::SlotAddr),
            31 => Some(Self::FieldAddr),
            32 => Some(Self::IndexAddr),
            33 => Some(Self::Load),
            34 => Some(Self::Store),
            35 => Some(Self::CopyBytes),
            37 => Some(Self::Escape),
            38 => Some(Self::BoundsCheck),
            39 => Some(Self::Assume),
            40 => Some(Self::HeapAlloc),
            41 => Some(Self::HeapFree),
            47 => Some(Self::StorageLive),
            48 => Some(Self::StorageDead),
            50 => Some(Self::Call),
            51 => Some(Self::CallIndirect),
            52 => Some(Self::InlineAsm),
            60 => Some(Self::ExtractWord),
            61 => Some(Self::PackWords),
            _ => None,
        }
    }

    #[inline]
    pub const fn is_pure_for_gvn(self) -> bool {
        matches!(
            self,
            Self::Const
                | Self::SymbolAddr
                | Self::BinOp
                | Self::UnaryOp
                | Self::Cast
                | Self::Select
                | Self::VecUnary
                | Self::VecBinOp
                | Self::VecOp3
                | Self::MakeAggregate
                | Self::Field
                | Self::UpdateField
                | Self::MakeVariant
                | Self::Discriminant
                | Self::VariantPayload
                | Self::MakeSlice
                | Self::SlicePtr
                | Self::SliceLen
                | Self::SlotAddr
                | Self::FieldAddr
                | Self::IndexAddr
                | Self::ExtractWord
                | Self::PackWords
        )
    }

    #[inline]
    pub const fn has_side_effects(self) -> bool {
        matches!(
            self,
            Self::Opaque
                | Self::Store
                | Self::CopyBytes
                | Self::Escape
                | Self::BoundsCheck
                | Self::Assume
                | Self::HeapAlloc
                | Self::HeapFree
                | Self::StorageLive
                | Self::StorageDead
                | Self::Call
                | Self::CallIndirect
                | Self::InlineAsm
        )
    }

    #[inline]
    pub(super) const fn operands(self) -> OperandLayout {
        match self {
            Self::Param
            | Self::BlockParam
            | Self::Const
            | Self::SymbolAddr
            | Self::TlsAddr
            | Self::SlotAddr
            | Self::StorageLive
            | Self::StorageDead => OperandLayout::None,
            Self::Copy
            | Self::Opaque
            | Self::UnaryOp
            | Self::Cast
            | Self::VecUnary
            | Self::Field
            | Self::Discriminant
            | Self::VariantPayload
            | Self::SlicePtr
            | Self::SliceLen
            | Self::FieldAddr
            | Self::Load
            | Self::Escape
            | Self::Assume
            | Self::ExtractWord => OperandLayout::Unary,
            Self::BinOp
            | Self::CheckedBinOp
            | Self::VecBinOp
            | Self::UpdateField
            | Self::MakeSlice
            | Self::IndexAddr
            | Self::Store
            | Self::BoundsCheck
            | Self::HeapAlloc
            | Self::PackWords => OperandLayout::Binary,
            Self::Select => OperandLayout::Select,
            Self::IntIntrinsic
            | Self::FloatIntrinsic
            | Self::VecOp3
            | Self::MakeAggregate
            | Self::MakeVariant
            | Self::CopyBytes
            | Self::HeapFree
            | Self::Call
            | Self::CallIndirect
            | Self::InlineAsm => OperandLayout::Extra,
        }
    }

    #[inline]
    pub const fn uses_extra_slice(self) -> bool {
        matches!(self.operands(), OperandLayout::Extra)
    }

    /// True for high-level semantic IR (L1 `SirFunction`) opcodes that MUST be
    /// lowered before sealing into `LirFunction` (L2).
    #[inline]
    pub const fn is_sir_only(self) -> bool {
        matches!(
            self,
            Self::MakeVariant
                | Self::Discriminant
                | Self::VariantPayload
                | Self::Field
                | Self::UpdateField
                | Self::MakeAggregate
                | Self::MakeSlice
                | Self::SlicePtr
                | Self::SliceLen
                | Self::BoundsCheck
                | Self::HeapAlloc
                | Self::HeapFree
                | Self::StorageLive
                | Self::StorageDead
                | Self::Escape
                | Self::Assume
        )
    }
}

/// Fixed 16-byte flat instruction record. Zero heap pointers, cache-line friendly.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InstRec {
    pub op: Opcode,
    pub flags: u8,
    /// Saturating use count (`0..=255`). Replaces 32+ byte doubly-linked use-lists.
    pub uses: u8,
    /// Static Rust alias domain (O(1) alias disambiguation).
    pub alias: AliasDomain,
    pub aux: u32,
    pub a: u32,
    pub b: u32,
}

const _: () = assert!(std::mem::size_of::<InstRec>() == 16);

impl InstRec {
    #[inline]
    pub const fn new(op: Opcode, alias: AliasDomain, aux: u32, a: u32, b: u32) -> Self {
        let flags = if op.has_side_effects() {
            inst_flags::PINNED
        } else {
            inst_flags::NONE
        };
        Self {
            op,
            flags,
            uses: 0,
            alias,
            aux,
            a,
            b,
        }
    }

    /// Construct an `Opcode::BinOp` instruction that automatically enforces the
    /// `PINNED` contract for trapping integer operations (`Div`, `DivExact`, `Rem`)
    /// and sets `SIGNED` when requested.
    #[inline]
    pub fn binop(bop: BinaryOp, signed: bool, a: u32, b: u32) -> Self {
        let mut flags = inst_flags::NONE;
        if bop.may_trap() {
            flags |= inst_flags::PINNED;
        }
        if signed {
            flags |= inst_flags::SIGNED;
        }
        Self {
            op: Opcode::BinOp,
            flags,
            uses: 0,
            alias: AliasDomain::NONE,
            aux: encode_binop(bop),
            a,
            b,
        }
    }

    #[inline]
    pub const fn is_dead(self) -> bool {
        (self.flags & inst_flags::DEAD) != 0
    }

    #[inline]
    pub const fn is_pinned(self) -> bool {
        (self.flags & inst_flags::PINNED) != 0
    }

    /// A load cannot move across a lifetime boundary, trap or other
    /// ordered effect. Stores are checked separately by alias domain.
    #[inline]
    pub const fn blocks_load_motion(self) -> bool {
        !matches!(self.op, Opcode::Store) && (self.is_pinned() || self.op.has_side_effects())
    }

    #[inline]
    pub const fn is_signed(self) -> bool {
        (self.flags & inst_flags::SIGNED) != 0
    }

    #[inline]
    pub fn mark_dead(&mut self) {
        self.flags |= inst_flags::DEAD;
    }

    #[inline]
    pub fn dec_use(&mut self) {
        if self.uses < u8::MAX {
            self.uses = self.uses.saturating_sub(1);
        }
    }
}

/// Compact semantic fact stored in a side column (`Function::facts`), avoiding
/// node-count inflation from explicit `Observe`/`Require` IR nodes.

/// Compact `BinaryOp` <-> `u32` encoding for `InstRec::aux`.
pub fn encode_binop(op: BinaryOp) -> u32 {
    match op {
        BinaryOp::Add => 0,
        BinaryOp::AddUnchecked => 1,
        BinaryOp::AddWithOverflow => 2,
        BinaryOp::Sub => 3,
        BinaryOp::SubUnchecked => 4,
        BinaryOp::SubWithOverflow => 5,
        BinaryOp::Mul => 6,
        BinaryOp::MulUnchecked => 7,
        BinaryOp::MulWithOverflow => 8,
        BinaryOp::Div => 9,
        BinaryOp::DivExact => 10,
        BinaryOp::Rem => 11,
        BinaryOp::BitXor => 12,
        BinaryOp::BitAnd => 13,
        BinaryOp::BitOr => 14,
        BinaryOp::BitOrDisjoint => 15,
        BinaryOp::Shl => 16,
        BinaryOp::ShlUnchecked => 17,
        BinaryOp::Shr => 18,
        BinaryOp::ShrUnchecked => 19,
        BinaryOp::Eq => 20,
        BinaryOp::Lt => 21,
        BinaryOp::Le => 22,
        BinaryOp::Ne => 23,
        BinaryOp::Ge => 24,
        BinaryOp::Gt => 25,
        BinaryOp::Cmp => 26,
        BinaryOp::Offset => 27,
    }
}

pub fn try_decode_binop(raw: u32) -> Option<BinaryOp> {
    Some(match raw {
        0 => BinaryOp::Add,
        1 => BinaryOp::AddUnchecked,
        2 => BinaryOp::AddWithOverflow,
        3 => BinaryOp::Sub,
        4 => BinaryOp::SubUnchecked,
        5 => BinaryOp::SubWithOverflow,
        6 => BinaryOp::Mul,
        7 => BinaryOp::MulUnchecked,
        8 => BinaryOp::MulWithOverflow,
        9 => BinaryOp::Div,
        10 => BinaryOp::DivExact,
        11 => BinaryOp::Rem,
        12 => BinaryOp::BitXor,
        13 => BinaryOp::BitAnd,
        14 => BinaryOp::BitOr,
        15 => BinaryOp::BitOrDisjoint,
        16 => BinaryOp::Shl,
        17 => BinaryOp::ShlUnchecked,
        18 => BinaryOp::Shr,
        19 => BinaryOp::ShrUnchecked,
        20 => BinaryOp::Eq,
        21 => BinaryOp::Lt,
        22 => BinaryOp::Le,
        23 => BinaryOp::Ne,
        24 => BinaryOp::Ge,
        25 => BinaryOp::Gt,
        26 => BinaryOp::Cmp,
        27 => BinaryOp::Offset,
        _ => return None,
    })
}

pub fn decode_binop(raw: u32) -> BinaryOp {
    try_decode_binop(raw).unwrap_or_else(|| unreachable!("invalid encoded BinaryOp tag {raw}"))
}

pub fn encode_unop(op: UnaryOp) -> u32 {
    match op {
        UnaryOp::Not => 0,
        UnaryOp::Neg => 1,
        UnaryOp::PtrMetadata => 2,
    }
}

pub fn try_decode_unop(raw: u32) -> Option<UnaryOp> {
    Some(match raw {
        0 => UnaryOp::Not,
        1 => UnaryOp::Neg,
        2 => UnaryOp::PtrMetadata,
        _ => return None,
    })
}

pub fn decode_unop(raw: u32) -> UnaryOp {
    try_decode_unop(raw).unwrap_or_else(|| unreachable!("invalid encoded UnaryOp tag {raw}"))
}

pub fn encode_cast(kind: CastKind) -> u32 {
    match kind {
        CastKind::IntToInt => 0,
        CastKind::IntToFloat => 1,
        CastKind::FloatToInt => 2,
        CastKind::FloatToFloat => 3,
        CastKind::PtrToPtr => 4,
        CastKind::Transmute => 5,
        CastKind::Other => 6,
    }
}

pub fn try_decode_cast(raw: u32) -> Option<CastKind> {
    Some(match raw {
        0 => CastKind::IntToInt,
        1 => CastKind::IntToFloat,
        2 => CastKind::FloatToInt,
        3 => CastKind::FloatToFloat,
        4 => CastKind::PtrToPtr,
        5 => CastKind::Transmute,
        6 => CastKind::Other,
        _ => return None,
    })
}

pub fn decode_cast(raw: u32) -> CastKind {
    try_decode_cast(raw).unwrap_or_else(|| unreachable!("invalid encoded CastKind tag {raw}"))
}

pub fn encode_float_intrinsic(op: FloatIntrinsic) -> u32 {
    match op {
        FloatIntrinsic::Abs => 0,
        FloatIntrinsic::Sqrt => 1,
        FloatIntrinsic::Floor => 2,
        FloatIntrinsic::Ceil => 3,
        FloatIntrinsic::Trunc => 4,
        FloatIntrinsic::Round => 5,
        FloatIntrinsic::RoundTiesEven => 6,
        FloatIntrinsic::CopySign => 7,
        FloatIntrinsic::MinNum => 8,
        FloatIntrinsic::MaxNum => 9,
        FloatIntrinsic::Minimum => 10,
        FloatIntrinsic::Maximum => 11,
        FloatIntrinsic::Fma => 12,
        FloatIntrinsic::FloatToIntUnchecked => 13,
    }
}

pub fn try_decode_float_intrinsic(raw: u32) -> Option<FloatIntrinsic> {
    Some(match raw {
        0 => FloatIntrinsic::Abs,
        1 => FloatIntrinsic::Sqrt,
        2 => FloatIntrinsic::Floor,
        3 => FloatIntrinsic::Ceil,
        4 => FloatIntrinsic::Trunc,
        5 => FloatIntrinsic::Round,
        6 => FloatIntrinsic::RoundTiesEven,
        7 => FloatIntrinsic::CopySign,
        8 => FloatIntrinsic::MinNum,
        9 => FloatIntrinsic::MaxNum,
        10 => FloatIntrinsic::Minimum,
        11 => FloatIntrinsic::Maximum,
        12 => FloatIntrinsic::Fma,
        13 => FloatIntrinsic::FloatToIntUnchecked,
        _ => return None,
    })
}

pub fn decode_float_intrinsic(raw: u32) -> FloatIntrinsic {
    try_decode_float_intrinsic(raw)
        .unwrap_or_else(|| unreachable!("invalid encoded FloatIntrinsic tag {raw}"))
}

#[inline]
pub fn encode_simd_op(op: SimdOp) -> u32 {
    op.to_payload()
}

pub fn decode_simd_op(raw: u32) -> SimdOp {
    SimdOp::from_payload(raw)
        .unwrap_or_else(|| unreachable!("invalid encoded SimdOp payload {raw}"))
}

#[inline]
pub fn encode_simd128(op: SimdOp) -> u32 {
    encode_simd_op(op)
}

#[inline]
pub fn decode_simd128(raw: u32) -> SimdOp {
    decode_simd_op(raw)
}

