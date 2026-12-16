//! Validate cross-block storage conflicts before CFG cleanup, then derive
//! exact single-block intervals after instruction scheduling.
use kfrc_body::CastKind;
use kfrc_cfg_ir::ir::{Function, InstRec, Opcode, SlotId, Terminator, ValueId, decode_cast};

#[derive(Clone, Copy)]
struct Marker {
    id: ValueId,
    block: u32,
    pos: u32,
    slot: usize,
    live: bool,
}

fn markers(func: &Function) -> Vec<Marker> {
    let mut list = Vec::new();
    if func.slots.is_empty() {
        return list;
    }
    for (block, blk) in func.blocks.iter().enumerate() {
        for (pos, &id) in blk.insts.iter().enumerate() {
            let r = func.inst(id);
            if !r.is_dead() && matches!(r.op, Opcode::StorageLive | Opcode::StorageDead) {
                list.push(Marker {
                    id,
                    block: block as u32,
                    pos: pos as u32,
                    slot: r.aux as usize,
                    live: r.op == Opcode::StorageLive,
                });
            }
        }
    }
    list
}

fn eligible(func: &Function, si: usize) -> bool {
    !func.slots[si].is_indirect_ret && !func.is_slot_retired(SlotId(si as u32))
}

#[derive(Clone, Default)]
struct Span {
    live: Option<(u32, u32)>,
    dead: Option<(u32, u32)>,
    invalid: bool,
}

impl Span {
    fn record(&mut self, marker: &Marker) {
        let end = if marker.live {
            &mut self.live
        } else {
            &mut self.dead
        };
        self.invalid |= end.replace((marker.block, marker.pos)).is_some();
    }

    fn same_block(&self) -> Option<(u32, u32, u32)> {
        let (lb, start) = self.live?;
        let (db, end) = self.dead?;
        (!self.invalid && lb == db).then_some((lb, start, end))
    }
}

/// Cross-block liveness only considers reachable markers. Early cleanup
/// also sees unreachable duplicates: they still prevent a unique pair.
pub(crate) fn prepare_storage(func: &mut Function) {
    func.slot_liveness_verified.clear();
    func.slot_conflict_bits.clear();
    let list = markers(func);
    if list.is_empty() {
        return;
    }
    cross_block(func, &list);
    let mut spans = vec![Span::default(); func.slots.len()];
    for m in &list {
        if let Some(span) = spans.get_mut(m.slot) {
            span.record(m);
        }
    }
    for m in list {
        if spans.get(m.slot).and_then(Span::same_block).is_none() || !eligible(func, m.slot) {
            func.inst_mut(m.id).mark_dead();
        }
    }
}

fn pointer_cast(rec: InstRec) -> bool {
    rec.op == Opcode::Cast
        && matches!(
            decode_cast(rec.aux),
            CastKind::PtrToPtr | CastKind::Transmute
        )
}

fn derived(rec: InstRec) -> bool {
    matches!(rec.op, Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr) || pointer_cast(rec)
}

/// Cross-block analysis permits indexed addresses and call arguments while
/// the allocation is live. The final single-block proof rejects both.
fn escapes<const CROSS_BLOCK: bool>(
    func: &Function,
    v: ValueId,
    r: InstRec,
    mut mark: impl FnMut(ValueId),
) {
    match r.op {
        Opcode::SlotAddr
        | Opcode::Copy
        | Opcode::FieldAddr
        | Opcode::Load
        | Opcode::StorageLive
        | Opcode::StorageDead => {}
        Opcode::Cast if pointer_cast(r) => {}
        Opcode::Store => mark(ValueId(r.b)),
        Opcode::CopyBytes => {
            for &op in func.extra_slice(r.a, r.b).iter().skip(2) {
                mark(ValueId(op));
            }
        }
        Opcode::IndexAddr | Opcode::Call if CROSS_BLOCK => {}
        Opcode::CallIndirect if CROSS_BLOCK => {
            if let Some(&callee) = func.extra_slice(r.a, r.b).first() {
                mark(ValueId(callee));
            }
        }
        _ => func.for_each_operand(v, mark),
    }
}

fn transfer(slot: usize, live: bool, cand: &[bool], cur: &mut [u64]) -> Option<usize> {
    if cand.get(slot) != Some(&true) {
        return None;
    }
    let bit = 1 << (slot % 64);
    if live {
        cur[slot / 64] |= bit;
        Some(slot)
    } else {
        cur[slot / 64] &= !bit;
        None
    }
}

