use super::*;
use super::operands::{
    rewrite_inst_defs, rewrite_inst_defs_xmm, rewrite_inst_uses, rewrite_inst_uses_xmm,
    visit_inst_defs, visit_inst_defs_xmm, visit_inst_uses, visit_inst_uses_xmm,
};
use super::pre_ra::block_succ_indices;

mod exit_index;

#[derive(Clone, Copy)]
enum EntryUndefInit {
    GprPhys(PReg, VReg),
    GprZero(VReg),
    XmmPhys(XmmReg, VReg),
    XmmZero(VReg),
}

#[inline]
fn bank1_mov(cls: RegClass, dst: XmmOperand, src: XmmOperand) -> MInst {
    match cls {
        RegClass::Vec256 => MInst::MovVecWide {
            dst,
            src,
            is_512: false,
        },
        RegClass::Vec512 => MInst::MovVecWide {
            dst,
            src,
            is_512: true,
        },
        _ => MInst::MovXmm { dst, src },
    }
}

#[inline]
fn bank1_zero(cls: RegClass, dst: XmmOperand) -> MInst {
    match cls {
        RegClass::Vec256 => MInst::ZeroVecWide { dst, is_512: false },
        RegClass::Vec512 => MInst::ZeroVecWide { dst, is_512: true },
        _ => MInst::ZeroXmm { dst },
    }
}

#[inline]
fn max_bank1_class(classes: &[RegClass]) -> RegClass {
    let mut best = RegClass::Vec128;
    for &c in classes {
        match c {
            RegClass::Vec512 => return RegClass::Vec512,
            RegClass::Vec256 => best = RegClass::Vec256,
            _ => {}
        }
    }
    best
}

fn visit_any_vreg_uses(inst: &MInst, mut f: impl FnMut(VReg)) {
    visit_inst_uses(inst, |r| {
        if let Reg::Virt(v) = r {
            f(v);
        }
    });
    visit_inst_uses_xmm(inst, |x| {
        if let XmmOperand::Virt(v) = x {
            f(v);
        }
    });
}

fn visit_any_vreg_defs(inst: &MInst, mut f: impl FnMut(VReg)) {
    visit_inst_defs(inst, |r| {
        if let Reg::Virt(v) = r {
            f(v);
        }
    });
    visit_inst_defs_xmm(inst, |x| {
        if let XmmOperand::Virt(v) = x {
            f(v);
        }
    });
}

