//! Pre-ISel intra-block scheduling and live-range shrinking (`fsched`).
//!
//! Adapted for `kfrc-cfg-ir` from `0xtlt/forge` (`forge-opt/src/fsched.rs`, MIT OR Apache-2.0):
//!
//! 1. `sink_constants`: Moves pure `Const` / `SymbolAddr` / `SlotAddr` definitions to the
//!    nearest common dominator of their uses (never into a deeper loop) and down to their
//!    first in-block use, shrinking live ranges across calls and reducing register pressure.
//! 2. `sink_increments`: Moves pointer/IV increments `q = p + k` right after the last
//!    in-block use of `p` when every use of `p` is in the same block (and not its terminator),
//!    so `p` dies where `q` is born (enabling in-place 2-address updates and eliminating copies).
//! 3. `schedule_expensive_blocks`: Greedy list scheduling for blocks containing `>= 2`
//!    expensive chains (`div`/`rem` or `fdiv`/`fsqrt`), prioritizing critical-path `head`
//!    instructions while capping in-block live pressure (`CAP = 6`) and preserving all
//!    memory/effect ordering.

use std::cmp::Reverse;
use kfrc_body::fx_hash::HashMap;

use kfrc_body::{BinaryOp, FloatIntrinsic};
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, DomTree, Function, Opcode, Terminator, ValueFact, ValueId, decode_binop,
    decode_float_intrinsic,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FschedStats {
    pub constants_sunk: u32,
    pub increments_sunk: u32,
    pub blocks_scheduled: u32,
}

const CAP: usize = 6;
const MAX_INSTS: usize = 2000;

fn for_each_inst_operand(func: &Function, v: ValueId, f: impl FnMut(ValueId)) {
    if func.inst(v).is_dead() {
        return;
    }
    func.for_each_operand(v, f);
}

fn for_each_term_operand(func: &Function, term: &Terminator, mut f: impl FnMut(ValueId)) {
    match term {
        Terminator::Goto(t) => {
            for &a in func.edge_arg_slice(t.args) {
                f(a);
            }
        }
        Terminator::Branch {
            cond,
            then_target,
            else_target,
        } => {
            f(*cond);
            for &a in func.edge_arg_slice(then_target.args) {
                f(a);
            }
            for &a in func.edge_arg_slice(else_target.args) {
                f(a);
            }
        }
        Terminator::Switch {
            discriminant,
            cases,
            otherwise,
        } => {
            f(*discriminant);
            for &(_, t) in cases {
                for &a in func.edge_arg_slice(t.args) {
                    f(a);
                }
            }
            for &a in func.edge_arg_slice(otherwise.args) {
                f(a);
            }
        }
        Terminator::Return(Some(v)) => f(*v),
        Terminator::Return(None) | Terminator::Trap { .. } | Terminator::Unreachable => {}
    }
}

fn is_pure_for_sched(func: &Function, v: ValueId) -> bool {
    let rec = func.inst(v);
    match rec.op {
        Opcode::Const
        | Opcode::Copy
        | Opcode::UnaryOp
        | Opcode::CheckedBinOp
        | Opcode::Cast
        | Opcode::Select
        | Opcode::MakeAggregate
        | Opcode::Field
        | Opcode::UpdateField
        | Opcode::MakeVariant
        | Opcode::Discriminant
        | Opcode::VariantPayload
        | Opcode::MakeSlice
        | Opcode::SlicePtr
        | Opcode::SliceLen
        | Opcode::SlotAddr
        | Opcode::FieldAddr
        | Opcode::IndexAddr
        | Opcode::SymbolAddr
        | Opcode::IntIntrinsic
        | Opcode::FloatIntrinsic
        | Opcode::VecUnary
        | Opcode::VecBinOp
        | Opcode::VecOp3
        | Opcode::ExtractWord
        | Opcode::PackWords => true,
        Opcode::BinOp => {
            let bop = decode_binop(rec.aux);
            // Integer Div/Rem can trap on zero; FP Div never traps.
            if matches!(bop, BinaryOp::Div | BinaryOp::DivExact | BinaryOp::Rem) {
                matches!(
                    func.types.shape(func.ty(ValueId(rec.a))),
                    kfrc_body::TypeShape::Float { .. }
                )
            } else {
                true
            }
        }
        Opcode::Param
        | Opcode::BlockParam
        | Opcode::Opaque
        | Opcode::TlsAddr
        | Opcode::Load
        | Opcode::Store
        | Opcode::CopyBytes
        | Opcode::Escape
        | Opcode::BoundsCheck
        | Opcode::Assume
        | Opcode::Call
        | Opcode::CallIndirect
        | Opcode::InlineAsm
        | Opcode::HeapAlloc
        | Opcode::HeapFree
        | Opcode::StorageLive
        | Opcode::StorageDead => false,
    }
}

