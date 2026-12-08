use std::cmp::Reverse;

use crate::allocator::RegAllocator;
use crate::ir::*;
use crate::reg::*;

impl RegAllocator {
    /// Indexes `copy_edges` per vreg, weighted by block (loop depth).
    pub(crate) fn build_copy_adj(&mut self, nv: usize) {
        self.copy_adj_start.clear();
        self.copy_adj_start.resize(nv + 1, 0);
        self.copy_adj.clear();
        if self.copy_edges.is_empty() {
            return;
        }
        for &(a, b, _) in &self.copy_edges {
            self.copy_adj_start[a as usize + 1] += 1;
            if b & PREG_TAG == 0 {
                self.copy_adj_start[b as usize + 1] += 1;
            }
        }
        for v in 0..nv {
            self.copy_adj_start[v + 1] += self.copy_adj_start[v];
        }
        self.copy_adj.resize(self.copy_adj_start[nv] as usize, (0, 0, 0));
        let mut fill = std::mem::take(&mut self.tmp_blocks);
        fill.clear();
        fill.extend_from_slice(&self.copy_adj_start[..nv]);
        for &(a, b, blk) in &self.copy_edges {
            let w = self.block_weight[blk as usize];
            self.copy_adj[fill[a as usize] as usize] = (b, w, blk);
            fill[a as usize] += 1;
            if b & PREG_TAG == 0 {
                self.copy_adj[fill[b as usize] as usize] = (a, w, blk);
                fill[b as usize] += 1;
            }
        }
        self.tmp_blocks = fill;
    }

    #[inline]
    pub(crate) fn copy_adj_of(&self, v: u32) -> &[(u32, u32, u32)] {
        match self.copy_adj_start.get(v as usize + 1) {
            Some(&e) => &self.copy_adj[self.copy_adj_start[v as usize] as usize..e as usize],
            None => &[],
        }
    }

    /// Registers that save copies if `vreg` takes them, best first: the
    /// registers of the vregs it is copied to or from (moves, block
    /// arguments and parameters, in both directions), and the fixed
    /// registers it is copied to or from, each weighted by the loop depth
    /// of the copy. A neighbour not allocated yet passes on, at half
    /// weight, the registers of its own allocated neighbours: a block
    /// argument reaches, through a parameter not allocated yet, the
    /// registers of the arguments of the other edges.
    pub(crate) fn affinity_hints(&self, vreg: u32, out: &mut Vec<(u8, u64)>) {
        out.clear();
        let add = |out: &mut Vec<(u8, u64)>, r: u8, w: u64| {
            if let Some(e) = out.iter_mut().find(|e| e.0 == r) {
                e.1 += w;
            } else {
                out.push((r, w));
            }
        };
        for &(n, w, _) in self.copy_adj_of(vreg).iter().take(MAX_HINT_NEIGHBORS) {
            let w = u64::from(w) * 2;
            if n & PREG_TAG != 0 {
                // A copy from or to a fixed register (an argument, a
                // result) stays a copy unless this choice removes it:
                // recoloring later only moves virtual pieces among
                // themselves.
                add(out, n as u8, w * FIXED_AFFINITY);
                continue;
            }
            let r = self.last_reg[n as usize];
            if r != NO_REG {
                add(out, r, w);
                continue;
            }
            for &(n2, w2, _) in self.copy_adj_of(n).iter().take(MAX_HINT_NEIGHBORS) {
                if n2 == vreg {
                    continue;
                }
                let r2 = if n2 & PREG_TAG != 0 { n2 as u8 } else { self.last_reg[n2 as usize] };
                if r2 != NO_REG {
                    add(out, r2, (w / 2).min(u64::from(w2)));
                }
            }
        }
        // Stable: on equal weight, the first neighbour (in program order) wins.
        out.sort_by_key(|e| Reverse(e.1));
    }

    /// Registers in which `vreg`, passed on an edge to a parameter whose
    /// register it cannot have, would close a cycle of moves on that edge:
    /// those of the other parameters there whose argument is in the
    /// register of `vreg`'s parameter (`a, b = b, a + b`). The cycle costs
    /// one move more, through the scratch register.
    ///
    /// Also says whether such an edge runs in a loop: there the cycle
    /// costs a move per turn, more than saving one more callee-saved
    /// register once.
    pub(crate) fn cycle_regs(&self, vreg: u32) -> (PRegSet, bool) {
        let mut set = PRegSet::EMPTY;
        let mut hot = false;
        for &(n, w, blk) in self.copy_adj_of(vreg).iter().take(MAX_HINT_NEIGHBORS) {
            if n & PREG_TAG != 0 {
                continue;
            }
            let rn = self.last_reg[n as usize];
            let (s, l) = self.edge_range[blk as usize];
            let pairs = &self.edge_pairs[s as usize..(s + l) as usize];
            if rn == NO_REG || !pairs.contains(&(vreg, n)) {
                continue;
            }
            for &(a, q) in pairs.iter().take(4 * MAX_HINT_NEIGHBORS) {
                if q != n && self.last_reg[a as usize] == rn {
                    let r = self.last_reg[q as usize];
                    if r != NO_REG && r != rn {
                        set.insert(PReg(r));
                        hot |= w > 1;
                    }
                }
            }
        }
        (set, hot)
    }

    pub(crate) fn class_root(&self, mut v: u32) -> u32 {
        while self.copy_class[v as usize] != v {
            v = self.copy_class[v as usize];
        }
        v
    }

    pub(crate) fn union_copies(&mut self, a: u32, b: u32) {
        let cc = &mut self.copy_class;
        // Path halving keeps the trees flat.
        let mut find = |mut v: u32| {
            while cc[v as usize] != v {
                let g = cc[cc[v as usize] as usize];
                cc[v as usize] = g;
                v = g;
            }
            v
        };
        let (ra, rb) = (find(a), find(b));
        if ra != rb {
            let (lo, hi) = if ra < rb { (ra, rb) } else { (rb, ra) };
            cc[hi as usize] = lo;
        }
    }