/// Extract verified cross-block, call-aware slot conflict bit-matrix from MIR
/// `StorageLive`/`StorageDead` markers via forward may-be-live CFG dataflow (Wave 1.1).
///
/// Soundness invariants (fail-closed to conservatively unbounded on any violation):
/// 1. Candidate slots must be live, non-`is_indirect_ret`, and have >= 1 reachable
///    `StorageLive` and >= 1 reachable `StorageDead`.
/// 2. Pointer provenance is traced through `SlotAddr`, `Copy`, `FieldAddr`, `IndexAddr`,
///    `Cast(PtrToPtr | Transmute)`, and `BlockParam` joins; merging distinct slots or
///    non-slot pointers disqualifies the slot.
/// 3. Storing a slot pointer as a value, returning it, passing it to `InlineAsm`, `PtrToInt`,
///    pointer comparisons, or unknown opcodes disqualifies the slot. Direct `Call` /
///    `CallIndirect` arguments (`sret`, `&T`, `&mut T`) ARE permitted because `StorageDead`
///    terminates allocation lifetime in Rust operational semantics.
/// 4. Every memory/call access (`Load`, `Store`, `CopyBytes`, `Call`, `CallIndirect`) to a
///    candidate slot MUST observe the slot as live in the forward may-be-live state; any
///    access outside `[StorageLive, StorageDead]` immediately disqualifies the slot.
fn cross_block(func: &mut Function, list: &[Marker]) {
    let n_slots = func.slots.len();
    if n_slots > 512
        || func.blocks.len() > 2048
        || kfrc_cfg_ir::PassEnv::get().is_disabled("cross_block_slot_color")
    {
        return;
    }

    let rpo = func.compute_rpo();
    let n_blocks = func.blocks.len();
    let mut reachable = vec![false; n_blocks];
    for &bb in &rpo {
        reachable[bb.index()] = true;
    }

    let mut events = vec![0u8; n_slots];
    for m in list {
        if reachable[m.block as usize]
            && let Some(flags) = events.get_mut(m.slot)
        {
            *flags |= if m.live { 1 } else { 2 };
        }
    }
    let mut cand: Vec<_> = events
        .iter()
        .enumerate()
        .map(|(i, &flags)| flags == 3 && eligible(func, i))
        .collect();
    if !cand.iter().any(|&c| c) {
        return;
    }

    // Trace slot provenance through address ops and BlockParam joins (bounded fixpoint).
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Prov {
        None,
        Slot(usize),
        Mixed,
    }
    let mut prov = vec![Prov::None; func.num_insts()];
    for _round in 0..8 {
        let mut changed = false;
        for &bb in &rpo {
            let blk = &func.blocks[bb.index()];
            for &v in &blk.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                let next = match rec.op {
                    Opcode::SlotAddr => {
                        let si = rec.aux as usize;
                        if si < n_slots {
                            Prov::Slot(si)
                        } else {
                            Prov::None
                        }
                    }
                    _ if derived(rec) => prov[rec.a as usize],
                    _ => continue,
                };
                if next != prov[v.index()] {
                    prov[v.index()] = next;
                    changed = true;
                }
            }
            blk.term.for_each_target(|t| {
                let dst_params = &func.blocks[t.block.index()].params;
                let args = func.edge_arg_slice(t.args);
                for (&arg, &param) in args.iter().zip(dst_params.iter()) {
                    if !arg.is_valid()
                        || arg.index() >= prov.len()
                        || !param.is_valid()
                        || param.index() >= prov.len()
                    {
                        continue;
                    }
                    let ap = prov[arg.index()];
                    let pp = prov[param.index()];
                    let merged = match (pp, ap) {
                        (Prov::Mixed, _) | (_, Prov::Mixed) => Prov::Mixed,
                        (Prov::None, x) => x,
                        (x, Prov::None) => x,
                        (Prov::Slot(a), Prov::Slot(b)) if a == b => Prov::Slot(a),
                        (Prov::Slot(a), Prov::Slot(b)) => {
                            cand[a] = false;
                            cand[b] = false;
                            Prov::Mixed
                        }
                    };
                    if merged != pp {
                        prov[param.index()] = merged;
                        changed = true;
                    }
                }
            });
        }
        if !changed {
            break;
        }
    }

    // If a BlockParam receives a slot pointer from one predecessor and a non-slot pointer from
    // another, conservatively disqualify that slot.
    for &bb in &rpo {
        func.blocks[bb.index()].term.for_each_target(|t| {
            let dst_params = &func.blocks[t.block.index()].params;
            let args = func.edge_arg_slice(t.args);
            for (&arg, &param) in args.iter().zip(dst_params.iter()) {
                if arg.is_valid()
                    && arg.index() < prov.len()
                    && param.is_valid()
                    && param.index() < prov.len()
                    && let Prov::Slot(si) = prov[param.index()]
                    && prov[arg.index()] != Prov::Slot(si)
                {
                    cand[si] = false;
                }
            }
        });
    }

    // Escape disqualification: any use other than address derivation, Load, Store-address,
    // CopyBytes dst/src, or Call/CallIndirect argument disqualifies the slot.
    for &bb in &rpo {
        let blk = &func.blocks[bb.index()];
        for &v in &blk.insts {
            let rec = func.inst(v);
            if rec.is_dead() || matches!(rec.op, Opcode::StorageLive | Opcode::StorageDead) {
                continue;
            }
            escapes::<true>(func, v, rec, |op| {
                if let Some(&Prov::Slot(si)) = prov.get(op.index()) {
                    cand[si] = false;
                }
            });
        }
        if let Terminator::Return(Some(rv)) = blk.term
            && rv.is_valid()
            && rv.index() < prov.len()
            && let Prov::Slot(si) = prov[rv.index()]
        {
            cand[si] = false;
        }
    }

    if !cand.iter().any(|&c| c) {
        return;
    }

    // Forward may-be-live dataflow over reachable blocks.
    let words = n_slots.div_ceil(64);
    // The list is in block and instruction order. Replay only its live/dead
    // events in the fixed point; the final pass checks every memory access.
    let mut ranges = vec![0..0; n_blocks];
    let mut pos = 0;
    for group in list.chunk_by(|a, b| a.block == b.block) {
        ranges[group[0].block as usize] = pos..pos + group.len();
        pos += group.len();
    }
    let preds = func.predecessors_in(rpo.iter().copied());
    let mut live_in = vec![0u64; words * n_blocks];
    let mut live_out = vec![0u64; words * n_blocks];
    let row = |i: usize| i * words..(i + 1) * words;
    let mut cur = vec![0u64; words];

    let mut converged = false;
    for _iter in 0..32 {
        let mut changed = false;
        for &bb in &rpo {
            let bi = bb.index();
            cur.fill(0);
            if bi != 0 {
                for &p in &preds[bi] {
                    for w in 0..words {
                        cur[w] |= live_out[p.index() * words + w];
                    }
                }
            }
            live_in[row(bi)].copy_from_slice(&cur);
            for marker in &list[ranges[bi].clone()] {
                transfer(marker.slot, marker.live, &cand, &mut cur);
            }
            if cur != live_out[row(bi)] {
                live_out[row(bi)].copy_from_slice(&cur);
                changed = true;
            }
        }
        if !changed {
            converged = true;
            break;
        }
    }
    if !converged {
        return;
    }

    // Final validation & symmetric conflict bit-matrix construction.
    let mut conflicts: Vec<Vec<u64>> = vec![vec![0u64; words]; n_slots];
    for si in 0..n_slots {
        conflicts[si][si / 64] |= 1u64 << (si % 64);
    }
    let record_live_set = |conflicts: &mut [Vec<u64>], set: &[u64]| {
        for (w, &bits) in set.iter().enumerate() {
            let mut m = bits;
            while m != 0 {
                let b = m.trailing_zeros() as usize;
                let si = w * 64 + b;
                for cw in 0..words {
                    conflicts[si][cw] |= set[cw];
                }
                m &= m - 1;
            }
        }
    };

    for &bb in &rpo {
        let bi = bb.index();
        cur.copy_from_slice(&live_in[row(bi)]);
        record_live_set(&mut conflicts, &cur);
        for &v in &func.blocks[bi].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::StorageLive | Opcode::StorageDead => {
                    if let Some(si) = transfer(
                        rec.aux as usize,
                        rec.op == Opcode::StorageLive,
                        &cand,
                        &mut cur,
                    ) {
                        for cw in 0..words {
                            conflicts[si][cw] |= cur[cw];
                        }
                        for (w, &bits) in cur.iter().enumerate() {
                            let mut m = bits;
                            while m != 0 {
                                let sj = w * 64 + m.trailing_zeros() as usize;
                                conflicts[sj][si / 64] |= 1u64 << (si % 64);
                                m &= m - 1;
                            }
                        }
                    }
                }
                Opcode::Load
                | Opcode::Store
                | Opcode::CopyBytes
                | Opcode::Call
                | Opcode::CallIndirect => {
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < prov.len()
                            && let Prov::Slot(si) = prov[op.index()]
                            && cand[si]
                            && (cur[si / 64] & (1u64 << (si % 64))) == 0
                        {
                            // Memory or call access occurred while slot was NOT live -> fail closed!
                            cand[si] = false;
                        }
                    });
                }
                _ => {}
            }
        }
    }

    if cand.iter().any(|&c| c) {
        func.slot_liveness_verified = cand;
        func.slot_conflict_bits = conflicts;
    }
}

