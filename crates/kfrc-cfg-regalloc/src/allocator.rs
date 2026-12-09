use std::cmp::Reverse;
use std::collections::BinaryHeap;

use crate::ir::*;
use crate::moves::sequentialize_with_fanout;
use crate::post_edits::{BlockPredecessors, forward_reloads_with_preds, sink_spill_stores};
use crate::recolor::CopyLink;
use crate::reg::*;
use crate::spill_color::color_spill_slots;

/// The register allocator. Keep one per thread: all buffers are reused.
#[derive(Default)]
pub struct RegAllocator {
    pub(crate) inst_block: Vec<u32>,
    pub(crate) pred_start: Vec<u32>,
    pub(crate) preds: Vec<u32>,
    pub(crate) block_mark: Vec<u32>,
    pub(crate) worklist: Vec<u32>,
    /// Per entry of `RaFunc::succs`: see [`RegAllocator::find_loop_edges`].
    pub(crate) loop_edge: Vec<bool>,
    /// Loops, taken from the linear block order: a block that is the target
    /// of a backward edge (a `loop_edge`) heads the loop of all blocks up to the last such
    /// edge. Per block: the last block of the loop it heads (or NONE), the
    /// header of the innermost loop it is in (itself for a header), and for
    /// a header the header of the enclosing loop.
    pub(crate) loop_end: Vec<u32>,
    pub(crate) loop_inner: Vec<u32>,
    pub(crate) loop_parent: Vec<u32>,
    /// Per loop header: whether any non-cold block in the loop branches to two
    /// or more distinct non-cold in-loop successors (e.g. a switch / parser /
    /// VM dispatch loop where individual arms run less often than the header).
    pub(crate) loop_branching: Vec<bool>,
    /// Per block in a loop: where the nearest jump back to the header of
    /// its innermost loop ends, at or after the block (or NONE).
    pub(crate) back_pos: Vec<u32>,
    pub(crate) block_start: Vec<u32>,
    /// Per block: how much a move there costs, 0 for explicitly cold blocks
    /// and 4 to the power of the loop depth (at most 4^4) otherwise: a move
    /// that runs every turn of a loop counts for more than one that runs once
    /// on its way in.
    pub(crate) block_weight: Vec<u32>,
    pub(crate) has_loops: bool,
    pub(crate) vreg_weights_ready: bool,
    /// Per vreg: sum of `block_weight[b]` over register uses (plus header
    /// weight for loop-header block parameters). Populated lazily on the first
    /// `alloc_blocked` call.
    pub(crate) vreg_use_weight: Vec<u32>,
    /// Per vreg: maximum `block_weight[b]` over register uses.
    pub(crate) vreg_max_weight: Vec<u32>,
    /// Per vreg hotness flags (`VREG_LOOP_CARRIED`, `VREG_USED_IN_HEADER`).
    pub(crate) vreg_hot_flags: Vec<u8>,

    pub(crate) def_pos: Vec<u32>,
    pub(crate) def_block: Vec<u32>,
    pub(crate) use_start: Vec<u32>,
    pub(crate) use_fill: Vec<u32>,
    pub(crate) uses: Vec<UsePos>,
    pub(crate) hint_preg: Vec<u8>,
    pub(crate) hint_vreg: Vec<u32>,
    /// For the `Def` vreg of a non-commuting `INST_REUSE_HINT` instruction
    /// (e.g. `BfmInsert` / `VecInsGpr`), the second input (`src`) vreg whose
    /// register should be avoided when `Def` cannot reuse the first input
    /// (`base`), preventing an extra scratch copy.
    pub(crate) reuse_avoid: Vec<u32>,
    /// Union-find over vregs joined by a block argument / parameter pair or
    /// a vreg-to-vreg move: values that cost no move when they share a
    /// register. Per root: the register the first allocated member got, and
    /// the register asked for by a fixed hint of some member.
    pub(crate) copy_class: Vec<u32>,
    /// Instructions that can elide a copy when two operands share a register.
    pub(crate) copy_insts: Vec<u32>,
    /// Copy affinities between vregs (and from vregs to fixed registers),
    /// as `(a, b, block)`: a move, a reuse hint, or a block argument and its
    /// parameter. `b` is a vreg, or `PREG_TAG | preg`.
    pub(crate) copy_edges: Vec<(u32, u32, u32)>,
    /// The same affinities per vreg (CSR over `copy_adj`), both directions,
    /// each weighted by the loop depth of the block where the copy runs.
    pub(crate) copy_adj_start: Vec<u32>,
    pub(crate) copy_adj: Vec<(u32, u32, u32)>,
    /// Per block passing arguments: its arguments, and the parameters of
    /// its successor (`(arg, param)` pairs, a copy of `RaFunc::args` and
    /// `RaFunc::params`), as a range of `edge_pairs`.
    pub(crate) edge_range: Vec<(u32, u32)>,
    pub(crate) edge_pairs: Vec<(u32, u32)>,
    pub(crate) class_pref: Vec<u8>,
    pub(crate) class_reg: Vec<u8>,
    pub(crate) last_reg: Vec<u8>,
    pub(crate) spill_slot: Vec<u32>,
    pub(crate) remat_flags: Vec<bool>,
    pub(crate) remat_base: Vec<u32>,
    pub(crate) remat_base_covers: Vec<bool>,
    pub(crate) has_remat_base: bool,
    pub(crate) num_slots: u32,
    /// Per-width-bucket scratch slots breaking Bank-1 parallel-move cycles (or NONE).
    pub(crate) bank1_scratch_slot: [u32; 4],

    pub(crate) livein_start: Vec<u32>,
    pub(crate) livein: Vec<u32>,
    pub(crate) tmp_blocks: Vec<u32>,

    pub(crate) intervals: Vec<Interval>,
    pub(crate) fixed: Vec<Vec<Range>>,
    /// The fixed register can overlap its source's interval after an
    /// outgoing copy: both names refer to the same value until it is
    /// overwritten. One such range per vreg is enough for the common case.
    pub(crate) fixed_copy: Vec<Option<FixedCopy>>,
    /// Extra fixed ranges of the partially saved registers (calls), which
    /// only `Vector` intervals must respect.
    pub(crate) fixed_vec: Vec<Vec<Range>>,
    /// Shared clobber ranges for the common call convention in this function,
    /// avoiding duplicating every call's `(2*i+1, 2*i+2)` across ~40 per-reg
    /// `fixed` lists and re-scanning it per register during allocation.
    pub(crate) std_clobber_mask: PRegSet,
    pub(crate) std_vec_clobber_mask: PRegSet,
    pub(crate) std_clobbers: Vec<Range>,
    /// Search hints into `fixed`, `fixed_vec`, and `std_clobbers` (last slot):
    /// within a bank the allocation position only grows, and a stale hint is
    /// caught by [`seek_hint`].
    pub(crate) fixed_scan: Vec<u32>,
    pub(crate) fixed_nonempty: PRegSet,
    pub(crate) fixed_vec_nonempty: PRegSet,
    pub(crate) allocatable: PRegSet,
    pub(crate) used_callee: PRegSet,
    pub(crate) callee_pairs: &'static [(PReg, PReg)],

