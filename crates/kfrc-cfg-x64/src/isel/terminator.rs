use super::*;

pub(super) struct TermLowerCtx<'b> {
    pub(super) fused_cmp_val: Option<ValueId>,
    pub(super) fused_cmp_loads: &'b HashMap<ValueId, (ValueId, bool)>,
    pub(super) fused_test_and: Option<(ValueId, ValueId, i32, bool, CondCode)>,
    pub(super) suppress_trap_after_diverge_call: bool,
}

impl<'a> IselCtx<'a> {
    pub(super) fn lower_block_terminator(
        &mut self,
        bb: BlockId,
        block: &kfrc_cfg_ir::ir::BlockData,
        fallthrough: Option<BlockId>,
        tctx: TermLowerCtx<'_>,
        mut out: Vec<MInst>,
    ) -> MBlock {
        let TermLowerCtx {
            fused_cmp_val,
            fused_cmp_loads,
            fused_test_and,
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
                let mut ret_xmms = Vec::new();
                if let Some((sret_off, gprs)) = self.wide_sret_slot {
                    // Pillar 2 `WideMultiRegReturn`: load callee-local return words directly into
                    // `WIDE_RET_REGS[0..gprs]` (`rax, rdx, rcx, rsi, rdi, r8`), bypassing the
                    // normalized `Some(sret_param)` SysV `sret` return value.
                    for k in 0..usize::from(gprs) {
                        let pr = PReg::from_u8(WIDE_RET_REGS[k]);
                        out.push(MInst::Load {
                            dst: Reg::Phys(pr),
                            mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), sret_off + (k as i32) * 8),
                            bytes: 8,
                        });
                        ret_regs.push(pr);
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
            is_cold: block.is_cold,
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
