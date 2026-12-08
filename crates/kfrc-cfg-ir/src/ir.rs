//! Flat, cache-friendly RPO CFG-SSA Semantic IR (`kfrc-cfg`).
//!
//! Design choices from first principles:
//! 1. **No Sea of Nodes**: Explicit basic blocks stored in Reverse Post-Order (RPO)
//!    with MLIR/Turboshaft-style **block arguments** instead of Phi nodes.
//! 2. **16-byte fixed `InstRec`**: Contiguous `Vec<InstRec>` arena with zero per-node
//!    heap allocation and no bidirectional use-lists (1-byte saturating use count).
//! 3. **Value-first Rust semantics**: Aggregates, enums, and slices are first-class
//!    SSA values until layout lowering. Only address-taken or dynamically-indexed
//!    locals materialize a `StackSlot`.
//! 4. **Side-column semantic facts**: Value ranges, active enum variants, non-null,
//!    and slice lengths live in a compact `Vec<ValueFact>` side column instead of
//!    inflating the IR with explicit `Observe`/`Require` node trees.

use std::fmt;
use std::ops::Range;

use kfrc_body::{
    AsmOptions, AsmRegSpec, AsmTemplatePiece, BinaryOp, CastKind, DataObject, FloatIntrinsic,
    FunctionAbi, IntegerIntrinsic, RecordedTypes, Simd128Op, TyId, TypeShape, UnaryOp,
};

use crate::alias::{AliasDomain, EscapeState};

macro_rules! id_type {
    ($($name:ident),* $(,)?) => {$(
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
        pub struct $name(pub u32);

        impl $name {
            pub const NONE: Self = Self(u32::MAX);

            #[inline]
            pub const fn index(self) -> usize {
                self.0 as usize
            }

            #[inline]
            pub const fn is_valid(self) -> bool {
                self.0 != u32::MAX
            }
        }
    )*};
}

id_type!(ValueId, BlockId, SlotId, CalleeId, SymbolId, ConstId);

/// Instruction flags packed into 1 byte inside `InstRec`.
pub mod inst_flags {
    pub const NONE: u8 = 0;
    /// Marked dead; skipped during compaction and lowering.
    pub const DEAD: u8 = 1 << 0;
    /// Has observable side effects or cannot be speculatively hoisted/removed.
    pub const PINNED: u8 = 1 << 1;
    /// Integer operation is signed (for Div/Rem/Shr/Cmp/SExt).
    pub const SIGNED: u8 = 1 << 2;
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
    /// 128-bit integer SIMD op (`aux` = `Simd128Op::to_payload()`, `a`/`b` = extra range).
    Simd128 = 17,
    /// Native 256-bit (AVX2 `ymm`) or 512-bit (AVX-512 `zmm`) integer SIMD op:
    /// `aux` = `encode_simd_wide(is_512, op)`.
    /// - Vector-producing ops (`!op.is_bitmask()`): `extra[a..a+3] = [dst_addr, lhs_addr, rhs_addr]`.
    /// - Bitmask ops (`op.is_bitmask()`): `extra[a..a+1] = [src_addr]`, returns scalar `u32`.
    SimdWide = 18,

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

impl Opcode {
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
                | Self::SimdWide
                | Self::Escape
                | Self::BoundsCheck
                | Self::Assume
                | Self::HeapAlloc
                | Self::HeapFree
                | Self::Call
                | Self::CallIndirect
                | Self::InlineAsm
        )
    }

    #[inline]
    pub const fn uses_extra_slice(self) -> bool {
        matches!(
            self,
            Self::IntIntrinsic
                | Self::FloatIntrinsic
                | Self::Simd128
                | Self::SimdWide
                | Self::MakeAggregate
                | Self::MakeVariant
                | Self::CopyBytes
                | Self::Call
                | Self::CallIndirect
                | Self::InlineAsm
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

    #[inline]
    pub const fn is_dead(self) -> bool {
        (self.flags & inst_flags::DEAD) != 0
    }

    #[inline]
    pub const fn is_pinned(self) -> bool {
        (self.flags & inst_flags::PINNED) != 0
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

/// Stack slot declaration. Only created when a local is address-taken,
/// dynamically indexed, or requires indirect memory ABI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackSlotDecl {
    pub ty: TyId,
    pub size: u32,
    pub align: u32,
    pub alias: AliasDomain,
    pub is_indirect_ret: bool,
}

/// Exact compiler-synthesized atomic intrinsic identity (set only by the frontend
/// on exact crate-private runtime symbols, never inferred from user symbol names).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AtomicCallKind {
    Fence,
    Load { bytes: u8, signed: bool },
    Store { bytes: u8, seq_cst: bool },
}

/// Target of a direct call in S-IR/L-IR.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CalleeDecl {
    pub symbol: String,
    pub abi: FunctionAbi,
    pub calling_conv: CallingConv,
    pub atomic_kind: Option<AtomicCallKind>,
}

/// Calling convention selected for a function.
///
/// Public / `extern` / address-taken functions use `SysV`. Crate-internal functions
/// can opt into `InternalFast` (up to 6 GPR arg words + 4 GPR return words, zero stack
/// spilling for medium aggregates) or `DualChannelResult` (Ok value in hot registers,
/// tag in dedicated register/flag, Err written to cold out-slot).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CallingConv {
    #[default]
    SysV,
    /// Specialized internal convention for `Result<T, E>`-shaped returns.
    DualChannelResult {
        ok_variant: u32,
        err_variant: u32,
    },
}

/// Constant payload stored in `Function::consts`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ConstData {
    Scalar(u128),
    ZeroSized,
    SymbolAddress { symbol: SymbolId, addend: i64 },
}