    pub(crate) unhandled: BinaryHeap<Reverse<u64>>,
    pub(crate) unhandled_init: Vec<u64>,
    pub(crate) active: Vec<ActiveEntry>,
    pub(crate) inactive: Vec<InactiveEntry>,
    pub(crate) min_active_to: u32,
    pub(crate) min_inactive_from: u32,

    // resolution
    pub(crate) child_order: Vec<u32>,
    pub(crate) child_starts: Vec<u32>,
    pub(crate) child_start: Vec<u32>,
    pub(crate) raw_edits: Vec<RawEdit>,
    /// Preserve the float bank's colors if recoloring adds vector cycle spills.
    pub(crate) before_float_recolor: Vec<(u32, u8)>,
    pub(crate) alternate_edits: Vec<RawEdit>,
    pub(crate) alternate_sequence: Vec<Edit>,
    /// Per interval piece: true when its register value is read by a transfer,
    /// spill store, or instruction operand use (populated when `has_spills`).
    pub(crate) piece_read: Vec<bool>,
    pub(crate) alternate_piece_read: Vec<bool>,
    pub(crate) pm_in: Vec<(Loc, Loc, RegClass)>,
    pub(crate) pm_work: Vec<(Loc, Loc, RegClass)>,
    pub(crate) pm_out: Vec<(Loc, Loc, RegClass)>,
    pub(crate) transfers: Vec<Transfer>,
    pub(crate) copy_links: Vec<CopyLink>,
    /// Per-piece affinity lists (CSR), holding (endpoint, weight).
    pub(crate) affinity_start: Vec<u32>,
    pub(crate) affinities: Vec<(u32, u32)>,
    /// Per register, the ranges it is taken (see `recolor`).
    pub(crate) occ: Vec<Vec<(Range, u32)>>,
    pub(crate) occ_nonempty: PRegSet,
    /// Single interval per vreg when `!has_splits` (`NONE` for dead vregs).
    pub(crate) vreg_interval: Vec<u32>,
    /// Piece ids that have at least one copy affinity.
    pub(crate) copy_pieces: Vec<u32>,
    pub(crate) bank_count: [u32; RegClass::NUM_BANKS],
    pub(crate) has_splits: bool,
    pub(crate) has_spills: bool,
    pub(crate) has_vectors: bool,
}


