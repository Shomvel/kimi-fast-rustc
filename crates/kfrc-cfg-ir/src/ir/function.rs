use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_GRAPH_ID: AtomicU64 = AtomicU64::new(1);

#[inline]
pub fn next_graph_id() -> u64 {
    NEXT_GRAPH_ID.fetch_add(1, Ordering::Relaxed)
}

pub use kfrc_body::{HeapAllocDecl, HeapAllocKind};
use kfrc_body::{
    AsmOptions, AsmRegSpec, AsmTemplatePiece, CastKind, DataObject, FunctionAbi, IntegerIntrinsic,
    RecordedTypes, TyId, TypeOracle, TypeShape,
};

use crate::alias::{AliasDomain, EscapeState};
use super::{
    BlockId, CalleeId, ConstId, InstRec, InstTable, Opcode, OperandLayout, SlotId, SymbolId, ValueFact, ValueId,
    decode_cast,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackSlotDecl {
    pub ty: TyId,
    pub size: u32,
    pub align: u32,
    pub alias: AliasDomain,
    pub is_indirect_ret: bool,
}

impl StackSlotDecl {
    pub fn new(ty: TyId, size: u32, align: u32, alias: AliasDomain) -> Self {
        Self { ty, size, align, alias, is_indirect_ret: false }
    }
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

impl CalleeDecl {
    pub fn sysv(symbol: String, abi: FunctionAbi) -> Self {
        Self { symbol, abi, calling_conv: CallingConv::SysV, atomic_kind: None }
    }
}

/// Physical 3-tier compilation tier (Backend v3 M1: V8 Sparkplug / Maglev / Turboshaft).
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CompileTier {
    /// Tier 0 (ColdGlue): minimal O(N) cleanup + `fast_lower_cold` + `.text.cold.<sym>`.
    Tier0Cold = 0,
    /// Tier 1 (Warm): bounded mid-end passes + compact codegen + `.text.<sym>`.
    #[default]
    Tier1Warm = 1,
    /// Tier 2 (Hot): full loop/vector/PEA optimization + full Wimmer RA + `.text.hot.<sym>`.
    Tier2Hot = 2,
}

impl CompileTier {
    #[inline]
    pub const fn section_tier(self) -> kfrc_body::CodeSectionTier {
        match self {
            Self::Tier0Cold => kfrc_body::CodeSectionTier::Cold,
            Self::Tier1Warm => kfrc_body::CodeSectionTier::Normal,
            Self::Tier2Hot => kfrc_body::CodeSectionTier::Hot,
        }
    }
}

/// Calling convention selected for a function.
///
/// Public / `extern` / address-taken functions use `SysV`. Crate-internal non-address-taken
/// functions may opt into `DualChannelResult`, Pillar 2 `ColdPreserveMost` (requires `is_nounwind`),
/// or Pillar 2 `WideMultiRegReturn` (24B–48B direct register return in up to 6 GPR + 2 XMM).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CallingConv {
    #[default]
    SysV,
    /// Specialized internal convention for `Result<T, E>`-shaped returns.
    DualChannelResult {
        ok_variant: u32,
        err_variant: u32,
    },
    /// Pillar 2 cold slow-path convention (strictly gated on crate-internal, non-address-taken,
    /// and `is_nounwind == true`): callee preserves all GPRs except `rax`/`r11` so hot callers
    /// incur zero caller-saved GPR spills across cold branches.
    ColdPreserveMost,
    /// Pillar 2 wide multi-register return convention (crate-internal, non-address-taken):
    /// returns 24B–48B aggregates directly in up to 6 GPRs (`rax,rdx,rcx,rsi,rdi,r8`) + 2 XMMs.
    WideMultiRegReturn {
        gprs: u8,
        xmms: u8,
    },
}

/// Constant payload stored in `Function::consts`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ConstData {
    Scalar(u128),
    /// All-zero first-class SSA SIMD vector (`Vec128` / `Vec256` / `Vec512`); width from `func.ty(v)`.
    VecZero,
    ZeroSized,
    SymbolAddress { symbol: SymbolId, addend: i64 },
}

/// Jump target with explicit SSA block arguments (`edge_args[args.start..args.end]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct JumpTarget {
    pub block: BlockId,
    pub args: RangeU32,
}

impl JumpTarget {
    pub const fn new(block: BlockId, args: RangeU32) -> Self {
        Self { block, args }
    }

    pub const fn empty(block: BlockId) -> Self {
        Self::new(block, RangeU32::EMPTY)
    }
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
    #[inline]
    pub fn branch(cond: ValueId, then_target: JumpTarget, else_target: JumpTarget) -> Self {
        Self::Branch { cond, then_target, else_target }
    }

    /// Inspect a conditional branch without cloning the terminator or
    /// losing argument ranges on parallel edges.
    #[inline]
    pub fn as_branch(&self) -> Option<(ValueId, JumpTarget, JumpTarget)> {
        match *self {
            Self::Branch { cond, then_target, else_target } => {
                Some((cond, then_target, else_target))
            }
            _ => None,
        }
    }

    /// Take `hit` when the condition has the expected polarity.
    #[inline]
    pub fn branch_on(cond: ValueId, expected: bool, hit: JumpTarget, miss: JumpTarget) -> Self {
        if expected {
            Self::branch(cond, hit, miss)
        } else {
            Self::branch(cond, miss, hit)
        }
    }

    /// Successors in execution encoding order, including parallel edges.
    #[inline]
    pub fn targets(&self) -> impl Iterator<Item = JumpTarget> + '_ {
        let (cases, first, last): (&[(u64, JumpTarget)], _, _) = match self {
            Self::Goto(t) => (&[], None, Some(*t)),
            Self::Branch { then_target, else_target, .. } => (&[], Some(*then_target), Some(*else_target)),
            Self::Switch { cases, otherwise, .. } => (cases, None, Some(*otherwise)),
            Self::Return(_) | Self::Trap { .. } | Self::Unreachable => (&[], None, None),
        };
        cases.iter().map(|&(_, t)| t).chain(first).chain(last)
    }

    /// Count edges, not distinct predecessors: parallel arms may carry different values.
    #[inline]
    pub fn count_incoming(&self, counts: &mut [u8]) {
        self.for_each_target(|t| {
            let n = &mut counts[t.block.index()];
            *n = n.saturating_add(1);
        });
    }

    /// A single edge, not just a single successor: parallel edges may pass different values.
    pub fn unique_target(&self, block: BlockId) -> Option<JumpTarget> {
        let mut edges = self.targets().filter(|t| t.block == block);
        let first = edges.next()?;
        edges.next().is_none().then_some(first)
    }

    /// Replace all edges to a destination, including their argument ranges.
    pub fn retarget(&mut self, old: BlockId, new: JumpTarget) {
        self.for_each_target_mut(|t| {
            if t.block == old {
                *t = new;
            }
        });
    }

    /// Operand consumed by the terminator itself, excluding arguments passed to successors.
    #[inline]
    pub fn operand(&self) -> Option<ValueId> {
        match *self {
            Self::Branch { cond, .. } => Some(cond),
            Self::Switch { discriminant, .. } => Some(discriminant),
            Self::Return(v) => v,
            _ => None,
        }
    }

    #[inline]
    pub fn remap_operand(&mut self, mut map: impl FnMut(ValueId) -> ValueId) {
        match self {
            Self::Branch { cond: v, .. }
            | Self::Switch { discriminant: v, .. }
            | Self::Return(Some(v)) => *v = map(*v),
            _ => {}
        }
    }

    #[inline]
    pub fn for_each_target(&self, f: impl FnMut(JumpTarget)) {
        self.targets().for_each(f);
    }

    /// Mutable successors in the same order as `targets`, so a saved
    /// ordinal identifies an edge even if two arms have the same destination.
    #[inline]
    pub fn targets_mut(&mut self) -> impl Iterator<Item = &mut JumpTarget> {
        let (cases, first, last): (&mut [(u64, JumpTarget)], _, _) = match self {
            Self::Goto(t) => (&mut [], None, Some(t)),
            Self::Branch { then_target, else_target, .. } => (&mut [], Some(then_target), Some(else_target)),
            Self::Switch { cases, otherwise, .. } => (cases, None, Some(otherwise)),
            Self::Return(_) | Self::Trap { .. } | Self::Unreachable => (&mut [], None, None),
        };
        cases.iter_mut().map(|(_, t)| t).chain(first).chain(last)
    }

    #[inline]
    pub fn for_each_target_mut(&mut self, f: impl FnMut(&mut JumpTarget)) {
        self.targets_mut().for_each(f);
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
    /// Layout hint captured before lowering erases a known Err constructor.
    pub returns_err: bool,
    /// Frequency only: cold_path and returning cold calls say nothing about reachability.
    pub cold_path_hint: bool,
    /// Flow-sensitive escape state at block entry and exit.
    pub escape_in: EscapeState,
    pub escape_out: EscapeState,
    /// Backend v3 M5 (`BlockFeatureGate`, S6): extra `TargetFeatureSet` known bits required
    /// to execute this block (e.g. `TargetFeatureSet::AVX2` for a CPUID-multiversioned loop).
    /// Zero for normal baseline blocks.
    pub required_features: u64,
    /// Backend v3 M5 (S6): true iff this block performs a runtime `__kfrc_cpu_caps` guard
    /// check dominating a feature-gated subgraph (`required_features != 0`).
    pub is_feature_guard: bool,
}

impl BlockData {
    pub fn infrequent(&self) -> bool {
        self.is_cold || self.cold_path_hint
    }

    pub fn new() -> Self {
        Self {
            params: Vec::new(),
            insts: Vec::new(),
            term: Terminator::Unreachable,
            loop_depth: 0,
            is_cold: false,
            returns_err: false,
            cold_path_hint: false,
            escape_in: EscapeState::EMPTY,
            escape_out: EscapeState::EMPTY,
            required_features: 0,
            is_feature_guard: false,
        }
    }
}

