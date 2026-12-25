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
use kfrc_body::{BinaryOp, CastKind, IntegerWidth, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, CompileTier, ConstData, FuncFlags, Function, InstRec, JumpTarget, Opcode, Terminator, ValueFact, ValueId,
};

use crate::reducers::{intern_bool, intern_u8, intern_u32, intern_u64, plain_target, switch_lut};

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
        Self::mapped(&self.val_map, old_v)
    }

    #[inline]
    fn mapped(values: &[ValueId], v: ValueId) -> ValueId {
        values.get(v.index()).copied().filter(|id| id.is_valid()).unwrap_or(v)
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
        let out_blk = self.map_block(jt.block).expect("reachable terminator targets a reachable block");
        let args = self.input.edge_arg_slice(jt.args);
        let values = &self.val_map;
        JumpTarget::new(out_blk, self.output.import_edge_args(args, |v| Self::mapped(values, v)))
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
        // The copying phase canonicalizes empty argument lists to (0, 0).
        if rec.op.uses_extra_slice() && rec.b == 0 {
            rec.a = 0;
            return rec;
        }
        let values = &self.val_map;
        self.output.import_record(self.input, rec, |v| Self::mapped(values, v))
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
        crate::util::const_scalar_of(&self.output, out_v)
    }

    #[inline]
    pub fn emit_scalar_const(&mut self, blk: BlockId, val: u64, ty: kfrc_body::TyId) -> ValueId {
        self.output.emit_scalar(blk, u128::from(val), ty)
    }
}

