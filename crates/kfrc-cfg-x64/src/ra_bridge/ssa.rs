use super::*;
use super::operands::{rewrite_inst_defs, rewrite_inst_uses, visit_inst_defs, visit_inst_uses};
use super::pre_ra::block_succ_indices;


/// Convert `MFunc` (which may have multi-def `VReg`s and `ParallelCopy` instructions)
/// into strict SSA form with explicit per-block parameters and edge arguments.
///
/// Returns `(block_params, block_args)` indexed by block index.
pub(super) fn construct_strict_ssa(mfunc: &mut MFunc) -> (Vec<Vec<VReg>>, Vec<Vec<VReg>>) {
    let n_blocks = mfunc.blocks.len();
    if n_blocks == 0 {
        return (Vec::new(), Vec::new());
    }
    let mut label_to_idx: HashMap<u32, usize> = HashMap::default();
    for (bi, b) in mfunc.blocks.iter().enumerate() {
        label_to_idx.insert(b.label, bi);
    }
    let succs: Vec<Vec<usize>> = (0..n_blocks)
        .map(|bi| block_succ_indices(&mfunc.blocks, bi, &label_to_idx))
        .collect();
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
    for (bi, ss) in succs.iter().enumerate() {
        for &s in ss {
            preds[s].push(bi);
        }
    }

    // 1. Identify all virtual registers and compute per-block liveness & multi-def set.
    let n_orig = mfunc.vreg_count as usize;
    let mut def_count = vec![0u32; n_orig];
    let mut def_blocks: Vec<Vec<usize>> = vec![Vec::new(); n_orig];
    let mut pc_defined = vec![false; n_orig];

    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        for inst in &blk.insts {
            if let MInst::ParallelCopy(pairs) = inst {
                for &(d, _) in pairs {
                    if let Reg::Virt(v) = d {
                        let vi = v.0 as usize;
                        def_count[vi] += 1;
                        pc_defined[vi] = true;
                        if def_blocks[vi].last() != Some(&bi) {
                            def_blocks[vi].push(bi);
                        }
                    }
                }
            } else {
                visit_inst_defs(inst, |r| {
                    if let Reg::Virt(v) = r {
                        let vi = v.0 as usize;
                        def_count[vi] += 1;
                        if def_blocks[vi].last() != Some(&bi) {
                            def_blocks[vi].push(bi);
                        }
                    }
                });
            }
        }
    }

    // Any vreg defined more than once, or written by a ParallelCopy (which we eliminate),
    // participates in SSA renaming + phi placement.
    let mut ssa_vars: Vec<usize> = Vec::new();
    let mut is_ssa_var = vec![false; n_orig];
    let mut var_to_idx = vec![usize::MAX; n_orig];
    for vi in 0..n_orig {
        if def_count[vi] > 1 || pc_defined[vi] {
            var_to_idx[vi] = ssa_vars.len();
            ssa_vars.push(vi);
            is_ssa_var[vi] = true;
        }
    }

    // Also check if any single-def vreg is used in a block not dominated by its def
    // (or used without any def at all) — if so, add it to `ssa_vars` so SSA construction
    // materializes a clean zero def on missing paths!
    let idom = compute_idom(n_blocks, &preds, &succs);
    let dominates = |a: usize, mut b: usize| -> bool {
        if a == b {
            return true;
        }
        while b != 0 && b != usize::MAX {
            b = idom[b];
            if b == a {
                return true;
            }
        }
        a == 0
    };
    let mut def_pos_single = vec![(usize::MAX, usize::MAX); n_orig];
    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        for (ii, inst) in blk.insts.iter().enumerate() {
            if !matches!(inst, MInst::ParallelCopy(_)) {
                visit_inst_defs(inst, |r| {
                    if let Reg::Virt(v) = r
                        && !is_ssa_var[v.0 as usize]
                    {
                        def_pos_single[v.0 as usize] = (bi, ii);
                    }
                });
            }
        }
    }
    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        for (ii, inst) in blk.insts.iter().enumerate() {
            visit_inst_uses(inst, |r| {
                if let Reg::Virt(v) = r {
                    let vi = v.0 as usize;
                    if !is_ssa_var[vi] {
                        let (db, di) = def_pos_single[vi];
                        let bad = db == usize::MAX || !dominates(db, bi) || (db == bi && di >= ii);
                        if bad {
                            var_to_idx[vi] = ssa_vars.len();
                            ssa_vars.push(vi);
                            is_ssa_var[vi] = true;
                        }
                    }
                }
            });
        }
    }

    let n_vars = ssa_vars.len();
    if n_vars == 0 {
        // Still strip any empty or Phys-only ParallelCopy instructions.
        for blk in &mut mfunc.blocks {
            let old = std::mem::take(&mut blk.insts);
            let mut out = Vec::with_capacity(old.len());
            for inst in old {
                if let MInst::ParallelCopy(pairs) = inst {
                    emit_phys_parallel_copy(&pairs, &mut out);
                } else {
                    out.push(inst);
                }
            }
            blk.insts = out;
        }
        return (vec![Vec::new(); n_blocks], vec![Vec::new(); n_blocks]);
    }

    // 2. Compute liveness (live_in) ONLY for `ssa_vars` so we place pruned block params.
    let words = n_vars.div_ceil(64);
    let mut blk_use = vec![vec![0u64; words]; n_blocks];
    let mut blk_def = vec![vec![0u64; words]; n_blocks];
    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        for inst in &blk.insts {
            visit_inst_uses(inst, |r| {
                if let Reg::Virt(v) = r {
                    let idx = var_to_idx[v.0 as usize];
                    if idx != usize::MAX {
                        let (w, bit) = (idx / 64, 1u64 << (idx % 64));
                        if blk_def[bi][w] & bit == 0 {
                            blk_use[bi][w] |= bit;
                        }
                    }
                }
            });
            visit_inst_defs(inst, |r| {
                if let Reg::Virt(v) = r {
                    let idx = var_to_idx[v.0 as usize];
                    if idx != usize::MAX {
                        let (w, bit) = (idx / 64, 1u64 << (idx % 64));
                        blk_def[bi][w] |= bit;
                    }
                }
            });
        }
    }
    let mut live_in = vec![vec![0u64; words]; n_blocks];
    let mut live_out = vec![vec![0u64; words]; n_blocks];
    let mut changed = true;
    while changed {
        changed = false;
        for bi in (0..n_blocks).rev() {
            for w in 0..words {
                let mut out_w = 0u64;
                for &s in &succs[bi] {
                    out_w |= live_in[s][w];
                }
                let in_w = blk_use[bi][w] | (out_w & !blk_def[bi][w]);
                if out_w != live_out[bi][w] || in_w != live_in[bi][w] {
                    live_out[bi][w] = out_w;
                    live_in[bi][w] = in_w;
                    changed = true;
                }
            }
        }
    }

    // 3. Dominance frontiers + iterated dominance frontier for each `ssa_var`.
    let mut dom_children: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
    for b in 1..n_blocks {
        if idom[b] != usize::MAX {
            dom_children[idom[b]].push(b);
        }
    }
    let mut df: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
    for b in 0..n_blocks {
        if preds[b].len() >= 2 {
            for &p in &preds[b] {
                let mut runner = p;
                while runner != idom[b] && runner != usize::MAX {
                    if !df[runner].contains(&b) {
                        df[runner].push(b);
                    }
                    if runner == 0 {
                        break;
                    }
                    runner = idom[runner];
                }
            }
        }
    }

    // `phi_vars[b]` lists `(var_idx, fresh_param_vreg)` for block `b`.
    let mut next_vreg = mfunc.vreg_count;
    let mut alloc_v = || -> VReg {
        let v = VReg(next_vreg);
        next_vreg += 1;
        v
    };
    let mut phi_vars: Vec<Vec<(usize, VReg)>> = vec![Vec::new(); n_blocks];
    let mut has_phi = vec![usize::MAX; n_blocks];
    let mut worklist: Vec<usize> = Vec::new();
    for (idx, &vi) in ssa_vars.iter().enumerate() {
        let (w, bit) = (idx / 64, 1u64 << (idx % 64));
        worklist.clear();
        for &db in &def_blocks[vi] {
            worklist.push(db);
        }
        while let Some(b) = worklist.pop() {
            for &y in &df[b] {
                if has_phi[y] != idx && (live_in[y][w] & bit != 0) {
                    has_phi[y] = idx;
                    let pv = alloc_v();
                    phi_vars[y].push((idx, pv));
                    worklist.push(y);
                }
            }
        }
    }

    // 4. Dominator-tree SSA renaming.
    let mut stacks: Vec<Vec<VReg>> = vec![Vec::new(); n_vars];
    let mut block_args: Vec<Vec<VReg>> = vec![Vec::new(); n_blocks];
    let mut entry_undef_inits: Vec<(Option<PReg>, VReg)> = Vec::new();
    let mut undef_vreg_for_var: Vec<Option<VReg>> = vec![None; n_vars];
    let mut shared_zero_undef: Option<VReg> = None;

    fn get_or_undef(
        idx: usize,
        ssa_vars: &[usize],
        entry_bindings: &HashMap<VReg, PReg>,
        stacks: &[Vec<VReg>],
        undef_vreg_for_var: &mut [Option<VReg>],
        shared_zero_undef: &mut Option<VReg>,
        entry_undef_inits: &mut Vec<(Option<PReg>, VReg)>,
        alloc_v: &mut impl FnMut() -> VReg,
    ) -> VReg {
        if let Some(&v) = stacks[idx].last() {
            v
        } else {
            let orig_v = VReg(ssa_vars[idx] as u32);
            // L52: Only consult explicit ABI `entry_bindings` — NEVER advisory `reg_hints`!
            if let Some(&pr) = entry_bindings.get(&orig_v) {
                *undef_vreg_for_var[idx].get_or_insert_with(|| {
                    let u = alloc_v();
                    entry_undef_inits.push((Some(pr), u));
                    u
                })
            } else {
                *shared_zero_undef.get_or_insert_with(|| {
                    let u = alloc_v();
                    entry_undef_inits.push((None, u));
                    u
                })
            }
        }
    }

    struct RenameCtx<'a> {
        blocks: &'a mut [MBlock],
        succs: &'a [Vec<usize>],
        dom_children: &'a [Vec<usize>],
        ssa_vars: &'a [usize],
        entry_bindings: &'a HashMap<VReg, PReg>,
        var_to_idx: &'a [usize],
        phi_vars: &'a [Vec<(usize, VReg)>],
        block_args: &'a mut [Vec<VReg>],
        stacks: &'a mut [Vec<VReg>],
        undef_vreg_for_var: &'a mut [Option<VReg>],
        shared_zero_undef: &'a mut Option<VReg>,
        entry_undef_inits: &'a mut Vec<(Option<PReg>, VReg)>,
        next_vreg: &'a mut u32,
    }

    impl RenameCtx<'_> {
        fn alloc_v(&mut self) -> VReg {
            let v = VReg(*self.next_vreg);
            *self.next_vreg += 1;
            v
        }

        fn read_reg(&mut self, r: Reg) -> Reg {
            match r {
                Reg::Phys(p) => Reg::Phys(p),
                Reg::Virt(v) => {
                    let idx = self.var_to_idx[v.0 as usize];
                    if idx == usize::MAX {
                        Reg::Virt(v)
                    } else {
                        let nv = get_or_undef(
                            idx,
                            self.ssa_vars,
                            self.entry_bindings,
                            self.stacks,
                            self.undef_vreg_for_var,
                            self.shared_zero_undef,
                            self.entry_undef_inits,
                            &mut || {
                                let v = VReg(*self.next_vreg);
                                *self.next_vreg += 1;
                                v
                            },
                        );
                        Reg::Virt(nv)
                    }
                }
            }
        }

        fn rename_block(&mut self, b: usize) {
            let mut pushed: Vec<usize> = Vec::new();
            for &(idx, pv) in &self.phi_vars[b] {
                self.stacks[idx].push(pv);
                pushed.push(idx);
            }

            let old = std::mem::take(&mut self.blocks[b].insts);
            let mut out = Vec::with_capacity(old.len());
            for mut inst in old {
                if let MInst::ParallelCopy(pairs) = inst {
                    // Snapshot all sources simultaneously BEFORE binding any destinations!
                    let resolved: Vec<(Reg, Reg)> = pairs
                        .into_iter()
                        .map(|(d, s)| (d, self.read_reg(s)))
                        .collect();
                    let mut phys_moves: Vec<(Reg, Reg)> = Vec::new();
                    for (d, s) in resolved {
                        match (d, s) {
                            (Reg::Virt(dv), Reg::Virt(sv)) => {
                                let idx = self.var_to_idx[dv.0 as usize];
                                debug_assert!(idx != usize::MAX);
                                self.stacks[idx].push(sv);
                                pushed.push(idx);
                            }
                            (Reg::Virt(dv), Reg::Phys(sp)) => {
                                let idx = self.var_to_idx[dv.0 as usize];
                                let fresh = self.alloc_v();
                                out.push(MInst::Mov {
                                    dst: Reg::Virt(fresh),
                                    src: Reg::Phys(sp),
                                });
                                if idx != usize::MAX {
                                    self.stacks[idx].push(fresh);
                                    pushed.push(idx);
                                }
                            }
                            (Reg::Phys(dp), s_reg) => {
                                phys_moves.push((Reg::Phys(dp), s_reg));
                            }
                        }
                    }
                    if !phys_moves.is_empty() {
                        emit_phys_parallel_copy(&phys_moves, &mut out);
                    }
                    continue;
                }

                // Rewrite uses first.
                rewrite_inst_uses(&mut inst, |r| *r = self.read_reg(*r));
                // Rewrite defs to fresh SSA vregs for any `ssa_var`.
                rewrite_inst_defs(&mut inst, |r| {
                    if let Reg::Virt(v) = *r {
                        let idx = self.var_to_idx[v.0 as usize];
                        if idx != usize::MAX {
                            let fresh = self.alloc_v();
                            self.stacks[idx].push(fresh);
                            pushed.push(idx);
                            *r = Reg::Virt(fresh);
                        }
                    }
                });
                out.push(inst);
            }
            self.blocks[b].insts = out;

            // Populate `block_args[b]` if `b` has a single successor with block params.
            // (Since critical edges are split, any successor with params MUST only be
            // entered from single-successor blocks!)
            if self.succs[b].len() == 1 {
                let s = self.succs[b][0];
                if !self.phi_vars[s].is_empty() {
                    let mut args = Vec::with_capacity(self.phi_vars[s].len());
                    for &(idx, _) in &self.phi_vars[s] {
                        let v = get_or_undef(
                            idx,
                            self.ssa_vars,
                            self.entry_bindings,
                            self.stacks,
                            self.undef_vreg_for_var,
                            self.shared_zero_undef,
                            self.entry_undef_inits,
                            &mut || {
                                let v = VReg(*self.next_vreg);
                                *self.next_vreg += 1;
                                v
                            },
                        );
                        args.push(v);
                    }
                    self.block_args[b] = args;
                }
            }

            let children = self.dom_children[b].clone();
            for c in children {
                self.rename_block(c);
            }
            for idx in pushed.into_iter().rev() {
                self.stacks[idx].pop();
            }
        }
    }

    let mut ctx = RenameCtx {
        blocks: &mut mfunc.blocks,
        succs: &succs,
        dom_children: &dom_children,
        ssa_vars: &ssa_vars,
        entry_bindings: &mfunc.entry_bindings,
        var_to_idx: &var_to_idx,
        phi_vars: &phi_vars,
        block_args: &mut block_args,
        stacks: &mut stacks,
        undef_vreg_for_var: &mut undef_vreg_for_var,
        shared_zero_undef: &mut shared_zero_undef,
        entry_undef_inits: &mut entry_undef_inits,
        next_vreg: &mut next_vreg,
    };
    ctx.rename_block(0);

    // Prepend entry initializations for any undefined vregs in entry block 0.
    // If the original vreg carries an ABI register hint (e.g. an unoptimized function
    // lowered without `recompute_uses()`), bind it from its ABI physical register.
    if !entry_undef_inits.is_empty() {
        let mut prefix: Vec<MInst> = entry_undef_inits
            .into_iter()
            .map(|(hint, v)| {
                if let Some(pr) = hint {
                    MInst::Mov {
                        dst: Reg::Virt(v),
                        src: Reg::Phys(pr),
                    }
                } else {
                    MInst::MovImm {
                        dst: Reg::Virt(v),
                        imm: 0,
                    }
                }
            })
            .collect();
        prefix.append(&mut mfunc.blocks[0].insts);
        mfunc.blocks[0].insts = prefix;
    }

    mfunc.vreg_count = next_vreg;
    let block_params: Vec<Vec<VReg>> = phi_vars
        .into_iter()
        .map(|ps| ps.into_iter().map(|(_, pv)| pv).collect())
        .collect();
    (block_params, block_args)
}

