use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{BinaryOp, CastKind};
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, DomTree, Function, InstRec, JumpTarget, Opcode, RangeU32, Terminator,
    ValueId, decode_binop, decode_cast,
};

use crate::forward::{NoCallees, fused_forward_reduce};
use super::bump::*;

// ============================================================================

fn is_rodata_ptr(func: &Function, mut v: ValueId) -> bool {
    if func.data_objects.is_empty() {
        return false;
    }
    for _ in 0..8 {
        let rec = func.inst(v);
        match rec.op {
            Opcode::Copy => v = ValueId(rec.a),
            Opcode::Cast
                if matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ) =>
            {
                v = ValueId(rec.a);
            }
            Opcode::FieldAddr => v = ValueId(rec.a),
            Opcode::IndexAddr => {
                if scalar_const_i64(func, ValueId(rec.b)).is_none() {
                    return false;
                }
                v = ValueId(rec.a);
            }
            Opcode::BinOp => {
                let bop = decode_binop(rec.aux);
                match bop {
                    BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset => {
                        if scalar_const_i64(func, ValueId(rec.b)).is_some() {
                            v = ValueId(rec.a);
                        } else if matches!(bop, BinaryOp::Add | BinaryOp::AddUnchecked)
                            && scalar_const_i64(func, ValueId(rec.a)).is_some()
                        {
                            v = ValueId(rec.b);
                        } else {
                            return false;
                        }
                    }
                    BinaryOp::Sub | BinaryOp::SubUnchecked => {
                        if scalar_const_i64(func, ValueId(rec.b)).is_some() {
                            v = ValueId(rec.a);
                        } else {
                            return false;
                        }
                    }
                    _ => return false,
                }
            }
            Opcode::SymbolAddr => {
                let Some(sym) = func.symbols.get(rec.aux as usize) else {
                    return false;
                };
                return func
                    .data_objects
                    .iter()
                    .any(|o| o.symbol == *sym && !o.writable && !o.thread_local);
            }
            Opcode::Const => {
                if let Some(ConstData::SymbolAddress { symbol, .. }) =
                    func.consts.get(rec.aux as usize)
                {
                    let Some(sym) = func.symbols.get(symbol.index()) else {
                        return false;
                    };
                    return func
                        .data_objects
                        .iter()
                        .any(|o| o.symbol == *sym && !o.writable && !o.thread_local);
                }
                return false;
            }
            _ => return false,
        }
    }
    false
}

fn strip_ptr_const_offset(func: &Function, mut v: ValueId) -> ValueId {
    for _ in 0..8 {
        let rec = func.inst(v);
        match rec.op {
            Opcode::Copy => v = ValueId(rec.a),
            Opcode::Cast
                if matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ) =>
            {
                v = ValueId(rec.a);
            }
            Opcode::FieldAddr => v = ValueId(rec.a),
            Opcode::IndexAddr if scalar_const_i64(func, ValueId(rec.b)).is_some() => {
                v = ValueId(rec.a);
            }
            Opcode::BinOp
                if matches!(
                    decode_binop(rec.aux),
                    BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset | BinaryOp::Sub | BinaryOp::SubUnchecked
                ) && scalar_const_i64(func, ValueId(rec.b)).is_some() =>
            {
                v = ValueId(rec.a);
            }
            _ => break,
        }
    }
    v
}

fn count_loop_headers(func: &Function) -> usize {
    let dom = DomTree::build(func);
    let preds = func.predecessors();
    dom.rpo
        .iter()
        .filter(|&&h| preds[h.index()].iter().any(|&p| dom.dominates(h, p)))
        .count()
}

struct RodataLoopCand {
    header: BlockId,
    blocks: Vec<BlockId>,
    entry_pred: BlockId,
    hoist_consts: Vec<ValueId>,
    /// Loop-defined values used strictly inside a single exit block `exit_bb` whose predecessors
    /// are all inside the loop (converted to LCSSA block params on `exit_bb` before cloning).
    lcssa_fixes: Vec<(BlockId, ValueId)>,
}

