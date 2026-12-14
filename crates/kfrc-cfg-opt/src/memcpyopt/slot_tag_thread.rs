//! Slot-Tag Jump Threading (`slot_tag_thread`):
//!
//! Eliminates redundant tag reloads and intermediate `CopyBytes` staging diamonds produced by
//! inlined wide `Result<T, E>?` / `ControlFlow` / `Option<Large>` adapters:
//!
//! ```text
//! ok_bb:   CopyBytes(cf + 8, s0 + 8, 72); Store(cf + 0, OK_TAG); goto join
//! err_bb:  CopyBytes(cf, s0, 128); goto join          // guarded by Load(s0 + 0) != OK_TAG
//! join:    CopyBytes(out, cf, 128); if Load(cf + 0) != OK_TAG { goto err } else { goto ok }
//! ```
//!
//! When a predecessor `Goto(join)` provably fixes `(slot, tag_off)` to `== K` or `!= K` (either
//! via a direct constant `Store` or via `CopyBytes` from a slot whose tag was just branched on in
//! `pred`'s sole dominating predecessor), clones `join`'s side-effecting `CopyBytes`/lifetime ops
//! into `pred` and threads `pred` directly to the resolved target. Subsequent `run_copy_forwarding`
//! + `run_dead_slot_write_dse` then collapses the entire multi-copy chain into a single copy.

use super::*;
use kfrc_cfg_ir::ir::DomTree;

fn scalar_const_of(func: &Function, v: ValueId) -> Option<u64> {
    if let ValueFact::Const(c) = func.fact(v) {
        return Some(c);
    }
    if v.is_valid() && v.index() < func.num_insts() {
        let r = func.inst(v);
        if r.op == Opcode::Const
            && let ConstData::Scalar(c) = func.consts[r.aux as usize]
        {
            return Some(c as u64);
        }
    }
    None
}

#[inline]
fn ranges_overlap(a_off: u64, a_len: u64, b_off: u64, b_len: u64) -> bool {
    let a_end = a_off.saturating_add(a_len);
    let b_end = b_off.saturating_add(b_len);
    a_off < b_end && b_off < a_end
}

#[inline]
fn width_mask(bytes: u64) -> u64 {
    match bytes {
        1 => 0xff,
        2 => 0xffff,
        4 => 0xffff_ffff,
        8 => u64::MAX,
        _ => 0,
    }
}

/// Check if instruction `v` may clobber `(slot, [off, off + len))`.
fn inst_may_clobber_slot_range(
    func: &Function,
    v: ValueId,
    slot: SlotId,
    off: u64,
    len: u64,
    slot_escaped: &[bool],
) -> bool {
    let r = func.inst(v);
    if r.is_dead() {
        return false;
    }
    match r.op {
        Opcode::Store => {
            if let Some((ds, base_off)) = trace_slot_offset(func, ValueId(r.a)) {
                if ds != slot {
                    return false;
                }
                let w = u64::from(kfrc_cfg_ir::summary::mem_access_bytes(
                    func,
                    func.ty(ValueId(r.b)),
                ));
                if w > 0
                    && let Some(doff) = base_off.checked_add(u64::from(r.aux))
                {
                    return ranges_overlap(off, len, doff, w);
                }
                return true;
            }
            slot_escaped.get(slot.index()).copied().unwrap_or(true)
        }
        Opcode::CopyBytes => {
            let args = func.extra_slice(r.a, r.b);
            if args.len() >= 3
                && let Some((ds, doff)) = trace_slot_offset(func, ValueId(args[0]))
            {
                if ds != slot {
                    return false;
                }
                if let Some(dlen) = const_copy_bytes(func, r) {
                    return ranges_overlap(off, len, doff, dlen);
                }
                return true;
            }
            slot_escaped.get(slot.index()).copied().unwrap_or(true)
        }
        Opcode::StorageLive | Opcode::StorageDead => r.aux == slot.0,
        Opcode::Call
        | Opcode::CallIndirect
        | Opcode::InlineAsm
        | Opcode::HeapAlloc
        | Opcode::HeapFree
        | Opcode::Opaque => {
            if !slot_escaped.get(slot.index()).copied().unwrap_or(true) {
                // Unescaped slot cannot be mutated by a call unless passed directly (which would escape it).
                return false;
            }
            true
        }
        _ => false,
    }
}

