//! Static 3-Phase Turboshaft-Style `CopyingPhase` Reducer Stack (`Backend v3` M3).
//!
//! Replaces scattered in-place micro-passes and O(N²) `rewrite_val_everywhere` scans with
//! compile-time monomorphized `Stack<Head, Tail>` reducer composition over a single RPO
//! old→new double-buffered copy (`CopyCtx`):
//! - Zero virtual dispatch (`dyn Reducer` is never used).
//! - O(1) SSA value remapping (`val_map`) eliminates all global `rewrite_val_everywhere` walks.
//! - Compile-tier aware (`CompileTier::{Tier0Cold, Tier1Warm, Tier2Hot}`) with a dedicated
//!   Phase 1 hook ready for Milestone 4's `PartialEscapeReducer`.

use kfrc_body::fx_hash::HashSet;
use kfrc_body::{BinaryOp, CastKind, IntegerWidth, SizeAlign, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, CompileTier, ConstData, FuncFlags, Function, InstRec, JumpTarget, Opcode, RangeU32,
    Terminator, ValueFact, ValueId, encode_binop, encode_cast,
};

use crate::reducers::switch_lut;

mod short_equality;
mod length_dispatch;

/// Action returned by [`Reducer::reduce_inst`] during a single-pass [`CopyingPhase`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReduceAction {
    /// Pass through to the next reducer in the static [`Stack`] (or default-emit at tail).
    Keep,
    /// Map `in_v` directly to an existing/newly-emitted output `ValueId` in O(1).
    Replace(ValueId),
    /// Drop `in_v` without emitting any instruction (e.g. dead pure instruction or absorbed node).
    Delete,
    /// Reducer already emitted custom instructions/blocks and updated `ctx` (e.g. block split).
    Custom,
}

/// Action returned by [`Reducer::reduce_term`] at the end of a block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TermAction {
    /// Pass through to the next reducer in the static [`Stack`] (or default-remap at tail).
    Keep,
    /// Reducer already emitted the output block's terminator onto `ctx.cur_out_blk`.
    Replaced,
}

/// Double-buffered single-pass copying context (`input` immutable, `output` built in RPO).
pub struct CopyCtx<'a> {
    pub input: &'a Function,
    pub output: Function,
    pub compile_tier: CompileTier,
    pub cur_in_blk: BlockId,
    pub cur_out_blk: BlockId,
    val_map: Vec<ValueId>,
    blk_map: Vec<Option<BlockId>>,
    pub changed: bool,
}

impl<'a> CopyCtx<'a> {
    #[inline]
    pub fn map_val(&self, old_v: ValueId) -> ValueId {
        let idx = old_v.index();
        if idx < self.val_map.len() && self.val_map[idx] != ValueId::NONE {
            self.val_map[idx]
        } else {
            old_v
        }
    }

    #[inline]
    pub fn set_val(&mut self, old_v: ValueId, new_v: ValueId) {
        let idx = old_v.index();
        if idx < self.val_map.len() {
            self.val_map[idx] = new_v;
        }
    }

    #[inline]
    pub fn map_block(&self, old_b: BlockId) -> Option<BlockId> {
        self.blk_map.get(old_b.index()).copied().flatten()
    }

    /// Remap a `JumpTarget` (block + edge arguments) from `input` into `output`.
    pub fn map_target(&mut self, jt: JumpTarget) -> JumpTarget {
        let out_blk = self
            .map_block(jt.block)
            .expect("reachable terminator targets a reachable block");
        let args = self.input.edge_arg_slice(jt.args);
        if args.is_empty() {
            JumpTarget {
                block: out_blk,
                args: RangeU32::EMPTY,
            }
        } else {
            let mapped: Vec<ValueId> = args.iter().map(|&v| self.map_val(v)).collect();
            let range = self.output.push_edge_args(&mapped);
            JumpTarget {
                block: out_blk,
                args: range,
            }
        }
    }

    /// Allocate a fresh output block inheriting `loop_depth` and `is_cold` from `cur_out_blk`.
    #[inline]
    pub fn new_block_like_cur(&mut self) -> BlockId {
        let ld = self.output.blocks[self.cur_out_blk.index()].loop_depth;
        let cold = self.output.blocks[self.cur_out_blk.index()].is_cold;
        let b = self.output.new_block();
        self.output.blocks[b.index()].loop_depth = ld;
        self.output.blocks[b.index()].is_cold = cold;
        b
    }

    /// Remap all value operands of `rec` (including `extra_slice` and `Select` `aux`) into `output`.
    pub fn remap_inst(&mut self, mut rec: InstRec) -> InstRec {
        match rec.op {
            Opcode::Param
            | Opcode::BlockParam
            | Opcode::Const
            | Opcode::SymbolAddr
            | Opcode::TlsAddr
            | Opcode::SlotAddr
            | Opcode::StorageLive
            | Opcode::StorageDead => {}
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
            | Opcode::ExtractWord
            | Opcode::VecUnary => {
                rec.a = self.map_val(ValueId(rec.a)).0;
            }
            Opcode::BinOp
            | Opcode::CheckedBinOp
            | Opcode::UpdateField
            | Opcode::MakeSlice
            | Opcode::IndexAddr
            | Opcode::Store
            | Opcode::BoundsCheck
            | Opcode::HeapAlloc
            | Opcode::PackWords
            | Opcode::VecBinOp => {
                rec.a = self.map_val(ValueId(rec.a)).0;
                rec.b = self.map_val(ValueId(rec.b)).0;
            }
            Opcode::Select => {
                rec.aux = self.map_val(ValueId(rec.aux)).0;
                rec.a = self.map_val(ValueId(rec.a)).0;
                rec.b = self.map_val(ValueId(rec.b)).0;
            }
            op if op.uses_extra_slice() => {
                let raw = self.input.extra_slice(rec.a, rec.b);
                if raw.is_empty() {
                    rec.a = 0;
                    rec.b = 0;
                } else {
                    let mapped: Vec<u32> = raw
                        .iter()
                        .map(|&r| self.map_val(ValueId(r)).0)
                        .collect();
                    let (es, el) = self.output.push_extra(&mapped);
                    rec.a = es;
                    rec.b = el;
                }
            }
            _ => {}
        }
        rec
    }