/// Jump target with explicit SSA block arguments (`edge_args[args.start..args.end]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct JumpTarget {
    pub block: BlockId,
    pub args: RangeU32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct RangeU32 {
    pub start: u32,
    pub len: u32,
}

impl RangeU32 {
    pub const EMPTY: Self = Self { start: 0, len: 0 };

    #[inline]
    pub const fn new(start: u32, len: u32) -> Self {
        Self { start, len }
    }

    #[inline]
    pub const fn as_usize_range(self) -> Range<usize> {
        self.start as usize..(self.start + self.len) as usize
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.len == 0
    }
}

/// Control-flow terminator at the end of a basic block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Terminator {
    /// Unconditional branch passing block arguments.
    Goto(JumpTarget),
    /// Conditional branch on boolean/integer `cond != 0`.
    Branch {
        cond: ValueId,
        then_target: JumpTarget,
        else_target: JumpTarget,
    },
    /// Multi-way integer switch.
    Switch {
        discriminant: ValueId,
        cases: Vec<(u64, JumpTarget)>,
        otherwise: JumpTarget,
    },
    /// Return optional SSA value (`None` for unit/ZST).
    Return(Option<ValueId>),
    /// Explicit trap / panic abort (always classified as cold).
    Trap { reason: TrapKind },
    /// Statically unreachable (source UB if reached).
    Unreachable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrapKind {
    BoundsCheck,
    Overflow,
    DivByZero,
    AssertFailed,
    UnwindAbort,
}

impl Terminator {
    pub fn for_each_target(&self, mut f: impl FnMut(JumpTarget)) {
        match self {
            Self::Goto(t) => f(*t),
            Self::Branch {
                then_target,
                else_target,
                ..
            } => {
                f(*then_target);
                f(*else_target);
            }
            Self::Switch {
                cases, otherwise, ..
            } => {
                for &(_, t) in cases {
                    f(t);
                }
                f(*otherwise);
            }
            Self::Return(_) | Self::Trap { .. } | Self::Unreachable => {}
        }
    }

    pub fn for_each_target_mut(&mut self, mut f: impl FnMut(&mut JumpTarget)) {
        match self {
            Self::Goto(t) => f(t),
            Self::Branch {
                then_target,
                else_target,
                ..
            } => {
                f(then_target);
                f(else_target);
            }
            Self::Switch {
                cases, otherwise, ..
            } => {
                for (_, t) in cases {
                    f(t);
                }
                f(otherwise);
            }
            Self::Return(_) | Self::Trap { .. } | Self::Unreachable => {}
        }
    }

    pub fn is_cold_exit(&self) -> bool {
        matches!(self, Self::Trap { .. } | Self::Unreachable)
    }
}

/// Metadata for one basic block. Instructions are contiguous in `Function::insts`.
#[derive(Clone, Debug)]
pub struct BlockData {
    /// Block parameter `ValueId`s (all `Opcode::BlockParam`).
    pub params: Vec<ValueId>,
    /// Ordered body instruction `ValueId`s (contiguous after RPO compaction).
    pub insts: Vec<ValueId>,
    pub term: Terminator,
    /// Loop nesting depth (`0` = outside loops).
    pub loop_depth: u16,
    /// Cold path flag (panics, bounds check failure, unlikely error blocks).
    pub is_cold: bool,
    /// Flow-sensitive escape state at block entry and exit.
    pub escape_in: EscapeState,
    pub escape_out: EscapeState,
}

impl BlockData {
    pub fn new() -> Self {
        Self {
            params: Vec::new(),
            insts: Vec::new(),
            term: Terminator::Unreachable,
            loop_depth: 0,
            is_cold: false,
            escape_in: EscapeState::EMPTY,
            escape_out: EscapeState::EMPTY,
        }
    }
}

impl Default for BlockData {
    fn default() -> Self {
        Self::new()
    }
}

/// IR lowering stage of a `Function`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IrStage {
    /// Semantic Rust IR: aggregates, enums, slices, and heap ops are first-class values.
    Semantic,
    /// Layout-lowered IR: physical field offsets, tag/niche arithmetic, ABI words.
    Layout,
}

/// Operand metadata for an IR `Opcode::InlineAsm` instruction.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum IrAsmOperand {
    /// Input-only register operand (`in_extra_idx` indexes into the instruction's `extra` slice).
    In {
        reg: AsmRegSpec,
        extra_idx: u16,
        bytes: u8,
        is_float: bool,
        /// True if `extra[extra_idx]` holds a `SlotAddr` (used for 16B/32B SIMD operands).
        is_slot: bool,
    },
    /// Output-only register operand (or pure clobber when `extra_idx` is `None`).
    Out {
        reg: AsmRegSpec,
        late: bool,
        /// Index into `extra` holding the output `SlotAddr`, or `None` if discarded (`_`).
        extra_idx: Option<u16>,
        bytes: u8,
        is_float: bool,
    },
    /// Input+output register operand (`in_extra_idx` is input value/slot, `out_extra_idx` is optional output slot).
    InOut {
        reg: AsmRegSpec,
        late: bool,
        in_extra_idx: u16,
        in_bytes: u8,
        in_is_float: bool,
        in_is_slot: bool,
        out_extra_idx: Option<u16>,
        out_bytes: u8,
        out_is_float: bool,
    },
    Const(String),
    SymFn(String),
    SymStatic(String),
}

/// Auxiliary declaration for one `Opcode::InlineAsm` instruction in `Function::inline_asms`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InlineAsmDecl {
    pub template: Vec<AsmTemplatePiece>,
    pub operands: Vec<IrAsmOperand>,
    pub options: AsmOptions,
}