fn is_expensive_op(func: &Function, v: ValueId) -> bool {
    let rec = func.inst(v);
    match rec.op {
        Opcode::BinOp => matches!(
            decode_binop(rec.aux),
            BinaryOp::Div | BinaryOp::DivExact | BinaryOp::Rem
        ),
        Opcode::FloatIntrinsic => matches!(
            decode_float_intrinsic(rec.aux),
            FloatIntrinsic::Sqrt
        ),
        _ => false,
    }
}

fn has_const_rhs(func: &Function, v: ValueId) -> bool {
    if matches!(func.fact(v), ValueFact::Const(_)) {
        return true;
    }
    let rec = func.inst(v);
    rec.op == Opcode::Const && matches!(func.consts.get(rec.aux as usize), Some(ConstData::Scalar(_)))
}

pub(crate) fn dom_lca(dom: &DomTree, mut a: BlockId, mut b: BlockId) -> BlockId {
    if a == BlockId::NONE {
        return b;
    }
    if b == BlockId::NONE {
        return a;
    }
    while a != b {
        while dom.rpo_pos[a.index()] > dom.rpo_pos[b.index()] {
            a = dom.idom[a.index()];
            if !a.is_valid() {
                return BlockId(0);
            }
        }
        while dom.rpo_pos[b.index()] > dom.rpo_pos[a.index()] {
            b = dom.idom[b.index()];
            if !b.is_valid() {
                return BlockId(0);
            }
        }
    }
    a
}