    /// Remap and append `in_v`/`rec` onto `cur_out_blk`, updating `val_map[in_v]`.
    pub fn emit_default(&mut self, in_v: ValueId, rec: InstRec) -> ValueId {
        let mapped = self.remap_inst(rec);
        let ty = self.input.ty(in_v);
        let fact = self.input.fact(in_v);
        let out_v = self.output.append_inst(self.cur_out_blk, mapped, ty, fact);
        self.set_val(in_v, out_v);
        out_v
    }

    /// Look up a scalar constant value for an already-mapped output `ValueId`.
    #[inline]
    pub fn out_scalar_const_u64(&self, out_v: ValueId) -> Option<u64> {
        if let ValueFact::Const(c) = self.output.fact(out_v) {
            return Some(c);
        }
        let rec = self.output.inst(out_v);
        if rec.op == Opcode::Const
            && let Some(ConstData::Scalar(c)) = self.output.consts.get(rec.aux as usize)
        {
            return Some(*c as u64);
        }
        None
    }

    #[inline]
    pub fn emit_scalar_const(&mut self, blk: BlockId, val: u64, ty: kfrc_body::TyId) -> ValueId {
        let cid = self.output.add_const(ConstData::Scalar(u128::from(val)));
        self.output.append_inst(
            blk,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            ty,
            ValueFact::Const(val),
        )
    }
}

