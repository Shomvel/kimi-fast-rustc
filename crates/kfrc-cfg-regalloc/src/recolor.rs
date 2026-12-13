use std::cmp::Reverse;

use crate::allocator::RegAllocator;
use crate::ir::*;
use crate::reg::*;

/// A copy affinity between two interval pieces, or a piece and a fixed
/// operand. Endpoints below PREG_LIMIT denote physical registers.
/// Top bit of `CopyLink::weight` / `affinities` entry weight: marks an
/// anti-affinity (avoid) link between `rd` and `rm` of a non-commuting
/// two-address instruction, where sharing a register adds a scratch-bounce copy.
pub(crate) const AVOID_LINK: u32 = 1 << 31;
const _: () = assert!(2 * MAX_PGO_BLOCK_WEIGHT < AVOID_LINK);

#[derive(Copy, Clone)]
pub(crate) struct CopyLink {
    pub(crate) from: u32,
    pub(crate) to: u32,
    pub(crate) weight: u32,
}

#[derive(Copy, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct CopyScore {
    pub(crate) weight: i64,
    pub(crate) count: i32,
}

impl CopyScore {
    pub(crate) fn add(&mut self, weight: u32) {
        if weight & AVOID_LINK != 0 {
            self.count -= 1;
            self.weight -= i64::from(weight & !AVOID_LINK);
        } else {
            self.count += 1;
            self.weight += i64::from(weight);
        }
    }

    pub(crate) fn difference(self, old: Self) -> Self {
        Self { count: self.count - old.count, weight: self.weight - old.weight }
    }

    pub(crate) fn plus(self, other: Self) -> Self {
        Self { count: self.count + other.count, weight: self.weight + other.weight }
    }

    pub(crate) fn improves(self) -> bool {
        self.weight > 0 || (self.weight == 0 && self.count > 0)
    }
}

pub(crate) type CopyScores = Vec<(u8, CopyScore)>;

pub(crate) fn range_holders(occ: &[(Range, u32)], range: Range) -> impl Iterator<Item = u32> + '_ {
    let start = occ.partition_point(|(r, _)| r.to <= range.from);
    occ[start..].iter().take_while(move |(r, _)| r.from < range.to).map(|&(_, id)| id)
}

/// The only other piece that holds this register across any of `ranges`,
/// an empty register, or `Err` for multiple holders.
pub(crate) fn copy_holder(occ: &[(Range, u32)], ranges: &[Range], skip: u32) -> Result<Option<u32>, ()> {
    let mut holder = None;
    let mut cursor = 0usize;
    for &range in ranges {
        if cursor >= occ.len() {
            break;
        }
        if occ[cursor].0.to <= range.from {
            cursor += occ[cursor..].partition_point(|(r, _)| r.to <= range.from);
        }
        let mut k = cursor;
        while k < occ.len() && occ[k].0.from < range.to {
            let id = occ[k].1;
            if id != skip {
                if holder.is_some_and(|h| h != id) {
                    return Err(());
                }
                holder = Some(id);
            }
            k += 1;
        }
        cursor = k;
    }
    Ok(holder)
}

/// Removes the ranges of a piece from a register's occupation list.
pub(crate) fn take(occ: &mut Vec<(Range, u32)>, ranges: &[Range], id: u32) {
    for rg in ranges {
        let k = occ.partition_point(|x| x.0.from < rg.from);
        debug_assert_eq!(occ[k], (*rg, id));
        occ.remove(k);
    }
}

/// Adds the ranges of a piece to a register's occupation list.
pub(crate) fn put(occ: &mut Vec<(Range, u32)>, ranges: &[Range], id: u32) {
    for rg in ranges {
        let k = occ.partition_point(|x| x.0.from < rg.from);
        occ.insert(k, (*rg, id));
    }
}

/// Compact active-interval entry kept inline so `allocate_bank` and
/// `try_alloc_free` avoid chasing pointers into `self.intervals` for the
/// common single-range case.

impl RegAllocator {
    #[inline]
    pub(crate) fn endpoint_reg(&self, endpoint: u32) -> u8 {
        if endpoint < PREG_LIMIT {
            endpoint as u8
        } else {
            self.intervals[(endpoint - PREG_LIMIT) as usize].reg
        }
    }