fn sink_constants(func: &mut Function) -> u32 {
    let nv = func.num_insts();
    if nv == 0 {
        return 0;
    }
    let dom = DomTree::build(func);
    let mut def_bb = vec![BlockId::NONE; nv];
    let mut ncd = vec![BlockId::NONE; nv];
    let mut sinkable_vals: Vec<(ValueId, BlockId)> = Vec::new();

    for &bb in &dom.rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            if matches!(rec.op, Opcode::Const | Opcode::SymbolAddr | Opcode::SlotAddr) {
                def_bb[v.index()] = bb;
                sinkable_vals.push((v, bb));
            }
            for_each_inst_operand(func, v, |op| {
                if def_bb[op.index()].is_valid() {
                    ncd[op.index()] = dom_lca(&dom, ncd[op.index()], bb);
                }
            });
        }
        for_each_term_operand(func, &func.blocks[bb.index()].term, |op| {
            if def_bb[op.index()].is_valid() {
                ncd[op.index()] = dom_lca(&dom, ncd[op.index()], bb);
            }
        });
    }

    let mut moved = 0u32;
    let sink_to_preheader = !kfrc_cfg_ir::PassEnv::get().is_disabled("fsched_sink_to_preheader");
    // 1. Cross-block sink to NCD (never into a deeper hot loop; when NCD lies inside a deeper
    //    loop, walk up `dom.idom` to the nearest dominating preheader/guard at `<= orig_depth`
    //    so loop-only constants such as 64-bit SWAR masks are materialized AFTER early exits
    //    rather than occupying callee-saved registers from function entry).
    for (v, orig_bb) in sinkable_vals {
        let mut target = ncd[v.index()];
        if !target.is_valid() || target == orig_bb {
            continue;
        }
        if !dom.dominates(orig_bb, target) {
            continue;
        }
        let def_cold = func.blocks[orig_bb.index()].is_cold;
        let orig_depth = func.blocks[orig_bb.index()].loop_depth;
        if func.blocks[target.index()].loop_depth > orig_depth
            && (def_cold || !func.blocks[target.index()].is_cold)
        {
            if !sink_to_preheader {
                continue;
            }
            while target != orig_bb
                && target.is_valid()
                && func.blocks[target.index()].loop_depth > orig_depth
            {
                target = dom.idom[target.index()];
            }
            if !target.is_valid()
                || target == orig_bb
                || !dom.dominates(orig_bb, target)
                || (func.blocks[target.index()].loop_depth > orig_depth
                    && (def_cold || !func.blocks[target.index()].is_cold))
            {
                continue;
            }
        }
        // Remove from `orig_bb` and insert before first use in `target` (or at end of `target`).
        if let Some(pos) = func.blocks[orig_bb.index()].insts.iter().position(|&x| x == v) {
            func.blocks[orig_bb.index()].insts.remove(pos);
            let insert_at = func.blocks[target.index()]
                .insts
                .iter()
                .position(|&u| {
                    let mut hit = false;
                    for_each_inst_operand(func, u, |op| {
                        if op == v {
                            hit = true;
                        }
                    });
                    hit
                })
                .unwrap_or(func.blocks[target.index()].insts.len());
            func.blocks[target.index()].insts.insert(insert_at, v);
            moved += 1;
        }
    }

    // 2. Intra-block sink: push single-block constants down right before their first use.
    let mut used_outside = vec![false; nv];
    let mut single_use_bb = vec![BlockId::NONE; nv];
    for &bb in &dom.rpo {
        for &v in &func.blocks[bb.index()].insts {
            for_each_inst_operand(func, v, |op| {
                let cur = single_use_bb[op.index()];
                if !cur.is_valid() {
                    single_use_bb[op.index()] = bb;
                } else if cur != bb {
                    used_outside[op.index()] = true;
                }
            });
        }
        for_each_term_operand(func, &func.blocks[bb.index()].term, |op| {
            let cur = single_use_bb[op.index()];
            if !cur.is_valid() {
                single_use_bb[op.index()] = bb;
            } else if cur != bb {
                used_outside[op.index()] = true;
            }
        });
    }

    for &bb in &dom.rpo {
        let len = func.blocks[bb.index()].insts.len();
        if len < 3 || len > MAX_INSTS {
            continue;
        }
        // Snapshot pure constant candidates in reverse so earlier moves don't disturb later indices.
        let snapshot = func.blocks[bb.index()].insts.clone();
        for &v in snapshot.iter().rev() {
            let rec = func.inst(v);
            if rec.is_dead() || !matches!(rec.op, Opcode::Const | Opcode::SymbolAddr | Opcode::SlotAddr) {
                continue;
            }
            if used_outside[v.index()] || single_use_bb[v.index()] != bb {
                continue;
            }
            let Some(cur_pos) = func.blocks[bb.index()].insts.iter().position(|&x| x == v) else {
                continue;
            };
            let first_use = func.blocks[bb.index()]
                .insts
                .iter()
                .enumerate()
                .skip(cur_pos + 1)
                .find_map(|(idx, &u)| {
                    let mut hit = false;
                    for_each_inst_operand(func, u, |op| {
                        if op == v {
                            hit = true;
                        }
                    });
                    hit.then_some(idx)
                })
                .unwrap_or(func.blocks[bb.index()].insts.len());
            // Only move if it skips at least 2 instructions (shrinking real live range).
            if first_use > cur_pos + 2 {
                func.blocks[bb.index()].insts.remove(cur_pos);
                func.blocks[bb.index()].insts.insert(first_use - 1, v);
                moved += 1;
            }
        }
    }

    moved
}

// In a multi-block loop the next cursor can be live alongside the current
// one through a long chain of early exits. If its sole use is the backedge,
// compute it at the latch. The original definition dominates that use.
fn sink_cursor_updates(f: &mut Function) -> u32 {
    if !f.has_loops {
        return 0;
    }
    let mut moves = Vec::new();
    for (i, latch) in f.blocks.iter().enumerate() {
        if latch.loop_depth == 0 || latch.is_feature_guard {
            continue;
        }
        latch.term.for_each_target(|edge| {
            let header = &f.blocks[edge.block.index()];
            if i == edge.block.index() || header.loop_depth != latch.loop_depth
                || header.required_features != latch.required_features || header.is_feature_guard
            {
                return;
            }
            for &v in f.edge_arg_slice(edge.args) {
                let r = f.inst(v);
                if r.op == Opcode::FieldAddr && !r.is_pinned() && !r.is_dead()
                    && r.aux != 0 && header.insts.contains(&v)
                {
                    moves.push((edge.block, BlockId(i as u32), v));
                }
            }
        });
    }
    if moves.is_empty() {
        return 0;
    }
    f.recompute_uses();
    let dom = DomTree::build(f);
    let mut n = 0;
    for (head, latch, v) in moves {
        if f.inst(v).uses != 1 || !dom.dominates(head, latch) {
            continue;
        }
        f.blocks[head.index()].insts.retain(|&u| u != v);
        f.blocks[latch.index()].insts.push(v);
        n += 1;
    }
    if n > 0 {
        f.bump_def_epoch();
    }
    n
}