    /// The register the copy class of `vreg` would like: the register of
    /// the first member allocated, else the fixed hint of a member. (A
    /// fixed hint first would pull the whole class towards, say, the
    /// register of one call result, away from where its other members
    /// already are.)
    #[inline]
    pub(crate) fn class_hint(&self, vreg: u32) -> Option<PReg> {
        let r = self.class_root(vreg) as usize;
        let h = if self.class_reg[r] != NO_REG { self.class_reg[r] } else { self.class_pref[r] };
        (h != NO_REG).then_some(PReg(h))
    }

    #[inline]
    pub(crate) fn push_unhandled(&mut self, id: u32) {
        let s = self.intervals[id as usize].start();
        self.unhandled.push(Reverse((s as u64) << 32 | id as u64));
    }

    pub(crate) fn hint_for(&self, vreg: u32) -> Option<PReg> {
        let h = self.hint_preg[vreg as usize];
        if h != NO_REG {
            return Some(PReg(h));
        }
        let hv = self.hint_vreg[vreg as usize];
        if hv != NONE {
            let r = self.last_reg[hv as usize];
            if r != NO_REG {
                return Some(PReg(r));
            }
            // Not allocated yet: use its own fixed-register hint, if any.
            let h2 = self.hint_preg[hv as usize];
            if h2 != NO_REG {
                return Some(PReg(h2));
            }
            // Nor has it a fixed register: follow its own hint one step.
            // A block argument reaches, through the parameter that is not
            // allocated yet, the register of the argument of another edge:
            // the parameter can then take the register of both, and
            // neither edge moves anything.
            let hv2 = self.hint_vreg[hv as usize];
            if hv2 != NONE && hv2 != vreg {
                let r = self.last_reg[hv2 as usize];
                if r != NO_REG {
                    return Some(PReg(r));
                }
            }
        }
        None
    }

    /// Declare callee-saved register pairs that the frame prologue saves and
    /// restores together (e.g. AArch64 `stp`/`ldp` pairs), so once either
    /// register in a pair is used its mate incurs no extra prologue/epilogue cost.
    ///
    /// Panics if a register is out of range, is not callee-saved in `env`,
    /// or appears more than once.
    pub fn set_callee_pairs(&mut self, pairs: &'static [(PReg, PReg)], env: &RegEnv) {
        let mut seen = PRegSet::EMPTY;
        for reg in pairs.iter().flat_map(|&(a, b)| [a, b]) {
            assert!(reg.0 < 128, "callee-pair register out of range: {}", reg.0);
            assert!(env.callee_saved.contains(reg), "callee-pair register is not callee-saved: {}", reg.0);
            assert!(!seen.contains(reg), "duplicate callee-pair register: {}", reg.0);
            seen.insert(reg);
        }
        self.callee_pairs = pairs;
    }

    #[inline]
    pub(crate) fn callee_mate(&self, reg: PReg) -> Option<PReg> {
        for &(a, b) in self.callee_pairs {
            if reg == a {
                return Some(b);
            }
            if reg == b {
                return Some(a);
            }
        }
        None
    }

    pub(crate) fn assign(&mut self, id: u32, reg: PReg, env: &RegEnv) {
        let it = &mut self.intervals[id as usize];
        it.reg = reg.0;
        let v = it.vreg;
        self.last_reg[v as usize] = reg.0;
        let r = self.class_root(v) as usize;
        if self.class_reg[r] == NO_REG {
            self.class_reg[r] = reg.0;
        }
        if env.callee_saved.contains(reg) {
            self.used_callee.insert(reg);
            if let Some(mate) = self.callee_mate(reg).filter(|&mate| env.callee_saved.contains(mate)) {
                self.used_callee.insert(mate);
            }
        }
    }

    pub(crate) fn slot_of(&mut self, vreg: u32, class: RegClass) -> u32 {
        if self.is_remat(vreg) {
            return NONE;
        }
        if self.spill_slot[vreg as usize] == NONE {
            let s = self.new_slot(class);
            self.spill_slot[vreg as usize] = s;
        }
        self.spill_slot[vreg as usize]
    }

    /// A fresh spill slot for a value of `class` (8-byte units; vector slots
    /// are 16-byte aligned; `color_spill_slots` compacts all buckets afterward).
    pub(crate) fn new_slot(&mut self, class: RegClass) -> u32 {
        let units = class.slot_units();
        if units > 1 {
            self.num_slots = self.num_slots.next_multiple_of(2);
        }
        let s = self.num_slots;
        self.num_slots += units;
        s
    }

    #[inline]
    pub(crate) fn is_remat(&self, vreg: u32) -> bool {
        self.remat_flags.get(vreg as usize).copied().unwrap_or(false)
    }

    /// True when `vreg` is a 1-input remat candidate whose base covers all of
    /// its uses and currently sits in a register without having been spilled.
    #[inline]
    pub(crate) fn is_cheap_remat_base(&self, vreg: u32) -> bool {
        if !self.has_remat_base {
            return false;
        }
        let base = self.remat_base[vreg as usize];
        base != NONE
            && self.remat_base_covers[vreg as usize]
            && self.spill_slot[base as usize] == NONE
            && self.last_reg[base as usize] != NO_REG
    }

    /// Where a value sitting in its spill location lives.
    #[inline]
    pub(crate) fn spill_loc(&self, vreg: u32) -> Loc {
        if self.is_remat(vreg) { Loc::Remat(vreg) } else { Loc::Stack(self.spill_slot[vreg as usize]) }
    }