/// Static zero-vtable reducer trait for [`CopyingPhase`] (`backend-core-upgrades.md` §1.2).
pub trait Reducer {
    fn begin_block(&mut self, _ctx: &mut CopyCtx<'_>, _in_blk: BlockId) {}
    fn reduce_inst(&mut self, ctx: &mut CopyCtx<'_>, rec: InstRec, in_v: ValueId) -> ReduceAction;
    fn reduce_term(
        &mut self,
        _ctx: &mut CopyCtx<'_>,
        _term: &Terminator,
        _in_blk: BlockId,
    ) -> TermAction {
        TermAction::Keep
    }
    fn finish(&mut self, _ctx: &mut CopyCtx<'_>) {}
}

/// Compile-time monomorphized reducer stack (`Head` runs before `Tail`, zero vtable).
pub struct Stack<Head: Reducer, Tail: Reducer> {
    pub head: Head,
    pub tail: Tail,
}

impl<Head: Reducer, Tail: Reducer> Stack<Head, Tail> {
    #[inline]
    pub const fn new(head: Head, tail: Tail) -> Self {
        Self { head, tail }
    }
}

impl<Head: Reducer, Tail: Reducer> Reducer for Stack<Head, Tail> {
    #[inline]
    fn begin_block(&mut self, ctx: &mut CopyCtx<'_>, in_blk: BlockId) {
        self.head.begin_block(ctx, in_blk);
        self.tail.begin_block(ctx, in_blk);
    }

    #[inline]
    fn reduce_inst(&mut self, ctx: &mut CopyCtx<'_>, rec: InstRec, in_v: ValueId) -> ReduceAction {
        match self.head.reduce_inst(ctx, rec, in_v) {
            ReduceAction::Keep => self.tail.reduce_inst(ctx, rec, in_v),
            other => other,
        }
    }

    #[inline]
    fn reduce_term(
        &mut self,
        ctx: &mut CopyCtx<'_>,
        term: &Terminator,
        in_blk: BlockId,
    ) -> TermAction {
        match self.head.reduce_term(ctx, term, in_blk) {
            TermAction::Keep => self.tail.reduce_term(ctx, term, in_blk),
            TermAction::Replaced => TermAction::Replaced,
        }
    }

    #[inline]
    fn finish(&mut self, ctx: &mut CopyCtx<'_>) {
        self.head.finish(ctx);
        self.tail.finish(ctx);
    }
}

/// Terminal base reducer that forwards every instruction & terminator to default emission.
pub struct IdentityReducer;

impl Reducer for IdentityReducer {
    #[inline]
    fn reduce_inst(
        &mut self,
        _ctx: &mut CopyCtx<'_>,
        _rec: InstRec,
        _in_v: ValueId,
    ) -> ReduceAction {
        ReduceAction::Keep
    }
}

/// Execute a single-pass RPO double-buffered [`CopyingPhase`] with a static [`Reducer`] stack.
///
/// Unreachable input blocks are pruned automatically, and every SSA operand is remapped in
/// O(1) via `val_map` without any `rewrite_val_everywhere` global walks.
pub fn run_copying_phase<R: Reducer>(mut input: Function, reducer: &mut R) -> (Function, bool) {
    if input.blocks.is_empty() {
        return (input, false);
    }

    let rpo = input.compute_rpo();
    let mut output = Function::new(
        input.symbol.clone(),
        input.abi.clone(),
        input.return_ty,
        std::mem::replace(&mut input.types, kfrc_body::RecordedTypes::new()),
    );
    output.calling_conv = input.calling_conv;
    output.compile_tier = input.compile_tier;
    output.is_nounwind = input.is_nounwind;
    output.slots = std::mem::take(&mut input.slots);
    output.retired_slots = std::mem::take(&mut input.retired_slots);
    output.slot_single_block_lifetime = std::mem::take(&mut input.slot_single_block_lifetime);
    output.slot_liveness_verified = std::mem::take(&mut input.slot_liveness_verified);
    output.slot_conflict_bits = std::mem::take(&mut input.slot_conflict_bits);
    output.symbols = std::mem::take(&mut input.symbols);
    output.consts = std::mem::take(&mut input.consts);
    output.callees = std::mem::take(&mut input.callees);
    output.indirect_abis = std::mem::take(&mut input.indirect_abis);
    output.inline_asms = std::mem::take(&mut input.inline_asms);
    output.heap_allocs = std::mem::take(&mut input.heap_allocs);
    output.owned_move_params = input.owned_move_params;
    output.frozen_ref_params = input.frozen_ref_params;
    output.local_alias_domains = std::mem::take(&mut input.local_alias_domains);
    output.semantic_loops = std::mem::take(&mut input.semantic_loops);
    output.container_elem_info = input.container_elem_info;
    output.intrinsics = std::mem::take(&mut input.intrinsics);
    output.data_objects = std::mem::take(&mut input.data_objects);
    output.deref_args = std::mem::take(&mut input.deref_args);
    output.protected_unique_mask = input.protected_unique_mask;
    output.protected_frozen_mask = input.protected_frozen_mask;
    output.target_features = std::mem::take(&mut input.target_features);
    output.weak_extern_symbols = std::mem::take(&mut input.weak_extern_symbols);

    let input_ref = &input;
    let mut val_map: Vec<ValueId> = vec![ValueId::NONE; input_ref.num_insts()];
    for (i, &old_p) in input_ref.param_values.iter().enumerate() {
        let rec = input_ref.inst(old_p);
        let ty = input_ref.ty(old_p);
        let fact = input_ref.fact(old_p);
        let new_p = output.alloc_inst(rec, ty, fact);
        output.param_values.push(new_p);
        output.param_tys.push(input_ref.param_tys[i]);
        val_map[old_p.index()] = new_p;
    }

    let mut blk_map: Vec<Option<BlockId>> = vec![None; input_ref.blocks.len()];
    for &old_bb in &rpo {
        let new_bb = output.new_block();
        output.blocks[new_bb.index()].loop_depth = input_ref.blocks[old_bb.index()].loop_depth;
        output.blocks[new_bb.index()].is_cold = input_ref.blocks[old_bb.index()].is_cold;
        output.blocks[new_bb.index()].returns_err = input_ref.blocks[old_bb.index()].returns_err;
        output.blocks[new_bb.index()].cold_path_hint =
            input_ref.blocks[old_bb.index()].cold_path_hint;
        output.blocks[new_bb.index()].required_features =
            input_ref.blocks[old_bb.index()].required_features;
        output.blocks[new_bb.index()].is_feature_guard =
            input_ref.blocks[old_bb.index()].is_feature_guard;
        blk_map[old_bb.index()] = Some(new_bb);
        for &old_bp in &input_ref.blocks[old_bb.index()].params {
            let new_bp = output.add_block_param(new_bb, input_ref.ty(old_bp));
            output.facts_mut()[new_bp.index()] = input_ref.fact(old_bp);
            val_map[old_bp.index()] = new_bp;
        }
    }

    let compile_tier = output.compile_tier;
    let mut ctx = CopyCtx {
        input: input_ref,
        output,
        compile_tier,
        cur_in_blk: BlockId(0),
        cur_out_blk: BlockId(0),
        val_map,
        blk_map,
        changed: rpo.len() < input_ref.blocks.len(),
    };

    for &in_bb in &rpo {
        let out_bb = ctx.blk_map[in_bb.index()].expect("rpo block allocated");
        ctx.cur_in_blk = in_bb;
        ctx.cur_out_blk = out_bb;
        reducer.begin_block(&mut ctx, in_bb);

        for &in_v in &ctx.input.blocks[in_bb.index()].insts {
            let rec = ctx.input.inst(in_v);
            if rec.is_dead() {
                continue;
            }
            match reducer.reduce_inst(&mut ctx, rec, in_v) {
                ReduceAction::Keep => {
                    ctx.emit_default(in_v, rec);
                }
                ReduceAction::Replace(out_v) => {
                    ctx.set_val(in_v, out_v);
                    ctx.changed = true;
                }
                ReduceAction::Delete => {
                    ctx.changed = true;
                }
                ReduceAction::Custom => {
                    ctx.changed = true;
                }
            }
        }

        let term = &ctx.input.blocks[in_bb.index()].term;
        if matches!(reducer.reduce_term(&mut ctx, term, in_bb), TermAction::Keep) {
            let mapped_term = match term {
                Terminator::Goto(t) => Terminator::Goto(ctx.map_target(*t)),
                Terminator::Branch {
                    cond,
                    then_target,
                    else_target,
                } => Terminator::Branch {
                    cond: ctx.map_val(*cond),
                    then_target: ctx.map_target(*then_target),
                    else_target: ctx.map_target(*else_target),
                },
                Terminator::Switch {
                    discriminant,
                    cases,
                    otherwise,
                } => {
                    let mapped_cases = cases
                        .iter()
                        .map(|&(k, t)| (k, ctx.map_target(t)))
                        .collect();
                    Terminator::Switch {
                        discriminant: ctx.map_val(*discriminant),
                        cases: mapped_cases,
                        otherwise: ctx.map_target(*otherwise),
                    }
                }
                Terminator::Return(rv) => Terminator::Return(rv.map(|v| ctx.map_val(v))),
                Terminator::Trap { reason } => Terminator::Trap { reason: *reason },
                Terminator::Unreachable => Terminator::Unreachable,
            };
            ctx.output.blocks[ctx.cur_out_blk.index()].term = mapped_term;
        } else {
            ctx.changed = true;
        }
    }

    reducer.finish(&mut ctx);
    let mut out = ctx.output;
    if ctx.changed {
        out.analyze_cfg_and_escapes();
        out.recompute_uses();
    } else {
        out.has_loops = input_ref.has_loops;
        out.single_natural_loop = input_ref.single_natural_loop;
        out.recompute_uses();
    }
    (out, ctx.changed)
}

// ============================================================================
// Concrete Static Reducers (Phase 1 Hook & Phase 3 Late Lowering Stack)
// ============================================================================

/// Phase 1 Semantic Early extension hook (reserved for Milestone 4 `PartialEscapeReducer`).
pub struct Phase1HookReducer;

impl Reducer for Phase1HookReducer {
    #[inline]
    fn reduce_inst(
        &mut self,
        _ctx: &mut CopyCtx<'_>,
        _rec: InstRec,
        _in_v: ValueId,
    ) -> ReduceAction {
        ReduceAction::Keep
    }
}

/// On-the-fly type-preserving `Opcode::Copy` elimination inside [`CopyingPhase`].
pub struct CopyChainReducer {
    pub copies_elided: u32,
}

impl CopyChainReducer {
    #[inline]
    pub const fn new() -> Self {
        Self { copies_elided: 0 }
    }
}

impl Reducer for CopyChainReducer {
    #[inline]
    fn reduce_inst(&mut self, ctx: &mut CopyCtx<'_>, rec: InstRec, in_v: ValueId) -> ReduceAction {
        if rec.op == Opcode::Copy {
            let src = ctx.map_val(ValueId(rec.a));
            if src != ValueId::NONE && ctx.output.ty(src) == ctx.input.ty(in_v) {
                self.copies_elided += 1;
                return ReduceAction::Replace(src);
            }
        }
        ReduceAction::Keep
    }
}

#[inline]
fn plain_target(block: BlockId) -> JumpTarget {
    JumpTarget {
        block,
        args: RangeU32::EMPTY,
    }
}

#[inline]
fn intern_u8(func: &mut Function) -> kfrc_body::TyId {
    func.types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    )
}

#[inline]
fn intern_u32(func: &mut Function) -> kfrc_body::TyId {
    func.types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: false,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    )
}

#[inline]
fn intern_i32(func: &mut Function) -> kfrc_body::TyId {
    func.types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: true,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    )
}

