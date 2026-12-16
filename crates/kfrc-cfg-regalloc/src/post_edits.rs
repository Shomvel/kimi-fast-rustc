use crate::ir::*;
use crate::reg::*;

/// `list` so `kill_reg` and clobber checks skip scanning in O(1).
#[derive(Clone, Default)]
pub(crate) struct Holds {
    pub(crate) list: Vec<(PReg, u32, RegClass)>,
    pub(crate) regs: PRegSet,
}

impl Holds {
    #[inline]
    pub(crate) fn new() -> Self {
        Self { list: Vec::new(), regs: PRegSet::EMPTY }
    }
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.list.is_empty()
    }
    #[inline]
    pub(crate) fn clear(&mut self) {
        self.list.clear();
        self.regs = PRegSet::EMPTY;
    }
    #[inline]
    pub(crate) fn contains(&self, h: &(PReg, u32, RegClass)) -> bool {
        self.regs.contains(h.0) && self.list.contains(h)
    }
    #[inline]
    pub(crate) fn iter(&self) -> std::slice::Iter<'_, (PReg, u32, RegClass)> {
        self.list.iter()
    }
    #[inline]
    pub(crate) fn rebuild_regs(&mut self) {
        let mut r = PRegSet::EMPTY;
        for h in &self.list {
            r.insert(h.0);
        }
        self.regs = r;
    }
    #[inline]
    pub(crate) fn retain(&mut self, mut f: impl FnMut(&(PReg, u32, RegClass)) -> bool) {
        let before = self.list.len();
        self.list.retain(|h| f(h));
        if self.list.len() != before {
            self.rebuild_regs();
        }
    }
}

pub(crate) const REMAT: u32 = 1 << 31;

#[inline]
pub(crate) fn kill_reg(holds: &mut Holds, r: PReg) {
    if !holds.regs.contains(r) {
        return;
    }
    holds.list.retain(|h| h.0 != r);
    holds.regs.remove(r);
}

#[inline]
pub(crate) fn kill_slot(holds: &mut Holds, s: u32, class: RegClass) {
    if holds.list.is_empty() {
        return;
    }
    holds.retain(|h| h.1 + h.2.slot_units() <= s || s + class.slot_units() <= h.1);
}

pub(crate) fn add_hold(holds: &mut Holds, h: (PReg, u32, RegClass)) {
    if holds.contains(&h) {
        return;
    }
    // The oldest goes, a constant first: it costs least to load again.
    if holds.list.len() == 16 {
        let k = holds.list.iter().position(|h| h.1 & REMAT != 0).unwrap_or(0);
        let removed = holds.list.remove(k);
        if !holds.list.iter().any(|x| x.0 == removed.0) {
            holds.regs.remove(removed.0);
        }
    }
    holds.regs.insert(h.0);
    holds.list.push(h);
}

/// The two sets hold the same facts.
#[inline]
pub(crate) fn same_holds(a: &Holds, b: &Holds) -> bool {
    a.list.len() == b.list.len() && a.regs == b.regs && a.list.iter().all(|h| b.list.contains(h))
}

/// What the move `e` does to `holds`, and what is left of it: nothing for a
/// reload into the register that already mirrors the slot, a constant
/// loaded into the register that has it, a store of a register into the
/// slot it mirrors or a move between two registers that mirror one slot;
/// a register move for a reload of a slot that another register mirrors.
pub(crate) fn forward_edit(holds: &mut Holds, mut e: Edit) -> Option<Edit> {
    match (e.from, e.to) {
        (Loc::Stack(s), Loc::Reg(q)) => {
            if holds.contains(&(q, s, e.class)) {
                return None;
            }
            if let Some(h) = holds.iter().find(|h| h.1 == s && h.2 == e.class) {
                e.from = Loc::Reg(h.0);
            }
            kill_reg(holds, q);
            add_hold(holds, (q, s, e.class));
        }
        (Loc::Reg(r), Loc::Stack(s)) => {
            if holds.contains(&(r, s, e.class)) {
                return None;
            }
            kill_slot(holds, s, e.class);
            add_hold(holds, (r, s, e.class));
        }
        (Loc::Reg(r), Loc::Reg(q)) => {
            let facts: Vec<u32> = holds.iter().filter(|h| h.0 == r && h.2 == e.class).map(|h| h.1).collect();
            if facts.iter().any(|&s| holds.contains(&(q, s, e.class))) {
                return None;
            }
            kill_reg(holds, q);
            for s in facts {
                add_hold(holds, (q, s, e.class));
            }
        }
        (Loc::Remat(v), Loc::Reg(q)) => {
            let h = (q, REMAT | v, e.class);
            if holds.contains(&h) {
                return None;
            }
            kill_reg(holds, q);
            add_hold(holds, h);
        }
        (_, Loc::Reg(q)) => kill_reg(holds, q),
        (_, Loc::Stack(s)) => kill_slot(holds, s, e.class),
        _ => {}
    }
    Some(e)
}

