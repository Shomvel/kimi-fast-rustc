use super::*;
use super::terminator::BitTest;

impl<'a> IselCtx<'a> {
    pub(super) fn lower_block(
        &mut self,
        bb: BlockId,
        is_entry: bool,
        fallthrough: Option<BlockId>,
    ) -> MBlock {
        self.const_div_cache.clear();
        self.rodata_xmm_cache.clear();
        self.u128_hi_dead.clear();
        let block = &self.func.blocks[bb.index()];
        let mut out = Vec::with_capacity(block.insts.len() + 4);

        // Emit entry argument moves from SysV ABI registers into parameter VRegs as ONE
        // `ParallelCopy` so ABI registers are never clobbered before being read, and dead
        // parameters never occupy registers or emit moves!
        if is_entry {
            let mut reg_entries: Vec<(Reg, Reg)> = Vec::new();
            let mut xmm_entries: Vec<(XmmOperand, XmmOperand)> = Vec::new();
            let mut xmm_to_gpr_entries: Vec<(VReg, VReg, bool)> = Vec::new();
            let mut xmm_vec128_to_gpr_entries: Vec<(VReg, VReg, VReg)> = Vec::new();
            let mut stack_gpr_entries: Vec<(VReg, i32)> = Vec::new();
            let mut stack_float_entries: Vec<(VReg, i32, bool)> = Vec::new();
            let mut stack_vec_entries: Vec<(VReg, i32, u8)> = Vec::new();
            let mut stack_byval_entries: Vec<(VReg, i32)> = Vec::new();
            let mut abi_reg_idx = 0usize;
            let mut abi_xmm_idx = 0u8;
            let mut stack_off = 0u32;
            for (i, &pv) in self.func.param_values.iter().enumerate() {
                if i == 0
                    && let Some((sret_off, _)) = self.wide_sret_slot
                {
                    let live = self.func.inst(pv).uses > 0;
                    if live {
                        let dst = self.vreg_of(pv);
                        out.push(MInst::SlotAddr {
                            dst: Reg::Virt(dst),
                            slot_offset: sret_off,
                        });
                    }
                    continue;
                }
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
                    PassMode::IndirectOnStack => {
                        let (size, align) = self.indirect_on_stack_layout(self.func.ty(pv));
                        stack_off = align_up(stack_off, align);
                        if live {
                            let dst = self.vreg_of(pv);
                            stack_byval_entries.push((dst, 16 + stack_off as i32));
                        }
                        stack_off += align_up(size, 8);
                    }
                    PassMode::Vector { bytes } => {
                        let is_native_vec =
                            self.vec_class_of_ty(self.func.ty(pv)).is_some() || bytes != 16;
                        if abi_xmm_idx < 8 {
                            if live {
                                if is_native_vec {
                                    let dst_x = self.vreg_of(pv);
                                    xmm_entries.push((
                                        XmmOperand::Virt(dst_x),
                                        XmmOperand::Phys(XmmReg(abi_xmm_idx)),
                                    ));
                                } else {
                                    let lo = self.vreg_of(pv);
                                    let hi = self.val_to_vreg_hi[pv.index()].unwrap_or_else(|| {
                                        let h = self.alloc_vreg();
                                        self.val_to_vreg_hi[pv.index()] = Some(h);
                                        h
                                    });
                                    let tmp_x = self.alloc_xmm_vreg(RegClass::Vec128);
                                    xmm_entries.push((
                                        XmmOperand::Virt(tmp_x),
                                        XmmOperand::Phys(XmmReg(abi_xmm_idx)),
                                    ));
                                    xmm_vec128_to_gpr_entries.push((lo, hi, tmp_x));
                                }
                            }
                            abi_xmm_idx += 1;
                        } else {
                            let align = u32::from(bytes).max(16);
                            stack_off = align_up(stack_off, align);
                            if live {
                                if is_native_vec {
                                    let dst_x = self.vreg_of(pv);
                                    stack_vec_entries.push((dst_x, 16 + stack_off as i32, bytes));
                                } else {
                                    let lo = self.vreg_of(pv);
                                    stack_gpr_entries.push((lo, 16 + stack_off as i32));
                                    if let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                        stack_gpr_entries.push((hi, 16 + stack_off as i32 + 8));
                                    }
                                }
                            }
                            stack_off += u32::from(bytes);
                        }
                    }
                    PassMode::Cast(cast) => {
                        let mut need_gpr = 0usize;
                        let mut need_xmm = 0usize;
                        for l in cast.lanes.into_iter().flatten() {
                            if l.is_float {
                                need_xmm += 1;
                            } else {
                                need_gpr += 1;
                            }
                        }
                        let fits_regs = abi_reg_idx + need_gpr <= SYSV_ARG_REGS.len()
                            && usize::from(abi_xmm_idx) + need_xmm <= 8;
                        if fits_regs {
                            if let Some(l0) = cast.lanes[0] {
                                if l0.is_float {
                                    if live {
                                        let dst = self.vreg_of(pv);
                                        let tmp_x = self.alloc_xmm_vreg(RegClass::Float);
                                        xmm_entries.push((
                                            XmmOperand::Virt(tmp_x),
                                            XmmOperand::Phys(XmmReg(abi_xmm_idx)),
                                        ));
                                        xmm_to_gpr_entries.push((dst, tmp_x, l0.bytes <= 4));
                                    }
                                    abi_xmm_idx += 1;
                                } else {
                                    if live {
                                        let dst = self.vreg_of(pv);
                                        let pr = SYSV_ARG_REGS[abi_reg_idx];
                                        reg_entries.push((
                                            Reg::Virt(dst),
                                            Reg::Phys(PReg::from_u8(pr)),
                                        ));
                                    }
                                    abi_reg_idx += 1;
                                }
                            }
                            if let Some(l1) = cast.lanes[1] {
                                if l1.is_float {
                                    if live && let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                        let tmp_x = self.alloc_xmm_vreg(RegClass::Float);
                                        xmm_entries.push((
                                            XmmOperand::Virt(tmp_x),
                                            XmmOperand::Phys(XmmReg(abi_xmm_idx)),
                                        ));
                                        xmm_to_gpr_entries.push((hi, tmp_x, l1.bytes <= 4));
                                    }
                                    abi_xmm_idx += 1;
                                } else {
                                    if live && let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                        let pr = SYSV_ARG_REGS[abi_reg_idx];
                                        reg_entries.push((
                                            Reg::Virt(hi),
                                            Reg::Phys(PReg::from_u8(pr)),
                                        ));
                                    }
                                    abi_reg_idx += 1;
                                }
                            }
                        } else {
                            if cast.lanes[0].is_some() {
                                stack_off = align_up(stack_off, 8);
                                if live {
                                    let dst = self.vreg_of(pv);
                                    stack_gpr_entries.push((dst, 16 + stack_off as i32));
                                }
                                stack_off += 8;
                            }
                            if cast.lanes[1].is_some() {
                                stack_off = align_up(stack_off, 8);
                                if live && let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                    stack_gpr_entries.push((hi, 16 + stack_off as i32));
                                }
                                stack_off += 8;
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
                                if self.is_float_val(pv) {
                                    xmm_entries.push((
                                        XmmOperand::Virt(dst),
                                        XmmOperand::Phys(XmmReg(abi_xmm_idx)),
                                    ));
                                } else {
                                    let tmp_x = self.alloc_xmm_vreg(RegClass::Float);
                                    xmm_entries.push((
                                        XmmOperand::Virt(tmp_x),
                                        XmmOperand::Phys(XmmReg(abi_xmm_idx)),
                                    ));
                                    xmm_to_gpr_entries.push((dst, tmp_x, bits == 32));
                                }
                            }
                            abi_xmm_idx += 1;
                        } else {
                            stack_off = align_up(stack_off, 8);
                            if live {
                                let dst = self.vreg_of(pv);
                                if self.is_float_val(pv) {
                                    stack_float_entries.push((
                                        dst,
                                        16 + stack_off as i32,
                                        bits == 32,
                                    ));
                                } else {
                                    stack_gpr_entries.push((dst, 16 + stack_off as i32));
                                }
                            }
                            stack_off += 8;
                        }
                    }
                    pair @ (PassMode::Pair | PassMode::ScalarPair(_)) => {
                        let locations = abi::pair_arg_locs(pair, &mut abi_reg_idx, &mut abi_xmm_idx);
                        let words = [Some(self.vreg_of(pv)), self.val_to_vreg_hi[pv.index()]];
                        for (dst, (scalar, loc)) in words.into_iter().zip(locations) {
                            let dst = dst.filter(|_| live);
                            match loc {
                                abi::PairArgLoc::Gpr(pr) => {
                                    if let Some(v) = dst {
                                        reg_entries.push((Reg::Virt(v), Reg::Phys(pr)));
                                    }
                                }
                                abi::PairArgLoc::Xmm(index) => {
                                    if let Some(v) = dst {
                                        let x = self.alloc_xmm_vreg(RegClass::Float);
                                        xmm_entries.push((XmmOperand::Virt(x), XmmOperand::Phys(XmmReg(index))));
                                        xmm_to_gpr_entries.push((v, x, scalar.is_some_and(|s| s.bits == 32)));
                                    }
                                }
                                abi::PairArgLoc::Stack => {
                                    stack_off = align_up(stack_off, 8);
                                    if let Some(v) = dst {
                                        stack_gpr_entries.push((v, 16 + stack_off as i32));
                                    }
                                    stack_off += 8;
                                }
                            }
                        }
                    }
                    PassMode::DirectScalar(ScalarAbi {
                        is_float: false,
                        bits: 128,
                        ..
                    }) => {
                        if abi_reg_idx + 2 <= SYSV_ARG_REGS.len() {
                            if live {
                                let dst = self.vreg_of(pv);
                                reg_entries.push((
                                    Reg::Virt(dst),
                                    Reg::Phys(PReg::from_u8(SYSV_ARG_REGS[abi_reg_idx])),
                                ));
                                if let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                    reg_entries.push((
                                        Reg::Virt(hi),
                                        Reg::Phys(PReg::from_u8(SYSV_ARG_REGS[abi_reg_idx + 1])),
                                    ));
                                }
                            }
                            abi_reg_idx += 2;
                        } else {
                            stack_off = align_up(stack_off, 8);
                            if live {
                                let dst = self.vreg_of(pv);
                                stack_gpr_entries.push((dst, 16 + stack_off as i32));
                                if let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                    stack_gpr_entries.push((hi, 16 + stack_off as i32 + 8));
                                }
                            }
                            stack_off += 16;
                        }
                    }
                    PassMode::Direct if self.is_128_int(self.func.ty(pv)).is_some() => {
                        if abi_reg_idx + 2 <= SYSV_ARG_REGS.len() {
                            if live {
                                let dst = self.vreg_of(pv);
                                reg_entries.push((
                                    Reg::Virt(dst),
                                    Reg::Phys(PReg::from_u8(SYSV_ARG_REGS[abi_reg_idx])),
                                ));
                                if let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                    reg_entries.push((
                                        Reg::Virt(hi),
                                        Reg::Phys(PReg::from_u8(SYSV_ARG_REGS[abi_reg_idx + 1])),
                                    ));
                                }
                            }
                            abi_reg_idx += 2;
                        } else {
                            stack_off = align_up(stack_off, 8);
                            if live {
                                let dst = self.vreg_of(pv);
                                stack_gpr_entries.push((dst, 16 + stack_off as i32));
                                if let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                    stack_gpr_entries.push((hi, 16 + stack_off as i32 + 8));
                                }
                            }
                            stack_off += 16;
                        }
                    }
                    _ => {
                        if abi_reg_idx < SYSV_ARG_REGS.len() {
                            if live {
                                let dst = self.vreg_of(pv);
                                let pr = SYSV_ARG_REGS[abi_reg_idx];
                                reg_entries.push((Reg::Virt(dst), Reg::Phys(PReg::from_u8(pr))));
                            }
                            abi_reg_idx += 1;
                        } else {
                            stack_off = align_up(stack_off, 8);
                            if live {
                                let dst = self.vreg_of(pv);
                                stack_gpr_entries.push((dst, 16 + stack_off as i32));
                            }
                            stack_off += 8;
                        }
                    }
                }
            }
            if !reg_entries.is_empty() {
                out.push(MInst::ParallelCopy(reg_entries));
            }
            if !xmm_entries.is_empty() {
                out.push(MInst::ParallelCopyXmm(xmm_entries));
            }
            for (dst, tmp_x, is_f32) in xmm_to_gpr_entries {
                out.push(MInst::MovFromXmm {
                    dst: Reg::Virt(dst),
                    xmm: XmmOperand::Virt(tmp_x),
                    is_f32,
                });
            }
            for (lo, hi, tmp_x) in xmm_vec128_to_gpr_entries {
                let scratch = self.alloc_xmm_vreg(RegClass::Vec128);
                out.push(MInst::MovFromXmm {
                    dst: Reg::Virt(lo),
                    xmm: XmmOperand::Virt(tmp_x),
                    is_f32: false,
                });
                out.push(MInst::MovHiFromXmm {
                    dst: Reg::Virt(hi),
                    xmm: XmmOperand::Virt(tmp_x),
                    tmp: XmmOperand::Virt(scratch),
                });
            }
            for (dst, disp) in stack_gpr_entries {
                out.push(MInst::Load {
                    dst: Reg::Virt(dst),
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), disp),
                    bytes: 8,
                });
            }
            for (dst, disp, is_f32) in stack_float_entries {
                out.push(MInst::LoadFloat {
                    dst: XmmOperand::Virt(dst),
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), disp),
                    is_f32,
                });
            }
            for (dst, disp, bytes) in stack_vec_entries {
                let mem = MemOp::base_disp(Reg::Phys(PReg::Rbp), disp);
                if bytes <= 16 {
                    out.push(MInst::LoadXmm128 {
                        xmm: XmmOperand::Virt(dst),
                        mem,
                    });
                } else {
                    out.push(MInst::LoadVecWide {
                        reg: XmmOperand::Virt(dst),
                        mem,
                        is_512: bytes >= 64,
                    });
                }
            }
            for (dst, disp) in stack_byval_entries {
                out.push(MInst::Lea {
                    dst: Reg::Virt(dst),
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), disp),
                });
            }
            // SysV x86-64 callers (including LLVM) may leave upper bits of narrow integer
            // arguments (`bool`/`u8`/`u16`/`u32`/`i8`/`i16`/`i32`) undefined in 64-bit GPRs.
            // Canonicalize live scalar narrow params once at entry.
            for (i, &pv) in self.func.param_values.iter().enumerate() {
                if i == 0 && self.wide_sret_slot.is_some() {
                    continue;
                }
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

        // A boolean used solely as a local select/branch condition need not
        // occupy a register. Each consumer initially compares the original
        // SSA operands; the physical peephole shares identical live flags.
        let allow_select_cmp_fuse = !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_select_cmp_fuse");
        let allow_cmp_mem_zero = !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_cmp_mem_zero");
        let mut shared: HashMap<ValueId, usize> = HashMap::default();
        if !kfrc_cfg_ir::PassEnv::get().is_disabled("shared_flags") {
            let max_sel_sz = if allow_select_cmp_fuse { 16 } else { 8 };
            for &v in &block.insts {
                let r = self.func.inst(v);
                if r.is_dead() || r.op != Opcode::Select || self.is_bank1_val(v)
                    || self.func.types.size_align(self.func.ty(v)).is_some_and(|sa| sa.size > max_sel_sz) { continue }
                let c = ValueId(r.aux);
                let cmp = self.func.inst(c);
                let cmp_lhs_ty = self.func.ty(ValueId(cmp.a));
                let lhs_ok = if allow_select_cmp_fuse {
                    !self.is_bank1_val(ValueId(cmp.a))
                        && self.float_bits_of_ty(cmp_lhs_ty).is_none()
                        && self.is_128_int(cmp_lhs_ty).is_none()
                        && self.func.types.size_align(cmp_lhs_ty).is_some_and(|sa| sa.size <= 8)
                } else {
                    matches!(self.func.types.shape(cmp_lhs_ty), TypeShape::Int { .. })
                        && self.is_128_int(cmp_lhs_ty).is_none()
                };
                if cmp.op == Opcode::BinOp && (2..u8::MAX).contains(&cmp.uses)
                    && binop_to_cc(decode_binop(cmp.aux), cmp.is_signed()).is_some()
                    && lhs_ok {
                    *shared.entry(c).or_default() += 1;
                }
            }
            shared.retain(|&c, n| {
                let branch = matches!(block.term, Terminator::Branch { cond, .. } if cond == c);
                *n + usize::from(branch) == usize::from(self.func.inst(c).uses) && block.insts.contains(&c)
            });
        }

        // Detect fused compare-and-branch AND `(x & mask) == 0 / != 0` (`TestRI + Jcc`)!
        let mut fused_cmp_val = if let Terminator::Branch { cond, .. } = block.term {
            let crec = self.func.inst(cond);
            if crec.op == Opcode::BinOp
                && (crec.uses <= 1 || shared.contains_key(&cond))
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
        if let Some(cv) = fused_cmp_val.filter(|c| !shared.contains_key(c)) {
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
        // L10: Never fuse GPR `CMov` when the Select result is Bank-1 (`Float` / `Vec128`) or >16B.
        // Wave 20 (`x64_select_cmp_fuse`): Also fuse 16B GPR pair `Select`s and unwrap single-use
        // `Copy`, `Cast(IntToInt)`, and `UnaryOp::Not` (on `Bool`) around `Cmp(a, b)`.
        let mut fused_select_cmps: HashMap<ValueId, (ValueId, bool)> = HashMap::default();
        let mut skipped_cmps: HashMap<ValueId, ()> = HashMap::default();
        let max_sel_sz = if allow_select_cmp_fuse { 16 } else { 8 };
        for &v in &block.insts {
            let rec = self.func.inst(v);
            if !rec.is_dead()
                && rec.op == Opcode::Select
                && !self.is_bank1_val(v)
                && self
                    .func
                    .types
                    .size_align(self.func.ty(v))
                    .is_none_or(|sa| sa.size <= max_sel_sz)
            {
                let mut c = ValueId(rec.aux);
                let mut invert = false;
                let mut intermediates: [ValueId; 3] = [ValueId::NONE; 3];
                let mut n_inter = 0usize;
                if allow_select_cmp_fuse {
                    while n_inter < 3 {
                        let cr = self.func.inst(c);
                        if cr.is_dead()
                            || cr.is_pinned()
                            || cr.uses != 1
                            || !block.insts.contains(&c)
                            || skipped_cmps.contains_key(&c)
                            || Some(c) == fused_cmp_val
                        {
                            break;
                        }
                        if cr.op == Opcode::Copy
                            || (cr.op == Opcode::Cast
                                && decode_cast(cr.aux) == CastKind::IntToInt
                                && matches!(
                                    self.func.types.shape(self.func.ty(ValueId(cr.a))),
                                    TypeShape::Bool
                                ))
                        {
                            intermediates[n_inter] = c;
                            n_inter += 1;
                            c = ValueId(cr.a);
                        } else if cr.op == Opcode::UnaryOp
                            && decode_unop(cr.aux) == UnaryOp::Not
                            && matches!(self.func.types.shape(self.func.ty(c)), TypeShape::Bool)
                        {
                            intermediates[n_inter] = c;
                            n_inter += 1;
                            invert = !invert;
                            c = ValueId(cr.a);
                        } else {
                            break;
                        }
                    }
                }
                let crec = self.func.inst(c);
                if crec.op == Opcode::BinOp
                    && (crec.uses <= 1 || shared.contains_key(&c))
                    && binop_to_cc(decode_binop(crec.aux), crec.is_signed()).is_some()
                    && self.float_bits_of_ty(self.func.ty(ValueId(crec.a))).is_none()
                    && self.is_128_int(self.func.ty(ValueId(crec.a))).is_none()
                    && (Some(c) != fused_cmp_val || shared.contains_key(&c))
                    && block.insts.contains(&c)
                {
                    fused_select_cmps.insert(v, (c, invert));
                    skipped_cmps.insert(c, ());
                    for &iv in &intermediates[..n_inter] {
                        skipped_cmps.insert(iv, ());
                    }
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
                let mut gpr_args_cnt = 0usize;
                let mut xmm_args_cnt = 0usize;
                let mut has_stack_only_arg = false;
                for (ai, &raw) in self.func.extra_slice(lrec.a, lrec.b).iter().enumerate() {
                    let av = ValueId(raw);
                    let mode = callee.abi.args.get(ai).copied();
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
                        Some(PassMode::DirectScalar(ScalarAbi { is_float: true, .. }))
                        | Some(PassMode::Vector { .. }) => xmm_args_cnt += 1,
                        Some(PassMode::ScalarPair(p)) => {
                            if p[0].is_float { xmm_args_cnt += 1; } else { gpr_args_cnt += 1; }
                            if p[1].is_float { xmm_args_cnt += 1; } else { gpr_args_cnt += 1; }
                        }
                        Some(PassMode::Cast(c)) => {
                            for l in c.lanes.into_iter().flatten() {
                                if l.is_float { xmm_args_cnt += 1; } else { gpr_args_cnt += 1; }
                            }
                        }
                        Some(PassMode::IndirectOnStack) => has_stack_only_arg = true,
                        _ => {
                            gpr_args_cnt += 1;
                            if self.val_to_vreg_hi[av.index()].is_some() {
                                gpr_args_cnt += 1;
                            }
                        }
                    }
                }
                let can_sibling_tco = self.local_frame_bytes == 0
                    && !has_stack_only_arg
                    && gpr_args_cnt <= SYSV_ARG_REGS.len()
                    && xmm_args_cnt <= 8
                    && matches!(self.func.calling_conv, CallingConv::SysV)
                    && matches!(callee.calling_conv, CallingConv::SysV)
                    && callee.atomic_kind.is_none()
                    && !callee.symbol.starts_with(crate::asm::X86_ASM_PREFIX);
                let ret_abi_matches = callee.abi.ret == self.func.abi.ret;
                let callee_is_never =
                    matches!(self.func.types.shape(self.func.ty(lv)), TypeShape::Never);
                match &block.term {
                    Terminator::Return(Some(rv))
                        if *rv == lv && can_sibling_tco && ret_abi_matches =>
                    {
                        tail_call_inst = Some(lv);
                    }
                    Terminator::Return(None) if can_sibling_tco && ret_abi_matches => {
                        tail_call_inst = Some(lv);
                    }
                    Terminator::Unreachable => {
                        // UB/diverging control flow (`-> !`): callee never returns.
                        if can_sibling_tco {
                            tail_call_inst = Some(lv);
                        } else {
                            suppress_trap_after_diverge_call = true;
                        }
                    }
                    // L53: An explicit `Terminator::Trap` after a `Call` may ONLY be omitted
                    // when the callee is independently proven diverging (`TypeShape::Never`).
                    // A may-return call followed by `Trap` MUST return and execute `ud2`!
                    Terminator::Trap { .. } if callee_is_never => {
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

        // Backend v3 M2: Build O(N) block-local S4 effect-epoch & 1B AliasDomain writer map.
        let effects = super::match_dag::BlockEffectMap::build(self.func, block);
        let inst_pos = &effects.inst_pos;
        // Identify 128-bit values whose sole uses in the function extract only the low 64 bits
        // (`Cast(IntToInt)` to `<= 64`-bit or `ExtractWord(0)` from `legalize_i128`), allowing
        // `lower_binop_128` to skip dead upper-limb emission.
        if !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_u128_shrd") {
            let mut trunc_uses: HashMap<ValueId, usize> = HashMap::default();
            for &v in &block.insts {
                let r = self.func.inst(v);
                if r.is_dead() {
                    continue;
                }
                let is_low_extract = (r.op == Opcode::Cast
                    && decode_cast(r.aux) == CastKind::IntToInt
                    && self
                        .func
                        .scalar_int_info(self.func.ty(v))
                        .is_some_and(|(bits, _)| bits <= 64))
                    || (r.op == Opcode::ExtractWord && r.aux == 0);
                if is_low_extract {
                    let src = ValueId(r.a);
                    if self.is_128_int(self.func.ty(src)).is_some() {
                        *trunc_uses.entry(src).or_default() += 1;
                    }
                }
            }
            for (src, cnt) in trunc_uses {
                let sr = self.func.inst(src);
                if sr.uses < u8::MAX
                    && usize::from(sr.uses) == cnt
                    && self.val_to_vreg_hi[src.index()].is_none()
                {
                    self.u128_hi_dead.insert(src);
                }
            }
        }
        let mut fused_cmp_loads: HashMap<ValueId, (ValueId, bool)> = HashMap::default();
        let mut skipped_loads: HashMap<ValueId, ()> = HashMap::default();
        // The target-independent switch reducer has already turned many
        // membership switches into Branch((mask >> index) & 1). The low
        // bit of a 64-bit variable shift and BT use exactly the same low
        // six index bits. Leave the reducer's separate range guard intact.
        let mut bit_test = fused_test_and.and_then(|(_, shift, mask, _, cc)| {
            let sr = self.func.inst(shift);
            if mask != 1
                || sr.op != Opcode::BinOp
                || decode_binop(sr.aux) != BinaryOp::Shr
                || sr.is_pinned()
                || sr.uses != 1
                || !inst_pos.contains_key(&shift)
                || self.func.scalar_int_info(self.func.ty(shift)) != Some((64, false))
                || self.const_u64(ValueId(sr.b)).is_some()
            {
                return None;
            }
            skipped_loads.insert(shift, ());
            Some(BitTest {
                bits: ValueId(sr.a),
                index: ValueId(sr.b),
                cc: if cc == CondCode::Ne {
                    CondCode::B
                } else {
                    CondCode::Ae
                },
            })
        });
        // Match single-bit predicates separately from raw mask values. Only
        // a zero test may turn (x & (1 << s)) into the carry bit.
        let allow_u128_bt = !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_u128_bt");
        let allow_u64_bt = !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_u64_bt");
        let allow_word_bt = !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_word_bt");
        let match_bt_and = |and_v: ValueId,
                            allow_shl_mask: bool,
                            allow_64: bool,
                            skipped: &HashMap<ValueId, ()>|
         -> Option<(ValueId, ValueId, [ValueId; 3], usize)> {
            let supported = |x: ValueId| match self.func.types.shape(self.func.ty(x)) {
                TypeShape::Int { width, .. } => match width.bits(64) {
                    32 => allow_word_bt,
                    64 => allow_64,
                    128 => allow_u128_bt,
                    _ => false,
                },
                _ => false,
            };
            let ar = self.func.inst(and_v);
            if ar.is_dead()
                || ar.is_pinned()
                || ar.op != Opcode::BinOp
                || decode_binop(ar.aux) != BinaryOp::BitAnd
                || !inst_pos.contains_key(&and_v)
                || skipped.contains_key(&and_v)
            {
                return None;
            }
            let a = ValueId(ar.a);
            let b = ValueId(ar.b);
            // Form 1: `(sh >> s) & 1` or `1 & (sh >> s)` (optional truncating IntToInt cast on `sh`).
            for (cand, one) in [(a, b), (b, a)] {
                if self.const_u128(one) != Some(1) {
                    continue;
                }
                let mut cur = cand;
                let mut extra = [ValueId::NONE; 3];
                let mut n_extra = 0usize;
                let cr = self.func.inst(cur);
                let is_low_trunc = (cr.op == Opcode::Cast
                    && decode_cast(cr.aux) == CastKind::IntToInt
                    && self
                        .func
                        .scalar_int_info(self.func.ty(cur))
                        .is_some_and(|(bits, _)| bits <= 64))
                    || (cr.op == Opcode::ExtractWord && cr.aux == 0);
                if !cr.is_dead()
                    && !cr.is_pinned()
                    && cr.uses == 1
                    && is_low_trunc
                    && inst_pos.contains_key(&cur)
                    && !skipped.contains_key(&cur)
                {
                    extra[n_extra] = cur;
                    n_extra += 1;
                    cur = ValueId(cr.a);
                }
                let sr = self.func.inst(cur);
                if sr.is_dead()
                    || sr.is_pinned()
                    || sr.uses != 1
                    || sr.op != Opcode::BinOp
                    || !matches!(decode_binop(sr.aux), BinaryOp::Shr | BinaryOp::ShrUnchecked)
                    || !inst_pos.contains_key(&cur)
                    || skipped.contains_key(&cur)
                {
                    continue;
                }
                let x = ValueId(sr.a);
                let idx = ValueId(sr.b);
                if self.const_u128(idx).is_some() {
                    continue;
                }
                if supported(x) {
                    extra[n_extra] = cur;
                    n_extra += 1;
                    return Some((x, idx, extra, n_extra));
                }
            }
            // Form 2: `(x & (1 << s))` tested for `== 0 / != 0`.
            if allow_shl_mask {
                for (sh_v, x) in [(a, b), (b, a)] {
                    let sr = self.func.inst(sh_v);
                    if sr.is_dead()
                        || sr.is_pinned()
                        || sr.uses != 1
                        || sr.op != Opcode::BinOp
                        || !matches!(decode_binop(sr.aux), BinaryOp::Shl | BinaryOp::ShlUnchecked)
                        || !inst_pos.contains_key(&sh_v)
                        || skipped.contains_key(&sh_v)
                    {
                        continue;
                    }
                    if self.const_u128(ValueId(sr.a)) != Some(1) {
                        continue;
                    }
                    let idx = ValueId(sr.b);
                    if self.const_u128(idx).is_some() {
                        continue;
                    }
                    if supported(x) && self.func.ty(x) == self.func.ty(sh_v) {
                        let extra = [sh_v, ValueId::NONE, ValueId::NONE];
                        return Some((x, idx, extra, 1));
                    }
                }
            }
            None
        };
        if bit_test.is_none()
            && (allow_u128_bt || allow_word_bt)
            && let Terminator::Branch { cond, .. } = block.term
            && !shared.contains_key(&cond)
        {
            let mut extra_skip = [ValueId::NONE; 4];
            let mut n_skip = 0usize;
            let (mut inner, cc) = {
                let cr = self.func.inst(cond);
                if !cr.is_dead()
                    && !cr.is_pinned()
                    && cr.uses == 1
                    && cr.op == Opcode::BinOp
                    && matches!(decode_binop(cr.aux), BinaryOp::Eq | BinaryOp::Ne)
                    && inst_pos.contains_key(&cond)
                {
                    let ca = ValueId(cr.a);
                    let cb = ValueId(cr.b);
                    let zero_side = if self.const_u128(cb) == Some(0) {
                        Some(ca)
                    } else if self.const_u128(ca) == Some(0) {
                        Some(cb)
                    } else {
                        None
                    };
                    if let Some(lhs) = zero_side {
                        extra_skip[n_skip] = cond;
                        n_skip += 1;
                        let cc = if decode_binop(cr.aux) == BinaryOp::Eq {
                            CondCode::Ae
                        } else {
                            CondCode::B
                        };
                        (lhs, cc)
                    } else {
                        (cond, CondCode::B)
                    }
                } else {
                    (cond, CondCode::B)
                }
            };
            // Unwrap optional single-use `Cast(IntToInt)` on a `BitAnd(..., 1)` result.
            let mut saw_post_cast = false;
            let ir = self.func.inst(inner);
            if !ir.is_dead()
                && !ir.is_pinned()
                && ir.uses == 1
                && ((ir.op == Opcode::Cast && decode_cast(ir.aux) == CastKind::IntToInt)
                    || (ir.op == Opcode::ExtractWord && ir.aux == 0))
                && inst_pos.contains_key(&inner)
            {
                extra_skip[n_skip] = inner;
                n_skip += 1;
                inner = ValueId(ir.a);
                saw_post_cast = true;
            }
            let and_r = self.func.inst(inner);
            if and_r.uses == 1
                && let Some((bits, index, extra, n_extra)) =
                    match_bt_and(inner, !saw_post_cast, allow_word_bt && allow_u64_bt, &skipped_loads)
            {
                bit_test = Some(BitTest { bits, index, cc });
                skipped_loads.insert(inner, ());
                for &sv in &extra_skip[..n_skip] {
                    skipped_loads.insert(sv, ());
                }
                for &sv in &extra[..n_extra] {
                    skipped_loads.insert(sv, ());
                }
                fused_cmp_val = None;
                fused_test_and = None;
            }
        }
        if !self.wide_edges.loads.is_empty()
            || !self.wide_edges.dead_addrs.is_empty()
            || !self.wide_edges.callee_skipped_writes.is_empty()
        {
            for &v in &block.insts {
                if self.wide_edges.loads.contains(&v)
                    || self.wide_edges.dead_addrs.contains(&v)
                    || self.wide_edges.callee_skipped_writes.contains(&v)
                {
                    skipped_loads.insert(v, ());
                }
            }
        }
        // Require the load to survive all intervening effects up to the branch,
        // not just up to the BitAnd which originally consumed it.
        let mem_test = (|| {
            let Terminator::Branch { cond, .. } = block.term else { return None };
            // BT consumes the original register load. A memory BT would
            // index adjacent words for out-of-range bit numbers.
            if bit_test.is_some() || shared.contains_key(&cond) { return None; }
            let (and, cc) = if let Some(cmp) = fused_cmp_val {
                let cr = self.func.inst(cmp);
                if self.const_i32(ValueId(cr.b)) != Some(0) { return None; }
                let cc = match decode_binop(cr.aux) {
                    BinaryOp::Eq => CondCode::E, BinaryOp::Ne => CondCode::Ne, _ => return None,
                };
                (ValueId(cr.a), cc)
            } else { (cond, CondCode::Ne) };
            let ar = self.func.inst(and);
            if ar.op != Opcode::BinOp || decode_binop(ar.aux) != BinaryOp::BitAnd
                || ar.uses != 1 || !inst_pos.contains_key(&and) { return None; }
            let a = ValueId(ar.a);
            let b = ValueId(ar.b);
            for (load,mask) in [(a,b),(b,a)] {
                let lr = self.func.inst(load);
                if lr.op != Opcode::Load || lr.is_pinned() || lr.uses != 1
                    || skipped_loads.contains_key(&load)
                    || self.wide_edges.sub_loads.contains_key(&load)
                    || self.func.ty(load) != self.func.ty(mask)
                    || !matches!(self.func.scalar_int_info(self.func.ty(load)),Some((8|16|32|64,_))) { continue; }
                if let Some(&pos) = inst_pos.get(&load)
                    && effects.mem_safe_between(pos,block.insts.len(),lr.alias)
                { return Some((and,load,mask,cc)); }
            }
            None
        })();
        if let Some((_,load,_,_)) = mem_test { skipped_loads.insert(load,()); }
        // Wave 20 (`x64_cmp_mem_zero`): Fold direct `Branch(Load(bool/u8/u16/u32/u64))`
        // (or `Branch(Not(Load(bool)))`) into `cmp[b/w/l/q] $0, mem; jne/je` outside loops.
        // Inside hot loops (`loop_depth > 0`), `cmp mem, imm` cannot macro-fuse with `jcc` on
        // x86-64/Zen 4, whereas `movzbl + test; jcc` macro-fuses to fewer uops (e.g. `httparse`).
        let branch_mem_zero: Option<(ValueId, CondCode)> = if allow_cmp_mem_zero
            && block.loop_depth == 0
            && fused_cmp_val.is_none()
            && bit_test.is_none()
            && mem_test.is_none()
            && fused_test_and.is_none()
            && let Terminator::Branch { cond, .. } = block.term
            && !shared.contains_key(&cond)
        {
            let mut cur = cond;
            let mut cc = CondCode::Ne;
            let mut skipped_not = None;
            let cr = self.func.inst(cur);
            if !cr.is_dead()
                && !cr.is_pinned()
                && cr.uses == 1
                && cr.op == Opcode::UnaryOp
                && decode_unop(cr.aux) == UnaryOp::Not
                && matches!(self.func.types.shape(self.func.ty(cur)), TypeShape::Bool)
                && inst_pos.contains_key(&cur)
                && !skipped_loads.contains_key(&cur)
            {
                skipped_not = Some(cur);
                cc = CondCode::E;
                cur = ValueId(cr.a);
            }
            let lr = self.func.inst(cur);
            let width_ok = matches!(self.func.types.shape(self.func.ty(cur)), TypeShape::Bool)
                || matches!(
                    self.func.scalar_int_info(self.func.ty(cur)),
                    Some((8 | 16 | 32 | 64, _))
                );
            if !lr.is_dead()
                && lr.op == Opcode::Load
                && !lr.is_pinned()
                && lr.uses == 1
                && width_ok
                && !skipped_loads.contains_key(&cur)
                && !self.wide_edges.sub_loads.contains_key(&cur)
                && let Some(&pos) = inst_pos.get(&cur)
                && effects.mem_safe_between(pos, block.insts.len(), lr.alias)
            {
                skipped_loads.insert(cur, ());
                if let Some(nv) = skipped_not {
                    skipped_loads.insert(nv, ());
                }
                Some((cur, cc))
            } else {
                None
            }
        } else {
            None
        };
        for (pi, &v) in block.insts.iter().enumerate() {
            let rec = self.func.inst(v);
            if rec.is_dead() || rec.op != Opcode::BinOp || (fused_test_and.is_some() || mem_test.is_some()) && Some(v) == fused_cmp_val {
                continue;
            }
            if binop_to_cc(decode_binop(rec.aux), rec.is_signed()).is_none()
                || self.float_bits_of_ty(self.func.ty(ValueId(rec.a))).is_some()
                || self.is_128_int(self.func.ty(ValueId(rec.a))).is_some()
            {
                continue;
            }
            // A shared comparison can execute at several positions. Load once into a vreg.
            if shared.contains_key(&v) { continue; }
            // Determine the actual execution position of this `Cmp` in `block.insts`.
            let exec_pos = if Some(v) == fused_cmp_val {
                block.insts.len()
            } else if let Some((&sel_v, _)) = fused_select_cmps.iter().find(|&(_, &(c, _))| c == v) {
                // Never fuse a memory load into a 16B pair Select (would execute twice for lo+hi).
                if self.func.types.size_align(self.func.ty(sel_v)).is_some_and(|sa| sa.size > 8) {
                    continue;
                }
                inst_pos.get(&sel_v).copied().unwrap_or(pi)
            } else {
                pi
            };
            let lhs_id = ValueId(rec.a);
            let rhs_id = ValueId(rec.b);
            let can_fuse = |cand: ValueId, other: ValueId, lhs: bool| -> Option<ValueId> {
                let cand_rec = self.func.inst(cand);
                let is_cast = cand_rec.op == Opcode::Cast;
                let load = if is_cast { ValueId(cand_rec.a) } else { cand };
                let lr = self.func.inst(load);
                if lr.op != Opcode::Load
                    || lr.is_pinned()
                    || lr.uses != 1
                    || skipped_loads.contains_key(&load)
                    || self.wide_edges.sub_loads.contains_key(&load)
                {
                    return None;
                }
                let allow_mem_zero_here = allow_cmp_mem_zero
                    && (block.loop_depth == 0 || Some(v) != fused_cmp_val);
                let eq = matches!(decode_binop(rec.aux), BinaryOp::Eq | BinaryOp::Ne);
                let (bits, signed) = match self.func.scalar_int_info(self.func.ty(load)) {
                    Some((1, false)) if allow_mem_zero_here => (8u8, false),
                    Some((b @ (8 | 16 | 32 | 64), s)) => (b, s),
                    None if allow_mem_zero_here
                        && eq
                        && self.func.types.size_align(self.func.ty(load)).is_some_and(|sa| sa.size == 1) =>
                    {
                        (8u8, false)
                    }
                    _ => return None,
                };
                if is_cast {
                    let (dest_bits, dest_signed) = match self.func.scalar_int_info(self.func.ty(cand)) {
                        Some((1, false)) if allow_mem_zero_here => (8u8, false),
                        Some(info) => info,
                        None => return None,
                    };
                    if (!lhs && !(allow_mem_zero_here && eq))
                        || bits > dest_bits || bits > 16 || cand_rec.is_pinned()
                        || decode_cast(cand_rec.aux) != CastKind::IntToInt || cand_rec.uses != 1
                        || !inst_pos.contains_key(&cand) { return None; }
                    // Reinterpreting a byte or word keeps all its bits. The
                    // branch uses the signedness after the cast. Widening
                    // still requires the original extension to match.
                    let cmp_signed = if bits == dest_bits {
                        if self.func.ty(other) != self.func.ty(cand) { return None; }
                        dest_signed
                    } else {
                        if signed && !dest_signed { return None; }
                        signed
                    };
                    if !eq && cmp_signed != rec.is_signed() { return None; }
                    let k = i64::from(self.const_i32(other)?);
                    let min = if cmp_signed { -(1i64 << (bits - 1)) } else { 0 };
                    let max = (1i64 << (bits - u8::from(cmp_signed))) - 1;
                    if k < min || k > max { return None; }
                } else if self.func.ty(other) != self.func.ty(cand)
                    || (bits < 32 && !eq && signed != rec.is_signed())
                {
                    return None;
                }
                let pos = *inst_pos.get(&load)?;
                (pos < exec_pos && effects.mem_safe_between(pos,exec_pos,lr.alias)).then_some(load)
            };
            if let Some(load) = can_fuse(lhs_id,rhs_id,true) {
                fused_cmp_loads.insert(v,(load,true));
                skipped_loads.insert(load,());
                skipped_loads.insert(lhs_id,());
            } else if let Some(load) = can_fuse(rhs_id,lhs_id,false) {
                fused_cmp_loads.insert(v,(load,false));
                skipped_loads.insert(load,());
                skipped_loads.insert(rhs_id,());
            }
        }

        // Detect safe same-block `Load + VecBinOp(256/512) -> SimdWideXmm { rhs_mem }` fusion
        // using the S4 Memory Alias Epoch guard!
        let mut fused_vec_loads: HashMap<ValueId, (ValueId, bool)> = HashMap::default();
        let unwrap_vec_cast = !kfrc_cfg_ir::PassEnv::get().is_disabled("vec_fuse_unwrap_cast");
        for (pi, &v) in block.insts.iter().enumerate() {
            let rec = self.func.inst(v);
            if rec.is_dead() || rec.op != Opcode::VecBinOp {
                continue;
            }
            let width_bits = self.func.vec_width_bits(self.func.ty(v)).unwrap_or(0);
            if width_bits != 256 && width_bits != 512 {
                continue;
            }
            let sop = decode_simd128(rec.aux);
            if sop.is_unary()
                || sop.is_bitmask()
                || matches!(
                    sop,
                    Simd128Op::CmpLtS8
                        | Simd128Op::CmpLtS16
                        | Simd128Op::CmpLtS32
                        | Simd128Op::CmpLtU8
                        | Simd128Op::CmpGtU8
                )
            {
                continue;
            }
            let lhs_id = ValueId(rec.a);
            let rhs_id = ValueId(rec.b);
            let can_fuse_vec = |cand: ValueId,
                                skipped: &HashMap<ValueId, ()>|
             -> Option<(ValueId, [ValueId; 4], usize)> {
                let mut cur = cand;
                let mut intermediates = [ValueId::NONE; 4];
                let mut n_inter = 0usize;
                if unwrap_vec_cast {
                    while n_inter < 4 {
                        let r = self.func.inst(cur);
                        if r.is_dead()
                            || r.uses != 1
                            || skipped.contains_key(&cur)
                            || self.func.vec_width_bits(self.func.ty(cur)) != Some(width_bits)
                            || !inst_pos.contains_key(&cur)
                        {
                            break;
                        }
                        let is_trans_copy = r.op == Opcode::Copy
                            || (r.op == Opcode::Cast
                                && decode_cast(r.aux) == CastKind::Transmute);
                        if !is_trans_copy {
                            break;
                        }
                        intermediates[n_inter] = cur;
                        n_inter += 1;
                        cur = ValueId(r.a);
                    }
                }
                let lrec = self.func.inst(cur);
                if lrec.is_dead()
                    || lrec.op != Opcode::Load
                    || lrec.uses != 1
                    || skipped.contains_key(&cur)
                    || self.func.vec_width_bits(self.func.ty(cur)) != Some(width_bits)
                {
                    return None;
                }
                if let Some(&lpos) = inst_pos.get(&cur)
                    && lpos < pi
                    && effects.mem_safe_between(lpos, pi, lrec.alias)
                {
                    return Some((cur, intermediates, n_inter));
                }
                None
            };
            let is_comm = matches!(
                sop,
                Simd128Op::BitAnd
                    | Simd128Op::BitOr
                    | Simd128Op::BitXor
                    | Simd128Op::Add8
                    | Simd128Op::Add16
                    | Simd128Op::Add32
                    | Simd128Op::Add64
                    | Simd128Op::MulLo16
                    | Simd128Op::MulHiU16
                    | Simd128Op::CmpEq8
                    | Simd128Op::CmpEq16
                    | Simd128Op::CmpEq32
                    | Simd128Op::CmpEq64
                    | Simd128Op::MinU8
                    | Simd128Op::MaxU8
                    | Simd128Op::MinS8
                    | Simd128Op::MaxS8
            );
            if let Some((load_v, inter, n_inter)) = can_fuse_vec(rhs_id, &skipped_loads) {
                fused_vec_loads.insert(v, (load_v, false));
                skipped_loads.insert(load_v, ());
                for &iv in &inter[..n_inter] {
                    skipped_loads.insert(iv, ());
                }
            } else if is_comm
                && let Some((load_v, inter, n_inter)) = can_fuse_vec(lhs_id, &skipped_loads)
            {
                fused_vec_loads.insert(v, (load_v, true));
                skipped_loads.insert(load_v, ());
                for &iv in &inter[..n_inter] {
                    skipped_loads.insert(iv, ());
                }
            }
        }

        // Fuse AVX-512 3-input 512-bit XOR `Xor(Xor(a, b), c/mem)` -> single `vpternlogq $0x96`.
        #[derive(Clone, Copy)]
        struct FusedTernlog {
            src1: ValueId,
            src2: ValueId,
            src3: Option<ValueId>,
            src3_load: Option<ValueId>,
        }
        let mut fused_ternlogs: HashMap<ValueId, FusedTernlog> = HashMap::default();
        if self
            .func
            .target_features
            .has(kfrc_cfg_ir::TargetFeatureSet::AVX512F)
            && !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_vpternlogq")
        {
            for (pi, &v) in block.insts.iter().enumerate().rev() {
                if skipped_loads.contains_key(&v) {
                    continue;
                }
                let rec = self.func.inst(v);
                if rec.is_dead()
                    || rec.op != Opcode::VecBinOp
                    || decode_simd128(rec.aux) != Simd128Op::BitXor
                    || self.func.vec_width_bits(self.func.ty(v)) != Some(512)
                {
                    continue;
                }
                let lhs_id = ValueId(rec.a);
                let rhs_id = ValueId(rec.b);
                let outer_load = fused_vec_loads.get(&v).copied();
                let find_inner_xor = |cand: ValueId,
                                      skipped: &HashMap<ValueId, ()>|
                 -> Option<(ValueId, [ValueId; 4], usize)> {
                    let mut cur = cand;
                    let mut inter = [ValueId::NONE; 4];
                    let mut n_inter = 0usize;
                    while n_inter < 4 {
                        let r = self.func.inst(cur);
                        if r.is_dead()
                            || r.uses != 1
                            || skipped.contains_key(&cur)
                            || self.func.vec_width_bits(self.func.ty(cur)) != Some(512)
                            || !inst_pos.contains_key(&cur)
                        {
                            break;
                        }
                        if r.op == Opcode::Copy
                            || (r.op == Opcode::Cast && decode_cast(r.aux) == CastKind::Transmute)
                        {
                            inter[n_inter] = cur;
                            n_inter += 1;
                            cur = ValueId(r.a);
                        } else {
                            break;
                        }
                    }
                    let ir = self.func.inst(cur);
                    if !ir.is_dead()
                        && ir.op == Opcode::VecBinOp
                        && decode_simd128(ir.aux) == Simd128Op::BitXor
                        && ir.uses == 1
                        && !skipped.contains_key(&cur)
                        && self.func.vec_width_bits(self.func.ty(cur)) == Some(512)
                        && inst_pos.get(&cur).is_some_and(|&ip| ip < pi)
                    {
                        Some((cur, inter, n_inter))
                    } else {
                        None
                    }
                };
                // Try the side that does NOT hold `outer_load` first (or either side if no outer_load).
                let candidates = match outer_load {
                    Some((_, false)) => [(lhs_id, rhs_id)],
                    Some((_, true)) => [(rhs_id, lhs_id)],
                    None => [(lhs_id, rhs_id)],
                };
                let mut found = None;
                for (xor_side, other_side) in candidates {
                    if let Some(m) = find_inner_xor(xor_side, &skipped_loads) {
                        found = Some((m, other_side));
                        break;
                    }
                }
                if found.is_none() && outer_load.is_none() {
                    if let Some(m) = find_inner_xor(rhs_id, &skipped_loads) {
                        found = Some((m, lhs_id));
                    }
                }
                let Some(((inner_v, inter, n_inter), other_outer)) = found else {
                    continue;
                };
                let inner_load = fused_vec_loads.get(&inner_v).copied();
                if outer_load.is_some() && inner_load.is_some() {
                    // Two fused memory operands already take 2 `vpxorq [mem]` ops.
                    continue;
                }
                let irec = self.func.inst(inner_v);
                let ia = ValueId(irec.a);
                let ib = ValueId(irec.b);
                let (reg_a, reg_b, reg_c, mem_load) = if let Some((ol, _)) = outer_load {
                    (ia, ib, None, Some(ol))
                } else if let Some((il, swapped)) = inner_load {
                    let ilrec = self.func.inst(il);
                    let safe = inst_pos
                        .get(&il)
                        .is_some_and(|&lpos| lpos < pi && effects.mem_safe_between(lpos, pi, ilrec.alias));
                    if !safe {
                        continue;
                    }
                    let inner_reg = if swapped { ib } else { ia };
                    (inner_reg, other_outer, None, Some(il))
                } else {
                    (ia, ib, Some(other_outer), None)
                };
                // XOR is symmetric, but VPTERNLOG overwrites src1. Of two
                // single-use products of the same accumulator, the later
                // product can reuse the old accumulator's register. Tying
                // the earlier one instead forces a copy on the backedge.
                let prefer_late = block.loop_depth > 0
                    && !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_ternlog_tie");
                let rank = |v: ValueId| {
                    let single = self.func.inst(v).uses == 1;
                    (single, if single && prefer_late { inst_pos.get(&v) } else { None })
                };
                let (mut src1, mut src2, mut src3) = (reg_a, reg_b, reg_c);
                if rank(src2) > rank(src1) {
                    std::mem::swap(&mut src1, &mut src2);
                }
                if let Some(rc) = reg_c && rank(rc) > rank(src1) {
                    src3 = Some(src1);
                    src1 = rc;
                }
                fused_vec_loads.remove(&v);
                fused_vec_loads.remove(&inner_v);
                skipped_loads.insert(inner_v, ());
                for &iv in &inter[..n_inter] {
                    skipped_loads.insert(iv, ());
                }
                fused_ternlogs.insert(
                    v,
                    FusedTernlog {
                        src1,
                        src2,
                        src3,
                        src3_load: mem_load,
                    },
                );
            }
        }

        // Fuse same-block dynamic `(Div, Rem)` / `(Rem, Div)` sharing `(lhs, rhs, signed, ty)`
        // into a single hardware `MInst::DivRem` (`rax` quotient + `rdx` remainder).
        let mut fused_div_rems: HashMap<ValueId, (ValueId, ValueId)> = HashMap::default();
        if !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_sdiv_const") {
            let mut seen_dyn_div: HashMap<
                (ValueId, ValueId, bool, kfrc_body::TyId),
                (ValueId, bool),
            > = HashMap::default();
            for &v in &block.insts {
                let rec = self.func.inst(v);
                if rec.is_dead() || rec.op != Opcode::BinOp {
                    continue;
                }
                let bop = decode_binop(rec.aux);
                let is_rem = match bop {
                    BinaryOp::Div | BinaryOp::DivExact => false,
                    BinaryOp::Rem => true,
                    _ => continue,
                };
                let lhs_id = ValueId(rec.a);
                let rhs_id = ValueId(rec.b);
                let ty = self.func.ty(lhs_id);
                let Some((bits, ty_signed)) = self.func.scalar_int_info(ty) else {
                    continue;
                };
                if !matches!(bits, 8 | 16 | 32 | 64) {
                    continue;
                }
                // Only fuse dynamic (non-constant) divisors; constant divisors use magic-multiply cache.
                if self.const_u64(rhs_id).is_some() {
                    continue;
                }
                let is_signed = rec.is_signed() || ty_signed;
                let key = (lhs_id, rhs_id, is_signed, ty);
                if let Some(&(first_v, first_is_rem)) = seen_dyn_div.get(&key) {
                    if first_is_rem != is_rem && !fused_div_rems.contains_key(&first_v) {
                        let (q_v, r_v) = if first_is_rem { (v, first_v) } else { (first_v, v) };
                        fused_div_rems.insert(first_v, (q_v, r_v));
                        skipped_loads.insert(v, ());
                    }
                } else {
                    seen_dyn_div.insert(key, (v, is_rem));
                }
            }
        }

        let skipped_test_and = mem_test.map(|t| t.0).or_else(|| fused_test_and.map(|t| t.0));

        // Materialize a bit as SETcc or feed a select directly with BT's CF.
        let mut fused_val_bt: HashMap<ValueId, BitTest> = HashMap::default();
        let mut fused_select_bt: HashMap<ValueId, BitTest> = HashMap::default();
        if allow_u128_bt || allow_u64_bt || allow_word_bt {
            // Upgrade `Select(Ne/Eq(bt_val, 0), t, e)` from `fused_select_cmps` directly into
            // `TestRI 64; CMov; Bt; CMov` (eliminating `SetCc` + `CmpRI 0`!).
            let sel_keys: Vec<(ValueId, ValueId, bool)> = fused_select_cmps
                .iter()
                .map(|(&s, &(c, inv))| (s, c, inv))
                .collect();
            for (sel_v, cmp_v, inv) in sel_keys {
                if shared.contains_key(&cmp_v)
                    || self.func.types.size_align(self.func.ty(sel_v)).is_some_and(|sa| sa.size > 8)
                {
                    continue;
                }
                let crec = self.func.inst(cmp_v);
                if crec.is_dead() || crec.is_pinned() || crec.op != Opcode::BinOp {
                    continue;
                }
                let bop = decode_binop(crec.aux);
                if !matches!(bop, BinaryOp::Eq | BinaryOp::Ne) {
                    continue;
                }
                let ca = ValueId(crec.a);
                let cb = ValueId(crec.b);
                let inner_opt = if self.const_u128(cb) == Some(0) {
                    Some(ca)
                } else if self.const_u128(ca) == Some(0) {
                    Some(cb)
                } else {
                    None
                };
                if let Some(mut inner) = inner_opt {
                    let mut post_cast = None;
                    let ir = self.func.inst(inner);
                    if !ir.is_dead()
                        && !ir.is_pinned()
                        && ir.uses == 1
                        && ((ir.op == Opcode::Cast && decode_cast(ir.aux) == CastKind::IntToInt)
                            || (ir.op == Opcode::ExtractWord && ir.aux == 0))
                        && inst_pos.contains_key(&inner)
                        && !skipped_loads.contains_key(&inner)
                    {
                        post_cast = Some(inner);
                        inner = ValueId(ir.a);
                    }
                    if self.func.inst(inner).uses == 1
                        && let Some((bits, index, extra, n_extra)) = match_bt_and(
                            inner,
                            post_cast.is_none(),
                            allow_u64_bt,
                            &skipped_loads,
                        )
                    {
                        let base_cc = if bop == BinaryOp::Eq {
                            CondCode::Ae
                        } else {
                            CondCode::B
                        };
                        let cc = if inv { base_cc.invert() } else { base_cc };
                        fused_select_cmps.remove(&sel_v);
                        fused_select_bt.insert(sel_v, BitTest { bits, index, cc });
                        skipped_loads.insert(inner, ());
                        if let Some(pc) = post_cast {
                            skipped_loads.insert(pc, ());
                        }
                        for &sv in &extra[..n_extra] {
                            skipped_loads.insert(sv, ());
                        }
                    }
                }
            }
            for &v in block.insts.iter().rev() {
                let rec = self.func.inst(v);
                if rec.is_dead()
                    || rec.is_pinned()
                    || Some(v) == fused_cmp_val
                    || Some(v) == skipped_test_and
                    || skipped_cmps.contains_key(&v)
                    || skipped_loads.contains_key(&v)
                    || rec.op != Opcode::BinOp
                {
                    continue;
                }
                let bop = decode_binop(rec.aux);
                if matches!(bop, BinaryOp::Eq | BinaryOp::Ne) {
                    let a = ValueId(rec.a);
                    let b = ValueId(rec.b);
                    let inner_opt = if self.const_u128(b) == Some(0) {
                        Some(a)
                    } else if self.const_u128(a) == Some(0) {
                        Some(b)
                    } else {
                        None
                    };
                    if let Some(mut inner) = inner_opt {
                        let mut post_cast = None;
                        let ir = self.func.inst(inner);
                        if !ir.is_dead()
                            && !ir.is_pinned()
                            && ir.uses == 1
                            && ((ir.op == Opcode::Cast
                                && decode_cast(ir.aux) == CastKind::IntToInt)
                                || (ir.op == Opcode::ExtractWord && ir.aux == 0))
                            && inst_pos.contains_key(&inner)
                            && !skipped_loads.contains_key(&inner)
                        {
                            post_cast = Some(inner);
                            inner = ValueId(ir.a);
                        }
                        if self.func.inst(inner).uses == 1
                            && let Some((bits, index, extra, n_extra)) = match_bt_and(
                                inner,
                                post_cast.is_none(),
                                allow_u64_bt,
                                &skipped_loads,
                            )
                        {
                            let cc = if bop == BinaryOp::Eq {
                                CondCode::Ae
                            } else {
                                CondCode::B
                            };
                            fused_val_bt.insert(v, BitTest { bits, index, cc });
                            skipped_loads.insert(inner, ());
                            if let Some(pc) = post_cast {
                                skipped_loads.insert(pc, ());
                            }
                            for &sv in &extra[..n_extra] {
                                skipped_loads.insert(sv, ());
                            }
                        }
                    }
                } else if bop == BinaryOp::BitAnd
                    && let Some((bits, index, extra, n_extra)) =
                        match_bt_and(v, false, allow_u64_bt, &skipped_loads)
                {
                    fused_val_bt.insert(v, BitTest { bits, index, cc: CondCode::B });
                    for &sv in &extra[..n_extra] {
                        skipped_loads.insert(sv, ());
                    }
                }
            }
        }
        // A register BT takes its index modulo the word width. Peel only
        // single-use local operations that preserve the low five/six bits.
        // The original bounds guards and any shared index remain intact.
        if allow_word_bt {
            let index_int = |v| matches!(
                self.func.types.shape(self.func.ty(v)),
                TypeShape::Int { width, .. } if (8..=64).contains(&width.bits(64))
            );
            for bt in bit_test.iter_mut()
                .chain(fused_val_bt.values_mut())
                .chain(fused_select_bt.values_mut())
            {
                let Some((width @ (32 | 64), _)) = self.func.scalar_int_info(self.func.ty(bt.bits))
                else { continue };
                let mask = Some(u64::from(width - 1));
                for _ in 0..4 {
                    let idx = bt.index;
                    let r = self.func.inst(idx);
                    if r.uses != 1 || r.is_pinned() || r.is_dead() || !index_int(idx)
                        || !inst_pos.contains_key(&idx) || skipped_loads.contains_key(&idx)
                    {
                        break;
                    }
                    let next = match r.op {
                        Opcode::Copy => ValueId(r.a),
                        Opcode::Cast if decode_cast(r.aux) == CastKind::IntToInt => ValueId(r.a),
                        Opcode::BinOp if decode_binop(r.aux) == BinaryOp::BitAnd => {
                            if self.const_u64(ValueId(r.b)) == mask {
                                ValueId(r.a)
                            } else if self.const_u64(ValueId(r.a)) == mask {
                                ValueId(r.b)
                            } else {
                                break;
                            }
                        }
                        _ => break,
                    };
                    if !index_int(next) || skipped_loads.contains_key(&next) {
                        break;
                    }
                    skipped_loads.insert(idx, ());
                    bt.index = next;
                }
            }
        }
        // Backend v3 M2: V8 Reverse-RPO Block-Local DAG Pattern Matcher (Tier 1 / Tier 2).
        let dag_plan = if self.func.compile_tier != kfrc_cfg_ir::ir::CompileTier::Tier0Cold
            && !kfrc_cfg_ir::PassEnv::get().is_disabled("dag_isel")
        {
            let mut pre_skipped: HashSet<ValueId> = HashSet::default();
            if let Some(fc) = fused_cmp_val {
                pre_skipped.insert(fc);
            }
            if let Some(ft) = skipped_test_and {
                pre_skipped.insert(ft);
            }
            if let Some(tc) = tail_call_inst {
                pre_skipped.insert(tc);
            }
            for &sc in skipped_cmps.keys() {
                pre_skipped.insert(sc);
            }
            for &sl in skipped_loads.keys() {
                pre_skipped.insert(sl);
            }
            for &sel_v in fused_select_cmps.keys() {
                pre_skipped.insert(sel_v);
            }
            for &tv in fused_ternlogs.keys() {
                pre_skipped.insert(tv);
            }
            for &dv in fused_div_rems.keys() {
                pre_skipped.insert(dv);
            }
            for &bv in fused_val_bt.keys() {
                pre_skipped.insert(bv);
            }
            for &sv in fused_select_bt.keys() {
                pre_skipped.insert(sv);
            }
            for &v in &block.insts {
                if self.wide_edges.sub_loads.contains_key(&v)
                    || self.wide_edges.copies.contains_key(&v)
                    || self.wide_edges.calls.contains_key(&v)
                {
                    pre_skipped.insert(v);
                }
            }
            super::match_dag::match_block_dag(
                self.func,
                &self.slot_offsets,
                block,
                &effects,
                &pre_skipped,
                &fused_cmp_loads,
                &fused_vec_loads,
            )
        } else {
            super::match_dag::BlockDagPlan::default()
        };

        self.cur_block_is_cold = block.is_cold;
        let mut insts = block.insts.iter().copied().peekable();
        while let Some(v) = insts.next() {
            let rec = self.func.inst(v);
            if rec.is_dead()
                || Some(v) == fused_cmp_val
                || Some(v) == skipped_test_and
                || skipped_cmps.contains_key(&v)
                || skipped_loads.contains_key(&v)
                || Some(v) == tail_call_inst
                || dag_plan.covered.contains(&v)
            {
                continue;
            }
            if let Some(&bt) = fused_select_bt.get(&v) {
                let srec = self.func.inst(v);
                let dst = self.vreg_of(v);
                let t_id = ValueId(srec.a);
                let e_id = ValueId(srec.b);
                self.emit_bit_test(bt, &mut out);
                let cc = bt.cc;
                if let (Some(tc), Some(ec)) = (self.const_i32(t_id), self.const_i32(e_id)) {
                    if tc == 1 && ec == 0 {
                        out.push(MInst::SetCc {
                            dst: Reg::Virt(dst),
                            cc,
                        });
                        continue;
                    }
                    if tc == 0 && ec == 1 {
                        out.push(MInst::SetCc {
                            dst: Reg::Virt(dst),
                            cc: cc.invert(),
                        });
                        continue;
                    }
                }
                let t = self.vreg_of(t_id);
                let e = self.vreg_of(e_id);
                let is_32_val = matches!(
                    self.func.scalar_int_info(self.func.ty(v)),
                    Some((32, _))
                ) || matches!(
                    self.func.scalar_int_info(self.func.ty(v)),
                    Some((bits, false)) if bits <= 32
                );
                out.push(MInst::CMov {
                    dst: Reg::Virt(dst),
                    cc,
                    src: Reg::Virt(t),
                    fallback: Reg::Virt(e),
                    is_32: is_32_val,
                });
                continue;
            }
            if let Some(&bt) = fused_val_bt.get(&v) {
                let dst = self.vreg_of(v);
                self.emit_bit_test(bt, &mut out);
                let cc = bt.cc;
                out.push(MInst::SetCc {
                    dst: Reg::Virt(dst),
                    cc,
                });
                if self.is_128_int(self.func.ty(v)).is_some() && !self.u128_hi_dead.contains(&v) {
                    let dst_hi = self.val_to_vreg_hi[v.index()].unwrap_or_else(|| {
                        let h = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(h);
                        h
                    });
                    self.remat_consts.insert(dst_hi, 0);
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(dst_hi),
                        imm: 0,
                    });
                }
                continue;
            }
            if let Some(&dag_m) = dag_plan.matches.get(&v) {
                self.lower_dag_match(v, dag_m, &mut out);
                continue;
            }
            if let Some(&(cmp_v, invert)) = fused_select_cmps.get(&v) {
                self.lower_fused_select(
                    v,
                    cmp_v,
                    invert,
                    fused_cmp_loads.get(&cmp_v).copied(),
                    &mut out,
                );
                continue;
            }
            if let Some(&ft) = fused_ternlogs.get(&v) {
                let dst = self.vreg_of(v);
                let s1 = self.ensure_vec_vreg(ft.src1, 512, &mut out);
                let s2 = self.ensure_vec_vreg(ft.src2, 512, &mut out);
                if let Some(load_v) = ft.src3_load {
                    let lrec = self.func.inst(load_v);
                    let mem = self.select_mem_op(ValueId(lrec.a), lrec.aux as i32);
                    out.push(MInst::Vpternlogq512 {
                        dst: XmmOperand::Virt(dst),
                        src1: XmmOperand::Virt(s1),
                        src2: XmmOperand::Virt(s2),
                        src3: XmmOperand::Virt(s2),
                        src3_mem: Some(mem),
                        imm8: 0x96,
                    });
                } else {
                    let s3 = self.ensure_vec_vreg(ft.src3.unwrap(), 512, &mut out);
                    out.push(MInst::Vpternlogq512 {
                        dst: XmmOperand::Virt(dst),
                        src1: XmmOperand::Virt(s1),
                        src2: XmmOperand::Virt(s2),
                        src3: XmmOperand::Virt(s3),
                        src3_mem: None,
                        imm8: 0x96,
                    });
                }
                continue;
            }
            if let Some(&(q_v, r_v)) = fused_div_rems.get(&v) {
                let lhs_id = ValueId(rec.a);
                let rhs_id = ValueId(rec.b);
                let lhs = self.vreg_of(lhs_id);
                let rhs = self.vreg_of(rhs_id);
                let dst_q = self.vreg_of(q_v);
                let dst_r = self.vreg_of(r_v);
                let int_info = self.func.scalar_int_info(self.func.ty(lhs_id));
                let is_signed_div = rec.is_signed() || matches!(int_info, Some((_, true)));
                let allow_div32 = !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_div32");
                let fits_u32 = |vid: ValueId| -> bool {
                    matches!(
                        self.func.fact(vid),
                        ValueFact::Const(c) if c <= u32::MAX as u64
                    ) || matches!(
                        self.func.fact(vid),
                        ValueFact::UnsignedRange { max, .. } if max <= u32::MAX as u64
                    )
                };
                let is_32_div = allow_div32
                    && match int_info {
                        Some((bits, _)) if bits <= 32 => true,
                        Some((64, false)) if !is_signed_div => {
                            fits_u32(lhs_id) && fits_u32(rhs_id)
                        }
                        _ => false,
                    };
                let (div_lhs, div_rhs) = if let Some((bits, signed)) = int_info
                    && bits < if is_32_div { 32 } else { 64 }
                {
                    if signed || rec.is_signed() {
                        (
                            self.emit_sext_from_bits(lhs, bits, &mut out),
                            self.emit_sext_from_bits(rhs, bits, &mut out),
                        )
                    } else {
                        (
                            self.emit_mask_bits(lhs, bits, &mut out),
                            self.emit_mask_bits(rhs, bits, &mut out),
                        )
                    }
                } else {
                    (lhs, rhs)
                };
                out.push(MInst::DivRem {
                    dst_q: Reg::Virt(dst_q),
                    dst_r: Reg::Virt(dst_r),
                    lhs: Reg::Virt(div_lhs),
                    rhs: Reg::Virt(div_rhs),
                    signed: is_signed_div,
                    is_32: is_32_div,
                });
                if let Some((bits, _)) = int_info {
                    if bits < 32 {
                        self.emit_canonicalize_narrow_in_place(dst_q, self.func.ty(q_v), &mut out);
                        self.emit_canonicalize_narrow_in_place(dst_r, self.func.ty(r_v), &mut out);
                    } else if bits == 32 && is_signed_div && is_32_div {
                        out.push(MInst::Movsx {
                            dst: Reg::Virt(dst_q),
                            src: Reg::Virt(dst_q),
                            src_bits: 32,
                        });
                        out.push(MInst::Movsx {
                            dst: Reg::Virt(dst_r),
                            src: Reg::Virt(dst_r),
                            src_bits: 32,
                        });
                    }
                }
                continue;
            }
            if rec.op == Opcode::Load
                && !self.narrow_written_slots.is_empty()
                && let Some(&store) = insts.peek()
                && self.try_split_slot_copy(v, store, &mut out)
            {
                insts.next();
                continue;
            }
            self.lower_inst(
                v,
                fused_cmp_loads.get(&v).copied(),
                fused_vec_loads.get(&v).copied(),
                &mut out,
            );
        }

        if let Some(tv) = tail_call_inst {
            let trec = self.func.inst(tv);
            let callee_sym = self.func.callees[trec.aux as usize].symbol.clone();
            let callee_abi = self.func.callees[trec.aux as usize].abi.clone();
            let expanded = self.expand_call_args_abi(
                self.func.extra_slice(trec.a, trec.b),
                Some(&callee_abi),
                &mut out,
            );
            debug_assert!(
                expanded.stack_args.is_empty(),
                "sibling TCO must not overflow arguments onto the stack"
            );
            let has_wide_vec_arg = callee_abi
                .args
                .iter()
                .any(|m| matches!(m, PassMode::Vector { bytes } if *bytes > 16));
            let varargs_al = callee_abi.c_variadic.then_some(expanded.xmm_used);
            out.push(MInst::TailCallDirect {
                symbol: callee_sym,
                args: expanded.gpr_args,
                xmm_args: expanded.xmm_args,
                has_wide_vec_arg,
                varargs_al,
            });
            return MBlock {
                label: bb.0,
                loop_depth: block.loop_depth,
                is_cold: if is_entry {
                    block.is_cold
                } else {
                    block.infrequent()
                },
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
                mem_test,
                bit_test,
                branch_mem_zero,
                suppress_trap_after_diverge_call,
            },
            out,
        )
    }
}