/// Complete CFG-SSA function stored in flat arena pools.
#[derive(Clone, Debug)]
pub struct Function {
    pub symbol: String,
    pub stage: IrStage,
    pub calling_conv: CallingConv,
    pub abi: FunctionAbi,
    pub return_ty: TyId,
    pub param_values: Vec<ValueId>,
    pub param_tys: Vec<TyId>,
    pub types: RecordedTypes,

    // Flat columnar pools
    pub insts: Vec<InstRec>,
    pub tys: Vec<TyId>,
    pub facts: Vec<ValueFact>,
    pub extra: Vec<u32>,
    pub edge_args: Vec<ValueId>,
    pub blocks: Vec<BlockData>,

    // Auxiliary tables
    pub consts: Vec<ConstData>,
    pub slots: Vec<StackSlotDecl>,
    pub callees: Vec<CalleeDecl>,
    pub indirect_abis: Vec<FunctionAbi>,
    pub intrinsics: Vec<IntegerIntrinsic>,
    pub symbols: Vec<String>,
    pub data_objects: Vec<DataObject>,
    pub inline_asms: Vec<InlineAsmDecl>,

    /// Set to true if any back-edge exists in the CFG (gates Phase 2 loop passes).
    pub has_loops: bool,
    /// Guaranteed dereferenceable byte count for each entry parameter (`0` if unknown).
    /// Populated from Rust `&T`, `&mut T`, `PassMode::Indirect`, and `sret` layouts.
    pub deref_args: Vec<u32>,
    /// Effective x86-64 target features for this function (crate base features
    /// unioned with per-function `#[target_feature]` attributes). Shared truth
    /// source for inlining compatibility and backend ISA legality.
    pub target_features: crate::target_features::TargetFeatureSet,
}

/// 16-bit function feature flags computed in one O(N) linear scan (inspired by `forge-opt`
/// `FuncFlags`), allowing irrelevant optimization passes to skip in O(1) with zero overhead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FuncFlags(pub u16);

impl FuncFlags {
    pub const EMPTY: Self = Self(0);
    pub const HAS_LOOPS: u16 = 1 << 0;
    pub const HAS_COPY_BYTES: u16 = 1 << 1;
    pub const HAS_I128: u16 = 1 << 2;
    pub const HAS_SIMD: u16 = 1 << 3;
    pub const HAS_HEAP_OPS: u16 = 1 << 4;
    pub const HAS_BOUNDS_CHECK: u16 = 1 << 5;
    pub const HAS_CALLS: u16 = 1 << 6;
    pub const HAS_SWITCH: u16 = 1 << 7;
    pub const HAS_MEMOPS: u16 = 1 << 8;

    #[inline]
    pub const fn has(self, bit: u16) -> bool {
        (self.0 & bit) != 0
    }

    #[inline]
    pub const fn has_any(self, mask: u16) -> bool {
        (self.0 & mask) != 0
    }

    #[inline]
    pub fn set(&mut self, bit: u16) {
        self.0 |= bit;
    }
}

impl Function {
    pub fn new(
        symbol: impl Into<String>,
        abi: FunctionAbi,
        return_ty: TyId,
        types: RecordedTypes,
    ) -> Self {
        Self {
            symbol: symbol.into(),
            stage: IrStage::Semantic,
            calling_conv: CallingConv::SysV,
            abi,
            return_ty,
            param_values: Vec::new(),
            param_tys: Vec::new(),
            types,
            insts: Vec::new(),
            tys: Vec::new(),
            facts: Vec::new(),
            extra: Vec::new(),
            edge_args: Vec::new(),
            blocks: Vec::new(),
            consts: Vec::new(),
            slots: Vec::new(),
            callees: Vec::new(),
            indirect_abis: Vec::new(),
            intrinsics: Vec::new(),
            symbols: Vec::new(),
            data_objects: Vec::new(),
            inline_asms: Vec::new(),
            has_loops: false,
            deref_args: Vec::new(),
            target_features: crate::target_features::TargetFeatureSet::baseline(),
        }
    }