/// A5 (`rust-semantics.md`) + C3 soundness fix + Wave 1.1 cross-block `StackColoring`:
/// Extract verified single-block slot lifetimes AFTER all L-IR lowering, `legalize_i128`,
/// `cleanup_layout_cfg`, and `fsched` reordering, then erase every remaining
/// `StorageLive`/`StorageDead` marker before `LirFunction::try_seal`.
/// Preserves cross-block `slot_liveness_verified`/`slot_conflict_bits` extracted earlier in
/// `post_lir` before non-single-block marker erasure.
pub(crate) fn finish_storage(func: &mut Function) {
    let n = func.slots.len();
    func.slot_single_block_lifetime = vec![None; n];
    let list = markers(func);
    if list.is_empty() {
        return;
    }

    let mut spans = vec![Span::default(); n];
    let mut slots = vec![None; func.num_insts()];
    let mut reachable = vec![false; func.blocks.len()];
    for bb in func.compute_rpo() {
        reachable[bb.index()] = true;
        for &v in &func.blocks[bb.index()].insts {
            let r = func.inst(v);
            if r.is_dead() {
                continue;
            }
            if r.op == Opcode::SlotAddr && (r.aux as usize) < n {
                slots[v.index()] = Some(r.aux as usize);
            } else if derived(r) {
                slots[v.index()] = slots[r.a as usize];
            }
        }
    }
    for m in &list {
        if reachable[m.block as usize]
            && let Some(span) = spans.get_mut(m.slot)
        {
            span.record(m);
        }
    }
    for (si, span) in spans.iter().enumerate() {
        if let Some((bb, start, end)) = span.same_block()
            && start < end
            && eligible(func, si)
        {
            func.slot_single_block_lifetime[si] = Some((bb, start, end));
        }
    }

    let slot = |v: ValueId| slots.get(v.index()).copied().flatten();
    let mut valid = std::mem::take(&mut func.slot_single_block_lifetime);

    for (bi, block) in func.blocks.iter().enumerate() {
        for (pos, &v) in block.insts.iter().enumerate() {
            let r = func.inst(v);
            if r.is_dead() || matches!(r.op, Opcode::StorageLive | Opcode::StorageDead) {
                continue;
            }
            escapes::<false>(func, v, r, |op| {
                if let Some(si) = slot(op) {
                    valid[si] = None;
                }
            });
            let mut check = |si: Option<usize>| {
                if let Some(si) = si
                    && let Some((bb, start, end)) = valid[si]
                    && (bb as usize != bi || !(start..=end).contains(&(pos as u32)))
                {
                    valid[si] = None;
                }
            };
            if r.op == Opcode::SlotAddr && (r.aux as usize) < n {
                check(Some(r.aux as usize));
            }
            func.for_each_operand(v, |op| check(slot(op)));
        }
        let mut escape = |v| {
            if let Some(si) = slot(v) {
                valid[si] = None;
            }
        };
        if let Terminator::Return(Some(rv)) = block.term {
            escape(rv);
        }
        block.term.for_each_target(|t| {
            for &v in func.edge_arg_slice(t.args) {
                escape(v);
            }
        });
    }
    func.slot_single_block_lifetime = valid;
    for m in list {
        func.inst_mut(m.id).mark_dead();
    }
}