fn find_rodata_loop(func: &Function) -> Option<RodataLoopCand> {
    const MAX_LOOP_INSTS: usize = 160;
    if func.data_objects.is_empty() || !func.has_loops {
        return None;
    }
    let dom = DomTree::build(func);
    let preds = func.predecessors();

    // Innermost loops first (reverse RPO).
    for &h in dom.rpo.iter().rev() {
        if !preds[h.index()].iter().any(|&p| dom.dominates(h, p)) {
            continue;
        }
        let in_loop = natural_loop_blocks(func, &dom, &preds, h);
        let size: usize = in_loop
            .iter()
            .map(|&b| func.blocks[b.index()].insts.len())
            .sum();
        if size > MAX_LOOP_INSTS {
            continue;
        }
        // Never clone a loop containing `InlineAsm` (could duplicate non-numeric local asm labels!).
        let has_inline_asm = in_loop.iter().any(|&b| {
            func.blocks[b.index()]
                .insts
                .iter()
                .any(|&v| {
                    let r = func.inst(v);
                    !r.is_dead() && r.op == Opcode::InlineAsm
                })
        });
        if has_inline_asm {
            continue;
        }
        // Require a single outside entry predecessor (with a single edge to `h`).
        let mut entry_pred: Option<BlockId> = None;
        let mut entry_args: Option<Vec<ValueId>> = None;
        let mut multi_entry = false;
        for &p in &preds[h.index()] {
            if in_loop.contains(&p) || dom.rpo_pos[p.index()] == u32::MAX {
                continue;
            }
            for t in term_targets(&func.blocks[p.index()].term) {
                if t.block == h {
                    if entry_pred.is_some() {
                        multi_entry = true;
                        break;
                    }
                    entry_pred = Some(p);
                    entry_args = Some(func.edge_arg_slice(t.args).to_vec());
                }
            }
            if multi_entry {
                break;
            }
        }
        if multi_entry {
            continue;
        }
        let (Some(ep), Some(eargs)) = (entry_pred, entry_args) else {
            continue;
        };
        let params = &func.blocks[h.index()].params;
        if params.len() != eargs.len() || params.is_empty() {
            continue;
        }

        // Check if any header param enters with an immutable `.rodata` pointer AND is loaded through in the loop.
        let mut walking_param: Option<ValueId> = None;
        for (&a, &p) in eargs.iter().zip(params.iter()) {
            if !is_rodata_ptr(func, a) {
                continue;
            }
            // Fixed-point propagate `derived` through internal loop block params.
            let mut derived: HashSet<ValueId> = HashSet::default();
            derived.insert(p);
            loop {
                let prev_len = derived.len();
                for &b in &in_loop {
                    for t in term_targets(&func.blocks[b.index()].term) {
                        if t.block == h || !in_loop.contains(&t.block) {
                            continue;
                        }
                        for (&ea, &q) in func
                            .edge_arg_slice(t.args)
                            .iter()
                            .zip(func.blocks[t.block.index()].params.iter())
                        {
                            if derived.contains(&strip_ptr_const_offset(func, ea)) {
                                derived.insert(q);
                            }
                        }
                    }
                }
                if derived.len() == prev_len {
                    break;
                }
            }
            let has_load = in_loop.iter().any(|&b| {
                func.blocks[b.index()].insts.iter().any(|&v| {
                    let r = func.inst(v);
                    !r.is_dead()
                        && r.op == Opcode::Load
                        && derived.contains(&strip_ptr_const_offset(func, ValueId(r.a)))
                })
            });
            if has_load {
                walking_param = Some(p);
                break;
            }
        }
        if walking_param.is_none() {
            continue;
        }

        // Check values defined inside the loop that are used outside the loop:
        // only allow pure `Const`/`SymbolAddr` (which we hoist to entry before peeling).
        let mut loop_defs: HashSet<ValueId> = HashSet::default();
        for &b in &in_loop {
            for &p in &func.blocks[b.index()].params {
                loop_defs.insert(p);
            }
            for &v in &func.blocks[b.index()].insts {
                loop_defs.insert(v);
            }
        }
        let mut outside_used: Vec<(BlockId, ValueId)> = Vec::new();
        let mut ok = true;
        for &b in &dom.rpo {
            if in_loop.contains(&b) {
                continue;
            }
            for &v in &func.blocks[b.index()].insts {
                for_each_inst_use(func, v, |op| {
                    if loop_defs.contains(&op) && !outside_used.contains(&(b, op)) {
                        outside_used.push((b, op));
                    }
                });
            }
            for_each_term_use(func, &func.blocks[b.index()].term, |op| {
                if loop_defs.contains(&op) && !outside_used.contains(&(b, op)) {
                    outside_used.push((b, op));
                }
            });
        }
        let mut hoist_consts: Vec<ValueId> = Vec::new();
        let mut lcssa_fixes: Vec<(BlockId, ValueId)> = Vec::new();
        for (use_bb, v) in outside_used {
            let r = func.inst(v);
            if matches!(r.op, Opcode::Const | Opcode::SymbolAddr) {
                if !hoist_consts.contains(&v) {
                    hoist_consts.push(v);
                }
                continue;
            }
            // Allow LCSSA promotion when `use_bb` is a direct loop exit block (all its reachable
            // predecessors are inside the loop) and every outside use of `v` is dominated by `use_bb`.
            let exit_only_from_loop = !preds[use_bb.index()].is_empty()
                && preds[use_bb.index()]
                    .iter()
                    .all(|&p| dom.rpo_pos[p.index()] == u32::MAX || in_loop.contains(&p));
            if exit_only_from_loop {
                if !lcssa_fixes.contains(&(use_bb, v)) {
                    lcssa_fixes.push((use_bb, v));
                }
            } else {
                ok = false;
                break;
            }
        }
        // Ensure each non-const value only needs LCSSA on one exit block (dominating all its outside uses).
        if ok && lcssa_fixes.len() > 1 {
            let mut seen_v: HashMap<ValueId, BlockId> = HashMap::default();
            for &(ub, v) in &lcssa_fixes {
                if let Some(&prev_ub) = seen_v.get(&v) {
                    if prev_ub != ub {
                        ok = false;
                        break;
                    }
                } else {
                    seen_v.insert(v, ub);
                }
            }
        }
        if !ok {
            continue;
        }

        let mut blocks: Vec<BlockId> = in_loop.into_iter().collect();
        blocks.sort_by_key(|b| dom.rpo_pos[b.index()]);
        blocks.retain(|&b| b != h);
        blocks.insert(0, h);
        return Some(RodataLoopCand {
            header: h,
            blocks,
            entry_pred: ep,
            hoist_consts,
            lcssa_fixes,
        });
    }
    None
}