impl Default for BlockData {
    fn default() -> Self {
        Self::new()
    }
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
///
/// Stage (L1 S-IR vs L2 L-IR) is enforced at compile time via [`crate::SirFunction`]
/// and [`crate::LirFunction`]; there is no runtime `IrStage` tag.
#[derive(Clone, Debug)]
pub struct Function {
    pub symbol: String,
    pub calling_conv: CallingConv,
    pub abi: FunctionAbi,
    pub return_ty: TyId,
    pub param_values: Vec<ValueId>,
    pub param_tys: Vec<TyId>,
    pub types: RecordedTypes,

    // Flat columnar pools (16B InstRec + tys + facts encapsulated in `InstTable` SoA)
    pub inst_table: InstTable,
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
    /// Semantic heap allocation side-table indexed by `Opcode::HeapAlloc`'s `rec.aux`
    /// (Backend v3 M4 / `mir-heap-pea.md` §2.1; indices `0` and `1` remain reserved for legacy
    /// non-zeroed/zeroed sites without explicit metadata).
    pub heap_allocs: Vec<HeapAllocDecl>,
    /// Pillar 3 (`BorrowckSemanticFacts`): bitmask of entry parameters moved by value with
    /// unique ownership (feeds Phase 1 PEA & Loop-Carried Perceus).
    pub owned_move_params: u64,
    /// Pillar 3 (`BorrowckSemanticFacts`): bitmask of entry parameters proven `&T` (`T: Freeze`).
    pub frozen_ref_params: u64,
    /// Pillar 3 (`BorrowckSemanticFacts`): bit-identical 1-byte `AliasDomain(u8)` hints per MIR local.
    pub local_alias_domains: Vec<u8>,
    /// Pillar 5 (`SemanticOpsStore`): structured slice/loop hints (`CountedSlice`, `ChunksExact`, etc.).
    pub semantic_loops: Vec<kfrc_body::SemanticLoopHint>,
    /// Wave 3-B: Concrete `(elem_ty, elem_needs_drop)` for monomorphized `RawVec<T>` / `Vec<T>` /
    /// `String` methods so inlining type-erased `RawVecInner` refines `GrowableBuf` metadata.
    pub container_elem_info: Option<(TyId, bool)>,

    /// Set to true if any back-edge exists in the CFG (gates Phase 2 loop passes).
    pub has_loops: bool,
    /// All retreating edges target one dominating header (multiple latches are fine).
    pub single_natural_loop: bool,
    /// Physical 3-tier backend compilation tier (`Tier0Cold` / `Tier1Warm` / `Tier2Hot`).
    pub compile_tier: CompileTier,
    /// Pillar 6 `nounwind` guarantee (`-C panic=abort` / `-Z kfrc-no-unwind-mir` or proven
    /// unwind-free): required legal gate for `ColdPreserveMost` and shared panic trap stubs.
    pub is_nounwind: bool,
    /// Guaranteed dereferenceable byte count for each entry parameter (`0` if unknown).
    /// Populated from Rust `&T`, `&mut T`, `PassMode::Indirect`, and `sret` layouts.
    pub deref_args: Vec<u32>,
    /// Stacked/Tree Borrows entry Protector bitmask for `AliasDomain::Unique(id)` (`id < 64`).
    /// Set ONLY for entry parameters (`&mut T`, `sret`, `Indirect`), NEVER for local borrows or inlined callees.
    pub protected_unique_mask: u64,
    /// Stacked/Tree Borrows entry Protector bitmask for `AliasDomain::Frozen(id)` (`id < 64`).
    /// Set ONLY for entry `&T` parameters (and their field-level `Freeze` projections), NEVER leaked across inline.
    pub protected_frozen_mask: u64,
    /// Effective x86-64 target features for this function (crate base features
    /// unioned with per-function `#[target_feature]` attributes). Shared truth
    /// source for inlining compatibility and backend ISA legality.
    pub target_features: crate::target_features::TargetFeatureSet,
    /// Unique monotonic identifier for this IR graph instance (guards `AnalysisCache`
    /// against reusing `ValueId`-indexed facts across double-buffered `CopyingPhase` swaps).
    pub graph_id: u64,
    /// 5-dimensional dirty epochs for `AnalysisCache` (CFG, value defs, memory, slots, heap).
    pub cfg_epoch: u32,
    pub def_epoch: u32,
    pub mem_epoch: u32,
    pub slot_epoch: u32,
    pub heap_epoch: u32,
    /// Explicit per-slot retirement bits (L48: separates retired slots from live
    /// zero-sized addressable slots such as `#[repr(align(64))] struct Zst;`).
    pub retired_slots: Vec<bool>,
    /// External undefined symbols with `STB_WEAK` linkage (`#[linkage = "extern_weak"]`, L51):
    /// unresolved weak references with zero addend may evaluate to null (0), so `SymbolAddr`
    /// and `ConstData::SymbolAddress { addend: 0 }` must NOT be treated as `NonNull`.
    pub weak_extern_symbols: kfrc_body::fx_hash::HashSet<String>,
    /// Verified single-block lifetime `(block_idx, start_inst_pos, end_inst_pos)` extracted
    /// from paired `StorageLive`/`StorageDead` markers on unescaped slots before L-IR lowering
    /// (`rust-semantics.md` §A5). `None` conservatively falls back to full dataflow liveness.
    pub slot_single_block_lifetime: Vec<Option<(u32, u32, u32)>>,
    /// Verified cross-block (and call-aware) slot liveness flags extracted from MIR
    /// `StorageLive`/`StorageDead` dataflow before L-IR sealing (Wave 1.1 `StackColoring`).
    pub slot_liveness_verified: Vec<bool>,
    /// Symmetric per-slot interference bitset (`slot_conflict_bits[a]` bit `b` set iff slots
    /// `a` and `b` can be simultaneously live). Valid whenever both `slot_liveness_verified[a]`
    /// and `slot_liveness_verified[b]` are true; invariant to post-extraction CFG threading.
    pub slot_conflict_bits: Vec<Vec<u64>>,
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
    const fn for_opcode(op: Opcode) -> u16 {
        match op {
            Opcode::CopyBytes => Self::HAS_COPY_BYTES,
            Opcode::VecUnary | Opcode::VecBinOp | Opcode::VecOp3 => Self::HAS_SIMD,
            Opcode::HeapAlloc | Opcode::HeapFree => Self::HAS_HEAP_OPS,
            Opcode::BoundsCheck => Self::HAS_BOUNDS_CHECK,
            Opcode::Call | Opcode::CallIndirect => Self::HAS_CALLS,
            Opcode::Load | Opcode::Store => Self::HAS_MEMOPS,
            _ => 0,
        }
    }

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

/// Stage-neutral alias for `Function` backing [`crate::SirFunction`] and [`crate::LirFunction`].
pub type FunctionData = Function;

impl Function {
    pub fn new(
        symbol: impl Into<String>,
        abi: FunctionAbi,
        return_ty: TyId,
        types: RecordedTypes,
    ) -> Self {
        Self {
            symbol: symbol.into(),
            calling_conv: CallingConv::SysV,
            abi,
            return_ty,
            param_values: Vec::new(),
            param_tys: Vec::new(),
            types,
            inst_table: InstTable::new(),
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
            heap_allocs: Vec::new(),
            owned_move_params: 0,
            frozen_ref_params: 0,
            local_alias_domains: Vec::new(),
            semantic_loops: Vec::new(),
            container_elem_info: None,
            has_loops: false,
            single_natural_loop: false,
            compile_tier: CompileTier::Tier1Warm,
            is_nounwind: false,
            deref_args: Vec::new(),
            protected_unique_mask: 0,
            protected_frozen_mask: 0,
            target_features: crate::target_features::TargetFeatureSet::baseline(),
            graph_id: next_graph_id(),
            cfg_epoch: 0,
            def_epoch: 0,
            mem_epoch: 0,
            slot_epoch: 0,
            heap_epoch: 0,
            retired_slots: Vec::new(),
            weak_extern_symbols: kfrc_body::fx_hash::HashSet::default(),
            slot_single_block_lifetime: Vec::new(),
            slot_liveness_verified: Vec::new(),
            slot_conflict_bits: Vec::new(),
        }
    }