    /// Index real copies by both endpoint pieces, including copies currently
    /// elided. Their weights must also count when considering a new color.
    pub(crate) fn build_affinities(&mut self, f: &RaFunc, env: &RegEnv, allowed: PRegSet) -> bool {
        let banks = env.allocatable.each_ref().map(|regs| {
            regs.iter().fold(PRegSet::EMPTY, |bank, &reg| bank.with(reg)).intersect(allowed)
        });
        let mut links = std::mem::take(&mut self.copy_links);
        links.clear();
        let mut has_moves = false;
        let mut add = |from: u32, to: u32, gap: u32, edge: bool, avoid: bool| {
            if from == to || (from < PREG_LIMIT && to < PREG_LIMIT) {
                return;
            }
            let (a, b) = (self.endpoint_reg(from), self.endpoint_reg(to));
            if a == NO_REG || b == NO_REG {
                return;
            }
            let id = from.max(to) - PREG_LIMIT;
            let bank = banks[self.intervals[id as usize].class.bank()];
            if !bank.contains(PReg(a)) || !bank.contains(PReg(b)) {
                return;
            }
            has_moves |= if avoid { a == b } else { a != b };
            let b = self.inst_block[gap as usize] as usize;
            let block = &f.blocks[b];
            let mut weight = self.block_weight[b];
            // A remaining copy can keep an edge block and its jump alive.
            if edge && b != 0 && block.succ_len == 1 && block.inst_end - block.inst_start == 1
                && f.insts[gap as usize].op_len == 0 && f.insts[gap as usize].clobber == NO_CLOBBER
            {
                weight = weight.saturating_mul(2);
            }
            debug_assert!(weight & AVOID_LINK == 0);
            if avoid {
                weight |= AVOID_LINK;
            }
            links.push(CopyLink { from, to, weight });
        };
        for &i in &self.copy_insts {
            let ops = f.inst_operands(i as usize);
            let flags = f.insts[i as usize].flags;
            let endpoint = |r: Reg, pos| match r.as_vreg() {
                Some(v) => PREG_LIMIT + self.child_at(v.0, pos),
                None => r.bits(),
            };
            let mut handled_tied = false;
            for op in ops {
                if let OperandKind::TiedDef(k) = op.kind {
                    let dst = endpoint(op.reg, 2 * i + 1);
                    let src = endpoint(ops[k as usize].reg, 2 * i);
                    add(src, dst, i, false, false);
                    handled_tied = true;
                }
            }
            if handled_tied {
                continue;
            }
            let dst = endpoint(ops[0].reg, 2 * i + 1);
            // A commuting operation costs no copy when the result shares a
            // register with either input: count the one it shares now.
            let src = if flags & INST_REUSE_COMMUTES != 0
                && let Some(o2) = ops.get(2)
                && o2.kind == OperandKind::Use
                && self.endpoint_reg(endpoint(o2.reg, 2 * i)) == self.endpoint_reg(dst)
            {
                endpoint(o2.reg, 2 * i)
            } else {
                endpoint(ops[1].reg, 2 * i)
            };
            add(src, dst, i, false, false);
            // A non-commuting two-address operation whose result takes the
            // register of `rm` incurs an extra scratch-bounce copy.
            if flags & INST_REUSE_HINT != 0
                && flags & INST_REUSE_COMMUTES == 0
                && let Some(o2) = ops.get(2)
                && o2.kind == OperandKind::Use
            {
                let rm = endpoint(o2.reg, 2 * i);
                if rm != src {
                    add(rm, dst, i, false, true);
                }
            }
        }
        for &t in &self.transfers {
            if t.from != NONE {
                add(PREG_LIMIT + t.from, PREG_LIMIT + t.to, t.gap, t.phase != 2, false);
            }
        }
        self.copy_links = links;
        if !has_moves {
            return false;
        }
        let len = self.intervals.len();
        self.affinity_start.clear();
        self.affinity_start.resize(len + 1, 0);
        for link in &self.copy_links {
            for endpoint in [link.from, link.to] {
                if endpoint >= PREG_LIMIT {
                    self.affinity_start[(endpoint - PREG_LIMIT) as usize + 1] += 1;
                }
            }
        }
        self.copy_pieces.clear();
        for id in 0..len {
            if self.affinity_start[id + 1] != 0 {
                self.copy_pieces.push(id as u32);
            }
            self.affinity_start[id + 1] += self.affinity_start[id];
        }
        self.affinities.clear();
        self.affinities.resize(self.affinity_start[len] as usize, (0, 0));
        self.use_fill.clear();
        self.use_fill.extend_from_slice(&self.affinity_start[..len]);
        for &CopyLink { from, to, weight } in &self.copy_links {
            for (endpoint, other) in [(from, to), (to, from)] {
                if endpoint >= PREG_LIMIT {
                    let k = &mut self.use_fill[(endpoint - PREG_LIMIT) as usize];
                    self.affinities[*k as usize] = (other, weight);
                    *k += 1;
                }
            }
        }
        true
    }