fn emit_phys_parallel_copy(pairs: &[(Reg, Reg)], out: &mut Vec<MInst>) {
    // Emit `(Phys <- Virt/Phys)` moves cleanly: Virt sources can be emitted directly via `Mov`,
    // and Phys-to-Phys cycles are broken via `R11`.
    let mut phys_to_phys: Vec<(PReg, PReg)> = Vec::new();
    let mut virt_to_phys: Vec<(PReg, VReg)> = Vec::new();
    for &(d, s) in pairs {
        match (d, s) {
            (Reg::Phys(dp), Reg::Phys(sp)) if dp != sp => phys_to_phys.push((dp, sp)),
            (Reg::Phys(dp), Reg::Virt(sv)) => virt_to_phys.push((dp, sv)),
            _ => {}
        }
    }
    // Emit phys->phys first (before overwriting phys with virt), breaking cycles with R11.
    while !phys_to_phys.is_empty() {
        if let Some(pos) = phys_to_phys
            .iter()
            .position(|&(d, _)| !phys_to_phys.iter().any(|&(_, s)| s == d))
        {
            let (d, s) = phys_to_phys.swap_remove(pos);
            out.push(MInst::Mov {
                dst: Reg::Phys(d),
                src: Reg::Phys(s),
            });
        } else {
            let (d, _) = phys_to_phys[0];
            out.push(MInst::Mov {
                dst: Reg::Phys(PReg::R11),
                src: Reg::Phys(d),
            });
            for (_, s) in &mut phys_to_phys {
                if *s == d {
                    *s = PReg::R11;
                }
            }
        }
    }
    for (dp, sv) in virt_to_phys {
        out.push(MInst::Mov {
            dst: Reg::Phys(dp),
            src: Reg::Virt(sv),
        });
    }
}

