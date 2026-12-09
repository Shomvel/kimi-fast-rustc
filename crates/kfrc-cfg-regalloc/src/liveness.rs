use crate::allocator::RegAllocator;
use crate::ir::*;
use crate::reg::*;

/// Returns true if operand `j` (a `Use`) must be kept alive through `2*i + 1`
/// to prevent aliasing with any same-bank `TiedDef(k)` at the same instruction
/// (`j != k` and `ops[j].reg != ops[k].reg`).
#[inline]
fn is_tied_non_lhs_use(
    ops: &[Operand],
    j: usize,
    vreg_class: &[RegClass],
    preg_bank: &[u8; PREG_LIMIT as usize],
) -> bool {
    let uj = ops[j].reg;
    let uj_bank = match uj.as_vreg() {
        Some(v) => vreg_class[v.index()].bank() as u8,
        None => preg_bank[uj.to_preg().index()],
    };
    for op in ops {
        if let OperandKind::TiedDef(k) = op.kind {
            let k = k as usize;
            if j == k || ops[k].reg == uj {
                continue;
            }
            let d_bank = match op.reg.as_vreg() {
                Some(v) => vreg_class[v.index()].bank() as u8,
                None => preg_bank[op.reg.to_preg().index()],
            };
            if d_bank == uj_bank {
                return true;
            }
        }
    }
    false
}

#[inline]
fn compute_preg_banks(env: &RegEnv) -> [u8; PREG_LIMIT as usize] {
    let mut banks = [0u8; PREG_LIMIT as usize];
    for (bank, regs) in env.allocatable.iter().enumerate() {
        for &p in regs {
            banks[p.index()] = bank as u8;
        }
    }
    banks
}

impl RegAllocator {
    // ------------------------------------------------------------ prepare

    pub(crate) fn find_loops(&mut self, f: &RaFunc) {
        let nb = f.blocks.len();
        self.has_loops = false;
        self.vreg_weights_ready = false;
        self.loop_end.clear();
        self.loop_end.resize(nb, NONE);
        self.loop_inner.clear();
        self.loop_inner.resize(nb, NONE);
        self.loop_parent.clear();
        self.loop_parent.resize(nb, NONE);
        self.loop_branching.clear();
        self.loop_branching.resize(nb, false);
        self.block_start.clear();
        self.block_start.extend(f.blocks.iter().map(|b| 2 * b.inst_start));
        self.block_weight.clear();
        let pgo_max = if f.block_pgo.is_empty() {
            0
        } else {
            f.block_pgo
                .iter()
                .enumerate()
                .filter(|&(b, _)| !f.is_block_cold(b))
                .map(|(_, &c)| c)
                .max()
                .unwrap_or(0)
        };
        if pgo_max > 0 {
            self.block_weight.extend((0..nb).map(|b| {
                if f.is_block_cold(b) {
                    0
                } else {
                    scale_pgo_weight(f.block_pgo.get(b).copied().unwrap_or(0), pgo_max)
                }
            }));
        } else if f.block_cold.is_empty() {
            self.block_weight.resize(nb, 1);
        } else {
            self.block_weight.extend((0..nb).map(|b| u32::from(!f.is_block_cold(b))));
        }
        if !(0..nb).any(|b| f.block_succs(b).iter().any(|&s| s as usize <= b)) {
            return;
        }
        self.find_loop_edges(f);
        let mut any = false;
        for b in 0..nb {
            let bl = &f.blocks[b];
            for k in bl.succ_start as usize..(bl.succ_start + bl.succ_len) as usize {
                let e = &mut self.loop_end[f.succs[k] as usize];
                if self.loop_edge[k] && (*e == NONE || (*e as usize) < b) {
                    *e = b as u32;
                    any = true;
                }
            }
        }
        if !any {
            return;
        }
        self.has_loops = true;
        let mut stack = std::mem::take(&mut self.worklist);
        stack.clear();
        for b in 0..nb as u32 {
            while stack.last().is_some_and(|&h| self.loop_end[h as usize] < b) {
                stack.pop();
            }
            let e = self.loop_end[b as usize];
            if e != NONE {
                // Loops that overlap without nesting: widen the outer ones.
                for &h in &stack {
                    if self.loop_end[h as usize] < e {
                        self.loop_end[h as usize] = e;
                    }
                }
                self.loop_parent[b as usize] = stack.last().copied().unwrap_or(NONE);
                stack.push(b);
            }
            if f.is_block_cold(b as usize) {
                self.loop_inner[b as usize] = NONE;
                self.block_weight[b as usize] = 0;
            } else {
                self.loop_inner[b as usize] = stack.last().copied().unwrap_or(NONE);
                if pgo_max == 0 {
                    self.block_weight[b as usize] = 1 << (2 * stack.len().min(4));
                }
            }
        }
        for b in 0..nb {
            let h = self.loop_inner[b];
            if h != NONE && !self.loop_branching[h as usize] {
                let end = self.loop_end[h as usize];
                let mut first_s = NONE;
                for &s in f.block_succs(b) {
                    if s >= h && s <= end && !f.is_block_cold(s as usize) {
                        if first_s == NONE {
                            first_s = s;
                        } else if s != first_s {
                            self.loop_branching[h as usize] = true;
                            break;
                        }
                    }
                }
            }
        }
        // The nearest back edge after each block. Going backwards, the
        // back edge seen last is the nearest one (kept per header, in
        // `stack`, which is empty here and as long as the blocks).
        stack.clear();
        stack.resize(nb, NONE);
        self.back_pos.clear();
        self.back_pos.resize(nb, NONE);
        for b in (0..nb).rev() {
            let bl = &f.blocks[b];
            for k in bl.succ_start as usize..(bl.succ_start + bl.succ_len) as usize {
                if self.loop_edge[k] {
                    stack[f.succs[k] as usize] = 2 * bl.inst_end;
                }
            }
            let h = self.loop_inner[b];
            if h != NONE {
                self.back_pos[b] = stack[h as usize];
            }
        }
        stack.clear();
        self.worklist = stack;
    }

