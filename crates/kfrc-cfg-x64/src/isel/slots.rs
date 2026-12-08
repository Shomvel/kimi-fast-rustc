use super::*;

/// Color non-overlapping local `StackSlot` lifetimes into shared `[rbp - off]` frame intervals!
/// Shrinks multi-temporary frames (e.g. sequential `?` error slots in parsers) by 4x-8x,
/// turning 4-byte `disp32` `[rbp-0x1b0]` accesses into 1-byte `disp8` `[rbp-0x18]`.
pub(super) fn assign_colored_slot_offsets(
    func: &Function,
    rpo: &[BlockId],
    slot_offsets: &mut Vec<i32>,
    local_frame_bytes: &mut u32,
) -> (Vec<bool>, Vec<bool>, u32) {
    let n_slots = func.slots.len();
    slot_offsets.resize(n_slots, 0);
    if n_slots == 0 {
        return (Vec::new(), Vec::new(), 8);
    }

    // Track which slot(s) each SSA value derives from via `SlotAddr`/`Copy`/`PtrToPtr`/`FieldAddr`.
    let mut val_slot: Vec<Option<(usize, u32)>> = vec![None; func.insts.len()];
    let mut slot_min = vec![usize::MAX; n_slots];
    let mut slot_max = vec![0usize; n_slots];
    let mut slot_addr_escaped = vec![false; n_slots];
    let n_rpo = rpo.len();

    for (ri, &bb) in rpo.iter().enumerate() {
        let block = &func.blocks[bb.index()];
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        val_slot[v.index()] = Some((si, 0));
                    }
                }
                Opcode::Copy => {
                    if let Some(so) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some(so);
                    }
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {
                    if let Some(so) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some(so);
                    }
                }
                Opcode::FieldAddr => {
                    if let Some((si, off)) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some((si, off.saturating_add(rec.aux)));
                    }
                }
                Opcode::IndexAddr => {
                    if let Some((si, _)) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some((si, u32::MAX));
                        slot_min[si] = slot_min[si].min(ri);
                        slot_max[si] = slot_max[si].max(ri);
                        // Dynamic index: `slot_info_of` cannot resolve static offset -> treat as escaped.
                        slot_addr_escaped[si] = true;
                    }
                }
                Opcode::Load => {
                    if let Some((si, _)) = val_slot[rec.a as usize] {
                        slot_min[si] = slot_min[si].min(ri);
                        slot_max[si] = slot_max[si].max(ri);
                    }
                }
                Opcode::Store => {
                    if let Some((si, _)) = val_slot[rec.a as usize] {
                        slot_min[si] = slot_min[si].min(ri);
                        slot_max[si] = slot_max[si].max(ri);
                    }
                    if let Some((si, _)) = val_slot[rec.b as usize] {
                        slot_addr_escaped[si] = true;
                    }
                }
                Opcode::SimdWide => {
                    for &raw in func.extra_slice(rec.a, rec.b) {
                        if (raw as usize) < val_slot.len()
                            && let Some((si, _)) = val_slot[raw as usize]
                        {
                            slot_min[si] = slot_min[si].min(ri);
                            slot_max[si] = slot_max[si].max(ri);
                        }
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    for (idx, &raw) in args.iter().enumerate() {
                        if (raw as usize) < val_slot.len()
                            && let Some((si, _)) = val_slot[raw as usize]
                        {
                            slot_min[si] = slot_min[si].min(ri);
                            slot_max[si] = slot_max[si].max(ri);
                            if idx >= 2 {
                                slot_addr_escaped[si] = true;
                            }
                        }
                    }
                }
                Opcode::Call | Opcode::CallIndirect | Opcode::InlineAsm => {
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < val_slot.len()
                            && let Some((si, _)) = val_slot[op.index()]
                        {
                            slot_addr_escaped[si] = true;
                        }
                    });
                }
                _ => {
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < val_slot.len()
                            && let Some((si, _)) = val_slot[op.index()]
                        {
                            slot_addr_escaped[si] = true;
                        }
                    });
                }
            }
        }
        // Any slot passed across a terminator edge or returned is conservatively function-wide.
        if let Terminator::Return(Some(rv)) = block.term
            && let Some((si, _)) = val_slot[rv.index()]
        {
            slot_addr_escaped[si] = true;
        }
        block.term.for_each_target(|t| {
            for &arg in func.edge_arg_slice(t.args) {
                if let Some((si, _)) = val_slot[arg.index()] {
                    slot_addr_escaped[si] = true;
                }
            }
        });
    }

    // Identify single-block unescaped vector/temp slots where every read inside the sole block
    // is strictly preceded by a write to those same bytes in that block (provably dead at block
    // exit even when the block is inside a loop, including multi-vector `[__m256i; 4]` temps!).
    let mut slot_dead_at_block_exit = vec![false; n_slots];
    let mut slot_written_before_read = vec![false; n_slots];
    let write_chunk_mask = |off: u32, len: u32| -> Option<u64> {
        if off % 4 != 0 || len == 0 || len % 4 != 0 {
            return None;
        }
        let end = off.checked_add(len)?;
        if end > 256 {
            return None;
        }
        let lo = off / 4;
        let hi = end / 4;
        let bits = hi - lo;
        let m = if bits == 64 {
            u64::MAX
        } else {
            ((1u64 << bits) - 1) << lo
        };
        Some(m)
    };
    let read_chunk_mask = |off: u32, len: u32| -> Option<u64> {
        if len == 0 {
            return Some(0);
        }
        let end = off.checked_add(len)?;
        let lo = off / 4;
        let hi = end.div_ceil(4);
        if hi > 64 {
            return None;
        }
        let bits = hi - lo;
        let m = if bits == 64 {
            u64::MAX
        } else {
            ((1u64 << bits) - 1) << lo
        };
        Some(m)
    };
    for si in 0..n_slots {
        if slot_addr_escaped[si]
            || func.slots[si].is_indirect_ret
            || func.slots[si].size == 0
            || slot_min[si] == usize::MAX
            || slot_min[si] != slot_max[si]
        {
            continue;
        }
        let bb = rpo[slot_min[si]];
        let slot_sz = func.slots[si].size;
        let mut written: u64 = 0;
        let mut any_write = false;
        let mut ok = slot_sz <= 256;
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr | Opcode::Copy | Opcode::FieldAddr => continue,
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => continue,
                Opcode::SimdWide => {
                    let (is_512, sop) = kfrc_cfg_ir::ir::decode_simd_wide(rec.aux);
                    let wbytes: u32 = if is_512 { 64 } else { 32 };
                    let args = func.extra_slice(rec.a, rec.b);
                    if !sop.is_bitmask() && args.len() >= 2 {
                        let dst_s = val_slot[args[0] as usize];
                        let lhs_s = if sop.splat_bits().is_none() {
                            val_slot[args[1] as usize]
                        } else {
                            None
                        };
                        let rhs_s = if sop.splat_bits().is_none() && args.len() >= 3 {
                            val_slot[args[2] as usize]
                        } else {
                            None
                        };
                        let touched = dst_s.is_some_and(|(s, _)| s == si)
                            || lhs_s.is_some_and(|(s, _)| s == si)
                            || rhs_s.is_some_and(|(s, _)| s == si);
                        if !touched {
                            continue;
                        }
                        if !ok {
                            if dst_s == Some((si, 0))
                                && wbytes >= slot_sz
                                && lhs_s.is_none_or(|(s, _)| s != si)
                                && rhs_s.is_none_or(|(s, _)| s != si)
                            {
                                slot_dead_at_block_exit[si] = true;
                            }
                            break;
                        }
                        if let Some((s, off)) = lhs_s
                            && s == si
                            && read_chunk_mask(off, wbytes)
                                .is_none_or(|m| (written & m) != m)
                        {
                            ok = false;
                            break;
                        }
                        if let Some((s, off)) = rhs_s
                            && s == si
                            && read_chunk_mask(off, wbytes)
                                .is_none_or(|m| (written & m) != m)
                        {
                            ok = false;
                            break;
                        }
                        if let Some((s, off)) = dst_s
                            && s == si
                        {
                            if let Some(m) = write_chunk_mask(off, wbytes) {
                                written |= m;
                                any_write = true;
                            } else {
                                ok = false;
                                break;
                            }
                        }
                    } else if sop.is_bitmask() && !args.is_empty() {
                        let src_s = val_slot[args[0] as usize];
                        let other_touched = args[1..].iter().any(|&raw| {
                            (raw as usize) < val_slot.len()
                                && val_slot[raw as usize].is_some_and(|(s, _)| s == si)
                        });
                        if other_touched {
                            ok = false;
                            break;
                        }
                        if let Some((s, off)) = src_s
                            && s == si
                            && (!ok
                                || read_chunk_mask(off, wbytes)
                                    .is_none_or(|m| (written & m) != m))
                        {
                            ok = false;
                            break;
                        }
                    } else if args.iter().any(|&raw| {
                        (raw as usize) < val_slot.len()
                            && val_slot[raw as usize].is_some_and(|(s, _)| s == si)
                    }) {
                        ok = false;
                        break;
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        let dst_s = val_slot[args[0] as usize];
                        let src_s = val_slot[args[1] as usize];
                        let touched = dst_s.is_some_and(|(s, _)| s == si)
                            || src_s.is_some_and(|(s, _)| s == si);
                        if !touched {
                            continue;
                        }
                        let cnt_v = ValueId(args[2]);
                        let const_cnt = match func.fact(cnt_v) {
                            kfrc_cfg_ir::ir::ValueFact::Const(c) => Some(c),
                            _ => {
                                let cr = func.inst(cnt_v);
                                if cr.op == Opcode::Const
                                    && let ConstData::Scalar(c) = func.consts[cr.aux as usize]
                                {
                                    Some(c as u64)
                                } else {
                                    None
                                }
                            }
                        };
                        let tot_u64 = const_cnt.and_then(|c| c.checked_mul(u64::from(rec.aux)));
                        if !ok {
                            if dst_s == Some((si, 0))
                                && src_s.is_none_or(|(s, _)| s != si)
                                && tot_u64.is_some_and(|tot| tot >= u64::from(slot_sz))
                            {
                                slot_dead_at_block_exit[si] = true;
                            }
                            break;
                        }
                        let Some(tot) = tot_u64.and_then(|t| u32::try_from(t).ok()) else {
                            ok = false;
                            break;
                        };
                        if let Some((s, off)) = src_s
                            && s == si
                            && read_chunk_mask(off, tot).is_none_or(|m| (written & m) != m)
                        {
                            ok = false;
                            break;
                        }
                        if let Some((s, off)) = dst_s
                            && s == si
                        {
                            if let Some(m) = write_chunk_mask(off, tot) {
                                written |= m;
                                any_write = true;
                            } else {
                                ok = false;
                                break;
                            }
                        }
                    }
                }
                Opcode::Load => {
                    if let Some((s, off)) = val_slot[rec.a as usize]
                        && s == si
                    {
                        let lbytes = func
                            .types
                            .size_align(func.ty(v))
                            .and_then(|sa| u32::try_from(sa.size).ok());
                        let eff_off = off.checked_add(rec.aux);
                        if !ok
                            || eff_off
                                .zip(lbytes)
                                .and_then(|(eo, lb)| read_chunk_mask(eo, lb))
                                .is_none_or(|m| (written & m) != m)
                        {
                            ok = false;
                            break;
                        }
                    }
                }
                Opcode::Store => {
                    if let Some((s, off)) = val_slot[rec.a as usize]
                        && s == si
                    {
                        let sbytes = func
                            .types
                            .size_align(func.ty(ValueId(rec.b)))
                            .and_then(|sa| u32::try_from(sa.size).ok());
                        if !ok {
                            break;
                        }
                        if let Some(m) = off
                            .checked_add(rec.aux)
                            .zip(sbytes)
                            .and_then(|(eo, sb)| write_chunk_mask(eo, sb))
                        {
                            written |= m;
                            any_write = true;
                        } else {
                            ok = false;
                            break;
                        }
                    }
                }
                _ => {
                    let mut touched = false;
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < val_slot.len()
                            && val_slot[op.index()].is_some_and(|(s, _)| s == si)
                        {
                            touched = true;
                        }
                    });
                    if touched {
                        ok = false;
                        break;
                    }
                }
            }
        }
        if ok && any_write {
            slot_dead_at_block_exit[si] = true;
            slot_written_before_read[si] = true;
        }
    }

    // Wave 2: Precise loop-aware stack slot coloring!
    // Previously, any slot touching any `loop_depth > 0` block was forced to `[0, n_rpo]`,
    // exploding local stack frames to 500–1600B in functions with loops (like `dense::find_fwd_imp`).
    // Instead:
    // 1. A non-escaped slot strictly within one block (`slot_min == slot_max`) that is proven
    //    `slot_dead_at_block_exit` (overwritten before read, never live out) CANNOT carry a value
    //    across any loop back-edge — keep its exact `[ri, ri]` span so sibling arms/blocks share bytes!
    // 2. Any other non-escaped slot overlapping a loop back-edge `[rpo(header), rpo(back_pred)]`
    //    is widened ONLY to cover the overlapping loop span(s) (fixed point for nested loops),
    //    never to the entire `[0, n_rpo]` function.
    let mut rpo_pos = vec![usize::MAX; func.blocks.len()];
    for (ri, &bb) in rpo.iter().enumerate() {
        rpo_pos[bb.index()] = ri;
    }
    let mut back_spans: Vec<(usize, usize)> = Vec::new();
    for (ri, &bb) in rpo.iter().enumerate() {
        func.blocks[bb.index()].term.for_each_target(|t| {
            let ti = rpo_pos[t.block.index()];
            if ti <= ri {
                back_spans.push((ti, ri));
            }
        });
    }
    let slot_escaped = slot_addr_escaped.clone();
    if !back_spans.is_empty() {
        for si in 0..n_slots {
            if slot_escaped[si] || slot_min[si] == usize::MAX {
                continue;
            }
            if slot_min[si] == slot_max[si] && slot_written_before_read[si] {
                continue;
            }
            loop {
                let mut changed = false;
                for &(lo, hi) in &back_spans {
                    if slot_min[si] <= hi && lo <= slot_max[si] {
                        if lo < slot_min[si] {
                            slot_min[si] = lo;
                            changed = true;
                        }
                        if hi > slot_max[si] {
                            slot_max[si] = hi;
                            changed = true;
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
        }
    }

    // Pack live slots greedily into `[start_off, end_off)` intervals in `[0, frame_size)`.
    // Each placed slot records `(min_ri, max_ri, low_byte, high_byte)`.
    let mut placed: Vec<(usize, usize, u32, u32)> = Vec::new();
    let mut order: Vec<usize> = (0..n_slots)
        .filter(|&si| func.slots[si].size > 0)
        .collect();
    // Place larger / wider-span slots first for tightest packing.
    order.sort_by_key(|&si| {
        let span = if slot_escaped[si] || func.slots[si].is_indirect_ret || slot_min[si] == usize::MAX {
            n_rpo
        } else {
            slot_max[si] - slot_min[si]
        };
        (std::cmp::Reverse(span), std::cmp::Reverse(func.slots[si].size))
    });

    let mut max_local_slot_align = 8u32;
    for si in order {
        let slot = &func.slots[si];
        let align = slot.align.max(8);
        max_local_slot_align = max_local_slot_align.max(align);
        // Round `size` up to `align` so BOTH `cand` and `cand_end` are multiples of `align`,
        // ensuring downward `[rbp - cand_end]` (and `[rsp + top - cand_end]`) is `align`-aligned!
        let size = align_up(slot.size.max(8), align);
        let (s_min, s_max) = if slot_escaped[si]
            || slot.is_indirect_ret
            || slot_min[si] == usize::MAX
        {
            (0, n_rpo)
        } else {
            (slot_min[si], slot_max[si])
        };

        // Find lowest aligned byte offset `cand` that does not overlap any conflicting placed slot.
        let mut cand = 0u32;
        loop {
            cand = align_up(cand, align);
            let cand_end = cand + size;
            let mut conflict_end = None;
            for &(p_min, p_max, p_lo, p_hi) in &placed {
                let time_overlap = s_min <= p_max && p_min <= s_max;
                let space_overlap = cand < p_hi && p_lo < cand_end;
                if time_overlap && space_overlap {
                    conflict_end = Some(conflict_end.map_or(p_hi, |prev: u32| prev.max(p_hi)));
                }
            }
            if let Some(next) = conflict_end {
                cand = next;
            } else {
                placed.push((s_min, s_max, cand, cand_end));
                *local_frame_bytes = (*local_frame_bytes).max(cand_end);
                // Slot spans `[rbp - cand_end .. rbp - cand)`, so base pointer is `rbp - cand_end`.
                slot_offsets[si] = -(cand_end as i32);
                break;
            }
        }
    }

    // Zero-sized slots are skipped above; never leave them at `[rbp + 0]` (saved `%rbp`).
    let mut used_zst = false;
    let zst_off = -((*local_frame_bytes).max(8) as i32);
    for off in slot_offsets.iter_mut() {
        if *off == 0 {
            *off = zst_off;
            used_zst = true;
        }
    }
    if used_zst {
        *local_frame_bytes = (*local_frame_bytes).max(8);
    }
    (slot_addr_escaped, slot_dead_at_block_exit, max_local_slot_align)
}

/// Compute cross-block loop-resident `YMM`/`ZMM` vector slot pinning plans for functions
/// using AVX2/AVX-512. Pins up to 8 hot unescaped 32B/64B local slots (accumulators and
/// loop-invariant vector constants) into `ymm/zmm8..=15`, loading once in the loop
/// preheader and writing back once on loop exit edges!
pub(super) fn compute_loop_vec_plans(
    func: &Function,
    slot_offsets: &[i32],
    slot_escaped: &[bool],
    slot_dead_at_block_exit: &[bool],
) -> (
    Vec<LoopVecPlan>,
    HashMap<BlockId, usize>,
    HashMap<BlockId, usize>,
) {
    let mut plans: Vec<LoopVecPlan> = Vec::new();
    let mut block_to_plan: HashMap<BlockId, usize> = HashMap::default();
    let mut preheader_to_plan: HashMap<BlockId, usize> = HashMap::default();
    let n_slots = func.slots.len();
    if n_slots == 0 || func.blocks.len() > 1024 {
        return (plans, block_to_plan, preheader_to_plan);
    }

    let dom = kfrc_cfg_ir::ir::DomTree::build(func);
    let preds = func.predecessors();
    let mut def_block: Vec<BlockId> = vec![BlockId::NONE; func.insts.len()];
    for &p in &func.param_values {
        def_block[p.index()] = BlockId(0);
    }
    for (bi, b) in func.blocks.iter().enumerate() {
        let bb = BlockId(bi as u32);
        for &p in &b.params {
            def_block[p.index()] = bb;
        }
        for &v in &b.insts {
            if !func.inst(v).is_dead() {
                def_block[v.index()] = bb;
            }
        }
    }
    let mut val_slot: Vec<Option<(usize, u32)>> = vec![None; func.insts.len()];
    for &bb in &dom.rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        val_slot[v.index()] = Some((si, 0));
                    }
                }
                Opcode::Copy => {
                    val_slot[v.index()] = val_slot[rec.a as usize];
                }
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    val_slot[v.index()] = val_slot[rec.a as usize];
                }
                Opcode::FieldAddr => {
                    if let Some((si, off)) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some((si, off.saturating_add(rec.aux)));
                    }
                }
                _ => {}
            }
        }
    }

    let copy_bytes_wide = |rec: kfrc_cfg_ir::ir::InstRec| -> Option<u32> {
        let args = func.extra_slice(rec.a, rec.b);
        if args.len() < 3 {
            return None;
        }
        let cnt_v = ValueId(args[2]);
        let c_opt = match func.fact(cnt_v) {
            kfrc_cfg_ir::ir::ValueFact::Const(c) => Some(c),
            _ => {
                let cr = func.inst(cnt_v);
                if cr.op == Opcode::Const
                    && let ConstData::Scalar(c) = func.consts[cr.aux as usize]
                {
                    Some(c as u64)
                } else {
                    None
                }
            }
        };
        let total = c_opt.and_then(|c| c.checked_mul(u64::from(rec.aux)))?;
        if total == 32 || total == 64 {
            Some(total as u32)
        } else {
            None
        }
    };

    let block_clobbers_vec = |bb: BlockId| -> bool {
        let blk = &func.blocks[bb.index()];
        if matches!(blk.term, Terminator::Return(_)) {
            return true;
        }
        for &v in &blk.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Call
                | Opcode::CallIndirect
                | Opcode::InlineAsm
                | Opcode::Simd128
                | Opcode::FloatIntrinsic
                | Opcode::HeapAlloc
                | Opcode::HeapFree => return true,
                Opcode::BinOp | Opcode::UnaryOp | Opcode::Cast => {
                    if matches!(func.types.shape(func.ty(v)), TypeShape::Float { .. })
                        || ((rec.a as usize) < func.insts.len()
                            && matches!(
                                func.types.shape(func.ty(ValueId(rec.a))),
                                TypeShape::Float { .. }
                            ))
                    {
                        return true;
                    }
                }
                Opcode::CopyBytes => {
                    if copy_bytes_wide(rec).is_none() {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    };

    let norm_ro_addr = |mut addr: ValueId| -> (ValueId, i32) {
        let mut off: i32 = 0;
        for _ in 0..6 {
            if !addr.is_valid() || addr.index() >= func.insts.len() {
                break;
            }
            let r = func.inst(addr);
            match r.op {
                Opcode::Copy => addr = ValueId(r.a),
                Opcode::Cast
                    if matches!(
                        decode_cast(r.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    addr = ValueId(r.a);
                }
                Opcode::FieldAddr => {
                    if let Some(no) = off.checked_add(r.aux as i32) {
                        off = no;
                        addr = ValueId(r.a);
                    } else {
                        break;
                    }
                }
                _ => break,
            }
        }
        (addr, off)
    };

    // Visit deepest loops first so innermost hot loops get vector-register priority.
    let mut headers: Vec<BlockId> = dom
        .rpo
        .iter()
        .copied()
        .filter(|&bb| !func.blocks[bb.index()].is_cold && func.blocks[bb.index()].loop_depth > 0)
        .collect();
    headers.sort_by_key(|&bb| std::cmp::Reverse(func.blocks[bb.index()].loop_depth));

    let mut claimed_hot: HashSet<BlockId> = HashSet::default();
    for header in headers {
        if claimed_hot.contains(&header) || preheader_to_plan.contains_key(&header) {
            continue;
        }
        let h_pos = dom.rpo_pos[header.index()];
        let mut outside_preds = Vec::new();
        let mut back_preds = Vec::new();
        for &p in &preds[header.index()] {
            if dom.rpo_pos[p.index()] == u32::MAX {
                continue;
            }
            if dom.rpo_pos[p.index()] >= h_pos {
                back_preds.push(p);
            } else {
                outside_preds.push(p);
            }
        }
        if back_preds.is_empty() || outside_preds.len() != 1 {
            continue;
        }
        let preheader = outside_preds[0];
        let preheader_is_goto = matches!(
            func.blocks[preheader.index()].term,
            Terminator::Goto(t) if t.block == header
        );
        if !dom.dominates(preheader, header)
            || claimed_hot.contains(&preheader)
            || (preheader_is_goto && preheader_to_plan.contains_key(&preheader))
        {
            continue;
        }

        // Collect natural loop blocks.
        let mut loop_blocks: HashSet<BlockId> = HashSet::default();
        loop_blocks.insert(header);
        let mut work = back_preds.clone();
        let mut is_natural = true;
        while let Some(b) = work.pop() {
            if !dom.dominates(header, b) {
                is_natural = false;
                break;
            }
            if loop_blocks.insert(b) {
                for &p in &preds[b.index()] {
                    if dom.rpo_pos[p.index()] == u32::MAX {
                        continue;
                    }
                    if !loop_blocks.contains(&p) {
                        work.push(p);
                    }
                }
            }
        }
        if !is_natural {
            continue;
        }
        let non_cold: HashSet<BlockId> = loop_blocks
            .iter()
            .copied()
            .filter(|&b| !func.blocks[b.index()].is_cold)
            .collect();
        if non_cold.is_empty() || non_cold.len() > 192 || block_clobbers_vec(header) {
            continue;
        }

        // P0-1: Partition non-cold loop blocks into `core_blocks` (call/FP-free main scan backbone
        // able to reach `header` along a call-free backedge) vs `call_detour_blocks` (cold candidate
        // verification calls inside the loop!). Exit edges `core -> detour` flush dirty pinned YMMs,
        // and re-entry edges `detour -> core` reload all pinned YMMs & RO vectors!
        let call_free: HashSet<BlockId> = non_cold
            .iter()
            .copied()
            .filter(|&b| !block_clobbers_vec(b))
            .collect();
        // Forward BFS from `header` staying inside `call_free`.
        let mut fwd_reach: HashSet<BlockId> = HashSet::default();
        let mut fstack = vec![header];
        fwd_reach.insert(header);
        while let Some(b) = fstack.pop() {
            func.blocks[b.index()].term.for_each_target(|t| {
                if call_free.contains(&t.block) && fwd_reach.insert(t.block) {
                    fstack.push(t.block);
                }
            });
        }
        // Backward BFS from call-free backedge predecessors staying inside `fwd_reach`.
        let mut core_blocks: HashSet<BlockId> = HashSet::default();
        let mut bstack: Vec<BlockId> = back_preds
            .iter()
            .copied()
            .filter(|bp| fwd_reach.contains(bp))
            .collect();
        for &bp in &bstack {
            core_blocks.insert(bp);
        }
        while let Some(b) = bstack.pop() {
            if b == header {
                continue;
            }
            for &p in &preds[b.index()] {
                if fwd_reach.contains(&p) && core_blocks.insert(p) {
                    bstack.push(p);
                }
            }
        }
        let hot_blocks = core_blocks;
        if hot_blocks.is_empty()
            || !hot_blocks.contains(&header)
            || hot_blocks.len() > 128
            || hot_blocks
                .iter()
                .any(|b| claimed_hot.contains(b) || preheader_to_plan.contains_key(b))
        {
            continue;
        }

        // Check whether every memory write inside `hot_blocks` (which are already call-free)
        // targets strictly an unescaped local stack slot. When true, loop-invariant external
        // vector loads (e.g. `&self.masks` in `aho_corasick::SlimAVX2`) cannot be clobbered
        // inside `hot_blocks` (and any `detour -> core` re-entry reloads all `ro_loads`).
        let mut hot_writes_only_local_slots = true;
        'chk_hot_wr: for &hb in &hot_blocks {
            for &v in &func.blocks[hb.index()].insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Store => {
                        if !val_slot
                            .get(rec.a as usize)
                            .copied()
                            .flatten()
                            .is_some_and(|(si, _)| !slot_escaped[si])
                        {
                            hot_writes_only_local_slots = false;
                            break 'chk_hot_wr;
                        }
                    }
                    Opcode::CopyBytes => {
                        let args = func.extra_slice(rec.a, rec.b);
                        if !args
                            .first()
                            .and_then(|&d| val_slot.get(d as usize).copied().flatten())
                            .is_some_and(|(si, _)| !slot_escaped[si])
                        {
                            hot_writes_only_local_slots = false;
                            break 'chk_hot_wr;
                        }
                    }
                    Opcode::SimdWide => {
                        let (_, sop) = kfrc_cfg_ir::ir::decode_simd_wide(rec.aux);
                        if !sop.is_bitmask() {
                            let args = func.extra_slice(rec.a, rec.b);
                            if !args
                                .first()
                                .and_then(|&d| val_slot.get(d as usize).copied().flatten())
                                .is_some_and(|(si, _)| !slot_escaped[si])
                            {
                                hot_writes_only_local_slots = false;
                                break 'chk_hot_wr;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Collect per-`(slot_id, byte_off)` and RO loop-invariant vector access counts in `hot_blocks`.
        let mut bad_slot: HashSet<usize> = HashSet::default();
        let mut slot_info: HashMap<(usize, u32), (u32, bool, bool)> = HashMap::default(); // (count, is_512, written)
        let mut ro_info: HashMap<(ValueId, i32, bool), u32> = HashMap::default();

        // Any slot accessed via scalar Load/Store or partial offset anywhere in the loop
        // (including detours) cannot be pinned.
        for &lb in &loop_blocks {
            for &v in &func.blocks[lb.index()].insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Load => {
                        if let Some((si, _)) = val_slot[rec.a as usize] {
                            bad_slot.insert(si);
                        }
                    }
                    Opcode::Store => {
                        if let Some((si, _)) = val_slot[rec.a as usize] {
                            bad_slot.insert(si);
                        }
                        if let Some((si, _)) = val_slot[rec.b as usize] {
                            bad_slot.insert(si);
                        }
                    }
                    _ => {}
                }
            }
        }

        let is_zero_rodata = |base: ValueId, byte_off: i32, req_sz: usize| -> bool {
            if byte_off < 0 || func.data_objects.is_empty() {
                return false;
            }
            let r = func.inst(base);
            let sym_off: Option<(&str, i64)> = match r.op {
                Opcode::SymbolAddr => func
                    .symbols
                    .get(r.aux as usize)
                    .map(|s| (s.as_str(), i64::from(byte_off))),
                Opcode::Const => match func.consts.get(r.aux as usize) {
                    Some(&ConstData::SymbolAddress { symbol, addend }) => func
                        .symbols
                        .get(symbol.index())
                        .map(|s| (s.as_str(), addend.saturating_add(i64::from(byte_off)))),
                    _ => None,
                },
                _ => None,
            };
            let Some((sym, off_i64)) = sym_off else {
                return false;
            };
            if off_i64 < 0 {
                return false;
            }
            let off = off_i64 as usize;
            func.data_objects.iter().any(|o| {
                o.symbol == sym
                    && !o.writable
                    && !o.thread_local
                    && o.relocations.is_empty()
                    && off.checked_add(req_sz).is_some_and(|end| {
                        end <= o.bytes.len() && o.bytes[off..end].iter().all(|&b| b == 0)
                    })
            })
        };

        let mut try_record_ro = |hb: BlockId, addr: ValueId, is_512: bool| {
            let req_sz = if is_512 { 64u64 } else { 32u64 };
            let (base, byte_off) = norm_ro_addr(addr);
            if !base.is_valid()
                || base.index() >= def_block.len()
                || val_slot[base.index()].is_some()
                || byte_off < 0
            {
                return;
            }
            let db = def_block[base.index()];
            if db == BlockId::NONE || !dom.dominates(db, preheader) {
                return;
            }
            let is_frozen = func.ptr_access_alias(addr).is_frozen_or_const()
                || func.ptr_access_alias(base).is_frozen_or_const()
                || hot_writes_only_local_slots;
            if !is_frozen {
                return;
            }
            if is_zero_rodata(base, byte_off, req_sz as usize) {
                return;
            }
            // Prove dereferenceable at `preheader` (either executes in `header`, or `base` is
            // a dereferenceable `&T` param/ref or immutable `.rodata` symbol within bounds).
            let deref_ok = hb == header || {
                let br = func.inst(base);
                let end = (byte_off as u64).saturating_add(req_sz);
                match br.op {
                    Opcode::Param => {
                        let pi = br.aux as usize;
                        let deref = func.deref_args.get(pi).copied().unwrap_or(0);
                        end <= u64::from(deref)
                            || matches!(
                                func.types.shape(func.ty(base)),
                                TypeShape::Reference {
                                    pointee,
                                    mutability: kfrc_body::Mutability::Not
                                } if func.types.size_align(*pointee).is_some_and(|sa| end <= sa.size)
                            )
                    }
                    Opcode::SymbolAddr => func.symbols.get(br.aux as usize).is_some_and(|sym| {
                        func.data_objects.iter().any(|o| {
                            o.symbol == *sym
                                && !o.writable
                                && !o.thread_local
                                && end <= o.bytes.len() as u64
                        })
                    }),
                    _ => matches!(
                        func.types.shape(func.ty(base)),
                        TypeShape::Reference {
                            pointee,
                            mutability: kfrc_body::Mutability::Not
                        } if func.types.size_align(*pointee).is_some_and(|sa| end <= sa.size)
                    ),
                }
            };
            if deref_ok {
                *ro_info.entry((base, byte_off, is_512)).or_insert(0) += 1;
            }
        };

        for &hb in &hot_blocks {
            let blk = &func.blocks[hb.index()];
            for &v in &blk.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::SimdWide => {
                        let (is_512, sop) = kfrc_cfg_ir::ir::decode_simd_wide(rec.aux);
                        let args = func.extra_slice(rec.a, rec.b);
                        for (ai, &raw) in args.iter().enumerate() {
                            if sop.splat_bits().is_some() && ai > 0 {
                                continue;
                            }
                            let is_write = !sop.is_bitmask() && ai == 0;
                            if (raw as usize) < val_slot.len()
                                && let Some((si, off)) = val_slot[raw as usize]
                            {
                                let req_sz = if is_512 { 64 } else { 32 };
                                if off % req_sz != 0
                                    || slot_escaped[si]
                                    || slot_dead_at_block_exit[si]
                                    || off.saturating_add(req_sz) > func.slots[si].size
                                {
                                    bad_slot.insert(si);
                                } else {
                                    slot_info
                                        .entry((si, off))
                                        .and_modify(|e| {
                                            if e.1 != is_512 {
                                                bad_slot.insert(si);
                                            }
                                            e.0 += 1;
                                            e.2 |= is_write;
                                        })
                                        .or_insert((1, is_512, is_write));
                                }
                            } else if !is_write {
                                try_record_ro(hb, ValueId(raw), is_512);
                            }
                        }
                    }
                    Opcode::CopyBytes => {
                        let Some(total) = copy_bytes_wide(rec) else {
                            continue;
                        };
                        let is_512 = total == 64;
                        let args = func.extra_slice(rec.a, rec.b);
                        for (ai, &raw) in args.iter().take(2).enumerate() {
                            let is_write = ai == 0;
                            if (raw as usize) < val_slot.len()
                                && let Some((si, off)) = val_slot[raw as usize]
                            {
                                if off % total != 0
                                    || slot_escaped[si]
                                    || slot_dead_at_block_exit[si]
                                    || off.saturating_add(total) > func.slots[si].size
                                {
                                    bad_slot.insert(si);
                                } else {
                                    slot_info
                                        .entry((si, off))
                                        .and_modify(|e| {
                                            if e.1 != is_512 {
                                                bad_slot.insert(si);
                                            }
                                            e.0 += 1;
                                            e.2 |= is_write;
                                        })
                                        .or_insert((1, is_512, is_write));
                                }
                            } else if !is_write {
                                try_record_ro(hb, ValueId(raw), is_512);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        // Reject any slot where two recorded sub-offsets overlap (e.g. mixed 32B & 64B accesses).
        let slot_entries: Vec<((usize, u32), (u32, bool, bool))> = slot_info.into_iter().collect();
        for i in 0..slot_entries.len() {
            let ((si1, o1), (_, is512_1, _)) = slot_entries[i];
            let sz1 = if is512_1 { 64 } else { 32 };
            for &((si2, o2), (_, is512_2, _)) in &slot_entries[(i + 1)..] {
                if si1 == si2 {
                    let sz2 = if is512_2 { 64 } else { 32 };
                    if o1 < o2.saturating_add(sz2) && o2 < o1.saturating_add(sz1) {
                        bad_slot.insert(si1);
                    }
                }
            }
        }

        // Rank pinned candidates: prioritize written local accumulators first (saves both load & store
        // every iteration), then highest-frequency local slots and RO loop-invariant vectors!
        enum VecPinCand {
            Slot { si: usize, off: u32, is_512: bool, written: bool, score: u32 },
            Ro { base: ValueId, byte_off: i32, is_512: bool, score: u32 },
        }
        let mut cands: Vec<VecPinCand> = Vec::new();
        for ((si, off), (cnt, is_512, written)) in slot_entries {
            if !bad_slot.contains(&si) {
                let score = cnt.saturating_mul(if written { 4 } else { 2 });
                cands.push(VecPinCand::Slot { si, off, is_512, written, score });
            }
        }
        for ((base, byte_off, is_512), cnt) in ro_info {
            // Even a single RO vector read per iteration (`cnt >= 1`, e.g. needle mask or `self.masks[i]`)
            // saves a 32B/64B load every iteration of the scan loop!
            cands.push(VecPinCand::Ro {
                base,
                byte_off,
                is_512,
                score: cnt.saturating_mul(2),
            });
        }
        if cands.is_empty() {
            continue;
        }
        cands.sort_by_key(|c| match *c {
            VecPinCand::Slot { score, si, off, .. } => {
                (std::cmp::Reverse(score), 0u8, si as u64, off as i32)
            }
            VecPinCand::Ro { score, base, byte_off, .. } => {
                (std::cmp::Reverse(score), 1u8, base.0 as u64, byte_off)
            }
        });

        let mut pinned_slots: Vec<LoopVecSlot> = Vec::new();
        let mut ro_loads: Vec<LoopVecRoLoad> = Vec::new();
        let mut reg_mask = 0u16;
        // Wave 3: Expand `LoopVecPlan` pool from 8 (`ymm8..=15`) to 11 registers
        // (`ymm8..=15` + `ymm5..=7`), keeping `ymm0..1` scratch and `ymm2..4` (3 unpinned cache
        // regs > max 2 `avoid` operands) so `SlimAVX2<4>::find` holds all 8 bucket masks + nybble
        // mask + live accumulators in registers with zero spills!
        const PIN_REGS: [u8; 11] = [8, 9, 10, 11, 12, 13, 14, 15, 5, 6, 7];
        let mut pin_idx = 0usize;
        for cand in cands {
            if pin_idx >= PIN_REGS.len() {
                break;
            }
            let reg = PIN_REGS[pin_idx];
            match cand {
                VecPinCand::Slot { si, off, is_512, written, .. } => {
                    let so = slot_offsets[si].saturating_add(off as i32);
                    if pinned_slots.iter().any(|s| s.slot_offset == so) {
                        continue;
                    }
                    pinned_slots.push(LoopVecSlot {
                        slot_id: si,
                        slot_offset: so,
                        reg,
                        is_512,
                        written,
                    });
                    reg_mask |= 1u16 << reg;
                    pin_idx += 1;
                }
                VecPinCand::Ro { base, byte_off, is_512, .. } => {
                    ro_loads.push(LoopVecRoLoad {
                        base,
                        byte_off,
                        reg,
                        is_512,
                    });
                    reg_mask |= 1u16 << reg;
                    pin_idx += 1;
                }
            }
        }
        if pinned_slots.is_empty() && ro_loads.is_empty() {
            continue;
        }

        let has_written = pinned_slots.iter().any(|s| s.written);
        let pi = plans.len();
        for &hb in &hot_blocks {
            claimed_hot.insert(hb);
            block_to_plan.insert(hb, pi);
        }
        if preheader_is_goto {
            preheader_to_plan.insert(preheader, pi);
        }
        plans.push(LoopVecPlan {
            hot_blocks,
            slots: pinned_slots,
            ro_loads,
            reg_mask,
            has_written,
        });
    }

    (plans, block_to_plan, preheader_to_plan)
}

/// Collect stack slot indices written by any `< 16B` store (or `< 16B` CopyBytes) so 16-byte
/// `LoadXmm128` avoids store-to-load forwarding (STLF) stalls on narrow-written slots.
pub(super) fn compute_narrow_written_slots(func: &Function) -> HashSet<usize> {
    let mut narrow = HashSet::default();
    let mut val_slot: Vec<Option<usize>> = vec![None; func.insts.len()];
    let rpo = func.compute_rpo();
    for &bb in &rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => val_slot[v.index()] = Some(rec.aux as usize),
                Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr => {
                    val_slot[v.index()] = val_slot[rec.a as usize];
                }
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    val_slot[v.index()] = val_slot[rec.a as usize];
                }
                Opcode::Store => {
                    if let Some(si) = val_slot[rec.a as usize] {
                        let sz = func
                            .types
                            .size_align(func.ty(ValueId(rec.b)))
                            .map_or(8, |sa| sa.size);
                        if sz > 0 && sz < 16 {
                            narrow.insert(si);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    narrow
}

/// Cross-block loop-resident 128-bit `XMM` register pinning for `Opcode::Simd128` hot loops.
///
/// Pins up to 8 hot 128-bit values (loop-carried 16B `BlockParam`s, 16B local `StackSlot`s,
/// and loop-invariant 16B vectors like `memchr` needles / `crc32fast` folding constants /
/// `hashbrown` control splats) into `xmm8..=xmm15` across loop iterations!
pub(super) fn compute_loop_xmm_plans(
    func: &Function,
    slot_offsets: &[i32],
    slot_escaped: &[bool],
    slot_dead_at_block_exit: &[bool],
    claimed_by_vec: &HashMap<BlockId, usize>,
) -> (
    Vec<LoopXmmPlan>,
    HashMap<BlockId, usize>,
    HashMap<BlockId, usize>,
) {
    let mut plans: Vec<LoopXmmPlan> = Vec::new();
    let mut block_to_plan: HashMap<BlockId, usize> = HashMap::default();
    let mut preheader_to_plan: HashMap<BlockId, usize> = HashMap::default();
    if func.blocks.len() > 256 {
        return (plans, block_to_plan, preheader_to_plan);
    }

    let dom = kfrc_cfg_ir::ir::DomTree::build(func);
    let preds = func.predecessors();

    // Map values to their defining block and local `(slot_id, const_byte_off)`.
    let mut def_block: Vec<BlockId> = vec![BlockId::NONE; func.insts.len()];
    for &pv in &func.param_values {
        def_block[pv.index()] = BlockId(0);
    }
    let mut val_slot: Vec<Option<(usize, u32)>> = vec![None; func.insts.len()];
    for &bb in &dom.rpo {
        for &bp in &func.blocks[bb.index()].params {
            def_block[bp.index()] = bb;
        }
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            def_block[v.index()] = bb;
            match rec.op {
                Opcode::SlotAddr => {
                    let si = rec.aux as usize;
                    if si < func.slots.len() {
                        val_slot[v.index()] = Some((si, 0));
                    }
                }
                Opcode::Copy => val_slot[v.index()] = val_slot[rec.a as usize],
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    val_slot[v.index()] = val_slot[rec.a as usize];
                }
                Opcode::FieldAddr => {
                    if let Some((si, off)) = val_slot[rec.a as usize]
                        && let Some(no) = off.checked_add(rec.aux)
                    {
                        val_slot[v.index()] = Some((si, no));
                    }
                }
                _ => {}
            }
        }
    }

    let mut headers: Vec<BlockId> = dom.rpo.clone();
    headers.sort_by_key(|&bb| std::cmp::Reverse(func.blocks[bb.index()].loop_depth));
    let mut claimed_hot: HashSet<BlockId> = claimed_by_vec.keys().copied().collect();

    for header in headers {
        if func.blocks[header.index()].loop_depth == 0
            || func.blocks[header.index()].is_cold
            || claimed_hot.contains(&header)
            || preheader_to_plan.contains_key(&header)
        {
            continue;
        }
        let h_pos = dom.rpo_pos[header.index()];
        let mut outside_preds = Vec::new();
        let mut back_preds = Vec::new();
        for &p in &preds[header.index()] {
            if dom.rpo_pos[p.index()] == u32::MAX {
                continue;
            }
            if dom.rpo_pos[p.index()] >= h_pos {
                back_preds.push(p);
            } else {
                outside_preds.push(p);
            }
        }
        if back_preds.is_empty() || outside_preds.len() != 1 {
            continue;
        }
        let preheader = outside_preds[0];
        if !dom.dominates(preheader, header)
            || claimed_hot.contains(&preheader)
            || preheader_to_plan.contains_key(&preheader)
            || !matches!(
                func.blocks[preheader.index()].term,
                Terminator::Goto(t) if t.block == header
            )
        {
            continue;
        }

        let mut loop_blocks: HashSet<BlockId> = HashSet::default();
        loop_blocks.insert(header);
        let mut work = back_preds.clone();
        let mut is_natural = true;
        while let Some(b) = work.pop() {
            if !dom.dominates(header, b) {
                is_natural = false;
                break;
            }
            if loop_blocks.insert(b) {
                for &p in &preds[b.index()] {
                    if dom.rpo_pos[p.index()] == u32::MAX {
                        continue;
                    }
                    if !loop_blocks.contains(&p) {
                        work.push(p);
                    }
                }
            }
        }
        if !is_natural {
            continue;
        }
        let hot_blocks: HashSet<BlockId> = loop_blocks
            .into_iter()
            .filter(|&b| !func.blocks[b.index()].is_cold)
            .collect();
        if hot_blocks.is_empty()
            || hot_blocks.len() > 32
            || hot_blocks
                .iter()
                .any(|b| claimed_hot.contains(b) || preheader_to_plan.contains_key(b))
        {
            continue;
        }

        let mut loop_ok = true;
        let mut has_simd = false;
        let mut bad_slot: HashSet<usize> = HashSet::default();
        let mut slot_info: HashMap<usize, (u32, bool)> = HashMap::default(); // (count, written)
        let mut inv_use_counts: HashMap<ValueId, u32> = HashMap::default();
        let mut inv_raw_aliases: HashMap<ValueId, Vec<ValueId>> = HashMap::default();

        // Trace back through 16B `Copy`/`Cast(Transmute)` to find root 16B loop-invariant values.
        let root_16b = |mut v: ValueId| -> ValueId {
            for _ in 0..4 {
                if !v.is_valid() || v.index() >= func.insts.len() {
                    break;
                }
                let r = func.inst(v);
                if r.op == Opcode::Copy
                    || (r.op == Opcode::Cast
                        && matches!(
                            decode_cast(r.aux),
                            CastKind::PtrToPtr | CastKind::Transmute
                        ))
                {
                    let prev = ValueId(r.a);
                    if func
                        .types
                        .size_align(func.ty(prev))
                        .is_some_and(|sa| sa.size == 16)
                    {
                        v = prev;
                        continue;
                    }
                }
                break;
            }
            v
        };

        for &hb in &hot_blocks {
            let blk = &func.blocks[hb.index()];
            if matches!(blk.term, Terminator::Return(_)) {
                loop_ok = false;
                break;
            }
            for &v in &blk.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Call
                    | Opcode::CallIndirect
                    | Opcode::InlineAsm
                    | Opcode::SimdWide
                    | Opcode::FloatIntrinsic
                    | Opcode::HeapAlloc
                    | Opcode::HeapFree => {
                        loop_ok = false;
                        break;
                    }
                    Opcode::BinOp | Opcode::UnaryOp | Opcode::Cast => {
                        if matches!(
                            func.types.shape(func.ty(v)),
                            TypeShape::Float { .. }
                        ) || ((rec.a as usize) < func.insts.len()
                            && matches!(
                                func.types.shape(func.ty(ValueId(rec.a))),
                                TypeShape::Float { .. }
                            ))
                        {
                            loop_ok = false;
                            break;
                        }
                    }
                    Opcode::CopyBytes => {
                        // Any CopyBytes inside a Simd128 loop may use xmm2 or call memcpy;
                        // reject if it touches a candidate slot or could call memcpy.
                        let args = func.extra_slice(rec.a, rec.b);
                        let const_bytes = if args.len() >= 3 {
                            let cnt_v = ValueId(args[2]);
                            let cr = func.inst(cnt_v);
                            if cr.op == Opcode::Const
                                && let ConstData::Scalar(c) = func.consts[cr.aux as usize]
                            {
                                (c as u64).checked_mul(u64::from(rec.aux))
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if !const_bytes.is_some_and(|b| b <= 64) {
                            loop_ok = false;
                            break;
                        }
                        for &raw in args.iter().take(2) {
                            if (raw as usize) < val_slot.len()
                                && let Some((si, _)) = val_slot[raw as usize]
                            {
                                bad_slot.insert(si);
                            }
                        }
                    }
                    Opcode::Simd128 => {
                        has_simd = true;
                        let sop = decode_simd128(rec.aux);
                        let ops = func.extra_slice(rec.a, rec.b);
                        for (oi, &raw) in ops.iter().enumerate() {
                            if (oi == 0 && sop.splat_bits().is_some())
                                || (oi == 1 && sop.is_shift_i32())
                            {
                                continue;
                            }
                            let raw_v = ValueId(raw);
                            let rv = root_16b(raw_v);
                            let dbb = def_block[rv.index()];
                            if dbb.is_valid()
                                && !hot_blocks.contains(&dbb)
                                && dom.dominates(dbb, preheader)
                                && func
                                    .types
                                    .size_align(func.ty(rv))
                                    .is_some_and(|sa| sa.size == 16)
                            {
                                *inv_use_counts.entry(rv).or_insert(0) += 1;
                                if raw_v != rv {
                                    let entry = inv_raw_aliases.entry(rv).or_default();
                                    if !entry.contains(&raw_v) {
                                        entry.push(raw_v);
                                    }
                                }
                            }
                        }
                    }
                    Opcode::Load => {
                        let sz = func.types.size_align(func.ty(v)).map_or(8, |sa| sa.size);
                        if let Some((si, off)) = val_slot[rec.a as usize] {
                            let total_off = off.saturating_add(rec.aux);
                            if sz == 16
                                && total_off == 0
                                && !slot_escaped[si]
                                && !slot_dead_at_block_exit[si]
                                && func.slots[si].size == 16
                            {
                                slot_info
                                    .entry(si)
                                    .and_modify(|e| e.0 += 1)
                                    .or_insert((1, false));
                            } else {
                                bad_slot.insert(si);
                            }
                        }
                    }
                    Opcode::Store => {
                        let val_v = ValueId(rec.b);
                        let sz = func.types.size_align(func.ty(val_v)).map_or(8, |sa| sa.size);
                        if let Some((si, _)) = val_slot[val_v.index()] {
                            bad_slot.insert(si);
                        }
                        if let Some((si, off)) = val_slot[rec.a as usize] {
                            let total_off = off.saturating_add(rec.aux);
                            if sz == 16
                                && total_off == 0
                                && !slot_escaped[si]
                                && !slot_dead_at_block_exit[si]
                                && func.slots[si].size == 16
                            {
                                slot_info
                                    .entry(si)
                                    .and_modify(|e| {
                                        e.0 += 1;
                                        e.1 = true;
                                    })
                                    .or_insert((1, true));
                            } else {
                                bad_slot.insert(si);
                            }
                        }
                        if sz == 16 {
                            let rv = root_16b(val_v);
                            let dbb = def_block[rv.index()];
                            if dbb.is_valid()
                                && !hot_blocks.contains(&dbb)
                                && dom.dominates(dbb, preheader)
                            {
                                *inv_use_counts.entry(rv).or_insert(0) += 1;
                                if val_v != rv {
                                    let entry = inv_raw_aliases.entry(rv).or_default();
                                    if !entry.contains(&val_v) {
                                        entry.push(val_v);
                                    }
                                }
                            }
                        }
                    }
                    _ => {
                        func.for_each_operand(v, |op| {
                            if op.is_valid()
                                && op.index() < val_slot.len()
                                && let Some((si, _)) = val_slot[op.index()]
                            {
                                bad_slot.insert(si);
                            }
                        });
                    }
                }
            }
            if !loop_ok {
                break;
            }
        }
        if !loop_ok || !has_simd {
            continue;
        }

        // Identify pinnable 16-byte loop-carried `BlockParam`s on `header` whose EVERY use
        // inside `hot_blocks` is XMM-compatible (`Simd128`, 16B `Store`, 16B `Copy`/`Transmute`,
        // or backedge arg to `header`).
        let mut bp_cands: Vec<(ValueId, bool)> = Vec::new();
        for &bp in &func.blocks[header.index()].params {
            if !func
                .types
                .size_align(func.ty(bp))
                .is_some_and(|sa| sa.size == 16)
            {
                continue;
            }
            // Collect `bp` and any 16B `Copy`/`Cast(Transmute)` aliases inside `hot_blocks`.
            let mut family: HashSet<ValueId> = HashSet::default();
            family.insert(bp);
            for _ in 0..3 {
                let mut added = false;
                for &hb in &hot_blocks {
                    for &v in &func.blocks[hb.index()].insts {
                        let r = func.inst(v);
                        if r.is_dead() || family.contains(&v) {
                            continue;
                        }
                        if (r.op == Opcode::Copy
                            || (r.op == Opcode::Cast
                                && matches!(
                                    decode_cast(r.aux),
                                    CastKind::PtrToPtr | CastKind::Transmute
                                )))
                            && family.contains(&ValueId(r.a))
                            && func
                                .types
                                .size_align(func.ty(v))
                                .is_some_and(|sa| sa.size == 16)
                        {
                            family.insert(v);
                            added = true;
                        }
                    }
                }
                if !added {
                    break;
                }
            }
            let mut ok_bp = true;
            let mut used_in_simd = false;
            let mut used_outside = false;
            for &bb in &dom.rpo {
                let in_hot = hot_blocks.contains(&bb);
                let blk = &func.blocks[bb.index()];
                for &v in &blk.insts {
                    let r = func.inst(v);
                    if r.is_dead() {
                        continue;
                    }
                    let mut uses_fam = false;
                    func.for_each_operand(v, |op| {
                        if family.contains(&op) {
                            uses_fam = true;
                        }
                    });
                    if !uses_fam {
                        continue;
                    }
                    if !in_hot {
                        if family.contains(&bp) {
                            used_outside = true;
                        }
                        // Non-bp alias from inside hot_blocks used outside: reject to keep unpack clean.
                        let mut uses_alias_only = false;
                        func.for_each_operand(v, |op| {
                            if op != bp && family.contains(&op) {
                                uses_alias_only = true;
                            }
                        });
                        if uses_alias_only {
                            ok_bp = false;
                        }
                        continue;
                    }
                    match r.op {
                        Opcode::Simd128 => {
                            let sop = decode_simd128(r.aux);
                            let ops = func.extra_slice(r.a, r.b);
                            for (oi, &raw) in ops.iter().enumerate() {
                                if family.contains(&ValueId(raw)) {
                                    if (oi == 0 && sop.splat_bits().is_some())
                                        || (oi == 1 && sop.is_shift_i32())
                                    {
                                        ok_bp = false;
                                    } else {
                                        used_in_simd = true;
                                    }
                                }
                            }
                        }
                        Opcode::Store if family.contains(&ValueId(r.b)) && !family.contains(&ValueId(r.a)) => {
                            used_in_simd = true;
                        }
                        Opcode::Copy | Opcode::Cast if family.contains(&v) => {}
                        _ => {
                            ok_bp = false;
                        }
                    }
                }
                match &blk.term {
                    Terminator::Return(Some(rv)) if family.contains(rv) => {
                        if in_hot || *rv != bp {
                            ok_bp = false;
                        } else {
                            used_outside = true;
                        }
                    }
                    Terminator::Branch { cond, .. } if family.contains(cond) => ok_bp = false,
                    Terminator::Switch { discriminant, .. } if family.contains(discriminant) => {
                        ok_bp = false
                    }
                    _ => {}
                }
                blk.term.for_each_target(|t| {
                    let args = func.edge_arg_slice(t.args);
                    for (ai, &a) in args.iter().enumerate() {
                        if !family.contains(&a) {
                            continue;
                        }
                        if in_hot && t.block == header {
                            // Passing to a header param (must also be 16B).
                            let dst_p = func.blocks[header.index()].params[ai];
                            if !func
                                .types
                                .size_align(func.ty(dst_p))
                                .is_some_and(|sa| sa.size == 16)
                            {
                                ok_bp = false;
                            }
                        } else if !in_hot && a == bp {
                            used_outside = true;
                        } else if in_hot && !hot_blocks.contains(&t.block) && a == bp {
                            used_outside = true;
                        } else {
                            ok_bp = false;
                        }
                    }
                });
            }
            if ok_bp && used_in_simd {
                bp_cands.push((bp, used_outside));
            }
        }

        // Allocate pinned registers from `xmm8..=xmm15` (max 8):
        // Priority: 1) loop-carried 16B BlockParams, 2) 16B StackSlots, 3) loop-invariant 16B values.
        let mut next_reg = 8u8;
        let mut reg_mask = 0u16;
        let mut pinned_bps: Vec<LoopXmmBp> = Vec::new();
        for (bp, used_outside) in bp_cands {
            if next_reg >= 16 {
                break;
            }
            pinned_bps.push(LoopXmmBp {
                bp,
                reg: next_reg,
                used_outside,
            });
            reg_mask |= 1u16 << next_reg;
            next_reg += 1;
        }

        let mut slot_cands: Vec<(usize, u32, bool)> = slot_info
            .into_iter()
            .filter(|(si, _)| !bad_slot.contains(si))
            .map(|(si, (cnt, written))| (si, cnt, written))
            .collect();
        slot_cands.sort_by_key(|&(si, cnt, _)| (std::cmp::Reverse(cnt), si));
        let mut pinned_slots: Vec<LoopXmmSlot> = Vec::new();
        for (si, _, written) in slot_cands {
            if next_reg >= 16 {
                break;
            }
            let so = slot_offsets[si];
            if pinned_slots.iter().any(|s| s.slot_offset == so) {
                continue;
            }
            pinned_slots.push(LoopXmmSlot {
                slot_id: si,
                slot_offset: so,
                reg: next_reg,
                written,
            });
            reg_mask |= 1u16 << next_reg;
            next_reg += 1;
        }

        let mut inv_cands: Vec<(ValueId, u32)> = inv_use_counts.into_iter().collect();
        inv_cands.sort_by_key(|&(v, cnt)| (std::cmp::Reverse(cnt), v.0));
        let mut pinned_invs: Vec<(ValueId, u8)> = Vec::new();
        let mut pinned_inv_aliases: Vec<(ValueId, u8)> = Vec::new();
        for (iv, _) in inv_cands {
            if next_reg >= 16 {
                break;
            }
            pinned_invs.push((iv, next_reg));
            if let Some(aliases) = inv_raw_aliases.get(&iv) {
                for &al in aliases {
                    pinned_inv_aliases.push((al, next_reg));
                }
            }
            reg_mask |= 1u16 << next_reg;
            next_reg += 1;
        }

        if pinned_bps.is_empty() && pinned_slots.is_empty() && pinned_invs.is_empty() {
            continue;
        }

        let needs_exit_wb = pinned_slots.iter().any(|s| s.written)
            || pinned_bps.iter().any(|b| b.used_outside);
        let pi = plans.len();
        for &hb in &hot_blocks {
            claimed_hot.insert(hb);
            block_to_plan.insert(hb, pi);
        }
        preheader_to_plan.insert(preheader, pi);
        plans.push(LoopXmmPlan {
            header,
            hot_blocks,
            inv_vals: pinned_invs,
            inv_aliases: pinned_inv_aliases,
            bp_vals: pinned_bps,
            slots: pinned_slots,
            reg_mask,
            needs_exit_wb,
        });
    }

    (plans, block_to_plan, preheader_to_plan)
}

/// Merge identical terminating tail blocks (bare `Trap`, identical `Ret`, identical `TailCallDirect`,
/// or identical cold panic blocks) into one canonical block!
pub(super) fn merge_identical_tail_blocks(mfunc: &mut MFunc) {
    if mfunc.blocks.len() < 2 {
        return;
    }
    let mut remap: HashMap<u32, u32> = HashMap::default();
    let mut seen: Vec<(u32, usize)> = Vec::new();
    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        if bi == 0 {
            continue;
        }
        let prev_falls_through = !matches!(
            mfunc.blocks[bi - 1].insts.last(),
            Some(
                MInst::Jmp { .. }
                    | MInst::Ret { .. }
                    | MInst::Trap
                    | MInst::TailCallDirect { .. }
                    | MInst::JumpTable { .. }
            )
        );
        if prev_falls_through {
            continue;
        }
        let is_self_contained_tail = matches!(
            blk.insts.last(),
            Some(MInst::Trap | MInst::Ret { .. } | MInst::TailCallDirect { .. } | MInst::Jmp { .. })
        );
        if !is_self_contained_tail || blk.insts.is_empty() || blk.insts.len() > 8 {
            continue;
        }
        if let Some(&(canon_lbl, _)) = seen
            .iter()
            .find(|&&(_, prev_bi)| mfunc.blocks[prev_bi].insts == blk.insts)
        {
            if blk.label != canon_lbl {
                remap.insert(blk.label, canon_lbl);
            }
        } else {
            seen.push((blk.label, bi));
        }
    }
    if remap.is_empty() {
        return;
    }
    for blk in &mut mfunc.blocks {
        for inst in &mut blk.insts {
            match inst {
                MInst::Jmp { target } | MInst::Jcc { target, .. } => {
                    if let Some(&c) = remap.get(target) {
                        *target = c;
                    }
                }
                MInst::JumpTable { targets, .. } => {
                    for t in targets.iter_mut() {
                        if let Some(&c) = remap.get(t) {
                            *t = c;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    mfunc.blocks.retain(|b| !remap.contains_key(&b.label));
}

/// Fast 2-pass post-ISel dead virtual register elimination:
/// strips every `MovImm`, `Mov`, `Alu*`, `SetCc`, `Lea`, `LeaSymbol`, `SlotAddr`, `Unary*`
/// whose destination `VReg` is never read (e.g., constants folded into `AluRI`/`CmpRI`
/// or `Assume` predicates). Iterates up to 3 sweeps to catch cascading dead chains.
pub(super) fn eliminate_dead_vreg_defs(mfunc: &mut MFunc) {
    let n = mfunc.vreg_count as usize;
    if n == 0 {
        return;
    }
    let mut used = vec![false; n];
    for _ in 0..3 {
        used.fill(false);
        for blk in &mfunc.blocks {
            for inst in &blk.insts {
                mark_read_vregs(inst, &mut used);
            }
        }
        let mut removed_any = false;
        for blk in &mut mfunc.blocks {
            let before = blk.insts.len();
            blk.insts.retain(|inst| match pure_def_vreg(inst) {
                Some(vr) => used[vr.0 as usize],
                None => true,
            });
            if blk.insts.len() < before {
                removed_any = true;
            }
        }
        if !removed_any {
            break;
        }
    }
}

pub(super) fn pure_def_vreg(inst: &MInst) -> Option<VReg> {
    let dst = match inst {
        MInst::MovImm { dst, .. }
        | MInst::Mov { dst, .. }
        | MInst::Mov32 { dst, .. }
        | MInst::AluRR { dst, .. }
        | MInst::AluRI { dst, .. }
        | MInst::UnaryNeg { dst, .. }
        | MInst::UnaryNot { dst, .. }
        | MInst::BitOp { dst, .. }
        | MInst::Bswap { dst, .. }
        | MInst::RotateImm { dst, .. }
        | MInst::RotateCl { dst, .. }
        | MInst::ShrdImm { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::CMov { dst, .. }
        | MInst::Lea { dst, .. }
        | MInst::LeaSymbol { dst, .. }
        | MInst::SlotAddr { dst, .. }
        | MInst::MovFromXmm { dst, .. }
        | MInst::MovHiFromXmm { dst, .. } => *dst,
        _ => return None,
    };
    match dst {
        Reg::Virt(v) => Some(v),
        Reg::Phys(_) => None,
    }
}

pub(super) fn mark_read_vregs(inst: &MInst, used: &mut [bool]) {
    inst.for_each_use_reg(|r| {
        if let Reg::Virt(v) = r
            && (v.0 as usize) < used.len()
        {
            used[v.0 as usize] = true;
        }
    });
}