/// Static zero-vtable reducer trait for [`CopyingPhase`] (`backend-core-upgrades.md` §1.2).
pub trait Reducer {
    fn begin_block(&mut self, _ctx: &mut CopyCtx<'_>, _in_blk: BlockId) {}
    fn reduce_inst(&mut self, ctx: &mut CopyCtx<'_>, rec: InstRec, in_v: ValueId) -> ReduceAction;
    fn reduce_term(&mut self, _ctx: &mut CopyCtx<'_>, _term: &Terminator, _in_blk: BlockId) -> TermAction {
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
    fn reduce_term(&mut self, ctx: &mut CopyCtx<'_>, term: &Terminator, in_blk: BlockId) -> TermAction {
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
    fn reduce_inst(&mut self, _ctx: &mut CopyCtx<'_>, _rec: InstRec, _in_v: ValueId) -> ReduceAction {
        ReduceAction::Keep
    }
}

/// Transfer the tables whose indices survive both graph-copying passes
/// unchanged. Constants, callees and slot liveness are pass-specific:
/// the forward reducer re-interns or recomputes them as it rewrites the graph.
pub(crate) fn seed_copy(
    input: &mut Function,
    output: &mut Function,
    rpo: &[BlockId],
    reachable: Option<&[bool]>,
) -> (Vec<ValueId>, Vec<Option<BlockId>>) {
    output.calling_conv = input.calling_conv;
    output.compile_tier = input.compile_tier;
    output.is_nounwind = input.is_nounwind;
    output.slots = std::mem::take(&mut input.slots);
    output.retired_slots = std::mem::take(&mut input.retired_slots);
    output.symbols = std::mem::take(&mut input.symbols);
    output.indirect_abis = std::mem::take(&mut input.indirect_abis);
    output.inline_asms = std::mem::take(&mut input.inline_asms);
    output.heap_allocs = std::mem::take(&mut input.heap_allocs);
    output.owned_move_params = input.owned_move_params;
    output.frozen_ref_params = input.frozen_ref_params;
    output.container_elem_info = input.container_elem_info;
    output.intrinsics = std::mem::take(&mut input.intrinsics);
    output.data_objects = std::mem::take(&mut input.data_objects);
    output.deref_args = std::mem::take(&mut input.deref_args);
    output.protected_unique_mask = input.protected_unique_mask;
    output.protected_frozen_mask = input.protected_frozen_mask;
    output.target_features = std::mem::take(&mut input.target_features);
    output.weak_extern_symbols = std::mem::take(&mut input.weak_extern_symbols);

    let mut val_map: Vec<ValueId> = vec![ValueId::NONE; input.num_insts()];
    for (i, &old_p) in input.param_values.iter().enumerate() {
        let rec = input.inst(old_p);
        let ty = input.ty(old_p);
        let fact = input.fact(old_p);
        let new_p = output.alloc_inst(rec, ty, fact);
        output.param_values.push(new_p);
        output.param_tys.push(input.param_tys[i]);
        val_map[old_p.index()] = new_p;
    }

    let mut blk_map: Vec<Option<BlockId>> = vec![None; input.blocks.len()];
    for &old_bb in rpo {
        if reachable.is_some_and(|live| !live[old_bb.index()]) { continue; }
        let new_bb = output.new_block();
        let src = &input.blocks[old_bb.index()];
        let dest = &mut output.blocks[new_bb.index()];
        dest.loop_depth = src.loop_depth;
        dest.is_cold = src.is_cold;
        dest.returns_err = src.returns_err;
        dest.cold_path_hint = src.cold_path_hint;
        dest.required_features = src.required_features;
        dest.is_feature_guard = src.is_feature_guard;
        blk_map[old_bb.index()] = Some(new_bb);
        for &old_bp in &src.params {
            let new_bp = output.add_block_param(new_bb, input.ty(old_bp));
            output.facts_mut()[new_bp.index()] = input.fact(old_bp);
            val_map[old_bp.index()] = new_bp;
        }
    }
    (val_map, blk_map)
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
    output.slot_single_block_lifetime = std::mem::take(&mut input.slot_single_block_lifetime);
    output.slot_liveness_verified = std::mem::take(&mut input.slot_liveness_verified);
    output.slot_conflict_bits = std::mem::take(&mut input.slot_conflict_bits);
    output.consts = std::mem::take(&mut input.consts);
    output.callees = std::mem::take(&mut input.callees);
    let (val_map, blk_map) = seed_copy(&mut input, &mut output, &rpo, None);
    let input_ref = &input;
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

        for (in_v, rec) in ctx.input.live_insts(&ctx.input.blocks[in_bb.index()].insts) {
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
            let mut mapped_term = term.clone();
            mapped_term.remap_operand(|v| ctx.map_val(v));
            mapped_term.for_each_target_mut(|t| *t = ctx.map_target(*t));
            ctx.output.blocks[ctx.cur_out_blk.index()].term = mapped_term;
        } else {
            ctx.changed = true;
        }
    }

    reducer.finish(&mut ctx);
    let mut out = ctx.output;
    if ctx.changed {
        out.analyze_cfg_and_uses();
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
    fn reduce_inst(&mut self, _ctx: &mut CopyCtx<'_>, _rec: InstRec, _in_v: ValueId) -> ReduceAction {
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

/// Known length facts for a dynamic `memcmp`/`bcmp` callsite derived from [`crate::semantic::SemanticAnalysis`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SliceCmpLenFact {
    may_be_zero: bool,
    may_be_one: bool,
    known_le_one: bool,
}

impl Default for SliceCmpLenFact {
    fn default() -> Self {
        Self { may_be_zero: true, may_be_one: true, known_le_one: false }
    }
}

/// Phase 3 `SliceCmpReducer`: inline first-byte fast path before `memcmp`/`bcmp` calls on
/// unknown lengths directly inside [`CopyingPhase`] with **zero `rewrite_val_everywhere`**!
pub struct SliceCmpReducer {
    short_sites: kfrc_body::fx_hash::HashMap<ValueId, u8>,
    len_facts: kfrc_body::fx_hash::HashMap<ValueId, SliceCmpLenFact>,
    pub enabled: bool,
    pub slice_cmps_inlined: u32,
    max_short_sites: u32,
}

impl SliceCmpReducer {
    pub fn from_input(input: &Function, enabled: bool) -> Self {
        Self::from_input_with_semantic(input, None, enabled)
    }

    pub fn from_input_with_semantic(
        input: &Function,
        semantic: Option<&crate::semantic::SemanticAnalysis>,
        enabled: bool,
    ) -> Self {
        let short_sites = if enabled { short_equality::sites(input) } else { Default::default() };
        let mut len_facts = kfrc_body::fx_hash::HashMap::default();
        if enabled
            && let Some(sem) = semantic
            && !kfrc_cfg_ir::PassEnv::get().is_disabled("slice_cmp_semantic")
        {
            for (bi, blk) in input.blocks.iter().enumerate() {
                if blk.is_cold { continue; }
                let has_dyn_cmp = blk.insts.iter().any(|&v| {
                    let r = input.inst(v);
                    !r.is_dead()
                        && r.op == Opcode::Call
                        && r.b == 3
                        && !short_sites.contains_key(&v)
                        && input
                            .callees
                            .get(r.aux as usize)
                            .is_some_and(|c| c.symbol == "memcmp" || c.symbol == "bcmp")
                });
                if !has_dyn_cmp { continue; }
                let mut local_rel =
                    sem.dom_rel.as_ref().and_then(|dr| dr.entry.get(bi).cloned()).unwrap_or_default();
                for (v, rec) in input.live_insts(&blk.insts) {
                    if matches!(rec.op, Opcode::Assume | Opcode::BoundsCheck) {
                        local_rel.step_inst(input, &sem.vals, v);
                        continue;
                    }
                    if rec.op != Opcode::Call || rec.b != 3 || short_sites.contains_key(&v) { continue; }
                    let Some(c) = input.callees.get(rec.aux as usize) else { continue; };
                    if c.symbol != "memcmp" && c.symbol != "bcmp" { continue; }
                    if input.scalar_int_info(input.ty(v)) != Some((32, true)) { continue; }
                    let len = ValueId(input.extra_slice(rec.a, rec.b)[2]);
                    if !input.scalar_int_info(input.ty(len)).is_some_and(|(_, signed)| !signed) {
                        continue;
                    }
                    let q = crate::semantic::SemanticQuery::with_block_rel(input, &sem.vals, Some(&local_rel));
                    let may_be_zero = q.may_equal_const(len, 0, None) && !q.proves_u_ge_const(len, 1, None);
                    let may_be_one = q.may_equal_const(len, 1, None) && !q.proves_u_ge_const(len, 2, None);
                    let known_le_one = q.max_u_of(len, None, 3).is_some_and(|m| m <= 1);
                    if !may_be_zero || !may_be_one || known_le_one {
                        len_facts.insert(v, SliceCmpLenFact { may_be_zero, may_be_one, known_le_one });
                    }
                }
            }
        }
        Self { short_sites, len_facts, enabled, slice_cmps_inlined: 0, max_short_sites: 16 }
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

        let fact = self.len_facts.get(&in_v).copied().unwrap_or_default();
        // Contradictory/unreachable path facts: keep original call rather than fabricating UB.
        if !fact.may_be_zero && !fact.may_be_one && fact.known_le_one {
            return ReduceAction::Keep;
        }

        let u8_ty = intern_u8(&mut ctx.output);
        let i32_ty = ctx.output.types.intern_int(IntegerWidth::W32, true);
        let u64_ty = intern_u64(&mut ctx.output);
        let bool_ty = intern_bool(&mut ctx.output);
        let cur = ctx.cur_out_blk;

        // Provably `len == 0`: constant 0 with zero memory loads or branches.
        if fact.may_be_zero && !fact.may_be_one && fact.known_le_one {
            let zero32 = ctx.emit_scalar_const(cur, 0, ret_ty);
            self.slice_cmps_inlined += 1;
            return ReduceAction::Replace(zero32);
        }
        // Provably `len == 1`: exact single-byte signed difference, zero branches or libc call.
        if !fact.may_be_zero && fact.may_be_one && fact.known_le_one {
            let xa = ctx.output.emit_load(cur, AliasDomain::SHARED_UNKNOWN, a, 0, u8_ty);
            let xb = ctx.output.emit_load(cur, AliasDomain::SHARED_UNKNOWN, b, 0, u8_ty);
            let xa32 = ctx.output.emit_cast(cur, CastKind::IntToInt, xa, ret_ty);
            let xb32 = ctx.output.emit_cast(cur, CastKind::IntToInt, xb, ret_ty);
            let diff = ctx.output.emit_binop(cur, BinaryOp::Sub, xa32, xb32, ret_ty);
            self.slice_cmps_inlined += 1;
            return ReduceAction::Replace(diff);
        }

        let bb_cont = ctx.new_block_like_cur();
        let res_param = ctx.output.add_block_param(bb_cont, i32_ty);

        let len_ty = ctx.output.ty(len);
        let need_len64 = fact.may_be_zero || (fact.may_be_one && !fact.known_le_one);
        let len64 = if !need_len64 {
            len
        } else if ctx.output.scalar_int_info(len_ty).is_some_and(|(bits, _)| bits == 64) {
            len
        } else {
            ctx.output.emit_cast(cur, CastKind::IntToInt, len, u64_ty)
        };

        let first_blk = if fact.may_be_zero {
            let bb_first = ctx.new_block_like_cur();
            let zero64 = ctx.emit_scalar_const(cur, 0, u64_ty);
            let zero32 = ctx.emit_scalar_const(cur, 0, i32_ty);
            let nonempty = ctx.output.emit_binop(cur, BinaryOp::Ne, len64, zero64, bool_ty);
            let e_empty = ctx.output.push_edge_args(&[zero32]);
            ctx.output.blocks[cur.index()].term =
                Terminator::branch(nonempty, plain_target(bb_first), JumpTarget::new(bb_cont, e_empty));
            bb_first
        } else {
            cur
        };

        // `first_blk`: compare first unsigned byte; return `diff` if `diff != 0` (or `len == 1` when possible).
        let xa = ctx.output.emit_load(first_blk, AliasDomain::SHARED_UNKNOWN, a, 0, u8_ty);
        let xb = ctx.output.emit_load(first_blk, AliasDomain::SHARED_UNKNOWN, b, 0, u8_ty);
        let xa32 = ctx.output.emit_cast(first_blk, CastKind::IntToInt, xa, i32_ty);
        let xb32 = ctx.output.emit_cast(first_blk, CastKind::IntToInt, xb, i32_ty);
        let diff = ctx.output.emit_binop(first_blk, BinaryOp::Sub, xa32, xb32, i32_ty);
        let e_diff = ctx.output.push_edge_args(&[diff]);
        if fact.known_le_one {
            // `len <= 1` and `len != 0` here => `len == 1`, no fallback call needed.
            ctx.output.blocks[first_blk.index()].term = Terminator::Goto(JumpTarget::new(bb_cont, e_diff));
        } else {
            let bb_fallback = ctx.new_block_like_cur();
            let zero32_f = ctx.emit_scalar_const(first_blk, 0, i32_ty);
            let is_ne = ctx.output.emit_binop(first_blk, BinaryOp::Ne, diff, zero32_f, bool_ty);
            let done = if fact.may_be_one {
                let one64 = ctx.emit_scalar_const(first_blk, 1, u64_ty);
                let is_len1 = ctx.output.emit_binop(first_blk, BinaryOp::Eq, len64, one64, bool_ty);
                ctx.output.emit_binop(first_blk, BinaryOp::BitOr, is_ne, is_len1, bool_ty)
            } else {
                is_ne
            };
            ctx.output.blocks[first_blk.index()].term =
                Terminator::branch(done, JumpTarget::new(bb_cont, e_diff), plain_target(bb_fallback));

            // `bb_fallback`: invoke original `memcmp`/`bcmp` and forward result to `bb_cont`.
            let (es, el) = ctx.output.push_extra(&[a.0, b.0, len.0]);
            let call_out = ctx.output.append_inst(
                bb_fallback,
                InstRec::new(Opcode::Call, rec.alias, rec.aux, es, el),
                ret_ty,
                ctx.input.fact(in_v),
            );
            let e_call = ctx.output.push_edge_args(&[call_out]);
            ctx.output.blocks[bb_fallback.index()].term = Terminator::Goto(JumpTarget::new(bb_cont, e_call));
        }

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
            return Self { enabled: false, smallcopies_inlined: 0, allowed_sites };
        }
        let cap_enabled = !kfrc_cfg_ir::PassEnv::get().is_disabled("smallcopy_site_cap");
        let max_sites: usize = if cap_enabled && live_insts > 250 { 2 } else { 4 };
        let max_non_loop: usize = if cap_enabled && live_insts > 200 { 1 } else { max_sites };
        let leads_to_cold = |bi: usize| -> bool {
            match &input.blocks[bi].term {
                Terminator::Trap { .. } | Terminator::Unreachable => true,
                Terminator::Goto(t) => input.blocks[t.block.index()].is_cold,
                _ => false,
            }
        };
        let mut candidates: Vec<(u16, u32, usize, ValueId)> = Vec::new();
        for (bi, blk) in input.blocks.iter().enumerate() {
            if blk.is_cold || leads_to_cold(bi) { continue; }
            for (ii, v, rec) in input.live_positions(&blk.insts) {
                if rec.op != Opcode::CopyBytes || rec.aux != 1 || rec.b < 3 { continue; }
                let args = input.extra_slice(rec.a, rec.b);
                let len = ValueId(args[2]);
                if matches!(input.fact(len), ValueFact::Const(_) | ValueFact::UnsignedRange { max: 0, .. }) {
                    continue;
                }
                let lrec = input.inst(len);
                if lrec.op == Opcode::Const && matches!(input.consts.get(lrec.aux as usize), Some(ConstData::Scalar(_)))
                {
                    continue;
                }
                candidates.push((blk.loop_depth, bi as u32, ii, v));
            }
        }
        candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
        let mut non_loop_used = 0usize;
        for (depth, _, _, v) in candidates {
            if allowed_sites.len() >= max_sites { break; }
            if depth == 0 {
                if non_loop_used >= max_non_loop { continue; }
                non_loop_used += 1;
            }
            allowed_sites.insert(v);
        }
        Self { enabled: !allowed_sites.is_empty(), smallcopies_inlined: 0, allowed_sites }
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

        let len64 = if ctx.output.scalar_int_info(len_ty).is_some_and(|(b, _)| b == 64) {
            len
        } else {
            ctx.output.emit_cast(cur, CastKind::IntToInt, len, u64_ty)
        };

        // `cur`: if len > 16 -> bb_call else bb_le16
        let c16 = ctx.emit_scalar_const(cur, 16, u64_ty);
        let gt16 = ctx.output.emit_binop(cur, BinaryOp::Gt, len64, c16, bool_ty);
        ctx.output.blocks[cur.index()].term = Terminator::branch(gt16, plain_target(bb_call), plain_target(bb_le16));

        // `bb_call`: original CopyBytes -> bb_cont
        let mapped_copy = ctx.remap_inst(rec);
        let copy_out = ctx.output.append_inst(bb_call, mapped_copy, ctx.input.ty(in_v), ctx.input.fact(in_v));
        ctx.set_val(in_v, copy_out);
        ctx.output.blocks[bb_call.index()].term = Terminator::Goto(plain_target(bb_cont));

        // A short copy reads the first and last word (or byte). For three
        // bytes also sample the middle. Fetch *everything* before the first
        // store: source and destination may overlap in either direction.
        let alias = AliasDomain::SHARED_UNKNOWN;
        for (test, body, next, width, ty) in [
            (bb_le16, bb_8_16, bb_lt8, 8, u64_ty),
            (bb_lt8, bb_4_7, bb_lt4, 4, u32_ty),
            (bb_lt4, bb_1_3, bb_cont, 1, u8_ty),
        ] {
            let bytes = width == 1;
            let (op, limit) = if bytes { (BinaryOp::Ne, 0) } else { (BinaryOp::Ge, width) };
            let bound = ctx.emit_scalar_const(test, limit, u64_ty);
            let cond = ctx.output.emit_binop(test, op, len64, bound, bool_ty);
            ctx.output.blocks[test.index()].term = Terminator::branch(cond, plain_target(body), plain_target(next));

            let size = ctx.emit_scalar_const(body, width, u64_ty);
            let f = &mut ctx.output;
            let middle = bytes.then(|| f.emit_binop(body, BinaryOp::Shr, len64, size, u64_ty));
            let last = f.emit_binop(body, BinaryOp::Sub, len64, size, u64_ty);
            let mut addresses = |base: ValueId| {
                let mut at = |i: ValueId| f.emit(body, InstRec::index_addr(alias, base, i, 1), ptr_ty);
                (middle.map(&mut at), at(last))
            };
            let (src_mid, src_end) = addresses(src);
            let (dst_mid, dst_end) = addresses(dst);
            let lo = f.emit_load(body, alias, src, 0, ty);
            let mid = src_mid.map(|addr| f.emit_load(body, alias, addr, 0, ty));
            let hi = f.emit_load(body, alias, src_end, 0, ty);
            f.emit_store(body, alias, dst, 0, lo, ty);
            if let Some((addr, value)) = dst_mid.zip(mid) {
                f.emit_store(body, alias, addr, 0, value, ty);
            }
            f.emit_store(body, alias, dst_end, 0, hi, ty);
            f.blocks[body.index()].term = Terminator::Goto(plain_target(bb_cont));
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
        Self { enabled, saw_switch: false, switches_lut_lowered: 0 }
    }
}

impl Reducer for SwitchLutReducer {
    #[inline]
    fn reduce_inst(&mut self, _ctx: &mut CopyCtx<'_>, _rec: InstRec, _in_v: ValueId) -> ReduceAction {
        ReduceAction::Keep
    }

    #[inline]
    fn reduce_term(&mut self, _ctx: &mut CopyCtx<'_>, term: &Terminator, _in_blk: BlockId) -> TermAction {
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
    func: Function,
    flags: FuncFlags,
    enable_switch_lut: bool,
    enable_slice_cmp: bool,
    enable_smallcopy: bool,
) -> (Function, LateLowerStats) {
    run_phase3_late_lower_with_semantic(func, flags, None, enable_switch_lut, enable_slice_cmp, enable_smallcopy)
}

/// Semantic-aware variant of [`run_phase3_late_lower`], letting [`SliceCmpReducer`] consume
/// [`crate::semantic::SemanticAnalysis`] to elide provably-impossible `len == 0` / `len == 1` checks.
pub fn run_phase3_late_lower_with_semantic(
    mut func: Function,
    flags: FuncFlags,
    semantic: Option<&crate::semantic::SemanticAnalysis>,
    enable_switch_lut: bool,
    enable_slice_cmp: bool,
    enable_smallcopy: bool,
) -> (Function, LateLowerStats) {
    let want_lut = enable_switch_lut && flags.has(FuncFlags::HAS_SWITCH);
    let want_scmp = enable_slice_cmp
        && flags.has(FuncFlags::HAS_CALLS)
        && func.callees.iter().any(|c| c.symbol == "memcmp" || c.symbol == "bcmp");
    let smallcopy = SmallCopyReducer::from_input(&func, enable_smallcopy && flags.has(FuncFlags::HAS_COPY_BYTES));
    let want_sc = smallcopy.enabled;

    if !want_lut && !want_scmp && !want_sc {
        return (func, LateLowerStats::default());
    }

    let mut slice_cmp = SliceCmpReducer::from_input_with_semantic(&func, semantic, want_scmp);
    if slice_cmp.short_sites.len() >= 6
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("length_dispatch")
        && length_dispatch::group(&mut func)
    {
        // Grouped comparisons are bounded straight-line loads, not the
        // multi-block fallback used for dynamic lengths.
        slice_cmp.max_short_sites = 64;
        // CFG was reshaped by `length_dispatch::group`; drop pre-group block-indexed facts.
        slice_cmp.len_facts.clear();
    }
    let mut stack = Stack::new(
        CopyChainReducer::new(),
        Stack::new(smallcopy, Stack::new(slice_cmp, Stack::new(SwitchLutReducer::new(want_lut), IdentityReducer))),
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

#[cfg(test)]
mod tests {
    use super::*;
    use kfrc_body::{FunctionAbi, Mutability, RecordedTypes};
    use kfrc_cfg_ir::ir::{CalleeDecl, DomTree};
    use kfrc_cfg_ir::verify::verify_function;

    #[test]
    fn slice_cmp_semantic_elides_proven_zero_and_one_checks() {
        let mut tys = RecordedTypes::new();
        let u8_ty = tys.intern_int(IntegerWidth::W8, false);
        let u64_ty = tys.intern_int(IntegerWidth::W64, false);
        let i32_ty = tys.intern_int(IntegerWidth::W32, true);
        let bool_ty = tys.intern_bool();
        let ptr_u8 = tys.intern_thin_ptr(u8_ty, Mutability::Not);

        let mut f = Function::new("slice_cmp_ge2", FunctionAbi::direct(3), i32_ty, tys);
        let a = f.add_param(ptr_u8, ValueFact::NonNull, 0);
        let b = f.add_param(ptr_u8, ValueFact::NonNull, 0);
        let len = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let [entry, cmp_bb, short_bb] = std::array::from_fn(|_| f.new_block());
        let c2 = f.emit_scalar(entry, 2, u64_ty);
        let ge2 = f.emit_binop(entry, BinaryOp::Ge, len, c2, bool_ty);
        f.set_term(entry, Terminator::branch(ge2, JumpTarget::empty(cmp_bb), JumpTarget::empty(short_bb)));

        let cid = f.add_callee(CalleeDecl::sysv("memcmp".into(), FunctionAbi::direct(3)));
        let (es, el) = f.push_extra(&[a.0, b.0, len.0]);
        let res = f.emit(cmp_bb, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el), i32_ty);
        f.set_term(cmp_bb, Terminator::Return(Some(res)));

        let z0 = f.emit_scalar(short_bb, 0, i32_ty);
        f.set_term(short_bb, Terminator::Return(Some(z0)));
        f.analyze_cfg_and_escapes();
        f.recompute_uses();
        verify_function(&f).unwrap();

        let dom = DomTree::build(&f);
        let lat = crate::lattice::solve_combined_lattice(&mut f);
        let sem = crate::semantic::SemanticAnalysis::from_lattice(&f, Some(&dom), lat, true);
        let flags = f.compute_flags();
        let (out, stats) = run_phase3_late_lower_with_semantic(f, flags, Some(&sem), false, true, false);
        verify_function(&out).unwrap();
        assert_eq!(stats.slice_cmps_inlined, 1);
        // Without `len != 0` block split: entry + cmp_bb + fallback + cont + short_bb = 5 blocks (not 6).
        assert_eq!(out.blocks.len(), 5, "expected len != 0 check to be elided");
        // No `BitOr` (from `diff != 0 || len == 1`) should exist anywhere!
        let has_bitor = out.blocks.iter().any(|blk| {
            out.live_insts(&blk.insts).any(|(_, r)| r.binary_op() == Some(BinaryOp::BitOr))
        });
        assert!(!has_bitor, "expected len == 1 check and BitOr to be elided when len >= 2");
    }
}