    /// Compute 16-bit `FuncFlags` in one O(N) scan over live instructions.
    pub fn compute_flags(&self) -> FuncFlags {
        let mut flags = FuncFlags::EMPTY;
        if self.has_loops {
            flags.set(FuncFlags::HAS_LOOPS);
        }
        for &pv in &self.param_values {
            if matches!(
                self.types.shape(self.ty(pv)),
                TypeShape::Int { width, .. } if width.bits(64) == 128
            ) {
                flags.set(FuncFlags::HAS_I128);
            }
        }
        for block in &self.blocks {
            for &pv in &block.params {
                if matches!(
                    self.types.shape(self.ty(pv)),
                    TypeShape::Int { width, .. } if width.bits(64) == 128
                ) {
                    flags.set(FuncFlags::HAS_I128);
                }
            }
            for &v in &block.insts {
                let rec = self.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::CopyBytes => flags.set(FuncFlags::HAS_COPY_BYTES),
                    Opcode::Simd128 | Opcode::SimdWide => flags.set(FuncFlags::HAS_SIMD),
                    Opcode::HeapAlloc | Opcode::HeapFree => flags.set(FuncFlags::HAS_HEAP_OPS),
                    Opcode::BoundsCheck => flags.set(FuncFlags::HAS_BOUNDS_CHECK),
                    Opcode::Call | Opcode::CallIndirect => flags.set(FuncFlags::HAS_CALLS),
                    Opcode::Load | Opcode::Store => flags.set(FuncFlags::HAS_MEMOPS),
                    _ => {}
                }
                if matches!(
                    self.types.shape(self.ty(v)),
                    TypeShape::Int { width, .. } if width.bits(64) == 128
                ) {
                    flags.set(FuncFlags::HAS_I128);
                }
            }
            if matches!(block.term, Terminator::Switch { .. }) {
                flags.set(FuncFlags::HAS_SWITCH);
            }
        }
        flags
    }

    #[inline]
    pub fn new_block(&mut self) -> BlockId {
        let id = BlockId(self.blocks.len() as u32);
        self.blocks.push(BlockData::new());
        id
    }

    #[inline]
    pub fn push_extra(&mut self, values: &[u32]) -> (u32, u32) {
        let start = self.extra.len() as u32;
        self.extra.extend_from_slice(values);
        (start, values.len() as u32)
    }

    #[inline]
    pub fn extra_slice(&self, start: u32, len: u32) -> &[u32] {
        &self.extra[start as usize..(start + len) as usize]
    }

    #[inline]
    pub fn push_edge_args(&mut self, args: &[ValueId]) -> RangeU32 {
        let start = self.edge_args.len() as u32;
        self.edge_args.extend_from_slice(args);
        RangeU32::new(start, args.len() as u32)
    }

    #[inline]
    pub fn edge_arg_slice(&self, range: RangeU32) -> &[ValueId] {
        &self.edge_args[range.as_usize_range()]
    }

    #[inline]
    pub fn add_const(&mut self, data: ConstData) -> ConstId {
        if let Some(pos) = self.consts.iter().position(|c| *c == data) {
            return ConstId(pos as u32);
        }
        let id = ConstId(self.consts.len() as u32);
        self.consts.push(data);
        id
    }

    #[inline]
    pub fn intern_symbol(&mut self, name: &str) -> SymbolId {
        if let Some(pos) = self.symbols.iter().position(|s| s == name) {
            return SymbolId(pos as u32);
        }
        let id = SymbolId(self.symbols.len() as u32);
        self.symbols.push(name.to_owned());
        id
    }

    #[inline]
    pub fn add_callee(&mut self, callee: CalleeDecl) -> CalleeId {
        if let Some(pos) = self.callees.iter().position(|c| *c == callee) {
            return CalleeId(pos as u32);
        }
        let id = CalleeId(self.callees.len() as u32);
        self.callees.push(callee);
        id
    }

    #[inline]
    pub fn add_intrinsic(&mut self, intr: kfrc_body::IntegerIntrinsic) -> u32 {
        if let Some(pos) = self.intrinsics.iter().position(|i| *i == intr) {
            return pos as u32;
        }
        let id = self.intrinsics.len() as u32;
        self.intrinsics.push(intr);
        id
    }

    #[inline]
    pub fn add_slot(&mut self, decl: StackSlotDecl) -> SlotId {
        let id = SlotId(self.slots.len() as u32);
        self.slots.push(decl);
        id
    }

    #[inline]
    pub fn alloc_inst(&mut self, rec: InstRec, ty: TyId, fact: ValueFact) -> ValueId {
        let id = ValueId(self.insts.len() as u32);
        self.insts.push(rec);
        self.tys.push(ty);
        self.facts.push(fact);
        id
    }

    #[inline]
    pub fn append_inst(
        &mut self,
        block: BlockId,
        rec: InstRec,
        ty: TyId,
        fact: ValueFact,
    ) -> ValueId {
        let id = self.alloc_inst(rec, ty, fact);
        self.blocks[block.index()].insts.push(id);
        id
    }

    #[inline]
    pub fn add_block_param(&mut self, block: BlockId, ty: TyId) -> ValueId {
        let idx = self.blocks[block.index()].params.len() as u32;
        let rec = InstRec::new(Opcode::BlockParam, AliasDomain::NONE, idx, block.0, 0);
        let id = self.alloc_inst(rec, ty, ValueFact::Unknown);
        self.blocks[block.index()].params.push(id);
        id
    }

    /// Append a new entry parameter, keeping `param_values`, `param_tys`, and `deref_args` in sync.
    #[inline]
    pub fn add_param(&mut self, ty: TyId, fact: ValueFact, deref_bytes: u32) -> ValueId {
        let idx = self.param_values.len() as u32;
        let id = self.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0),
            ty,
            fact,
        );
        self.param_values.push(id);
        self.param_tys.push(ty);
        if !self.deref_args.is_empty() || deref_bytes > 0 {
            self.deref_args.resize(idx as usize, 0);
            self.deref_args.push(deref_bytes);
        }
        id
    }

    #[inline]
    pub fn inst(&self, v: ValueId) -> InstRec {
        self.insts[v.index()]
    }

    #[inline]
    pub fn ty(&self, v: ValueId) -> TyId {
        self.tys[v.index()]
    }

    #[inline]
    pub fn fact(&self, v: ValueId) -> ValueFact {
        self.facts[v.index()]
    }

    /// Count of live (non-dead) instructions across all blocks.
    pub fn live_inst_count(&self) -> usize {
        self.blocks
            .iter()
            .map(|b| {
                b.params.len()
                    + b.insts
                        .iter()
                        .filter(|&&v| !self.insts[v.index()].is_dead())
                        .count()
            })
            .sum()
    }

    /// Iterate all operand `ValueId`s referenced by instruction `v`.
    pub fn for_each_operand(&self, v: ValueId, mut f: impl FnMut(ValueId)) {
        let rec = self.insts[v.index()];
        match rec.op {
            Opcode::Param
            | Opcode::BlockParam
            | Opcode::Const
            | Opcode::SymbolAddr
            | Opcode::TlsAddr
            | Opcode::SlotAddr => {}
            Opcode::Copy
            | Opcode::Opaque
            | Opcode::UnaryOp
            | Opcode::Cast
            | Opcode::Field
            | Opcode::Discriminant
            | Opcode::VariantPayload
            | Opcode::SlicePtr
            | Opcode::SliceLen
            | Opcode::FieldAddr
            | Opcode::Load
            | Opcode::Escape
            | Opcode::Assume
            | Opcode::ExtractWord => {
                f(ValueId(rec.a));
            }
            Opcode::BinOp
            | Opcode::CheckedBinOp
            | Opcode::UpdateField
            | Opcode::MakeSlice
            | Opcode::IndexAddr
            | Opcode::Store
            | Opcode::BoundsCheck
            | Opcode::HeapAlloc
            | Opcode::HeapFree
            | Opcode::PackWords => {
                f(ValueId(rec.a));
                f(ValueId(rec.b));
            }
            Opcode::Select => {
                f(ValueId(rec.aux));
                f(ValueId(rec.a));
                f(ValueId(rec.b));
            }
            Opcode::IntIntrinsic
            | Opcode::FloatIntrinsic
            | Opcode::Simd128
            | Opcode::SimdWide
            | Opcode::MakeAggregate
            | Opcode::MakeVariant
            | Opcode::CopyBytes
            | Opcode::Call
            | Opcode::CallIndirect
            | Opcode::InlineAsm => {
                for &raw in self.extra_slice(rec.a, rec.b) {
                    f(ValueId(raw));
                }
            }
        }
    }

    /// Rewrite every operand `ValueId` referenced by instruction `v` in place.
    /// Single source of truth mirroring `for_each_operand`.
    pub fn remap_inst_operands(&mut self, v: ValueId, mut f: impl FnMut(ValueId) -> ValueId) {
        let mut rec = self.insts[v.index()];
        match rec.op {
            Opcode::Param
            | Opcode::BlockParam
            | Opcode::Const
            | Opcode::SymbolAddr
            | Opcode::TlsAddr
            | Opcode::SlotAddr => return,
            Opcode::Copy
            | Opcode::Opaque
            | Opcode::UnaryOp
            | Opcode::Cast
            | Opcode::Field
            | Opcode::Discriminant
            | Opcode::VariantPayload
            | Opcode::SlicePtr
            | Opcode::SliceLen
            | Opcode::FieldAddr
            | Opcode::Load
            | Opcode::Escape
            | Opcode::Assume
            | Opcode::ExtractWord => {
                rec.a = f(ValueId(rec.a)).0;
            }
            Opcode::BinOp
            | Opcode::CheckedBinOp
            | Opcode::UpdateField
            | Opcode::MakeSlice
            | Opcode::IndexAddr
            | Opcode::Store
            | Opcode::BoundsCheck
            | Opcode::HeapAlloc
            | Opcode::HeapFree
            | Opcode::PackWords => {
                rec.a = f(ValueId(rec.a)).0;
                rec.b = f(ValueId(rec.b)).0;
            }
            Opcode::Select => {
                rec.aux = f(ValueId(rec.aux)).0;
                rec.a = f(ValueId(rec.a)).0;
                rec.b = f(ValueId(rec.b)).0;
            }
            Opcode::IntIntrinsic
            | Opcode::FloatIntrinsic
            | Opcode::Simd128
            | Opcode::SimdWide
            | Opcode::MakeAggregate
            | Opcode::MakeVariant
            | Opcode::CopyBytes
            | Opcode::Call
            | Opcode::CallIndirect
            | Opcode::InlineAsm => {
                let start = rec.a as usize;
                let end = start + rec.b as usize;
                for slot in &mut self.extra[start..end] {
                    *slot = f(ValueId(*slot)).0;
                }
                return;
            }
        }
        self.insts[v.index()] = rec;
    }

    /// Rewrite every operand `ValueId` referenced by block `bb`'s terminator (and its edge args).
    pub fn remap_term_operands(&mut self, bb: BlockId, mut f: impl FnMut(ValueId) -> ValueId) {
        let block = &mut self.blocks[bb.index()];
        match &mut block.term {
            Terminator::Branch { cond, .. } => *cond = f(*cond),
            Terminator::Switch { discriminant, .. } => *discriminant = f(*discriminant),
            Terminator::Return(Some(v)) => *v = f(*v),
            _ => {}
        }
        let edge_args = &mut self.edge_args;
        block.term.for_each_target(|t| {
            let s = t.args.start as usize;
            let e = s + t.args.len as usize;
            for arg in &mut edge_args[s..e] {
                if arg.is_valid() {
                    *arg = f(*arg);
                }
            }
        });
    }

    /// Rewrite every operand across all live instructions, terminators, and edge arguments.
    pub fn remap_all_operands(&mut self, mut f: impl FnMut(ValueId) -> ValueId) {
        for i in 0..self.insts.len() {
            if !self.insts[i].is_dead() {
                self.remap_inst_operands(ValueId(i as u32), &mut f);
            }
        }
        for arg in &mut self.edge_args {
            if arg.is_valid() {
                *arg = f(*arg);
            }
        }
        for block in &mut self.blocks {
            match &mut block.term {
                Terminator::Branch { cond, .. } => *cond = f(*cond),
                Terminator::Switch { discriminant, .. } => *discriminant = f(*discriminant),
                Terminator::Return(Some(v)) => *v = f(*v),
                _ => {}
            }
        }
    }

    /// Recompute exact saturating 1-byte use counts for all live instructions and terminators.
    pub fn recompute_uses(&mut self) {
        let rpo = self.compute_rpo();
        let mut counts = vec![0u8; self.insts.len()];
        for &bb in &rpo {
            let block = &self.blocks[bb.index()];
            for &v in &block.insts {
                if self.insts[v.index()].is_dead() {
                    continue;
                }
                self.for_each_operand(v, |op| {
                    if op.is_valid() && op.index() < counts.len() {
                        counts[op.index()] = counts[op.index()].saturating_add(1);
                    }
                });
            }
            match &block.term {
                Terminator::Branch { cond, .. } => {
                    if cond.is_valid() {
                        counts[cond.index()] = counts[cond.index()].saturating_add(1);
                    }
                }
                Terminator::Switch { discriminant, .. } => {
                    if discriminant.is_valid() {
                        counts[discriminant.index()] =
                            counts[discriminant.index()].saturating_add(1);
                    }
                }
                Terminator::Return(Some(v)) => {
                    if v.is_valid() {
                        counts[v.index()] = counts[v.index()].saturating_add(1);
                    }
                }
                _ => {}
            }
            block.term.for_each_target(|t| {
                for &arg in self.edge_arg_slice(t.args) {
                    if arg.is_valid() {
                        counts[arg.index()] = counts[arg.index()].saturating_add(1);
                    }
                }
            });
        }
        for (rec, c) in self.insts.iter_mut().zip(counts) {
            rec.uses = c;
        }
    }

    /// Compute Reverse Post-Order (RPO) of reachable blocks starting from `BlockId(0)`.
    pub fn compute_rpo(&self) -> Vec<BlockId> {
        if self.blocks.is_empty() {
            return Vec::new();
        }
        let n = self.blocks.len();
        let mut visited = vec![false; n];
        let mut postorder = Vec::with_capacity(n);
        let mut stack: Vec<(BlockId, usize)> = vec![(BlockId(0), 0)];
        visited[0] = true;

        let mut succs_cache: Vec<Vec<BlockId>> = Vec::with_capacity(n);
        for b in &self.blocks {
            let mut s = Vec::new();
            b.term.for_each_target(|t| s.push(t.block));
            succs_cache.push(s);
        }

        while let Some((bb, idx)) = stack.last_mut() {
            let cur = *bb;
            let succs = &succs_cache[cur.index()];
            if *idx < succs.len() {
                let next = succs[*idx];
                *idx += 1;
                if !visited[next.index()] {
                    visited[next.index()] = true;
                    stack.push((next, 0));
                }
            } else {
                postorder.push(cur);
                stack.pop();
            }
        }
        postorder.reverse();
        postorder
    }

    /// Compute predecessor lists for all blocks.
    pub fn predecessors(&self) -> Vec<Vec<BlockId>> {
        let mut preds = vec![Vec::new(); self.blocks.len()];
        for (i, b) in self.blocks.iter().enumerate() {
            let src = BlockId(i as u32);
            b.term.for_each_target(|t| {
                preds[t.block.index()].push(src);
            });
        }
        preds
    }

    /// Flow-sensitive forward dataflow pass computing `escape_in`/`escape_out` bitsets
    /// and classifying cold blocks + loop detection.
    pub fn analyze_cfg_and_escapes(&mut self) {
        let rpo = self.compute_rpo();
        let mut rpo_pos = vec![u32::MAX; self.blocks.len()];
        for (pos, &bb) in rpo.iter().enumerate() {
            rpo_pos[bb.index()] = pos as u32;
        }

        // 1. Detect back-edges (`succ_rpo <= cur_rpo`) and loop headers.
        let mut has_loops = false;
        for bb in &mut self.blocks {
            bb.loop_depth = 0;
        }
        let mut back_edges: Vec<(BlockId, BlockId)> = Vec::new();
        for &bb in &rpo {
            let cur_pos = rpo_pos[bb.index()];
            self.blocks[bb.index()].term.for_each_target(|t| {
                let succ_pos = rpo_pos[t.block.index()];
                if succ_pos <= cur_pos {
                    has_loops = true;
                    back_edges.push((bb, t.block));
                }
            });
        }
        self.has_loops = has_loops;

        let preds = self.predecessors();

        // Mark natural loop bodies by walking predecessors from back-edge tail to header.
        if has_loops {
            for (tail, header) in back_edges {
                let mut in_loop = vec![false; self.blocks.len()];
                in_loop[header.index()] = true;
                let mut work = Vec::new();
                if !in_loop[tail.index()] {
                    in_loop[tail.index()] = true;
                    work.push(tail);
                }
                while let Some(node) = work.pop() {
                    for &p in &preds[node.index()] {
                        if rpo_pos[p.index()] != u32::MAX && !in_loop[p.index()] {
                            in_loop[p.index()] = true;
                            work.push(p);
                        }
                    }
                }
                for (i, &member) in in_loop.iter().enumerate() {
                    if member {
                        self.blocks[i].loop_depth = self.blocks[i].loop_depth.saturating_add(1);
                    }
                }
            }
        }

        // 2. Flow-sensitive escape dataflow (monotone bitwise OR over RPO until fixpoint).
        for b in &mut self.blocks {
            b.escape_in = EscapeState::EMPTY;
            b.escape_out = EscapeState::EMPTY;
        }
        let mut changed = true;
        while changed {
            changed = false;
            for &bb in &rpo {
                let mut ein = EscapeState::EMPTY;
                for &p in &preds[bb.index()] {
                    if rpo_pos[p.index()] != u32::MAX {
                        ein = ein.merge(self.blocks[p.index()].escape_out);
                    }
                }
                let mut eout = ein;
                for &v in &self.blocks[bb.index()].insts {
                    let rec = self.insts[v.index()];
                    if !rec.is_dead() {
                        self.mark_inst_escapes(v, &mut eout);
                    }
                }
                self.mark_term_escapes(bb, &mut eout);
                let b = &mut self.blocks[bb.index()];
                if b.escape_in != ein || b.escape_out != eout {
                    b.escape_in = ein;
                    b.escape_out = eout;
                    changed = true;
                }
            }
        }

        // 3. Cold-path propagation (backward pass: any block whose every successor is cold
        //    or that ends in Trap/Unreachable is marked cold).
        for b in &mut self.blocks {
            b.is_cold = b.term.is_cold_exit();
        }
        for &bb in rpo.iter().rev() {
            if self.blocks[bb.index()].is_cold {
                continue;
            }
            let mut has_succ = false;
            let mut all_cold = true;
            self.blocks[bb.index()].term.for_each_target(|t| {
                has_succ = true;
                if !self.blocks[t.block.index()].is_cold {
                    all_cold = false;
                }
            });
            if has_succ && all_cold {
                self.blocks[bb.index()].is_cold = true;
            }
        }
    }

    /// Return the pointer-provenance `AliasDomain` carried by SSA value `v`.
    /// Memory ops (`Load`/`Store`/`CopyBytes`) record the *accessed address's* domain in
    /// `InstRec::alias`, NOT the provenance of their result value, so reading an integer from
    /// a `Local`/`Unique` slot never leaks the slot's own address provenance!
    #[inline]
    pub fn value_ptr_alias(&self, v: ValueId) -> AliasDomain {
        let idx = v.index();
        if idx < self.insts.len() {
            let r = self.insts[idx];
            if matches!(r.op, Opcode::Load | Opcode::Store | Opcode::CopyBytes) {
                AliasDomain::NONE
            } else {
                r.alias
            }
        } else {
            AliasDomain::NONE
        }
    }

    /// Single source of truth for flow-sensitive escape transitions:
    /// whenever a `Local(i)` or `Unique(i)` pointer escapes into memory, a call,
    /// an aggregate/fat-pointer/enum/slice, a non-preserving cast, or a domain-laundering op,
    /// mark its `AliasDomain` escaped in `esc`.
    pub fn mark_inst_escapes(&self, v: ValueId, esc: &mut EscapeState) {
        self.mark_inst_escapes_with_nocapture(v, esc, 0);
    }

    /// Like `mark_inst_escapes`, but for `Opcode::Call` skips marking argument `i` escaped
    /// when bit `i` of `nocapture_mask` is set (proven non-capturing by interprocedural `fnattr`).
    pub fn mark_inst_escapes_with_nocapture(
        &self,
        v: ValueId,
        esc: &mut EscapeState,
        nocapture_mask: u64,
    ) {
        if !v.is_valid() || v.index() >= self.insts.len() {
            return;
        }
        let rec = self.insts[v.index()];
        if rec.is_dead() {
            return;
        }
        let alias_of = |raw: u32| -> AliasDomain { self.value_ptr_alias(ValueId(raw)) };
        match rec.op {
            Opcode::Escape => {
                esc.mark_escaped(rec.alias);
                esc.mark_escaped(alias_of(rec.a));
            }
            Opcode::Store => {
                esc.mark_escaped(alias_of(rec.b));
            }
            Opcode::Call => {
                for (ai, &raw) in self.extra_slice(rec.a, rec.b).iter().enumerate() {
                    if ai >= 64 || (nocapture_mask & (1u64 << ai)) == 0 {
                        esc.mark_escaped(alias_of(raw));
                    }
                }
            }
            Opcode::CallIndirect | Opcode::InlineAsm | Opcode::MakeAggregate | Opcode::MakeVariant => {
                for &raw in self.extra_slice(rec.a, rec.b) {
                    esc.mark_escaped(alias_of(raw));
                }
            }
            Opcode::PackWords | Opcode::MakeSlice | Opcode::UpdateField => {
                esc.mark_escaped(alias_of(rec.a));
                esc.mark_escaped(alias_of(rec.b));
            }
            Opcode::Cast => {
                let src_dom = alias_of(rec.a);
                if rec.alias != src_dom || decode_cast(rec.aux) != CastKind::PtrToPtr {
                    esc.mark_escaped(src_dom);
                }
            }
            Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr => {
                let src_dom = alias_of(rec.a);
                if rec.alias != src_dom {
                    esc.mark_escaped(src_dom);
                }
            }
            Opcode::Select => {
                let t_dom = alias_of(rec.a);
                let e_dom = alias_of(rec.b);
                if rec.alias != t_dom {
                    esc.mark_escaped(t_dom);
                }
                if rec.alias != e_dom {
                    esc.mark_escaped(e_dom);
                }
            }
            Opcode::BinOp => {
                let a_dom = alias_of(rec.a);
                let b_dom = alias_of(rec.b);
                if rec.alias != a_dom {
                    esc.mark_escaped(a_dom);
                }
                if rec.alias != b_dom {
                    esc.mark_escaped(b_dom);
                }
            }
            _ => {}
        }
    }

    pub fn mark_term_escapes(&self, bb: BlockId, esc: &mut EscapeState) {
        let term = &self.blocks[bb.index()].term;
        term.for_each_target(|t| {
            let args = self.edge_arg_slice(t.args);
            let params = &self.blocks[t.block.index()].params;
            for (&arg, &param) in args.iter().zip(params.iter()) {
                if arg.is_valid()
                    && arg.index() < self.insts.len()
                    && param.is_valid()
                    && param.index() < self.insts.len()
                {
                    let a_dom = self.value_ptr_alias(arg);
                    let p_dom = self.value_ptr_alias(param);
                    if a_dom != p_dom {
                        esc.mark_escaped(a_dom);
                    }
                }
            }
        });
    }

    /// Return the integer bit-width and signedness of a scalar `TyId`, if applicable.
    /// Scalar integer/pointer width in bits and signedness, if `ty` is a scalar integer/pointer.
    pub fn scalar_int_info(&self, ty: TyId) -> Option<(u8, bool)> {
        scalar_int_info_in(&self.types, ty)
    }
}