    pub(crate) fn allocate_bank(&mut self, bank: usize, env: &RegEnv) -> Result<(), String> {
        if self.bank_count[bank] == 0 {
            return Ok(());
        }
        let regs: &[PReg] = &env.allocatable[bank];
        self.unhandled.clear();
        self.unhandled_init.clear();
        let mut sorted = true;
        let mut prev_k = 0u64;
        for id in 0..self.intervals.len() as u32 {
            let it = &self.intervals[id as usize];
            if it.class.bank() == bank {
                let k = (it.start() as u64) << 32 | id as u64;
                if k < prev_k {
                    sorted = false;
                }
                prev_k = k;
                self.unhandled_init.push(k);
            }
        }
        if !sorted {
            self.unhandled_init.sort_unstable();
        }
        let mut init_idx = 0usize;
        self.active.clear();
        self.inactive.clear();
        self.min_active_to = u32::MAX;
        self.min_inactive_from = u32::MAX;
        loop {
            let k = if self.unhandled.is_empty() {
                if init_idx >= self.unhandled_init.len() {
                    break;
                }
                let k = self.unhandled_init[init_idx];
                init_idx += 1;
                k
            } else if init_idx < self.unhandled_init.len()
                && self.unhandled_init[init_idx] < self.unhandled.peek().unwrap().0
            {
                let k = self.unhandled_init[init_idx];
                init_idx += 1;
                k
            } else {
                self.unhandled.pop().unwrap().0
            };
            let id = k as u32;
            let pos = ((k >> 32) as u32) & !1;
            // Update active / inactive sets only when at least one entry can
            // expire or become active at `pos`.
            if pos >= self.min_active_to {
                let mut next_min_to = u32::MAX;
                let mut i = 0;
                while i < self.active.len() {
                    let e = self.active[i];
                    if e.cur_to > pos {
                        if e.cur_to < next_min_to {
                            next_min_to = e.cur_to;
                        }
                        i += 1;
                        continue;
                    }
                    if e.single {
                        self.active.swap_remove(i);
                        continue;
                    }
                    let it = &mut self.intervals[e.id as usize];
                    let k = seek_hint(&it.ranges, it.scan, pos);
                    it.scan = k as u32;
                    if k == it.ranges.len() {
                        self.active.swap_remove(i);
                    } else if it.ranges[k].from > pos {
                        let nf = it.ranges[k].from;
                        self.active.swap_remove(i);
                        self.inactive.push(InactiveEntry {
                            id: e.id,
                            next_from: nf,
                            reg: e.reg,
                        });
                        if nf < self.min_inactive_from {
                            self.min_inactive_from = nf;
                        }
                    } else {
                        let ct = it.ranges[k].to;
                        self.active[i].cur_to = ct;
                        if ct < next_min_to {
                            next_min_to = ct;
                        }
                        i += 1;
                    }
                }
                self.min_active_to = next_min_to;
            }
            if pos >= self.min_inactive_from {
                let mut next_min_from = u32::MAX;
                let mut i = 0;
                while i < self.inactive.len() {
                    let e = self.inactive[i];
                    if e.next_from > pos {
                        if e.next_from < next_min_from {
                            next_min_from = e.next_from;
                        }
                        i += 1;
                        continue;
                    }
                    let it = &mut self.intervals[e.id as usize];
                    let k = seek_hint(&it.ranges, it.scan, pos);
                    it.scan = k as u32;
                    if k == it.ranges.len() {
                        self.inactive.swap_remove(i);
                    } else if it.ranges[k].from <= pos {
                        let ct = it.ranges[k].to;
                        self.inactive.swap_remove(i);
                        self.active.push(ActiveEntry {
                            id: e.id,
                            cur_to: ct,
                            reg: e.reg,
                            single: it.ranges.len() == 1,
                        });
                        if ct < self.min_active_to {
                            self.min_active_to = ct;
                        }
                    } else {
                        let nf = it.ranges[k].from;
                        self.inactive[i].next_from = nf;
                        if nf < next_min_from {
                            next_min_from = nf;
                        }
                        i += 1;
                    }
                }
                self.min_inactive_from = next_min_from;
            }
            if !self.try_alloc_free(id, regs, env) {
                self.alloc_blocked(id, regs, env)?;
            }
            let it = &self.intervals[id as usize];
            if it.reg != NO_REG {
                let ct = it.ranges[0].to;
                self.active.push(ActiveEntry {
                    id,
                    cur_to: ct,
                    reg: it.reg,
                    single: it.ranges.len() == 1,
                });
                if ct < self.min_active_to {
                    self.min_active_to = ct;
                }
            }
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn std_mask_for(&self, class: RegClass) -> PRegSet {
        if class.is_vector() {
            self.std_clobber_mask.union(self.std_vec_clobber_mask)
        } else {
            self.std_clobber_mask
        }
    }

    #[inline]
    pub(crate) fn next_std_clobber(&self, scan: &mut [u32], cur: &Interval, start: u32, limit: u32) -> Option<u32> {
        if limit <= start || self.std_clobbers.first().is_none_or(|x| x.from >= cur.end().min(limit)) {
            return None;
        }
        Self::fixed_hinted(scan, &self.std_clobbers, 2 * PREG_LIMIT as usize, cur, start, limit)
    }

    /// First position `>= start` (below `limit`) where `cur` intersects an
    /// explicit fixed range of `r` (excluding the shared `std_clobbers` list).
    #[inline]
    pub(crate) fn next_explicit_fixed_below(&self, scan: &mut [u32], r: PReg, cur: &Interval, start: u32, limit: u32) -> Option<u32> {
        if limit <= start {
            return None;
        }
        // Sorted by start: a list that starts after `cur` ends misses it.
        let end = cur.end();
        let a = if self.fixed_nonempty.contains(r) {
            let fx = &self.fixed[r.index()];
            if fx.first().is_none_or(|x| x.from >= end) { None } else { Self::fixed_hinted(scan, fx, r.index(), cur, start, limit) }
        } else {
            None
        };
        if !cur.class.is_vector() || !self.fixed_vec_nonempty.contains(r) {
            return a;
        }
        let fv = &self.fixed_vec[r.index()];
        let limit = a.unwrap_or(limit);
        if limit <= start {
            return a;
        }
        let b = if fv.first().is_none_or(|x| x.from >= end) { None } else { Self::fixed_hinted(scan, fv, PREG_LIMIT as usize + r.index(), cur, start, limit) };
        b.or(a)
    }

    /// [`next_intersection_below`] of the fixed list `fx` with hint `slot`.
    #[inline]
    pub(crate) fn fixed_hinted(scan: &mut [u32], fx: &[Range], slot: usize, cur: &Interval, start: u32, limit: u32) -> Option<u32> {
        let hint = scan.get_mut(slot);
        let k = seek_hint(fx, hint.as_deref().copied().unwrap_or(0), start);
        if let Some(h) = hint {
            *h = k as u32;
        }
        next_intersection_hinted(fx, k as u32, &cur.ranges, start, limit)
    }

    /// A whole-piece assignment can share the fixed range created by its
    /// outgoing copy. Prefix allocation still respects the original fixed
    /// range, so the hint cannot introduce an extra split at a clobber.
    #[inline]
    pub(crate) fn conflicts_with_fixed(&self, r: PReg, it: &Interval) -> bool {
        if self.std_mask_for(it.class).contains(r)
            && self.next_std_clobber(&mut [], it, it.start(), it.end()).is_some()
        {
            return true;
        }
        self.conflicts_with_explicit_fixed_scan(&mut [], r, it)
    }

    #[inline]
    pub(crate) fn conflicts_with_explicit_fixed_scan(&self, scan: &mut [u32], r: PReg, it: &Interval) -> bool {
        let Some(pos) = self.next_explicit_fixed_below(scan, r, it, it.start(), u32::MAX) else { return false };
        let Some(copy) = self.fixed_copy[it.vreg as usize] else { return true };
        copy.reg != r
            || pos < copy.range.from
            || pos >= copy.range.to
            || next_intersection(&self.fixed[r.index()], &it.ranges, copy.range.to).is_some()
    }

    pub(crate) fn try_alloc_free(&mut self, id: u32, regs: &[PReg], env: &RegEnv) -> bool {
        let lazy = std::mem::take(&mut self.intervals[id as usize].lazy_until);
        let cur = &self.intervals[id as usize];
        let start = cur.start();
        let end = cur.end();
        let single_range = cur.ranges.len() == 1;
        // Fast path: track whole-interval register conflicts in a 16-byte bitset
        // instead of filling a 512-byte `free_until` array on every interval.
        let mut scan = std::mem::take(&mut self.fixed_scan);
        let std_mask = self.std_mask_for(cur.class);
        let std_hit = if !std_mask.is_empty() { self.next_std_clobber(&mut scan, cur, start, end) } else { None };
        let mut blocked = if std_hit.is_some() { std_mask } else { PRegSet::EMPTY };
        for &e in &self.active {
            let pr = PReg(e.reg);
            if blocked.contains(pr) {
                continue;
            }
            if e.cur_to > start {
                blocked.insert(pr);
            } else if !e.single {
                let it = &self.intervals[e.id as usize];
                let k = it.scan as usize;
                if k + 1 < it.ranges.len() {
                    if single_range {
                        if it.ranges[k + 1].from < end {
                            blocked.insert(pr);
                        }
                    } else if next_intersection_hinted(&it.ranges, it.scan + 1, &cur.ranges, start, end).is_some() {
                        blocked.insert(pr);
                    }
                }
            }
        }
        if end > self.min_inactive_from {
            for &e in &self.inactive {
                let pr = PReg(e.reg);
                if blocked.contains(pr) || e.next_from >= end {
                    continue;
                }
                if single_range {
                    blocked.insert(pr);
                } else {
                    let it = &self.intervals[e.id as usize];
                    if next_intersection_hinted(&it.ranges, it.scan, &cur.ranges, start, end).is_some() {
                        blocked.insert(pr);
                    }
                }
            }
        }
        let mut whole = |r: PReg| {
            !blocked.contains(r) && !self.conflicts_with_explicit_fixed_scan(&mut scan, r, cur)
        };
        let reuse_avoid_reg = (cur.start() == self.def_pos[cur.vreg as usize])
            .then(|| self.reuse_avoid.get(cur.vreg as usize).copied().unwrap_or(NONE))
            .filter(|&av| av != NONE)
            .map(|av| self.last_reg[av as usize])
            .filter(|&p| p != NO_REG)
            .map(PReg);
        let mut hints = Vec::new();
        self.affinity_hints(cur.vreg, &mut hints);
        for &(h, _) in &hints {
            let h = PReg(h);
            if reuse_avoid_reg != Some(h) && regs.contains(&h) && whole(h) {
                self.fixed_scan = scan;
                self.assign(id, h, env);
                return true;
            }
        }
        if let Some(h) = self.hint_for(cur.vreg)
            && reuse_avoid_reg != Some(h)
            && regs.contains(&h)
            && whole(h)
        {
            self.fixed_scan = scan;
            self.assign(id, h, env);
            return true;
        }
        // The class register saves no copy by itself (no copy joins `cur`
        // to the member that has it), and in a register that closes a
        // cycle of moves it costs one.
        let (mut avoid, hot_cycle) = self.cycle_regs(cur.vreg);
        if let Some(pr) = reuse_avoid_reg {
            avoid.insert(pr);
        }
        if let Some(h) = self.class_hint(cur.vreg)
            && regs.contains(&h)
            && !avoid.contains(h)
            && whole(h)
        {
            self.fixed_scan = scan;
            self.assign(id, h, env);
            return true;
        }
        // No copy to save: the first free register that costs no new
        // save, else the first free one; among those, preferably not one
        // that closes a cycle of moves (see `cycle_regs`) or triggers a
        // hot-loop scratch bounce, which outweighs a new callee save.
        let hot_avoid = hot_cycle
            || (reuse_avoid_reg.is_some()
                && self.block_weight[self.def_block[cur.vreg as usize] as usize] > 1);
        let (save_cost, cycle_cost) = if hot_avoid { (2, 3) } else { (2, 1) };
        let mut pick: Option<(u8, PReg)> = None;
        for &r in regs {
            let rank = save_cost * u8::from(env.callee_saved.contains(r) && !self.used_callee.contains(r)) + cycle_cost * u8::from(avoid.contains(r));
            if pick.is_some_and(|(b, _)| b <= rank) {
                continue;
            }
            if whole(r) {
                pick = Some((rank, r));
                if rank == 0 {
                    break;
                }
            }
        }
        if let Some((_, r)) = pick {
            self.fixed_scan = scan;
            self.assign(id, r, env);
            return true;
        }
        // Fallback: no single register covers `[start, end)`. Compute exact
        // `free_until` positions for partial-prefix allocation or lazy spilling.
        let mut free_until = [u32::MAX; PREG_LIMIT as usize];
        for &e in &self.active {
            let r = e.reg as usize;
            let fu = free_until[r];
            if fu <= start {
                continue;
            }
            if e.cur_to > start {
                free_until[r] = start;
            } else if !e.single {
                let it = &self.intervals[e.id as usize];
                let k = it.scan as usize;
                if k + 1 < it.ranges.len() {
                    if single_range {
                        let lo = it.ranges[k + 1].from;
                        if lo < end && lo < fu {
                            free_until[r] = lo;
                        }
                    } else if let Some(p) = next_intersection_hinted(&it.ranges, it.scan + 1, &cur.ranges, start, fu) {
                        free_until[r] = p;
                    }
                }
            }
        }
        if end > self.min_inactive_from {
            for &e in &self.inactive {
                let r = e.reg as usize;
                let fu = free_until[r];
                if fu <= start || e.next_from >= fu || e.next_from >= end {
                    continue;
                }
                if single_range {
                    free_until[r] = e.next_from;
                } else {
                    let it = &self.intervals[e.id as usize];
                    if let Some(p) = next_intersection_hinted(&it.ranges, it.scan, &cur.ranges, start, fu) {
                        free_until[r] = p;
                    }
                }
            }
        }
        for &r in regs {
            if let Some(p) = std_hit
                && std_mask.contains(r)
                && p < free_until[r.index()]
            {
                free_until[r.index()] = p;
            }
            if let Some(p) = self.next_explicit_fixed_below(&mut scan, r, cur, start, free_until[r.index()]) {
                free_until[r.index()] = p;
            }
        }
        self.fixed_scan = scan;
        let cur = &self.intervals[id as usize];
        if lazy != 0 && !regs.iter().any(|r| free_until[r.index()] >= end.min(lazy)) {
            // No register is free through the loop: wait in the slot.
            if let Some(fu) = cur.next_reg_use(&self.uses, start)
                && (fu & !1) > start
            {
                let (vreg, class) = (cur.vreg, cur.class);
                self.slot_of(vreg, class);
                let child = self.split(id, fu & !1);
                self.intervals[id as usize].spilled = true;
                self.has_spills = true;
                if child != NONE {
                    self.push_unhandled(child);
                }
                return true;
            }
        }
        // Partial: register free for the longest prefix. Break ties toward
        // the register's copy/class hint to avoid an extra move at the split.
        let hint = self.hint_for(cur.vreg).or_else(|| self.class_hint(cur.vreg));
        let mut best = regs[0];
        for &r in regs {
            let (fu, bfu) = (free_until[r.index()], free_until[best.index()]);
            if fu > bfu || (fu == bfu && Some(r) == hint) {
                best = r;
            }
        }
        let eff = free_until[best.index()] & !1;
        if eff <= start {
            return false;
        }
        // A register for a prefix without any use only adds moves (and
        // reloads inside loops): let `alloc_blocked` spill or evict instead.
        let cur = &self.intervals[id as usize];
        if cur.next_reg_use(&self.uses, start).is_none_or(|u| u >= eff) {
            return false;
        }
        // A split inside a loop that `cur` already lives at the entry of
        // (a loop-carried or invariant value losing its register, typically
        // at a call clobber) moves it on every turn: evict instead.
        if eff < end {
            let h = self.loop_inner[self.inst_block[(eff / 2) as usize] as usize];
            if h != NONE && cur.covers(self.block_start[h as usize]) {
                return false;
            }
        }
        self.assign(id, best, env);
        let child = self.split(id, eff);
        if child != NONE {
            self.push_unhandled(child);
        }
        true
    }

    /// The next use of piece `it` that needs a register, at or after
    /// `start`, as the program runs: a value that lives around a loop that
    /// `start` is in, and is used in it before `start`, is used again on
    /// the next turn, however far its next use in the linear order is
    /// (after the loop, or never). Such a use counts as lying past the
    /// nearest jump back to the loop's header (for an enclosing loop: past
    /// its end) by its distance from the header. Without this the value
    /// that a loop reads on every turn is the first one evicted in it, and
    /// every back edge reloads it.
    pub(crate) fn next_use_around(&self, it: &Interval, start: u32) -> u32 {
        let u = it.next_reg_use(&self.uses, start).unwrap_or(u32::MAX);
        let b = self.inst_block[(start / 2) as usize] as usize;
        let mut h = self.loop_inner[b];
        let mut back = if h != NONE { self.back_pos[b] } else { NONE };
        while h != NONE {
            let hs = self.block_start[h as usize];
            let he = if back != NONE { back } else { self.block_start.get(self.loop_end[h as usize] as usize + 1).copied().unwrap_or(2 * self.inst_block.len() as u32) };
            back = NONE;
            if u < he {
                break;
            }
            if it.covers(hs) {
                let us = &self.uses[self.use_start[it.vreg as usize] as usize..self.use_start[it.vreg as usize + 1] as usize];
                let k = us.partition_point(|&x| (x >> 1) < hs);
                if let Some(&x) = us[k..].iter().find(|&&x| x & 1 != 0)
                    && (x >> 1) < start
                {
                    return u.min(he.saturating_add((x >> 1) - hs));
                }
            }
            h = self.loop_parent[h as usize];
        }
        u
    }

    /// Populates per-vreg hotness summaries lazily on the first spill eviction
    /// (`alloc_blocked`), adding zero overhead for functions that never spill.
    pub(crate) fn ensure_vreg_weights(&mut self) {
        if self.vreg_weights_ready {
            return;
        }
        self.vreg_weights_ready = true;
        let nv = self.def_pos.len();
        self.vreg_use_weight.clear();
        self.vreg_use_weight.resize(nv, 0);
        self.vreg_max_weight.clear();
        self.vreg_max_weight.resize(nv, 0);
        self.vreg_hot_flags.clear();
        self.vreg_hot_flags.resize(nv, 0);
        let has_loops = self.has_loops;
        for v in 0..nv {
            let s = self.use_start[v] as usize;
            let e = self.use_start[v + 1] as usize;
            let mut sum = 0u32;
            let mut max_w = 0u32;
            let mut flags = 0u8;
            for &u in &self.uses[s..e] {
                if u & 1 != 0 {
                    let b = self.inst_block[(u >> 2) as usize] as usize;
                    let w = self.block_weight[b];
                    sum = sum.saturating_add(w);
                    if w > max_w {
                        max_w = w;
                    }
                    if has_loops && self.loop_end[b] != NONE {
                        flags |= VREG_USED_IN_HEADER;
                    }
                }
            }
            if has_loops {
                let db = self.def_block[v];
                if db != NONE {
                    let ls = self.livein_start[v] as usize;
                    let le = self.livein_start[v + 1] as usize;
                    if self.loop_end[db as usize] != NONE && self.def_pos[v] == self.block_start[db as usize] {
                        // Block parameter of a loop header (loop-carried phi).
                        flags |= VREG_LOOP_CARRIED;
                        sum = sum.saturating_add(self.block_weight[db as usize]);
                    } else if (self.loop_end[db as usize] != NONE && ls < le)
                        || self.livein[ls..le].iter().any(|&b| self.loop_end[b as usize] != NONE)
                    {
                        flags |= VREG_LOOP_CARRIED;
                    }
                }
            }
            self.vreg_use_weight[v] = sum;
            self.vreg_max_weight[v] = max_w;
            self.vreg_hot_flags[v] = flags;
        }
    }

    /// Eviction cost tier of `v` relative to an interval starting in `cur_b`
    /// (with block weight `w_cur` and innermost loop `cur_loop`):
    /// - `0`: rematerializable constant, or only used in strictly colder blocks
    /// - `1`: normal (same-depth value in a non-branching loop or loop header,
    ///   or non-hot local temporary)
    /// - `2`: hotter than `cur_b`, or hot loop-carried value when `cur_b` is a
    ///   non-header arm of a branching loop (avoid evicting)
    #[inline]
    pub(crate) fn hot_tier(&self, v: u32, w_cur: u32, cur_b: usize, cur_loop: u32) -> u8 {
        let mw = self.vreg_max_weight[v as usize];
        if self.is_remat(v) {
            return if w_cur == 0 && mw >= 4 {
                2
            } else if mw > w_cur {
                1
            } else {
                0
            };
        }
        if mw <= w_cur && self.is_cheap_remat_base(v) {
            return 0;
        }
        if mw < w_cur {
            return 0;
        }
        if mw > w_cur {
            return 2;
        }
        // Only protect same-depth loop-carried values over local temporaries
        // when `cur_b` is a non-header block of a branching loop (e.g. a rare
        // VM-dispatch or parser switch arm). Inside a loop header or a
        // non-branching loop every instruction runs on every turn, so Belady's
        // furthest-next-use rule must remain in effect to avoid spilling
        // short-lived temporaries ahead of dormant loop-carried values.
        if w_cur >= 4
            && cur_loop != NONE
            && cur_b != cur_loop as usize
            && self.loop_branching[cur_loop as usize]
        {
            let flags = self.vreg_hot_flags[v as usize];
            if flags & VREG_LOOP_CARRIED != 0 {
                let uw = self.vreg_use_weight[v as usize];
                if uw > w_cur.saturating_mul(2) || flags & VREG_USED_IN_HEADER != 0 {
                    return 2;
                }
            }
        }
        1
    }

    pub(crate) fn alloc_blocked(&mut self, id: u32, regs: &[PReg], env: &RegEnv) -> Result<(), String> {
        self.ensure_vreg_weights();
        let mut use_pos = [u32::MAX; PREG_LIMIT as usize];
        let mut block_pos = [u32::MAX; PREG_LIMIT as usize];
        let mut reg_tier = [0u8; PREG_LIMIT as usize];
        let mut reg_has_vreg = [false; PREG_LIMIT as usize];
        let mut reg_max_weight = [0u32; PREG_LIMIT as usize];
        let mut reg_use_weight = [0u32; PREG_LIMIT as usize];
        let (start, end, first_use, vreg, class) = {
            let cur = &self.intervals[id as usize];
            (cur.start(), cur.end(), cur.next_reg_use(&self.uses, cur.start()), cur.vreg, cur.class)
        };
        let cur_b = self.inst_block[(start / 2) as usize] as usize;
        let w_cur = self.block_weight[cur_b];
        let cur_loop = self.loop_inner[cur_b];
        // Check uses from `start & !1` so an active interval used at the same
        // instruction as an odd `Def` (`2i + 1`) is never evicted and forced
        // back to `2i` in a ping-pong loop.
        let use_from = start & !1;
        {
            let cur = &self.intervals[id as usize];
            for a in self.active.iter().map(|e| e.id).chain(self.inactive.iter().map(|e| e.id)) {
                let it = &self.intervals[a as usize];
                if next_intersection_hinted(&it.ranges, it.scan, &cur.ranges, start, u32::MAX).is_some() {
                    let u = self.next_use_around(it, use_from);
                    let r = it.reg as usize;
                    use_pos[r] = use_pos[r].min(u);
                    reg_has_vreg[r] = true;
                    let tier = self.hot_tier(it.vreg, w_cur, cur_b, cur_loop);
                    if tier > reg_tier[r] {
                        reg_tier[r] = tier;
                    }
                    if tier >= 2 {
                        let mw = self.vreg_max_weight[it.vreg as usize];
                        let uw = self.vreg_use_weight[it.vreg as usize];
                        if (mw, uw) > (reg_max_weight[r], reg_use_weight[r]) {
                            reg_max_weight[r] = mw;
                            reg_use_weight[r] = uw;
                        }
                    }
                }
            }
            let mut scan = std::mem::take(&mut self.fixed_scan);
            let std_mask = self.std_mask_for(cur.class);
            let std_hit = if !std_mask.is_empty() { self.next_std_clobber(&mut scan, cur, start, end) } else { None };
            for &r in regs {
                let mut p = if std_mask.contains(r) { std_hit } else { None };
                let lim = p.unwrap_or(u32::MAX);
                if let Some(q) = self.next_explicit_fixed_below(&mut scan, r, cur, start, lim) {
                    p = Some(q);
                }
                if let Some(p) = p {
                    block_pos[r.index()] = block_pos[r.index()].min(p);
                    use_pos[r.index()] = use_pos[r.index()].min(p);
                }
            }
            self.fixed_scan = scan;
        }
        for &r in regs {
            let ri = r.index();
            if block_pos[ri] != u32::MAX && (block_pos[ri] & !1) <= start {
                use_pos[ri] = 0;
            }
            // A register that forces `cur` to split at a future fixed range /
            // clobber (or has no virtual occupant) should not outrank tier-1
            // victims, preserving loop-split avoidance at call clobbers.
            if (!reg_has_vreg[ri] || block_pos[ri] < end) && reg_tier[ri] < 1 {
                reg_tier[ri] = 1;
            }
        }
        let Some(fu) = first_use else {
            // No use needs a register: spill the whole interval.
            self.slot_of(vreg, class);
            self.intervals[id as usize].spilled = true;
            self.has_spills = true;
            return Ok(());
        };
        let hint = self.hint_for(vreg);
        let mut best = None;
        for &r in regs {
            let ri = r.index();
            let up = use_pos[ri];
            if up <= fu {
                continue;
            }
            let tier = reg_tier[ri];
            let (t2_mw, t2_uw) = if tier >= 2 { (reg_max_weight[ri], reg_use_weight[ri]) } else { (0, 0) };
            let key = (tier, t2_mw, t2_uw, Reverse(up), Some(r) != hint);
            if best.is_none_or(|(_, bk)| key < bk) {
                best = Some((r, key));
            }
        }
        let spill_cur = match best {
            None => true,
            Some((reg, (best_tier, _, _, _, _))) if (fu & !1) > start => {
                let ri = reg.index();
                if w_cur == 0 && best_tier >= 2 {
                    // Cold block: never evict a hot/loop interval when `cur`
                    // does not require a register at `start`.
                    true
                } else if (self.is_remat(vreg) || (self.vreg_max_weight[vreg as usize] <= w_cur && self.is_cheap_remat_base(vreg))) && best_tier >= 1 {
                    // Rematerializing `cur` at `fu` avoids a stack spill.
                    true
                } else if best_tier >= 2 {
                    // Every candidate holds a hot/loop-carried value: prefer
                    // spilling `cur` when `cur` is lower-tier, in a lower-weight
                    // block, or in a non-header arm with strictly lower use weight.
                    let cur_tier = self.hot_tier(vreg, w_cur, cur_b, cur_loop);
                    let cur_mw = self.vreg_max_weight[vreg as usize];
                    let cur_uw = self.vreg_use_weight[vreg as usize];
                    cur_tier < 2
                        || cur_mw < reg_max_weight[ri]
                        || (cur_b != cur_loop as usize
                            && cur_mw == reg_max_weight[ri]
                            && cur_uw < reg_use_weight[ri])
                } else {
                    false
                }
            }
            Some(_) => false,
        };
        if spill_cur {
            // Every register is needed before `cur` needs one, or every
            // candidate is hotter than `cur` and `cur` can wait in a spill
            // slot until its first register use.
            if (fu & !1) <= start {
                return Err(format!(
                    "no register available for vreg %{vreg} at position {start} (too many simultaneously live operands)"
                ));
            }
            let (sp, lazy) = self.reload_pos((start & !1) + 2, fu);
            self.slot_of(vreg, class);
            let child = self.split(id, sp);
            self.intervals[id as usize].spilled = true;
            self.has_spills = true;
            if child != NONE {
                self.intervals[child as usize].lazy_until = lazy;
                self.push_unhandled(child);
            }
            return Ok(());
        }
        let reg = best.unwrap().0;
        self.assign(id, reg, env);
        if block_pos[reg.index()] < end {
            let child = self.split(id, block_pos[reg.index()] & !1);
            if child != NONE {
                self.push_unhandled(child);
            }
        }
        // Evict the other intervals in `reg` that intersect `cur`.
        let mut victims: Vec<u32> = Vec::new();
        {
            let cur = &self.intervals[id as usize];
            for (a, ar) in self.active.iter().map(|e| (e.id, e.reg)).chain(self.inactive.iter().map(|e| (e.id, e.reg))) {
                if ar == reg.0 {
                    let it = &self.intervals[a as usize];
                    if next_intersection_hinted(&it.ranges, it.scan, &cur.ranges, start, u32::MAX).is_some() {
                        victims.push(a);
                    }
                }
            }
        }
        for v in victims {
            self.split_and_spill(v, start);
        }
        Ok(())
    }

    /// `p` (at most `limit`), or the end of the outermost loop around it
    /// that ends at or before `limit`.
    #[inline]
    pub(crate) fn after_loops(&self, p: u32, limit: u32) -> u32 {
        let p = p.min(limit);
        let Some(&b) = self.inst_block.get((p / 2) as usize) else { return p };
        let mut q = p;
        let mut h = self.loop_inner[b as usize];
        while h != NONE {
            let e = self.loop_end[h as usize] as usize + 1;
            let end = self.block_start.get(e).copied().unwrap_or(u32::MAX);
            if end > limit {
                break;
            }
            q = q.max(end);
            h = self.loop_parent[h as usize];
        }
        q
    }

    /// Splits `id` at `pos` (rounded down to a gap); the part after the split
    /// lives on the stack until its next register use, from where it is
    /// re-queued for allocation.
    pub(crate) fn split_and_spill(&mut self, id: u32, pos: u32) {
        // Spill as early as possible: right after the last register use
        // before `pos`. The value is already in its slot (stored at the
        // definition), so this costs nothing and avoids reloading a value
        // that is about to be evicted anyway (e.g. at a loop entry).
        let pe = pos & !1;
        let p = {
            let it = &self.intervals[id as usize];
            match it.uses(&self.uses).iter().rev().filter(|&&u| u & 1 != 0).map(|&u| u >> 1).find(|&u| u < pe) {
                // Not inside a loop that ends before `pos`: the blocks of
                // that loop after the use (its header, when the body is
                // laid out first) would find the value in its slot, and
                // every turn would reload it for the use (a loop-carried
                // value would also go through the slot on every turn). The
                // register is this interval's up to `pos` either way.
                Some(u) => self.after_loops((u + 2) & !1, pe),
                None => it.start(),
            }
        };
        let rem = if p <= self.intervals[id as usize].start() {
            self.intervals[id as usize].reg = NO_REG;
            self.active.retain(|a| a.id != id);
            self.inactive.retain(|a| a.id != id);
            id
        } else {
            let c = self.split(id, p);
            if let Some(e) = self.active.iter_mut().find(|a| a.id == id) {
                let it = &self.intervals[id as usize];
                e.single = it.ranges.len() == 1;
                e.cur_to = it.ranges[(it.scan as usize).min(it.ranges.len() - 1)].to;
                if e.cur_to < self.min_active_to {
                    self.min_active_to = e.cur_to;
                }
            } else if let Some(idx) = self.inactive.iter().position(|a| a.id == id) {
                let it = &self.intervals[id as usize];
                if (it.scan as usize) < it.ranges.len() {
                    let nf = it.ranges[it.scan as usize].from;
                    self.inactive[idx].next_from = nf;
                    if nf < self.min_inactive_from {
                        self.min_inactive_from = nf;
                    }
                } else {
                    self.inactive.swap_remove(idx);
                }
            }
            if c == NONE {
                return;
            }
            c
        };
        let (rs, nu, vreg, class) = {
            let it = &self.intervals[rem as usize];
            (it.start(), it.next_reg_use(&self.uses, it.start()), it.vreg, it.class)
        };
        match nu {
            None => {
                self.slot_of(vreg, class);
                self.intervals[rem as usize].spilled = true;
                self.has_spills = true;
            }
            Some(u) if (u & !1) <= rs => self.push_unhandled(rem),
            Some(u) => {
                let (q, lazy) = self.reload_pos(rs.max(pe), u);
                if q <= rs {
                    self.intervals[rem as usize].lazy_until = lazy;
                    self.push_unhandled(rem);
                    return;
                }
                self.slot_of(vreg, class);
                let c2 = self.split(rem, q);
                self.intervals[rem as usize].spilled = true;
                self.has_spills = true;
                if c2 != NONE {
                    self.intervals[c2 as usize].lazy_until = lazy;
                    self.push_unhandled(c2);
                }
            }
        }
    }

    /// Splits interval `id` at position `at`; returns the new interval
    /// covering `[at, end)` or `NONE` if there is nothing after `at`.
    pub(crate) fn split(&mut self, id: u32, at: u32) -> u32 {
        self.has_splits = true;
        let it = &mut self.intervals[id as usize];
        debug_assert!(at > it.start(), "split at {at} <= start {}", it.start());
        if at >= it.end() {
            return NONE;
        }
        let k = it.ranges.partition_point(|r| r.to <= at);
        let mut child_ranges: Vec<Range> = Vec::new();
        if it.ranges[k].from < at {
            child_ranges.push(Range { from: at, to: it.ranges[k].to });
            it.ranges[k].to = at;
            child_ranges.extend_from_slice(&it.ranges[k + 1..]);
            it.ranges.truncate(k + 1);
        } else {
            child_ranges.extend_from_slice(&it.ranges[k..]);
            it.ranges.truncate(k);
        }
        let offset = it.uses(&self.uses).partition_point(|&u| (u >> 1) < at);
        let split_use = it.use_range.start + offset as u32;
        let child_uses = split_use..it.use_range.end;
        it.use_range.end = split_use;
        let child = Interval {
            vreg: it.vreg,
            class: it.class,
            ranges: child_ranges,
            use_range: child_uses,
            reg: NO_REG,
            spilled: false,
            lazy_until: 0,
            scan: 0,
        };
        self.intervals.push(child);
        (self.intervals.len() - 1) as u32
    }

}