    #[inline]
    pub(crate) fn copy_neighbors(&self, id: u32) -> &[(u32, u32)] {
        let id = id as usize;
        &self.affinities[self.affinity_start[id] as usize..self.affinity_start[id + 1] as usize]
    }

    pub(crate) fn add_copy_score(scores: &mut CopyScores, reg: u8, weight: u32) {
        if let Some((_, score)) = scores.iter_mut().find(|(r, _)| *r == reg) {
            score.add(weight);
        } else {
            let mut score = CopyScore::default();
            score.add(weight);
            scores.push((reg, score));
        }
    }

    pub(crate) fn score_copies(&self, id: u32, changed: (u32, u8), scores: &mut CopyScores) {
        scores.clear();
        for &(endpoint, weight) in self.copy_neighbors(id) {
            let reg = if endpoint == changed.0 { changed.1 } else { self.endpoint_reg(endpoint) };
            Self::add_copy_score(scores, reg, weight);
        }
    }

    pub(crate) fn score_for(scores: &CopyScores, r: u8) -> CopyScore {
        scores.iter().find(|a| a.0 == r).map_or(CopyScore::default(), |a| a.1)
    }

    pub(crate) fn copy_blocker(&self, occ: &[Vec<(Range, u32)>], id: u32, to: u8, skip: u32) -> Result<Option<u32>, ()> {
        let it = &self.intervals[id as usize];
        if self.conflicts_with_fixed(PReg(to), it) {
            return Err(());
        }
        copy_holder(&occ[to as usize], &it.ranges, skip)
    }

    pub(crate) fn recolor_piece(&mut self, occ: &mut [Vec<(Range, u32)>], id: u32, to: u8) {
        let it = &mut self.intervals[id as usize];
        take(&mut occ[it.reg as usize], &it.ranges, id);
        put(&mut occ[to as usize], &it.ranges, id);
        self.occ_nonempty.insert(PReg(to));
        it.reg = to;
    }

    /// Move a single blocker to the old register or another free register.
    /// Score it with `id` already in the proposed register so their shared
    /// copies contribute only once to the combined improvement.
    pub(crate) fn displace(
        &self, occ: &[Vec<(Range, u32)>], id: u32, blocker: u32, gain: CopyScore, regs: &[PReg],
        scores: &mut CopyScores,
    ) -> Option<u8> {
        let cur = self.intervals[id as usize].reg;
        let blocked = self.intervals[blocker as usize].reg;
        self.score_copies(blocker, (PREG_LIMIT + id, blocked), scores);
        let without_copies = gain.difference(Self::score_for(scores, blocked));
        let mut best = None;
        for &(reg, score) in &*scores {
            if reg == blocked {
                continue;
            }
            let gain = without_copies.plus(score);
            if !gain.improves() || best.is_some_and(|(r, s)| s > gain || s == gain && r == cur) {
                continue;
            }
            if self.copy_blocker(occ, blocker, reg, id) == Ok(None) {
                best = Some((reg, gain));
            }
        }
        if let Some((reg, _)) = best {
            return Some(reg);
        }
        if !without_copies.improves() {
            return None;
        }
        // When none of the blocker's affinities can be satisfied, stop at
        // the first free register that keeps the combined move profitable.
        // Try the other half of the swap first.
        std::iter::once(PReg(cur)).chain(regs.iter().copied().filter(|r| r.0 != cur))
            .find(|r| {
                r.0 != blocked
                    && without_copies.plus(Self::score_for(scores, r.0)).improves()
                    && self.copy_blocker(occ, blocker, r.0, id) == Ok(None)
            })
            .map(|r| r.0)
    }