/// The registers instruction `i` writes stop mirroring their slots. A
/// constant it defines is in its register (those that are `rematted`: the
/// constants some move loads again).
pub(crate) fn forward_inst(
    f: &RaFunc,
    env: &RegEnv,
    allocs: &[PReg],
    rematted: &[bool],
    is_remat: bool,
    holds: &mut Holds,
    i: u32,
) {
    if holds.is_empty() && !is_remat {
        return;
    }
    let inst = &f.insts[i as usize];
    let ops = inst.op_start as usize..inst.op_start as usize + inst.op_len as usize;
    if !holds.is_empty() {
        for k in ops.clone() {
            if f.operands[k].kind != OperandKind::Use {
                kill_reg(holds, allocs[k]);
            }
        }
        if inst.clobber != NO_CLOBBER && !holds.is_empty() {
            // (A call keeps the low bits of the partially saved registers,
            // which is all of a value of another class.)
            let c = f.clobbers[inst.clobber as usize];
            if !holds.regs.intersect(c).is_empty() || !holds.regs.intersect(env.partially_saved).is_empty() {
                holds.retain(|h| !c.contains(h.0) && !(h.2.is_vector() && env.partially_saved.contains(h.0)));
            }
        }
    }
    if is_remat && inst.clobber == NO_CLOBBER {
        for k in ops {
            let o = f.operands[k];
            if o.kind != OperandKind::Use
                && let Some(v) = o.reg.as_vreg()
                && rematted[v.index()]
            {
                add_hold(holds, (allocs[k], REMAT | v.0, f.vreg_class[v.index()]));
            }
        }
    }
}

/// The gap between the invoking call of block `b` and the block's
/// terminator ([`INST_UNWINDS`]): the instruction index whose moves run
/// only if the call returns. The unwind edge leaves from the call: what
/// the moves in that gap do is not done on that edge. (The backends end
/// such a block right at its call and put nothing there; the passes over
/// the moves do not rely on it.)
pub(crate) fn after_invoking_call(f: &RaFunc, b: usize) -> Option<u32> {
    let blk = &f.blocks[b];
    (blk.inst_end > blk.inst_start && f.insts[blk.inst_end as usize - 1].flags & INST_UNWINDS != 0).then(|| blk.inst_end - 1)
}

/// The edits of each block (those in the gaps before its instructions), as
/// index ranges of `edits`; what follows the last instruction goes to the
/// last block.
pub(crate) fn block_edits(f: &RaFunc, edits: &[Edit]) -> Vec<(u32, u32)> {
    let mut out = Vec::with_capacity(f.blocks.len());
    let mut ei = 0;
    for (b, blk) in f.blocks.iter().enumerate() {
        let start = ei;
        while ei < edits.len() && (edits[ei].gap < blk.inst_end || b + 1 == f.blocks.len()) {
            ei += 1;
        }
        out.push((start as u32, ei as u32));
    }
    out
}

#[derive(Clone, Copy)]
pub(crate) struct BlockPredecessors<'a> {
    pub(crate) blocks: &'a [u32],
    pub(crate) offsets: &'a [u32],
}

impl BlockPredecessors<'_> {
    pub(crate) fn at(&self, block: usize) -> &[u32] {
        &self.blocks[self.offsets[block] as usize..self.offsets[block + 1] as usize]
    }
}