fn sink_increments(func: &mut Function) -> u32 {
    let nv = func.num_insts();
    if nv == 0 {
        return 0;
    }
    let mut moved = sink_cursor_updates(func);
    // Count uses per block and check whether any value is used in a terminator or across multiple blocks.
    let mut home_bb = vec![BlockId::NONE; nv];
    let mut multi_or_term = vec![false; nv];

    for (bi, blk) in func.blocks.iter().enumerate() {
        let bb = BlockId(bi as u32);
        for &v in &blk.insts {
            for_each_inst_operand(func, v, |op| {
                let h = home_bb[op.index()];
                if !h.is_valid() {
                    home_bb[op.index()] = bb;
                } else if h != bb {
                    multi_or_term[op.index()] = true;
                }
            });
        }
        for_each_term_operand(func, &blk.term, |op| {
            multi_or_term[op.index()] = true;
        });
    }

    for bi in 0..func.blocks.len() {
        let bb = BlockId(bi as u32);
        let len = func.blocks[bi].insts.len();
        if len < 3 || len > MAX_INSTS {
            continue;
        }
        let snapshot = func.blocks[bi].insts.clone();
        for &q in &snapshot {
            let rec = func.inst(q);
            if rec.is_dead() {
                continue;
            }
            let base = match rec.op {
                Opcode::FieldAddr => ValueId(rec.a),
                Opcode::BinOp
                    if matches!(
                        decode_binop(rec.aux),
                        BinaryOp::Add
                            | BinaryOp::AddUnchecked
                            | BinaryOp::Sub
                            | BinaryOp::SubUnchecked
                            | BinaryOp::Offset
                    ) && has_const_rhs(func, ValueId(rec.b)) =>
                {
                    ValueId(rec.a)
                }
                _ => continue,
            };
            if multi_or_term[base.index()] || home_bb[base.index()] != bb {
                continue;
            }
            let Some(q_pos) = func.blocks[bi].insts.iter().position(|&x| x == q) else {
                continue;
            };
            // Find last in-block use of `base` and first in-block use of `q` after `q_pos`.
            let mut last_base_use = q_pos;
            let mut first_q_use = func.blocks[bi].insts.len();
            for (idx, &u) in func.blocks[bi].insts.iter().enumerate().skip(q_pos + 1) {
                let mut uses_base = false;
                let mut uses_q = false;
                for_each_inst_operand(func, u, |op| {
                    if op == base {
                        uses_base = true;
                    }
                    if op == q {
                        uses_q = true;
                    }
                });
                if uses_q && first_q_use == func.blocks[bi].insts.len() {
                    first_q_use = idx;
                }
                if uses_base {
                    last_base_use = idx;
                }
            }
            // Move `q` immediately after `last_base_use` if `q` is not used before then!
            if last_base_use > q_pos && first_q_use > last_base_use {
                func.blocks[bi].insts.remove(q_pos);
                // After removing `q_pos < last_base_use`, `last_base_use` shifted left by 1,
                // so inserting at `last_base_use` places `q` right after it!
                func.blocks[bi].insts.insert(last_base_use, q);
                moved += 1;
            }
        }
    }

    moved
}

