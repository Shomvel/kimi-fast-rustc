use super::*;

impl<'a> IselCtx<'a> {
    pub(super) fn invalidate_xmm_cache(&mut self) {
        self.val_to_xmm.clear();
        self.xmm_owner = [None; 16];
        self.xmm_alias_count = [0; 16];
    }

    pub(super) fn bind_xmm(&mut self, v: ValueId, rx: u8) {
        if rx < 3 || rx >= 16 {
            return;
        }
        let idx = rx as usize;
        if self.xmm_alias_count[idx] > 0 {
            self.val_to_xmm.retain(|_, &mut r| r != rx);
        }
        self.xmm_owner[idx] = Some(v);
        self.xmm_alias_count[idx] = 1;
        self.val_to_xmm.insert(v, rx);
    }

    pub(super) fn alias_xmm(&mut self, v: ValueId, rx: u8) {
        if rx < 3 || rx >= 16 {
            return;
        }
        self.val_to_xmm.insert(v, rx);
        self.xmm_alias_count[rx as usize] = self.xmm_alias_count[rx as usize].saturating_add(1);
    }

    pub(super) fn is_xmm_reg_dead(&self, rx: u8) -> bool {
        if (self.pinned_xmm_mask & (1u16 << rx)) != 0 {
            return false;
        }
        let idx = rx as usize;
        if self.xmm_alias_count[idx] == 0 {
            return true;
        }
        // Check if EVERY live value currently mapped to `rx` has passed its last use in this block.
        self.val_to_xmm.iter().all(|(&val, &r)| {
            if r != rx {
                return true;
            }
            self.xmm_last_use
                .get(&val)
                .is_none_or(|&lu| lu < self.xmm_cur_pos)
        })
    }

    pub(super) fn is_xmm_reg_pinned(&self, rx: u8) -> bool {
        if (self.pinned_xmm_mask & (1u16 << rx)) != 0 {
            return true;
        }
        self.val_to_xmm.iter().any(|(&val, &r)| {
            r == rx
                && self.xmm_only_vals.contains(&val)
                && self
                    .xmm_last_use
                    .get(&val)
                    .is_some_and(|&lu| lu >= self.xmm_cur_pos)
        })
    }

    pub(super) fn alloc_xmm_reg(&mut self, avoid1: u8, avoid2: u8) -> Option<u8> {
        // 1. Prefer an empty or dead register in `xmm3..=xmm15` (excluding loop-pinned regs).
        for r in 3..16u8 {
            if r == avoid1 || r == avoid2 || (self.pinned_xmm_mask & (1u16 << r)) != 0 {
                continue;
            }
            if self.is_xmm_reg_dead(r) {
                return Some(r);
            }
        }
        // 2. Otherwise evict a non-pinned register (whose GPR copy already exists).
        for step in 0..13u8 {
            let r = 3 + ((self.xmm_rr_cursor - 3 + step) % 13);
            if r == avoid1 || r == avoid2 || (self.pinned_xmm_mask & (1u16 << r)) != 0 {
                continue;
            }
            if !self.is_xmm_reg_pinned(r) {
                self.xmm_rr_cursor = 3 + ((r - 3 + 1) % 13);
                return Some(r);
            }
        }
        None
    }

    pub(super) fn can_reuse_xmm_in_place(&self, _v: ValueId, rx: u8, other_rx: u8) -> bool {
        if rx < 3 || rx >= 16 || rx == other_rx {
            return false;
        }
        if (self.pinned_xmm_mask & (1u16 << rx)) != 0 {
            // Wave F2: Allow in-place overwrite of a loop-pinned `BlockParam` register
            // (never a loop-invariant `inv_vals` register!) inside a single-block `LoopXmmPlan`
            // when the `bp` is never read outside the loop AND every alias currently in `rx`
            // has its last use at or before `self.xmm_cur_pos`!
            let Some(pi) = self.cur_loop_xmm_plan else {
                return false;
            };
            let plan = &self.loop_xmm_plans[pi];
            if plan.hot_blocks.len() != 1
                || !plan.bp_vals.iter().any(|b| b.reg == rx && !b.used_outside)
            {
                return false;
            }
        }
        // Safe to overwrite `rx` in-place whenever EVERY value currently mapped to `rx`
        // (including `Copy`/`Transmute` aliases!) has its last use at or before `cur_pos`.
        self.val_to_xmm.iter().all(|(&val, &r)| {
            if r != rx {
                return true;
            }
            self.xmm_last_use
                .get(&val)
                .is_none_or(|&lu| lu <= self.xmm_cur_pos)
        })
    }