    /// Which edges (as indices into `f.succs`) close a loop in the linear
    /// block order. Not every backward edge does: a block laid out at the
    /// end because it rarely runs (a call that grows a buffer, say) jumps
    /// back to the code it left. Taken for a loop, all between the two would
    /// seem to run many times, and every loop around the place it goes back
    /// to would seem to last to the end of the function: a value would be
    /// kept from being spilled for a next turn that never comes, and
    /// reloads would be put where a loop does not start.
    ///
    /// A backward edge closes a loop when a depth-first search finds its
    /// target still open (it goes to a loop's header), or when it enters
    /// the body of a loop whose header was moved below it. A header jumped
    /// to from the rarely run blocks too ends its loop at the last of the
    /// other jumps.
    pub(crate) fn find_loop_edges(&mut self, f: &RaFunc) {
        let nb = f.blocks.len();
        self.loop_edge.clear();
        self.loop_edge.resize(f.succs.len(), false);
        // Depth-first search. Per block: 0 not seen, 1 open, 2 done.
        let mut state = vec![0u8; nb];
        // Per loop header, the first block that jumps back to it.
        let mut latch = vec![NONE; nb];
        let mut work: Vec<(u32, u32)> = Vec::new();
        state[0] = 1;
        work.push((0, f.blocks[0].succ_start));
        while let Some((b, k)) = work.last_mut() {
            let bl = &f.blocks[*b as usize];
            if *k == bl.succ_start + bl.succ_len {
                state[*b as usize] = 2;
                work.pop();
                continue;
            }
            let s = f.succs[*k as usize];
            if state[s as usize] == 1 && !f.is_block_cold(*b as usize) && !f.is_block_cold(s as usize) {
                self.loop_edge[*k as usize] = s <= *b;
                latch[s as usize] = latch[s as usize].min(*b);
            }
            *k += 1;
            if state[s as usize] == 0 {
                state[s as usize] = 1;
                work.push((s, f.blocks[s as usize].succ_start));
            }
        }
        // The test of a loop laid out below the body: its header, or one
        // of the few blocks right after it that only it leads to.
        let enters_body = |b: u32, s: u32| {
            let mut h = b;
            while latch[h as usize] == NONE {
                let (ps, pe) = (self.pred_start[h as usize] as usize, self.pred_start[h as usize + 1] as usize);
                if pe - ps != 1 || self.preds[ps] >= h || b - self.preds[ps] > 4 {
                    return false;
                }
                h = self.preds[ps];
            }
            (s..h).contains(&latch[h as usize])
        };
        // The first block that jumps back to where it came from; the
        // rarely run blocks are the last.
        let mut cold = NONE;
        for b in 0..nb as u32 {
            if f.is_block_cold(b as usize) {
                continue;
            }
            let bl = &f.blocks[b as usize];
            for k in bl.succ_start..bl.succ_start + bl.succ_len {
                let s = f.succs[k as usize];
                if s <= b && !self.loop_edge[k as usize] && !f.is_block_cold(s as usize) {
                    self.loop_edge[k as usize] = state[b as usize] == 0 || enters_body(b, s);
                    if !self.loop_edge[k as usize] {
                        cold = cold.min(b);
                    }
                }
            }
        }
        if cold == NONE {
            return;
        }
        for b in cold..nb as u32 {
            let bl = &f.blocks[b as usize];
            for k in bl.succ_start..bl.succ_start + bl.succ_len {
                let s = f.succs[k as usize];
                if s < cold && (latch[s as usize] < cold) {
                    self.loop_edge[k as usize] = false;
                }
            }
        }
    }