fn schedule_block(func: &mut Function, bb: BlockId) -> bool {
    let insts = func.blocks[bb.index()].insts.clone();
    let n = insts.len();
    if n < 8 || n > MAX_INSTS {
        return false;
    }
    let exp_count = insts.iter().filter(|&&v| is_expensive_op(func, v)).count();
    if exp_count < 2 {
        return false;
    }

    let mut pos: HashMap<ValueId, usize> = HashMap::default();
    pos.reserve(n);
    for (k, &v) in insts.iter().enumerate() {
        pos.insert(v, k);
    }

    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut users: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut used_in_block = vec![0u32; n];
    let mut last_effect: Option<usize> = None;

    for k in 0..n {
        let v = insts[k];
        for_each_inst_operand(func, v, |op| {
            if let Some(&p) = pos.get(&op)
                && p < k
                && !preds[k].contains(&p)
            {
                preds[k].push(p);
                users[p].push(k);
                used_in_block[p] += 1;
            }
        });
        if !is_pure_for_sched(func, v) {
            if let Some(e) = last_effect
                && !preds[k].contains(&e)
            {
                preds[k].push(e);
            }
            last_effect = Some(k);
        }
    }

    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (k, ps) in preds.iter().enumerate() {
        for &p in ps {
            succs[p].push(k);
        }
    }

    let mut head = vec![false; n];
    for k in (0..n).rev() {
        head[k] = is_expensive_op(func, insts[k]) || users[k].iter().any(|&u| head[u]);
    }

    let mut npred: Vec<usize> = preds.iter().map(|p| p.len()).collect();
    let mut rem_users = used_in_block.clone();
    let mut ready: Vec<usize> = (0..n).filter(|&k| npred[k] == 0).collect();
    let mut live: usize = 0;
    let mut order: Vec<usize> = Vec::with_capacity(n);

    while !ready.is_empty() {
        let consumes = |k: usize| {
            preds[k]
                .iter()
                .any(|&p| users[p].contains(&k) && rem_users[p] > 0)
        };
        let restrict = live >= CAP && ready.iter().any(|&k| consumes(k));
        let mut best: Option<usize> = None;
        for (ri, &k) in ready.iter().enumerate() {
            if restrict && !consumes(k) {
                continue;
            }
            let better = match best {
                None => true,
                Some(bi) => {
                    let j = ready[bi];
                    (head[k], Reverse(k)) > (head[j], Reverse(j))
                }
            };
            if better {
                best = Some(ri);
            }
        }
        let k = ready.swap_remove(best.unwrap());
        order.push(k);

        for &p in &preds[k] {
            if users[p].contains(&k) && rem_users[p] > 0 {
                rem_users[p] -= 1;
                if rem_users[p] == 0 {
                    live = live.saturating_sub(1);
                }
            }
        }
        if used_in_block[k] > 0 {
            live += 1;
        }
        for &s in &succs[k] {
            npred[s] -= 1;
            if npred[s] == 0 {
                ready.push(s);
            }
        }
    }

    if order.len() != n || order.iter().enumerate().all(|(a, &k)| a == k) {
        return false;
    }
    func.blocks[bb.index()].insts = order.into_iter().map(|k| insts[k]).collect();
    true
}

/// Unconditional constant/address sinking (runs in `post_lir` even at `-O0`).
pub fn run_sink_constants(func: &mut Function) -> u32 {
    sink_constants(func)
}

/// Optional `fsched` passes after `sink_constants`: increment sinking + list scheduling.
pub fn run_fsched_post_sink(func: &mut Function) -> FschedStats {
    let mut stats = FschedStats::default();
    stats.increments_sunk = sink_increments(func);
    for bi in 0..func.blocks.len() {
        if schedule_block(func, BlockId(bi as u32)) {
            stats.blocks_scheduled += 1;
        }
    }
    stats
}