fn clone_loop_iteration(func: &mut Function, cand: &RodataLoopCand) {
    // Hoist any loop-defined constants used outside the loop to entry block 0.
    for &cv in &cand.hoist_consts {
        for &b in &cand.blocks {
            func.blocks[b.index()].insts.retain(|&x| x != cv);
        }
        if !func.blocks[0].insts.contains(&cv) {
            func.blocks[0].insts.insert(0, cv);
        }
    }

    // Materialize LCSSA block params on direct loop-exit blocks before cloning so both the
    // peeled iteration and the original loop pass their respective values cleanly.
    for &(exit_bb, v) in &cand.lcssa_fixes {
        let bp = func.add_block_param(exit_bb, func.ty(v));
        for &b in &cand.blocks {
            let mut term = func.blocks[b.index()].term.clone();
            let add_arg = |t: &mut JumpTarget, func: &mut Function| {
                if t.block == exit_bb {
                    let mut args = func.edge_arg_slice(t.args).to_vec();
                    args.push(v);
                    t.args = func.push_edge_args(&args);
                }
            };
            match &mut term {
                Terminator::Goto(t) => add_arg(t, func),
                Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } => {
                    add_arg(then_target, func);
                    add_arg(else_target, func);
                }
                Terminator::Switch {
                    cases, otherwise, ..
                } => {
                    for (_, t) in cases.iter_mut() {
                        add_arg(t, func);
                    }
                    add_arg(otherwise, func);
                }
                Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
            }
            func.blocks[b.index()].term = term;
        }
        // Rewrite uses of `v` in `exit_bb` to `bp`.
        let exit_insts = func.blocks[exit_bb.index()].insts.clone();
        for u in exit_insts {
            rewrite_inst_operand(func, u, v, bp);
        }
        rewrite_term_operand(func, exit_bb, v, bp);
    }

    let mut bmap: HashMap<BlockId, BlockId> = HashMap::default();
    let mut vmap: HashMap<ValueId, ValueId> = HashMap::default();

    for &b in &cand.blocks {
        let cb = func.new_block();
        func.blocks[cb.index()].loop_depth = func.blocks[b.index()].loop_depth.saturating_sub(1);
        func.blocks[cb.index()].is_cold = func.blocks[b.index()].is_cold;
        bmap.insert(b, cb);
        let old_params = func.blocks[b.index()].params.clone();
        for op in old_params {
            let np = func.add_block_param(cb, func.ty(op));
            vmap.insert(op, np);
        }
    }

    let map_val = |v: ValueId, vmap: &HashMap<ValueId, ValueId>| vmap.get(&v).copied().unwrap_or(v);

    for &b in &cand.blocks {
        let cb = bmap[&b];
        let old_insts = func.blocks[b.index()].insts.clone();
        for v in old_insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            let ty = func.ty(v);
            let fact = func.fact(v);
            let new_rec = match rec.op {
                Opcode::Param
                | Opcode::BlockParam
                | Opcode::Const
                | Opcode::SlotAddr
                | Opcode::StorageLive
                | Opcode::StorageDead
                | Opcode::SymbolAddr
                | Opcode::TlsAddr => rec,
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
                | Opcode::VecUnary => InstRec {
                    a: map_val(ValueId(rec.a), &vmap).0,
                    ..rec
                },
                Opcode::BinOp
                | Opcode::CheckedBinOp
                | Opcode::UpdateField
                | Opcode::MakeSlice
                | Opcode::IndexAddr
                | Opcode::Store
                | Opcode::BoundsCheck
                | Opcode::HeapAlloc
                | Opcode::PackWords
                | Opcode::VecBinOp => InstRec {
                    a: map_val(ValueId(rec.a), &vmap).0,
                    b: map_val(ValueId(rec.b), &vmap).0,
                    ..rec
                },
                Opcode::Select => InstRec {
                    aux: map_val(ValueId(rec.aux), &vmap).0,
                    a: map_val(ValueId(rec.a), &vmap).0,
                    b: map_val(ValueId(rec.b), &vmap).0,
                    ..rec
                },
                Opcode::MakeAggregate
                | Opcode::MakeVariant
                | Opcode::Call
                | Opcode::CallIndirect
                | Opcode::InlineAsm
                | Opcode::CopyBytes
                | Opcode::HeapFree
                | Opcode::IntIntrinsic
                | Opcode::FloatIntrinsic
                | Opcode::VecOp3 => {
                    let mapped: Vec<u32> = func
                        .extra_slice(rec.a, rec.b)
                        .iter()
                        .map(|&raw| map_val(ValueId(raw), &vmap).0)
                        .collect();
                    let (es, el) = func.push_extra(&mapped);
                    InstRec { a: es, b: el, ..rec }
                }
            };
            let nv = func.append_inst(cb, new_rec, ty, fact);
            vmap.insert(v, nv);
        }
    }

    // Rewrite terminators of cloned blocks:
    // - Backedges to `cand.header` go to the ORIGINAL `cand.header` (entering the remaining loop).
    // - Edges to other loop blocks go to their clones in `bmap`.
    // - Edges exiting the loop stay pointing to their original exit targets.
    for &b in &cand.blocks {
        let cb = bmap[&b];
        let old_term = func.blocks[b.index()].term.clone();
        let remap_target = |t: JumpTarget, func: &mut Function| -> JumpTarget {
            let new_block = if t.block == cand.header {
                cand.header
            } else {
                bmap.get(&t.block).copied().unwrap_or(t.block)
            };
            let mapped_args: Vec<ValueId> = func
                .edge_arg_slice(t.args)
                .iter()
                .map(|&a| map_val(a, &vmap))
                .collect();
            let new_args = if mapped_args.is_empty() {
                RangeU32::EMPTY
            } else {
                func.push_edge_args(&mapped_args)
            };
            JumpTarget {
                block: new_block,
                args: new_args,
            }
        };
        let new_term = match old_term {
            Terminator::Goto(t) => Terminator::Goto(remap_target(t, func)),
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => Terminator::Branch {
                cond: map_val(cond, &vmap),
                then_target: remap_target(then_target, func),
                else_target: remap_target(else_target, func),
            },
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                let new_cases = cases
                    .into_iter()
                    .map(|(k, t)| (k, remap_target(t, func)))
                    .collect();
                Terminator::Switch {
                    discriminant: map_val(discriminant, &vmap),
                    cases: new_cases,
                    otherwise: remap_target(otherwise, func),
                }
            }
            Terminator::Return(v) => Terminator::Return(v.map(|x| map_val(x, &vmap))),
            Terminator::Trap { reason } => Terminator::Trap { reason },
            Terminator::Unreachable => Terminator::Unreachable,
        };
        func.blocks[cb.index()].term = new_term;
    }

    // Redirect entry edge `entry_pred -> header` to `entry_pred -> header_clone`.
    let hc = bmap[&cand.header];
    let mut ep_term = func.blocks[cand.entry_pred.index()].term.clone();
    match &mut ep_term {
        Terminator::Goto(t) => {
            if t.block == cand.header {
                t.block = hc;
            }
        }
        Terminator::Branch {
            then_target,
            else_target,
            ..
        } => {
            if then_target.block == cand.header {
                then_target.block = hc;
            }
            if else_target.block == cand.header {
                else_target.block = hc;
            }
        }
        Terminator::Switch {
            cases, otherwise, ..
        } => {
            for (_, t) in cases.iter_mut() {
                if t.block == cand.header {
                    t.block = hc;
                }
            }
            if otherwise.block == cand.header {
                otherwise.block = hc;
            }
        }
        Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
    }
    func.blocks[cand.entry_pred.index()].term = ep_term;
}