    /// Exchange the colors of a coalesced group and at most two blocking
    /// pieces. Neither side may interfere with a piece left in place.
    pub(crate) fn swap_copy_group(&mut self, occ: &mut [Vec<(Range, u32)>], members: &[u32], cur: u8, to: u8) -> bool {
        const MAX_BLOCKERS: usize = 2;
        let mut blockers = Vec::<u32>::new();
        let occupied = &occ[to as usize];
        for &id in members {
            let it = &self.intervals[id as usize];
            if self.conflicts_with_fixed(PReg(to), it) {
                return false;
            }
            for &range in &it.ranges {
                for holder in range_holders(occupied, range) {
                    if !blockers.contains(&holder) {
                        if blockers.len() == MAX_BLOCKERS {
                            return false;
                        }
                        blockers.push(holder);
                    }
                }
            }
        }
        if blockers.is_empty() || blockers.len() == 1 && members.len() == 1 {
            // The single-piece pass already tries to displace one blocker.
            return false;
        }
        let occupied = &occ[cur as usize];
        for &id in &blockers {
            let it = &self.intervals[id as usize];
            if self.conflicts_with_fixed(PReg(cur), it) {
                return false;
            }
            for &range in &it.ranges {
                if range_holders(occupied, range).any(|holder| !members.contains(&holder)) {
                    return false;
                }
            }
        }
        let mut before = CopyScore::default();
        let mut after = CopyScore::default();
        for (group, from, to) in [(members, cur, to), (&blockers, to, cur)] {
            for &id in group {
                for &(other, weight) in self.copy_neighbors(id) {
                    // Copies within or between the two groups have the
                    // same cost before and after exchanging their colors.
                    if other >= PREG_LIMIT && (members.contains(&(other - PREG_LIMIT)) || blockers.contains(&(other - PREG_LIMIT))) {
                        continue;
                    }
                    let color = self.endpoint_reg(other);
                    if color == from {
                        before.add(weight);
                    } else if color == to {
                        after.add(weight);
                    }
                }
            }
        }
        if !after.difference(before).improves() {
            return false;
        }
        for (group, color) in [(members, cur), (&blockers, to)] {
            for &id in group {
                take(&mut occ[color as usize], &self.intervals[id as usize].ranges, id);
            }
        }
        for (group, color) in [(members, to), (&blockers, cur)] {
            self.occ_nonempty.insert(PReg(color));
            for &id in group {
                let it = &mut self.intervals[id as usize];
                put(&mut occ[color as usize], &it.ranges, id);
                it.reg = color;
            }
        }
        true
    }