/// What the registers mirror at the start of every block: what they mirror
/// at the end of each of its predecessors (the entry block starts with
/// nothing). A block revisited too often takes no incoming facts. Its local
/// transfer still runs and invalidates downstream facts before we use them.
pub(crate) fn mirrors_at_block_starts(
    f: &RaFunc,
    env: &RegEnv,
    allocs: &[PReg],
    rematted: &[bool],
    remat_defs: &[u32],
    edits: &[Edit],
    ranges: &[(u32, u32)],
    predecessors: BlockPredecessors<'_>,
    outs: &mut Vec<Option<Holds>>,
) -> Vec<Holds> {
    let nb = f.blocks.len();
    outs.clear();
    outs.resize(nb, None);
    let mut ins: Vec<Holds> = vec![Holds::new(); nb];
    const MAX_VISITS: u8 = 32;
    let mut pending: std::collections::VecDeque<_> = (0..nb).collect();
    let mut queued = vec![true; nb];
    let mut visits = vec![0u8; nb];
    while let Some(b) = pending.pop_front() {
        queued[b] = false;
        visits[b] += 1;
        // The facts every predecessor seen so far agrees on (a back
        // edge not walked yet agrees with anything: it is checked on
        // the next round).
        let mut inb: Option<Holds> = None;
        if b > 0 && visits[b] < MAX_VISITS {
            for &p in predecessors.at(b) {
                let Some(po) = &outs[p as usize] else { continue };
                match &mut inb {
                    None => inb = Some(po.clone()),
                    Some(cur) => cur.retain(|h| po.contains(h)),
                }
            }
        }
        let inb = inb.unwrap_or_default();
        if outs[b].is_some() && same_holds(&inb, &ins[b]) {
            continue;
        }
        let mut holds = inb.clone();
        ins[b] = inb;
        let blk = &f.blocks[b];
        let (mut ei, ee) = (ranges[b].0 as usize, ranges[b].1 as usize);
        let mut ri = remat_defs.partition_point(|&i| i < blk.inst_start);
        let has_block_remat = ri < remat_defs.len() && remat_defs[ri] < blk.inst_end;
        // What holds right after an invoking call.
        let tail = after_invoking_call(f, b);
        let mut at_call: Option<Holds> = None;
        if !(holds.is_empty() && ei == ee && !has_block_remat) {
            let mut i = blk.inst_start;
            while i < blk.inst_end {
                if holds.is_empty() {
                    let next_edit = if ei < ee { edits[ei].gap } else { blk.inst_end };
                    let next_remat = if ri < remat_defs.len() { remat_defs[ri] } else { blk.inst_end };
                    let next_i = next_edit.min(next_remat).min(blk.inst_end);
                    if next_i >= blk.inst_end {
                        break;
                    }
                    if next_i > i {
                        i = next_i;
                    }
                }
                if tail == Some(i) && ei < ee {
                    at_call = Some(holds.clone());
                }
                while ei < ee && edits[ei].gap <= i {
                    forward_edit(&mut holds, edits[ei]);
                    ei += 1;
                }
                while ri < remat_defs.len() && remat_defs[ri] < i {
                    ri += 1;
                }
                let is_remat = ri < remat_defs.len() && remat_defs[ri] == i;
                if is_remat {
                    ri += 1;
                }
                forward_inst(f, env, allocs, rematted, is_remat, &mut holds, i);
                i += 1;
            }
            while ei < ee {
                forward_edit(&mut holds, edits[ei]);
                ei += 1;
            }
        }
        // The unwind edge leaves from the call: the successors get
        // what holds both there and at the end of the block.
        if let Some(c) = at_call {
            holds.retain(|h| c.contains(h));
        }
        if outs[b].as_ref().is_some_and(|o| same_holds(o, &holds)) {
            continue;
        }
        outs[b] = Some(holds);
        for &succ in f.block_succs(b) {
            let succ = succ as usize;
            if visits[succ] < MAX_VISITS && !queued[succ] {
                pending.push_back(succ);
                queued[succ] = true;
            }
        }
    }
    ins
}