/// 2. `peel`: Repeatedly peel loops walking immutable `.rodata` until constant folding
///    eliminates the loop completely (up to `MAX_PEELS = 8`), rolling back on failure.
pub fn run_peel(func: &mut Function) -> u32 {
    const MAX_PEELS: usize = 8;
    const MAX_LOOPS: usize = 4;
    if func.data_objects.is_empty() || !func.has_loops {
        return 0;
    }

    let mut peeled = 0u32;
    for _ in 0..MAX_LOOPS {
        if find_rodata_loop(func).is_none() {
            break;
        }
        let orig_loops = count_loop_headers(func);
        let backup = func.clone();
        let mut eliminated = false;

        for _step in 0..MAX_PEELS {
            let Some(cand) = find_rodata_loop(func) else {
                break;
            };
            clone_loop_iteration(func, &cand);
            func.analyze_cfg_and_escapes();
            func.recompute_uses();

            // Run lightweight forward rounds so merged entry blocks fold `.rodata` loads & branches.
            for _ in 0..4 {
                let prev_rpo = func.compute_rpo().len();
                let dummy = Function::new(
                    "",
                    func.abi.clone(),
                    func.return_ty,
                    kfrc_body::RecordedTypes::new(),
                );
                let mut cur = std::mem::replace(func, dummy);
                let lat = crate::lattice::solve_combined_lattice(&mut cur);
                let (folded, fstats) = fused_forward_reduce(cur, Some(&lat), &NoCallees, false);
                *func = folded;
                if fstats.branches_folded == 0
                    && fstats.constants_folded == 0
                    && func.compute_rpo().len() == prev_rpo
                {
                    break;
                }
            }
            if count_loop_headers(func) < orig_loops {
                eliminated = true;
                break;
            }
        }

        if eliminated {
            peeled += 1;
        } else {
            *func = backup;
            break;
        }
    }

    peeled
}

