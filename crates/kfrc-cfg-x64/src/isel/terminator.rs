use super::*;

#[derive(Clone, Copy)]
pub(super) struct BitTest {
    pub(super) bits: ValueId,
    pub(super) index: ValueId,
    pub(super) cc: CondCode,
}

pub(super) struct TermLowerCtx<'b> {
    pub(super) bit_test: Option<BitTest>,
    pub(super) fused_cmp_val: Option<ValueId>,
    pub(super) fused_cmp_loads: &'b HashMap<ValueId, (ValueId, bool)>,
    pub(super) mem_test: Option<(ValueId, ValueId, ValueId, CondCode)>,
    pub(super) fused_test_and: Option<(ValueId, ValueId, i32, bool, CondCode)>,
    pub(super) branch_mem_zero: Option<(ValueId, CondCode)>,
    pub(super) suppress_trap_after_diverge_call: bool,
}

impl<'a> IselCtx<'a> {
    /// Use the width of the shifted word, not that of the index or result.
    /// A 128-bit test first selects the 64-bit half with bit 6 of the index.
    pub(super) fn emit_bit_test(&mut self, bt: BitTest, out: &mut Vec<MInst>) {
        let rhs = Reg::Virt(self.vreg_of(bt.index));
        let ty = self.func.ty(bt.bits);
        let low = Reg::Virt(self.vreg_of(bt.bits));
        let lhs = if self.is_128_int(ty).is_some() {
            let high = Reg::Virt(self.vreg_hi_or_zero(bt.bits, out));
            let word = Reg::Virt(self.alloc_vreg());
            out.push(MInst::TestRI { lhs: rhs, imm: 64, is_32: true });
            out.push(MInst::CMov {
                dst: word,
                cc: CondCode::Ne,
                src: high,
                fallback: low,
                is_32: false,
            });
            word
        } else {
            low
        };
        let is_32 = matches!(self.func.scalar_int_info(ty), Some((32, _)));
        out.push(MInst::Bt { lhs, rhs, is_32 });
    }