    /// Where to reload a value that waits in its slot from `lo` to a use at
    /// `u`: the start of the outermost loop that holds the use and begins at
    /// or after `lo` (edge resolution then reloads on the edges entering the
    /// loop, not on every turn), or `u` itself when there is none. Also the
    /// end of that loop (0 without one), see [`Interval::lazy_until`].
    #[inline]
    pub(crate) fn reload_pos(&self, lo: u32, u: u32) -> (u32, u32) {
        let u = u & !1;
        let mut h = self.loop_inner[self.inst_block[(u / 2) as usize] as usize];
        let mut best = (u, 0);
        while h != NONE {
            let hs = self.block_start[h as usize];
            if hs < lo {
                break;
            }
            if hs < u {
                let e = self.loop_end[h as usize] as usize + 1;
                best = (hs, self.block_start.get(e).copied().unwrap_or(u32::MAX));
            }
            h = self.loop_parent[h as usize];
        }
        best
    }

    pub(crate) fn prepare(&mut self, f: &RaFunc, env: &RegEnv) -> Result<(), String> {
        let ni = f.insts.len();
        let nb = f.blocks.len();
        let nv = f.vreg_class.len();
        self.allocatable = PRegSet::EMPTY;
        for c in &env.allocatable {
            for &p in c {
                self.allocatable.insert(p);
            }
        }
        self.used_callee = PRegSet::EMPTY;

        self.inst_block.clear();
        self.inst_block.resize(ni, 0);
        for (b, bl) in f.blocks.iter().enumerate() {
            if bl.inst_start == bl.inst_end {
                return Err(format!("block {b} is empty"));
            }
            for i in bl.inst_start..bl.inst_end {
                self.inst_block[i as usize] = b as u32;
            }
            if bl.arg_len > 0 {
                if bl.succ_len != 1 {
                    return Err(format!("block {b} passes arguments but has {} successors", bl.succ_len));
                }
                let s = f.succs[bl.succ_start as usize] as usize;
                if f.blocks[s].param_len != bl.arg_len {
                    return Err(format!("block {b} passes {} args to block {s} with {} params", bl.arg_len, f.blocks[s].param_len));
                }
            }
        }
        // Predecessors (CSR).
        self.pred_start.clear();
        self.pred_start.resize(nb + 1, 0);
        for &s in &f.succs {
            self.pred_start[s as usize + 1] += 1;
        }
        for b in 0..nb {
            self.pred_start[b + 1] += self.pred_start[b];
        }
        self.preds.clear();
        self.preds.resize(f.succs.len(), 0);
        self.tmp_blocks.clear();
        self.tmp_blocks.extend_from_slice(&self.pred_start[..nb]);
        for (b, bl) in f.blocks.iter().enumerate() {
            for &s in f.block_succs(b) {
                let k = &mut self.tmp_blocks[s as usize];
                self.preds[*k as usize] = b as u32;
                *k += 1;
            }
            let _ = bl;
        }
        for b in 0..nb {
            let np = self.pred_start[b + 1] - self.pred_start[b];
            if np > 1 {
                for &p in &self.preds[self.pred_start[b] as usize..self.pred_start[b + 1] as usize] {
                    if f.blocks[p as usize].succ_len > 1 {
                        return Err(format!("critical edge {p} -> {b} not split"));
                    }
                }
            }
        }

        // Defs, use counts, hints.
        self.def_pos.clear();
        self.def_pos.resize(nv, NONE);
        self.def_block.clear();
        self.def_block.resize(nv, NONE);
        self.use_start.clear();
        self.use_start.resize(nv + 1, 0);
        self.hint_preg.clear();
        self.hint_preg.resize(nv, NO_REG);
        self.hint_vreg.clear();
        self.hint_vreg.resize(nv, NONE);
        self.reuse_avoid.clear();
        self.reuse_avoid.resize(nv, NONE);
        self.copy_class.clear();
        self.copy_class.extend(0..nv as u32);
        self.copy_insts.clear();
        self.copy_edges.clear();
        self.edge_range.clear();
        self.edge_pairs.clear();
        self.class_pref.clear();
        self.class_pref.resize(nv, NO_REG);
        self.class_reg.clear();
        self.class_reg.resize(nv, NO_REG);
        self.last_reg.clear();
        self.last_reg.resize(nv, NO_REG);
        self.spill_slot.clear();
        self.spill_slot.resize(nv, NONE);
        self.num_slots = 0;
        self.bank1_scratch_slot = [NONE; 4];
        self.remat_flags.clear();
        self.remat_flags.extend_from_slice(&f.remat);
        self.remat_base.clear();
        self.has_remat_base = false;
        if !f.remat_base.is_empty() {
            self.remat_base.resize(nv, NONE);
            for (v, &base) in f.remat_base.iter().enumerate().take(nv) {
                if base.0 != NONE
                    && base.index() < nv
                    && base.index() != v
                    && f.vreg_class[v] == RegClass::Int
                    && f.vreg_class[base.index()] == RegClass::Int
                    && !self.is_remat(v as u32)
                {
                    self.remat_base[v] = base.0;
                    self.has_remat_base = true;
                }
            }
        }

        let def = |v: VReg, pos: u32, b: u32, dp: &mut Vec<u32>, db: &mut Vec<u32>| -> Result<(), String> {
            let vi = v.index();
            if vi >= nv {
                return Err(format!("vreg {v:?} out of range"));
            }
            if dp[vi] != NONE {
                return Err(format!("vreg {v:?} defined twice"));
            }
            dp[vi] = pos;
            db[vi] = b;
            Ok(())
        };
        for (b, bl) in f.blocks.iter().enumerate() {
            for &p in f.block_params(b) {
                def(p, bl.inst_start * 2, b as u32, &mut self.def_pos, &mut self.def_block)?;
            }
            for i in bl.inst_start..bl.inst_end {
                let ops = f.inst_operands(i as usize);
                for op in ops {
                    if let OperandKind::TiedDef(k) = op.kind {
                        let k = k as usize;
                        if k >= ops.len() || ops[k].kind != OperandKind::Use {
                            return Err(format!(
                                "inst {i}: TiedDef({k}) must reference a valid Use operand"
                            ));
                        }
                    }
                    if let Some(v) = op.reg.as_vreg() {
                        match op.kind {
                            OperandKind::Use => {
                                if v.index() >= nv {
                                    return Err(format!("vreg {v:?} out of range"));
                                }
                                self.use_start[v.index() + 1] += 1
                            }
                            OperandKind::Def | OperandKind::TiedDef(_) => {
                                def(v, 2 * i + 1, b as u32, &mut self.def_pos, &mut self.def_block)?;
                                self.use_start[v.index() + 1] += 1
                            }
                            OperandKind::EarlyDef => {
                                def(v, 2 * i, b as u32, &mut self.def_pos, &mut self.def_block)?;
                                self.use_start[v.index() + 1] += 1
                            }
                        }
                    }
                }
                let mut has_tied_def = false;
                for op in ops {
                    if let OperandKind::TiedDef(k) = op.kind {
                        has_tied_def = true;
                        let lhs = ops[k as usize].reg;
                        if let Some(dv) = op.reg.as_vreg() {
                            match lhs.as_vreg() {
                                Some(sv) => {
                                    self.copy_edges.push((dv.0, sv.0, b as u32));
                                    if self.hint_vreg[dv.index()] == NONE {
                                        self.hint_vreg[dv.index()] = sv.0;
                                    }
                                }
                                None => {
                                    let sp = lhs.to_preg();
                                    if self.allocatable.contains(sp) {
                                        self.copy_edges
                                            .push((dv.0, PREG_TAG | sp.0 as u32, b as u32));
                                    }
                                    if self.hint_preg[dv.index()] == NO_REG {
                                        self.hint_preg[dv.index()] = sp.0;
                                    }
                                }
                            }
                        }
                    }
                }
                if has_tied_def {
                    self.copy_insts.push(i);
                }
                let flags = f.insts[i as usize].flags;
                if !has_tied_def
                    && (flags & INST_IS_MOVE != 0 && ops.len() == 2
                        || flags & INST_REUSE_HINT != 0 && ops.len() >= 2)
                    && ops[0].kind == OperandKind::Def
                    && ops[1].kind == OperandKind::Use
                {
                    self.copy_insts.push(i);
                }
                if f.insts[i as usize].flags & INST_REUSE_HINT != 0
                    && ops.len() >= 2
                    && ops[0].kind == OperandKind::Def
                    && ops[1].kind == OperandKind::Use
                    && let (Some(dv), Some(sv)) = (ops[0].reg.as_vreg(), ops[1].reg.as_vreg())
                {
                    self.copy_edges.push((dv.0, sv.0, b as u32));
                    if self.hint_vreg[dv.index()] == NONE {
                        self.hint_vreg[dv.index()] = sv.0;
                    }
                    if f.insts[i as usize].flags & INST_REUSE_COMMUTES == 0
                        && let Some(o2) = ops.get(2)
                        && o2.kind == OperandKind::Use
                        && let Some(mv) = o2.reg.as_vreg()
                        && mv != sv
                        && f.vreg_class[dv.index()].bank() == f.vreg_class[mv.index()].bank()
                    {
                        self.reuse_avoid[dv.index()] = mv.0;
                    }
                    if f.insts[i as usize].flags & INST_REUSE_COMMUTES != 0
                        && let Some(o2) = ops.get(2)
                        && o2.kind == OperandKind::Use
                        && let Some(mv) = o2.reg.as_vreg()
                        && mv != sv
                    {
                        self.copy_edges.push((dv.0, mv.0, b as u32));
                    }
                }
                if f.insts[i as usize].flags & INST_IS_MOVE != 0 && ops.len() == 2 {
                    let (d, s) = (ops[0].reg, ops[1].reg);
                    match (d.as_vreg(), s.as_vreg()) {
                        (Some(dv), Some(sv)) => {
                            self.copy_edges.push((dv.0, sv.0, b as u32));
                            self.union_copies(dv.0, sv.0);
                            if self.hint_vreg[dv.index()] == NONE {
                                self.hint_vreg[dv.index()] = sv.0;
                            }
                            if self.hint_vreg[sv.index()] == NONE {
                                self.hint_vreg[sv.index()] = dv.0;
                            }
                        }
                        (Some(dv), None) => {
                            if self.allocatable.contains(s.to_preg()) {
                                self.copy_edges.push((dv.0, PREG_TAG | s.to_preg().0 as u32, b as u32));
                            }
                            if self.hint_preg[dv.index()] == NO_REG {
                                self.hint_preg[dv.index()] = s.to_preg().0;
                            }
                        }
                        (None, Some(sv)) => {
                            if self.allocatable.contains(d.to_preg()) {
                                self.copy_edges.push((sv.0, PREG_TAG | d.to_preg().0 as u32, b as u32));
                            }
                            if self.hint_preg[sv.index()] == NO_REG {
                                self.hint_preg[sv.index()] = d.to_preg().0;
                            }
                        }
                        _ => {}
                    }
                }
            }
            for &a in f.block_args(b) {
                self.use_start[a.index() + 1] += 1;
            }
            self.edge_range.push((self.edge_pairs.len() as u32, 0));
            if bl.arg_len > 0 {
                let s = f.succs[bl.succ_start as usize] as usize;
                self.edge_pairs.extend(f.block_args(b).iter().zip(f.block_params(s)).map(|(a, p)| (a.0, p.0)));
                self.edge_range[b].1 = bl.arg_len;
                for (&a, &p) in f.block_args(b).iter().zip(f.block_params(s)) {
                    self.copy_edges.push((a.0, p.0, b as u32));
                    self.union_copies(a.0, p.0);
                    if self.hint_vreg[p.index()] == NONE {
                        self.hint_vreg[p.index()] = a.0;
                    }
                    if self.hint_vreg[a.index()] == NONE {
                        self.hint_vreg[a.index()] = p.0;
                    }
                }
            }
        }
        for v in 0..nv {
            self.use_start[v + 1] += self.use_start[v];
            // A parent always has a smaller index (see `union_copies`):
            // in index order, every vreg points straight at its root.
            let p = self.copy_class[v] as usize;
            self.copy_class[v] = self.copy_class[p];
            let h = self.hint_preg[v];
            if h != NO_REG {
                let r = self.class_root(v as u32) as usize;
                if self.class_pref[r] == NO_REG {
                    self.class_pref[r] = h;
                }
            }
        }
        let preg_bank = compute_preg_banks(env);
        self.uses.clear();
        self.uses.resize(self.use_start[nv] as usize, 0);
        self.use_fill.clear();
        self.use_fill.extend_from_slice(&self.use_start[..nv]);
        for (b, bl) in f.blocks.iter().enumerate() {
            for i in bl.inst_start..bl.inst_end {
                let ops = f.inst_operands(i as usize);
                for (j, op) in ops.iter().enumerate() {
                    if let Some(v) = op.reg.as_vreg() {
                        let pos = match op.kind {
                            OperandKind::Def | OperandKind::TiedDef(_) => 2 * i + 1,
                            OperandKind::EarlyDef => 2 * i,
                            OperandKind::Use => {
                                if is_tied_non_lhs_use(ops, j, &f.vreg_class, &preg_bank) {
                                    2 * i + 1
                                } else {
                                    2 * i
                                }
                            }
                        };
                        let k = &mut self.use_fill[v.index()];
                        self.uses[*k as usize] = pos << 1 | 1;
                        *k += 1;
                    }
                }
            }
            let term = bl.inst_end - 1;
            for &a in f.block_args(b) {
                let k = &mut self.use_fill[a.index()];
                self.uses[*k as usize] = (2 * term) << 1;
                *k += 1;
            }
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn block_start_pos(f: &RaFunc, b: u32) -> u32 {
        f.blocks[b as usize].inst_start * 2
    }
    #[inline]
    pub(crate) fn block_end_pos(f: &RaFunc, b: u32) -> u32 {
        f.blocks[b as usize].inst_end * 2
    }

    // ----------------------------------------------------------- liveness

    pub(crate) fn build_intervals(&mut self, f: &RaFunc, env: &RegEnv) -> Result<(), String> {
        let nb = f.blocks.len();
        let nv = f.vreg_class.len();
        self.intervals.clear();
        self.vreg_interval.clear();
        self.vreg_interval.resize(nv, NONE);
        self.bank_count = [0; RegClass::NUM_BANKS];
        self.has_splits = false;
        self.has_spills = false;
        self.has_vectors = false;
        // Per-vreg live-in block lists (CSR, indexed by vreg).
        self.livein_start.clear();
        self.livein_start.resize(nv + 1, 0);
        self.livein.clear();

        if nb == 1 && f.succs.is_empty() {
            for v in 0..nv {
                let us = self.use_start[v] as usize..self.use_start[v + 1] as usize;
                let dp = self.def_pos[v];
                if dp == NONE {
                    if !us.is_empty() {
                        return Err(format!("vreg %{v} used but never defined"));
                    }
                    continue;
                }
                if us.is_empty() && dp == 0 && f.block_params(0).iter().any(|p| p.index() == v) {
                    continue;
                }
                let uses_sorted = &self.uses[us.clone()];
                if uses_sorted.iter().any(|&u| (u >> 1) < dp) {
                    return Err(format!("vreg %{v} used before its definition"));
                }
                let to = uses_sorted.last().map_or(dp, |&u| (u >> 1).max(dp)) + 1;
                let mut ranges: Vec<Range> = Vec::new();
                ranges.push(Range { from: dp, to });
                let class = f.vreg_class[v];
                self.has_vectors |= class.is_vector();
                self.bank_count[class.bank()] += 1;
                let id = self.intervals.len() as u32;
                self.vreg_interval[v] = id;
                self.intervals.push(Interval {
                    vreg: v as u32,
                    class,
                    ranges,
                    use_range: self.use_start[v]..self.use_start[v + 1],
                    reg: NO_REG,
                    spilled: false,
                    lazy_until: 0,
                    scan: 0,
                });
            }
        } else {
            let contiguous_blocks = f.blocks.windows(2).all(|w| w[0].inst_end == w[1].inst_start);
            self.block_mark.clear();
            self.block_mark.resize(nb, NONE);
            for v in 0..nv {
                self.livein_start[v] = self.livein.len() as u32;
                let us = self.use_start[v] as usize..self.use_start[v + 1] as usize;
                let dp = self.def_pos[v];
                if dp == NONE {
                    if !us.is_empty() {
                        return Err(format!("vreg %{v} used but never defined"));
                    }
                    continue;
                }
                let db = self.def_block[v];
                if us.is_empty() && dp == Self::block_start_pos(f, db) && f.block_params(db as usize).iter().any(|p| p.index() == v) {
                    continue; // dead block parameter: no interval needed
                }
                let uses_sorted = &self.uses[us.clone()];
                let mut ranges: Vec<Range> = Vec::new();
                // Fast path: when blocks are laid out sequentially, a vreg whose
                // first and last uses lie in `[dp, db_end)` is strictly local to `db`.
                if contiguous_blocks {
                    if uses_sorted.is_empty() {
                        ranges.push(Range { from: dp, to: dp + 1 });
                        let class = f.vreg_class[v];
                        self.has_vectors |= class.is_vector();
                        self.bank_count[class.bank()] += 1;
                        let id = self.intervals.len() as u32;
                        self.vreg_interval[v] = id;
                        self.intervals.push(Interval {
                            vreg: v as u32,
                            class,
                            ranges,
                            use_range: self.use_start[v]..self.use_start[v + 1],
                            reg: NO_REG,
                            spilled: false,
                            lazy_until: 0,
                            scan: 0,
                        });
                        continue;
                    }
                    let first_pos = uses_sorted[0] >> 1;
                    let last_pos = uses_sorted[uses_sorted.len() - 1] >> 1;
                    if first_pos >= dp && last_pos < Self::block_end_pos(f, db) {
                        // A def can precede a same-instruction use in operand order.
                        if uses_sorted.iter().any(|&u| (u >> 1) < dp) {
                            return Err(format!("vreg %{v} used before its definition"));
                        }
                        ranges.push(Range { from: dp, to: last_pos + 1 });
                        let class = f.vreg_class[v];
                        self.has_vectors |= class.is_vector();
                        self.bank_count[class.bank()] += 1;
                        let id = self.intervals.len() as u32;
                        self.vreg_interval[v] = id;
                        self.intervals.push(Interval {
                            vreg: v as u32,
                            class,
                            ranges,
                            use_range: self.use_start[v]..self.use_start[v + 1],
                            reg: NO_REG,
                            spilled: false,
                            lazy_until: 0,
                            scan: 0,
                        });
                        continue;
                    }
                }
                let stamp = v as u32;
                self.tmp_blocks.clear();
                self.worklist.clear();
                let mut last_ub = NONE;
                for k in us.clone() {
                    let pos = self.uses[k] >> 1;
                    let ub = self.inst_block[(pos / 2) as usize];
                    if ub == db {
                        if pos >= dp {
                            continue;
                        }
                        return Err(format!("vreg %{v} used before its definition"));
                    }
                    if ub != last_ub {
                        last_ub = ub;
                        if self.block_mark[ub as usize] != stamp {
                            self.block_mark[ub as usize] = stamp;
                            self.tmp_blocks.push(ub);
                            self.worklist.push(ub);
                        }
                    }
                }
                while let Some(b) = self.worklist.pop() {
                    if b as usize == 0 && db != 0 {
                        return Err(format!("vreg %{v} is live into the entry block (use not dominated by its def)"));
                    }
                    for pi in self.pred_start[b as usize]..self.pred_start[b as usize + 1] {
                        let p = self.preds[pi as usize];
                        if p == db {
                            continue;
                        }
                        if self.block_mark[p as usize] != stamp {
                            self.block_mark[p as usize] = stamp;
                            self.tmp_blocks.push(p);
                            self.worklist.push(p);
                        }
                    }
                }
                // Ranges.
                if self.tmp_blocks.is_empty() {
                    let to = uses_sorted.last().map_or(dp, |&u| (u >> 1).max(dp)) + 1;
                    ranges.push(Range { from: dp, to });
                } else {
                    if self.block_mark[db as usize] == stamp {
                        return Err(format!("vreg %{v} live-in at its own definition block"));
                    }
                    let mark = &self.block_mark;
                    let live_out = |b: u32| f.block_succs(b as usize).iter().any(|&s| mark[s as usize] == stamp);
                    match self.tmp_blocks.len() {
                        0 | 1 => {}
                        2 => {
                            if self.tmp_blocks[0] > self.tmp_blocks[1] {
                                self.tmp_blocks.swap(0, 1);
                            }
                        }
                        _ => self.tmp_blocks.sort_unstable(),
                    }
                    self.livein.extend_from_slice(&self.tmp_blocks);
                    // Visit `db` and `self.tmp_blocks` in block order without shifting
                    // `tmp_blocks`, advancing a monotonic cursor over `uses_sorted`.
                    let mut ui = 0usize;
                    let ulen = uses_sorted.len();
                    let mut emit_block = |b: u32| {
                        let from = if b == db { dp } else { Self::block_start_pos(f, b) };
                        let to = if live_out(b) {
                            Self::block_end_pos(f, b)
                        } else {
                            let bstart = Self::block_start_pos(f, b);
                            let bend = Self::block_end_pos(f, b);
                            while ui < ulen && (uses_sorted[ui] >> 1) < bend {
                                ui += 1;
                            }
                            let last = if ui > 0 {
                                let p = uses_sorted[ui - 1] >> 1;
                                if p >= bstart { Some(p) } else { None }
                            } else {
                                None
                            };
                            last.unwrap_or(from).max(from) + 1
                        };
                        if let Some(last) = ranges.last_mut()
                            && last.to >= from
                        {
                            last.to = last.to.max(to);
                            return;
                        }
                        ranges.push(Range { from, to });
                    };
                    let mut db_done = false;
                    for &b in &self.tmp_blocks {
                        if !db_done && db < b {
                            emit_block(db);
                            db_done = true;
                        }
                        emit_block(b);
                    }
                    if !db_done {
                        emit_block(db);
                    }
                }
                let class = f.vreg_class[v];
                self.has_vectors |= class.is_vector();
                self.bank_count[class.bank()] += 1;
                let id = self.intervals.len() as u32;
                self.vreg_interval[v] = id;
                self.intervals.push(Interval {
                    vreg: v as u32,
                    class,
                    ranges,
                    use_range: self.use_start[v]..self.use_start[v + 1],
                    reg: NO_REG,
                    spilled: false,
                    lazy_until: 0,
                    scan: 0,
                });
            }
            self.livein_start[nv] = self.livein.len() as u32;
        }

        self.remat_base_covers.clear();
        if self.has_remat_base {
            self.remat_base_covers.resize(nv, false);
            for v in 0..nv {
                let base = self.remat_base[v];
                if base == NONE {
                    continue;
                }
                let vi = self.vreg_interval[v];
                let bi = self.vreg_interval[base as usize];
                if vi == NONE || bi == NONE {
                    self.remat_base[v] = NONE;
                    continue;
                }
                let bp = self.def_pos[base as usize];
                if bp == NONE || self.intervals[vi as usize].covers(bp) {
                    // Belt-and-suspenders SSA guard: never rematerialize `v`
                    // if `v` is somehow live across `base`'s definition.
                    self.remat_base[v] = NONE;
                    continue;
                }
                let bit = &self.intervals[bi as usize];
                let uses = &self.uses[self.use_start[v] as usize..self.use_start[v + 1] as usize];
                let all_covered = !uses.is_empty()
                    && uses.iter().all(|&u| {
                        let p = u >> 1;
                        bit.covers(p)
                    });
                self.remat_base_covers[v] = all_covered;
            }
        }

        // Fixed (physical register) ranges.
        if self.fixed.len() < PREG_LIMIT as usize {
            self.fixed.resize_with(PREG_LIMIT as usize, Vec::new);
            self.fixed_vec.resize_with(PREG_LIMIT as usize, Vec::new);
        }
        for p in self.fixed_nonempty.iter() {
            self.fixed[p.index()].clear();
        }
        for p in self.fixed_vec_nonempty.iter() {
            self.fixed_vec[p.index()].clear();
        }
        self.fixed_scan.clear();
        self.fixed_scan.resize(2 * PREG_LIMIT as usize + 1, 0);
        self.fixed_copy.clear();
        self.fixed_copy.resize(nv, None);
        self.fixed_nonempty = PRegSet::EMPTY;
        self.fixed_vec_nonempty = PRegSet::EMPTY;
        self.std_clobber_mask = PRegSet::EMPTY;
        self.std_vec_clobber_mask = PRegSet::EMPTY;
        self.std_clobbers.clear();
        let preg_bank = compute_preg_banks(env);
        let pv_alloc = if self.has_vectors { env.partially_saved.intersect(self.allocatable) } else { PRegSet::EMPTY };
        let mut pending: [u32; PREG_LIMIT as usize] = [NONE; PREG_LIMIT as usize];
        let mut touched: Vec<u8> = Vec::new();
        for bl in f.blocks.iter().rev() {
            let mut next_clobber = 2 * bl.inst_end;
            for i in (bl.inst_start..bl.inst_end).rev() {
                let ops = f.inst_operands(i as usize);
                let ri = &f.insts[i as usize];
                if ri.clobber != NO_CLOBBER {
                    next_clobber = 2 * i + 1;
                    let cl = f.clobbers[ri.clobber as usize];
                    let cl_alloc = cl.intersect(self.allocatable);
                    let vec_cl = PRegSet([pv_alloc.0[0] & !cl.0[0], pv_alloc.0[1] & !cl.0[1]]);
                    if !cl_alloc.is_empty() || !vec_cl.is_empty() {
                        if self.std_clobbers.is_empty() {
                            self.std_clobber_mask = cl_alloc;
                            self.std_vec_clobber_mask = vec_cl;
                        }
                        if cl_alloc == self.std_clobber_mask && vec_cl == self.std_vec_clobber_mask {
                            self.std_clobbers.push(Range { from: 2 * i + 1, to: 2 * i + 2 });
                        } else {
                            self.fixed_nonempty = self.fixed_nonempty.union(cl_alloc);
                            for p in cl_alloc.iter() {
                                self.fixed[p.index()].push(Range { from: 2 * i + 1, to: 2 * i + 2 });
                            }
                            if !vec_cl.is_empty() {
                                self.fixed_vec_nonempty = self.fixed_vec_nonempty.union(vec_cl);
                                for p in vec_cl.iter() {
                                    self.fixed_vec[p.index()].push(Range { from: 2 * i + 1, to: 2 * i + 2 });
                                }
                            }
                        }
                    }
                }
                for op in ops {
                    let Some(p) = op.reg.as_preg() else { continue };
                    if !self.allocatable.contains(p) {
                        continue;
                    }
                    let from = match op.kind {
                        OperandKind::Use => continue,
                        OperandKind::Def | OperandKind::TiedDef(_) => 2 * i + 1,
                        OperandKind::EarlyDef => 2 * i,
                    };
                    let pe = std::mem::replace(&mut pending[p.index()], NONE);
                    let to = if pe == NONE { from + 1 } else { pe };
                    self.fixed[p.index()].push(Range { from, to });
                    self.fixed_nonempty.insert(p);
                    if ri.flags & INST_IS_MOVE != 0
                        && let [dst, src] = ops
                        && dst.kind == OperandKind::Def
                        && src.kind == OperandKind::Use
                        && let Some(v) = src.reg.as_vreg()
                        && f.vreg_class[v.index()].slot_units() == 1
                        && self.uses[self.use_start[v.index() + 1] as usize - 1] >> 1 >= from
                    {
                        // The last fixed read and the next call each bound
                        // the range in which the names hold the same value.
                        let to = to.min(next_clobber);
                        if from < to && self.fixed_copy[v.index()].is_none_or(|c| c.range.from >= 2 * bl.inst_end) {
                            self.fixed_copy[v.index()] = Some(FixedCopy { reg: p, range: Range { from, to } });
                        }
                    }
                }
                for (j, op) in ops.iter().enumerate() {
                    let Some(p) = op.reg.as_preg() else { continue };
                    if op.kind != OperandKind::Use || !self.allocatable.contains(p) {
                        continue;
                    }
                    let hold_until = if is_tied_non_lhs_use(ops, j, &f.vreg_class, &preg_bank) {
                        2 * i + 2
                    } else {
                        2 * i + 1
                    };
                    if pending[p.index()] == NONE {
                        pending[p.index()] = hold_until;
                        touched.push(p.0);
                    }
                }
            }
            for &p in &touched {
                let pe = std::mem::replace(&mut pending[p as usize], NONE);
                if pe != NONE {
                    self.fixed[p as usize].push(Range { from: bl.inst_start * 2, to: pe });
                    self.fixed_nonempty.insert(PReg(p));
                }
            }
            touched.clear();
        }
        let coalesce = |v: &mut Vec<Range>| {
            if v.len() > 1 {
                v.reverse();
                if !v.windows(2).all(|w| w[0].from <= w[1].from) {
                    v.sort_unstable_by_key(|r| r.from);
                }
                let mut w = 0;
                for r in 1..v.len() {
                    if v[r].from <= v[w].to {
                        v[w].to = v[w].to.max(v[r].to);
                    } else {
                        w += 1;
                        v[w] = v[r];
                    }
                }
                v.truncate(w + 1);
            }
        };
        self.std_clobbers.reverse();
        for p in self.fixed_nonempty.iter() {
            coalesce(&mut self.fixed[p.index()]);
        }
        for p in self.fixed_vec_nonempty.iter() {
            coalesce(&mut self.fixed_vec[p.index()]);
        }
        Ok(())
    }

    // --------------------------------------------------------- allocation

}