impl RegAllocator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Allocates registers for `f`. Results go to `out` (cleared first).
    pub fn run(&mut self, f: &RaFunc, env: &RegEnv, out: &mut RaOutput) -> Result<(), String> {
        out.allocs.clear();
        out.edits.clear();
        out.dead_remat_defs.clear();
        out.num_spill_slots = 0;
        out.used = PRegSet::EMPTY;
        self.prepare(f, env)?;
        self.find_loops(f);
        self.build_copy_adj(f.vreg_class.len());
        self.build_intervals(f, env)?;
        for bank in 0..RegClass::NUM_BANKS {
            self.allocate_bank(bank, env)?;
        }
        self.resolve(f, env, out)?;
        if self.has_spills {
            let predecessors = BlockPredecessors { blocks: &self.preds, offsets: &self.pred_start };
            forward_reloads_with_preds(f, env, predecessors, Some(&self.def_pos), out);
        }
        if out.num_spill_slots > 0 {
            sink_spill_stores(f, env, out);
            color_spill_slots(f, &self.block_weight, out);
        }
        debug_assert!(out.edits.is_sorted_by_key(|e| e.gap), "edits out of gap order");
        Ok(())
    }


    pub(crate) fn loc_of(&self, id: u32) -> Loc {
        let it = &self.intervals[id as usize];
        if it.reg != NO_REG {
            Loc::Reg(PReg(it.reg))
        } else {
            debug_assert!(it.spilled, "interval of %{} neither in a register nor spilled", it.vreg);
            self.spill_loc(it.vreg)
        }
    }

    /// The piece of `vreg` covering (or most recently started before) `pos`.
    #[inline]
    pub(crate) fn child_at(&self, vreg: u32, pos: u32) -> u32 {
        if !self.has_splits {
            return self.vreg_interval[vreg as usize];
        }
        let s = self.child_start[vreg as usize] as usize;
        let e = self.child_start[vreg as usize + 1] as usize;
        let kids = &self.child_order[s..e];
        if kids.len() == 1 {
            return kids[0];
        }
        let k = self.child_starts[s..e].partition_point(|&st| st <= pos);
        debug_assert!(k > 0, "no piece of %{vreg} at {pos}");
        kids[k.saturating_sub(1)]
    }


    /// Groups the pieces per vreg, sorted by start.
    pub(crate) fn group_pieces(&mut self, nv: usize) {
        self.child_start.clear();
        self.child_start.resize(nv + 1, 0);
        for it in &self.intervals {
            self.child_start[it.vreg as usize + 1] += 1;
        }
        for v in 0..nv {
            self.child_start[v + 1] += self.child_start[v];
        }
        self.child_order.clear();
        self.child_order.resize(self.intervals.len(), 0);
        {
            let mut fill = std::mem::take(&mut self.tmp_blocks);
            fill.clear();
            fill.extend_from_slice(&self.child_start[..nv]);
            for (i, it) in self.intervals.iter().enumerate() {
                let k = &mut fill[it.vreg as usize];
                self.child_order[*k as usize] = i as u32;
                *k += 1;
            }
            self.tmp_blocks = fill;
        }
        for v in 0..nv {
            let (s, e) = (self.child_start[v] as usize, self.child_start[v + 1] as usize);
            if e - s > 1 {
                let ints = &self.intervals;
                self.child_order[s..e].sort_unstable_by_key(|&c| ints[c as usize].start());
            }
        }
        self.child_starts.clear();
        self.child_starts.extend(self.child_order.iter().map(|&c| self.intervals[c as usize].start()));
    }

    /// A block parameter that starts in a register where no instruction
    /// reads it for a while, while some argument arrives in the slot they
    /// share, is loaded on that edge only to sit there: around a loop,
    /// once per turn (a result carried to the exit, with a cold call in
    /// the loop that sent it to memory). It waits in the slot instead, up
    /// to the block of the first instruction that reads it, when the
    /// reloads this brings (where it is in a register afterwards, and
    /// where it is passed on to a parameter that is not in the slot) are
    /// fewer and no more weighted by loop depth, or weigh half as much at
    /// most. The edges then store what they had in a register, as they
    /// did, and the shared slot costs nothing.
    pub(crate) fn params_wait_in_slot(&mut self, f: &RaFunc) {
        let nv = f.vreg_class.len();
        for v in 0..nv {
            let slot = self.spill_slot[v];
            let (s, e) = (self.child_start[v] as usize, self.child_start[v + 1] as usize);
            if slot == NONE || e - s < 2 {
                continue;
            }
            let dp = self.def_pos[v];
            let db = self.def_block[v] as usize;
            if dp != 2 * f.blocks[db].inst_start {
                continue;
            }
            let Some(k) = f.block_params(db).iter().position(|p| p.index() == v) else { continue };
            let first = self.child_at(v as u32, dp);
            let it = &self.intervals[first as usize];
            if it.reg == NO_REG || it.start() != dp {
                continue;
            }
            let here = Loc::Stack(slot);
            // (count, weight) of the reloads that go and of those that come.
            let (mut gone, mut new) = ((0u32, 0u32), (0u32, 0u32));
            let mut ok = true;
            for &p in &self.preds[self.pred_start[db] as usize..self.pred_start[db + 1] as usize] {
                let pb = &f.blocks[p as usize];
                let Some(&a) = f.block_args(p as usize).get(k) else {
                    ok = false;
                    break;
                };
                if pb.succ_len != 1 || self.child_start[a.index()] == self.child_start[a.index() + 1] {
                    ok = false;
                    break;
                }
                if self.loc_of(self.child_at(a.0, 2 * (pb.inst_end - 1))) == here {
                    gone = (gone.0 + 1, gone.1.saturating_add(self.block_weight[p as usize]));
                }
            }
            if !ok || gone.0 == 0 {
                continue;
            }
            // The instructions that read it are in one block: it is in its
            // register from the start of that block to the last of them
            // (`r..r2`), and waits in the slot before and after.
            let end = it.end();
            let mut reads = it.uses(&self.uses).iter().filter(|&&u| u & 1 != 0).map(|&u| u >> 1);
            let (r, r2) = match reads.next() {
                Some(u0) => {
                    let ub = self.inst_block[(u0 / 2) as usize];
                    let mut last = u0;
                    let mut one = true;
                    for u in reads {
                        one &= self.inst_block[(u / 2) as usize] == ub;
                        last = u;
                    }
                    if !one {
                        continue;
                    }
                    (self.block_start[ub as usize], ((last | 1) + 1).min(end))
                }
                None => (end, end),
            };
            if r <= dp {
                continue;
            }
            let waits = |pos: u32| it.covers(pos) && !(r <= pos && pos < r2);
            // A reload in a block the parameter's block cannot be reached
            // from runs once, on the way out (whatever the linear order
            // makes of the cold blocks laid out after it).
            let mut seen: Vec<bool> = Vec::new();
            let mut work: Vec<u32> = Vec::new();
            let mut weight_at = |b: usize, w: u32| -> u32 {
                seen.clear();
                seen.resize(f.blocks.len(), false);
                work.clear();
                work.push(b as u32);
                seen[b] = true;
                while let Some(x) = work.pop() {
                    if x as usize == db {
                        return w;
                    }
                    for &sx in f.block_succs(x as usize) {
                        if !std::mem::replace(&mut seen[sx as usize], true) {
                            work.push(sx);
                        }
                    }
                }
                1
            };
            // The next piece, when it goes on in a register inside a block.
            if (r2 < end || r == end)
                && let Some(&nx) = self.child_order[s..e].iter().find(|&&c| self.intervals[c as usize].start() >= end) {
                    let n = &self.intervals[nx as usize];
                    let nb = self.inst_block[(n.start() / 2) as usize];
                    if n.start() == end && n.reg != NO_REG && self.block_start[nb as usize] != n.start() {
                        new = (new.0 + 1, new.1.saturating_add(weight_at(nb as usize, self.block_weight[nb as usize])));
                    }
                }
            // Blocks entered from where it waits with the value in a register.
            for &sb in &self.livein[self.livein_start[v] as usize..self.livein_start[v + 1] as usize] {
                let ss = self.block_start[sb as usize];
                let in_reg = if it.covers(ss) { r <= ss && ss < r2 } else { self.intervals[self.child_at(v as u32, ss) as usize].reg != NO_REG };
                if !in_reg {
                    continue;
                }
                for &p in &self.preds[self.pred_start[sb as usize] as usize..self.pred_start[sb as usize + 1] as usize] {
                    if waits(2 * (f.blocks[p as usize].inst_end - 1)) {
                        let w = self.block_weight[if f.blocks[p as usize].succ_len == 1 { p as usize } else { sb as usize }];
                        new = (new.0 + 1, new.1.saturating_add(weight_at(sb as usize, w)));
                    }
                }
            }
            // Parameters it is passed on to from there.
            for &u in it.uses(&self.uses).iter().filter(|&&u| u & 1 == 0 && waits(u >> 1)) {
                let b = self.inst_block[(u >> 2) as usize] as usize;
                let bl = &f.blocks[b];
                if bl.arg_len == 0 {
                    continue;
                }
                let sb = f.succs[bl.succ_start as usize] as usize;
                let ss = 2 * f.blocks[sb].inst_start;
                for (&a, &par) in f.block_args(b).iter().zip(f.block_params(sb)) {
                    if a.index() != v || self.child_start[par.index()] == self.child_start[par.index() + 1] {
                        continue;
                    }
                    if self.loc_of(self.child_at(par.0, ss)) != here {
                        new = (new.0 + 1, new.1.saturating_add(weight_at(sb, self.block_weight[b])));
                    }
                }
            }
            let fewer = (new.0 < gone.0 && new.1 <= gone.1) || (new.0 == gone.0 && new.1 < gone.1);
            if !fewer && (gone.1 == 0 || new.1.saturating_mul(2) > gone.1) {
                continue;
            }
            let reg = it.reg;
            let mut regroup = false;
            if r2 < end && r2 > dp {
                let t = self.split(first, r2);
                if t != NONE {
                    self.intervals[t as usize].spilled = true;
                    regroup = true;
                }
            }
            if r < r2 {
                let t = self.split(first, r);
                if t != NONE {
                    self.intervals[t as usize].reg = reg;
                    regroup = true;
                }
            }
            let it = &mut self.intervals[first as usize];
            it.reg = NO_REG;
            it.spilled = true;
            if regroup {
                self.group_pieces(nv);
            }
        }
    }

    /// Sends a spilled value back to its slot between two uses that are
    /// far apart. Linear scan leaves a reloaded value in its register for
    /// as long as nothing evicts it; in the linear order, the blocks
    /// between this use and the next one are often entered from blocks
    /// laid out before the reload, where the value still waits in its
    /// slot, and every such edge then reloads it (the joins of the error
    /// paths of a long function, each with a handful of values to reload).
    /// The slot holds the value wherever it is live (it is stored once, at
    /// the definition): a piece cut after one use and resumed for the next
    /// costs one reload there. The cut is made when that is fewer reloads
    /// in all, and no more of them weighted by loop depth. (The two uses
    /// may be in two pieces, in one register or two: all that lies between
    /// them goes to the slot.)
    ///
    /// The piece resumes at the start of the block of the next use, where
    /// the values resumed together are reloaded together (in pairs, where
    /// the ISA has them).
    pub(crate) fn trim_reloads(&mut self, f: &RaFunc) -> bool {
        const MAX_TRIES: u32 = 40;
        let nv = f.vreg_class.len();
        // (vreg, cut, where it resumes), in order.
        let mut cuts: Vec<(u32, u32, u32)> = Vec::new();
        for v in 0..nv {
            let (s, e) = (self.child_start[v] as usize, self.child_start[v + 1] as usize);
            let (ls, le) = (self.livein_start[v] as usize, self.livein_start[v + 1] as usize);
            if e - s < 2 || ls == le || !self.child_order[s..e].iter().any(|&c| self.intervals[c as usize].reg == NO_REG) {
                continue;
            }
            let first = cuts.len();
            let mut tries = 0;
            // The last use, in this piece or in the pieces before it that
            // are in registers too; where these pieces end, and where
            // they start if that is after a piece in the slot.
            let mut prev = NONE;
            let (mut run_start, mut run_end, mut slot_before) = (NONE, 0, false);
            'pieces: for ki in s..=e {
                let c = if ki < e { self.child_order[ki] } else { NONE };
                if c == NONE || self.intervals[c as usize].reg == NO_REG {
                    // What is left in a register after the last use (or
                    // without any use) only carries the value to where it
                    // is in a register again.
                    let cut = if prev != NONE { (prev | 1) + 1 } else { run_start };
                    if cut < run_end {
                        let li = &self.livein[ls..le];
                        let k = li.partition_point(|&b| self.block_start[b as usize] < cut);
                        let k2 = k + li[k..].partition_point(|&b| self.block_start[b as usize] < run_end);
                        if k < k2 && tries < MAX_TRIES {
                            tries += 1;
                            if self.cut_saves_reloads(f, v as u32, cut..run_end, true, &li[k..k2], &cuts[first..]) {
                                cuts.push((v as u32, cut, run_end));
                            }
                        }
                    }
                    (prev, run_start, run_end, slot_before) = (NONE, NONE, 0, true);
                    continue;
                }
                if run_end == 0 && slot_before {
                    run_start = self.intervals[c as usize].start();
                }
                run_end = self.intervals[c as usize].end();
                for &u in self.intervals[c as usize].uses(&self.uses) {
                    let (p, pos) = (std::mem::replace(&mut prev, u >> 1), u >> 1);
                    if p == NONE || u & 1 == 0 {
                        continue;
                    }
                    let (cut, ru) = ((p | 1) + 1, pos & !1);
                    if cut >= ru {
                        continue;
                    }
                    // It resumes at the start of the block of the use; for
                    // a use in a loop that begins after the cut, at the
                    // header (the edges entering the loop then reload it,
                    // not every turn).
                    let ub = self.block_start[self.inst_block[(ru / 2) as usize] as usize];
                    let hs = self.reload_pos(cut, ru).0;
                    let r = if hs != ru {
                        hs
                    } else if ub > cut {
                        ub
                    } else {
                        ru
                    };
                    // The blocks the value is live into that start between
                    // the cut and there.
                    let li = &self.livein[ls..le];
                    let k = li.partition_point(|&b| self.block_start[b as usize] < cut);
                    let k2 = k + li[k..].partition_point(|&b| self.block_start[b as usize] < r);
                    if k == k2 {
                        continue;
                    }
                    tries += 1;
                    if tries > MAX_TRIES {
                        break 'pieces;
                    }
                    if self.cut_saves_reloads(f, v as u32, cut..r, false, &li[k..k2], &cuts[first..]) {
                        cuts.push((v as u32, cut, r));
                    }
                }
            }
        }
        // The pieces in registers of the vreg being cut.
        let mut list: Vec<u32> = Vec::new();
        let mut cur = NONE;
        for &(v, cut, r) in &cuts {
            if v != cur {
                cur = v;
                list.clear();
                let kids = &self.child_order[self.child_start[v as usize] as usize..self.child_start[v as usize + 1] as usize];
                list.extend(kids.iter().copied().filter(|&c| self.intervals[c as usize].reg != NO_REG));
            }
            let mut i = 0;
            while i < list.len() {
                let mut x = list[i];
                i += 1;
                let (st, en, reg) = {
                    let it = &self.intervals[x as usize];
                    (it.start(), it.end(), it.reg)
                };
                if en <= cut || st >= r || reg == NO_REG {
                    continue;
                }
                if st < cut {
                    x = self.split(x, cut);
                }
                if self.intervals[x as usize].end() > r {
                    let t = self.split(x, r);
                    self.intervals[t as usize].reg = reg;
                    list.push(t);
                }
                self.intervals[x as usize].reg = NO_REG;
                self.intervals[x as usize].spilled = true;
            }
        }
        !cuts.is_empty()
    }

    /// Is a value that is in a register at the start of block `s` and in
    /// its slot at the end of the predecessors that `in_slot` says
    /// reloaded once, at the start of the block, and not on the edges? It
    /// is when it waits in its slot on every edge, and also at the header
    /// of a loop when it does on all of two or more back edges: the edges
    /// entering the loop then load what they had in a register, once.
    pub(crate) fn reloads_at_start(&self, s: u32, in_slot: impl Fn(u32) -> bool) -> bool {
        let preds = &self.preds[self.pred_start[s as usize] as usize..self.pred_start[s as usize + 1] as usize];
        if preds.len() < 2 {
            return false;
        }
        let header = self.loop_end[s as usize] != NONE;
        let (mut all, mut back) = (true, 0);
        for &p in preds {
            let sl = in_slot(p);
            all &= sl;
            if p >= s {
                if sl {
                    back += 1;
                } else if !header {
                    return false;
                } else {
                    back = u32::MAX / 2;
                }
            } else if !sl && !header {
                return false;
            }
        }
        all || (header && (2..u32::MAX / 2).contains(&back))
    }

    /// Would `v`, waiting in the slot over `[cut, r)` and reloaded at `r`,
    /// cost fewer reloads than it does now (`holes`: the cuts already
    /// decided for `v`)? `gap` are the blocks that `v` is live into and
    /// that start in `[cut, r)`: it is in a register all the way there.
    /// The edges into them reload nothing any more; the edges that leave
    /// them for a block where `v` is in a register now do.
    /// (`tail`: nothing follows in a register, and nothing is reloaded at
    /// `r`.)
    pub(crate) fn cut_saves_reloads(&self, f: &RaFunc, v: u32, cut_range: std::ops::Range<u32>, tail: bool, gap: &[u32], holes: &[(u32, u32, u32)]) -> bool {
        let (cut, r) = (cut_range.start, cut_range.end);
        let in_slot = |pos: u32| -> bool {
            if cut <= pos && pos < r {
                return false;
            }
            self.intervals[self.child_at(v, pos) as usize].reg == NO_REG || holes.iter().any(|h| h.1 <= pos && pos < h.2)
        };
        let edge_weight = |p: u32, sb: u32| self.block_weight[if f.blocks[p as usize].succ_len == 1 { p as usize } else { sb as usize }];
        // The reloads on the edges into `sb`, where `v` is in a register,
        // with the piece cut or not: (count, weight).
        let reloads_into = |sb: u32, is_cut: bool| -> (u32, u32) {
            let slot_at_end = |p: u32| {
                let pend = 2 * (f.blocks[p as usize].inst_end - 1);
                in_slot(pend) || (is_cut && cut <= pend && pend < r)
            };
            if self.reloads_at_start(sb, slot_at_end) {
                return (1, self.block_weight[sb as usize]);
            }
            let mut n = (0u32, 0u32);
            for &p in &self.preds[self.pred_start[sb as usize] as usize..self.pred_start[sb as usize + 1] as usize] {
                if slot_at_end(p) {
                    n = (n.0 + 1, n.1 + edge_weight(p, sb));
                }
            }
            n
        };
        // (count, weight) of the reloads that go and of those that come.
        let (mut gone, mut new) = ((0u32, 0u32), (0u32, 0u32));
        let rb = if tail { NONE } else { self.inst_block[(r / 2) as usize] };
        let at_block_start = !tail && self.block_start[rb as usize] == r;
        let live = &self.livein[self.livein_start[v as usize] as usize..self.livein_start[v as usize + 1] as usize];
        // A resume at a block start needs the value on every incoming edge.
        // A layout-based loop header can precede the value's definition.
        if at_block_start && live.binary_search(&rb).is_err() {
            return false;
        }
        if tail {
            // Nothing to reload at the end.
        } else if at_block_start {
            gone = reloads_into(rb, false);
            new = reloads_into(rb, true);
        } else {
            new = (1, self.block_weight[rb as usize]);
        }
        for &sb in gap {
            let n = reloads_into(sb, false);
            gone = (gone.0 + n.0, gone.1 + n.1);
        }
        if gone.0 == 0 {
            return false;
        }
        let cb = self.inst_block[(cut / 2) as usize];
        for &p in std::iter::once(&cb).chain(gap.iter().filter(|&&b| b != cb)) {
            let pend = 2 * (f.blocks[p as usize].inst_end - 1);
            if pend >= r || !self.intervals[self.child_at(v, pend) as usize].covers(pend) {
                continue;
            }
            for &sb in f.block_succs(p as usize) {
                let ss = self.block_start[sb as usize];
                if (cut <= ss && ss < r) || (at_block_start && sb == rb) || live.binary_search(&sb).is_err() || in_slot(ss) {
                    continue;
                }
                new = (new.0 + 1, new.1 + edge_weight(p, sb));
            }
        }
        (new.0 < gone.0 && new.1 <= gone.1) || (new.0 == gone.0 && new.1 < gone.1)
    }

    /// Collect the split-piece and block-argument transfers once. The same
    /// transfers drive copy coalescing and, after recoloring, edit emission.
    pub(crate) fn collect_transfers(&mut self, f: &RaFunc) {
        let mut transfers = std::mem::take(&mut self.transfers);
        transfers.clear();
        let edge_gap = |p: u32, s: u32| -> (u32, u8) {
            let pb = &f.blocks[p as usize];
            if pb.succ_len == 1 { (pb.inst_end - 1, 3) } else { (f.blocks[s as usize].inst_start, 0) }
        };
        if self.has_splits {
            let nv = f.vreg_class.len();
            for v in 0..nv {
                let (s, e) = (self.child_start[v] as usize, self.child_start[v + 1] as usize);
                for k in s + 1..e {
                    let (from, to) = (self.child_order[k - 1], self.child_order[k]);
                    let (a, b) = (&self.intervals[from as usize], &self.intervals[to as usize]);
                    let gap = b.start() / 2;
                    if a.end() == b.start() && self.block_start[self.inst_block[gap as usize] as usize] != b.start() && b.reg != NO_REG {
                        debug_assert_eq!(b.start() % 2, 0);
                        transfers.push(Transfer { gap, phase: 2, from, to });
                    }
                }
            }

            for v in 0..nv {
                if self.child_start[v + 1] - self.child_start[v] < 2 {
                    continue;
                }
                for &s in &self.livein[self.livein_start[v] as usize..self.livein_start[v + 1] as usize] {
                    let sstart = self.block_start[s as usize];
                    let to = self.child_at(v as u32, sstart);
                    if self.intervals[to as usize].reg == NO_REG {
                        continue;
                    }
                    let at_end = |p: u32| self.child_at(v as u32, 2 * (f.blocks[p as usize].inst_end - 1));
                    if self.reloads_at_start(s, |p| self.intervals[at_end(p) as usize].reg == NO_REG) {
                        transfers.push(Transfer { gap: sstart / 2, phase: 0, from: NONE, to });
                        continue;
                    }
                    for &p in &self.preds[self.pred_start[s as usize] as usize..self.pred_start[s as usize + 1] as usize] {
                        let from = at_end(p);
                        if from != to {
                            let (gap, phase) = edge_gap(p, s);
                            transfers.push(Transfer { gap, phase, from, to });
                        }
                    }
                }
            }
        }
        if !f.args.is_empty() {
            for (p, pb) in f.blocks.iter().enumerate() {
                if pb.arg_len == 0 {
                    continue;
                }
                let s = f.succs[pb.succ_start as usize];
                let (gap, phase) = edge_gap(p as u32, s);
                let pend = 2 * (pb.inst_end - 1);
                let sstart = self.block_start[s as usize];
                for (&a, &par) in f.block_args(p).iter().zip(f.block_params(s as usize)) {
                    let dead = if self.has_splits {
                        self.child_start[par.index()] == self.child_start[par.index() + 1]
                    } else {
                        self.vreg_interval[par.index()] == NONE
                    };
                    if dead {
                        continue; // dead parameter
                    }
                    let from = self.child_at(a.0, pend);
                    let to = self.child_at(par.0, sstart);
                    if from != to {
                        transfers.push(Transfer { gap, phase, from, to });
                    }
                }
            }
        }
        self.transfers = transfers;
    }

    /// The physical register holding `vreg` at `pos`, if it is live in a
    /// register there.
    pub(crate) fn vreg_reg_at(&self, vreg: u32, pos: u32) -> Option<PReg> {
        let id = if !self.has_splits {
            let id = self.vreg_interval[vreg as usize];
            if id == NONE {
                return None;
            }
            id
        } else {
            let s = self.child_start[vreg as usize] as usize;
            let e = self.child_start[vreg as usize + 1] as usize;
            if s == e {
                return None;
            }
            let k = self.child_starts[s..e].partition_point(|&st| st <= pos);
            if k == 0 {
                return None;
            }
            self.child_order[s + k - 1]
        };
        let it = &self.intervals[id as usize];
        (it.reg != NO_REG && it.covers(pos)).then_some(PReg(it.reg))
    }

    /// If `vreg` is a 1-input remat candidate (`remat_base[vreg] = base`) and
    /// `base` is guaranteed to sit in a single physical register right before
    /// the parallel move at `(gap, phase)`, returns that register.
    pub(crate) fn remat_base_reg_at(&self, f: &RaFunc, vreg: u32, gap: u32, phase: u8) -> Option<PReg> {
        if !self.has_remat_base {
            return None;
        }
        let base = *self.remat_base.get(vreg as usize)?;
        if base == NONE {
            return None;
        }
        match phase {
            // Mid-block split reload before `gap`: runs right after inst `gap - 1`.
            // Position `2 * gap - 1` is `gap - 1`'s Def/clobber slot, so a piece
            // covering it was neither clobbered nor dead at `gap - 1`.
            2 => {
                if gap == 0 {
                    return None;
                }
                self.vreg_reg_at(base, 2 * gap - 1)
            }
            // Edge move before terminator `gap`: runs after phases 0/1/2 at `gap`.
            3 => self.vreg_reg_at(base, 2 * gap),
            // Block-start reload at `s`: runs before block `s`'s first instruction.
            // Every predecessor must arrive with `base` in the same register.
            0 => {
                let s = self.inst_block[gap as usize] as usize;
                let sstart = self.block_start[s];
                if sstart != 2 * gap || f.block_params(s).contains(&VReg(base)) {
                    return None;
                }
                let (ps, pe) = (self.pred_start[s] as usize, self.pred_start[s + 1] as usize);
                if ps == pe {
                    return None;
                }
                // If `base` itself is reloaded at the start of `s` in Phase 0,
                // its register does not yet hold `base` before Phase 0 runs.
                if self.reloads_at_start(s as u32, |p| {
                    self.vreg_reg_at(base, 2 * (f.blocks[p as usize].inst_end - 1)).is_none()
                }) {
                    return None;
                }
                let mut common: Option<PReg> = None;
                for &p in &self.preds[ps..pe] {
                    let pb = &f.blocks[p as usize];
                    let r = if pb.succ_len == 1 {
                        // Phase 3 of `p` already placed `base` into its `sstart` location.
                        self.vreg_reg_at(base, sstart)?
                    } else {
                        // Edge moves run in this Phase 0; read at the terminator's Def/clobber
                        // slot so a terminator def or clobber cannot alias `base`'s register.
                        self.vreg_reg_at(base, 2 * (pb.inst_end - 1) + 1)?
                    };
                    if let Some(prev) = common {
                        if prev != r {
                            return None;
                        }
                    } else {
                        common = Some(r);
                    }
                }
                common
            }
            _ => None,
        }
    }

    pub(crate) fn build_raw_edits(&mut self, f: &RaFunc) -> Result<(), String> {
        let nv = f.vreg_class.len();
        self.piece_read.clear();
        if self.has_spills {
            self.piece_read.resize(self.intervals.len(), false);
        }
        let mut slot_read = if self.has_remat_base && self.num_slots > 0 {
            vec![false; self.num_slots as usize]
        } else {
            Vec::new()
        };
        // Transfers between split pieces and across CFG edges.
        self.raw_edits.clear();
        for &Transfer { gap, phase, from, to } in &self.transfers {
            let dst = &self.intervals[to as usize];
            let source = if from == NONE {
                if let Some(r_base) = self.remat_base_reg_at(f, dst.vreg, gap, phase) {
                    Loc::RematBase(dst.vreg, Some(r_base))
                } else {
                    self.spill_loc(dst.vreg)
                }
            } else {
                let src = &self.intervals[from as usize];
                if src.reg == NO_REG && !self.is_remat(src.vreg) {
                    if let Some(r_base) = self.remat_base_reg_at(f, src.vreg, gap, phase) {
                        Loc::RematBase(src.vreg, Some(r_base))
                    } else {
                        self.loc_of(from)
                    }
                } else {
                    self.loc_of(from)
                }
            };
            if from != NONE && matches!(source, Loc::Reg(_)) && !self.piece_read.is_empty() {
                self.piece_read[from as usize] = true;
            }
            let dest = self.loc_of(to);
            if source == dest {
                continue;
            }
            if from != NONE {
                let src = &self.intervals[from as usize];
                // The argument's own slot (shared with the parameter, see
                // `share_slots`) already holds it.
                if matches!(source, Loc::Reg(_)) && dest == Loc::Stack(self.spill_slot[src.vreg as usize]) {
                    continue;
                }
                if src.class != dst.class {
                    return Err(format!("block argument %{} and parameter %{} differ in class", src.vreg, dst.vreg));
                }
            }
            if !slot_read.is_empty()
                && let Loc::Stack(s) = source
            {
                slot_read[s as usize] = true;
            }
            self.raw_edits.push((gap, phase, source, dest, dst.class));
        }

        // Spill stores after definitions.
        if self.num_slots > 0 {
            // When 1-input remat eliminated all reloads of a spilled value,
            // omit its spill store too (unless a shared-slot block parameter
            // still reads the slot). Resolve shared-slot parameter edge stores
            // first so any stack-to-stack read they introduce marks its source
            // slot live before regular spill stores are filtered.
            let mut param_edges_done = if !slot_read.is_empty() { vec![false; nv] } else { Vec::new() };
            let mut deferred_stores: Vec<(u32, u8, Loc, Loc, RegClass)> = Vec::new();
            loop {
                let mut newly_read = false;
                for v in 0..nv {
                    let slot = self.spill_slot[v];
                    if slot == NONE {
                        continue;
                    }
                    if !slot_read.is_empty() && (!slot_read[slot as usize] || param_edges_done[v]) {
                        continue;
                    }
                    let s = self.child_start[v] as usize;
                    if s == self.child_start[v + 1] as usize {
                        continue;
                    }
                    let dp = self.def_pos[v];
                    let first = self.child_at(v as u32, dp);
                    let Loc::Reg(r) = self.loc_of(first) else { continue };
                    let db = self.def_block[v];
                    let class = f.vreg_class[v];
                    if !param_edges_done.is_empty() {
                        param_edges_done[v] = true;
                    }
                    if dp == 2 * f.blocks[db as usize].inst_start
                        && let Some(k) = f.block_params(db as usize).iter().position(|p| p.index() == v)
                    {
                        let (ps, pe) = (self.pred_start[db as usize] as usize, self.pred_start[db as usize + 1] as usize);
                        let arg_of = |p: u32| f.block_args(p as usize).get(k).copied();
                        let all_args = self.preds[ps..pe].iter().all(|&p| f.blocks[p as usize].succ_len == 1 && arg_of(p).is_some());
                        let shared = |a: VReg| self.spill_slot[a.index()] == slot;
                        if all_args && self.preds[ps..pe].iter().any(|&p| shared(arg_of(p).unwrap())) {
                            for pi in ps..pe {
                                let p = self.preds[pi];
                                let a = arg_of(p).unwrap();
                                if shared(a) {
                                    continue;
                                }
                                let pb = &f.blocks[p as usize];
                                let aid = self.child_at(a.0, 2 * (pb.inst_end - 1));
                                let ait = &self.intervals[aid as usize];
                                let from = if ait.reg == NO_REG && !self.is_remat(a.0) {
                                    if let Some(r_base) = self.remat_base_reg_at(f, a.0, pb.inst_end - 1, 3) {
                                        Loc::RematBase(a.0, Some(r_base))
                                    } else {
                                        self.loc_of(aid)
                                    }
                                } else {
                                    self.loc_of(aid)
                                };
                                if from != Loc::Stack(slot) {
                                    if matches!(from, Loc::Reg(_)) && !self.piece_read.is_empty() {
                                        self.piece_read[aid as usize] = true;
                                    }
                                    if !slot_read.is_empty()
                                        && let Loc::Stack(src_slot) = from
                                        && !slot_read[src_slot as usize]
                                    {
                                        slot_read[src_slot as usize] = true;
                                        newly_read = true;
                                    }
                                    deferred_stores.push((pb.inst_end - 1, 3, from, Loc::Stack(slot), class));
                                }
                            }
                        } else {
                            if !self.piece_read.is_empty() {
                                self.piece_read[first as usize] = true;
                            }
                            deferred_stores.push((f.blocks[db as usize].inst_start, 1, Loc::Reg(r), Loc::Stack(slot), class));
                        }
                    } else {
                        let i = dp / 2;
                        if !self.piece_read.is_empty() {
                            self.piece_read[first as usize] = true;
                        }
                        deferred_stores.push((i + 1, 2, Loc::Reg(r), Loc::Stack(slot), class));
                    }
                }
                if !newly_read {
                    break;
                }
            }
            self.raw_edits.extend(deferred_stores);
        }

        if self.raw_edits.len() > 1 {
            self.raw_edits.sort_by_key(|e| (e.0, e.1));
        }
        Ok(())
    }

    pub(crate) fn swap_float_colors(&mut self) {
        for (id, reg) in &mut self.before_float_recolor {
            std::mem::swap(&mut self.intervals[*id as usize].reg, reg);
        }
    }

    /// Recoloring can change which parallel moves need the vector scratch
    /// slot. Keep the previous float-bank colors if they need fewer wide
    /// scratch operations.
    pub(crate) fn resolve_edits(&mut self, f: &RaFunc, edits: &mut Vec<Edit>) -> Result<(), String> {
        let mut wide_scratch = self.sequence_edits(f, edits)?;
        if wide_scratch != 0 && self.before_float_recolor.iter().any(|&(id, reg)| self.intervals[id as usize].reg != reg) {
            self.swap_float_colors();
            std::mem::swap(&mut self.raw_edits, &mut self.alternate_edits);
            std::mem::swap(&mut self.piece_read, &mut self.alternate_piece_read);
            std::mem::swap(edits, &mut self.alternate_sequence);
            let before = self.sequence_edits(f, edits)?;
            if before < wide_scratch {
                wide_scratch = before;
            } else {
                self.swap_float_colors();
                std::mem::swap(&mut self.raw_edits, &mut self.alternate_edits);
                std::mem::swap(&mut self.piece_read, &mut self.alternate_piece_read);
                std::mem::swap(edits, &mut self.alternate_sequence);
            }
        }
        if wide_scratch != 0 {
            for e in edits.iter_mut().filter(|e| e.class.is_bank1()) {
                // Bank-1 values (Float/Vec128/Vec256/Vec512) never share the GPR scratch register;
                // each width bucket lazily gets its own dedicated scratch spill slot to prevent
                // mixed-width slot collisions in `color_spill_slots`.
                if e.from == Loc::Scratch || e.to == Loc::Scratch {
                    let b = e.class.slot_bucket();
                    let slot = if self.bank1_scratch_slot[b] != NONE {
                        self.bank1_scratch_slot[b]
                    } else {
                        let s = self.new_slot(e.class);
                        self.bank1_scratch_slot[b] = s;
                        s
                    };
                    if e.from == Loc::Scratch {
                        e.from = Loc::Stack(slot);
                    }
                    if e.to == Loc::Scratch {
                        e.to = Loc::Stack(slot);
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn resolve(&mut self, f: &RaFunc, env: &RegEnv, out: &mut RaOutput) -> Result<(), String> {
        let nv = f.vreg_class.len();
        if self.has_splits {
            self.group_pieces(nv);
        }
        if self.has_spills {
            if !self.has_splits {
                self.group_pieces(nv);
            }
            self.share_slots(f);
            self.params_wait_in_slot(f);
            if self.trim_reloads(f) {
                self.group_pieces(nv);
            }
        }
        let mut used = PRegSet::EMPTY;
        for it in &self.intervals {
            if it.reg != NO_REG {
                used.insert(PReg(it.reg));
            } else if !it.spilled {
                return Err(format!("internal: piece of %{} left unallocated", it.vreg));
            }
        }
        if !self.has_splits && !self.has_spills && f.args.is_empty() {
            self.transfers.clear();
            if !self.copy_insts.is_empty() {
                self.recolor(f, env, used);
            }
            out.edits.clear();
        } else {
            self.collect_transfers(f);
            self.recolor(f, env, used);
            self.resolve_edits(f, &mut out.edits)?;
        }
        for it in &self.intervals {
            if it.reg != NO_REG {
                out.used.insert(PReg(it.reg));
            }
        }

        // Operand allocations. When no interval was split or spilled, every
        // vreg has one register for its whole lifetime.
        out.allocs.resize(f.operands.len(), PReg(0));
        if !self.has_splits && !self.has_spills {
            for (oi, &op) in f.operands.iter().enumerate() {
                out.allocs[oi] = match op.reg.as_vreg() {
                    None => op.reg.to_preg(),
                    Some(v) => {
                        let id = self.vreg_interval[v.index()];
                        debug_assert!(id != NONE && self.intervals[id as usize].reg != NO_REG);
                        PReg(self.intervals[id as usize].reg)
                    }
                };
            }
        } else {
            // Instruction index `i` (and `pos`) is monotonic, so a per-vreg
            // forward cursor avoids binary searches in `child_at`.
            self.use_fill.clear();
            self.use_fill.extend_from_slice(&self.child_start[..nv]);
            for (i, ri) in f.insts.iter().enumerate() {
                for k in 0..ri.op_len as usize {
                    let oi = ri.op_start as usize + k;
                    let op = f.operands[oi];
                    out.allocs[oi] = match op.reg.as_vreg() {
                        None => op.reg.to_preg(),
                        Some(v) => {
                            let pos = match op.kind {
                                OperandKind::Use | OperandKind::EarlyDef => 2 * i as u32,
                                OperandKind::Def | OperandKind::TiedDef(_) => 2 * i as u32 + 1,
                            };
                            let vi = v.index();
                            let end = self.child_start[vi + 1] as usize;
                            let mut cur = self.use_fill[vi] as usize;
                            if cur + 1 < end {
                                while cur + 1 < end && self.child_starts[cur + 1] <= pos {
                                    cur += 1;
                                }
                                self.use_fill[vi] = cur as u32;
                            }
                            let c = self.child_order[cur];
                            let it = &self.intervals[c as usize];
                            if it.reg == NO_REG || !it.covers(pos) {
                                return Err(format!("internal: operand %{} at inst {i} has no register", v.0));
                            }
                            if op.kind == OperandKind::Use && !self.piece_read.is_empty() {
                                self.piece_read[c as usize] = true;
                            }
                            PReg(it.reg)
                        }
                    };
                }
            }
        }

        if self.has_spills && !self.piece_read.is_empty() {
            let mut is_base = if self.has_remat_base { vec![false; nv] } else { Vec::new() };
            if self.has_remat_base {
                for &b in &self.remat_base {
                    if b != NONE {
                        is_base[b as usize] = true;
                    }
                }
            }
            for v in 0..nv {
                let rematable = self.is_remat(v as u32) || (self.has_remat_base && self.remat_base[v] != NONE);
                if !rematable || (!is_base.is_empty() && is_base[v]) {
                    continue;
                }
                let dp = self.def_pos[v];
                if dp == NONE || (dp & 1) == 0 {
                    continue;
                }
                let def_inst = dp / 2;
                let ri = &f.insts[def_inst as usize];
                if ri.clobber != NO_CLOBBER {
                    continue;
                }
                let ops = &f.operands[ri.op_start as usize..ri.op_start as usize + ri.op_len as usize];
                let mut single_def = true;
                let mut saw_v = false;
                for op in ops {
                    if op.kind != OperandKind::Use {
                        if matches!(op.kind, OperandKind::Def | OperandKind::TiedDef(_))
                            && op.reg.as_vreg() == Some(VReg(v as u32))
                            && !saw_v
                        {
                            saw_v = true;
                        } else {
                            single_def = false;
                            break;
                        }
                    }
                }
                if !single_def || !saw_v || self.child_start[v] == self.child_start[v + 1] {
                    continue;
                }
                let first = self.child_at(v as u32, dp);
                if self.intervals[first as usize].reg != NO_REG && !self.piece_read[first as usize] {
                    out.dead_remat_defs.push((v as u32, def_inst));
                }
            }
        }

        out.num_spill_slots = self.num_slots;
        Ok(())
    }

    pub(crate) fn sequence_edits(&mut self, f: &RaFunc, edits: &mut Vec<Edit>) -> Result<usize, String> {
        edits.clear();
        self.build_raw_edits(f)?;
        if self.raw_edits.is_empty() {
            return Ok(0);
        }
        let mut wide_scratch = 0;
        self.pair_slots();
        let mut k = 0;
        while k < self.raw_edits.len() {
            let (gap, phase) = (self.raw_edits[k].0, self.raw_edits[k].1);
            let mut e = k;
            self.pm_in.clear();
            while e < self.raw_edits.len() && self.raw_edits[e].0 == gap && self.raw_edits[e].1 == phase {
                let r = self.raw_edits[e];
                let m = (r.2, r.3, r.4);
                if !self.pm_in.contains(&m) {
                    self.pm_in.push(m);
                }
                e += 1;
            }
            self.pm_out.clear();
            sequentialize_with_fanout(&self.pm_in, &mut self.pm_work, &mut self.pm_out);
            order_spill_moves(&mut self.pm_out);
            for &(from, to, class) in &self.pm_out {
                wide_scratch += (class.is_bank1() && (from == Loc::Scratch || to == Loc::Scratch)) as usize;
                edits.push(Edit { gap, from, to, class });
            }
            k = e;
        }
        Ok(wide_scratch)
    }
}

#[cfg(test)]
impl RegAllocator {
    pub(crate) fn dump(&self) -> String {
        let mut s = String::new();
        for (i, it) in self.intervals.iter().enumerate() {
            s += &format!(
                "int{i} %{} {:?} reg={} spilled={} uses={:?}\n",
                it.vreg,
                it.ranges.iter().map(|r| (r.from, r.to)).collect::<Vec<_>>(),
                it.reg,
                it.spilled,
                it.uses(&self.uses).iter().map(|u| (u >> 1, u & 1)).collect::<Vec<_>>()
            );
        }
        for (p, f) in self.fixed.iter().enumerate() {
            if !f.is_empty() {
                s += &format!("fixed p{p}: {:?}\n", f.iter().map(|r| (r.from, r.to)).collect::<Vec<_>>());
            }
        }
        s
    }
}

#[cfg(test)]
const _: () = {
    const fn assert_sync_unwind_safe<T: Sync + std::panic::RefUnwindSafe>() {}
    assert_sync_unwind_safe::<RegAllocator>();
};