    /// Propagate frontend-proven `frozen_ref_params` (`&T` where `T: Freeze`) and
    /// `owned_move_params` (exclusively owned `Box<T>`) onto `param_values` and all
    /// directly derived address / `Load` / `Store` instructions whose alias domain is
    /// still `SHARED_UNKNOWN` or `NONE`, then refresh flow-sensitive `EscapeState`.
    pub fn propagate_param_alias_domains(&mut self) {
        if self.frozen_ref_params == 0 && self.owned_move_params == 0 {
            return;
        }
        let mut next_unique: u32 = 0;
        let mut next_frozen: u32 = 0;
        for i in 0..self.inst_table.len() {
            let al = self.inst_table.get(ValueId(i as u32)).alias;
            if let Some(u) = al.unique_index() {
                next_unique = next_unique.max(u32::from(u) + 1);
            } else if al.0 >= 128 && al.0 < 192 {
                next_frozen = next_frozen.max(u32::from(al.0 - 128) + 1);
            }
        }

        // Map derived pointer SSA value -> `(domain, is_frozen)`.
        let mut derived: kfrc_body::fx_hash::HashMap<ValueId, (AliasDomain, bool)> =
            kfrc_body::fx_hash::HashMap::default();
        let mut stamped_unique = false;

        for (pi, &pv) in self.param_values.iter().take(64).enumerate() {
            if pv.index() >= self.inst_table.len() {
                continue;
            }
            let bit = 1u64 << pi;
            let cur = self.inst_table.get(pv).alias;
            if (self.frozen_ref_params & bit) != 0 {
                let dom = if cur.is_frozen_or_const() {
                    cur
                } else if cur.is_shared_unknown() || cur.is_none() {
                    let d = AliasDomain::frozen(next_frozen);
                    next_frozen = next_frozen.saturating_add(1);
                    self.inst_table.get_mut(pv).alias = d;
                    d
                } else {
                    continue;
                };
                derived.insert(pv, (dom, true));
            } else if (self.owned_move_params & bit) != 0 {
                let is_word_ptr = self.types.size_of(self.ty(pv)) == Some(8);
                if !is_word_ptr {
                    continue;
                }
                let dom = if cur.unique_index().is_some() {
                    cur
                } else if cur.is_shared_unknown() || cur.is_none() {
                    let d = AliasDomain::unique(next_unique);
                    next_unique = next_unique.saturating_add(1);
                    if d.unique_index().is_none() {
                        continue;
                    }
                    self.inst_table.get_mut(pv).alias = d;
                    stamped_unique = true;
                    d
                } else {
                    continue;
                };
                derived.insert(pv, (dom, false));
            }
        }

        if derived.is_empty() {
            return;
        }

        let rpo = self.compute_rpo();
        for &bb in &rpo {
            let insts_len = self.blocks[bb.index()].insts.len();
            for ii in 0..insts_len {
                let v = self.blocks[bb.index()].insts[ii];
                let rec = self.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Copy => {
                        if let Some(&(dom, is_frozen)) = derived.get(&ValueId(rec.a)) {
                            if rec.alias.is_shared_unknown() || rec.alias.is_none() {
                                self.inst_table.get_mut(v).alias = dom;
                            }
                            derived.insert(v, (dom, is_frozen));
                        }
                    }
                    Opcode::Cast => {
                        if let Some(&(dom, is_frozen)) = derived.get(&ValueId(rec.a)) {
                            let ck = crate::ir::decode_cast(rec.aux);
                            let ok = ck == kfrc_body::CastKind::PtrToPtr
                                || (!is_frozen
                                    && ck == kfrc_body::CastKind::Transmute
                                    && self.types.size_of(self.ty(v)) == Some(8));
                            if ok {
                                if rec.alias.is_shared_unknown() || rec.alias.is_none() {
                                    self.inst_table.get_mut(v).alias = dom;
                                }
                                derived.insert(v, (dom, is_frozen));
                            }
                        }
                    }
                    Opcode::SlicePtr => {
                        if let Some(&(dom, is_frozen)) = derived.get(&ValueId(rec.a))
                            && is_frozen
                        {
                            if rec.alias.is_shared_unknown() || rec.alias.is_none() {
                                self.inst_table.get_mut(v).alias = dom;
                            }
                            derived.insert(v, (dom, true));
                        }
                    }
                    Opcode::Field => {
                        if let Some(&(dom, is_frozen)) = derived.get(&ValueId(rec.a)) {
                            let src_ty = self.ty(ValueId(rec.a));
                            let is_8b = self.types.size_of(self.ty(v)) == Some(8);
                            // 1) Frozen fat slice `&[T]` (`T: Freeze`) data pointer extraction
                            //    (`field.0` from `slice::as_ptr`) preserves `Frozen` domain!
                            // 2) Owned move param (`Box<T>` -> `Unique<T>` -> `NonNull<T>` -> `*const T`)
                            //    unwraps zero-offset 8B wrapper fields.
                            let ok = if is_frozen {
                                rec.aux == 0
                                    && is_8b
                                    && self.types.shape(src_ty).is_shared_ref()
                            } else {
                                is_8b
                                    && self
                                        .types
                                        .aggregate(src_ty)
                                        .and_then(|agg| agg.fields.get(rec.aux as usize))
                                        .is_some_and(|f| f.offset == 0)
                            };
                            if ok {
                                if rec.alias.is_shared_unknown() || rec.alias.is_none() {
                                    self.inst_table.get_mut(v).alias = dom;
                                }
                                derived.insert(v, (dom, is_frozen));
                            }
                        }
                    }
                    Opcode::FieldAddr | Opcode::IndexAddr => {
                        if let Some(&(dom, is_frozen)) = derived.get(&ValueId(rec.a)) {
                            if rec.alias.is_shared_unknown() || rec.alias.is_none() {
                                self.inst_table.get_mut(v).alias = dom;
                            }
                            derived.insert(v, (dom, is_frozen));
                        }
                    }
                    Opcode::Load => {
                        if let Some(&(dom, _)) = derived.get(&ValueId(rec.a))
                            && rec.alias.is_shared_unknown()
                        {
                            self.inst_table.get_mut(v).alias = dom;
                        }
                    }
                    Opcode::Store => {
                        if let Some(&(dom, false)) = derived.get(&ValueId(rec.a))
                            && rec.alias.is_shared_unknown()
                        {
                            self.inst_table.get_mut(v).alias = dom;
                        }
                    }
                    _ => {}
                }
            }
        }

        if stamped_unique {
            self.analyze_cfg_and_escapes();
        }
    }