    pub(super) fn ptr_is_narrow_written_slot(&self, mut ptr: ValueId) -> bool {
        for _ in 0..6 {
            if !ptr.is_valid() || ptr.index() >= self.func.insts.len() {
                return false;
            }
            let r = self.func.inst(ptr);
            match r.op {
                Opcode::SlotAddr => return self.narrow_written_slots.contains(&(r.aux as usize)),
                Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr => ptr = ValueId(r.a),
                Opcode::Cast
                    if matches!(
                        decode_cast(r.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    ptr = ValueId(r.a);
                }
                _ => return false,
            }
        }
        false
    }

    pub(super) fn pinned_xmm_slot_reg(&self, mut ptr: ValueId, aux_off: u32) -> Option<u8> {
        let pi = self.cur_loop_xmm_plan?;
        let mut total_off = aux_off;
        for _ in 0..6 {
            if !ptr.is_valid() || ptr.index() >= self.func.insts.len() {
                return None;
            }
            let r = self.func.inst(ptr);
            match r.op {
                Opcode::SlotAddr => {
                    if total_off != 0 {
                        return None;
                    }
                    let si = r.aux as usize;
                    return self.loop_xmm_plans[pi]
                        .slots
                        .iter()
                        .find(|s| s.slot_id == si)
                        .map(|s| s.reg);
                }
                Opcode::Copy => ptr = ValueId(r.a),
                Opcode::Cast
                    if matches!(
                        decode_cast(r.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    ptr = ValueId(r.a);
                }
                Opcode::FieldAddr => {
                    total_off = total_off.checked_add(r.aux)?;
                    ptr = ValueId(r.a);
                }
                _ => return None,
            }
        }
        None
    }

    pub(super) fn prepare_block_xmm(&mut self, bb: BlockId) {
        self.invalidate_xmm_cache();
        self.xmm_last_use.clear();
        self.xmm_only_vals.clear();
        self.cur_defer_exit_vals = None;
        self.xmm_cur_pos = 0;
        self.xmm_rr_cursor = 3;
        self.pinned_xmm_mask = 0;

        // Pre-bind loop-pinned 128-bit XMM invariants & BlockParams when inside a `LoopXmmPlan`.
        if let Some(pi) = self.cur_loop_xmm_plan {
            self.pinned_xmm_mask = self.loop_xmm_plans[pi].reg_mask;
            let invs = self.loop_xmm_plans[pi].inv_vals.clone();
            let inv_als = self.loop_xmm_plans[pi].inv_aliases.clone();
            let bps = self.loop_xmm_plans[pi].bp_vals.clone();
            for (v, rx) in invs {
                self.val_to_xmm.insert(v, rx);
            }
            for (al, rx) in inv_als {
                self.val_to_xmm.insert(al, rx);
            }
            for b in bps {
                self.val_to_xmm.insert(b.bp, b.reg);
            }
        }

        let block = &self.func.blocks[bb.index()];
        let has_xmm_work = self.cur_loop_xmm_plan.is_some()
            || self.preheader_to_xmm_plan.contains_key(&bb)
            || block.insts.iter().any(|&v| {
                let r = self.func.inst(v);
                !r.is_dead()
                    && (r.op == Opcode::Simd128
                        || r.op == Opcode::FloatIntrinsic
                        || (r.op == Opcode::BinOp
                            && self.float_bits_of_ty(self.func.ty(ValueId(r.a))).is_some()))
            });
        if !has_xmm_work {
            return;
        }

        // Track block-local def positions, call positions, last uses, and XMM-only candidates.
        let mut def_pos: HashMap<ValueId, usize> = HashMap::default();
        let mut call_positions: Vec<usize> = Vec::new();
        let mut xmm_use_count: HashMap<ValueId, u32> = HashMap::default();
        // Values whose uses include a terminator edge arg directly consumed by a pinned XMM target.
        let mut term_xmm_use_vals: HashSet<ValueId> = HashSet::default();

        for (pos, &v) in block.insts.iter().enumerate() {
            let rec = self.func.inst(v);
            if rec.is_dead() {
                continue;
            }
            def_pos.insert(v, pos);
            let is_call = match rec.op {
                Opcode::Call => self.func.callees[rec.aux as usize].atomic_kind.is_none(),
                Opcode::CallIndirect
                | Opcode::InlineAsm
                | Opcode::HeapAlloc
                | Opcode::HeapFree
                | Opcode::CopyBytes => true,
                Opcode::Simd128 => {
                    decode_simd128(rec.aux) == kfrc_body::Simd128Op::Sha256Rnds2
                }
                Opcode::BinOp => {
                    decode_binop(rec.aux) == BinaryOp::Rem
                        && self.float_bits_of_ty(self.func.ty(ValueId(rec.a))).is_some()
                }
                Opcode::FloatIntrinsic => matches!(
                    decode_float_intrinsic(rec.aux),
                    FloatIntrinsic::Floor
                        | FloatIntrinsic::Ceil
                        | FloatIntrinsic::Trunc
                        | FloatIntrinsic::Round
                        | FloatIntrinsic::RoundTiesEven
                        | FloatIntrinsic::Fma
                ),
                _ => false,
            };
            if is_call {
                call_positions.push(pos);
            }
            self.func.for_each_operand(v, |op| {
                self.xmm_last_use.insert(op, pos);
            });
            // Count direct XMM-compatible uses inside this block.
            match rec.op {
                Opcode::Simd128 => {
                    let sop = decode_simd128(rec.aux);
                    if sop != kfrc_body::Simd128Op::Sha256Rnds2 {
                        let ops = self.func.extra_slice(rec.a, rec.b);
                        if let Some(&a0) = ops.first()
                            && sop.splat_bits().is_none()
                        {
                            *xmm_use_count.entry(ValueId(a0)).or_insert(0) += 1;
                        }
                        if let Some(&b0) = ops.get(1)
                            && !sop.is_shift_i32()
                        {
                            *xmm_use_count.entry(ValueId(b0)).or_insert(0) += 1;
                        }
                    }
                }
                Opcode::BinOp => {
                    let op = decode_binop(rec.aux);
                    if op != BinaryOp::Rem
                        && self.float_bits_of_ty(self.func.ty(ValueId(rec.a))).is_some()
                    {
                        *xmm_use_count.entry(ValueId(rec.a)).or_insert(0) += 1;
                        *xmm_use_count.entry(ValueId(rec.b)).or_insert(0) += 1;
                    }
                }
                Opcode::Store => {
                    let val_id = ValueId(rec.b);
                    if self
                        .func
                        .types
                        .size_align(self.func.ty(val_id))
                        .is_some_and(|sa| sa.size == 16)
                    {
                        *xmm_use_count.entry(val_id).or_insert(0) += 1;
                    }
                }
                _ => {}
            }
        }
        // Check terminator uses: if an edge arg goes directly into a pinned `LoopXmmPlan`
        // header BlockParam, count it as an XMM use so the producer never unpacks to GPR!
        let term_pos = block.insts.len();
        let active_plan = self
            .cur_loop_xmm_plan
            .or_else(|| self.preheader_to_xmm_plan.get(&bb).copied());
        match &block.term {
            Terminator::Branch { cond, .. } => {
                self.xmm_last_use.insert(*cond, term_pos);
            }
            Terminator::Switch { discriminant, .. } => {
                self.xmm_last_use.insert(*discriminant, term_pos);
            }
            Terminator::Return(Some(rv)) => {
                self.xmm_last_use.insert(*rv, term_pos);
            }
            _ => {}
        }
        let mut targets_to_record: Vec<JumpTarget> = Vec::new();
        block.term.for_each_target(|t| targets_to_record.push(t));
        for t in targets_to_record {
            let args = self.func.edge_arg_slice(t.args);
            let dst_params = &self.func.blocks[t.block.index()].params;
            for (&dst_p, &a) in dst_params.iter().zip(args.iter()) {
                self.xmm_last_use.insert(a, term_pos);
                let is_pinned_header_edge = active_plan.is_some_and(|pi| {
                    self.loop_xmm_plans[pi].header == t.block
                        && self.loop_xmm_plans[pi]
                            .bp_vals
                            .iter()
                            .any(|b| b.bp == dst_p)
                });
                // Wave E4: Also count 16-byte loop-exit edge args defined in `bb` as XMM uses!
                // `emit_edge_copies` unpacks `xmm_only` values directly on the cold exit edge,
                // eliminating dead `movq`/`movhlps` cross-domain unpacks inside hot SIMD loops!
                let is_loop_exit_xmm_edge = self.cur_loop_xmm_plan.is_some_and(|pi| {
                    !self.loop_xmm_plans[pi].hot_blocks.contains(&t.block)
                        && def_pos.contains_key(&a)
                        && self
                            .func
                            .types
                            .size_align(self.func.ty(a))
                            .is_some_and(|sa| sa.size == 16)
                        && self
                            .func
                            .types
                            .size_align(self.func.ty(dst_p))
                            .is_some_and(|sa| sa.size == 16)
                });
                if is_pinned_header_edge || is_loop_exit_xmm_edge {
                    *xmm_use_count.entry(a).or_insert(0) += 1;
                    term_xmm_use_vals.insert(a);
                }
            }
        }
        // Wave F2: If `bb` has a sole-predecessor non-hot exit block `exit_bb` (e.g.
        // `check_tail_bb` after 2x SIMD runtime unrolling), count 16-byte uses in `exit_bb`
        // as XMM uses and defer `MovFromXmm`/`MovHiFromXmm` to the entry of `exit_bb`!
        let mut defer_cands: Option<(BlockId, Vec<ValueId>)> = None;
        if let Some(&exit_bb) = self.sole_pred_exit.get(&bb) {
            let mut exit_use_counts: HashMap<ValueId, u32> = HashMap::default();
            let mut record_exit_use = |op: ValueId| {
                if def_pos.contains_key(&op)
                    && self
                        .func
                        .types
                        .size_align(self.func.ty(op))
                        .is_some_and(|sa| sa.size == 16)
                {
                    *exit_use_counts.entry(op).or_insert(0) += 1;
                }
            };
            let exit_blk = &self.func.blocks[exit_bb.index()];
            for &ev in &exit_blk.insts {
                if !self.func.inst(ev).is_dead() {
                    self.func.for_each_operand(ev, &mut record_exit_use);
                }
            }
            match &exit_blk.term {
                Terminator::Branch { cond, .. } => record_exit_use(*cond),
                Terminator::Switch { discriminant, .. } => record_exit_use(*discriminant),
                Terminator::Return(Some(rv)) => record_exit_use(*rv),
                _ => {}
            }
            exit_blk.term.for_each_target(|t| {
                for &a in self.func.edge_arg_slice(t.args) {
                    record_exit_use(a);
                }
            });
            if !exit_use_counts.is_empty() {
                let mut cands = Vec::with_capacity(exit_use_counts.len());
                for (v, cnt) in exit_use_counts {
                    *xmm_use_count.entry(v).or_insert(0) += cnt;
                    self.xmm_last_use.insert(v, term_pos);
                    term_xmm_use_vals.insert(v);
                    cands.push(v);
                }
                defer_cands = Some((exit_bb, cands));
            }
        }
        // In a preheader, loop-invariant pinned values preloaded before the terminator also
        // consume their XMM register directly!
        if let Some(&pi) = self.preheader_to_xmm_plan.get(&bb) {
            for &(iv, _) in &self.loop_xmm_plans[pi].inv_vals {
                if def_pos.contains_key(&iv) {
                    self.xmm_last_use.insert(iv, term_pos);
                }
            }
        }

        // Walk block instructions in REVERSE order so 16-byte `Copy` / `Cast(Transmute)` chains
        // propagate `xmm_only_vals` and `xmm_use_count` cleanly back to `Load` / `Simd128`!
        for (pos, &v) in block.insts.iter().enumerate().rev() {
            let rec = self.func.inst(v);
            if rec.is_dead() || rec.uses == 0 || rec.uses == u8::MAX {
                continue;
            }
            let is_copy_16 = (rec.op == Opcode::Copy
                || (rec.op == Opcode::Cast
                    && matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    )))
                && self
                    .func
                    .types
                    .size_align(self.func.ty(v))
                    .is_some_and(|sa| sa.size == 16)
                && self
                    .func
                    .types
                    .size_align(self.func.ty(ValueId(rec.a)))
                    .is_some_and(|sa| sa.size == 16);
            let is_xmm_producer = is_copy_16
                || match rec.op {
                    Opcode::Simd128 => !decode_simd128(rec.aux).is_bitmask(),
                    Opcode::BinOp => {
                        let op = decode_binop(rec.aux);
                        !matches!(
                            op,
                            BinaryOp::Eq
                                | BinaryOp::Ne
                                | BinaryOp::Lt
                                | BinaryOp::Le
                                | BinaryOp::Gt
                                | BinaryOp::Ge
                                | BinaryOp::Rem
                        ) && self.float_bits_of_ty(self.func.ty(ValueId(rec.a))).is_some()
                    }
                    Opcode::Load => self
                        .func
                        .types
                        .size_align(self.func.ty(v))
                        .is_some_and(|sa| sa.size == 16),
                    _ => false,
                };
            if !is_xmm_producer {
                continue;
            }
            let xuses = xmm_use_count.get(&v).copied().unwrap_or(0);
            if xuses != u32::from(rec.uses) {
                continue;
            }
            let Some(&lu) = self.xmm_last_use.get(&v) else {
                continue;
            };
            if lu >= term_pos && !term_xmm_use_vals.contains(&v) {
                continue;
            }
            if call_positions.iter().any(|&cp| cp > pos && cp < lu) {
                continue;
            }
            self.xmm_only_vals.insert(v);
            if is_copy_16 {
                let src = ValueId(rec.a);
                *xmm_use_count.entry(src).or_insert(0) += 1;
                if term_xmm_use_vals.contains(&v) {
                    term_xmm_use_vals.insert(src);
                }
                let prev_lu = self.xmm_last_use.get(&src).copied().unwrap_or(0);
                self.xmm_last_use.insert(src, prev_lu.max(lu));
            }
        }
        if let Some((exit_bb, cands)) = defer_cands {
            let kept: Vec<ValueId> = cands
                .into_iter()
                .filter(|v| self.xmm_only_vals.contains(v))
                .collect();
            if !kept.is_empty() {
                self.cur_defer_exit_vals = Some((exit_bb, kept));
            }
        }
    }

    pub(super) fn alloc_synth_label(&mut self) -> u32 {
        let lbl = self.next_synth_label;
        self.next_synth_label += 1;
        lbl
    }

    pub(super) fn alloc_vreg(&mut self) -> VReg {
        let v = VReg(self.next_vreg);
        self.next_vreg += 1;
        v
    }

    pub(super) fn vreg_of(&mut self, v: ValueId) -> VReg {
        if let Some(existing) = self.val_to_vreg[v.index()] {
            return existing;
        }
        let vr = self.alloc_vreg();
        self.val_to_vreg[v.index()] = Some(vr);
        vr
    }

    pub(super) fn is_128_int(&self, ty: kfrc_body::TyId) -> Option<bool> {
        match self.func.types.shape(ty) {
            TypeShape::Int { width, signed } if width.bits(64) == 128 => Some(*signed),
            _ => None,
        }
    }

    /// Match 64-bit `(lo >> k) | (hi << (64 - k))` (either operand order) for `1 <= k <= 63`,
    /// returning `(lo, hi, k)` for single-instruction `shrdq $k, hi, dst`.
    pub(super) fn match_shrd64_or(&self, a: ValueId, b: ValueId) -> Option<(ValueId, ValueId, u8)> {
        let try_pair = |shr_v: ValueId, shl_v: ValueId| -> Option<(ValueId, ValueId, u8)> {
            let sr = self.func.inst(shr_v);
            let sl = self.func.inst(shl_v);
            if sr.op != Opcode::BinOp || sl.op != Opcode::BinOp {
                return None;
            }
            let sr_op = decode_binop(sr.aux);
            let sl_op = decode_binop(sl.aux);
            if !matches!(sr_op, BinaryOp::Shr | BinaryOp::ShrUnchecked)
                || sr.is_signed()
                || !matches!(self.func.scalar_int_info(self.func.ty(shr_v)), Some((64, false)))
            {
                return None;
            }
            if !matches!(sl_op, BinaryOp::Shl | BinaryOp::ShlUnchecked)
                || !matches!(self.func.scalar_int_info(self.func.ty(shl_v)), Some((64, _)))
            {
                return None;
            }
            let k_r = self.const_i32(ValueId(sr.b))?;
            let k_l = self.const_i32(ValueId(sl.b))?;
            if (1..=63).contains(&k_r) && k_l == 64 - k_r {
                Some((ValueId(sr.a), ValueId(sl.a), k_r as u8))
            } else {
                None
            }
        };
        try_pair(a, b).or_else(|| try_pair(b, a))
    }

    pub(super) fn vreg_hi_or_zero(&mut self, v: ValueId, out: &mut Vec<MInst>) -> VReg {
        if let Some(hi) = self.val_to_vreg_hi[v.index()] {
            return hi;
        }
        let z = self.alloc_vreg();
        self.remat_consts.insert(z, 0);
        out.push(MInst::MovImm {
            dst: Reg::Virt(z),
            imm: 0,
        });
        z
    }

    pub(super) fn emit_sext_from_bits(&mut self, src: VReg, src_bits: u8, out: &mut Vec<MInst>) -> VReg {
        if src_bits >= 64 {
            return src;
        }
        let shift = (64 - src_bits) as i32;
        let tmp = self.alloc_vreg();
        out.push(MInst::AluRI {
            op: AluOp::Shl,
            dst: Reg::Virt(tmp),
            lhs: Reg::Virt(src),
            imm: shift,
            is_32: false,
        });
        let dst = self.alloc_vreg();
        out.push(MInst::AluRI {
            op: AluOp::Sar,
            dst: Reg::Virt(dst),
            lhs: Reg::Virt(tmp),
            imm: shift,
            is_32: false,
        });
        dst
    }

    pub(super) fn emit_mask_bits(&mut self, src: VReg, bits: u8, out: &mut Vec<MInst>) -> VReg {
        if bits >= 64 {
            return src;
        }
        if bits == 32 {
            let dst = self.alloc_vreg();
            out.push(MInst::Mov32 {
                dst: Reg::Virt(dst),
                src: Reg::Virt(src),
            });
            return dst;
        }
        let dst = self.alloc_vreg();
        out.push(MInst::AluRI {
            op: AluOp::And,
            dst: Reg::Virt(dst),
            lhs: Reg::Virt(src),
            imm: ((1u64 << bits) - 1) as i32,
            is_32: true,
        });
        dst
    }

    pub(super) fn emit_canonicalize_bits_in_place(
        &mut self,
        reg: VReg,
        bits: u8,
        signed: bool,
        out: &mut Vec<MInst>,
    ) {
        if bits == 0 || bits >= 64 {
            return;
        }
        if signed {
            let shift = (64 - bits) as i32;
            out.push(MInst::AluRI {
                op: AluOp::Shl,
                dst: Reg::Virt(reg),
                lhs: Reg::Virt(reg),
                imm: shift,
                is_32: false,
            });
            out.push(MInst::AluRI {
                op: AluOp::Sar,
                dst: Reg::Virt(reg),
                lhs: Reg::Virt(reg),
                imm: shift,
                is_32: false,
            });
        } else if bits == 32 {
            out.push(MInst::Mov32 {
                dst: Reg::Virt(reg),
                src: Reg::Virt(reg),
            });
        } else {
            out.push(MInst::AluRI {
                op: AluOp::And,
                dst: Reg::Virt(reg),
                lhs: Reg::Virt(reg),
                imm: ((1u64 << bits) - 1) as i32,
                is_32: true,
            });
        }
    }

    pub(super) fn emit_canonicalize_narrow_in_place(
        &mut self,
        reg: VReg,
        ty: kfrc_body::TyId,
        out: &mut Vec<MInst>,
    ) {
        let Some((bits, signed)) = self.func.scalar_int_info(ty) else {
            return;
        };
        self.emit_canonicalize_bits_in_place(reg, bits, signed, out);
    }

    pub(super) fn emit_canonicalize_scalar_abi_in_place(
        &mut self,
        reg: VReg,
        scalar: ScalarAbi,
        fallback_ty: Option<kfrc_body::TyId>,
        out: &mut Vec<MInst>,
    ) {
        if scalar.is_float || scalar.bits == 0 || scalar.bits >= 64 {
            return;
        }
        let (bits, signed) = fallback_ty
            .and_then(|ty| self.func.scalar_int_info(ty))
            .filter(|&(tb, _)| tb == scalar.bits)
            .unwrap_or((
                scalar.bits,
                scalar.extension == kfrc_body::CastExtension::Sign,
            ));
        self.emit_canonicalize_bits_in_place(reg, bits, signed, out);
    }

    pub(super) fn float_bits_of_ty(&self, ty: kfrc_body::TyId) -> Option<bool> {
        match self.func.types.shape(ty) {
            TypeShape::Float { bits: 32 } => Some(true),
            TypeShape::Float { bits: 64 } => Some(false),
            _ => None,
        }
    }

    pub(super) fn expand_call_args_abi(
        &mut self,
        raw_args: &[u32],
        abi: Option<&FunctionAbi>,
        out: &mut Vec<MInst>,
    ) -> (Vec<Reg>, u8) {
        let mut gpr_args = Vec::with_capacity(raw_args.len() + 2);
        let mut xmm_idx = 0u8;
        for (i, &raw) in raw_args.iter().enumerate() {
            let av = ValueId(raw);
            let mode = abi.and_then(|a| a.args.get(i).copied());
            if mode == Some(PassMode::Ignore)
                || (mode.is_none()
                    && self
                        .func
                        .types
                        .size_align(self.func.ty(av))
                        .is_some_and(|sa| sa.size == 0))
            {
                continue;
            }
            match mode {
                Some(PassMode::DirectScalar(ScalarAbi {
                    is_float: true,
                    bits,
                    ..
                })) => {
                    let lo = self.vreg_of(av);
                    if xmm_idx < 8 {
                        out.push(MInst::MovToXmm {
                            xmm: xmm_idx,
                            src: Reg::Virt(lo),
                            is_f32: bits == 32,
                        });
                        xmm_idx += 1;
                    } else {
                        gpr_args.push(Reg::Virt(lo));
                    }
                }
                Some(PassMode::Vector { bytes: 16 }) => {
                    let lo = self.vreg_of(av);
                    let hi = self.vreg_hi_or_zero(av, out);
                    if xmm_idx < 8 {
                        out.push(MInst::MovToXmm {
                            xmm: xmm_idx,
                            src: Reg::Virt(lo),
                            is_f32: false,
                        });
                        out.push(MInst::MovHiToXmm {
                            xmm: xmm_idx,
                            src: Reg::Virt(hi),
                        });
                        xmm_idx += 1;
                    } else {
                        gpr_args.push(Reg::Virt(lo));
                        gpr_args.push(Reg::Virt(hi));
                    }
                }
                Some(PassMode::Cast(cast)) => {
                    let lo = self.vreg_of(av);
                    if let Some(l0) = cast.lanes[0] {
                        if l0.is_float && xmm_idx < 8 {
                            out.push(MInst::MovToXmm {
                                xmm: xmm_idx,
                                src: Reg::Virt(lo),
                                is_f32: l0.bytes <= 4,
                            });
                            xmm_idx += 1;
                        } else {
                            gpr_args.push(Reg::Virt(lo));
                        }
                    }
                    if let Some(l1) = cast.lanes[1] {
                        let hi = self.vreg_hi_or_zero(av, out);
                        if l1.is_float && xmm_idx < 8 {
                            out.push(MInst::MovToXmm {
                                xmm: xmm_idx,
                                src: Reg::Virt(hi),
                                is_f32: l1.bytes <= 4,
                            });
                            xmm_idx += 1;
                        } else {
                            gpr_args.push(Reg::Virt(hi));
                        }
                    }
                }
                Some(PassMode::ScalarPair(p)) => {
                    let lo = self.vreg_of(av);
                    if p[0].is_float && xmm_idx < 8 {
                        out.push(MInst::MovToXmm {
                            xmm: xmm_idx,
                            src: Reg::Virt(lo),
                            is_f32: p[0].bits == 32,
                        });
                        xmm_idx += 1;
                    } else if !p[0].is_float
                        && p[0].bits < 64
                        && p[0].extension != kfrc_body::CastExtension::None
                    {
                        let ext = self.alloc_vreg();
                        out.push(MInst::Mov {
                            dst: Reg::Virt(ext),
                            src: Reg::Virt(lo),
                        });
                        self.emit_canonicalize_bits_in_place(
                            ext,
                            p[0].bits,
                            p[0].extension == kfrc_body::CastExtension::Sign,
                            out,
                        );
                        gpr_args.push(Reg::Virt(ext));
                    } else {
                        gpr_args.push(Reg::Virt(lo));
                    }
                    let hi = self.val_to_vreg_hi[av.index()].unwrap_or_else(|| {
                        let z = self.alloc_vreg();
                        self.remat_consts.insert(z, 0);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(z),
                            imm: 0,
                        });
                        z
                    });
                    if p[1].is_float && xmm_idx < 8 {
                        out.push(MInst::MovToXmm {
                            xmm: xmm_idx,
                            src: Reg::Virt(hi),
                            is_f32: p[1].bits == 32,
                        });
                        xmm_idx += 1;
                    } else if !p[1].is_float
                        && p[1].bits < 64
                        && p[1].extension != kfrc_body::CastExtension::None
                    {
                        let ext = self.alloc_vreg();
                        out.push(MInst::Mov {
                            dst: Reg::Virt(ext),
                            src: Reg::Virt(hi),
                        });
                        self.emit_canonicalize_bits_in_place(
                            ext,
                            p[1].bits,
                            p[1].extension == kfrc_body::CastExtension::Sign,
                            out,
                        );
                        gpr_args.push(Reg::Virt(ext));
                    } else {
                        gpr_args.push(Reg::Virt(hi));
                    }
                }
                Some(PassMode::Direct) if self.is_128_int(self.func.ty(av)).is_some() => {
                    gpr_args.push(Reg::Virt(self.vreg_of(av)));
                    let hi = self.vreg_hi_or_zero(av, out);
                    gpr_args.push(Reg::Virt(hi));
                }
                Some(PassMode::Direct) => {
                    gpr_args.push(Reg::Virt(self.vreg_of(av)));
                }
                Some(PassMode::DirectScalar(
                    s @ ScalarAbi {
                        is_float: false,
                        bits: 1..=64,
                        ..
                    },
                )) => {
                    let v = self.vreg_of(av);
                    if s.bits < 64 && s.extension != kfrc_body::CastExtension::None {
                        let ext = self.alloc_vreg();
                        out.push(MInst::Mov {
                            dst: Reg::Virt(ext),
                            src: Reg::Virt(v),
                        });
                        self.emit_canonicalize_bits_in_place(
                            ext,
                            s.bits,
                            s.extension == kfrc_body::CastExtension::Sign,
                            out,
                        );
                        gpr_args.push(Reg::Virt(ext));
                    } else {
                        gpr_args.push(Reg::Virt(v));
                    }
                }
                Some(PassMode::Pair)
                | Some(PassMode::DirectScalar(ScalarAbi {
                    is_float: false,
                    bits: 128,
                    ..
                })) => {
                    gpr_args.push(Reg::Virt(self.vreg_of(av)));
                    let hi = self.vreg_hi_or_zero(av, out);
                    gpr_args.push(Reg::Virt(hi));
                }
                _ => {
                    gpr_args.push(Reg::Virt(self.vreg_of(av)));
                    if self
                        .func
                        .types
                        .size_align(self.func.ty(av))
                        .is_none_or(|sa| sa.size > 8)
                        && let Some(hi) = self.val_to_vreg_hi[av.index()]
                    {
                        gpr_args.push(Reg::Virt(hi));
                    }
                }
            }
        }
        (gpr_args, xmm_idx)
    }

}
