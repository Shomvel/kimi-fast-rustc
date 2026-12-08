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
            let args = self.expand_call_args_abi(
                self.func.extra_slice(trec.a, trec.b),
                Some(&callee_abi),
                &mut out,
            );
            let has_wide_vec_arg = callee_abi
                .args
                .iter()
                .any(|m| matches!(m, PassMode::Vector { bytes } if *bytes > 16));
            out.push(MInst::TailCallDirect {
                symbol: callee_sym,
                args,
                has_wide_vec_arg,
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

        // Lower terminator with fallthrough jump elimination & parallel edge copies.
        match &block.term {
            Terminator::Goto(t) => {
                self.emit_edge_copies(*t, &mut out);
                if fallthrough != Some(t.block) {
                    out.push(MInst::Jmp { target: t.block.0 });
                }
            }
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => {
                let cc = if let Some((_, x_id, mask, is_32, cc)) = fused_test_and {
                    let xv = self.vreg_of(x_id);
                    out.push(MInst::TestRI {
                        lhs: Reg::Virt(xv),
                        imm: mask,
                        is_32,
                    });
                    cc
                } else if Some(*cond) == fused_cmp_val {
                    self.emit_cmp(*cond, fused_cmp_loads.get(cond).copied(), &mut out);
                    let crec = self.func.inst(*cond);
                    binop_to_cc(decode_binop(crec.aux), crec.is_signed()).unwrap()
                } else {
                    let cv = self.vreg_of(*cond);
                    if let Some(hi) = self.val_to_vreg_hi[cond.index()] {
                        let tmp = self.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::Or,
                            dst: Reg::Virt(tmp),
                            lhs: Reg::Virt(cv),
                            rhs: Reg::Virt(hi),
                            is_32: false,
                        });
                        out.push(MInst::CmpRI {
                            lhs: Reg::Virt(tmp),
                            imm: 0,
                            is_32: false,
                        });
                    } else {
                        let is_32 = self.is_32_cmp(self.func.ty(*cond), false);
                        out.push(MInst::CmpRI {
                            lhs: Reg::Virt(cv),
                            imm: 0,
                            is_32,
                        });
                    }
                    CondCode::Ne
                };

                let then_has_args = !then_target.args.is_empty();
                let else_has_args = !else_target.args.is_empty();

                if !then_has_args && !else_has_args {
                    if fallthrough == Some(else_target.block) {
                        out.push(MInst::Jcc {
                            cc,
                            target: then_target.block.0,
                        });
                    } else if fallthrough == Some(then_target.block) {
                        out.push(MInst::Jcc {
                            cc: cc.invert(),
                            target: else_target.block.0,
                        });
                    } else {
                        out.push(MInst::Jcc {
                            cc,
                            target: then_target.block.0,
                        });
                        out.push(MInst::Jmp {
                            target: else_target.block.0,
                        });
                    }
                } else {
                    // Emit clean split for edges carrying block arguments.
                    // Common case: at most one branch has args, or emit copies on the fallthrough/taken path.
                    if !then_has_args {
                        out.push(MInst::Jcc {
                            cc,
                            target: then_target.block.0,
                        });
                        self.emit_edge_copies(*else_target, &mut out);
                        if fallthrough != Some(else_target.block) {
                            out.push(MInst::Jmp {
                                target: else_target.block.0,
                            });
                        }
                    } else if !else_has_args {
                        out.push(MInst::Jcc {
                            cc: cc.invert(),
                            target: else_target.block.0,
                        });
                        self.emit_edge_copies(*then_target, &mut out);
                        if fallthrough != Some(then_target.block) {
                            out.push(MInst::Jmp {
                                target: then_target.block.0,
                            });
                        }
                    } else {
                        // Both branches carry args: emit `then` copies inline, and emit a real
                        // trampoline `MBlock` for `else` copies immediately after this block.
                        let else_tramp_lbl = self.alloc_synth_label();
                        out.push(MInst::Jcc {
                            cc: cc.invert(),
                            target: else_tramp_lbl,
                        });
                        self.emit_edge_copies(*then_target, &mut out);
                        out.push(MInst::Jmp {
                            target: then_target.block.0,
                        });
                        let mut else_insts = Vec::new();
                        self.emit_edge_copies(*else_target, &mut else_insts);
                        if fallthrough != Some(else_target.block) {
                            else_insts.push(MInst::Jmp {
                                target: else_target.block.0,
                            });
                        }
                        self.extra_blocks.push(MBlock {
                            label: else_tramp_lbl,
                            loop_depth: block.loop_depth,
                            is_cold: block.is_cold,
                            is_diverging: false,
                            insts: else_insts,
                        });
                    }
                }
            }
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                let dv = self.vreg_of(*discriminant);
                let is_32 = self.is_32_cmp(self.func.ty(*discriminant), false);

                // Group consecutive sorted keys sharing the exact same empty-arg target into
                // compact unsigned range checks: `(dv - lo) <= (hi - lo)` (9B vs 60B for `'0'..='9'`!).
                let mut sorted: Vec<(u64, JumpTarget)> = cases.clone();
                sorted.sort_by_key(|&(k, _)| k);

                // 64-bit Bitmask Switch Lowering: when ALL `>= 5` cases jump to one single
                // empty-arg target `t` (classic `matches!(b, b' ' | b'\t' | b',' | ...)`) and
                // span `< 64` (not a single contiguous range), emit one compact bitmask test!
                let all_same_target = sorted.len() >= 5
                    && otherwise.args.is_empty()
                    && sorted[0].1.args.is_empty()
                    && sorted.iter().all(|&(_, jt)| {
                        jt.block == sorted[0].1.block && jt.args.is_empty()
                    });
                if all_same_target {
                    let lo = sorted[0].0;
                    let hi = sorted[sorted.len() - 1].0;
                    let span = hi.wrapping_sub(lo);
                    let is_contiguous = span as usize + 1 == sorted.len();
                    if !is_contiguous
                        && span < 64
                        && let Ok(lo_i32) = i32::try_from(lo as i64)
                    {
                        let mut mask = 0u64;
                        for &(k, _) in &sorted {
                            mask |= 1u64 << (k - lo);
                        }
                        let shifted_idx = if lo_i32 == 0 {
                            dv
                        } else {
                            let tmp = self.alloc_vreg();
                            out.push(MInst::AluRI {
                                op: AluOp::Sub,
                                dst: Reg::Virt(tmp),
                                lhs: Reg::Virt(dv),
                                imm: lo_i32,
                                is_32,
                            });
                            tmp
                        };
                        out.push(MInst::CmpRI {
                            lhs: Reg::Virt(shifted_idx),
                            imm: span as i32,
                            is_32,
                        });
                        out.push(MInst::Jcc {
                            cc: CondCode::A,
                            target: otherwise.block.0,
                        });
                        let mask_v = self.alloc_vreg();
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(mask_v),
                            imm: mask as i64,
                        });
                        let bit_v = self.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::Shr,
                            dst: Reg::Virt(bit_v),
                            lhs: Reg::Virt(mask_v),
                            rhs: Reg::Virt(shifted_idx),
                            is_32: false,
                        });
                        out.push(MInst::TestRI {
                            lhs: Reg::Virt(bit_v),
                            imm: 1,
                            is_32: true,
                        });
                        out.push(MInst::Jcc {
                            cc: CondCode::Ne,
                            target: sorted[0].1.block.0,
                        });
                        if fallthrough != Some(otherwise.block) {
                            out.push(MInst::Jmp {
                                target: otherwise.block.0,
                            });
                        }
                        // Done lowering this Switch!
                        sorted.clear();
                    }
                }
                if !sorted.is_empty()
                    && otherwise.args.is_empty()
                    && sorted.len() >= 6
                    && sorted.iter().all(|(_, jt)| jt.args.is_empty())
                {
                    let lo = sorted[0].0;
                    let hi = sorted[sorted.len() - 1].0;
                    let span = hi.wrapping_sub(lo);
                    if span <= 255
                        && (sorted.len() as u64) * 10 >= (span + 1) * 3
                        && let Ok(lo_i32) = i32::try_from(lo as i64)
                    {
                        let mut distinct: Vec<u32> = Vec::new();
                        for &(_, jt) in &sorted {
                            if !distinct.contains(&jt.block.0) {
                                distinct.push(jt.block.0);
                            }
                        }
                        if distinct.len() >= 3 {
                            let idx_v = if lo_i32 == 0 {
                                if is_32 {
                                    let z = self.alloc_vreg();
                                    out.push(MInst::Mov32 {
                                        dst: Reg::Virt(z),
                                        src: Reg::Virt(dv),
                                    });
                                    z
                                } else {
                                    dv
                                }
                            } else {
                                let tmp = self.alloc_vreg();
                                out.push(MInst::AluRI {
                                    op: AluOp::Sub,
                                    dst: Reg::Virt(tmp),
                                    lhs: Reg::Virt(dv),
                                    imm: lo_i32,
                                    is_32,
                                });
                                tmp
                            };
                            out.push(MInst::CmpRI {
                                lhs: Reg::Virt(idx_v),
                                imm: span as i32,
                                is_32,
                            });
                            out.push(MInst::Jcc {
                                cc: CondCode::A,
                                target: otherwise.block.0,
                            });
                            let mut targets = vec![otherwise.block.0; (span + 1) as usize];
                            for &(k, jt) in &sorted {
                                targets[(k - lo) as usize] = jt.block.0;
                            }
                            let jt_tmp = self.alloc_vreg();
                            out.push(MInst::JumpTable {
                                idx: Reg::Virt(idx_v),
                                tmp: Reg::Virt(jt_tmp),
                                targets,
                            });
                            sorted.clear();
                        }
                    }
                }
                if !sorted.is_empty() {
                let mut idx = 0usize;
                while idx < sorted.len() {
                    let (lo, t) = sorted[idx];
                    let mut run_end = idx;
                    if t.args.is_empty() {
                        while run_end + 1 < sorted.len()
                            && sorted[run_end + 1].0 == sorted[run_end].0.wrapping_add(1)
                            && sorted[run_end + 1].1.block == t.block
                            && sorted[run_end + 1].1.args.is_empty()
                        {
                            run_end += 1;
                        }
                    }
                    let hi = sorted[run_end].0;
                    let span = hi.wrapping_sub(lo);
                    if run_end >= idx + 2
                        && let Ok(lo_i32) = i32::try_from(lo as i64)
                        && let Ok(span_i32) = i32::try_from(span as i64)
                        && span_i32 >= 0
                    {
                        let tested = if lo_i32 == 0 {
                            dv
                        } else {
                            let tmp = self.alloc_vreg();
                            out.push(MInst::AluRI {
                                op: AluOp::Sub,
                                dst: Reg::Virt(tmp),
                                lhs: Reg::Virt(dv),
                                imm: lo_i32,
                                is_32,
                            });
                            tmp
                        };
                        out.push(MInst::CmpRI {
                            lhs: Reg::Virt(tested),
                            imm: span_i32,
                            is_32,
                        });
                        out.push(MInst::Jcc {
                            cc: CondCode::Be,
                            target: t.block.0,
                        });
                        idx = run_end + 1;
                        continue;
                    }

                    let k = lo;
                    if let Ok(imm) = i32::try_from(k as i64) {
                        out.push(MInst::CmpRI {
                            lhs: Reg::Virt(dv),
                            imm,
                            is_32,
                        });
                    } else {
                        let tmp = self.alloc_vreg();
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(tmp),
                            imm: k as i64,
                        });
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(dv),
                            rhs: Reg::Virt(tmp),
                            is_32: false,
                        });
                    }
                    if t.args.is_empty() {
                        out.push(MInst::Jcc {
                            cc: CondCode::E,
                            target: t.block.0,
                        });
                    } else {
                        let tramp_lbl = self.alloc_synth_label();
                        out.push(MInst::Jcc {
                            cc: CondCode::E,
                            target: tramp_lbl,
                        });
                        let mut tramp_insts = Vec::new();
                        self.emit_edge_copies(t, &mut tramp_insts);
                        tramp_insts.push(MInst::Jmp { target: t.block.0 });
                        self.extra_blocks.push(MBlock {
                            label: tramp_lbl,
                            loop_depth: block.loop_depth,
                            is_cold: block.is_cold,
                            is_diverging: false,
                            insts: tramp_insts,
                        });
                    }
                    idx += 1;
                }
                self.emit_edge_copies(*otherwise, &mut out);
                if !self.extra_blocks.is_empty() || fallthrough != Some(otherwise.block) {
                    out.push(MInst::Jmp {
                        target: otherwise.block.0,
                    });
                }
                }
            }
            Terminator::Return(ret_opt) => {
                let mut ret_regs = Vec::new();
                if let Some(rv) = ret_opt {
                    let lo = self.vreg_of(*rv);
                    match self.func.abi.ret {
                        PassMode::Vector { bytes: 16 } => {
                            let hi = self.vreg_hi_or_zero(*rv, &mut out);
                            out.push(MInst::MovToXmm {
                                xmm: 0,
                                src: Reg::Virt(lo),
                                is_f32: false,
                            });
                            out.push(MInst::MovHiToXmm {
                                xmm: 0,
                                src: Reg::Virt(hi),
                            });
                        }
                        PassMode::Cast(cast)
                            if cast.lanes[0].is_some_and(|l| l.is_float)
                                || cast.lanes[1].is_some_and(|l| l.is_float) =>
                        {
                            let mut xmm_r = 0u8;
                            let mut gpr_r = 0usize;
                            let mut ret_copies: Vec<(Reg, Reg)> = Vec::new();
                            if let Some(l0) = cast.lanes[0] {
                                if l0.is_float {
                                    out.push(MInst::MovToXmm {
                                        xmm: xmm_r,
                                        src: Reg::Virt(lo),
                                        is_f32: l0.bytes <= 4,
                                    });
                                    xmm_r += 1;
                                } else {
                                    let r = PReg::from_u8(SYSV_RET_REGS[gpr_r]);
                                    gpr_r += 1;
                                    self.reg_hints.insert(lo, r);
                                    ret_copies.push((Reg::Phys(r), Reg::Virt(lo)));
                                    ret_regs.push(r);
                                }
                            }
                            if let Some(l1) = cast.lanes[1] {
                                let hi = self.vreg_hi_or_zero(*rv, &mut out);
                                if l1.is_float {
                                    out.push(MInst::MovToXmm {
                                        xmm: xmm_r,
                                        src: Reg::Virt(hi),
                                        is_f32: l1.bytes <= 4,
                                    });
                                } else {
                                    let r = PReg::from_u8(SYSV_RET_REGS[gpr_r]);
                                    self.reg_hints.insert(hi, r);
                                    ret_copies.push((Reg::Phys(r), Reg::Virt(hi)));
                                    ret_regs.push(r);
                                }
                            }
                            if !ret_copies.is_empty() {
                                out.push(MInst::ParallelCopy(ret_copies));
                            }
                        }
                        PassMode::DirectScalar(ScalarAbi {
                            is_float: true,
                            bits,
                            ..
                        }) => {
                            out.push(MInst::MovToXmm {
                                xmm: 0,
                                src: Reg::Virt(lo),
                                is_f32: bits == 32,
                            });
                        }
                        PassMode::ScalarPair(p) if p[0].is_float || p[1].is_float => {
                            let mut xmm_r = 0u8;
                            let mut gpr_r = 0usize;
                            let mut ret_copies: Vec<(Reg, Reg)> = Vec::new();
                            if p[0].is_float {
                                out.push(MInst::MovToXmm {
                                    xmm: xmm_r,
                                    src: Reg::Virt(lo),
                                    is_f32: p[0].bits == 32,
                                });
                                xmm_r += 1;
                            } else {
                                let r = PReg::from_u8(SYSV_RET_REGS[gpr_r]);
                                gpr_r += 1;
                                self.reg_hints.insert(lo, r);
                                ret_copies.push((Reg::Phys(r), Reg::Virt(lo)));
                                ret_regs.push(r);
                            }
                            if let Some(hi) = self.val_to_vreg_hi[rv.index()] {
                                if p[1].is_float {
                                    out.push(MInst::MovToXmm {
                                        xmm: xmm_r,
                                        src: Reg::Virt(hi),
                                        is_f32: p[1].bits == 32,
                                    });
                                } else {
                                    let r = PReg::from_u8(SYSV_RET_REGS[gpr_r]);
                                    self.reg_hints.insert(hi, r);
                                    ret_copies.push((Reg::Phys(r), Reg::Virt(hi)));
                                    ret_regs.push(r);
                                }
                            }
                            if !ret_copies.is_empty() {
                                out.push(MInst::ParallelCopy(ret_copies));
                            }
                        }
                        _ => {
                            let r0 = PReg::from_u8(SYSV_RET_REGS[0]);
                            self.reg_hints.insert(lo, r0);
                            ret_regs.push(r0);
                            let mut ret_copies = vec![(Reg::Phys(r0), Reg::Virt(lo))];

                            if let Some(hi) = self.val_to_vreg_hi[rv.index()] {
                                let r1 = PReg::from_u8(SYSV_RET_REGS[1]);
                                self.reg_hints.insert(hi, r1);
                                ret_copies.push((Reg::Phys(r1), Reg::Virt(hi)));
                                ret_regs.push(r1);
                            }
                            out.push(MInst::ParallelCopy(ret_copies));
                        }
                    }
                }
                out.push(MInst::Ret { ret_regs });
            }
            Terminator::Trap { .. } | Terminator::Unreachable => {
                if !suppress_trap_after_diverge_call {
                    out.push(MInst::Trap);
                }
            }
        }

        // Route any exit edges leaving a loop-resident vector plan with written pinned slots
        // through a shared `StoreVecWide` writeback trampoline!
        if let Some(pi) = self.cur_loop_vec_plan
            && cur_plan_needs_wb
        {
            let hot_blocks = self.loop_vec_plans[pi].hot_blocks.clone();
            let written_slots: Vec<LoopVecSlot> = self.loop_vec_plans[pi]
                .slots
                .iter()
                .copied()
                .filter(|s| s.written)
                .collect();
            let mut extra_tail = self.extra_blocks.split_off(extra_start);
            let n_orig_blocks = self.func.blocks.len() as u32;
            let mut rewrite_targets = |insts: &mut [MInst], extra_out: &mut Vec<MBlock>| {
                let mut rewrite_one = |tgt: &mut u32| {
                    if *tgt < n_orig_blocks && !hot_blocks.contains(&BlockId(*tgt)) {
                        let orig = *tgt;
                        let orig_blk = &self.func.blocks[orig as usize];
                        // Unescaped local SIMD stack slots are dead on cold diverging aborts/traps.
                        if orig_blk.is_cold
                            && matches!(
                                orig_blk.term,
                                Terminator::Trap { .. } | Terminator::Unreachable
                            )
                        {
                            return;
                        }
                        if let Some(&wb_lbl) = self.loop_wb_tramps.get(&(pi, orig)) {
                            *tgt = wb_lbl;
                        } else {
                            let wb_lbl = self.alloc_synth_label();
                            self.loop_wb_tramps.insert((pi, orig), wb_lbl);
                            let mut wb_insts = Vec::with_capacity(written_slots.len() + 1);
                            for s in &written_slots {
                                wb_insts.push(MInst::StoreVecWide {
                                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), s.slot_offset),
                                    reg: s.reg,
                                    is_512: s.is_512,
                                });
                            }
                            wb_insts.push(MInst::Jmp { target: orig });
                            extra_out.push(MBlock {
                                label: wb_lbl,
                                loop_depth: orig_blk.loop_depth,
                                is_cold: orig_blk.is_cold,
                                is_diverging: false,
                                insts: wb_insts,
                            });
                            *tgt = wb_lbl;
                        }
                    }
                };
                for inst in insts.iter_mut() {
                    match inst {
                        MInst::Jmp { target } | MInst::Jcc { target, .. } => rewrite_one(target),
                        MInst::JumpTable { targets, .. } => {
                            for target in targets.iter_mut() {
                                rewrite_one(target);
                            }
                        }
                        _ => {}
                    }
                }
            };
            let mut new_tramps = Vec::new();
            rewrite_targets(&mut out, &mut new_tramps);
            for eb in &mut extra_tail {
                rewrite_targets(&mut eb.insts, &mut new_tramps);
            }
            self.extra_blocks.extend(extra_tail);
            // Append loop writeback trampolines to `tail_blocks` (placed after ALL ordered blocks)
            // so they NEVER break fallthrough between `bb` and `ordered_blocks[pos + 1]`!
            self.tail_blocks.extend(new_tramps);
        }

        // P0-1: Route any re-entry edge from a non-plan block (e.g. cold call detour inside the
        // loop) back into a `LoopVecPlan`'s `hot_blocks` through a reload trampoline restoring
        // all pinned local slots and RO loop-invariant vectors!
        if self.cur_loop_vec_plan.is_none()
            && !self.preheader_to_vec_plan.contains_key(&bb)
            && !self.block_to_vec_plan.is_empty()
        {
            let mut extra_tail = self.extra_blocks.split_off(extra_start);
            let n_orig_blocks = self.func.blocks.len() as u32;
            let mut new_tramps = Vec::new();
            let mut rewrite_one = |tgt: &mut u32| {
                if *tgt < n_orig_blocks
                    && let Some(&target_pi) = self.block_to_vec_plan.get(&BlockId(*tgt))
                {
                    let orig = *tgt;
                    if let Some(&rl_lbl) = self.loop_vec_reload_tramps.get(&(target_pi, orig)) {
                        *tgt = rl_lbl;
                    } else {
                        let rl_lbl = self.alloc_synth_label();
                        self.loop_vec_reload_tramps.insert((target_pi, orig), rl_lbl);
                        let slots = self.loop_vec_plans[target_pi].slots.clone();
                        let ro_loads = self.loop_vec_plans[target_pi].ro_loads.clone();
                        let mut rl_insts =
                            Vec::with_capacity(slots.len() + ro_loads.len() + 1);
                        for s in slots {
                            rl_insts.push(MInst::LoadVecWide {
                                reg: s.reg,
                                mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), s.slot_offset),
                                is_512: s.is_512,
                            });
                        }
                        for ro in ro_loads {
                            let mem = self.select_mem_op(ro.base, ro.byte_off);
                            rl_insts.push(MInst::LoadVecWide {
                                reg: ro.reg,
                                mem,
                                is_512: ro.is_512,
                            });
                        }
                        rl_insts.push(MInst::Jmp { target: orig });
                        let orig_blk = &self.func.blocks[orig as usize];
                        new_tramps.push(MBlock {
                            label: rl_lbl,
                            loop_depth: orig_blk.loop_depth,
                            is_cold: true,
                            is_diverging: false,
                            insts: rl_insts,
                        });
                        *tgt = rl_lbl;
                    }
                }
            };
            for inst in out.iter_mut() {
                match inst {
                    MInst::Jmp { target } | MInst::Jcc { target, .. } => rewrite_one(target),
                    MInst::JumpTable { targets, .. } => {
                        for target in targets.iter_mut() {
                            rewrite_one(target);
                        }
                    }
                    _ => {}
                }
            }
            for eb in &mut extra_tail {
                for inst in eb.insts.iter_mut() {
                    match inst {
                        MInst::Jmp { target } | MInst::Jcc { target, .. } => rewrite_one(target),
                        MInst::JumpTable { targets, .. } => {
                            for target in targets.iter_mut() {
                                rewrite_one(target);
                            }
                        }
                        _ => {}
                    }
                }
            }
            self.extra_blocks.extend(extra_tail);
            self.tail_blocks.extend(new_tramps);
        }

        // Route any exit edges leaving a loop-resident 128-bit `XMM` plan with written pinned
        // 16B slots or live-out pinned `BlockParam`s through a shared exit trampoline!
        if let Some(pi) = self.cur_loop_xmm_plan
            && cur_xmm_needs_wb
        {
            let hot_blocks = self.loop_xmm_plans[pi].hot_blocks.clone();
            let written_slots: Vec<LoopXmmSlot> = self.loop_xmm_plans[pi]
                .slots
                .iter()
                .copied()
                .filter(|s| s.written)
                .collect();
            let live_out_raw: Vec<(ValueId, u8)> = self.loop_xmm_plans[pi]
                .bp_vals
                .iter()
                .filter(|b| b.used_outside)
                .map(|b| (b.bp, b.reg))
                .collect();
            let live_out_bps: Vec<(VReg, Option<VReg>, u8)> = live_out_raw
                .into_iter()
                .map(|(bp, rx)| (self.vreg_of(bp), self.val_to_vreg_hi[bp.index()], rx))
                .collect();
            let mut extra_tail = self.extra_blocks.split_off(extra_start);
            let n_orig_blocks = self.func.blocks.len() as u32;
            let mut rewrite_targets = |insts: &mut [MInst], extra_out: &mut Vec<MBlock>| {
                let mut rewrite_one = |tgt: &mut u32| {
                    if *tgt < n_orig_blocks && !hot_blocks.contains(&BlockId(*tgt)) {
                        let orig = *tgt;
                        let orig_blk = &self.func.blocks[orig as usize];
                        if orig_blk.is_cold
                            && matches!(
                                orig_blk.term,
                                Terminator::Trap { .. } | Terminator::Unreachable
                            )
                        {
                            return;
                        }
                        if let Some(&wb_lbl) = self.loop_xmm_wb_tramps.get(&(pi, orig)) {
                            *tgt = wb_lbl;
                        } else {
                            let wb_lbl = self.alloc_synth_label();
                            self.loop_xmm_wb_tramps.insert((pi, orig), wb_lbl);
                            let mut wb_insts =
                                Vec::with_capacity(written_slots.len() + live_out_bps.len() * 2 + 1);
                            for s in &written_slots {
                                wb_insts.push(MInst::StoreXmm128 {
                                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), s.slot_offset),
                                    xmm: s.reg,
                                });
                            }
                            for &(bp_lo, bp_hi, rx) in &live_out_bps {
                                wb_insts.push(MInst::MovFromXmm {
                                    dst: Reg::Virt(bp_lo),
                                    xmm: rx,
                                    is_f32: false,
                                });
                                if let Some(hi) = bp_hi {
                                    wb_insts.push(MInst::MovHiFromXmm {
                                        dst: Reg::Virt(hi),
                                        xmm: rx,
                                    });
                                }
                            }
                            wb_insts.push(MInst::Jmp { target: orig });
                            extra_out.push(MBlock {
                                label: wb_lbl,
                                loop_depth: orig_blk.loop_depth,
                                is_cold: orig_blk.is_cold,
                                is_diverging: false,
                                insts: wb_insts,
                            });
                            *tgt = wb_lbl;
                        }
                    }
                };
                for inst in insts.iter_mut() {
                    match inst {
                        MInst::Jmp { target } | MInst::Jcc { target, .. } => rewrite_one(target),
                        MInst::JumpTable { targets, .. } => {
                            for target in targets.iter_mut() {
                                rewrite_one(target);
                            }
                        }
                        _ => {}
                    }
                }
            };
            let mut new_tramps = Vec::new();
            rewrite_targets(&mut out, &mut new_tramps);
            for eb in &mut extra_tail {
                rewrite_targets(&mut eb.insts, &mut new_tramps);
            }
            self.extra_blocks.extend(extra_tail);
            self.tail_blocks.extend(new_tramps);
        }

        MBlock {
            label: bb.0,
            loop_depth: block.loop_depth,
            is_cold: block.is_cold,
            is_diverging: matches!(
                block.term,
                Terminator::Trap { .. } | Terminator::Unreachable
            ),
            insts: out,
        }
    }

    pub(super) fn emit_load_exact(&mut self, dst: Reg, mem: MemOp, size: u64, out: &mut Vec<MInst>) {
        match size {
            0 => {
                out.push(MInst::MovImm { dst, imm: 0 });
            }
            1 | 2 | 4 | 8 => {
                out.push(MInst::Load {
                    dst,
                    mem,
                    bytes: size as u8,
                });
            }
            _ => {
                // Decompose non-power-of-two sizes (3, 5, 6, 7) into exact non-overlapping chunks
                // so we never read past the end of the object or pull garbage into high bits.
                let mut offset = 0u64;
                let mut rem = size.min(8);
                let mut first = true;
                while rem > 0 {
                    let chunk = if rem >= 4 {
                        4
                    } else if rem >= 2 {
                        2
                    } else {
                        1
                    };
                    let mut m = mem;
                    m.disp = mem.disp.wrapping_add(offset as i32);
                    if first {
                        out.push(MInst::Load {
                            dst,
                            mem: m,
                            bytes: chunk as u8,
                        });
                        first = false;
                    } else {
                        let part = self.alloc_vreg();
                        out.push(MInst::Load {
                            dst: Reg::Virt(part),
                            mem: m,
                            bytes: chunk as u8,
                        });
                        out.push(MInst::AluRI {
                            op: AluOp::Shl,
                            dst: Reg::Virt(part),
                            lhs: Reg::Virt(part),
                            imm: (offset * 8) as i32,
                            is_32: false,
                        });
                        out.push(MInst::AluRR {
                            op: AluOp::Or,
                            dst,
                            lhs: dst,
                            rhs: Reg::Virt(part),
                            is_32: false,
                        });
                    }
                    offset += chunk;
                    rem -= chunk;
                }
            }
        }
    }

    pub(super) fn emit_store_exact(&mut self, mem: MemOp, src: Reg, size: u64, out: &mut Vec<MInst>) {
        match size {
            0 => {}
            1 | 2 | 4 | 8 => {
                out.push(MInst::Store {
                    mem,
                    src,
                    bytes: size as u8,
                });
            }
            _ => {
                // Decompose non-power-of-two sizes (3, 5, 6, 7) into exact non-overlapping stores
                // so we never overwrite neighboring fields or stack bytes.
                let mut offset = 0u64;
                let mut rem = size.min(8);
                while rem > 0 {
                    let chunk = if rem >= 4 {
                        4
                    } else if rem >= 2 {
                        2
                    } else {
                        1
                    };
                    let mut m = mem;
                    m.disp = mem.disp.wrapping_add(offset as i32);
                    let chunk_src = if offset == 0 {
                        src
                    } else {
                        let shifted = self.alloc_vreg();
                        out.push(MInst::AluRI {
                            op: AluOp::Shr,
                            dst: Reg::Virt(shifted),
                            lhs: src,
                            imm: (offset * 8) as i32,
                            is_32: false,
                        });
                        Reg::Virt(shifted)
                    };
                    out.push(MInst::Store {
                        mem: m,
                        src: chunk_src,
                        bytes: chunk as u8,
                    });
                    offset += chunk;
                    rem -= chunk;
                }
            }
        }
    }

    pub(super) fn emit_edge_copies(&mut self, target: JumpTarget, out: &mut Vec<MInst>) {
        let arg_vals = self.func.edge_arg_slice(target.args);
        if arg_vals.is_empty() {
            return;
        }
        let target_xmm_plan = self
            .loop_xmm_plans
            .iter()
            .position(|p| p.header == target.block);
        let dst_params = &self.func.blocks[target.block.index()].params;
        let mut copies = Vec::with_capacity(arg_vals.len());
        let mut xmm_reg_moves: Vec<(u8, u8)> = Vec::new();
        let mut xmm_gpr_loads: Vec<(u8, ValueId)> = Vec::new();
        let mut xmm_exit_unpacks: Vec<(VReg, Option<VReg>, u8)> = Vec::new();

        for (&dst_p, &src_v) in dst_params.iter().zip(arg_vals.iter()) {
            // If `dst_p` is a loop-pinned 128-bit XMM BlockParam on `target.block`, transfer it
            // directly in XMM registers with zero GPR/stack traffic!
            if let Some(tpi) = target_xmm_plan
                && let Some(bp_info) = self.loop_xmm_plans[tpi]
                    .bp_vals
                    .iter()
                    .find(|b| b.bp == dst_p)
            {
                let dst_rx = bp_info.reg;
                if let Some(&src_rx) = self.val_to_xmm.get(&src_v) {
                    if dst_rx != src_rx {
                        xmm_reg_moves.push((dst_rx, src_rx));
                    }
                } else {
                    xmm_gpr_loads.push((dst_rx, src_v));
                }
                continue;
            }
            // If leaving a `LoopXmmPlan` and passing a pinned `bp` as a GPR edge arg, unpack it first!
            if let Some(cpi) = self.cur_loop_xmm_plan
                && self.loop_xmm_plans[cpi].header != target.block
                && let Some(bp_rx) = self.loop_xmm_plans[cpi]
                    .bp_vals
                    .iter()
                    .find(|b| b.bp == src_v)
                    .map(|b| b.reg)
            {
                let s = self.vreg_of(src_v);
                out.push(MInst::MovFromXmm {
                    dst: Reg::Virt(s),
                    xmm: bp_rx,
                    is_f32: false,
                });
                if let Some(s_hi) = self.val_to_vreg_hi[src_v.index()] {
                    out.push(MInst::MovHiFromXmm {
                        dst: Reg::Virt(s_hi),
                        xmm: bp_rx,
                    });
                }
            }
            // Wave E4: Unpack `xmm_only` 16-byte loop-produced values directly on exit edges!
            if self.xmm_only_vals.contains(&src_v)
                && let Some(&src_rx) = self.val_to_xmm.get(&src_v)
            {
                let d = self.vreg_of(dst_p);
                let d_hi = self.val_to_vreg_hi[dst_p.index()];
                xmm_exit_unpacks.push((d, d_hi, src_rx));
                continue;
            }
            let d = self.vreg_of(dst_p);
            let s = self.vreg_of(src_v);
            if d != s {
                copies.push((Reg::Virt(d), Reg::Virt(s)));
            }
            if let Some(d_hi) = self.val_to_vreg_hi[dst_p.index()] {
                if let Some(s_hi) = self.val_to_vreg_hi[src_v.index()] {
                    if d_hi != s_hi {
                        copies.push((Reg::Virt(d_hi), Reg::Virt(s_hi)));
                    }
                } else {
                    let zero_vr = self.alloc_vreg();
                    self.remat_consts.insert(zero_vr, 0);
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(zero_vr),
                        imm: 0,
                    });
                    copies.push((Reg::Virt(d_hi), Reg::Virt(zero_vr)));
                }
            }
        }
        if !copies.is_empty() {
            out.push(MInst::ParallelCopy(copies));
        }
        for (d, d_hi, src_rx) in xmm_exit_unpacks {
            out.push(MInst::MovFromXmm {
                dst: Reg::Virt(d),
                xmm: src_rx,
                is_f32: false,
            });
            if let Some(hi) = d_hi {
                out.push(MInst::MovHiFromXmm {
                    dst: Reg::Virt(hi),
                    xmm: src_rx,
                });
            }
        }
        // Emit cycle-safe XMM parallel copies using `xmm0` scratch before any GPR->XMM loads.
        while !xmm_reg_moves.is_empty() {
            if let Some(pos) = xmm_reg_moves
                .iter()
                .position(|&(d, _)| !xmm_reg_moves.iter().any(|&(_, s)| s == d))
            {
                let (d, s) = xmm_reg_moves.swap_remove(pos);
                out.push(MInst::MovXmm { dst: d, src: s });
            } else {
                // Break cycle via `xmm0`.
                let (d0, s0) = xmm_reg_moves[0];
                out.push(MInst::MovXmm { dst: 0, src: d0 });
                for &mut (_, ref mut s) in &mut xmm_reg_moves {
                    if *s == d0 {
                        *s = 0;
                    }
                }
                let _ = s0;
            }
        }
        for (dst_rx, src_v) in xmm_gpr_loads {
            let lo = self.vreg_of(src_v);
            out.push(MInst::MovToXmm {
                xmm: dst_rx,
                src: Reg::Virt(lo),
                is_f32: false,
            });
            let hi = self.vreg_hi_or_zero(src_v, out);
            out.push(MInst::MovHiToXmm {
                xmm: dst_rx,
                src: Reg::Virt(hi),
            });
        }
    }

}