/// Reloads in a block with several predecessors, before anything touches
/// their register, that only some of the predecessors need: the others
/// arrive with the register still mirroring the slot. Such a reload moves to the end of the predecessors that need
/// it (each has this block for only successor: critical edges are split),
/// where [`forward_reloads`] then finds it redundant in the block itself. A
/// value that waits in its slot around a loop and is used at the loop's
/// start is then loaded once, on the way in, and not on every turn of the
/// short way around that never gave its register away.
///
/// A predecessor takes the reload when it costs no branch there: it has
/// code of its own, it falls into the block, or it enters a loop whose
/// back edge has the register (an empty edge block would otherwise stop
/// being a conditional branch straight to the block). At a short forward
/// join after a call, also let the fallthrough pass the value in a
/// different register. Only the slow paths may need an extra jump.
/// Returns whether `edits` changed.
pub(crate) fn hoist_partial_reloads(
    f: &RaFunc,
    env: &RegEnv,
    allocs: &[PReg],
    edits: &mut Vec<Edit>,
    ranges: &[(u32, u32)],
    predecessors: BlockPredecessors<'_>,
    outs: &[Option<Holds>],
    ins: &[Holds],
) -> bool {
    // (index in `edits` to insert before, the reload)
    let mut inserts: Vec<(u32, Edit)> = Vec::new();
    for (h, blk) in f.blocks.iter().enumerate() {
        let ps = predecessors.at(h);
        if h == 0 || ps.len() < 2 || ranges[h].0 == ranges[h].1 || ps.iter().any(|&p| outs[p as usize].is_none()) {
            continue;
        }
        // A fast path bypasses a call (sometimes with one more guard
        // before it). Bound duplication to these small forward joins.
        let bypass = !env.has_pair_ldst
            && ps.len() <= 3
            && ps.contains(&((h - 1) as u32))
            && ps.iter().all(|&p| (p as usize) < h)
            && ps.iter().any(|&p| {
                let b = &f.blocks[p as usize];
                p as usize + 1 != h
                    && f.insts[b.inst_start as usize..b.inst_end as usize]
                        .iter()
                        .any(|i| i.clobber != NO_CLOBBER)
            });
        // The moves of the block, in order, up to its first call: a reload
        // qualifies while nothing before it read or wrote its register or
        // wrote its slot (it could as well be at the start of the block).
        let mut regs = PRegSet::EMPTY;
        let mut slots: Vec<(u32, u32)> = Vec::new();
        let all = &edits[ranges[h].0 as usize..ranges[h].1 as usize];
        let mut copies = 0;
        let mut copy_range = 0..0;
        let mut i = blk.inst_start;
        'block: for (k, e) in all.iter().enumerate() {
            while i < e.gap.min(blk.inst_end) {
                let inst = &f.insts[i as usize];
                if inst.clobber != NO_CLOBBER {
                    break 'block;
                }
                let start = inst.op_start as usize;
                for &reg in &allocs[start..start + inst.op_len as usize] {
                    regs.insert(reg);
                }
                i += 1;
            }
            if let (Loc::Stack(s), Loc::Reg(q)) = (e.from, e.to) {
                let fact = (q, s, e.class);
                let written = slots.iter().any(|&(t, n)| t < s + e.class.slot_units() && s < t + n);
                let mirrored = ins[h].iter().any(|m| m.1 == s && m.2 == e.class);
                // One `ldp` with the reload next to it: half of it is no gain.
                let pairs = |o: &Edit| {
                    o.gap == e.gap
                        && o.class.slot_units() == 1
                        && e.class.slot_units() == 1
                        && matches!((o.from, o.to), (Loc::Stack(t), Loc::Reg(_)) if t + 1 == s || s + 1 == t)
                };
                let paired = env.has_pair_ldst && ((k > 0 && pairs(&all[k - 1])) || all.get(k + 1).is_some_and(pairs));
                if !regs.contains(q) && !written && !mirrored && !paired {
                    let has = |p: u32| outs[p as usize].as_ref().is_some_and(|o| o.contains(&fact));
                    let around = ps.iter().any(|&p| p as usize >= h && has(p));
                    // Insert *reloads*, not copies from the current mirror:
                    // another insertion may overwrite it. Recompute the
                    // facts and let forward_edit pick the surviving source.
                    let exact = ps.iter().any(|&p| has(p));
                    let copy = !exact && bypass && e.class == RegClass::Int
                        && outs[h - 1].as_ref().is_some_and(|o| o.iter().any(|m| m.1 == s && m.2 == e.class));
                    let takes = |p: u32| {
                        let pb = &f.blocks[p as usize];
                        let end = ranges[p as usize].1 as usize;
                        if pb.succ_len != 1 || pb.inst_start == pb.inst_end
                            || after_invoking_call(f, p as usize).is_some()
                            || (end > 0 && edits[end - 1].gap >= pb.inst_end)
                        {
                            return false;
                        }
                        let term = pb.inst_end - 1;
                        let ops = f.insts[term as usize].op_start as usize;
                        // (The reload goes before the predecessor's jump,
                        // which neither reads nor clobbers the register.)
                        let free = f.insts[term as usize].clobber == NO_CLOBBER && (ops..ops + f.insts[term as usize].op_len as usize).all(|k| allocs[k] != q);
                        let own_code = pb.inst_end - pb.inst_start > 1 || ranges[p as usize].0 != ranges[p as usize].1;
                        free && (own_code || p as usize + 1 == h || ((p as usize) < h && around) || copy)
                    };
                    if (copy || exact) && ps.iter().all(|&p| has(p) || takes(p)) {
                        if copy {
                            // No predecessor has q: each will get one edit.
                            // One copy alone seldom pays for an extra branch.
                            copies += 1;
                            copy_range = inserts.len()..inserts.len() + ps.len();
                        }
                        for &p in ps.iter().filter(|&&p| !has(p)) {
                            let gap = f.blocks[p as usize].inst_end - 1;
                            inserts.push((ranges[p as usize].1, Edit { gap, from: e.from, to: e.to, class: e.class }));
                        }
                    }
                }
            }
            if let Some(r) = e.from.read_reg() {
                regs.insert(r);
            }
            if let Loc::Reg(r) = e.to {
                regs.insert(r);
            }
            if let Loc::Stack(t) = e.to {
                slots.push((t, e.class.slot_units()));
            }
        }
        if copies == 1 {
            inserts.drain(copy_range);
        }
    }
    if inserts.is_empty() {
        return false;
    }
    // Predecessors with no moves of their own share an insertion index:
    // their reloads must still come out in gap order (the passes after
    // this one, and the backends, find a block's moves by binary search).
    inserts.sort_by_key(|i| (i.0, i.1.gap));
    let old = std::mem::take(edits);
    edits.reserve(old.len() + inserts.len());
    let mut k = 0;
    for (i, e) in old.into_iter().enumerate() {
        while k < inserts.len() && inserts[k].0 as usize == i {
            edits.push(inserts[k].1);
            k += 1;
        }
        edits.push(e);
    }
    edits.extend(inserts[k..].iter().map(|i| i.1));
    true
}