#[inline]
fn intern_u64(func: &mut Function) -> kfrc_body::TyId {
    func.types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    )
}

#[inline]
fn intern_bool(func: &mut Function) -> kfrc_body::TyId {
    func.types
        .intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }))
}

/// Phase 3 `SliceCmpReducer`: inline first-byte fast path before `memcmp`/`bcmp` calls on
/// unknown lengths directly inside [`CopyingPhase`] with **zero `rewrite_val_everywhere`**!
pub struct SliceCmpReducer {
    short_sites: kfrc_body::fx_hash::HashMap<ValueId, u8>,
    pub enabled: bool,
    pub slice_cmps_inlined: u32,
    max_short_sites: u32,
}

impl SliceCmpReducer {
    pub fn from_input(input: &Function, enabled: bool) -> Self {
        Self {
            short_sites: if enabled { short_equality::sites(input) } else { Default::default() },
            enabled,
            slice_cmps_inlined: 0,
            max_short_sites: 16,
        }
    }
}

impl Reducer for SliceCmpReducer {
    fn reduce_inst(&mut self, ctx: &mut CopyCtx<'_>, rec: InstRec, in_v: ValueId) -> ReduceAction {
        if !self.enabled
            || self.slice_cmps_inlined >= self.max_short_sites
            || rec.op != Opcode::Call
            || rec.b != 3
            || ctx.output.blocks[ctx.cur_out_blk.index()].is_cold
        {
            return ReduceAction::Keep;
        }
        let sym = &ctx.output.callees[rec.aux as usize].symbol;
        if sym != "memcmp" && sym != "bcmp" {
            return ReduceAction::Keep;
        }
        let ret_ty = ctx.input.ty(in_v);
        if ctx.output.scalar_int_info(ret_ty) != Some((32, true)) {
            return ReduceAction::Keep;
        }
        let raw_args = ctx.input.extra_slice(rec.a, rec.b);
        let a = ctx.map_val(ValueId(raw_args[0]));
        let b = ctx.map_val(ValueId(raw_args[1]));
        let len = ctx.map_val(ValueId(raw_args[2]));
        if let Some(&bytes) = self.short_sites.get(&in_v) {
            self.slice_cmps_inlined += 1;
            return ReduceAction::Replace(short_equality::emit(ctx, a, b, bytes, ret_ty));
        }
        if self.slice_cmps_inlined >= 16 || ctx.out_scalar_const_u64(len).is_some() {
            return ReduceAction::Keep;
        }

        let u8_ty = intern_u8(&mut ctx.output);
        let i32_ty = intern_i32(&mut ctx.output);
        let u64_ty = intern_u64(&mut ctx.output);
        let bool_ty = intern_bool(&mut ctx.output);

        let cur = ctx.cur_out_blk;
        let bb_first = ctx.new_block_like_cur();
        let bb_fallback = ctx.new_block_like_cur();
        let bb_cont = ctx.new_block_like_cur();
        let res_param = ctx.output.add_block_param(bb_cont, i32_ty);

        let len_ty = ctx.output.ty(len);
        let len64 = if ctx
            .output
            .scalar_int_info(len_ty)
            .is_some_and(|(bits, _)| bits == 64)
        {
            len
        } else {
            ctx.output.append_inst(
                cur,
                InstRec::new(
                    Opcode::Cast,
                    AliasDomain::NONE,
                    encode_cast(CastKind::IntToInt),
                    len.0,
                    0,
                ),
                u64_ty,
                ValueFact::Unknown,
            )
        };
        let zero64 = ctx.emit_scalar_const(cur, 0, u64_ty);
        let zero32 = ctx.emit_scalar_const(cur, 0, i32_ty);
        let nonempty = ctx.output.append_inst(
            cur,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Ne),
                len64.0,
                zero64.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        let e_empty = ctx.output.push_edge_args(&[zero32]);
        ctx.output.blocks[cur.index()].term = Terminator::Branch {
            cond: nonempty,
            then_target: plain_target(bb_first),
            else_target: JumpTarget {
                block: bb_cont,
                args: e_empty,
            },
        };

        // `bb_first`: compare first unsigned byte; return `diff` if `diff != 0 || len == 1`.
        let xa = ctx.output.append_inst(
            bb_first,
            InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, a.0, 0),
            u8_ty,
            ValueFact::Unknown,
        );
        let xb = ctx.output.append_inst(
            bb_first,
            InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, b.0, 0),
            u8_ty,
            ValueFact::Unknown,
        );
        let xa32 = ctx.output.append_inst(
            bb_first,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                xa.0,
                0,
            ),
            i32_ty,
            ValueFact::Unknown,
        );
        let xb32 = ctx.output.append_inst(
            bb_first,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                xb.0,
                0,
            ),
            i32_ty,
            ValueFact::Unknown,
        );
        let diff = ctx.output.append_inst(
            bb_first,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Sub),
                xa32.0,
                xb32.0,
            ),
            i32_ty,
            ValueFact::Unknown,
        );
        let zero32_f = ctx.emit_scalar_const(bb_first, 0, i32_ty);
        let is_ne = ctx.output.append_inst(
            bb_first,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Ne),
                diff.0,
                zero32_f.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        let one64 = ctx.emit_scalar_const(bb_first, 1, u64_ty);
        let is_len1 = ctx.output.append_inst(
            bb_first,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Eq),
                len64.0,
                one64.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        let done = ctx.output.append_inst(
            bb_first,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::BitOr),
                is_ne.0,
                is_len1.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        let e_diff = ctx.output.push_edge_args(&[diff]);
        ctx.output.blocks[bb_first.index()].term = Terminator::Branch {
            cond: done,
            then_target: JumpTarget {
                block: bb_cont,
                args: e_diff,
            },
            else_target: plain_target(bb_fallback),
        };

        // `bb_fallback`: invoke original `memcmp`/`bcmp` and forward result to `bb_cont`.
        let (es, el) = ctx.output.push_extra(&[a.0, b.0, len.0]);
        let call_out = ctx.output.append_inst(
            bb_fallback,
            InstRec::new(Opcode::Call, rec.alias, rec.aux, es, el),
            ret_ty,
            ctx.input.fact(in_v),
        );
        let e_call = ctx.output.push_edge_args(&[call_out]);
        ctx.output.blocks[bb_fallback.index()].term = Terminator::Goto(JumpTarget {
            block: bb_cont,
            args: e_call,
        });

        ctx.cur_out_blk = bb_cont;
        self.slice_cmps_inlined += 1;
        // O(1) SSA remap: all downstream uses of `in_v` read `res_param` directly!
        ReduceAction::Replace(res_param)
    }
}