/// Match `cond` as `BinOp(Eq|Ne, Load(slot + off, width), Const(k))` (either operand order).
fn match_slot_tag_cmp(
    func: &Function,
    cond: ValueId,
) -> Option<(BinaryOp, ValueId, SlotId, u64, u64, u64)> {
    let cr = func.inst(cond);
    if cr.is_dead() || cr.op != Opcode::BinOp || cr.is_pinned() {
        return None;
    }
    let op = decode_binop(cr.aux);
    if !matches!(op, BinaryOp::Eq | BinaryOp::Ne) {
        return None;
    }
    let lhs = ValueId(cr.a);
    let rhs = ValueId(cr.b);
    let (load_v, k) = if let Some(kc) = scalar_const_of(func, rhs) {
        (lhs, kc)
    } else if let Some(kc) = scalar_const_of(func, lhs) {
        (rhs, kc)
    } else {
        return None;
    };
    let lr = func.inst(load_v);
    if lr.is_dead() || lr.op != Opcode::Load || lr.is_pinned() {
        return None;
    }
    let (bits, _) = func.scalar_int_info(func.ty(load_v))?;
    let width = match bits {
        8 => 1u64,
        16 => 2u64,
        32 => 4u64,
        64 => 8u64,
        _ => return None,
    };
    let (slot, base_off) = trace_slot_offset(func, ValueId(lr.a))?;
    let tag_off = base_off.checked_add(u64::from(lr.aux))?;
    Some((op, load_v, slot, tag_off, width, k))
}