/// Reloads of values that are still in a register.
///
/// A spilled value is stored once, right after its definition, and every
/// later piece of its interval reloads it from the slot, also when the
/// register it was stored from (or last reloaded into) has not been written
/// since: the allocator only knows that the register is free there. A
/// pointer that steps around a loop and is kept for a path that calls then
/// goes through memory on every turn (`str x28, [sp]; ..; ldr x20, [sp]`:
/// the loop's dependency chain waits for the store to be forwarded).
///
/// This walks the final code with the registers known to hold what a slot
/// holds: a reload from such a slot becomes a register move, or nothing
/// when it is the same register, and a store of a register into the slot
/// it mirrors is dropped. Constants the allocator loads again instead of
/// reloading them count as slots that never change. A register stops mirroring a slot at any
/// definition, clobber or move into it, a slot at any move into it. A block
/// starts with what all its predecessors end with
/// ([`mirrors_at_block_starts`]), after the reloads that only some of them
/// need have moved to those ([`hoist_partial_reloads`]).
#[cfg(test)]
pub(crate) fn forward_reloads(f: &RaFunc, env: &RegEnv, out: &mut RaOutput) {
    let nb = f.blocks.len();
    let mut pred_start: Vec<u32> = vec![0; nb + 1];
    for &s in &f.succs {
        pred_start[s as usize + 1] += 1;
    }
    for b in 0..nb {
        pred_start[b + 1] += pred_start[b];
    }
    let mut preds: Vec<u32> = vec![0; f.succs.len()];
    let mut fill = pred_start.clone();
    for b in 0..nb {
        for &s in f.block_succs(b) {
            preds[fill[s as usize] as usize] = b as u32;
            fill[s as usize] += 1;
        }
    }
    let predecessors = BlockPredecessors { blocks: &preds, offsets: &pred_start };
    forward_reloads_with_preds(f, env, predecessors, None, out);
}