/// Phase 3 `SmallCopyReducer`: expand unknown-length byte `CopyBytes` (`elem_size == 1`) with an
/// inline `len <= 16` overlapping 8/4/1B fast path (memmove-safe) inside [`CopyingPhase`].
pub struct SmallCopyReducer {
    pub enabled: bool,
    pub smallcopies_inlined: u32,
    allowed_sites: HashSet<ValueId>,
}

impl SmallCopyReducer {
    pub fn from_input(input: &Function, enabled: bool) -> Self {
        let mut allowed_sites = HashSet::default();
        let live_insts = input.live_inst_count();
        if !enabled || live_insts > 800 {
            return Self {
                enabled: false,
                smallcopies_inlined: 0,
                allowed_sites,
            };
        }
        let cap_enabled = !kfrc_cfg_ir::PassEnv::get().is_disabled("smallcopy_site_cap");
        let max_sites: usize = if cap_enabled && live_insts > 250 { 2 } else { 4 };
        let max_non_loop: usize = if cap_enabled && live_insts > 200 {
            1
        } else {
            max_sites
        };
        let leads_to_cold = |bi: usize| -> bool {
            match &input.blocks[bi].term {
                Terminator::Trap { .. } | Terminator::Unreachable => true,
                Terminator::Goto(t) => input.blocks[t.block.index()].is_cold,
                _ => false,
            }
        };
        let mut candidates: Vec<(u16, u32, usize, ValueId)> = Vec::new();
        for (bi, blk) in input.blocks.iter().enumerate() {
            if blk.is_cold || leads_to_cold(bi) {
                continue;
            }
            for (ii, &v) in blk.insts.iter().enumerate() {
                let rec = input.inst(v);
                if rec.is_dead() || rec.op != Opcode::CopyBytes || rec.aux != 1 || rec.b < 3 {
                    continue;
                }
                let args = input.extra_slice(rec.a, rec.b);
                let len = ValueId(args[2]);
                if matches!(input.fact(len), ValueFact::Const(_) | ValueFact::UnsignedRange { max: 0, .. }) {
                    continue;
                }
                let lrec = input.inst(len);
                if lrec.op == Opcode::Const
                    && matches!(input.consts.get(lrec.aux as usize), Some(ConstData::Scalar(_)))
                {
                    continue;
                }
                candidates.push((blk.loop_depth, bi as u32, ii, v));
            }
        }
        candidates.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        let mut non_loop_used = 0usize;
        for (depth, _, _, v) in candidates {
            if allowed_sites.len() >= max_sites {
                break;
            }
            if depth == 0 {
                if non_loop_used >= max_non_loop {
                    continue;
                }
                non_loop_used += 1;
            }
            allowed_sites.insert(v);
        }
        Self {
            enabled: !allowed_sites.is_empty(),
            smallcopies_inlined: 0,
            allowed_sites,
        }
    }
}