    pub(super) fn lower_block_terminator(
        &mut self,
        bb: BlockId,
        block: &kfrc_cfg_ir::ir::BlockData,
        fallthrough: Option<BlockId>,
        tctx: TermLowerCtx<'_>,
        mut out: Vec<MInst>,
    ) -> MBlock {
        let TermLowerCtx {
            bit_test,
            mem_test,
            fused_cmp_val,
            fused_cmp_loads,
            fused_test_and,
            branch_mem_zero,
            suppress_trap_after_diverge_call,
        } = tctx;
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
                let cc = if let Some(bt) = bit_test {
                    self.emit_bit_test(bt, &mut out);
                    bt.cc
                } else if let Some((_, load, mask, cc)) = mem_test {
                    let lr = self.func.inst(load);
                    let mem = self.select_mem_op(ValueId(lr.a),lr.aux as i32);
                    let bytes = self.func.scalar_int_info(self.func.ty(load)).unwrap().0 / 8;
                    if let Some(imm) = self.const_i32(mask) {
                        out.push(MInst::TestMI { mem, imm, bytes });
                    } else {
                        out.push(MInst::TestRM { reg: Reg::Virt(self.vreg_of(mask)), mem, bytes });
                    }
                    cc
                } else if let Some((_, x_id, mask, is_32, cc)) = fused_test_and {
                    let xv = self.vreg_of(x_id);
                    out.push(MInst::TestRI {
                        lhs: Reg::Virt(xv),
                        imm: mask,
                        is_32,
                    });
                    cc
                } else if let Some((load_v, cc)) = branch_mem_zero {
                    let lr = self.func.inst(load_v);
                    let mem = self.select_mem_op(ValueId(lr.a), lr.aux as i32);
                    let bytes = match self.func.scalar_int_info(self.func.ty(load_v)) {
                        Some((1, _)) => 1,
                        Some((bits, _)) => bits / 8,
                        None => 1,
                    };
                    out.push(MInst::CmpMI { mem, imm: 0, bytes });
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
                        CondCode::Ne
                    } else if let Some(cc) = live_condition(&out, Reg::Virt(cv)) {
                        cc
                    } else {
                        let is_32 = self.is_32_cmp(self.func.ty(*cond), false);
                        out.push(MInst::CmpRI {
                            lhs: Reg::Virt(cv),
                            imm: 0,
                            is_32,
                        });
                        CondCode::Ne
                    }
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
                self.lower_switch(*discriminant, cases, *otherwise, block, fallthrough, &mut out);
            }
            Terminator::Return(ret_opt) => {
                let mut ret_regs = Vec::new();
                let mut ret_xmms = Vec::new();
                if let Some((sret_off, gprs)) = self.wide_sret_slot {
                    // Pillar 2 `WideMultiRegReturn`: load callee-local return words directly into
                    // `WIDE_RET_REGS[0..gprs]` (`rax, rdx, rcx, rsi, rdi, r8`), bypassing the
                    // normalized `Some(sret_param)` SysV `sret` return value.
                    if let Some(plan) = self.wide_edges.callee_rets.get(&bb).cloned() {
                        let mut ret_copies: Vec<(Reg, Reg)> = Vec::with_capacity(plan.len());
                        for (k, word) in plan.into_iter().enumerate() {
                            let pr = PReg::from_u8(WIDE_RET_REGS[k]);
                            match word {
                                super::wide_edges::WideCalleeWord::Uninit => {}
                                super::wide_edges::WideCalleeWord::Mem => {
                                    let tv = self.alloc_vreg();
                                    self.reg_hints.insert(tv, pr);
                                    out.push(MInst::Load {
                                        dst: Reg::Virt(tv),
                                        mem: MemOp::base_disp(
                                            Reg::Phys(PReg::Rbp),
                                            sret_off + (k as i32) * 8,
                                        ),
                                        bytes: 8,
                                    });
                                    ret_copies.push((Reg::Phys(pr), Reg::Virt(tv)));
                                    ret_regs.push(pr);
                                }
                                super::wide_edges::WideCalleeWord::Val { val, high, shift } => {
                                    let mut vr = if high {
                                        self.ensure_gpr_hi_vreg(val, &mut out)
                                    } else {
                                        self.ensure_gpr_vreg(val, &mut out)
                                    };
                                    if shift != 0 {
                                        let dst = self.alloc_vreg();
                                        out.push(MInst::AluRI {
                                            op: AluOp::Shl,
                                            dst: Reg::Virt(dst),
                                            lhs: Reg::Virt(vr),
                                            imm: i32::from(shift),
                                            is_32: false,
                                        });
                                        vr = dst;
                                    }
                                    self.reg_hints.insert(vr, pr);
                                    ret_copies.push((Reg::Phys(pr), Reg::Virt(vr)));
                                    ret_regs.push(pr);
                                }
                                super::wide_edges::WideCalleeWord::CopyWord {
                                    copy_inst, src_ptr, src_off,
                                } => {
                                    // If the call and return both forward this copy,
                                    // its source slot was never populated. Use the
                                    // producer's result lane, including a subrange's
                                    // source offset, rather than reloading that slot.
                                    if let Some(copy) = self.wide_edges.copies.get(&copy_inst) {
                                        let lane = (src_off / 8) as usize;
                                        debug_assert!(lane < copy.num_words);
                                        let vr = self.wide_edges.calls[&copy.call][copy.start_word + lane];
                                        ret_copies.push((Reg::Phys(pr), Reg::Virt(vr)));
                                        ret_regs.push(pr);
                                        continue;
                                    }
                                    let tv = self.alloc_vreg();
                                    self.reg_hints.insert(tv, pr);
                                    let mem = self.select_mem_op(src_ptr, src_off);
                                    out.push(MInst::Load {
                                        dst: Reg::Virt(tv),
                                        mem,
                                        bytes: 8,
                                    });
                                    ret_copies.push((Reg::Phys(pr), Reg::Virt(tv)));
                                    ret_regs.push(pr);
                                }
                            }
                        }
                        if !ret_copies.is_empty() {
                            out.push(MInst::ParallelCopy(ret_copies));
                        }
                    } else {
                        for k in 0..usize::from(gprs) {
                            let pr = PReg::from_u8(WIDE_RET_REGS[k]);
                            out.push(MInst::Load {
                                dst: Reg::Phys(pr),
                                mem: MemOp::base_disp(
                                    Reg::Phys(PReg::Rbp),
                                    sret_off + (k as i32) * 8,
                                ),
                                bytes: 8,
                            });
                            ret_regs.push(pr);
                        }
                    }
                } else if let Some(rv) = ret_opt {
                    let mut ret_copies: Vec<(Reg, Reg)> = Vec::new();
                    let mut ret_xmm_copies: Vec<(XmmOperand, XmmOperand)> = Vec::new();
                    match self.func.abi.ret {
                        PassMode::Vector { bytes } => {
                            let xv = self.ensure_vec_vreg(*rv, u16::from(bytes) * 8, &mut out);
                            ret_xmm_copies.push((
                                XmmOperand::Phys(XmmReg(0)),
                                XmmOperand::Virt(xv),
                            ));
                            ret_xmms.push(XmmReg(0));
                        }
                        PassMode::Cast(cast)
                            if cast.lanes[0].is_some_and(|l| l.is_float)
                                || cast.lanes[1].is_some_and(|l| l.is_float) =>
                        {
                            let mut xmm_r = 0u8;
                            let mut gpr_r = 0usize;
                            if let Some(l0) = cast.lanes[0] {
                                if l0.is_float {
                                    let fv = self.ensure_float_vreg(*rv, l0.bytes <= 4, &mut out);
                                    ret_xmm_copies.push((
                                        XmmOperand::Phys(XmmReg(xmm_r)),
                                        XmmOperand::Virt(fv),
                                    ));
                                    ret_xmms.push(XmmReg(xmm_r));
                                    xmm_r += 1;
                                } else {
                                    let lo = self.ensure_gpr_vreg(*rv, &mut out);
                                    let r = PReg::from_u8(SYSV_RET_REGS[gpr_r]);
                                    gpr_r += 1;
                                    self.reg_hints.insert(lo, r);
                                    ret_copies.push((Reg::Phys(r), Reg::Virt(lo)));
                                    ret_regs.push(r);
                                }
                            }
                            if let Some(l1) = cast.lanes[1] {
                                let hi = self.ensure_gpr_hi_vreg(*rv, &mut out);
                                if l1.is_float {
                                    let fx = self.alloc_xmm_vreg(RegClass::Float);
                                    out.push(MInst::MovToXmm {
                                        xmm: XmmOperand::Virt(fx),
                                        src: Reg::Virt(hi),
                                        is_f32: l1.bytes <= 4,
                                    });
                                    ret_xmm_copies.push((
                                        XmmOperand::Phys(XmmReg(xmm_r)),
                                        XmmOperand::Virt(fx),
                                    ));
                                    ret_xmms.push(XmmReg(xmm_r));
                                } else {
                                    let r = PReg::from_u8(SYSV_RET_REGS[gpr_r]);
                                    self.reg_hints.insert(hi, r);
                                    ret_copies.push((Reg::Phys(r), Reg::Virt(hi)));
                                    ret_regs.push(r);
                                }
                            }
                        }
                        PassMode::DirectScalar(ScalarAbi {
                            is_float: true,
                            bits,
                            ..
                        }) => {
                            let fv = self.ensure_float_vreg(*rv, bits == 32, &mut out);
                            ret_xmm_copies.push((
                                XmmOperand::Phys(XmmReg(0)),
                                XmmOperand::Virt(fv),
                            ));
                            ret_xmms.push(XmmReg(0));
                        }
                        PassMode::ScalarPair(p) if p[0].is_float || p[1].is_float => {
                            let mut xmm_r = 0u8;
                            let mut gpr_r = 0usize;
                            if p[0].is_float {
                                let fv = self.ensure_float_vreg(*rv, p[0].bits == 32, &mut out);
                                ret_xmm_copies.push((
                                    XmmOperand::Phys(XmmReg(xmm_r)),
                                    XmmOperand::Virt(fv),
                                ));
                                ret_xmms.push(XmmReg(xmm_r));
                                xmm_r += 1;
                            } else {
                                let lo = self.ensure_gpr_vreg(*rv, &mut out);
                                let r = PReg::from_u8(SYSV_RET_REGS[gpr_r]);
                                gpr_r += 1;
                                self.reg_hints.insert(lo, r);
                                ret_copies.push((Reg::Phys(r), Reg::Virt(lo)));
                                ret_regs.push(r);
                            }
                            let hi = self.ensure_gpr_hi_vreg(*rv, &mut out);
                            if p[1].is_float {
                                let fx = self.alloc_xmm_vreg(RegClass::Float);
                                out.push(MInst::MovToXmm {
                                    xmm: XmmOperand::Virt(fx),
                                    src: Reg::Virt(hi),
                                    is_f32: p[1].bits == 32,
                                });
                                ret_xmm_copies.push((
                                    XmmOperand::Phys(XmmReg(xmm_r)),
                                    XmmOperand::Virt(fx),
                                ));
                                ret_xmms.push(XmmReg(xmm_r));
                            } else {
                                let r = PReg::from_u8(SYSV_RET_REGS[gpr_r]);
                                self.reg_hints.insert(hi, r);
                                ret_copies.push((Reg::Phys(r), Reg::Virt(hi)));
                                ret_regs.push(r);
                            }
                        }
                        _ => {
                            let lo = self.ensure_gpr_vreg(*rv, &mut out);
                            let r0 = PReg::from_u8(SYSV_RET_REGS[0]);
                            self.reg_hints.insert(lo, r0);
                            ret_regs.push(r0);
                            ret_copies.push((Reg::Phys(r0), Reg::Virt(lo)));

                            if self.val_to_vreg_hi[rv.index()].is_some()
                                || self.vec_class_of_ty(self.func.ty(*rv)) == Some(RegClass::Vec128)
                            {
                                let hi = self.ensure_gpr_hi_vreg(*rv, &mut out);
                                let r1 = PReg::from_u8(SYSV_RET_REGS[1]);
                                self.reg_hints.insert(hi, r1);
                                ret_copies.push((Reg::Phys(r1), Reg::Virt(hi)));
                                ret_regs.push(r1);
                            }
                        }
                    }
                    if !ret_copies.is_empty() {
                        out.push(MInst::ParallelCopy(ret_copies));
                    }
                    if !ret_xmm_copies.is_empty() {
                        out.push(MInst::ParallelCopyXmm(ret_xmm_copies));
                    }
                }
                out.push(MInst::Ret { ret_regs, ret_xmms });
            }
            Terminator::Trap { .. } | Terminator::Unreachable => {
                if !suppress_trap_after_diverge_call {
                    out.push(MInst::Trap);
                }
            }
        }

        MBlock {
            label: bb.0,
            loop_depth: block.loop_depth,
            is_cold: if bb.0 == 0 {
                block.is_cold
            } else {
                block.infrequent()
            },
            is_diverging: matches!(
                block.term,
                Terminator::Trap { .. } | Terminator::Unreachable
            ),
            insts: out,
        }
    }

    pub(super) fn emit_edge_copies(&mut self, target: JumpTarget, out: &mut Vec<MInst>) {
        let arg_vals = self.func.edge_arg_slice(target.args);
        if arg_vals.is_empty() {
            return;
        }
        let dst_params = &self.func.blocks[target.block.index()].params;
        let mut copies: Vec<(Reg, Reg)> = Vec::with_capacity(arg_vals.len());
        let mut xmm_copies: Vec<(XmmOperand, XmmOperand)> = Vec::new();

        for (&dst_p, &src_v) in dst_params.iter().zip(arg_vals.iter()) {
            if let Some(is_f32) = self.float_bits_of_ty(self.func.ty(dst_p)) {
                let d = self.vreg_of(dst_p);
                let s = self.ensure_float_vreg(src_v, is_f32, out);
                if d != s {
                    xmm_copies.push((XmmOperand::Virt(d), XmmOperand::Virt(s)));
                }
                continue;
            }
            if let Some(cls) = self.vec_class_of_ty(self.func.ty(dst_p)) {
                let d = self.vreg_of(dst_p);
                let bits = match cls {
                    RegClass::Vec512 => 512,
                    RegClass::Vec256 => 256,
                    _ => 128,
                };
                let s = self.ensure_vec_vreg(src_v, bits, out);
                if d != s {
                    xmm_copies.push((XmmOperand::Virt(d), XmmOperand::Virt(s)));
                }
                continue;
            }
            let d = self.vreg_of(dst_p);
            let s = self.ensure_gpr_vreg(src_v, out);
            if d != s {
                copies.push((Reg::Virt(d), Reg::Virt(s)));
            }
            if let Some(d_hi) = self.val_to_vreg_hi[dst_p.index()] {
                let s_hi = self.ensure_gpr_hi_vreg(src_v, out);
                if d_hi != s_hi {
                    copies.push((Reg::Virt(d_hi), Reg::Virt(s_hi)));
                }
            }
        }
        if !copies.is_empty() {
            out.push(MInst::ParallelCopy(copies));
        }
        if !xmm_copies.is_empty() {
            out.push(MInst::ParallelCopyXmm(xmm_copies));
        }
    }

}