/// Scalar integer/pointer width in bits and signedness from a `RecordedTypes` table.
pub fn scalar_int_info_in(types: &RecordedTypes, ty: TyId) -> Option<(u8, bool)> {
    match types.shape(ty) {
        TypeShape::Bool => Some((1, false)),
        TypeShape::Char => Some((32, false)),
        TypeShape::Int { width, signed } => Some((width.bits(64), *signed)),
        TypeShape::Reference { .. }
        | TypeShape::RawPointer { .. }
        | TypeShape::PlaceAddress { .. } => {
            if types.semantic().is_product(ty) {
                None
            } else {
                Some((64, false))
            }
        }
        _ => None,
    }
}

impl Function {
}

/// Cooper-Harvey-Kennedy fast iterative dominator tree over RPO blocks.
#[derive(Clone, Debug)]
pub struct DomTree {
    pub rpo: Vec<BlockId>,
    pub rpo_pos: Vec<u32>,
    /// Immediate dominator (`BlockId::NONE` for entry or unreachable).
    pub idom: Vec<BlockId>,
    /// Dominator tree children per block.
    pub children: Vec<Vec<BlockId>>,
}

impl DomTree {
    pub fn build(func: &Function) -> Self {
        let n = func.blocks.len();
        let rpo = func.compute_rpo();
        let mut rpo_pos = vec![u32::MAX; n];
        for (i, &bb) in rpo.iter().enumerate() {
            rpo_pos[bb.index()] = i as u32;
        }
        let preds = func.predecessors();
        let mut idom = vec![BlockId::NONE; n];
        if !rpo.is_empty() {
            idom[rpo[0].index()] = rpo[0];
        }

        let intersect = |mut b1: BlockId, mut b2: BlockId, idom: &[BlockId]| -> BlockId {
            while b1 != b2 {
                while rpo_pos[b1.index()] > rpo_pos[b2.index()] {
                    b1 = idom[b1.index()];
                }
                while rpo_pos[b2.index()] > rpo_pos[b1.index()] {
                    b2 = idom[b2.index()];
                }
            }
            b1
        };

        let mut changed = true;
        while changed {
            changed = false;
            for &bb in rpo.iter().skip(1) {
                let mut new_idom = BlockId::NONE;
                for &p in &preds[bb.index()] {
                    if rpo_pos[p.index()] == u32::MAX || !idom[p.index()].is_valid() {
                        continue;
                    }
                    new_idom = if !new_idom.is_valid() {
                        p
                    } else {
                        intersect(p, new_idom, &idom)
                    };
                }
                if new_idom.is_valid() && idom[bb.index()] != new_idom {
                    idom[bb.index()] = new_idom;
                    changed = true;
                }
            }
        }

        let mut children = vec![Vec::new(); n];
        for &bb in rpo.iter().skip(1) {
            let parent = idom[bb.index()];
            if parent.is_valid() && parent != bb {
                children[parent.index()].push(bb);
            }
        }
        if !rpo.is_empty() {
            idom[rpo[0].index()] = BlockId::NONE;
        }

        Self {
            rpo,
            rpo_pos,
            idom,
            children,
        }
    }