impl Reducer for SmallCopyReducer {
    fn reduce_inst(&mut self, ctx: &mut CopyCtx<'_>, rec: InstRec, in_v: ValueId) -> ReduceAction {
        if !self.enabled || !self.allowed_sites.contains(&in_v) {
            return ReduceAction::Keep;
        }
        let raw_args = ctx.input.extra_slice(rec.a, rec.b);
        let dst = ctx.map_val(ValueId(raw_args[0]));
        let src = ctx.map_val(ValueId(raw_args[1]));
        let len = ctx.map_val(ValueId(raw_args[2]));
        if ctx.out_scalar_const_u64(len).is_some() {
            return ReduceAction::Keep;
        }

        let u8_ty = intern_u8(&mut ctx.output);
        let u32_ty = intern_u32(&mut ctx.output);
        let u64_ty = intern_u64(&mut ctx.output);
        let bool_ty = intern_bool(&mut ctx.output);
        let len_ty = ctx.output.ty(len);
        let ptr_ty = ctx.output.ty(dst);

        let cur = ctx.cur_out_blk;
        let bb_le16 = ctx.new_block_like_cur();
        let bb_8_16 = ctx.new_block_like_cur();
        let bb_lt8 = ctx.new_block_like_cur();
        let bb_4_7 = ctx.new_block_like_cur();
        let bb_lt4 = ctx.new_block_like_cur();
        let bb_1_3 = ctx.new_block_like_cur();
        let bb_call = ctx.new_block_like_cur();
        let bb_cont = ctx.new_block_like_cur();

        let len64 = if ctx
            .output
            .scalar_int_info(len_ty)
            .is_some_and(|(b, _)| b == 64)
        {
            len
        } else {
            ctx.output.append_inst(
                cur,
                InstRec::new(
                    Opcode::Cast,
                    AliasDomain::NONE,
                    encode_cast(CastKind::IntToInt),
                    len.0,
                    0,
                ),
                u64_ty,
                ValueFact::Unknown,
            )
        };

        // `cur`: if len > 16 -> bb_call else bb_le16
        let c16 = ctx.emit_scalar_const(cur, 16, u64_ty);
        let gt16 = ctx.output.append_inst(
            cur,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Gt),
                len64.0,
                c16.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        ctx.output.blocks[cur.index()].term = Terminator::Branch {
            cond: gt16,
            then_target: plain_target(bb_call),
            else_target: plain_target(bb_le16),
        };

        // `bb_call`: original CopyBytes -> bb_cont
        let mapped_copy = ctx.remap_inst(rec);
        let copy_out = ctx.output.append_inst(
            bb_call,
            mapped_copy,
            ctx.input.ty(in_v),
            ctx.input.fact(in_v),
        );
        ctx.set_val(in_v, copy_out);
        ctx.output.blocks[bb_call.index()].term = Terminator::Goto(plain_target(bb_cont));

        // `bb_le16`: if len >= 8 -> bb_8_16 else bb_lt8
        let c8 = ctx.emit_scalar_const(bb_le16, 8, u64_ty);
        let ge8 = ctx.output.append_inst(
            bb_le16,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Ge),
                len64.0,
                c8.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        ctx.output.blocks[bb_le16.index()].term = Terminator::Branch {
            cond: ge8,
            then_target: plain_target(bb_8_16),
            else_target: plain_target(bb_lt8),
        };

        // `bb_8_16`: overlapping 2×8B (load both before storing -> memmove safe!)
        {
            let c8_b = ctx.emit_scalar_const(bb_8_16, 8, u64_ty);
            let off_hi = ctx.output.append_inst(
                bb_8_16,
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::Sub),
                    len64.0,
                    c8_b.0,
                ),
                u64_ty,
                ValueFact::Unknown,
            );
            let s_hi_ptr = ctx.output.append_inst(
                bb_8_16,
                InstRec::new(
                    Opcode::IndexAddr,
                    AliasDomain::SHARED_UNKNOWN,
                    1,
                    src.0,
                    off_hi.0,
                ),
                ptr_ty,
                ValueFact::Unknown,
            );
            let d_hi_ptr = ctx.output.append_inst(
                bb_8_16,
                InstRec::new(
                    Opcode::IndexAddr,
                    AliasDomain::SHARED_UNKNOWN,
                    1,
                    dst.0,
                    off_hi.0,
                ),
                ptr_ty,
                ValueFact::Unknown,
            );
            let v_lo = ctx.output.append_inst(
                bb_8_16,
                InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, src.0, 0),
                u64_ty,
                ValueFact::Unknown,
            );
            let v_hi = ctx.output.append_inst(
                bb_8_16,
                InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, s_hi_ptr.0, 0),
                u64_ty,
                ValueFact::Unknown,
            );
            ctx.output.append_inst(
                bb_8_16,
                InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, dst.0, v_lo.0),
                u64_ty,
                ValueFact::Unknown,
            );
            ctx.output.append_inst(
                bb_8_16,
                InstRec::new(
                    Opcode::Store,
                    AliasDomain::SHARED_UNKNOWN,
                    0,
                    d_hi_ptr.0,
                    v_hi.0,
                ),
                u64_ty,
                ValueFact::Unknown,
            );
            ctx.output.blocks[bb_8_16.index()].term = Terminator::Goto(plain_target(bb_cont));
        }

        // `bb_lt8`: if len >= 4 -> bb_4_7 else bb_lt4
        let c4 = ctx.emit_scalar_const(bb_lt8, 4, u64_ty);
        let ge4 = ctx.output.append_inst(
            bb_lt8,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Ge),
                len64.0,
                c4.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        ctx.output.blocks[bb_lt8.index()].term = Terminator::Branch {
            cond: ge4,
            then_target: plain_target(bb_4_7),
            else_target: plain_target(bb_lt4),
        };

        // `bb_4_7`: overlapping 2×4B (load both first)
        {
            let c4_b = ctx.emit_scalar_const(bb_4_7, 4, u64_ty);
            let off_hi = ctx.output.append_inst(
                bb_4_7,
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::Sub),
                    len64.0,
                    c4_b.0,
                ),
                u64_ty,
                ValueFact::Unknown,
            );
            let s_hi_ptr = ctx.output.append_inst(
                bb_4_7,
                InstRec::new(
                    Opcode::IndexAddr,
                    AliasDomain::SHARED_UNKNOWN,
                    1,
                    src.0,
                    off_hi.0,
                ),
                ptr_ty,
                ValueFact::Unknown,
            );
            let d_hi_ptr = ctx.output.append_inst(
                bb_4_7,
                InstRec::new(
                    Opcode::IndexAddr,
                    AliasDomain::SHARED_UNKNOWN,
                    1,
                    dst.0,
                    off_hi.0,
                ),
                ptr_ty,
                ValueFact::Unknown,
            );
            let v_lo = ctx.output.append_inst(
                bb_4_7,
                InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, src.0, 0),
                u32_ty,
                ValueFact::Unknown,
            );
            let v_hi = ctx.output.append_inst(
                bb_4_7,
                InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, s_hi_ptr.0, 0),
                u32_ty,
                ValueFact::Unknown,
            );
            ctx.output.append_inst(
                bb_4_7,
                InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, dst.0, v_lo.0),
                u32_ty,
                ValueFact::Unknown,
            );
            ctx.output.append_inst(
                bb_4_7,
                InstRec::new(
                    Opcode::Store,
                    AliasDomain::SHARED_UNKNOWN,
                    0,
                    d_hi_ptr.0,
                    v_hi.0,
                ),
                u32_ty,
                ValueFact::Unknown,
            );
            ctx.output.blocks[bb_4_7.index()].term = Terminator::Goto(plain_target(bb_cont));
        }

        // `bb_lt4`: if len != 0 -> bb_1_3 else bb_cont
        let c0 = ctx.emit_scalar_const(bb_lt4, 0, u64_ty);
        let ne0 = ctx.output.append_inst(
            bb_lt4,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Ne),
                len64.0,
                c0.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        ctx.output.blocks[bb_lt4.index()].term = Terminator::Branch {
            cond: ne0,
            then_target: plain_target(bb_1_3),
            else_target: plain_target(bb_cont),
        };

        // `bb_1_3`: bytes 0, len >> 1, and len - 1 (load all three before storing!)
        {
            let c1 = ctx.emit_scalar_const(bb_1_3, 1, u64_ty);
            let mid = ctx.output.append_inst(
                bb_1_3,
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::Shr),
                    len64.0,
                    c1.0,
                ),
                u64_ty,
                ValueFact::Unknown,
            );
            let last = ctx.output.append_inst(
                bb_1_3,
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::Sub),
                    len64.0,
                    c1.0,
                ),
                u64_ty,
                ValueFact::Unknown,
            );
            let s_mid = ctx.output.append_inst(
                bb_1_3,
                InstRec::new(Opcode::IndexAddr, AliasDomain::SHARED_UNKNOWN, 1, src.0, mid.0),
                ptr_ty,
                ValueFact::Unknown,
            );
            let s_last = ctx.output.append_inst(
                bb_1_3,
                InstRec::new(
                    Opcode::IndexAddr,
                    AliasDomain::SHARED_UNKNOWN,
                    1,
                    src.0,
                    last.0,
                ),
                ptr_ty,
                ValueFact::Unknown,
            );
            let d_mid = ctx.output.append_inst(
                bb_1_3,
                InstRec::new(Opcode::IndexAddr, AliasDomain::SHARED_UNKNOWN, 1, dst.0, mid.0),
                ptr_ty,
                ValueFact::Unknown,
            );
            let d_last = ctx.output.append_inst(
                bb_1_3,
                InstRec::new(
                    Opcode::IndexAddr,
                    AliasDomain::SHARED_UNKNOWN,
                    1,
                    dst.0,
                    last.0,
                ),
                ptr_ty,
                ValueFact::Unknown,
            );
            let b0 = ctx.output.append_inst(
                bb_1_3,
                InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, src.0, 0),
                u8_ty,
                ValueFact::Unknown,
            );
            let bm = ctx.output.append_inst(
                bb_1_3,
                InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, s_mid.0, 0),
                u8_ty,
                ValueFact::Unknown,
            );
            let bl = ctx.output.append_inst(
                bb_1_3,
                InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, s_last.0, 0),
                u8_ty,
                ValueFact::Unknown,
            );
            ctx.output.append_inst(
                bb_1_3,
                InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, dst.0, b0.0),
                u8_ty,
                ValueFact::Unknown,
            );
            ctx.output.append_inst(
                bb_1_3,
                InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, d_mid.0, bm.0),
                u8_ty,
                ValueFact::Unknown,
            );
            ctx.output.append_inst(
                bb_1_3,
                InstRec::new(
                    Opcode::Store,
                    AliasDomain::SHARED_UNKNOWN,
                    0,
                    d_last.0,
                    bl.0,
                ),
                u8_ty,
                ValueFact::Unknown,
            );
            ctx.output.blocks[bb_1_3.index()].term = Terminator::Goto(plain_target(bb_cont));
        }

        ctx.cur_out_blk = bb_cont;
        self.smallcopies_inlined += 1;
        ReduceAction::Custom
    }
}