#[cfg(test)]
mod tests {
    use super::*;
    use kfrc_body::{IntegerWidth, SizeAlign, TypeShape};
    use kfrc_cfg_ir::alias::AliasDomain;
    use kfrc_cfg_ir::ir::{ValueFact, encode_binop};
    use kfrc_body::{DataBinding, DataObject, FunctionAbi, Mutability, PassMode, RecordedTypes};
    use kfrc_cfg_ir::eval::{EvalValue, eval_function};
    use kfrc_cfg_ir::ir::StackSlotDecl;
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

    #[test]
    fn bump_rewrites_post_increment_load_to_negative_offset() {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let ptr_ty = types.intern(
            TypeShape::RawPointer { mutability: Mutability::Mut, pointee: u64_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new("bump_test", test_abi(0, true), u64_ty, types);
        let bb0 = f.new_block();
        let bb_h = f.new_block();
        let bb_exit = f.new_block();

        let slot = f.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 32,
            align: 8,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let base = f.append_inst(
            bb0,
            InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0),
            ptr_ty,
            ValueFact::NonNull,
        );
        for (i, val) in [10u64, 20, 30, 40].iter().enumerate() {
            let cv = emit_const(&mut f, bb0, *val, u64_ty);
            f.append_inst(
                bb0,
                InstRec::new(Opcode::Store, AliasDomain::local(0), (i * 8) as u32, base.0, cv.0),
                u64_ty,
                ValueFact::Unknown,
            );
        }
        let end = f.append_inst(
            bb0,
            InstRec::new(Opcode::FieldAddr, AliasDomain::local(0), 32, base.0, 0),
            ptr_ty,
            ValueFact::NonNull,
        );
        let z0 = emit_const(&mut f, bb0, 0, u64_ty);
        let e0 = f.push_edge_args(&[base, z0]);
        f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget { block: bb_h, args: e0 });

        // Loop header: `n = p + 8`, THEN `v = load p` (post-increment!), `acc2 = acc + v`, `if n < end goto bb_h(n, acc2) else exit(acc2)`
        let p = f.add_block_param(bb_h, ptr_ty);
        let acc = f.add_block_param(bb_h, u64_ty);
        let c8 = emit_const(&mut f, bb_h, 8, u64_ty);
        let n = f.append_inst(
            bb_h,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), p.0, c8.0),
            ptr_ty,
            ValueFact::Unknown,
        );
        let v = f.append_inst(
            bb_h,
            InstRec::new(Opcode::Load, AliasDomain::local(0), 0, p.0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        let acc2 = f.append_inst(
            bb_h,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), acc.0, v.0),
            u64_ty,
            ValueFact::Unknown,
        );
        let cond = f.append_inst(
            bb_h,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), n.0, end.0),
            bool_ty,
            ValueFact::Unknown,
        );
        let e_back = f.push_edge_args(&[n, acc2]);
        let e_out = f.push_edge_args(&[acc2]);
        f.blocks[bb_h.index()].term = Terminator::Branch {
            cond,
            then_target: JumpTarget { block: bb_h, args: e_back },
            else_target: JumpTarget { block: bb_exit, args: e_out },
        };

        let out_p = f.add_block_param(bb_exit, u64_ty);
        f.blocks[bb_exit.index()].term = Terminator::Return(Some(out_p));

        f.analyze_cfg_and_escapes();
        f.recompute_uses();
        verify_function(&f).unwrap();

        let orig = f.clone();
        assert_eq!(run_bump(&mut f), 1);
        verify_function(&f).unwrap();

        // After bump, `p` should only be used by `n` (load now addresses `n - 8`)!
        let p_uses_in_loads = f.blocks[bb_h.index()]
            .insts
            .iter()
            .filter(|&&id| {
                let r = f.inst(id);
                r.op == Opcode::Load && ValueId(r.a) == p
            })
            .count();
        assert_eq!(p_uses_in_loads, 0);

        let empty = HashMap::default();
        let r1 = eval_function(&orig, &[], &empty).unwrap();
        let r2 = eval_function(&f, &[], &empty).unwrap();
        assert_eq!(r1.value, EvalValue::Scalar(100));
        assert_eq!(r2.value, EvalValue::Scalar(100));
    }

    #[test]
    fn peel_unrolls_and_folds_rodata_byte_sum_loop() {
        let mut types = RecordedTypes::new();
        let u8_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W8, signed: false },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let ptr_ty = types.intern(
            TypeShape::RawPointer { mutability: Mutability::Not, pointee: u8_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );

        let mut f = Function::new("peel_rodata", test_abi(0, true), u64_ty, types);
        f.data_objects.push(DataObject {
            symbol: ".Lconst_bytes".into(),
            bytes: vec![10, 20, 30, 0].into(), // NUL-terminated constant string
            align: 1,
            writable: false,
            thread_local: false,
            unnamed_address: true,
            binding: DataBinding::Local,
            relocations: Vec::new(),
        });

        let bb0 = f.new_block();
        let bb_h = f.new_block();
        let bb_body = f.new_block();
        let bb_exit = f.new_block();

        let sym = f.intern_symbol(".Lconst_bytes");
        let base = f.append_inst(
            bb0,
            InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, sym.0, 0, 0),
            ptr_ty,
            ValueFact::NonNull,
        );
        let z0 = emit_const(&mut f, bb0, 0, u64_ty);
        let e0 = f.push_edge_args(&[base, z0]);
        f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget { block: bb_h, args: e0 });

        let p = f.add_block_param(bb_h, ptr_ty);
        let acc = f.add_block_param(bb_h, u64_ty);
        let ch = f.append_inst(
            bb_h,
            InstRec::new(Opcode::Load, AliasDomain::READONLY_CONST, 0, p.0, 0),
            u8_ty,
            ValueFact::Unknown,
        );
        let ch64 = f.append_inst(
            bb_h,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                ch.0,
                0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let z_h = emit_const(&mut f, bb_h, 0, u64_ty);
        let nz = f.append_inst(
            bb_h,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Ne), ch64.0, z_h.0),
            bool_ty,
            ValueFact::Unknown,
        );
        let e_exit = f.push_edge_args(&[acc]);
        f.blocks[bb_h.index()].term = Terminator::Branch {
            cond: nz,
            then_target: JumpTarget { block: bb_body, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_exit, args: e_exit },
        };

        let acc2 = f.append_inst(
            bb_body,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), acc.0, ch64.0),
            u64_ty,
            ValueFact::Unknown,
        );
        let next_p = f.append_inst(
            bb_body,
            InstRec::new(Opcode::FieldAddr, AliasDomain::READONLY_CONST, 1, p.0, 0),
            ptr_ty,
            ValueFact::NonNull,
        );
        let e_back = f.push_edge_args(&[next_p, acc2]);
        f.blocks[bb_body.index()].term = Terminator::Goto(JumpTarget { block: bb_h, args: e_back });

        let res = f.add_block_param(bb_exit, u64_ty);
        f.blocks[bb_exit.index()].term = Terminator::Return(Some(res));

        f.analyze_cfg_and_escapes();
        f.recompute_uses();
        verify_function(&f).unwrap();

        let orig = f.clone();
        assert_eq!(run_peel(&mut f), 1);
        verify_function(&f).unwrap();
        assert!(!f.has_loops, "rodata NUL-terminated loop should be completely folded away");

        let empty = HashMap::default();
        let r1 = eval_function(&orig, &[], &empty).unwrap();
        let r2 = eval_function(&f, &[], &empty).unwrap();
        assert_eq!(r1.value, EvalValue::Scalar(60));
        assert_eq!(r2.value, EvalValue::Scalar(60));
    }
}