pub(crate) fn forward_reloads_with_preds(
    f: &RaFunc,
    env: &RegEnv,
    predecessors: BlockPredecessors<'_>,
    def_pos: Option<&[u32]>,
    out: &mut RaOutput,
) {
    let mut reloads = false;
    let mut rematted: Vec<bool> = Vec::new();
    let mut remat_vregs: Vec<u32> = Vec::new();
    for e in &out.edits {
        match (e.from, e.to) {
            (Loc::Stack(_), _) => reloads = true,
            (Loc::Remat(v), Loc::Reg(_)) => {
                if rematted.is_empty() {
                    rematted.resize(f.vreg_class.len(), false);
                }
                if !rematted[v as usize] {
                    rematted[v as usize] = true;
                    remat_vregs.push(v);
                }
            }
            _ => {}
        }
    }
    if !reloads && rematted.is_empty() {
        return;
    }
    // A definition that the emitter omits cannot seed a register
    // mirror. A later Remat edit still seeds one at the actual reload.
    // This also holds when hoisting causes a second dataflow walk.
    if !rematted.is_empty() {
        for &(v, _) in &out.dead_remat_defs {
            rematted[v as usize] = false;
        }
        remat_vregs.retain(|&v| rematted[v as usize]);
    }
    let mut remat_defs: Vec<u32> = Vec::new();
    if !remat_vregs.is_empty() {
        if let Some(dp) = def_pos {
            remat_defs.reserve(remat_vregs.len());
            for &v in &remat_vregs {
                let p = dp[v as usize];
                if p != NONE {
                    let i = p / 2;
                    if (i as usize) < f.insts.len() && f.insts[i as usize].clobber == NO_CLOBBER {
                        remat_defs.push(i);
                    }
                }
            }
            remat_defs.sort_unstable();
            remat_defs.dedup();
        } else {
            for (i, inst) in f.insts.iter().enumerate() {
                if inst.clobber != NO_CLOBBER {
                    continue;
                }
                let ops = inst.op_start as usize..inst.op_start as usize + inst.op_len as usize;
                if ops.into_iter().any(|k| {
                    let o = f.operands[k];
                    o.kind != OperandKind::Use && o.reg.as_vreg().is_some_and(|v| rematted[v.index()])
                }) {
                    remat_defs.push(i as u32);
                }
            }
        }
    }
    let mut ranges = block_edits(f, &out.edits);
    let mut outs: Vec<Option<Holds>> = Vec::new();
    let mut ins = mirrors_at_block_starts(f, env, &out.allocs, &rematted, &remat_defs, &out.edits, &ranges, predecessors, &mut outs);
    if hoist_partial_reloads(f, env, &out.allocs, &mut out.edits, &ranges, predecessors, &outs, &ins)
    {
        ranges = block_edits(f, &out.edits);
        ins = mirrors_at_block_starts(f, env, &out.allocs, &rematted, &remat_defs, &out.edits, &ranges, predecessors, &mut outs);
    }
    let edits = std::mem::take(&mut out.edits);
    let mut kept: Vec<Edit> = Vec::with_capacity(edits.len());
    let mut holds = Holds::new();
    let mut ri = 0usize;
    for (b, blk) in f.blocks.iter().enumerate() {
        holds.clone_from(&ins[b]);
        let (mut ei, ee) = (ranges[b].0 as usize, ranges[b].1 as usize);
        while ri < remat_defs.len() && remat_defs[ri] < blk.inst_start {
            ri += 1;
        }
        let has_block_remat = ri < remat_defs.len() && remat_defs[ri] < blk.inst_end;
        if !(holds.is_empty() && ei == ee && !has_block_remat) {
            let mut i = blk.inst_start;
            while i < blk.inst_end {
                if holds.is_empty() {
                    let next_edit = if ei < ee { edits[ei].gap } else { blk.inst_end };
                    let next_remat = if ri < remat_defs.len() { remat_defs[ri] } else { blk.inst_end };
                    let next_i = next_edit.min(next_remat).min(blk.inst_end);
                    if next_i >= blk.inst_end {
                        break;
                    }
                    if next_i > i {
                        i = next_i;
                    }
                }
                while ei < ee && edits[ei].gap <= i {
                    kept.extend(forward_edit(&mut holds, edits[ei]));
                    ei += 1;
                }
                while ri < remat_defs.len() && remat_defs[ri] < i {
                    ri += 1;
                }
                let is_remat = ri < remat_defs.len() && remat_defs[ri] == i;
                if is_remat {
                    ri += 1;
                }
                forward_inst(f, env, &out.allocs, &rematted, is_remat, &mut holds, i);
                i += 1;
            }
            while ei < ee {
                kept.extend(forward_edit(&mut holds, edits[ei]));
                ei += 1;
            }
        }
    }
    out.edits = kept;
}