/// Phase 3 `SwitchLutReducer`: records dense `Switch` terminators during the RPO walk and
/// lowers them to linear/bitmask/`.rodata` LUTs in `finish`.
pub struct SwitchLutReducer {
    pub enabled: bool,
    saw_switch: bool,
    pub switches_lut_lowered: u32,
}

impl SwitchLutReducer {
    #[inline]
    pub const fn new(enabled: bool) -> Self {
        Self {
            enabled,
            saw_switch: false,
            switches_lut_lowered: 0,
        }
    }
}

impl Reducer for SwitchLutReducer {
    #[inline]
    fn reduce_inst(
        &mut self,
        _ctx: &mut CopyCtx<'_>,
        _rec: InstRec,
        _in_v: ValueId,
    ) -> ReduceAction {
        ReduceAction::Keep
    }

    #[inline]
    fn reduce_term(
        &mut self,
        _ctx: &mut CopyCtx<'_>,
        term: &Terminator,
        _in_blk: BlockId,
    ) -> TermAction {
        if self.enabled && matches!(term, Terminator::Switch { .. }) {
            self.saw_switch = true;
        }
        TermAction::Keep
    }

    fn finish(&mut self, ctx: &mut CopyCtx<'_>) {
        if self.enabled && self.saw_switch {
            let lowered = switch_lut::run_switch_lut(&mut ctx.output);
            if lowered > 0 {
                self.switches_lut_lowered += lowered;
                ctx.changed = true;
            }
        }
    }
}