pub(super) fn run_slot_tag_threading(func: &mut Function, stats: &mut MemcpyOptStats) -> bool {
    if kfrc_cfg_ir::PassEnv::get().is_disabled("slot_tag_thread") {
        return false;
    }
    let n_slots = func.slots.len();
    if n_slots == 0 || func.blocks.len() < 3 {
        return false;
    }

    let mut total_threaded = false;
    for _round in 0..4 {
        let dom = DomTree::build(func);
        let preds = func.predecessors();
        let mut in_rpo = vec![false; func.blocks.len()];
        for &bb in &dom.rpo {
            in_rpo[bb.index()] = true;
        }

        // Compute per-slot escape bitset (exact for >64 slots).
        let mut val_slot: Vec<Option<SlotId>> = vec![None; func.num_insts()];
        let mut slot_escaped: Vec<bool> = func.slots.iter().map(|s| s.is_indirect_ret).collect();
        let mut def_block: Vec<Option<BlockId>> = vec![None; func.num_insts()];
        for &p in &func.param_values {
            if p.index() < def_block.len() {
                def_block[p.index()] = Some(BlockId(0));
            }
        }
        for &bb in &dom.rpo {
            for &p in &func.blocks[bb.index()].params {
                if p.index() < def_block.len() {
                    def_block[p.index()] = Some(bb);
                }
            }
            for &v in &func.blocks[bb.index()].insts {
                if v.index() < def_block.len() {
                    def_block[v.index()] = Some(bb);
                }
                let r = func.inst(v);
                if r.is_dead() {
                    continue;
                }
                match r.op {
                    Opcode::SlotAddr => val_slot[v.index()] = Some(SlotId(r.aux)),
                    Opcode::Copy | Opcode::FieldAddr => {
                        if (r.a as usize) < val_slot.len() {
                            val_slot[v.index()] = val_slot[r.a as usize];
                        }
                    }
                    Opcode::Cast if decode_cast(r.aux) == CastKind::PtrToPtr => {
                        if (r.a as usize) < val_slot.len() {
                            val_slot[v.index()] = val_slot[r.a as usize];
                        }
                    }
                    _ => {}
                }
            }
        }
        let mark_esc = |v: ValueId, val_slot: &[Option<SlotId>], esc: &mut [bool]| {
            if v.is_valid()
                && v.index() < val_slot.len()
                && let Some(sid) = val_slot[v.index()]
                && sid.index() < esc.len()
            {
                esc[sid.index()] = true;
            }
        };
        for &bb in &dom.rpo {
            let block = &func.blocks[bb.index()];
            match &block.term {
                Terminator::Return(Some(rv)) => mark_esc(*rv, &val_slot, &mut slot_escaped),
                Terminator::Branch { cond, .. } => mark_esc(*cond, &val_slot, &mut slot_escaped),
                Terminator::Switch { discriminant, .. } => {
                    mark_esc(*discriminant, &val_slot, &mut slot_escaped);
                }
                _ => {}
            }
            block.term.for_each_target(|t| {
                for &a in func.edge_arg_slice(t.args) {
                    mark_esc(a, &val_slot, &mut slot_escaped);
                }
            });
            for &v in &block.insts {
                let r = func.inst(v);
                if r.is_dead() {
                    continue;
                }
                match r.op {
                    Opcode::SlotAddr
                    | Opcode::Copy
                    | Opcode::FieldAddr
                    | Opcode::Load
                    | Opcode::StorageLive
                    | Opcode::StorageDead => {}
                    Opcode::Cast if decode_cast(r.aux) == CastKind::PtrToPtr => {}
                    Opcode::Store => mark_esc(ValueId(r.b), &val_slot, &mut slot_escaped),
                    Opcode::CopyBytes => {
                        for &raw in func.extra_slice(r.a, r.b).iter().skip(2) {
                            mark_esc(ValueId(raw), &val_slot, &mut slot_escaped);
                        }
                    }
                    _ => {
                        func.for_each_operand(v, |op| mark_esc(op, &val_slot, &mut slot_escaped));
                    }
                }
            }
        }

        // Track whether any instruction defined in a block is used in another block.
        let mut used_outside_def = vec![false; func.num_insts()];
        for &bb in &dom.rpo {
            let mut note = |op: ValueId| {
                if op.is_valid()
                    && op.index() < def_block.len()
                    && def_block[op.index()].is_some_and(|db| db != bb)
                {
                    used_outside_def[op.index()] = true;
                }
            };
            for &v in &func.blocks[bb.index()].insts {
                if !func.inst(v).is_dead() {
                    func.for_each_operand(v, &mut note);
                }
            }
            match &func.blocks[bb.index()].term {
                Terminator::Return(Some(rv)) => note(*rv),
                Terminator::Branch { cond, .. } => note(*cond),
                Terminator::Switch { discriminant, .. } => note(*discriminant),
                _ => {}
            }
            func.blocks[bb.index()].term.for_each_target(|t| {
                for &a in func.edge_arg_slice(t.args) {
                    note(a);
                }
            });
        }

        let mut threaded_round = false;

        'join_loop: for &join in &dom.rpo {
            if join == BlockId(0) {
                continue;
            }
            let jb = &func.blocks[join.index()];
            if !jb.params.is_empty() || jb.is_feature_guard {
                continue;
            }
            let Terminator::Branch {
                cond,
                then_target,
                else_target,
            } = jb.term
            else {
                continue;
            };
            if then_target.block == join
                || else_target.block == join
                || then_target.block == else_target.block
                || !then_target.args.is_empty()
                || !else_target.args.is_empty()
            {
                continue;
            }
            let rpreds: Vec<BlockId> = preds[join.index()]
                .iter()
                .copied()
                .filter(|&p| in_rpo[p.index()] && p != join)
                .collect();
            if rpreds.len() < 2 {
                continue;
            }
            let Some((cmp_op, tag_load, slot, tag_off, width, k)) = match_slot_tag_cmp(func, cond)
            else {
                continue;
            };
            if slot.index() >= n_slots || slot_escaped[slot.index()] {
                continue;
            }
            if def_block[cond.index()] != Some(join) || def_block[tag_load.index()] != Some(join) {
                continue;
            }

            // Inspect all live instructions in `join`.
            let live_insts: Vec<ValueId> = jb
                .insts
                .iter()
                .copied()
                .filter(|&v| !func.inst(v).is_dead())
                .collect();
            if live_insts.len() > 14 {
                continue;
            }
            let mut copy_count = 0usize;
            let mut seen_tag_load = false;
            let mut side_effects: Vec<ValueId> = Vec::new();
            let mut hoist_to_idom: Vec<ValueId> = Vec::new();
            let idom_join = dom.idom[join.index()];
            for &v in &live_insts {
                let r = func.inst(v);
                if used_outside_def[v.index()] {
                    // `copy_fwd` frequently forwards successors to reuse `SlotAddr` / `Const`
                    // defined in `join`. Hoist such zero-operand roots to `idom(join)` before
                    // threading so bypassing `join` strictly preserves SSA dominance!
                    if matches!(r.op, Opcode::SlotAddr | Opcode::Const)
                        && !r.is_pinned()
                        && idom_join != BlockId(u32::MAX)
                        && idom_join != join
                    {
                        hoist_to_idom.push(v);
                    } else {
                        continue 'join_loop;
                    }
                }
                if v == tag_load {
                    seen_tag_load = true;
                }
                match r.op {
                    Opcode::Const
                    | Opcode::SlotAddr
                    | Opcode::FieldAddr
                    | Opcode::Copy
                    | Opcode::BinOp => {
                        if r.is_pinned() {
                            continue 'join_loop;
                        }
                    }
                    Opcode::Cast
                        if matches!(
                            decode_cast(r.aux),
                            CastKind::PtrToPtr | CastKind::Transmute | CastKind::IntToInt
                        ) && !r.is_pinned() => {}
                    Opcode::Load if !r.is_pinned() => {
                        if trace_slot_offset(func, ValueId(r.a)).map(|(s, _)| s) != Some(slot) {
                            continue 'join_loop;
                        }
                    }
                    Opcode::StorageLive | Opcode::StorageDead => {
                        if !seen_tag_load && r.aux == slot.0 {
                            continue 'join_loop;
                        }
                        side_effects.push(v);
                    }
                    Opcode::CopyBytes => {
                        copy_count += 1;
                        if copy_count > 2 {
                            continue 'join_loop;
                        }
                        if !seen_tag_load
                            && inst_may_clobber_slot_range(
                                func,
                                v,
                                slot,
                                tag_off,
                                width,
                                &slot_escaped,
                            )
                        {
                            continue 'join_loop;
                        }
                        side_effects.push(v);
                    }
                    _ => continue 'join_loop,
                }
            }

            // Collect transitive dependencies of `side_effects` defined inside `join`.
            let mut needed_in_join: HashSet<ValueId> = HashSet::default();
            let mut work: Vec<ValueId> = side_effects.clone();
            while let Some(w) = work.pop() {
                if !needed_in_join.insert(w) {
                    continue;
                }
                func.for_each_operand(w, |op| {
                    if op.is_valid()
                        && op.index() < def_block.len()
                        && def_block[op.index()] == Some(join)
                    {
                        work.push(op);
                    }
                });
            }
            let clone_list: Vec<ValueId> = live_insts
                .iter()
                .copied()
                .filter(|v| needed_in_join.contains(v))
                .collect();

            let mask = width_mask(width);
            let k_masked = k & mask;

            // Check each Goto(join) predecessor to see if it proves `(slot, tag_off) == k` or `!= k`.
            let mut to_thread: Vec<(BlockId, kfrc_cfg_ir::ir::JumpTarget)> = Vec::new();
            for &pred in &rpreds {
                let pb = &func.blocks[pred.index()];
                if pb.is_feature_guard || pb.required_features != jb.required_features {
                    continue;
                }
                let Terminator::Goto(gt) = pb.term else {
                    continue;
                };
                if gt.block != join || !gt.args.is_empty() {
                    continue;
                }
                // Verify all external operands of `clone_list` dominate `pred`.
                let mut ext_ok = true;
                for &cv in &clone_list {
                    func.for_each_operand(cv, |op| {
                        if ext_ok
                            && op.is_valid()
                            && op.index() < def_block.len()
                            && let Some(db) = def_block[op.index()]
                            && db != join
                            && !dom.dominates(db, pred)
                        {
                            ext_ok = false;
                        }
                    });
                }
                if !ext_ok {
                    continue;
                }

                // Scan `pred` backwards to determine known value of `(slot, tag_off, width)`.
                let mut known_eq: Option<bool> = None;
                let mut copied_from: Option<(usize, SlotId, u64)> = None;
                for (pi, &pv) in pb.insts.iter().enumerate().rev() {
                    let pr = func.inst(pv);
                    if pr.is_dead() {
                        continue;
                    }
                    if pr.op == Opcode::Store
                        && let Some((ds, base_off)) = trace_slot_offset(func, ValueId(pr.a))
                        && ds == slot
                    {
                        let sw = u64::from(kfrc_cfg_ir::summary::mem_access_bytes(
                            func,
                            func.ty(ValueId(pr.b)),
                        ));
                        if let Some(doff) = base_off.checked_add(u64::from(pr.aux)) {
                            if doff == tag_off
                                && sw == width
                                && let Some(c) = scalar_const_of(func, ValueId(pr.b))
                            {
                                known_eq = Some((c & mask) == k_masked);
                                break;
                            }
                            if sw == 0 || ranges_overlap(tag_off, width, doff, sw) {
                                break;
                            }
                        } else {
                            break;
                        }
                    } else if pr.op == Opcode::CopyBytes {
                        let args = func.extra_slice(pr.a, pr.b);
                        if args.len() >= 3
                            && let Some((ds, doff)) = trace_slot_offset(func, ValueId(args[0]))
                            && ds == slot
                        {
                            if let Some(dlen) = const_copy_bytes(func, pr)
                                && tag_off >= doff
                                && let Some(delta) = tag_off.checked_sub(doff)
                                && delta.checked_add(width).is_some_and(|e| e <= dlen)
                                && let Some((src_slot, src_base)) =
                                    trace_slot_offset(func, ValueId(args[1]))
                                && src_slot != slot
                                && let Some(src_off) = src_base.checked_add(delta)
                            {
                                copied_from = Some((pi, src_slot, src_off));
                            }
                            break;
                        }
                    } else if inst_may_clobber_slot_range(
                        func,
                        pv,
                        slot,
                        tag_off,
                        width,
                        &slot_escaped,
                    ) {
                        break;
                    }
                }

                // Case 2: `pred` copied `(slot, tag_off)` from `(src_slot, src_off)` whose value was
                // branched on in `pred`'s single reachable predecessor `guard_bb`!
                if known_eq.is_none()
                    && let Some((copy_pos, src_slot, src_off)) = copied_from
                {
                    let pred_rpreds: Vec<BlockId> = preds[pred.index()]
                        .iter()
                        .copied()
                        .filter(|&gp| in_rpo[gp.index()] && gp != pred)
                        .collect();
                    if pred_rpreds.len() == 1 {
                        let guard_bb = pred_rpreds[0];
                        if let Terminator::Branch {
                            cond: gcond,
                            then_target: gthen,
                            else_target: gelse,
                        } = func.blocks[guard_bb.index()].term
                            && (gthen.block == pred) != (gelse.block == pred)
                            && let Some((gop, gload, gslot, goff, gw, gk)) =
                                match_slot_tag_cmp(func, gcond)
                            && gslot == src_slot
                            && goff == src_off
                            && gw == width
                            && def_block[gload.index()] == Some(guard_bb)
                        {
                            // Ensure `src_slot` wasn't clobbered between `gload` and `copy_pos`.
                            let ginsts = &func.blocks[guard_bb.index()].insts;
                            let gload_pos = ginsts.iter().position(|&x| x == gload);
                            let clobbered_in_guard = gload_pos.is_none_or(|gp| {
                                ginsts[gp + 1..].iter().any(|&gv| {
                                    inst_may_clobber_slot_range(
                                        func,
                                        gv,
                                        src_slot,
                                        src_off,
                                        width,
                                        &slot_escaped,
                                    )
                                })
                            });
                            let clobbered_in_pred = pb.insts[..copy_pos].iter().any(|&pv| {
                                inst_may_clobber_slot_range(
                                    func,
                                    pv,
                                    src_slot,
                                    src_off,
                                    width,
                                    &slot_escaped,
                                )
                            });
                            if !clobbered_in_guard && !clobbered_in_pred {
                                let took_then = gthen.block == pred;
                                let proves_eq_gk = (gop == BinaryOp::Eq) == took_then;
                                let gk_masked = gk & mask;
                                if proves_eq_gk {
                                    known_eq = Some(gk_masked == k_masked);
                                } else if gk_masked == k_masked {
                                    known_eq = Some(false);
                                }
                            }
                        }
                    }
                }

                if let Some(is_eq) = known_eq {
                    let cond_true = if cmp_op == BinaryOp::Eq {
                        is_eq
                    } else {
                        !is_eq
                    };
                    let target = if cond_true { then_target } else { else_target };
                    to_thread.push((pred, target));
                }
            }

            if to_thread.is_empty() {
                continue;
            }

            // Hoist any `SlotAddr` / `Const` used outside `join` to `idom(join)` first so
            // bypassing `join` preserves strict SSA dominance for all downstream uses!
            if !hoist_to_idom.is_empty() {
                func.blocks[join.index()]
                    .insts
                    .retain(|v| !hoist_to_idom.contains(v));
                func.blocks[idom_join.index()]
                    .insts
                    .extend(hoist_to_idom.iter().copied());
            }

            // Apply threading for all proven predecessors of `join`.
            for (pred, target) in to_thread {
                let mut remap: HashMap<ValueId, ValueId> = HashMap::default();
                for &orig in &clone_list {
                    if hoist_to_idom.contains(&orig) {
                        continue;
                    }
                    let r = func.inst(orig);
                    let ty = func.ty(orig);
                    let fact = func.fact(orig);
                    let sub = |v: ValueId| remap.get(&v).copied().unwrap_or(v);
                    let mut nr = r;
                    match nr.op {
                        Opcode::CopyBytes => {
                            let new_args: Vec<u32> = func
                                .extra_slice(r.a, r.b)
                                .iter()
                                .map(|&raw| sub(ValueId(raw)).0)
                                .collect();
                            let (a, b) = func.push_extra(&new_args);
                            nr.a = a;
                            nr.b = b;
                        }
                        Opcode::FieldAddr | Opcode::Copy | Opcode::Cast | Opcode::Load => {
                            nr.a = sub(ValueId(r.a)).0;
                        }
                        Opcode::BinOp => {
                            nr.a = sub(ValueId(r.a)).0;
                            nr.b = sub(ValueId(r.b)).0;
                        }
                        Opcode::Const
                        | Opcode::SlotAddr
                        | Opcode::StorageLive
                        | Opcode::StorageDead => {}
                        _ => {}
                    }
                    let nv = func.append_inst(pred, nr, ty, fact);
                    remap.insert(orig, nv);
                }
                func.set_term(pred, Terminator::Goto(target));
                stats.tags_threaded += 1;
            }
            threaded_round = true;
            total_threaded = true;
            break;
        }

        if !threaded_round {
            break;
        }
    }

    total_threaded
}