/// Run the full `fsched` pass (constant sinking + increment sinking + critical-path scheduling).
pub fn run_fsched(func: &mut Function) -> FschedStats {
    let mut stats = FschedStats::default();
    stats.constants_sunk = sink_constants(func);
    stats.increments_sunk = sink_increments(func);
    for bi in 0..func.blocks.len() {
        if schedule_block(func, BlockId(bi as u32)) {
            stats.blocks_scheduled += 1;
        }
    }
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign, TypeShape};
    use kfrc_cfg_ir::eval::{EvalValue, eval_function};
    use kfrc_cfg_ir::alias::AliasDomain;
    use kfrc_cfg_ir::ir::{InstRec, JumpTarget, RangeU32, encode_binop};
    use kfrc_cfg_ir::verify::verify_function;

    fn test_abi(n_args: usize, has_ret: bool) -> FunctionAbi {
        FunctionAbi {
            args: vec![PassMode::Direct; n_args],
            ret: if has_ret { PassMode::Direct } else { PassMode::Ignore },
            c_variadic: false,
        }
    }

    fn emit_const(f: &mut Function, bb: BlockId, val: u64, ty: kfrc_body::TyId) -> ValueId {
        let cid = f.add_const(ConstData::Scalar(u128::from(val)));
        f.append_inst(
            bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            ty,
            ValueFact::Const(val),
        )
    }

    fn add_param(f: &mut Function, ty: kfrc_body::TyId) -> ValueId {
        let idx = f.param_values.len() as u32;
        let v = f.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0),
            ty,
            ValueFact::Unknown,
        );
        f.param_values.push(v);
        f.param_tys.push(ty);
        v
    }

    #[test]
    fn fsched_sinks_constants_and_increments_and_schedules_divs() {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let mut f = Function::new("fsched_t", test_abi(3, true), u64_ty, types);
        let p0 = add_param(&mut f, u64_ty);
        let p1 = add_param(&mut f, u64_ty);
        let cond = add_param(&mut f, bool_ty);
        let bb0 = f.new_block();
        let bb1 = f.new_block();
        let bb2 = f.new_block();

        // Constant in entry used ONLY in `bb1`: should sink to `bb1`.
        let c_only_bb1 = emit_const(&mut f, bb0, 77, u64_ty);
        f.blocks[bb0.index()].term = Terminator::Branch {
            cond,
            then_target: JumpTarget { block: bb1, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb2, args: RangeU32::EMPTY },
        };

        // `bb1`: two independent div chains interleaved with unrelated adds -> scheduler should hoist div chains.
        let c1 = emit_const(&mut f, bb1, 1, u64_ty);
        let c3 = emit_const(&mut f, bb1, 3, u64_ty);
        let c5 = emit_const(&mut f, bb1, 5, u64_ty);
        let d1_num = f.append_inst(bb1, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), p0.0, c_only_bb1.0), u64_ty, ValueFact::Unknown);
        let mut d1_rec = InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Div), d1_num.0, c3.0);
        d1_rec.flags |= kfrc_cfg_ir::ir::inst_flags::PINNED;
        let d1 = f.append_inst(bb1, d1_rec, u64_ty, ValueFact::Unknown);
        // Unrelated non-head work between the two divs:
        let u1 = f.append_inst(bb1, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), d1.0, c1.0), u64_ty, ValueFact::Unknown);
        let u2 = f.append_inst(bb1, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Mul), u1.0, c3.0), u64_ty, ValueFact::Unknown);
        let d2_num = f.append_inst(bb1, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), p1.0, c5.0), u64_ty, ValueFact::Unknown);
        let mut d2_rec = InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Div), d2_num.0, c5.0);
        d2_rec.flags |= kfrc_cfg_ir::ir::inst_flags::PINNED;
        let d2 = f.append_inst(bb1, d2_rec, u64_ty, ValueFact::Unknown);
        let sum = f.append_inst(bb1, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), u2.0, d2.0), u64_ty, ValueFact::Unknown);
        f.blocks[bb1.index()].term = Terminator::Return(Some(sum));

        let c0 = emit_const(&mut f, bb2, 0, u64_ty);
        f.blocks[bb2.index()].term = Terminator::Return(Some(c0));

        f.analyze_cfg_and_escapes();
        f.recompute_uses();
        verify_function(&f).unwrap();

        let orig = f.clone();
        let st = run_fsched(&mut f);
        verify_function(&f).unwrap();
        assert!(st.constants_sunk >= 1, "expected c_only_bb1 to sink to bb1");
        assert!(f.blocks[bb1.index()].insts.contains(&c_only_bb1));

        let empty = HashMap::default();
        for (a, b, c) in [(10u64, 25u64, 1u64), (100, 50, 1), (10, 25, 0)] {
            let r1 = eval_function(&orig, &[EvalValue::Scalar(a), EvalValue::Scalar(b), EvalValue::Scalar(c)], &empty).unwrap();
            let r2 = eval_function(&f, &[EvalValue::Scalar(a), EvalValue::Scalar(b), EvalValue::Scalar(c)], &empty).unwrap();
            assert_eq!(r1.value, r2.value);
        }
    }
}