/// Telemetry returned by the fused Phase 3 late lowering stack.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LateLowerStats {
    pub copies_elided: u32,
    pub smallcopies_inlined: u32,
    pub slice_cmps_inlined: u32,
    pub switches_lut_lowered: u32,
}

/// Execute Phase 3 (`Late Lower & Cleanup`) as a single monomorphized [`CopyingPhase`]
/// combining `CopyChainReducer` → `SmallCopyReducer` → `SliceCmpReducer` → `SwitchLutReducer`.
///
/// Zero-cost O(1) bypass when none of the enabled late reducers have candidate ops in `func`.
pub fn run_phase3_late_lower(
    mut func: Function,
    flags: FuncFlags,
    enable_switch_lut: bool,
    enable_slice_cmp: bool,
    enable_smallcopy: bool,
) -> (Function, LateLowerStats) {
    let want_lut = enable_switch_lut && flags.has(FuncFlags::HAS_SWITCH);
    let want_scmp = enable_slice_cmp
        && flags.has(FuncFlags::HAS_CALLS)
        && func
            .callees
            .iter()
            .any(|c| c.symbol == "memcmp" || c.symbol == "bcmp");
    let smallcopy = SmallCopyReducer::from_input(
        &func,
        enable_smallcopy && flags.has(FuncFlags::HAS_COPY_BYTES),
    );
    let want_sc = smallcopy.enabled;

    if !want_lut && !want_scmp && !want_sc {
        return (func, LateLowerStats::default());
    }

    let mut slice_cmp = SliceCmpReducer::from_input(&func, want_scmp);
    if slice_cmp.short_sites.len() >= 6
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("length_dispatch")
        && length_dispatch::group(&mut func)
    {
        // Grouped comparisons are bounded straight-line loads, not the
        // multi-block fallback used for dynamic lengths.
        slice_cmp.max_short_sites = 64;
    }
    let mut stack = Stack::new(
        CopyChainReducer::new(),
        Stack::new(
            smallcopy,
            Stack::new(
                slice_cmp,
                Stack::new(SwitchLutReducer::new(want_lut), IdentityReducer),
            ),
        ),
    );

    let (out, _changed) = run_copying_phase(func, &mut stack);
    let stats = LateLowerStats {
        copies_elided: stack.head.copies_elided,
        smallcopies_inlined: stack.tail.head.smallcopies_inlined,
        slice_cmps_inlined: stack.tail.tail.head.slice_cmps_inlined,
        switches_lut_lowered: stack.tail.tail.tail.head.switches_lut_lowered,
    };
    (out, stats)
}
