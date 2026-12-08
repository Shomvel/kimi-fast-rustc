use super::*;

impl<'a> IselCtx<'a> {
    pub(super) fn lower_block(
        &mut self,
        bb: BlockId,
        is_entry: bool,
        fallthrough: Option<BlockId>,
    ) -> MBlock {
        self.const_div_cache.clear();
        let block = &self.func.blocks[bb.index()];
        let mut out = Vec::with_capacity(block.insts.len() + 4);

        // Emit entry argument moves from SysV ABI registers into parameter VRegs as ONE
        // `ParallelCopy` so ABI registers are never clobbered before being read, and dead
        // parameters never occupy registers or emit moves!
        if is_entry {
            let mut reg_entries: Vec<(Reg, Reg)> = Vec::new();
            let mut stack_entries: Vec<(VReg, i32)> = Vec::new();
            let mut xmm_entries: Vec<(VReg, u8, bool)> = Vec::new();
            let mut xmm_hi_entries: Vec<(VReg, u8)> = Vec::new();
            let mut abi_reg_idx = 0usize;
            let mut abi_xmm_idx = 0u8;
            let mut stack_slot_idx = 0i32;
            for (i, &pv) in self.func.param_values.iter().enumerate() {
                let mode = self
                    .func
                    .abi
                    .args
                    .get(i)
                    .copied()
                    .unwrap_or(PassMode::Direct);
                let live = self.func.inst(pv).uses > 0;
                match mode {
                    PassMode::Ignore => {
                        if live {
                            let dst = self.vreg_of(pv);
                            self.remat_consts.insert(dst, 0);
                            out.push(MInst::MovImm {
                                dst: Reg::Virt(dst),
                                imm: 0,
                            });
                        }
                        continue;
                    }
                    PassMode::Vector { bytes: 16 } => {
                        if abi_xmm_idx < 8 {
                            if live {
                                let dst = self.vreg_of(pv);
                                xmm_entries.push((dst, abi_xmm_idx, false));
                                if let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                    xmm_hi_entries.push((hi, abi_xmm_idx));
                                }
                            }
                            abi_xmm_idx += 1;
                        } else {
                            if live {
                                let dst = self.vreg_of(pv);
                                stack_entries.push((dst, 16 + stack_slot_idx * 8));
                                if let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                    stack_entries.push((hi, 16 + (stack_slot_idx + 1) * 8));
                                }
                            }
                            stack_slot_idx += 2;
                        }
                    }
                    PassMode::Cast(cast) => {
                        if let Some(l0) = cast.lanes[0] {
                            if l0.is_float && abi_xmm_idx < 8 {
                                if live {
                                    let dst = self.vreg_of(pv);
                                    xmm_entries.push((dst, abi_xmm_idx, l0.bytes <= 4));
                                }
                                abi_xmm_idx += 1;
                            } else {
                                if live {
                                    let dst = self.vreg_of(pv);
                                    if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                                        reg_entries.push((Reg::Virt(dst), Reg::Phys(PReg::from_u8(pr))));
                                    } else {
                                        stack_entries.push((dst, 16 + stack_slot_idx * 8));
                                    }
                                }
                                if abi_reg_idx < SYSV_ARG_REGS.len() {
                                    abi_reg_idx += 1;
                                } else {
                                    stack_slot_idx += 1;
                                }
                            }
                        }
                        if let Some(l1) = cast.lanes[1] {
                            if l1.is_float && abi_xmm_idx < 8 {
                                if live && let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                    xmm_entries.push((hi, abi_xmm_idx, l1.bytes <= 4));
                                }
                                abi_xmm_idx += 1;
                            } else {
                                if live && let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                    if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                                        reg_entries.push((Reg::Virt(hi), Reg::Phys(PReg::from_u8(pr))));
                                    } else {
                                        stack_entries.push((hi, 16 + stack_slot_idx * 8));
                                    }
                                }
                                if abi_reg_idx < SYSV_ARG_REGS.len() {
                                    abi_reg_idx += 1;
                                } else {
                                    stack_slot_idx += 1;
                                }
                            }
                        }
                    }
                    PassMode::DirectScalar(ScalarAbi {
                        is_float: true,
                        bits,
                        ..
                    }) => {
                        if abi_xmm_idx < 8 {
                            if live {
                                let dst = self.vreg_of(pv);
                                xmm_entries.push((dst, abi_xmm_idx, bits == 32));
                            }
                            abi_xmm_idx += 1;
                        } else {
                            if live {
                                let dst = self.vreg_of(pv);
                                stack_entries.push((dst, 16 + stack_slot_idx * 8));
                            }
                            stack_slot_idx += 1;
                        }
                    }
                    PassMode::ScalarPair(p) => {
                        if p[0].is_float && abi_xmm_idx < 8 {
                            if live {
                                let dst = self.vreg_of(pv);
                                xmm_entries.push((dst, abi_xmm_idx, p[0].bits == 32));
                            }
                            abi_xmm_idx += 1;
                        } else {
                            if live {
                                let dst = self.vreg_of(pv);
                                if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                                    reg_entries.push((Reg::Virt(dst), Reg::Phys(PReg::from_u8(pr))));
                                } else {
                                    stack_entries.push((dst, 16 + stack_slot_idx * 8));
                                }
                            }
                            if abi_reg_idx < SYSV_ARG_REGS.len() {
                                abi_reg_idx += 1;
                            } else {
                                stack_slot_idx += 1;
                            }
                        }
                        if p[1].is_float && abi_xmm_idx < 8 {
                            if live && let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                xmm_entries.push((hi, abi_xmm_idx, p[1].bits == 32));
                            }
                            abi_xmm_idx += 1;
                        } else {
                            if live && let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                                    reg_entries.push((Reg::Virt(hi), Reg::Phys(PReg::from_u8(pr))));
                                } else {
                                    stack_entries.push((hi, 16 + stack_slot_idx * 8));
                                }
                            }
                            if abi_reg_idx < SYSV_ARG_REGS.len() {
                                abi_reg_idx += 1;
                            } else {
                                stack_slot_idx += 1;
                            }
                        }
                    }
                    _ => {
                        if live {
                            let dst = self.vreg_of(pv);
                            if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                                reg_entries.push((Reg::Virt(dst), Reg::Phys(PReg::from_u8(pr))));
                            } else {
                                stack_entries.push((dst, 16 + stack_slot_idx * 8));
                            }
                        }
                        if abi_reg_idx < SYSV_ARG_REGS.len() {
                            abi_reg_idx += 1;
                        } else {
                            stack_slot_idx += 1;
                        }
                        if matches!(
                            mode,
                            PassMode::Pair
                                | PassMode::DirectScalar(ScalarAbi {
                                    is_float: false,
                                    bits: 128,
                                    ..
                                })
                        ) || (mode == PassMode::Direct
                            && self.is_128_int(self.func.ty(pv)).is_some())
                        {
                            if live && let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                                    reg_entries.push((Reg::Virt(hi), Reg::Phys(PReg::from_u8(pr))));
                                } else {
                                    stack_entries.push((hi, 16 + stack_slot_idx * 8));
                                }
                            }
                            if abi_reg_idx < SYSV_ARG_REGS.len() {
                                abi_reg_idx += 1;
                            } else {
                                stack_slot_idx += 1;
                            }
                        }
                    }
                }
            }
            if !reg_entries.is_empty() {
                out.push(MInst::ParallelCopy(reg_entries));
            }
            for (dst, xmm, is_f32) in xmm_entries {
                out.push(MInst::MovFromXmm {
                    dst: Reg::Virt(dst),
                    xmm,
                    is_f32,
                });
            }
            for (dst, xmm) in xmm_hi_entries {
                out.push(MInst::MovHiFromXmm {
                    dst: Reg::Virt(dst),
                    xmm,
                });
            }
            for (dst, disp) in stack_entries {
                out.push(MInst::Load {
                    dst: Reg::Virt(dst),
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), disp),
                    bytes: 8,
                });
            }
            // SysV x86-64 callers (including LLVM) may leave upper bits of narrow integer
            // arguments (`bool`/`u8`/`u16`/`u32`/`i8`/`i16`/`i32`) undefined in 64-bit GPRs.
            // Canonicalize live scalar narrow params once at entry.
            for (i, &pv) in self.func.param_values.iter().enumerate() {
                if self.func.inst(pv).is_dead() || self.func.inst(pv).uses == 0 {
                    continue;
                }
                let mode = self
                    .func
                    .abi
                    .args
                    .get(i)
                    .copied()
                    .unwrap_or(PassMode::Direct);
                match mode {
                    PassMode::ScalarPair(p) => {
                        let pair_tys = self.func.types.abi_pair(self.func.ty(pv));
                        if !p[0].is_float
                            && let Some(dst) = self.val_to_vreg[pv.index()]
                        {
                            self.emit_canonicalize_scalar_abi_in_place(
                                dst,
                                p[0],
                                pair_tys.map(|pt| pt[0].ty),
                                &mut out,
                            );
                        }
                        if !p[1].is_float
                            && let Some(hi) = self.val_to_vreg_hi[pv.index()]
                        {
                            self.emit_canonicalize_scalar_abi_in_place(
                                hi,
                                p[1],
                                pair_tys.map(|pt| pt[1].ty),
                                &mut out,
                            );
                        }
                    }
                    PassMode::DirectScalar(s) if !s.is_float && s.bits < 64 => {
                        if let Some(dst) = self.val_to_vreg[pv.index()] {
                            self.emit_canonicalize_scalar_abi_in_place(
                                dst,
                                s,
                                Some(self.func.ty(pv)),
                                &mut out,
                            );
                        }
                    }
                    PassMode::Ignore
                    | PassMode::Indirect
                    | PassMode::IndirectOnStack
                    | PassMode::Pair
                    | PassMode::Vector { .. }
                    | PassMode::Cast(_)
                    | PassMode::DirectScalar(_) => {}
                    PassMode::Direct => {
                        if let Some(dst) = self.val_to_vreg[pv.index()] {
                            self.emit_canonicalize_narrow_in_place(
                                dst,
                                self.func.ty(pv),
                                &mut out,
                            );
                        }
                    }
                }
            }
        }

        // Detect fused compare-and-branch AND `(x & mask) == 0 / != 0` (`TestRI + Jcc`)!
        let fused_cmp_val = if let Terminator::Branch { cond, .. } = block.term {
            let crec = self.func.inst(cond);
            if crec.op == Opcode::BinOp
                && crec.uses <= 1
                && binop_to_cc(decode_binop(crec.aux), crec.is_signed()).is_some()
                && self.float_bits_of_ty(self.func.ty(ValueId(crec.a))).is_none()
                && self.is_128_int(self.func.ty(ValueId(crec.a))).is_none()
                && block.insts.contains(&cond)
            {
                Some(cond)
            } else {
                None
            }
        } else {
            None
        };
        // If `fused_cmp_val` is `(and_v == 0)` or `(and_v != 0)` where `and_v = BitAnd(x, Const(imm))`
        // has `uses <= 1`, fuse BOTH into a single `TestRI(x, imm) + Jcc`!
        let mut fused_test_and: Option<(ValueId, ValueId, i32, bool, CondCode)> = None;
        if let Some(cv) = fused_cmp_val {
            let crec = self.func.inst(cv);
            let cop = decode_binop(crec.aux);
            if matches!(cop, BinaryOp::Eq | BinaryOp::Ne)
                && self.const_i32(ValueId(crec.b)) == Some(0)
            {
                let and_id = ValueId(crec.a);
                let arec = self.func.inst(and_id);
                if arec.op == Opcode::BinOp
                    && arec.uses <= 1
                    && decode_binop(arec.aux) == BinaryOp::BitAnd
                    && block.insts.contains(&and_id)
                    && let Some(mask) = self.const_i32(ValueId(arec.b))
                    && mask >= 0
                {
                    let is_32 = self.is_32_cmp(self.func.ty(ValueId(arec.a)), false)
                        || mask >= 0;
                    let cc = if cop == BinaryOp::Eq {
                        CondCode::E
                    } else {
                        CondCode::Ne
                    };
                    fused_test_and = Some((and_id, ValueId(arec.a), mask, is_32, cc));
                }
            }
        }
        // Also fuse direct `Branch(BitAnd(x, Const(mask)))` (testing `!= 0`)!
        if fused_cmp_val.is_none()
            && let Terminator::Branch { cond, .. } = block.term
        {
            let arec = self.func.inst(cond);
            if arec.op == Opcode::BinOp
                && arec.uses <= 1
                && decode_binop(arec.aux) == BinaryOp::BitAnd
                && block.insts.contains(&cond)
                && let Some(mask) = self.const_i32(ValueId(arec.b))
                && mask >= 0
            {
                fused_test_and = Some((cond, ValueId(arec.a), mask, true, CondCode::Ne));
            }
        }

        // Detect fused `Select(Cmp(a, b), t, e)` opportunities in the same block!
        let mut fused_select_cmps: HashMap<ValueId, ValueId> = HashMap::default();
        let mut skipped_cmps: HashMap<ValueId, ()> = HashMap::default();
        for &v in &block.insts {
            let rec = self.func.inst(v);
            if !rec.is_dead() && rec.op == Opcode::Select {
                let c = ValueId(rec.aux);
                let crec = self.func.inst(c);
                if crec.op == Opcode::BinOp
                    && crec.uses <= 1
                    && binop_to_cc(decode_binop(crec.aux), crec.is_signed()).is_some()
                    && self.float_bits_of_ty(self.func.ty(ValueId(crec.a))).is_none()
                    && self.is_128_int(self.func.ty(ValueId(crec.a))).is_none()
                    && Some(c) != fused_cmp_val
                    && block.insts.contains(&c)
                {
                    fused_select_cmps.insert(v, c);
                    skipped_cmps.insert(c, ());
                }
            }
        }

        // Detect Tail-Call Optimization (`CallDirect` immediately followed by `Return` or `Trap`)!
        let last_live_inst = block
            .insts
            .iter()
            .rev()
            .copied()
            .find(|&v| !self.func.inst(v).is_dead());
        let mut tail_call_inst: Option<ValueId> = None;
        let mut suppress_trap_after_diverge_call = false;
        if let Some(lv) = last_live_inst {
            let lrec = self.func.inst(lv);
            if lrec.op == Opcode::Call {
                let callee = &self.func.callees[lrec.aux as usize];
                let mut nargs = 0usize;
                for &raw in self.func.extra_slice(lrec.a, lrec.b) {
                    let av = ValueId(raw);
                    if self
                        .func
                        .types
                        .size_align(self.func.ty(av))
                        .is_some_and(|sa| sa.size == 0)
                    {
                        continue;
                    }
                    nargs += 1;
                    if self.val_to_vreg_hi[av.index()].is_some() {
                        nargs += 1;
                    }
                }
                let can_sibling_tco = self.local_frame_bytes == 0
                    && nargs <= SYSV_ARG_REGS.len()
                    && matches!(self.func.calling_conv, CallingConv::SysV)
                    && matches!(callee.calling_conv, CallingConv::SysV)
                    && callee.atomic_kind.is_none()
                    && !callee.symbol.starts_with(crate::asm::X86_ASM_PREFIX);
                match &block.term {
                    Terminator::Return(Some(rv)) if *rv == lv && can_sibling_tco => {
                        tail_call_inst = Some(lv);
                    }
                    Terminator::Return(None) if can_sibling_tco => {
                        tail_call_inst = Some(lv);
                    }
                    Terminator::Trap { .. } | Terminator::Unreachable => {
                        // Diverging call (`-> !`, e.g. `panic`, `panic_bounds_check`, `panic_fmt`):
                        // drop trailing `ud2` (saves 2B everywhere), and when `local_frame_bytes == 0`
                        // lower directly to sibling `jmp` (drops `push rax` + `ud2`!)!
                        if can_sibling_tco {
                            tail_call_inst = Some(lv);
                        } else {
                            suppress_trap_after_diverge_call = true;
                        }
                    }
                    _ => {}
                }
            }
        }

        // Detect fused `Load + Cmp -> CmpRM / CmpMI` opportunities in the same block!
        // A single-use 4B/8B `Load` whose byte width matches the `Cmp` width (4B for `is_32`,
        // 8B for 64-bit) with no intervening memory-writing instruction folds directly into
        // `cmp [mem], reg` / `cmp reg, [mem]` / `cmp [mem], imm` (3B vs 7B + frees 1 reg!).
        let mut inst_pos: HashMap<ValueId, usize> = HashMap::default();
        for (pi, &iv) in block.insts.iter().enumerate() {
            inst_pos.insert(iv, pi);
        }
        let mut fused_cmp_loads: HashMap<ValueId, (ValueId, bool)> = HashMap::default();
        let mut skipped_loads: HashMap<ValueId, ()> = HashMap::default();
        let has_mem_write_between = |lo_pos: usize, hi_pos: usize| -> bool {
            block.insts[(lo_pos + 1)..hi_pos].iter().any(|&iv| {
                let r = self.func.inst(iv);
                !r.is_dead()
                    && matches!(
                        r.op,
                        Opcode::Store
                            | Opcode::Call
                            | Opcode::CallIndirect
                            | Opcode::InlineAsm
                            | Opcode::CopyBytes
                            | Opcode::HeapAlloc
                            | Opcode::HeapFree
                    )
            })
        };
        for (pi, &v) in block.insts.iter().enumerate() {
            let rec = self.func.inst(v);
            if rec.is_dead() || rec.op != Opcode::BinOp || fused_test_and.is_some() && Some(v) == fused_cmp_val {
                continue;
            }
            if binop_to_cc(decode_binop(rec.aux), rec.is_signed()).is_none()
                || self.float_bits_of_ty(self.func.ty(ValueId(rec.a))).is_some()
                || self.is_128_int(self.func.ty(ValueId(rec.a))).is_some()
            {
                continue;
            }
            // Determine the actual execution position of this `Cmp` in `block.insts`.
            let exec_pos = if Some(v) == fused_cmp_val {
                block.insts.len()
            } else if let Some((&sel_v, _)) = fused_select_cmps.iter().find(|&(_, &c)| c == v) {
                inst_pos.get(&sel_v).copied().unwrap_or(pi)
            } else {
                pi
            };
            let lhs_id = ValueId(rec.a);
            let rhs_id = ValueId(rec.b);
            let is_32 = self.is_32_cmp(self.func.ty(lhs_id), rec.is_signed());
            let req_bytes: u8 = if is_32 { 4 } else { 8 };
            let can_fuse_load = |cand: ValueId, skipped: &HashMap<ValueId, ()>| -> bool {
                let lrec = self.func.inst(cand);
                if lrec.is_dead()
                    || lrec.op != Opcode::Load
                    || lrec.uses != 1
                    || skipped.contains_key(&cand)
                {
                    return false;
                }
                let lbytes = self
                    .func
                    .scalar_int_info(self.func.ty(cand))
                    .map_or(8, |(bits, _)| (bits.div_ceil(8)).clamp(1, 8));
                if lbytes != req_bytes {
                    return false;
                }
                if let Some(&lpos) = inst_pos.get(&cand)
                    && lpos < exec_pos
                    && !has_mem_write_between(lpos, exec_pos)
                {
                    return true;
                }
                false
            };
            if can_fuse_load(lhs_id, &skipped_loads) {
                fused_cmp_loads.insert(v, (lhs_id, true));
                skipped_loads.insert(lhs_id, ());
            } else if self.const_i32(rhs_id).is_none() && can_fuse_load(rhs_id, &skipped_loads) {
                fused_cmp_loads.insert(v, (rhs_id, false));
                skipped_loads.insert(rhs_id, ());
            }
        }

        let skipped_test_and = fused_test_and.map(|t| t.0);
        self.cur_block_is_cold = block.is_cold;
        self.cur_loop_vec_plan = self.block_to_vec_plan.get(&bb).copied();
        self.cur_loop_xmm_plan = self.block_to_xmm_plan.get(&bb).copied();
        self.vec_slots.clear();
        self.vec_slot_last_use.clear();
        if self.uses_avx2 || self.uses_avx512 {
            for (pos, &v) in block.insts.iter().enumerate() {
                let rec = self.func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                self.func.for_each_operand(v, |op| {
                    if let Some((si, _)) = self.slot_info_of(op)
                        && self
                            .slot_dead_at_block_exit
                            .get(si)
                            .copied()
                            .unwrap_or(false)
                    {
                        self.vec_slot_last_use.insert(si, pos);
                    }
                });
            }
        }
        self.prepare_block_xmm(bb);
        // Wave F2: Emit any 16B XMM->GPR unpacks deferred from our sole hot-loop predecessor!
        if let Some(unpacks) = self.deferred_exit_unpacks.remove(&bb) {
            for (v, rx) in unpacks {
                let lo = self.vreg_of(v);
                out.push(MInst::MovFromXmm {
                    dst: Reg::Virt(lo),
                    xmm: rx,
                    is_f32: false,
                });
                let hi = if let Some(existing) = self.val_to_vreg_hi[v.index()] {
                    existing
                } else {
                    let h = self.alloc_vreg();
                    self.val_to_vreg_hi[v.index()] = Some(h);
                    h
                };
                out.push(MInst::MovHiFromXmm {
                    dst: Reg::Virt(hi),
                    xmm: rx,
                });
            }
        }
        for (pos, &v) in block.insts.iter().enumerate() {
            self.xmm_cur_pos = pos;
            let rec = self.func.inst(v);
            if rec.is_dead()
                || Some(v) == fused_cmp_val
                || Some(v) == skipped_test_and
                || skipped_cmps.contains_key(&v)
                || skipped_loads.contains_key(&v)
                || Some(v) == tail_call_inst
            {
                continue;
            }
            if !self.vec_slots.is_empty() {
                match rec.op {
                    Opcode::SimdWide
                    | Opcode::CopyBytes
                    | Opcode::Const
                    | Opcode::SlotAddr
                    | Opcode::FieldAddr
                    | Opcode::IndexAddr
                    | Opcode::Copy
                    | Opcode::BinOp
                    | Opcode::UnaryOp
                    | Opcode::Cast
                    | Opcode::Select
                    | Opcode::IntIntrinsic
                    | Opcode::SymbolAddr
                    | Opcode::TlsAddr
                    | Opcode::Assume
                    | Opcode::BoundsCheck => {}
                    Opcode::Load => {
                        if let Some((_, so)) = self.slot_info_of(ValueId(rec.a)) {
                            let bytes = kfrc_cfg_ir::summary::mem_access_bytes(self.func, self.func.ty(v))
                                .max(1) as i32;
                            self.flush_overlapping_vec_slots(so + rec.aux as i32, bytes, &mut out);
                        } else {
                            self.flush_escaped_vec_slots(&mut out, false);
                        }
                    }
                    Opcode::Store => {
                        if let Some((_, so)) = self.slot_info_of(ValueId(rec.a)) {
                            let bytes = kfrc_cfg_ir::summary::mem_access_bytes(
                                self.func,
                                self.func.ty(ValueId(rec.b)),
                            )
                            .max(1) as i32;
                            self.flush_overlapping_vec_slots(so + rec.aux as i32, bytes, &mut out);
                        } else {
                            self.flush_escaped_vec_slots(&mut out, true);
                        }
                    }
                    _ => {
                        self.flush_all_vec_slots(&mut out);
                    }
                }
            }
            if let Some(&cmp_v) = fused_select_cmps.get(&v) {
                self.lower_fused_select(v, cmp_v, fused_cmp_loads.get(&cmp_v).copied(), &mut out);
                continue;
            }
            self.lower_inst(v, fused_cmp_loads.get(&v).copied(), &mut out);
        }
        self.flush_vec_slots_at_exit(&mut out);

        // If `bb` is the preheader of a loop-resident `YMM`/`ZMM` plan, preload all pinned
        // loop vector slots & RO loop-invariant vectors into `ymm/zmm8..=15` ONCE before
        // entering the loop header!
        if let Some(&pi) = self.preheader_to_vec_plan.get(&bb) {
            let slots = self.loop_vec_plans[pi].slots.clone();
            let ro_loads = self.loop_vec_plans[pi].ro_loads.clone();
            for s in slots {
                out.push(MInst::LoadVecWide {
                    reg: s.reg,
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), s.slot_offset),
                    is_512: s.is_512,
                });
            }
            for ro in ro_loads {
                let mem = self.select_mem_op(ro.base, ro.byte_off);
                out.push(MInst::LoadVecWide {
                    reg: ro.reg,
                    mem,
                    is_512: ro.is_512,
                });
            }
        }
        // Wave F2: Record any `xmm_only` values deferred to our sole-predecessor exit block.
        if let Some((exit_bb, vals)) = self.cur_defer_exit_vals.take() {
            for v in vals {
                if let Some(&rx) = self.val_to_xmm.get(&v)
                    && rx >= 3
                {
                    self.deferred_exit_unpacks
                        .entry(exit_bb)
                        .or_default()
                        .push((v, rx));
                }
            }
        }
        // If `bb` is the preheader of a loop-resident 128-bit `XMM` plan, preload all pinned
        // 16B slots and loop-invariant 128-bit values into `xmm8..=15` ONCE before entering!
        if let Some(&pi) = self.preheader_to_xmm_plan.get(&bb) {
            let slots = self.loop_xmm_plans[pi].slots.clone();
            let inv_vals = self.loop_xmm_plans[pi].inv_vals.clone();
            for s in slots {
                out.push(MInst::LoadXmm128 {
                    xmm: s.reg,
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), s.slot_offset),
                });
            }
            for (iv, rx) in inv_vals {
                if let Some(&cur_x) = self.val_to_xmm.get(&iv) {
                    if cur_x != rx {
                        out.push(MInst::MovXmm {
                            dst: rx,
                            src: cur_x,
                        });
                    }
                } else {
                    let lo = self.vreg_of(iv);
                    out.push(MInst::MovToXmm {
                        xmm: rx,
                        src: Reg::Virt(lo),
                        is_f32: false,
                    });
                    let hi = self.vreg_hi_or_zero(iv, &mut out);
                    out.push(MInst::MovHiToXmm {
                        xmm: rx,
                        src: Reg::Virt(hi),
                    });
                }
            }
        }

        // Disable fallthrough to an exit block when `bb` is inside a loop-resident vector plan
        // with written pinned slots so the exit edge routes cleanly through the writeback block!
        let cur_plan_needs_wb = self
            .cur_loop_vec_plan
            .is_some_and(|pi| self.loop_vec_plans[pi].has_written);
        let cur_xmm_needs_wb = self
            .cur_loop_xmm_plan
            .is_some_and(|pi| self.loop_xmm_plans[pi].needs_exit_wb);
        let fallthrough = if let Some(pi) = self.cur_loop_vec_plan
            && cur_plan_needs_wb
            && fallthrough.is_some_and(|fb| !self.loop_vec_plans[pi].hot_blocks.contains(&fb))
        {
            None
        } else if let Some(pi) = self.cur_loop_xmm_plan
            && cur_xmm_needs_wb
            && fallthrough.is_some_and(|fb| !self.loop_xmm_plans[pi].hot_blocks.contains(&fb))
        {
            None
        } else {
            fallthrough
        };
        let extra_start = self.extra_blocks.len();

        if let Some(tv) = tail_call_inst {
            let trec = self.func.inst(tv);
            let callee_sym = self.func.callees[trec.aux as usize].symbol.clone();
            let callee_abi = self.func.callees[trec.aux as usize].abi.clone();
            let (args, xmm_used) = self.expand_call_args_abi(
                self.func.extra_slice(trec.a, trec.b),
                Some(&callee_abi),
                &mut out,
            );
            let has_wide_vec_arg = callee_abi
                .args
                .iter()
                .any(|m| matches!(m, PassMode::Vector { bytes } if *bytes > 16));
            let varargs_al = callee_abi.c_variadic.then_some(xmm_used);
            out.push(MInst::TailCallDirect {
                symbol: callee_sym,
                args,
                has_wide_vec_arg,
                varargs_al,
            });
            return MBlock {
                label: bb.0,
                loop_depth: block.loop_depth,
                is_cold: block.is_cold,
                is_diverging: matches!(
                    block.term,
                    Terminator::Trap { .. } | Terminator::Unreachable
                ),
                insts: out,
            };
        }

        self.lower_block_terminator(
            bb,
            block,
            fallthrough,
            super::terminator::TermLowerCtx {
                fused_cmp_val,
                fused_cmp_loads: &fused_cmp_loads,
                fused_test_and,
                suppress_trap_after_diverge_call,
                cur_plan_needs_wb,
                cur_xmm_needs_wb,
                extra_start,
            },
            out,
        )
    }
}