    /// Short-circuit a pass gate that only needs opcode flags. Like
    /// compute_flags, ignore dead records and records detached from blocks.
    #[inline]
    pub fn has_opcode_flag(&self, mask: u16) -> bool {
        assert_eq!(mask & (FuncFlags::HAS_I128 | FuncFlags::HAS_LOOPS | FuncFlags::HAS_SWITCH), 0);
        self.blocks.iter().any(|b| b.insts.iter().any(|&v| {
            let r = self.inst(v);
            !r.is_dead() && FuncFlags::for_opcode(r.op) & mask != 0
        }))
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
            for (v, rec) in self.live_insts(&block.insts) {
                flags.set(FuncFlags::for_opcode(rec.op));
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
    pub fn bump_cfg_epoch(&mut self) {
        self.cfg_epoch = self.cfg_epoch.wrapping_add(1);
    }

    #[inline]
    pub fn bump_def_epoch(&mut self) {
        self.def_epoch = self.def_epoch.wrapping_add(1);
    }

    #[inline]
    pub fn bump_mem_epoch(&mut self) {
        self.mem_epoch = self.mem_epoch.wrapping_add(1);
    }

    #[inline]
    pub fn bump_slot_epoch(&mut self) {
        self.slot_epoch = self.slot_epoch.wrapping_add(1);
    }

    #[inline]
    pub fn bump_heap_epoch(&mut self) {
        self.heap_epoch = self.heap_epoch.wrapping_add(1);
    }

    #[inline]
    pub fn bump_all_epochs(&mut self) {
        self.bump_cfg_epoch();
        self.bump_def_epoch();
        self.bump_mem_epoch();
        self.bump_slot_epoch();
        self.bump_heap_epoch();
    }

    /// Semantic mutator: replace a block's terminator and bump `cfg_epoch`.
    #[inline]
    pub fn set_term(&mut self, bb: BlockId, term: Terminator) {
        self.blocks[bb.index()].term = term;
        self.bump_cfg_epoch();
    }

    /// Semantic mutator: update a single CFG edge argument in place and bump `cfg_epoch`.
    #[inline]
    pub fn set_edge_arg(&mut self, edge_idx: usize, val: ValueId) {
        self.edge_args[edge_idx] = val;
        self.bump_cfg_epoch();
    }

    /// Semantic mutator: update a single `extra` operand in place and bump `def_epoch`.
    #[inline]
    pub fn set_extra_arg(&mut self, extra_idx: usize, val: u32) {
        self.extra[extra_idx] = val;
        self.bump_def_epoch();
    }

    /// Semantic mutator: mark an instruction dead and bump the relevant dirty epochs.
    #[inline]
    pub fn mark_dead(&mut self, v: ValueId) {
        let rec = self.inst_table.get_mut(v);
        if rec.is_dead() {
            return;
        }
        let op = rec.op;
        rec.mark_dead();
        self.bump_def_epoch();
        if matches!(
            op,
            Opcode::Load | Opcode::Store | Opcode::CopyBytes | Opcode::Call | Opcode::CallIndirect
        ) {
            self.bump_mem_epoch();
        }
        if matches!(op, Opcode::HeapAlloc | Opcode::HeapFree) {
            self.bump_heap_epoch();
            self.bump_mem_epoch();
        }
    }

    /// Retire a local stack slot without erasing its Rust layout `size` (L48).
    #[inline]
    pub fn retire_slot(&mut self, slot: SlotId) {
        let idx = slot.index();
        if idx < self.slots.len() {
            if self.retired_slots.len() < self.slots.len() {
                self.retired_slots.resize(self.slots.len(), false);
            }
            if !self.retired_slots[idx] {
                self.retired_slots[idx] = true;
                self.bump_slot_epoch();
                self.bump_mem_epoch();
            }
            self.clear_slot_lifetime(slot);
        }
    }

    fn clear_slot_lifetime(&mut self, slot: SlotId) {
        if let Some(lt) = self.slot_single_block_lifetime.get_mut(slot.index()) {
            *lt = None;
        }
        if let Some(verified) = self.slot_liveness_verified.get_mut(slot.index()) {
            *verified = false;
        }
    }

    /// Clear all cached slot lifetime and interference metadata.
    #[inline]
    pub fn clear_slot_lifetimes(&mut self) {
        self.slot_single_block_lifetime.clear();
        self.slot_liveness_verified.clear();
        self.slot_conflict_bits.clear();
    }

    /// Query verified cross-block slot interference between `a` and `b`.
    /// Returns `Some(true)` if they conflict, `Some(false)` if provably disjoint across all
    /// CFG paths, or `None` if either slot lacks verified lifetime coverage.
    #[inline]
    pub fn slots_have_verified_conflict(&self, a: usize, b: usize) -> Option<bool> {
        if *self.slot_liveness_verified.get(a)? && *self.slot_liveness_verified.get(b)? {
            let word = self
                .slot_conflict_bits
                .get(a)?
                .get(b / 64)
                .copied()
                .unwrap_or(0);
            Some((word & (1u64 << (b % 64))) != 0)
        } else {
            None
        }
    }

    fn erase_markers(&mut self, include_live: bool, mut selected: impl FnMut(SlotId) -> bool) -> bool {
        let mut erased = false;
        for block in &self.blocks {
            for &v in &block.insts {
                let rec = self.inst_table.get_mut(v);
                if (rec.op == Opcode::StorageDead || (include_live && rec.op == Opcode::StorageLive))
                    && !rec.is_dead() && selected(SlotId(rec.aux))
                {
                    rec.mark_dead();
                    erased = true;
                }
            }
        }
        erased
    }

    fn erase_slot_markers(&mut self, slot: SlotId, include_live: bool) {
        self.clear_slot_lifetime(slot);
        if self.erase_markers(include_live, |s| s == slot) {
            self.bump_mem_epoch();
        }
    }

    /// Remove only end markers when extending a slot's lifetime.
    pub fn erase_slot_storage_dead(&mut self, slot: SlotId) {
        self.erase_slot_markers(slot, false);
    }

    pub fn erase_slot_storage_markers(&mut self, slot: SlotId) {
        self.erase_slot_markers(slot, true);
    }

    /// Retire a whole DSE result with one marker walk. Invalidate memory once
    /// per affected slot, even if it had several disjoint live ranges.
    pub fn retire_unused_slots(&mut self, used: &[bool]) {
        debug_assert_eq!(used.len(), self.slots.len());
        let Some(first) = used.iter().position(|&u| !u) else { return };
        for (i, &live) in used.iter().enumerate().skip(first) {
            if !live {
                self.retire_slot(SlotId(i as u32));
            }
        }
        let mut erased = Vec::new();
        self.erase_markers(true, |s| {
            if used.get(s.index()) != Some(&false) {
                return false;
            }
            if erased.is_empty() {
                erased.resize(used.len(), false);
            }
            erased[s.index()] = true;
            true
        });
        for _ in erased.into_iter().filter(|&b| b) {
            self.bump_mem_epoch();
        }
    }

    /// Retire `slot` and erase any lingering `StorageLive`/`StorageDead` markers referencing it.
    #[inline]
    pub fn retire_slot_and_erase_markers(&mut self, slot: SlotId) {
        self.retire_slot(slot);
        self.erase_slot_storage_markers(slot);
    }

    /// True when `src_ty` can directly replace `dst_ty` without an explicit `Cast`.
    /// Narrow integers must also have the same signedness because `iN` values are sign-extended
    /// while `uN` values are zero-extended.
    pub fn same_bank_and_scalar_width(&self, dst_ty: TyId, src_ty: TyId) -> bool {
        if dst_ty == src_ty {
            return true;
        }
        let dv = self.vec_width_bits(dst_ty);
        let sv = self.vec_width_bits(src_ty);
        if dv.is_some() || sv.is_some() {
            return dv == sv;
        }
        match (self.types.shape(dst_ty), self.types.shape(src_ty)) {
            (TypeShape::Float { bits: a }, TypeShape::Float { bits: b }) => a == b,
            (TypeShape::Float { .. }, _) | (_, TypeShape::Float { .. }) => false,
            (TypeShape::Int { width: a, .. }, TypeShape::Int { width: b, .. }) => {
                let bits = a.bits(64);
                bits == b.bits(64) && !self.needs_integer_extension_cast(dst_ty, src_ty)
            }
            (TypeShape::Bool, TypeShape::Int { width, .. })
            | (TypeShape::Int { width, .. }, TypeShape::Bool) => width.bits(64) == 8,
            (TypeShape::Char, TypeShape::Int { width, .. })
            | (TypeShape::Int { width, .. }, TypeShape::Char) => width.bits(64) == 32,
            (TypeShape::Bool, TypeShape::Char) | (TypeShape::Char, TypeShape::Bool) => false,
            _ => {
                let ds = self.types.size_of(dst_ty);
                let ss = self.types.size_of(src_ty);
                ds.is_some() && ds == ss
            }
        }
    }

    /// True when a same-width narrow integer cast switches between sign and zero extension.
    #[inline]
    pub fn needs_integer_extension_cast(&self, dst_ty: TyId, src_ty: TyId) -> bool {
        matches!(
            (self.types.shape(dst_ty), self.types.shape(src_ty)),
            (
                TypeShape::Int { width: dst, signed: dst_signed },
                TypeShape::Int { width: src, signed: src_signed }
            ) if dst.bits(64) == src.bits(64) && dst.bits(64) < 64 && dst_signed != src_signed
        )
    }

    #[inline]
    pub fn is_slot_retired(&self, slot: SlotId) -> bool {
        self.retired_slots.get(slot.index()).copied().unwrap_or(false)
    }

    /// Saturating count of live address definitions for each local slot.
    pub fn slot_address_counts<'a>(&self, insts: impl IntoIterator<Item = &'a InstRec>) -> Vec<u8> {
        let mut counts = vec![0u8; self.slots.len()];
        for r in insts {
            if r.op == Opcode::SlotAddr && !r.is_dead() {
                let n = &mut counts[r.aux as usize];
                *n = n.saturating_add(1);
            }
        }
        counts
    }

    #[inline]
    pub fn live_slot_count(&self) -> usize {
        (0..self.slots.len())
            .filter(|&i| !self.is_slot_retired(SlotId(i as u32)))
            .count()
    }

    #[inline]
    pub fn new_block(&mut self) -> BlockId {
        let id = BlockId(self.blocks.len() as u32);
        self.blocks.push(BlockData::new());
        self.bump_cfg_epoch();
        id
    }

    /// Register semantic metadata for a `HeapAlloc` site and return its `rec.aux` ID (`>= 2`).
    ///
    /// Indices `0` and `1` are pre-seeded with legacy `(zeroed=false)` and `(zeroed=true)`
    /// descriptors so unmigrated synthetic IR with `aux == 0 | 1` stays 100% compatible.
    pub fn add_heap_alloc(&mut self, decl: HeapAllocDecl) -> u32 {
        if self.heap_allocs.is_empty() {
            self.heap_allocs.push(HeapAllocDecl::legacy(false));
            self.heap_allocs.push(HeapAllocDecl::legacy(true));
        }
        let id = self.heap_allocs.len() as u32;
        self.heap_allocs.push(decl);
        id
    }

    /// Resolve the `HeapAllocDecl` for an `Opcode::HeapAlloc` instruction's `rec.aux`.
    #[inline]
    pub fn heap_alloc_decl(&self, aux: u32) -> HeapAllocDecl {
        self.heap_allocs
            .get(aux as usize)
            .copied()
            .unwrap_or_else(|| HeapAllocDecl::legacy(aux == 1))
    }

    #[inline]
    pub fn push_extra(&mut self, values: &[u32]) -> (u32, u32) {
        let start = self.extra.len() as u32;
        self.extra.extend_from_slice(values);
        self.bump_def_epoch();
        (start, values.len() as u32)
    }

    /// Import an extra-data slice containing only value IDs, in operand order.
    pub fn import_operands(&mut self, args: &[u32], mut map: impl FnMut(ValueId) -> ValueId) -> (u32, u32) {
        let start = self.extra.len() as u32;
        self.extra.extend(args.iter().map(|&v| map(ValueId(v)).0));
        self.bump_def_epoch();
        (start, args.len() as u32)
    }

    #[inline]
    pub fn extra_slice(&self, start: u32, len: u32) -> &[u32] {
        &self.extra[start as usize..(start + len) as usize]
    }

    #[inline]
    pub fn push_edge_args(&mut self, args: &[ValueId]) -> RangeU32 {
        let start = self.edge_args.len() as u32;
        self.edge_args.extend_from_slice(args);
        self.bump_cfg_epoch();
        RangeU32::new(start, args.len() as u32)
    }

    /// Allocate a fresh argument range for this edge, including its CFG epoch update.
    #[inline]
    pub fn edge(&mut self, block: BlockId, args: &[ValueId]) -> JumpTarget {
        JumpTarget::new(block, self.push_edge_args(args))
    }

    /// Remap a copied edge without rewriting other users of its argument range.
    pub fn clone_edge_args(&mut self, old: RangeU32, mut map: impl FnMut(ValueId) -> ValueId) -> RangeU32 {
        if old.is_empty() {
            return RangeU32::EMPTY;
        }
        let start = self.edge_args.len();
        self.edge_args.extend_from_within(old.as_usize_range());
        for v in &mut self.edge_args[start..] {
            *v = map(*v);
        }
        self.bump_cfg_epoch();
        RangeU32::new(start as u32, old.len)
    }

    pub fn import_edge_args(&mut self, args: &[ValueId], map: impl FnMut(ValueId) -> ValueId) -> RangeU32 {
        if args.is_empty() {
            return RangeU32::EMPTY;
        }
        let start = self.edge_args.len() as u32;
        self.edge_args.extend(args.iter().copied().map(map));
        self.bump_cfg_epoch();
        RangeU32::new(start, args.len() as u32)
    }

    /// Clone an exit into another block. Mutations of the new argument
    /// ranges must never affect the source or another arm of the same switch.
    pub fn clone_terminator(&mut self, from: BlockId, mut map: impl FnMut(ValueId) -> ValueId) -> Terminator {
        let mut term = self.blocks[from.index()].term.clone();
        term.remap_operand(&mut map);
        for t in term.targets_mut() {
            if !t.args.is_empty() {
                t.args = self.clone_edge_args(t.args, &mut map);
            }
        }
        term
    }

    /// Copy a possibly shared edge argument list and append new lanes.
    #[inline]
    pub fn extend_edge_args(&mut self, old: RangeU32, values: &[ValueId]) -> RangeU32 {
        let start = self.edge_args.len() as u32;
        self.edge_args.extend_from_within(old.as_usize_range());
        self.edge_args.extend_from_slice(values);
        self.bump_cfg_epoch();
        RangeU32::new(start, old.len + values.len() as u32)
    }

    #[inline]
    pub fn append_edge_arg(&mut self, old: RangeU32, value: ValueId) -> RangeU32 {
        self.extend_edge_args(old, &[value])
    }

    /// Temporarily detach the terminator so the callback can grow the IR
    /// while rewriting each arm. The callback must not read or set this exit.
    #[inline]
    pub fn rewrite_targets(&mut self, src: BlockId, mut f: impl FnMut(&mut Self, &mut JumpTarget)) {
        let mut term = std::mem::replace(&mut self.blocks[src.index()].term, Terminator::Unreachable);
        for t in term.targets_mut() {
            f(self, t);
        }
        self.set_term(src, term);
    }

    pub fn extend_edges_to(&mut self, src: BlockId, dst: BlockId, values: &[ValueId]) {
        self.rewrite_targets(src, |func, t| {
            if t.block == dst {
                t.args = func.extend_edge_args(t.args, values);
            }
        });
    }

    pub fn unique_edge_args(&self, src: BlockId, dst: BlockId) -> Option<&[ValueId]> {
        let target = self.blocks[src.index()].term.unique_target(dst)?;
        Some(self.edge_arg_slice(target.args))
    }

    #[inline]
    pub fn edge_arg_slice(&self, range: RangeU32) -> &[ValueId] {
        &self.edge_args[range.as_usize_range()]
    }

    /// Exact literal bits, without consulting inferred facts or narrowing to a word.
    #[inline]
    pub fn scalar_literal(&self, v: ValueId) -> Option<u128> {
        let r = self.insts().get(v.index())?;
        if r.op == Opcode::Const && !r.is_dead()
            && let ConstData::Scalar(bits) = self.consts.get(r.aux as usize)?
        {
            return Some(*bits);
        }
        None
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
    pub fn is_weak_extern_symbol(&self, sid: SymbolId) -> bool {
        self.symbols
            .get(sid.index())
            .is_some_and(|name| self.weak_extern_symbols.contains(name))
    }

    /// Bytes safe for compile-time table evaluation. A symbol must denote a
    /// single, non-interposable definition without relocations or TLS.
    pub fn readonly_table(&self, name: &str) -> Option<&[u8]> {
        if !cfg!(target_endian = "little") || self.weak_extern_symbols.contains(name) {
            return None;
        }
        let mut defs = self.data_objects.iter().filter(|o| o.symbol == name);
        let data = defs.next()?;
        (data.shareable_table() && defs.next().is_none()).then_some(data.bytes.as_slice())
    }

    /// A constant address is not proof of immutable storage. Only known local
    /// data can establish this domain; other symbols may alias writable memory.
    pub fn symbol_alias(&self, sid: SymbolId) -> AliasDomain {
        let name = &self.symbols[sid.index()];
        if self.data_objects.iter().any(|o| {
            o.symbol == *name
                && o.binding == kfrc_body::DataBinding::Local
                && !o.writable
                && !o.thread_local
        }) {
            AliasDomain::READONLY_CONST
        } else {
            AliasDomain::SHARED_UNKNOWN
        }
    }

    /// Materialize a relocated address without inheriting the storage domain
    /// of the table or parameter that supplied it.
    pub fn alloc_symbol_address(&mut self, name: &str, addend: i64, ty: TyId) -> ValueId {
        let symbol = self.intern_symbol(name);
        let alias = self.symbol_alias(symbol);
        let fact = if self.is_weak_extern_symbol(symbol) {
            ValueFact::Unknown
        } else {
            ValueFact::NonNull
        };
        let rec = if addend == 0 {
            InstRec::new(Opcode::SymbolAddr, alias, symbol.0, 0, 0)
        } else {
            let cid = self.add_const(ConstData::SymbolAddress { symbol, addend });
            InstRec::new(Opcode::Const, alias, cid.0, 0, 0)
        };
        self.alloc_inst(rec, ty, fact)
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
        if self.retired_slots.len() < self.slots.len() {
            self.retired_slots.resize(self.slots.len(), false);
        }
        self.bump_slot_epoch();
        id
    }

    #[inline]
    pub fn alloc_inst(&mut self, rec: InstRec, ty: TyId, fact: ValueFact) -> ValueId {
        self.bump_def_epoch();
        if matches!(
            rec.op,
            Opcode::Load | Opcode::Store | Opcode::CopyBytes | Opcode::Call | Opcode::CallIndirect
        ) {
            self.bump_mem_epoch();
        }
        if matches!(rec.op, Opcode::HeapAlloc | Opcode::HeapFree) {
            self.bump_heap_epoch();
            self.bump_mem_epoch();
        }
        self.inst_table.push(rec, ty, fact)
    }

    #[inline]
    pub fn num_insts(&self) -> usize {
        self.inst_table.len()
    }

    #[inline]
    pub fn insts(&self) -> &[InstRec] {
        self.inst_table.recs()
    }

    #[inline]
    pub fn insts_mut(&mut self) -> &mut [InstRec] {
        self.inst_table.recs_mut()
    }

    #[inline]
    pub fn tys(&self) -> &[TyId] {
        self.inst_table.tys()
    }

    #[inline]
    pub fn facts(&self) -> &[ValueFact] {
        self.inst_table.facts()
    }

    #[inline]
    pub fn facts_mut(&mut self) -> &mut [ValueFact] {
        self.inst_table.facts_mut()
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
        let id = self.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0), ty, fact);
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
        self.inst_table.get(v)
    }