    pub fn dominates(&self, a: BlockId, mut b: BlockId) -> bool {
        if self.rpo_pos[a.index()] == u32::MAX || self.rpo_pos[b.index()] == u32::MAX {
            return false;
        }
        while b.is_valid() {
            if b == a {
                return true;
            }
            if self.rpo_pos[b.index()] < self.rpo_pos[a.index()] {
                return false;
            }
            b = self.idom[b.index()];
        }
        false
    }
}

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

pub fn decode_binop(raw: u32) -> BinaryOp {
    match raw {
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
        other => unreachable!("invalid encoded BinaryOp tag {other}"),
    }
}

pub fn encode_unop(op: UnaryOp) -> u32 {
    match op {
        UnaryOp::Not => 0,
        UnaryOp::Neg => 1,
        UnaryOp::PtrMetadata => 2,
    }
}

pub fn decode_unop(raw: u32) -> UnaryOp {
    match raw {
        0 => UnaryOp::Not,
        1 => UnaryOp::Neg,
        2 => UnaryOp::PtrMetadata,
        other => unreachable!("invalid encoded UnaryOp tag {other}"),
    }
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

pub fn decode_cast(raw: u32) -> CastKind {
    match raw {
        0 => CastKind::IntToInt,
        1 => CastKind::IntToFloat,
        2 => CastKind::FloatToInt,
        3 => CastKind::FloatToFloat,
        4 => CastKind::PtrToPtr,
        5 => CastKind::Transmute,
        6 => CastKind::Other,
        other => unreachable!("invalid encoded CastKind tag {other}"),
    }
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

pub fn decode_float_intrinsic(raw: u32) -> FloatIntrinsic {
    match raw {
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
        other => unreachable!("invalid encoded FloatIntrinsic tag {other}"),
    }
}

#[inline]
pub fn encode_simd128(op: Simd128Op) -> u32 {
    op.to_payload()
}

pub fn decode_simd128(raw: u32) -> Simd128Op {
    Simd128Op::from_payload(raw)
        .unwrap_or_else(|| unreachable!("invalid encoded Simd128Op payload {raw}"))
}

#[inline]
pub fn encode_simd_wide(is_512: bool, op: Simd128Op) -> u32 {
    (u32::from(is_512) << 16) | (op.to_payload() & 0xFFFF)
}

#[inline]
pub fn decode_simd_wide(raw: u32) -> (bool, Simd128Op) {
    let is_512 = (raw >> 16) != 0;
    let payload = raw & 0xFFFF;
    let op = Simd128Op::from_payload(payload)
        .unwrap_or_else(|| unreachable!("invalid encoded SimdWide payload {payload}"));
    (is_512, op)
}

impl fmt::Display for ValueId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}", self.0)
    }
}

impl fmt::Display for BlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "bb{}", self.0)
    }
}