/// Cooper-Harvey-Kennedy iterative dominator tree computation.
fn compute_idom(n_blocks: usize, preds: &[Vec<usize>], succs: &[Vec<usize>]) -> Vec<usize> {
    let mut visited = vec![false; n_blocks];
    let mut postorder = Vec::with_capacity(n_blocks);
    let mut stack: Vec<(usize, usize)> = vec![(0, 0)];
    visited[0] = true;
    while let Some((b, idx)) = stack.last_mut() {
        let cur = *b;
        if *idx < succs[cur].len() {
            let s = succs[cur][*idx];
            *idx += 1;
            if !visited[s] {
                visited[s] = true;
                stack.push((s, 0));
            }
        } else {
            postorder.push(cur);
            stack.pop();
        }
    }
    let mut rpo_num = vec![usize::MAX; n_blocks];
    for (ri, &b) in postorder.iter().rev().enumerate() {
        rpo_num[b] = ri;
    }
    let mut idom = vec![usize::MAX; n_blocks];
    idom[0] = 0;
    let intersect = |mut a: usize, mut b: usize, idom: &[usize]| -> usize {
        while a != b {
            while rpo_num[a] > rpo_num[b] {
                a = idom[a];
            }
            while rpo_num[b] > rpo_num[a] {
                b = idom[b];
            }
        }
        a
    };
    let mut changed = true;
    while changed {
        changed = false;
        for &b in postorder.iter().rev() {
            if b == 0 {
                continue;
            }
            let mut new_idom = usize::MAX;
            for &p in &preds[b] {
                if idom[p] != usize::MAX {
                    new_idom = if new_idom == usize::MAX {
                        p
                    } else {
                        intersect(p, new_idom, &idom)
                    };
                }
            }
            if new_idom != usize::MAX && idom[b] != new_idom {
                idom[b] = new_idom;
                changed = true;
            }
        }
    }
    idom
}