    #[inline]
    pub fn inst_mut(&mut self, v: ValueId) -> &mut InstRec {
        self.inst_table.get_mut(v)
    }

    #[inline]
    pub fn ty(&self, v: ValueId) -> TyId {
        self.inst_table.ty(v)
    }

    #[inline]
    pub fn set_ty(&mut self, v: ValueId, ty: TyId) {
        self.inst_table.set_ty(v, ty);
    }

    #[inline]
    pub fn fact(&self, v: ValueId) -> ValueFact {
        self.inst_table.fact(v)
    }

    #[inline]
    pub fn set_fact(&mut self, v: ValueId, fact: ValueFact) {
        self.inst_table.set_fact(v, fact);
    }

    /// Checked lookup for optional or externally supplied value IDs.
    /// Like `inst`, this includes records awaiting compaction.
    #[inline]
    pub fn get_inst(&self, v: ValueId) -> Option<InstRec> {
        self.insts().get(v.index()).copied()
    }

    /// Stop at the first non-copy value, invalid ID or traversal limit.
    #[inline]
    pub fn strip_copies(&self, mut v: ValueId, depth: usize) -> ValueId {
        for _ in 0..depth {
            let Some(r) = self.get_inst(v) else { break };
            if r.op != Opcode::Copy {
                break;
            }
            v = ValueId(r.a);
        }
        v
    }

    /// Fetch a live record without borrowing the function across a rewrite.
    #[inline]
    pub fn live_inst(&self, v: ValueId) -> Option<InstRec> {
        let rec = self.inst(v);
        (!rec.is_dead()).then_some(rec)
    }