/// Convert `MFunc` (which may have multi-def Bank-0/Bank-1 `VReg`s and `ParallelCopy`/`ParallelCopyXmm`)
/// into strict SSA form with explicit per-block parameters and edge arguments.
///
/// Returns `(block_params, block_args)` indexed by block index.
pub(super) fn construct_strict_ssa(mfunc: &mut MFunc) -> (Vec<Vec<VReg>>, Vec<Vec<VReg>>) {
    let n_blocks = mfunc.blocks.len();
    if n_blocks == 0 {
        return (Vec::new(), Vec::new());
    }
    let n_orig = mfunc.vreg_count as usize;
    if mfunc.vreg_classes.len() < n_orig {
        mfunc.vreg_classes.resize(n_orig, RegClass::Int);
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

    // 1. Identify all virtual registers (Bank 0 & Bank 1) and compute multi-def set.
    let mut def_count = vec![0u32; n_orig];
    let mut def_blocks: Vec<Vec<usize>> = vec![Vec::new(); n_orig];
    let mut pc_defined = vec![false; n_orig];

    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        for inst in &blk.insts {
            match inst {
                MInst::ParallelCopy(pairs) => {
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
                }
                MInst::ParallelCopyXmm(pairs) => {
                    for &(d, _) in pairs {
                        if let XmmOperand::Virt(v) = d {
                            let vi = v.0 as usize;
                            def_count[vi] += 1;
                            pc_defined[vi] = true;
                            if def_blocks[vi].last() != Some(&bi) {
                                def_blocks[vi].push(bi);
                            }
                        }
                    }
                }
                _ => {
                    visit_any_vreg_defs(inst, |v| {
                        let vi = v.0 as usize;
                        def_count[vi] += 1;
                        if def_blocks[vi].last() != Some(&bi) {
                            def_blocks[vi].push(bi);
                        }
                    });
                }
            }
        }
    }

    // Any vreg defined more than once, or written by a ParallelCopy/ParallelCopyXmm,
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

    // Also include any single-def vreg used without a dominating def (e.g. entry param
    // when `uses` was stale, or uninitialized high-word path).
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
            if !matches!(inst, MInst::ParallelCopy(_) | MInst::ParallelCopyXmm(_)) {
                visit_any_vreg_defs(inst, |v| {
                    if !is_ssa_var[v.0 as usize] {
                        def_pos_single[v.0 as usize] = (bi, ii);
                    }
                });
            }
        }
    }
    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        for (ii, inst) in blk.insts.iter().enumerate() {
            visit_any_vreg_uses(inst, |v| {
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
            });
        }
    }

    let mut next_vreg = mfunc.vreg_count;
    let mut vreg_classes = std::mem::take(&mut mfunc.vreg_classes);
    let alloc_typed_v = |cls: RegClass, next: &mut u32, classes: &mut Vec<RegClass>| -> VReg {
        let v = VReg(*next);
        *next += 1;
        classes.push(cls);
        v
    };

    let n_vars = ssa_vars.len();
    if n_vars == 0 {
        for blk in &mut mfunc.blocks {
            let old = std::mem::take(&mut blk.insts);
            let mut out = Vec::with_capacity(old.len());
            for inst in old {
                match inst {
                    MInst::ParallelCopy(pairs) => emit_phys_parallel_copy(&pairs, &mut out),
                    MInst::ParallelCopyXmm(pairs) => {
                        let phys_cls = max_bank1_class(&vreg_classes);
                        emit_phys_parallel_copy_xmm(
                            &pairs,
                            &mut vreg_classes,
                            &mut next_vreg,
                            phys_cls,
                            &mut out,
                        );
                    }
                    other => out.push(other),
                }
            }
            blk.insts = out;
        }
        mfunc.vreg_count = next_vreg;
        mfunc.vreg_classes = vreg_classes;
        return (vec![Vec::new(); n_blocks], vec![Vec::new(); n_blocks]);
    }

    // 2. Compute liveness (live_in) ONLY for `ssa_vars` so we place pruned block params.
    let words = n_vars.div_ceil(64);
    let mut blk_use = vec![vec![0u64; words]; n_blocks];
    let mut blk_def = vec![vec![0u64; words]; n_blocks];
    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        for inst in &blk.insts {
            visit_any_vreg_uses(inst, |v| {
                let idx = var_to_idx[v.0 as usize];
                if idx != usize::MAX {
                    let (w, bit) = (idx / 64, 1u64 << (idx % 64));
                    if blk_def[bi][w] & bit == 0 {
                        blk_use[bi][w] |= bit;
                    }
                }
            });
            visit_any_vreg_defs(inst, |v| {
                let idx = var_to_idx[v.0 as usize];
                if idx != usize::MAX {
                    let (w, bit) = (idx / 64, 1u64 << (idx % 64));
                    blk_def[bi][w] |= bit;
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
    let mut phi_vars: Vec<Vec<(usize, VReg)>> = vec![Vec::new(); n_blocks];
    let mut has_phi = vec![usize::MAX; n_blocks];
    let mut worklist: Vec<usize> = Vec::new();
    for (idx, &vi) in ssa_vars.iter().enumerate() {
        let cls = vreg_classes[vi];
        let (w, bit) = (idx / 64, 1u64 << (idx % 64));
        worklist.clear();
        for &db in &def_blocks[vi] {
            worklist.push(db);
        }
        while let Some(b) = worklist.pop() {
            for &y in &df[b] {
                if has_phi[y] != idx && (live_in[y][w] & bit != 0) {
                    has_phi[y] = idx;
                    let pv = alloc_typed_v(cls, &mut next_vreg, &mut vreg_classes);
                    phi_vars[y].push((idx, pv));
                    worklist.push(y);
                }
            }
        }
    }

    // 4. Dominator-tree SSA renaming.
    let mut stacks: Vec<Vec<VReg>> = vec![Vec::new(); n_vars];
    let mut block_args: Vec<Vec<VReg>> = vec![Vec::new(); n_blocks];
    let mut entry_undef_inits: Vec<EntryUndefInit> = Vec::new();
    let mut undef_vreg_for_var: Vec<Option<VReg>> = vec![None; n_vars];
    let mut shared_zero_undef: Option<VReg> = None;

    fn get_or_undef(
        idx: usize,
        ssa_vars: &[usize],
        entry_bindings: &HashMap<VReg, PReg>,
        entry_bindings_xmm: &HashMap<VReg, XmmReg>,
        vreg_classes: &mut Vec<RegClass>,
        stacks: &[Vec<VReg>],
        undef_vreg_for_var: &mut [Option<VReg>],
        shared_zero_undef: &mut Option<VReg>,
        entry_undef_inits: &mut Vec<EntryUndefInit>,
        next_vreg: &mut u32,
    ) -> VReg {
        if let Some(&v) = stacks[idx].last() {
            v
        } else {
            let orig_v = VReg(ssa_vars[idx] as u32);
            let cls = vreg_classes[orig_v.0 as usize];
            if cls.is_bank1() {
                *undef_vreg_for_var[idx].get_or_insert_with(|| {
                    let u = VReg(*next_vreg);
                    *next_vreg += 1;
                    vreg_classes.push(cls);
                    if let Some(&xr) = entry_bindings_xmm.get(&orig_v) {
                        entry_undef_inits.push(EntryUndefInit::XmmPhys(xr, u));
                    } else {
                        entry_undef_inits.push(EntryUndefInit::XmmZero(u));
                    }
                    u
                })
            } else if let Some(&pr) = entry_bindings.get(&orig_v) {
                // L52: Only consult explicit ABI `entry_bindings` — NEVER advisory `reg_hints`!
                *undef_vreg_for_var[idx].get_or_insert_with(|| {
                    let u = VReg(*next_vreg);
                    *next_vreg += 1;
                    vreg_classes.push(RegClass::Int);
                    entry_undef_inits.push(EntryUndefInit::GprPhys(pr, u));
                    u
                })
            } else {
                *shared_zero_undef.get_or_insert_with(|| {
                    let u = VReg(*next_vreg);
                    *next_vreg += 1;
                    vreg_classes.push(RegClass::Int);
                    entry_undef_inits.push(EntryUndefInit::GprZero(u));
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
        entry_bindings_xmm: &'a HashMap<VReg, XmmReg>,
        vreg_classes: &'a mut Vec<RegClass>,
        var_to_idx: &'a [usize],
        phi_vars: &'a [Vec<(usize, VReg)>],
        block_args: &'a mut [Vec<VReg>],
        stacks: &'a mut [Vec<VReg>],
        undef_vreg_for_var: &'a mut [Option<VReg>],
        shared_zero_undef: &'a mut Option<VReg>,
        entry_undef_inits: &'a mut Vec<EntryUndefInit>,
        next_vreg: &'a mut u32,
    }

    impl RenameCtx<'_> {
        fn alloc_v(&mut self, cls: RegClass) -> VReg {
            let v = VReg(*self.next_vreg);
            *self.next_vreg += 1;
            self.vreg_classes.push(cls);
            v
        }

        fn read_vreg(&mut self, v: VReg) -> VReg {
            let idx = self.var_to_idx[v.0 as usize];
            if idx == usize::MAX {
                v
            } else {
                get_or_undef(
                    idx,
                    self.ssa_vars,
                    self.entry_bindings,
                    self.entry_bindings_xmm,
                    self.vreg_classes,
                    self.stacks,
                    self.undef_vreg_for_var,
                    self.shared_zero_undef,
                    self.entry_undef_inits,
                    self.next_vreg,
                )
            }
        }

        fn read_reg(&mut self, r: Reg) -> Reg {
            match r {
                Reg::Phys(p) => Reg::Phys(p),
                Reg::Virt(v) => Reg::Virt(self.read_vreg(v)),
            }
        }

        fn read_xmm(&mut self, x: XmmOperand) -> XmmOperand {
            match x {
                XmmOperand::Phys(p) => XmmOperand::Phys(p),
                XmmOperand::Virt(v) => XmmOperand::Virt(self.read_vreg(v)),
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
                                let fresh = self.alloc_v(RegClass::Int);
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
                if let MInst::ParallelCopyXmm(pairs) = inst {
                    let resolved: Vec<(XmmOperand, XmmOperand)> = pairs
                        .into_iter()
                        .map(|(d, s)| (d, self.read_xmm(s)))
                        .collect();
                    let mut phys_moves: Vec<(XmmOperand, XmmOperand)> = Vec::new();
                    for (d, s) in resolved {
                        match (d, s) {
                            (XmmOperand::Virt(dv), XmmOperand::Virt(sv)) => {
                                let idx = self.var_to_idx[dv.0 as usize];
                                debug_assert!(idx != usize::MAX);
                                self.stacks[idx].push(sv);
                                pushed.push(idx);
                            }
                            (XmmOperand::Virt(dv), XmmOperand::Phys(sp)) => {
                                let idx = self.var_to_idx[dv.0 as usize];
                                let cls = self.vreg_classes[dv.0 as usize];
                                let fresh = self.alloc_v(cls);
                                out.push(bank1_mov(
                                    cls,
                                    XmmOperand::Virt(fresh),
                                    XmmOperand::Phys(sp),
                                ));
                                if idx != usize::MAX {
                                    self.stacks[idx].push(fresh);
                                    pushed.push(idx);
                                }
                            }
                            (XmmOperand::Phys(dp), s_xmm) => {
                                phys_moves.push((XmmOperand::Phys(dp), s_xmm));
                            }
                        }
                    }
                    if !phys_moves.is_empty() {
                        let phys_cls = max_bank1_class(self.vreg_classes);
                        emit_phys_parallel_copy_xmm(
                            &phys_moves,
                            self.vreg_classes,
                            self.next_vreg,
                            phys_cls,
                            &mut out,
                        );
                    }
                    continue;
                }

                // Rewrite uses first (both GPR and Bank-1 XMM).
                rewrite_inst_uses(&mut inst, |r| *r = self.read_reg(*r));
                rewrite_inst_uses_xmm(&mut inst, |x| *x = self.read_xmm(*x));
                // Rewrite defs to fresh SSA vregs for any `ssa_var` (preserving RegClass!).
                rewrite_inst_defs(&mut inst, |r| {
                    if let Reg::Virt(v) = *r {
                        let idx = self.var_to_idx[v.0 as usize];
                        if idx != usize::MAX {
                            let cls = self.vreg_classes[v.0 as usize];
                            let fresh = self.alloc_v(cls);
                            self.stacks[idx].push(fresh);
                            pushed.push(idx);
                            *r = Reg::Virt(fresh);
                        }
                    }
                });
                rewrite_inst_defs_xmm(&mut inst, |x| {
                    if let XmmOperand::Virt(v) = *x {
                        let idx = self.var_to_idx[v.0 as usize];
                        if idx != usize::MAX {
                            let cls = self.vreg_classes[v.0 as usize];
                            let fresh = self.alloc_v(cls);
                            self.stacks[idx].push(fresh);
                            pushed.push(idx);
                            *x = XmmOperand::Virt(fresh);
                        }
                    }
                });
                out.push(inst);
            }
            self.blocks[b].insts = out;

            if self.succs[b].len() == 1 {
                let s = self.succs[b][0];
                if !self.phi_vars[s].is_empty() {
                    let mut args = Vec::with_capacity(self.phi_vars[s].len());
                    for &(idx, _) in &self.phi_vars[s] {
                        let v = get_or_undef(
                            idx,
                            self.ssa_vars,
                            self.entry_bindings,
                            self.entry_bindings_xmm,
                            self.vreg_classes,
                            self.stacks,
                            self.undef_vreg_for_var,
                            self.shared_zero_undef,
                            self.entry_undef_inits,
                            self.next_vreg,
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
        entry_bindings_xmm: &mfunc.entry_bindings_xmm,
        vreg_classes: &mut vreg_classes,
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

    if !entry_undef_inits.is_empty() {
        let mut prefix: Vec<MInst> = entry_undef_inits
            .into_iter()
            .map(|init| match init {
                EntryUndefInit::GprPhys(pr, v) => MInst::Mov {
                    dst: Reg::Virt(v),
                    src: Reg::Phys(pr),
                },
                EntryUndefInit::GprZero(v) => MInst::MovImm {
                    dst: Reg::Virt(v),
                    imm: 0,
                },
                EntryUndefInit::XmmPhys(xr, v) => {
                    let cls = vreg_classes[v.0 as usize];
                    bank1_mov(cls, XmmOperand::Virt(v), XmmOperand::Phys(xr))
                }
                EntryUndefInit::XmmZero(v) => {
                    let cls = vreg_classes[v.0 as usize];
                    bank1_zero(cls, XmmOperand::Virt(v))
                }
            })
            .collect();
        prefix.append(&mut mfunc.blocks[0].insts);
        mfunc.blocks[0].insts = prefix;
    }

    mfunc.vreg_count = next_vreg;
    mfunc.vreg_classes = vreg_classes;
    let block_params: Vec<Vec<VReg>> = phi_vars
        .into_iter()
        .map(|ps| ps.into_iter().map(|(_, pv)| pv).collect())
        .collect();
    if !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_exit_index") {
        exit_index::sink(&mut mfunc.blocks, &preds, &block_args, next_vreg as usize);
    }
    (block_params, block_args)
}

fn emit_phys_parallel_copy(pairs: &[(Reg, Reg)], out: &mut Vec<MInst>) {
    let mut phys_to_phys: Vec<(PReg, PReg)> = Vec::new();
    let mut virt_to_phys: Vec<(PReg, VReg)> = Vec::new();
    for &(d, s) in pairs {
        match (d, s) {
            (Reg::Phys(dp), Reg::Phys(sp)) if dp != sp => phys_to_phys.push((dp, sp)),
            (Reg::Phys(dp), Reg::Virt(sv)) => virt_to_phys.push((dp, sv)),
            _ => {}
        }
    }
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

fn emit_phys_parallel_copy_xmm(
    pairs: &[(XmmOperand, XmmOperand)],
    vreg_classes: &mut Vec<RegClass>,
    next_vreg: &mut u32,
    phys_cls: RegClass,
    out: &mut Vec<MInst>,
) {
    let mut phys_to_phys: Vec<(XmmReg, XmmReg)> = Vec::new();
    let mut virt_to_phys: Vec<(XmmReg, VReg, RegClass)> = Vec::new();
    for &(d, s) in pairs {
        match (d, s) {
            (XmmOperand::Phys(dp), XmmOperand::Phys(sp)) if dp != sp => {
                phys_to_phys.push((dp, sp))
            }
            (XmmOperand::Phys(dp), XmmOperand::Virt(sv)) => {
                let cls = vreg_classes
                    .get(sv.0 as usize)
                    .copied()
                    .unwrap_or(RegClass::Vec128);
                virt_to_phys.push((dp, sv, cls));
            }
            _ => {}
        }
    }
    while !phys_to_phys.is_empty() {
        if let Some(pos) = phys_to_phys
            .iter()
            .position(|&(d, _)| !phys_to_phys.iter().any(|&(_, s)| s == d))
        {
            let (d, s) = phys_to_phys.swap_remove(pos);
            out.push(bank1_mov(
                phys_cls,
                XmmOperand::Phys(d),
                XmmOperand::Phys(s),
            ));
        } else {
            // Break phys->phys cycle cleanly with a fresh Bank-1 VReg (zero hardcoded scratch!).
            let (d, s) = phys_to_phys.swap_remove(0);
            let tmp = VReg(*next_vreg);
            *next_vreg += 1;
            vreg_classes.push(phys_cls);
            out.push(bank1_mov(
                phys_cls,
                XmmOperand::Virt(tmp),
                XmmOperand::Phys(d),
            ));
            out.push(bank1_mov(
                phys_cls,
                XmmOperand::Phys(d),
                XmmOperand::Phys(s),
            ));
            for (pd, ps) in &mut phys_to_phys {
                if *ps == d {
                    virt_to_phys.push((*pd, tmp, phys_cls));
                    *ps = *pd; // mark handled
                }
            }
            phys_to_phys.retain(|&(pd, ps)| pd != ps);
        }
    }
    for (dp, sv, cls) in virt_to_phys {
        out.push(bank1_mov(
            cls,
            XmmOperand::Phys(dp),
            XmmOperand::Virt(sv),
        ));
    }
}

/// Standard Cooper-Harvey-Kennedy iterative dominator tree over `0..n_blocks`.
fn compute_idom(n_blocks: usize, preds: &[Vec<usize>], succs: &[Vec<usize>]) -> Vec<usize> {
    // Compute RPO order from block 0.
    let mut visited = vec![false; n_blocks];
    let mut postorder = Vec::with_capacity(n_blocks);
    let mut stack: Vec<(usize, usize)> = vec![(0, 0)];
    visited[0] = true;
    while let Some((b, si)) = stack.pop() {
        if si < succs[b].len() {
            stack.push((b, si + 1));
            let s = succs[b][si];
            if !visited[s] {
                visited[s] = true;
                stack.push((s, 0));
            }
        } else {
            postorder.push(b);
        }
    }
    postorder.reverse();
    let rpo = postorder;
    let mut rpo_num = vec![usize::MAX; n_blocks];
    for (pos, &b) in rpo.iter().enumerate() {
        rpo_num[b] = pos;
    }

    let mut idom = vec![usize::MAX; n_blocks];
    idom[0] = 0;
    let intersect = |mut b1: usize, mut b2: usize, idom: &[usize]| -> usize {
        while b1 != b2 {
            while rpo_num[b1] > rpo_num[b2] {
                b1 = idom[b1];
            }
            while rpo_num[b2] > rpo_num[b1] {
                b2 = idom[b2];
            }
        }
        b1
    };
    let mut changed = true;
    while changed {
        changed = false;
        for &b in rpo.iter().skip(1) {
            let mut new_idom = usize::MAX;
            for &p in &preds[b] {
                if idom[p] != usize::MAX {
                    if new_idom == usize::MAX {
                        new_idom = p;
                    } else {
                        new_idom = intersect(p, new_idom, &idom);
                    }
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
