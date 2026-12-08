//! 3-step L2 `post_lir` cleanup and scheduling pipeline (ir-and-simd.md §2.4):
//!
//! 1. `lir_cleanup`: 1-pass RPO `Copy` / `ExtractWord(PackWords)` chain folding,
//!    2-way `Switch -> Branch`, `legalize_i128` dead half-word & algebraic identity folding
//!    (`Cast(IntToInt, u64->u64) -> Copy`, `x ^ 0 -> x`, `x | 0 -> x`, `x & 0 -> 0`,
//!    `x + 0 -> x`, `Select(c, k, k) -> k`), shared `dead_slot_dse`, and reverse-RPO linear DCE.
//! 2. `cleanup_layout_cfg`: empty-block threading & linear block merging (refreshing `loop_depth`).
//! 3. `fsched`: unconditional `sink_constants` (absorbing `abi::sink_single_use_constants`,
//!    including hot→cold cross-loop-depth sinking) + `optimize`-gated `sink_increments` &
//!    list scheduling.

use kfrc_body::{BinaryOp, CastKind, TypeShape};
use kfrc_cfg_ir::PassEnv;
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    ConstData, Function, InstRec, Opcode, Terminator, ValueFact, ValueId, decode_binop, decode_cast,
};

fn same_bank_and_scalar_width(func: &Function, dst_ty: kfrc_body::TyId, src_ty: kfrc_body::TyId) -> bool {
    if dst_ty == src_ty {
        return true;
    }
    let dv = func.vec_width_bits(dst_ty);
    let sv = func.vec_width_bits(src_ty);
    if dv.is_some() || sv.is_some() {
        return dv == sv;
    }
    match (func.types.shape(dst_ty), func.types.shape(src_ty)) {
        (TypeShape::Float { bits: a }, TypeShape::Float { bits: b }) => a == b,
        (TypeShape::Float { .. }, _) | (_, TypeShape::Float { .. }) => false,
        (TypeShape::Int { width: a, .. }, TypeShape::Int { width: b, .. }) => {
            a.bits(64) == b.bits(64)
        }
        (TypeShape::Bool, TypeShape::Int { width, .. })
        | (TypeShape::Int { width, .. }, TypeShape::Bool) => width.bits(64) == 8,
        (TypeShape::Char, TypeShape::Int { width, .. })
        | (TypeShape::Int { width, .. }, TypeShape::Char) => width.bits(64) == 32,
        (TypeShape::Bool, TypeShape::Char) | (TypeShape::Char, TypeShape::Bool) => false,
        _ => true,
    }
}

fn scalar_const_u64(func: &Function, v: ValueId) -> Option<u64> {
    if !v.is_valid() || v.index() >= func.num_insts() {
        return None;
    }
    if matches!(func.types.shape(func.ty(v)), TypeShape::Float { .. })
        || func.vec_width_bits(func.ty(v)).is_some()
    {
        return None;
    }
    if let ValueFact::Const(c) = func.fact(v) {
        return Some(c);
    }
    let rec = func.inst(v);
    if !rec.is_dead()
        && rec.op == Opcode::Const
        && let Some(ConstData::Scalar(c)) = func.consts.get(rec.aux as usize)
    {
        return Some(*c as u64);
    }
    None
}