    /// Live records in program order. Keep the original position when
    /// planning rewrites, since dead records still occupy block entries.
    #[inline]
    pub fn live_positions<'a>(
        &'a self,
        ids: &'a [ValueId],
    ) -> impl DoubleEndedIterator<Item = (usize, ValueId, InstRec)> + 'a {
        ids.iter().enumerate().filter_map(move |(pos, &v)| {
            self.live_inst(v).map(|rec| (pos, v, rec))
        })
    }

    #[inline]
    pub fn live_insts<'a>(
        &'a self,
        ids: &'a [ValueId],
    ) -> impl DoubleEndedIterator<Item = (ValueId, InstRec)> + 'a {
        self.live_positions(ids).map(|(_, v, rec)| (v, rec))
    }

    /// Count of live (non-dead) instructions across all blocks.
    pub fn live_inst_count(&self) -> usize {
        self.blocks.iter()
            .map(|b| b.params.len() + self.live_insts(&b.insts).count())
            .sum()
    }

    /// Iterate all operand `ValueId`s referenced by instruction `v`.
    pub fn for_each_operand(&self, v: ValueId, f: impl FnMut(ValueId)) {
        self.for_each_rec_operand(self.inst(v), f);
    }

    #[inline]
    pub fn for_each_live_operand(&self, v: ValueId, f: impl FnMut(ValueId)) {
        let rec = self.inst(v);
        if !rec.is_dead() {
            self.for_each_rec_operand(rec, f);
        }
    }

    /// Visit live instruction operands followed by the terminator and outgoing arguments.
    #[inline]
    pub fn for_each_block_operand(&self, block: &BlockData, mut visit: impl FnMut(ValueId)) {
        for &v in &block.insts {
            self.for_each_live_operand(v, &mut visit);
        }
        self.for_each_term_operand(&block.term, visit);
    }

    /// Visit the predicate or return value first, then each outgoing argument in edge order.
    #[inline]
    pub fn for_each_term_operand(&self, term: &Terminator, mut f: impl FnMut(ValueId)) {
        if let Some(v) = term.operand() {
            f(v);
        }
        term.for_each_target(|t| {
            for &arg in self.edge_arg_slice(t.args) {
                f(arg);
            }
        });
    }

    /// Values that leave a block via a return or an outgoing argument.
    /// A switch or branch predicate is consumed in the block itself.
    pub fn exit_values<'a>(&'a self, term: &'a Terminator) -> impl Iterator<Item = ValueId> + 'a {
        let result = if let Terminator::Return(v) = term { *v } else { None };
        result.into_iter().chain(term.targets().flat_map(move |t| self.edge_arg_slice(t.args).iter().copied()))
    }

    #[inline]
    pub fn any_operand(&self, rec: InstRec, mut test: impl FnMut(ValueId) -> bool) -> bool {
        let mut found = false;
        self.for_each_rec_operand(rec, |v| found = found || test(v));
        found
    }

    /// Visit the operands of a record already fetched from this function.
    #[inline]
    pub fn for_each_rec_operand(&self, rec: InstRec, mut f: impl FnMut(ValueId)) {
        match rec.op.operands() {
            OperandLayout::None => {}
            OperandLayout::Unary => {
                f(ValueId(rec.a));
            }
            OperandLayout::Binary => {
                f(ValueId(rec.a));
                f(ValueId(rec.b));
            }
            OperandLayout::Select => {
                f(ValueId(rec.aux));
                f(ValueId(rec.a));
                f(ValueId(rec.b));
            }
            OperandLayout::Extra => {
                for &raw in self.extra_slice(rec.a, rec.b) {
                    f(ValueId(raw));
                }
            }
        }
    }

    /// Rewrite operands in place. For a copied instruction use `clone_inst` instead.
    pub fn remap_inst_operands(&mut self, v: ValueId, mut f: impl FnMut(ValueId) -> ValueId) {
        let rec = self.inst_table.get_mut(v);
        Self::map_record(rec, &mut self.extra, &mut f);
    }

    #[inline]
    fn map_record(rec: &mut InstRec, extra: &mut [u32], mut f: impl FnMut(ValueId) -> ValueId) {
        match rec.op.operands() {
            OperandLayout::None => {}
            OperandLayout::Unary => {
                rec.a = f(ValueId(rec.a)).0;
            }
            OperandLayout::Binary => {
                rec.a = f(ValueId(rec.a)).0;
                rec.b = f(ValueId(rec.b)).0;
            }
            OperandLayout::Select => {
                rec.aux = f(ValueId(rec.aux)).0;
                rec.a = f(ValueId(rec.a)).0;
                rec.b = f(ValueId(rec.b)).0;
            }
            OperandLayout::Extra => {
                let start = rec.a as usize;
                let end = start + rec.b as usize;
                for slot in &mut extra[start..end] {
                    *slot = f(ValueId(*slot)).0;
                }
            }
        }
    }

    /// Copy a record within this graph. A new extra range must be allocated
    /// before remapping so the source instruction keeps its original arguments.
    pub fn clone_record(&mut self, v: ValueId, map: impl FnMut(ValueId) -> ValueId) -> InstRec {
        let mut rec = self.inst(v);
        rec.flags &= !super::inst_flags::DEAD;
        if rec.op.uses_extra_slice() {
            let start = self.extra.len() as u32;
            self.extra.extend_from_within(rec.a as usize..(rec.a + rec.b) as usize);
            rec.a = start;
            self.bump_def_epoch();
        }
        Self::map_record(&mut rec, &mut self.extra, map);
        rec
    }

    pub fn clone_inst(&mut self, block: BlockId, v: ValueId, map: impl FnMut(ValueId) -> ValueId) -> ValueId {
        let rec = self.clone_record(v, map);
        self.append_inst(block, rec, self.ty(v), self.fact(v))
    }

    /// Import operands from a different graph whose non-value indices
    /// (types, constants, callees, slots) already agree with this one.
    pub fn import_record(
        &mut self,
        source: &Function,
        mut rec: InstRec,
        map: impl FnMut(ValueId) -> ValueId,
    ) -> InstRec {
        if rec.op.uses_extra_slice() {
            (rec.a, rec.b) = self.push_extra(source.extra_slice(rec.a, rec.b));
        }
        Self::map_record(&mut rec, &mut self.extra, map);
        rec
    }

    /// Rewrite every operand `ValueId` referenced by block `bb`'s terminator (and its edge args).
    pub fn remap_term_operands(&mut self, bb: BlockId, mut f: impl FnMut(ValueId) -> ValueId) {
        let block = &mut self.blocks[bb.index()];
        block.term.remap_operand(&mut f);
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

    /// Rewrite the live instructions and outgoing uses of one block. The mapping
    /// cannot change the instruction list, so no snapshot of that list is needed.
    pub fn remap_block_operands(&mut self, bb: BlockId, mut map: impl FnMut(ValueId) -> ValueId) {
        for i in 0..self.blocks[bb.index()].insts.len() {
            let v = self.blocks[bb.index()].insts[i];
            if !self.inst(v).is_dead() {
                self.remap_inst_operands(v, &mut map);
            }
        }
        self.remap_term_operands(bb, map);
    }

    /// Rewrite every operand across all live instructions, terminators, and edge arguments.
    pub fn remap_all_operands(&mut self, mut f: impl FnMut(ValueId) -> ValueId) {
        for i in 0..self.num_insts() {
            let v = ValueId(i as u32);
            if !self.inst(v).is_dead() {
                self.remap_inst_operands(v, &mut f);
            }
        }
        for arg in &mut self.edge_args {
            if arg.is_valid() {
                *arg = f(*arg);
            }
        }
        for block in &mut self.blocks {
            block.term.remap_operand(&mut f);
        }
    }

    /// Recompute exact saturating 1-byte use counts for all live instructions and terminators.
    pub fn recompute_uses(&mut self) {
        self.recompute_uses_in(&self.compute_rpo());
    }

    /// Count uses with an existing traversal of exactly the reachable blocks.
    /// The order can be reused across changes to instructions and edge arguments,
    /// but must be rebuilt after any change to reachability.
    pub fn recompute_uses_in(&mut self, rpo: &[BlockId]) {
        self.recompute_uses_and_visit(rpo, |_, _| {});
    }

    /// Collect additional per-use information in the same traversal as
    /// saturated SSA use counts. Edges belong to their source block.
    pub fn recompute_uses_and_visit(
        &mut self,
        rpo: &[BlockId],
        visit: impl FnMut(BlockId, ValueId),
    ) {
        let counts = self.use_counts_and_visit(rpo, visit);
        for (rec, c) in self.insts_mut().iter_mut().zip(counts) {
            rec.uses = c;
        }
    }

    /// Saturating counts for a read-only snapshot of the reachable blocks.
    /// Discard after changing instructions or edges.
    pub fn use_counts_and_visit(
        &self,
        rpo: &[BlockId],
        mut visit: impl FnMut(BlockId, ValueId),
    ) -> Vec<u8> {
        let mut counts = vec![0u8; self.num_insts()];
        for &bb in rpo {
            let block = &self.blocks[bb.index()];
            self.for_each_block_operand(block, |v| {
                if let Some(count) = counts.get_mut(v.index()) {
                    *count = count.saturating_add(1);
                    visit(bb, v);
                }
            });
        }
        counts
    }

    /// Compute Reverse Post-Order (RPO) of reachable blocks starting from `BlockId(0)`.
    pub fn compute_rpo(&self) -> Vec<BlockId> {
        if self.blocks.is_empty() {
            return Vec::new();
        }
        if self.blocks.len() == 1 {
            return vec![BlockId(0)];
        }
        // Save just the pending successor, not a cursor which forces us to
        // decode every branch again after returning from each child. Only
        // a switch may have an unbounded number of remaining targets.
        enum Pending {
            Finish,
            Second(BlockId),
            Cases(usize),
        }
        let mut visited = vec![false; self.blocks.len()];
        let mut order = Vec::with_capacity(self.blocks.len());
        let mut stack = Vec::with_capacity(self.blocks.len());
        let mut next = Some(BlockId(0));
        loop {
            if let Some(bb) = next
                && !visited[bb.index()]
            {
                visited[bb.index()] = true;
                let (first, rest) = match &self.blocks[bb.index()].term {
                    Terminator::Goto(t) => (t.block, Pending::Finish),
                    Terminator::Branch {
                        then_target,
                        else_target,
                        ..
                    } => (then_target.block, Pending::Second(else_target.block)),
                    Terminator::Switch {
                        cases, otherwise, ..
                    } => match cases.first() {
                        Some((_, t)) => (t.block, Pending::Cases(1)),
                        None => (otherwise.block, Pending::Finish),
                    },
                    Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {
                        order.push(bb);
                        next = None;
                        continue;
                    }
                };
                stack.push((bb, rest));
                next = Some(first);
                continue;
            }
            let Some((bb, rest)) = stack.last_mut() else {
                break;
            };
            next = match rest {
                Pending::Finish => {
                    order.push(*bb);
                    stack.pop();
                    None
                }
                Pending::Second(target) => {
                    let target = *target;
                    *rest = Pending::Finish;
                    Some(target)
                }
                Pending::Cases(i) => {
                    let Terminator::Switch {
                        cases, otherwise, ..
                    } = &self.blocks[bb.index()].term
                    else {
                        unreachable!()
                    };
                    if let Some((_, t)) = cases.get(*i) {
                        *i += 1;
                        Some(t.block)
                    } else {
                        *rest = Pending::Finish;
                        Some(otherwise.block)
                    }
                }
            };
        }
        order.reverse();
        order
    }

    /// All blocks, including unreachable ones. Use the RPO instead when
    /// an analysis must ignore dead predecessors.
    pub fn block_ids(&self) -> impl Iterator<Item = BlockId> {
        (0..self.blocks.len() as u32).map(BlockId)
    }

    pub fn incoming_counts(&self, sources: impl IntoIterator<Item = BlockId>) -> Vec<u8> {
        let mut counts = vec![0; self.blocks.len()];
        for bb in sources {
            self.blocks[bb.index()].term.count_incoming(&mut counts);
        }
        counts
    }

    /// Definitions still in the block lists, even if marked for later removal.
    pub fn definition_blocks(&self, blocks: impl IntoIterator<Item = BlockId>) -> Vec<Option<BlockId>> {
        let mut defs = vec![None; self.num_insts()];
        let mut record = |v: ValueId, bb| {
            if let Some(slot) = defs.get_mut(v.index()) {
                *slot = Some(bb);
            }
        };
        for &p in &self.param_values {
            record(p, BlockId(0));
        }
        for bb in blocks {
            let block = &self.blocks[bb.index()];
            block.params.iter().chain(&block.insts).for_each(|&v| record(v, bb));
        }
        defs
    }

    /// Mark values used by live instructions or exits outside their defining block.
    pub fn used_outside_def(&self, rpo: &[BlockId], defs: &[Option<BlockId>]) -> Vec<bool> {
        let mut outside = vec![false; defs.len()];
        for &bb in rpo {
            self.for_each_block_operand(&self.blocks[bb.index()], |op| {
                if let Some(Some(db)) = defs.get(op.index()) && *db != bb {
                    outside[op.index()] = true;
                }
            });
        }
        outside
    }

    /// Compute predecessor lists for all blocks.
    pub fn predecessors(&self) -> Vec<Vec<BlockId>> {
        self.predecessors_in(self.block_ids())
    }

    /// Retain source order and parallel edges, restricting sources to e.g. reachable blocks.
    pub fn predecessors_in(&self, sources: impl IntoIterator<Item = BlockId>) -> Vec<Vec<BlockId>> {
        let mut preds = vec![Vec::new(); self.blocks.len()];
        for src in sources {
            self.blocks[src.index()].term.for_each_target(|t| {
                preds[t.block.index()].push(src);
            });
        }
        preds
    }

    /// Flow-sensitive forward dataflow pass computing `escape_in`/`escape_out` bitsets
    /// and classifying cold blocks + loop detection.
    pub fn analyze_cfg_and_escapes(&mut self) {
        self.analyze_cfg_in(&self.compute_rpo());
    }

    /// Both analyses need the same set of reachable blocks.
    pub fn analyze_cfg_and_uses(&mut self) {
        let rpo = self.compute_rpo();
        self.analyze_cfg_in(&rpo);
        self.recompute_uses_in(&rpo);
    }

    /// Compute loop and escape facts alongside dominance without rebuilding
    /// the traversal, block positions or predecessors.
    pub fn analyze_cfg_with_dominators(&mut self) -> (DomTree, Vec<Vec<BlockId>>) {
        let (dom, preds) = DomTree::build_with_predecessors(self);
        self.analyze_cfg_order(&dom.rpo, &dom.rpo_pos, Some(&preds));
        (dom, preds)
    }

    fn analyze_cfg_in(&mut self, rpo: &[BlockId]) {
        let mut rpo_pos = vec![u32::MAX; self.blocks.len()];
        for (pos, &bb) in rpo.iter().enumerate() {
            rpo_pos[bb.index()] = pos as u32;
        }

        self.analyze_cfg_order(rpo, &rpo_pos, None);
    }

    fn analyze_cfg_order(
        &mut self,
        rpo: &[BlockId],
        rpo_pos: &[u32],
        preds: Option<&[Vec<BlockId>]>,
    ) {
        // 1. Detect back-edges (`succ_rpo <= cur_rpo`) and loop headers.
        let mut has_loops = false;
        for bb in &mut self.blocks {
            bb.loop_depth = 0;
        }
        let mut back_edges: Vec<(BlockId, BlockId)> = Vec::new();
        for &bb in rpo {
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
        self.single_natural_loop = back_edges.first().is_some_and(|&(_, header)|
            back_edges.iter().all(|&(_, target)| target == header));

        // Mark natural loop bodies by walking predecessors from back-edge tail to header.
        if has_loops {
            let fresh;
            let preds = match preds {
                Some(preds) => preds,
                None => {
                    fresh = self.predecessors();
                    &fresh
                }
            };
            let mut work = Vec::new();
            let mut in_loop = vec![false; self.blocks.len()];
            for (tail, header) in back_edges {
                in_loop.fill(false);
                in_loop[header.index()] = true;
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
                // A path to the latch that bypasses the header is irreducible.
                if header != BlockId(0) && in_loop[0] {
                    self.single_natural_loop = false;
                }
                for (i, &member) in in_loop.iter().enumerate() {
                    if member {
                        self.blocks[i].loop_depth = self.blocks[i].loop_depth.saturating_add(1);
                    }
                }
            }
        }

        // All escape transitions only set bits. Scan instructions once;
        // on a backedge, union the new incoming bits with the previous
        // output instead of reinterpreting the entire block.
        for b in &mut self.blocks {
            b.escape_in = EscapeState::EMPTY;
            b.escape_out = EscapeState::EMPTY;
        }
        let mut incoming = vec![EscapeState::EMPTY; self.blocks.len()];
        let mut first = true;
        loop {
            let mut revisit = false;
            for &bb in rpo {
                let i = bb.index();
                let block = &self.blocks[i];
                let ein = incoming[i];
                let mut eout = ein;
                if first {
                    for &v in &block.insts {
                        self.mark_inst_escapes(v, &mut eout);
                    }
                    self.mark_term_escapes(bb, &mut eout);
                } else {
                    if ein == block.escape_in {
                        continue;
                    }
                    eout = eout.merge(block.escape_out);
                }
                if eout != block.escape_out {
                    block.term.for_each_target(|t| {
                        let j = t.block.index();
                        let merged = incoming[j].merge(eout);
                        if incoming[j] != merged {
                            incoming[j] = merged;
                            revisit |= rpo_pos[j] <= rpo_pos[i];
                        }
                    });
                    self.blocks[i].escape_out = eout;
                }
                self.blocks[i].escape_in = ein;
            }
            if !revisit {
                break;
            }
            first = false;
        }

        // 3. Cold-path propagation (backward pass: any block whose every successor is cold
        //    or that ends in Trap/Unreachable is marked cold).
        for b in &mut self.blocks {
            b.is_cold = b.term.is_cold_exit() || b.returns_err;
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
    /// Memory ops (`Load`/`Store`/`CopyBytes`/`SimdWide`) record the *accessed address's*
    /// domain in `InstRec::alias`, NOT the provenance of their result value, so reading a
    /// value or pointer from a `Local`/`Unique`/`Frozen` container never leaks the
    /// container's own alias domain onto the loaded value!
    #[inline]
    pub fn value_ptr_alias(&self, v: ValueId) -> AliasDomain {
        let idx = v.index();
        if idx < self.num_insts() {
            let r = self.inst(v);
            if matches!(r.op, Opcode::Load | Opcode::Store | Opcode::CopyBytes) {
                AliasDomain::NONE
            } else {
                r.alias
            }
        } else {
            AliasDomain::NONE
        }
    }

    /// Return the memory-access `AliasDomain` when dereferencing SSA pointer `v`
    /// (`Load`, `Store`, `CopyBytes`, `FieldAddr`, `IndexAddr`, etc.).
    /// Never returns `AliasDomain::NONE` (maps unknown provenance — including any
    /// pointer loaded from memory — to `AliasDomain::SHARED_UNKNOWN`).
    #[inline]
    pub fn ptr_access_alias(&self, v: ValueId) -> AliasDomain {
        let dom = self.value_ptr_alias(v);
        if dom.is_none() {
            AliasDomain::SHARED_UNKNOWN
        } else {
            dom
        }
    }

    /// Reconcile an access with its rewritten pointer. A load's tag describes
    /// its container, never the pointer it returned. An unstamped parameter
    /// (NONE) alone is not evidence against an explicit access annotation.
    #[inline]
    pub fn access_alias_at(&self, recorded: AliasDomain, addr: ValueId) -> AliasDomain {
        let address = self.value_ptr_alias(addr);
        if recorded.is_local() {
            if address.is_local() || address.unique_index().is_some() {
                return address;
            }
            if !address.is_none() || addr.index() >= self.num_insts() || self.inst(addr).op == Opcode::Load {
                return AliasDomain::SHARED_UNKNOWN;
            }
        }
        recorded.through(address)
    }

    /// Effective read or destination domain after operand substitution.
    #[inline]
    pub fn memory_access_alias(&self, rec: InstRec) -> AliasDomain {
        debug_assert!(matches!(rec.op, Opcode::Load | Opcode::Store | Opcode::CopyBytes));
        let addr = if rec.op == Opcode::CopyBytes {
            let Some(&dst) = self.extra_slice(rec.a, rec.b).first() else {
                return AliasDomain::SHARED_UNKNOWN;
            };
            dst
        } else {
            rec.a
        };
        self.access_alias_at(rec.alias, ValueId(addr))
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
        if !v.is_valid() || v.index() >= self.num_insts() {
            return;
        }
        let rec = self.inst(v);
        if rec.is_dead() {
            return;
        }
        let alias_of = |raw: u32| -> AliasDomain { self.value_ptr_alias(ValueId(raw)) };
        match rec.op {
            Opcode::Escape => {
                esc.mark_escaped(rec.alias);
                esc.mark_escaped(alias_of(rec.a));
            }
            Opcode::Opaque => {
                // L23: `black_box(&mut x)` is an opaque barrier that can observe or leak `rec.a`.
                esc.mark_escaped(alias_of(rec.a));
            }
            Opcode::Store => {
                esc.mark_escaped(alias_of(rec.b));
            }
            Opcode::Call => {
                for (ai, &raw) in self.extra_slice(rec.a, rec.b).iter().enumerate() {
                    if ai >= 64 || (nocapture_mask & (1u64 << ai)) == 0 {
                        let dom = alias_of(raw);
                        if dom.is_local() && self.is_freeze_shared_ref_val(ValueId(raw)) {
                            esc.mark_ro_escaped(dom);
                        } else {
                            esc.mark_escaped(dom);
                        }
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
            Opcode::BinOp | Opcode::CheckedBinOp | Opcode::VecBinOp => {
                let a_dom = alias_of(rec.a);
                let b_dom = alias_of(rec.b);
                if rec.alias != a_dom {
                    esc.mark_escaped(a_dom);
                }
                if rec.alias != b_dom {
                    esc.mark_escaped(b_dom);
                }
            }
            Opcode::UnaryOp | Opcode::VecUnary => {
                let a_dom = alias_of(rec.a);
                if rec.alias != a_dom {
                    esc.mark_escaped(a_dom);
                }
            }
            Opcode::IntIntrinsic | Opcode::FloatIntrinsic | Opcode::VecOp3 => {
                for &raw in self.extra_slice(rec.a, rec.b) {
                    let dom = alias_of(raw);
                    if rec.alias != dom {
                        esc.mark_escaped(dom);
                    }
                }
            }
            Opcode::Param
            | Opcode::BlockParam
            | Opcode::Const
            | Opcode::SymbolAddr
            | Opcode::TlsAddr
            | Opcode::SlotAddr
            | Opcode::Load
            | Opcode::CopyBytes
            | Opcode::Field
            | Opcode::Discriminant
            | Opcode::VariantPayload
            | Opcode::SlicePtr
            | Opcode::SliceLen
            | Opcode::ExtractWord
            | Opcode::BoundsCheck
            | Opcode::Assume
            | Opcode::HeapAlloc
            | Opcode::HeapFree
            | Opcode::StorageLive
            | Opcode::StorageDead => {}
        }
    }

    /// True if `v` has type `&T` where `T: Freeze` (guaranteed immutable shared borrow,
    /// eligible for `EscapeState::mark_ro_escaped`, `rust-semantics.md` §B1).
    pub fn is_freeze_shared_ref_val(&self, v: ValueId) -> bool {
        if !v.is_valid() || v.index() >= self.num_insts() {
            return false;
        }
        let ty = self.ty(v);
        if let TypeShape::Reference {
            mutability: kfrc_body::Mutability::Not,
            pointee,
        } = self.types.shape(ty)
        {
            self.is_type_guaranteed_freeze(*pointee)
        } else {
            false
        }
    }

    /// True if `ty` is proven `Freeze` (via `RecordedTypes::is_freeze` or structural primitives).
    pub fn is_type_guaranteed_freeze(&self, ty: TyId) -> bool {
        if self.types.is_freeze(ty) {
            return true;
        }
        match self.types.shape(ty) {
            TypeShape::Bool
            | TypeShape::Char
            | TypeShape::Int { .. }
            | TypeShape::Float { .. }
            | TypeShape::Unit
            | TypeShape::Str
            | TypeShape::Reference { .. }
            | TypeShape::RawPointer { .. } => true,
            TypeShape::Array { element, .. }
            | TypeShape::Slice { element }
            | TypeShape::Simd { element, .. } => self.is_type_guaranteed_freeze(*element),
            TypeShape::Tuple(elems) => elems.iter().all(|&e| self.is_type_guaranteed_freeze(e)),
            _ => false,
        }
    }

    /// True if `ty` is proven `Unpin` (via `RecordedTypes::is_unpin` or structural primitives).
    /// Required before assigning `AliasDomain::Unique` to `&mut T` or `Box<T>` (Rust `noalias`
    /// is unsound for `!Unpin` self-referential types such as `Pin<&mut Generator>`).
    pub fn is_type_guaranteed_unpin(&self, ty: TyId) -> bool {
        if self.types.is_unpin(ty) {
            return true;
        }
        match self.types.shape(ty) {
            TypeShape::Bool
            | TypeShape::Char
            | TypeShape::Int { .. }
            | TypeShape::Float { .. }
            | TypeShape::Unit
            | TypeShape::Never
            | TypeShape::Str
            | TypeShape::FunctionItem { .. }
            | TypeShape::Reference { .. }
            | TypeShape::RawPointer { .. }
            | TypeShape::PlaceAddress { .. } => true,
            TypeShape::Array { element, .. }
            | TypeShape::Slice { element }
            | TypeShape::Simd { element, .. } => self.is_type_guaranteed_unpin(*element),
            TypeShape::Tuple(elems) => elems.iter().all(|&e| self.is_type_guaranteed_unpin(e)),
            _ => false,
        }
    }

    pub fn mark_term_escapes(&self, bb: BlockId, esc: &mut EscapeState) {
        let term = &self.blocks[bb.index()].term;
        term.for_each_target(|t| {
            let args = self.edge_arg_slice(t.args);
            let params = &self.blocks[t.block.index()].params;
            for (&arg, &param) in args.iter().zip(params.iter()) {
                if arg.is_valid()
                    && arg.index() < self.num_insts()
                    && param.is_valid()
                    && param.index() < self.num_insts()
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

    /// Scalar integer/pointer width in bits and signedness, if `ty` is a scalar integer/pointer.
    pub fn scalar_int_info(&self, ty: TyId) -> Option<(u8, bool)> {
        scalar_int_info_in(&self.types, ty)
    }

    /// Integer or thin pointer representable by the word-sized fact domain.
    #[inline]
    pub fn word_int_info(&self, ty: TyId) -> Option<(u8, bool)> {
        self.scalar_int_info(ty).filter(|&(bits, _)| (1..=64).contains(&bits))
    }

    /// Return `Some(128 | 256 | 512)` iff `ty` is a first-class SSA `TypeShape::Simd` vector.
    /// Non-standard `#[repr(simd)]` widths (e.g. 64-bit `i8x8`) return `None`.
    #[inline]
    pub fn vec_width_bits(&self, ty: TyId) -> Option<u16> {
        vec_width_bits_in(&self.types, ty)
    }

    #[inline]
    pub fn vec_width_bits_in(types: &RecordedTypes, ty: TyId) -> Option<u16> {
        vec_width_bits_in(types, ty)
    }

    /// Intern a synthetic (non-nominal) `TypeShape::Simd` vector type (e.g. for `autovec`/`slp`).
    pub fn intern_simd_ty(&mut self, element: TyId, lanes: u16) -> TyId {
        let layout = self.types.size_align(element).and_then(|sa| {
            let size = sa.size.checked_mul(u64::from(lanes))?;
            let align = size.next_power_of_two().clamp(1, 64);
            Some(kfrc_body::SizeAlign { size, align })
        });
        let ty = self.types.intern(
            TypeShape::Simd {
                element,
                lanes,
                nominal: None,
            },
            layout,
        );
        self.types.record_vector(
            ty,
            kfrc_body::VectorLayout {
                element,
                lanes: u32::from(lanes),
            },
        );
        ty
    }
}

/// Return `Some(128 | 256 | 512)` iff `ty` is a first-class SSA `TypeShape::Simd` vector.
pub fn vec_width_bits_in(types: &RecordedTypes, ty: TyId) -> Option<u16> {
    if let TypeShape::Simd { element, lanes, .. } = types.shape(ty) {
        let elem_bits = match types.shape(*element) {
            TypeShape::Int { width, .. } => u16::from(width.bits(64)),
            TypeShape::Float { bits } => u16::from(*bits),
            TypeShape::Bool => 8,
            _ => (types.size_of(*element)? * 8) as u16,
        };
        let total = elem_bits.checked_mul(*lanes)?;
        if matches!(total, 128 | 256 | 512) {
            return Some(total);
        }
    }
    None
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
        Self::build_with_predecessors(func).0
    }

    /// Return the predecessor lists already built by the dominator solver.
    pub fn build_with_predecessors(func: &Function) -> (Self, Vec<Vec<BlockId>>) {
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

        let dom = Self {
            rpo,
            rpo_pos,
            idom,
            children,
        };
        (dom, preds)
    }

    /// Require one reachable incoming edge, not just one distinct source.
    pub fn unique_reachable_pred(&self, preds: &[BlockId]) -> Option<BlockId> {
        let mut live = preds.iter().copied().filter(|p| self.rpo_pos[p.index()] != u32::MAX);
        let first = live.next()?;
        live.next().is_none().then_some(first)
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


#[test]
fn live_positions_keep_slice_indices_and_allow_snapshot_rewrites() {
    let mut types = RecordedTypes::new();
    let ty = types.intern_int(kfrc_body::IntegerWidth::W32, false);
    let mut f = Function::new("live", FunctionAbi::direct(0), ty, types);
    let ids: Vec<_> = (0..6).map(|i| f.alloc_scalar(i, ty)).collect();
    for &v in &[ids[0], ids[2], ids[5]] {
        f.inst_mut(v).mark_dead();
    }
    let positions: Vec<_> = f.live_positions(&ids[1..]).rev().map(|(i, v, _)| (i, v)).collect();
    assert_eq!(positions, [(3, ids[4]), (2, ids[3]), (0, ids[1])]);
    for &v in &ids {
        if let Some(r) = f.live_inst(v) {
            assert_eq!(r.op, Opcode::Const);
            f.inst_mut(v).mark_dead();
        }
    }
    assert_eq!(f.live_insts(&ids).count(), 0);
}

#[test]
fn branch_keeps_arguments_on_parallel_edges() {
    let yes = JumpTarget::new(BlockId(3), RangeU32::new(1, 2));
    let no = JumpTarget::new(BlockId(3), RangeU32::new(7, 2));
    let cond = ValueId(8);
    for (expected, a, b) in [(true, yes, no), (false, no, yes)] {
        let term = Terminator::branch_on(cond, expected, yes, no);
        assert_eq!(term.as_branch(), Some((cond, a, b)));
    }
    assert_eq!(Terminator::Goto(yes).as_branch(), None);
    assert_eq!(Terminator::Return(Some(cond)).as_branch(), None);
}

#[test]
fn copy_depth_and_opcode_specific_payloads() {
    let mut types = RecordedTypes::new();
    let ty = types.intern_int(kfrc_body::IntegerWidth::W32, false);
    let mut f = Function::new("copies", FunctionAbi::direct(0), ty, types);
    let mut ids = vec![f.alloc_scalar(0, ty)];
    for _ in 0..8 {
        let prev = *ids.last().unwrap();
        let r = InstRec::new(Opcode::Copy, AliasDomain::NONE, u32::MAX, prev.0, 0);
        assert_eq!((r.binary_op(), r.cast_kind()), (None, None));
        ids.push(f.alloc_value(r, ty));
    }
    for depth in 0..=9 {
        assert_eq!(f.strip_copies(ids[8], depth), ids[8usize.saturating_sub(depth)]);
    }
    assert!(f.get_inst(ValueId::NONE).is_none());
    assert!(f.get_inst(ValueId(ids.len() as u32)).is_none());
    let cast = InstRec::cast(CastKind::IntToInt, ids[0]);
    assert_eq!(cast.cast_kind(), Some(CastKind::IntToInt));
    assert!(!cast.is_copy_or_pointer_cast());
    assert!(InstRec::cast(CastKind::PtrToPtr, ids[0]).is_pointer_cast());
}