/// Spill stores nothing reads, and stores only some ways out of their
/// block read.
///
/// A spilled value is stored right after its definition, whatever happens
/// to it next. Once [`forward_reloads`] has turned the reloads of a value
/// still in a register into register moves, the slot of many a value is
/// read on some paths only, or on none: a pointer that steps around a loop
/// and waits in its slot on the long way around was stored on every turn
/// of the short way too.
///
/// With the slots that a reload may still read at the start of every block
/// (a backward data flow over the moves), a store whose slot no path reads
/// before writing it again is dropped. A store whose slot is only read
/// past the end of its block, in a block that ends in a branch, moves to
/// the start of the successors that read it (the block is their only
/// predecessor: critical edges are split) when its register is still
/// intact there and at least one successor does not read it; from there
/// it can move on. A successor only takes a store when it has code of its
/// own (an empty edge block would stop being a conditional branch
/// straight to its target), and a store that makes an `stp` with its
/// neighbour stays.
pub(crate) fn sink_spill_stores(f: &RaFunc, env: &RegEnv, out: &mut RaOutput) {
    let nslots = out.num_spill_slots as usize;
    if nslots == 0 || !out.edits.iter().any(|e| matches!(e.to, Loc::Stack(_))) {
        return;
    }
    let nb = f.blocks.len();
    let ranges = block_edits(f, &out.edits);
    let edits = std::mem::take(&mut out.edits);
    let w = nslots.div_ceil(64);
    let units = |s: u32, c: RegClass| (s as usize..(s + c.slot_units()) as usize).filter(move |&u| u < nslots);
    let get = |set: &[u64], u: usize| set[u / 64] >> (u % 64) & 1 != 0;
    // Per block: the slots read before the block writes them, and written.
    let mut live_in = vec![0u64; nb * w];
    let mut defs = vec![0u64; nb * w];
    let mut npred = vec![0u32; nb];
    let mut has_back = false;
    for b in 0..nb {
        for &s in f.block_succs(b) {
            npred[s as usize] += 1;
            has_back |= (s as usize) <= b;
        }
        let (u, d) = (&mut live_in[b * w..(b + 1) * w], &mut defs[b * w..(b + 1) * w]);
        let tail = after_invoking_call(f, b).unwrap_or(u32::MAX);
        for e in &edits[ranges[b].0 as usize..ranges[b].1 as usize] {
            if let Loc::Stack(s) = e.from {
                for x in units(s, e.class) {
                    if !get(d, x) {
                        u[x / 64] |= 1 << (x % 64);
                    }
                }
            }
            // (A store after an invoking call is not made on the unwind
            // edge: the slot is not rewritten there.)
            if let Loc::Stack(s) = e.to
                && e.gap < tail
            {
                for x in units(s, e.class) {
                    d[x / 64] |= 1 << (x % 64);
                }
            }
        }
    }
    let mut live = vec![0u64; w];
    let live_out = |live: &mut [u64], live_in: &[u64], b: usize| {
        live.fill(0);
        for &s in f.block_succs(b) {
            for k in 0..w {
                live[k] |= live_in[s as usize * w + k];
            }
        }
    };
    loop {
        let mut changed = false;
        for b in (0..nb).rev() {
            live_out(&mut live, &live_in, b);
            for k in 0..w {
                let v = live_in[b * w + k] | (live[k] & !defs[b * w + k]);
                changed |= v != live_in[b * w + k];
                live_in[b * w + k] = v;
            }
        }
        if !changed || !has_back {
            break;
        }
    }
    // Stores that moved to the start of a block (a later one).
    let mut fronts: Vec<Vec<Edit>> = Vec::new();
    let mut kept: Vec<Edit> = Vec::with_capacity(edits.len());
    let mut list: Vec<Edit> = Vec::new();
    let mut keep: Vec<bool> = Vec::new();
    let mut touched = vec![0u64; w];
    for (b, blk) in f.blocks.iter().enumerate() {
        list.clear();
        if let Some(fr) = fronts.get_mut(b) {
            list.append(fr);
        }
        list.extend_from_slice(&edits[ranges[b].0 as usize..ranges[b].1 as usize]);
        if !list.iter().any(|e| matches!(e.to, Loc::Stack(_))) {
            kept.append(&mut list);
            continue;
        }
        live_out(&mut live, &live_in, b);
        touched.fill(0);
        keep.clear();
        keep.resize(list.len(), true);
        let tail = after_invoking_call(f, b).unwrap_or(u32::MAX);
        // Registers written between a point and the end of the block; the
        // others of which a call kept only the low bits.
        let mut written = PRegSet::EMPTY;
        let mut partly = PRegSet::EMPTY;
        let mut k = list.len();
        let mut i = blk.inst_end;
        loop {
            // The moves after instruction `i - 1` (before `i`), last first.
            while k > 0 && (i == blk.inst_start || list[k - 1].gap >= i) {
                k -= 1;
                let e = list[k];
                if let Loc::Stack(s) = e.to {
                    if !units(s, e.class).any(|x| get(&live, x)) {
                        keep[k] = false;
                        continue;
                    }
                    if e.gap >= tail {
                        // After an invoking call: it stays, and what was in
                        // the slot may be read on the unwind edge.
                        for x in units(s, e.class) {
                            touched[x / 64] |= 1 << (x % 64);
                        }
                        continue;
                    }
                    let pairs = |o: &Edit| {
                        o.gap == e.gap
                            && o.class.slot_units() == 1
                            && e.class.slot_units() == 1
                            && matches!((o.from, o.to), (Loc::Reg(_), Loc::Stack(t)) if t + 1 == s || s + 1 == t)
                    };
                    let succs = f.block_succs(b);
                    let reads = |t: u32| units(s, e.class).any(|x| get(&live_in[t as usize * w..], x));
                    let takes = |t: u32| {
                        let tb = &f.blocks[t as usize];
                        let own_code = tb.inst_end - tb.inst_start > 1
                            || ranges[t as usize].0 != ranges[t as usize].1
                            || fronts.get(t as usize).is_some_and(|fr| !fr.is_empty());
                        t as usize > b && npred[t as usize] == 1 && own_code
                    };
                    if let Loc::Reg(r) = e.from
                        && succs.len() >= 2
                        && !written.contains(r)
                        && !(e.class.is_vector() && partly.contains(r))
                        && !units(s, e.class).any(|x| get(&touched, x))
                        && !(env.has_pair_ldst && k > 0 && pairs(&list[k - 1]))
                        && !(env.has_pair_ldst && k + 1 < list.len() && keep[k + 1] && pairs(&list[k + 1]))
                        && succs.iter().any(|&t| !reads(t))
                        && succs.iter().all(|&t| !reads(t) || takes(t))
                    {
                        keep[k] = false;
                        for &t in succs.iter().filter(|&&t| reads(t)) {
                            if fronts.len() < nb {
                                fronts.resize(nb, Vec::new());
                            }
                            // Before the moves of the edge, in the order the stores had.
                            fronts[t as usize].insert(0, Edit { gap: f.blocks[t as usize].inst_start, ..e });
                        }
                        continue;
                    }
                    for x in units(s, e.class) {
                        live[x / 64] &= !(1 << (x % 64));
                        touched[x / 64] |= 1 << (x % 64);
                    }
                }
                if let Loc::Stack(s) = e.from {
                    for x in units(s, e.class) {
                        live[x / 64] |= 1 << (x % 64);
                        touched[x / 64] |= 1 << (x % 64);
                    }
                }
                if let Loc::Reg(q) = e.to {
                    written.insert(q);
                }
            }
            if i == blk.inst_start {
                break;
            }
            i -= 1;
            let inst = &f.insts[i as usize];
            for o in inst.op_start as usize..inst.op_start as usize + inst.op_len as usize {
                if f.operands[o].kind != OperandKind::Use {
                    written.insert(out.allocs[o]);
                }
            }
            if inst.clobber != NO_CLOBBER {
                written = written.union(f.clobbers[inst.clobber as usize]);
                partly = env.partially_saved;
            }
        }
        kept.extend(list.iter().zip(&keep).filter(|(_, k)| **k).map(|(e, _)| *e));
    }
    out.edits = kept;
}