/// Step 1: Single RPO cleanup sweep + shared dead-slot DSE + linear reverse-RPO DCE.
pub fn lir_cleanup(func: &mut Function) {
    let n = func.num_insts();
    let mut alias_map: Vec<ValueId> = (0..n).map(|i| ValueId(i as u32)).collect();
    let rpo = func.compute_rpo();

    for &bb in &rpo {
        let insts = func.blocks[bb.index()].insts.clone();
        for v in insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Copy => {
                    let src = alias_map[rec.a as usize];
                    if same_bank_and_scalar_width(func, func.ty(v), func.ty(src)) {
                        alias_map[v.index()] = src;
                    }
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::IntToInt => {
                    let src = alias_map[rec.a as usize];
                    // Fold identity `Cast(IntToInt)` (e.g. `u64 -> u64` emitted by `legalize_i128`).
                    if func.ty(v) == func.ty(src) {
                        *func.inst_mut(v) = InstRec::new(
                            Opcode::Copy,
                            func.value_ptr_alias(src),
                            0,
                            src.0,
                            0,
                        );
                        alias_map[v.index()] = src;
                    }
                }
                Opcode::ExtractWord if rec.aux <= 1 => {
                    let src = alias_map[rec.a as usize];
                    let srec = func.inst(src);
                    if !srec.is_dead() && srec.op == Opcode::PackWords {
                        let cand = if rec.aux == 0 {
                            alias_map[srec.a as usize]
                        } else {
                            alias_map[srec.b as usize]
                        };
                        if same_bank_and_scalar_width(func, func.ty(v), func.ty(cand)) {
                            alias_map[v.index()] = cand;
                        }
                    }
                }
                Opcode::Select => {
                    let t = alias_map[rec.a as usize];
                    let e = alias_map[rec.b as usize];
                    if t == e && same_bank_and_scalar_width(func, func.ty(v), func.ty(t)) {
                        alias_map[v.index()] = t;
                    } else if let (Some(ct), Some(ce)) =
                        (scalar_const_u64(func, t), scalar_const_u64(func, e))
                        && ct == ce
                        && !matches!(func.types.shape(func.ty(v)), TypeShape::Float { .. })
                        && func.vec_width_bits(func.ty(v)).is_none()
                    {
                        let cid = func.add_const(ConstData::Scalar(u128::from(ct)));
                        *func.inst_mut(v) =
                            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
                        func.set_fact(v, ValueFact::Const(ct));
                    }
                }
                Opcode::BinOp => {
                    // Lightweight algebraic & identity folding for `legalize_i128` half-words.
                    let dst_ty = func.ty(v);
                    if matches!(func.types.shape(dst_ty), TypeShape::Float { .. })
                        || func.vec_width_bits(dst_ty).is_some()
                    {
                        continue;
                    }
                    let a = alias_map[rec.a as usize];
                    let b = alias_map[rec.b as usize];
                    let ca = scalar_const_u64(func, a);
                    let cb = scalar_const_u64(func, b);
                    let bop = decode_binop(rec.aux);
                    match bop {
                        BinaryOp::BitXor | BinaryOp::BitOr | BinaryOp::BitOrDisjoint | BinaryOp::Add => {
                            if cb == Some(0) && same_bank_and_scalar_width(func, dst_ty, func.ty(a)) {
                                alias_map[v.index()] = a;
                            } else if ca == Some(0)
                                && same_bank_and_scalar_width(func, dst_ty, func.ty(b))
                            {
                                alias_map[v.index()] = b;
                            }
                        }
                        BinaryOp::Sub => {
                            if cb == Some(0) && same_bank_and_scalar_width(func, dst_ty, func.ty(a)) {
                                alias_map[v.index()] = a;
                            }
                        }
                        BinaryOp::BitAnd => {
                            if ca == Some(0) || cb == Some(0) {
                                let cid = func.add_const(ConstData::Scalar(0));
                                *func.inst_mut(v) =
                                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
                                func.set_fact(v, ValueFact::Const(0));
                            }
                        }
                        BinaryOp::Shl | BinaryOp::Shr | BinaryOp::ShlUnchecked | BinaryOp::ShrUnchecked => {
                            if cb == Some(0) && same_bank_and_scalar_width(func, dst_ty, func.ty(a)) {
                                alias_map[v.index()] = a;
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    let any_remapped = alias_map
        .iter()
        .enumerate()
        .any(|(i, &m)| m.index() != i);
    if any_remapped {
        func.remap_all_operands(|v| {
            if v.is_valid() && v.index() < alias_map.len() {
                alias_map[v.index()]
            } else {
                v
            }
        });
    }

    // Fold constant 2-way Switches (`Switch(c, [0 => a, 1 => b], unreachable)` -> `Branch`).
    for &bb in &rpo {
        let replacement = if let Terminator::Switch {
            discriminant,
            cases,
            otherwise,
        } = &func.blocks[bb.index()].term
        {
            let d = *discriminant;
            let other_blk = &func.blocks[otherwise.block.index()];
            let other_is_unreach = other_blk.insts.iter().all(|&v| func.inst(v).is_dead())
                && matches!(other_blk.term, Terminator::Unreachable);
            if cases.len() == 2 && other_is_unreach {
                let (k0, t0) = cases[0];
                let (k1, t1) = cases[1];
                if (k0 == 0 && k1 == 1) || (k0 == 1 && k1 == 0) {
                    let (else_t, then_t) = if k0 == 0 { (t0, t1) } else { (t1, t0) };
                    Some(Terminator::Branch {
                        cond: d,
                        then_target: then_t,
                        else_target: else_t,
                    })
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        if let Some(new_term) = replacement {
            func.blocks[bb.index()].term = new_term;
        }
    }

    // Shared dead-slot DSE (eliminates unread temporary slots created by lowering or Assume erasure).
    crate::memcpyopt::run_dead_slot_dse(func);

    // Reverse-RPO linear DCE (sweeps dead half-words, dead stores, dead tags/constants).
    func.recompute_uses();
    let mut worklist: Vec<ValueId> = Vec::new();
    for &bb in rpo.iter().rev() {
        for &v in func.blocks[bb.index()].insts.iter().rev() {
            let rec = func.inst(v);
            if !rec.is_dead() && !rec.is_pinned() && rec.uses == 0 {
                worklist.push(v);
            }
        }
    }
    let n_now = func.num_insts();
    while let Some(v) = worklist.pop() {
        let rec = func.inst(v);
        if rec.is_dead() || rec.is_pinned() || rec.uses != 0 {
            continue;
        }
        func.inst_mut(v).mark_dead();
        let mut ops = [ValueId::NONE; 4];
        let mut n = 0usize;
        let mut extra_ops: Vec<ValueId> = Vec::new();
        func.for_each_operand(v, |op| {
            if n < ops.len() {
                ops[n] = op;
                n += 1;
            } else {
                extra_ops.push(op);
            }
        });
        for &op in ops[..n].iter().chain(extra_ops.iter()) {
            if op.is_valid() && op.index() < n_now {
                let r = func.inst_mut(op);
                if !r.is_dead() && r.uses < u8::MAX {
                    r.uses = r.uses.saturating_sub(1);
                    if r.uses == 0 && !r.is_pinned() {
                        worklist.push(op);
                    }
                }
            }
        }
    }
}

/// Run the full 3-step L2 `post_lir` sequence on unsealed L-IR `func`.
pub fn run_post_lir(func: &mut Function, optimize: bool) {
    // Step 1: RPO copy/pack/i128-identity cleanup + shared dead-slot DSE + linear DCE.
    lir_cleanup(func);

    // Step 2: Empty-block threading & linear block merging (refreshes `loop_depth` if CFG changed).
    let before_blocks = func.blocks.len();
    crate::forward::cleanup_layout_cfg(func);
    if func.blocks.len() != before_blocks || func.has_loops {
        func.analyze_cfg_and_escapes();
    }

    // Step 3: `fsched` — unconditional `sink_constants` (even at `-O0`, including hot→cold sinking),
    // plus `optimize`-gated `sink_increments` + critical-path list scheduling.
    let env = PassEnv::get();
    crate::fsched::run_sink_constants(func);
    if optimize && !env.is_disabled("fsched") {
        crate::fsched::run_fsched_post_sink(func);
    }
}