/// Follow renames of a materialized condition through flag-preserving
/// operations. Live flags also force constant materialization to use MOV
/// rather than XOR/OR. ISel dead-def elimination keeps any shared boolean.
pub(super) fn live_condition(insts: &[MInst], mut value: Reg) -> Option<CondCode> {
    let mut iter = insts.iter().rev();
    while let Some(inst) = iter.next() {
        match *inst {
            MInst::Mov { dst, src } | MInst::Mov32 { dst, src } => {
                if dst == value { value = src; }
            }
            MInst::MovImm { dst, .. }
            | MInst::Movsx { dst, .. }
            | MInst::Lea { dst, .. }
            | MInst::Load { dst, .. }
            | MInst::LoadSx { dst, .. } if dst != value => {}
            MInst::Store { .. } | MInst::StoreImm { .. } => {}
            MInst::SetCc { dst, cc } if dst == value => {
                // Only use producers that survive dead-vreg elimination
                // even if the boolean itself no longer needs a register.
                return match iter.next()? {
                    MInst::CmpRR { .. } | MInst::CmpRI { .. } | MInst::CmpRM { .. }
                    | MInst::CmpMI { .. } | MInst::TestRI { .. } | MInst::TestRM { .. }
                    | MInst::TestMI { .. } => Some(cc),
                    MInst::AddCarry { .. } | MInst::AddCarryImm { .. }
                    | MInst::MulWide { signed: false, .. } if cc == CondCode::B => Some(cc),
                    _ => None,
                };
            }
            _ => break,
        }
    }
    None
}