    /// Already-coalesced pieces can be stuck in one register because moving
    /// any one piece would split their copies. Try moving a small connected
    /// group together, preserving its internal copies.
    pub(crate) fn recolor_groups(&mut self, occ: &mut Vec<Vec<(Range, u32)>>, scores: &mut CopyScores, mut built: bool) {
        const MAX_PIECES: usize = 6;
        // Occupancy-list updates shift ranges. Keep the extra search bounded
        // while still allowing large state-machine functions a modest budget.
        let mut swaps_left = if self.inst_block.len() <= 16_384 {
            128
        } else {
            32
        };
        let mut members: Vec<u32> = Vec::new();
        self.use_fill.clear();
        self.use_fill.resize(self.intervals.len(), 0);
        for i in 0..self.copy_links.len() {
            let CopyLink { from, to, weight } = self.copy_links[i];
            let unsatisfied = if weight & AVOID_LINK != 0 {
                self.endpoint_reg(from) == self.endpoint_reg(to)
            } else {
                self.endpoint_reg(from) != self.endpoint_reg(to)
            };
            if !unsatisfied {
                continue;
            }
            'candidate: for endpoint in [from, to] {
                if endpoint < PREG_LIMIT {
                    continue;
                }
                let id = endpoint - PREG_LIMIT;
                if std::mem::replace(&mut self.use_fill[id as usize], 1) != 0 {
                    continue;
                }
                let cur = self.intervals[id as usize].reg;
                if swaps_left == 0 && !self.copy_neighbors(id).iter().any(|&(other, w)| w & AVOID_LINK == 0 && other >= PREG_LIMIT && self.endpoint_reg(other) == cur) {
                    continue;
                }
                members.clear();
                members.push(id);
                let mut k = 0;
                while k < members.len() {
                    let id = members[k];
                    for &(other, weight) in self.copy_neighbors(id) {
                        if weight & AVOID_LINK == 0 && other >= PREG_LIMIT && self.endpoint_reg(other) == cur {
                            let neighbor = other - PREG_LIMIT;
                            if !members.contains(&neighbor) {
                                if members.len() == MAX_PIECES {
                                    for &member in &members {
                                        self.use_fill[member as usize] = 1;
                                    }
                                    continue 'candidate;
                                }
                                members.push(neighbor);
                            }
                        }
                    }
                    k += 1;
                }
                for &id in &members {
                    self.use_fill[id as usize] = 1;
                }
                scores.clear();
                for &member in &members {
                    for &(other, weight) in self.copy_neighbors(member) {
                        if other >= PREG_LIMIT && members.contains(&(other - PREG_LIMIT)) {
                            continue;
                        }
                        Self::add_copy_score(scores, self.endpoint_reg(other), weight);
                    }
                }
                let here = Self::score_for(scores, cur);
                scores.retain(|(r, score)| *r != cur && score.difference(here).improves());
                if scores.is_empty() {
                    continue;
                }
                if !built {
                    self.build_occ(occ);
                    built = true;
                }
                scores.sort_unstable_by_key(|&(_, score)| Reverse(score));
                if members.len() > 1 {
                    for &(to, _) in &*scores {
                        if members.iter().all(|&id| self.copy_blocker(occ, id, to, NONE) == Ok(None)) {
                            for &id in &members {
                                self.recolor_piece(occ, id, to);
                            }
                            continue 'candidate;
                        }
                    }
                }
                for &(to, _) in &*scores {
                    if swaps_left == 0 {
                        break;
                    }
                    swaps_left -= 1;
                    if self.swap_copy_group(occ, &members, cur, to) {
                        break;
                    }
                }
            }
        }
    }

    /// Recolor after all splitting and spill placement is finished. Every
    /// change must improve the total number or loop weight of actual copies
    /// without worsening the other. It can coalesce part of a merge even
    /// when any individual argument must stay in its current register.
    pub(crate) fn recolor(&mut self, f: &RaFunc, env: &RegEnv, used: PRegSet) {
        // Every new assignment to a callee-saved register must reuse one
        // that already survives spill placement, or its already-saved pair mate.
        let mut free_saved = used;
        for &(a, b) in self.callee_pairs {
            if env.callee_saved.contains(a) && env.callee_saved.contains(b) && (used.contains(a) || used.contains(b)) {
                free_saved.insert(a);
                free_saved.insert(b);
            }
        }
        let [saved_lo, saved_hi] = env.callee_saved.0;
        let allowed = self.allocatable.intersect(PRegSet([free_saved.0[0] | !saved_lo, free_saved.0[1] | !saved_hi]));
        self.before_float_recolor.clear();
        if !self.build_affinities(f, env, allowed) {
            return;
        }
        if self.bank_count[1] > 0 {
            self.before_float_recolor.extend(
                self.intervals.iter().enumerate()
                    .filter(|(_, it)| it.reg != NO_REG && it.class.bank() == RegClass::Float.bank())
                    .map(|(id, it)| (id as u32, it.reg)),
            );
        }
        let regs = env.allocatable.each_ref().map(|bank| {
            bank.iter().copied().filter(|r| allowed.contains(*r)).collect::<Vec<_>>()
        });
        let mut occ = std::mem::take(&mut self.occ);
        let mut built = false;
        let mut scores = CopyScores::new();
        let mut displaced = CopyScores::new();
        for _ in 0..3 {
            let mut changed = false;
            for ci in 0..self.copy_pieces.len() {
                let id = self.copy_pieces[ci];
                let neighbors = self.copy_neighbors(id);
                let cur_reg = self.intervals[id as usize].reg;
                if !neighbors.iter().any(|&(ep, w)| {
                    let r = self.endpoint_reg(ep);
                    if w & AVOID_LINK != 0 { r == cur_reg } else { r != cur_reg }
                }) {
                    continue;
                }
                let it = &self.intervals[id as usize];
                let bank = &regs[it.class.bank()];
                self.score_copies(id, (NONE, NO_REG), &mut scores);
                let here = Self::score_for(&scores, it.reg);
                let neutral_improves = CopyScore::default().difference(here).improves();
                scores.retain(|(r, score)| *r != it.reg && (*score == here || score.difference(here).improves()));
                if scores.is_empty() && !neutral_improves {
                    continue;
                }
                scores.sort_unstable_by_key(|&(_, score)| Reverse(score));
                if !built {
                    self.build_occ(&mut occ);
                    built = true;
                }
                let mut moved = false;
                for &(to, score) in &scores {
                    let Ok(holder) = self.copy_blocker(&occ, id, to, NONE) else { continue };
                    if let Some(y) = holder {
                        let Some(q) = self.displace(&occ, id, y, score.difference(here), bank, &mut displaced)
                        else { continue };
                        // Remove both pieces before inserting either: in a
                        // swap their old ranges can overlap the new ranges.
                        let (x, yit) = (&self.intervals[id as usize], &self.intervals[y as usize]);
                        take(&mut occ[x.reg as usize], &x.ranges, id);
                        take(&mut occ[yit.reg as usize], &yit.ranges, y);
                        put(&mut occ[to as usize], &x.ranges, id);
                        put(&mut occ[q as usize], &yit.ranges, y);
                        self.occ_nonempty.insert(PReg(to));
                        self.occ_nonempty.insert(PReg(q));
                        self.intervals[id as usize].reg = to;
                        self.intervals[y as usize].reg = q;
                    } else if score != here {
                        self.recolor_piece(&mut occ, id, to);
                    } else {
                        continue;
                    }
                    moved = true;
                    changed = true;
                    break;
                }
                if !moved && neutral_improves {
                    // Currently suffering an avoid collision (`here < 0`): any
                    // free register with no neighbors has score 0 and eliminates
                    // the scratch bounce.
                    if let Some(&r) = bank.iter().find(|r| {
                        r.0 != cur_reg
                            && !self.copy_neighbors(id).iter().any(|&(ep, _)| self.endpoint_reg(ep) == r.0)
                            && self.copy_blocker(&occ, id, r.0, NONE) == Ok(None)
                    }) {
                        self.recolor_piece(&mut occ, id, r.0);
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        self.recolor_groups(&mut occ, &mut scores, built);
        self.occ = occ;
    }

    /// The allocated virtual ranges of each register, sorted by start.
    /// Fixed ranges are checked separately because a fixed and a virtual
    /// name may overlap when both refer to the value of an outgoing copy.
    pub(crate) fn build_occ(&mut self, occ: &mut Vec<Vec<(Range, u32)>>) {
        if occ.len() < PREG_LIMIT as usize {
            occ.resize_with(PREG_LIMIT as usize, Vec::new);
            self.occ_nonempty = PRegSet::EMPTY;
        }
        for p in self.occ_nonempty.iter() {
            occ[p.index()].clear();
        }
        self.occ_nonempty = PRegSet::EMPTY;
        let bank_mask = if self.copy_pieces.is_empty() {
            u8::MAX
        } else {
            let mut m = 0u8;
            for &id in &self.copy_pieces {
                m |= 1u8 << self.intervals[id as usize].class.bank();
            }
            m
        };
        let mut unsorted = PRegSet::EMPTY;
        for (i, it) in self.intervals.iter().enumerate() {
            if it.reg != NO_REG && (bank_mask & (1u8 << it.class.bank())) != 0 {
                let pr = PReg(it.reg);
                self.occ_nonempty.insert(pr);
                let v = &mut occ[it.reg as usize];
                if let Some(&(last, _)) = v.last()
                    && it.ranges[0].from < last.from
                {
                    unsorted.insert(pr);
                }
                v.extend(it.ranges.iter().map(|&rg| (rg, i as u32)));
            }
        }
        for p in unsorted.iter() {
            occ[p.index()].sort_unstable_by_key(|x| x.0.from);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::CopyScore;

    #[test]
    fn copy_score_prioritizes_hot_weight_over_cold_count() {
        let hot = CopyScore {
            weight: 1000,
            count: 1,
        };
        let two_cold = CopyScore {
            weight: 2,
            count: 2,
        };
        assert!(hot > two_cold, "one hot copy must outrank two cold copies");
        let trade = hot.difference(two_cold);
        assert!(
            trade.improves(),
            "trading two cold copies for one hot copy must count as an improvement"
        );
        let reverse = two_cold.difference(hot);
        assert!(
            !reverse.improves(),
            "trading one hot copy for two cold copies must not improve"
        );
        let tie_break = CopyScore {
            weight: 0,
            count: 1,
        };
        assert!(tie_break.improves(), "equal weight breaks ties by count");
    }
}
