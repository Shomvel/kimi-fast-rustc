use kfrc_cfg_regalloc::RegClass;

use super::*;

impl<'a> IselCtx<'a> {
    pub(super) fn lower_call_inst(
        &mut self,
        v: ValueId,
        rec: kfrc_cfg_ir::ir::InstRec,
        out: &mut Vec<MInst>,
    ) {
        let callee = self.func.callees[rec.aux as usize].clone();
        let raw_args = self.func.extra_slice(rec.a, rec.b).to_vec();
        if let Some(desc_str) = callee.symbol.strip_prefix(crate::asm::X86_ASM_PREFIX)
            && let Some(desc) = crate::asm::parse(desc_str)
        {
            if desc.stack {
                self.has_calls = true;
            }
            let mut inputs: Vec<(PReg, Reg)> = Vec::new();
            let mut sym_names: Vec<Option<String>> = vec![None; desc.args.len()];
            for (ai, &arg_spec) in desc.args.iter().enumerate() {
                let Some(&arg_raw) = raw_args.get(ai) else {
                    continue;
                };
                let arg_v = ValueId(arg_raw);
                match arg_spec {
                    crate::asm::AsmArg::Gpr { reg, .. } => {
                        let vr = self.ensure_gpr_vreg(arg_v, out);
                        inputs.push((reg, Reg::Virt(vr)));
                    }
                    crate::asm::AsmArg::Sym => {
                        let mut cur = arg_v;
                        for _ in 0..8 {
                            let arec = self.func.inst(cur);
                            match arec.op {
                                Opcode::SymbolAddr => {
                                    sym_names[ai] =
                                        Some(self.func.symbols[arec.aux as usize].clone());
                                    break;
                                }
                                Opcode::Const => {
                                    if let ConstData::SymbolAddress { symbol, .. } =
                                        self.func.consts[arec.aux as usize]
                                    {
                                        sym_names[ai] =
                                            Some(self.func.symbols[symbol.index()].clone());
                                    }
                                    break;
                                }
                                Opcode::Copy | Opcode::Cast => {
                                    cur = ValueId(arec.a);
                                }
                                _ => break,
                            }
                        }
                    }
                }
            }
            let mut outputs: Vec<(Reg, PReg)> = Vec::new();
            if let Some(r0) = desc.rets.first() {
                let vr = self.vreg_of(v);
                outputs.push((Reg::Virt(vr), r0.reg));
            }
            if let Some(r1) = desc.rets.get(1)
                && let Some(hi) = self.val_to_vreg_hi[v.index()]
            {
                outputs.push((Reg::Virt(hi), r1.reg));
            }
            let mut relocs = Vec::with_capacity(desc.relocs.len());
            for r in &desc.relocs {
                if let Some(sym) = sym_names.get(r.arg).and_then(|s| s.clone()) {
                    relocs.push((r.offset, r.kind, sym, r.addend));
                }
            }
            out.push(MInst::InlineAsm {
                code: desc.code,
                inputs,
                outputs,
                clobbers: desc.clobbers,
                xmm_clobber_mask: desc.xmm_clobber_mask,
                relocs,
                align: desc.align,
            });
            return;
        }
        match callee.atomic_kind {
            Some(kfrc_cfg_ir::ir::AtomicCallKind::Fence) => {
                out.push(MInst::MFence);
                return;
            }
            Some(kfrc_cfg_ir::ir::AtomicCallKind::Load { bytes, signed })
                if raw_args.len() == 1 =>
            {
                let dst = self.vreg_of(v);
                let mem = self.select_mem_op(ValueId(raw_args[0]), 0);
                out.push(MInst::AtomicLoad {
                    dst: Reg::Virt(dst),
                    mem,
                    bytes,
                });
                if signed && bytes < 8 {
                    self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                }
                return;
            }
            Some(kfrc_cfg_ir::ir::AtomicCallKind::Store { bytes, seq_cst })
                if raw_args.len() == 2 =>
            {
                let mem = self.select_mem_op(ValueId(raw_args[0]), 0);
                let src = self.ensure_gpr_vreg(ValueId(raw_args[1]), out);
                out.push(MInst::AtomicStore {
                    mem,
                    src: Reg::Virt(src),
                    bytes,
                    seq_cst,
                });
                return;
            }
            _ => {}
        }
        self.has_calls = true;
        // Pillar 2 `WideMultiRegReturn`: when calling an internal 24..=48B `sret` callee with
        // `WideMultiRegReturn { gprs, xmms: 0 }` (either raw `PassMode::Indirect` or normalized
        // `PassMode::Direct`), omit `raw_args[0]` (`sret` ptr) from outgoing ABI regs, receive
        // `WIDE_RET_REGS[0..gprs]`, and store directly into `[dst_ptr + 8*k]`.
        if let CallingConv::WideMultiRegReturn { gprs, xmms: 0 } = callee.calling_conv
            && (3..=6).contains(&gprs)
            && matches!(callee.abi.ret, PassMode::Indirect | PassMode::Direct)
            && !raw_args.is_empty()
        {
            let dst_ptr = (!self.wide_edges.calls.contains_key(&v))
                .then(|| self.ensure_gpr_vreg(ValueId(raw_args[0]), out));
            let sub_abi = FunctionAbi {
                args: callee.abi.args.iter().skip(1).copied().collect(),
                ret: PassMode::Ignore,
                c_variadic: callee.abi.c_variadic,
            };
            let expanded = self.expand_call_args_abi(&raw_args[1..], Some(&sub_abi), out);
            let has_wide_vec_arg = sub_abi
                .args
                .iter()
                .any(|m| matches!(m, PassMode::Vector { bytes } if *bytes > 16));
            let varargs_al = sub_abi.c_variadic.then_some(expanded.xmm_used);
            let mut extra_rets: Vec<(PReg, Reg)> = Vec::with_capacity(usize::from(gprs));
            let mut ret_vregs: Vec<VReg> = Vec::with_capacity(usize::from(gprs));
            for k in 0..usize::from(gprs) {
                let pr = PReg::from_u8(WIDE_RET_REGS[k]);
                let vr = match self.wide_edges.calls.get(&v) {
                    Some(regs) => regs[k],
                    None => self.alloc_vreg(),
                };
                self.reg_hints.insert(vr, pr);
                extra_rets.push((pr, Reg::Virt(vr)));
                ret_vregs.push(vr);
            }
            out.push(MInst::CallDirect {
                symbol: callee.symbol,
                args: expanded.gpr_args,
                stack_args: expanded.stack_args,
                ret: None,
                ret2: None,
                xmm_args: expanded.xmm_args,
                xmm_rets: Vec::new(),
                has_wide_vec_arg,
                varargs_al,
                preserve_most: false,
                extra_rets,
            });
            let Some(dst_ptr) = dst_ptr else { return };
            for (k, rv) in ret_vregs.into_iter().enumerate() {
                out.push(MInst::Store {
                    mem: MemOp::base_disp(Reg::Virt(dst_ptr), (k as i32) * 8),
                    src: Reg::Virt(rv),
                    bytes: 8,
                });
            }
            if self.func.inst(v).uses > 0 {
                let rv = self.vreg_of(v);
                out.push(MInst::Mov {
                    dst: Reg::Virt(rv),
                    src: Reg::Virt(dst_ptr),
                });
            }
            return;
        }
        let expanded = self.expand_call_args_abi(&raw_args, Some(&callee.abi), out);
        let has_wide_vec_arg = callee
            .abi
            .args
            .iter()
            .any(|m| matches!(m, PassMode::Vector { bytes } if *bytes > 16));
        let varargs_al = callee.abi.c_variadic.then_some(expanded.xmm_used);
        let is_dual_channel = matches!(callee.calling_conv, CallingConv::DualChannelResult { .. });
        let preserve_most = matches!(callee.calling_conv, CallingConv::ColdPreserveMost);
        self.emit_call_with_ret(
            v,
            CallTarget::Direct(callee.symbol),
            expanded,
            callee.abi.ret,
            is_dual_channel,
            preserve_most,
            has_wide_vec_arg,
            varargs_al,
            out,
        );
    }

    pub(super) fn lower_call_indirect_inst(
        &mut self,
        v: ValueId,
        rec: kfrc_cfg_ir::ir::InstRec,
        out: &mut Vec<MInst>,
    ) {
        self.has_calls = true;
        let slice = self.func.extra_slice(rec.a, rec.b).to_vec();
        let abi = self.func.indirect_abis.get(rec.aux as usize).cloned();
        let target = Reg::Virt(self.ensure_gpr_vreg(ValueId(slice[0]), out));
        let expanded = self.expand_call_args_abi(&slice[1..], abi.as_ref(), out);
        let has_wide_vec_arg = abi.as_ref().is_some_and(|a| {
            a.args
                .iter()
                .any(|m| matches!(m, PassMode::Vector { bytes } if *bytes > 16))
        });
        let varargs_al = abi
            .as_ref()
            .and_then(|a| a.c_variadic.then_some(expanded.xmm_used));
        let ret_mode = abi.as_ref().map(|a| a.ret).unwrap_or(PassMode::Direct);
        self.emit_call_with_ret(
            v,
            CallTarget::Indirect(target),
            expanded,
            ret_mode,
            false,
            false,
            has_wide_vec_arg,
            varargs_al,
            out,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_call_with_ret(
        &mut self,
        v: ValueId,
        call_target: CallTarget,
        expanded: super::abi::ExpandedCallArgs,
        ret_mode: PassMode,
        is_dual_channel: bool,
        preserve_most: bool,
        has_wide_vec_arg: bool,
        varargs_al: Option<u8>,
        out: &mut Vec<MInst>,
    ) {
        let mut gpr_ret: Option<Reg> = None;
        let mut gpr_ret2: Option<Reg> = None;
        let mut xmm_rets: Vec<(u8, XmmOperand)> = Vec::new();
        let mut post_xmm_to_gpr: Vec<(VReg, VReg, bool)> = Vec::new();
        let mut post_vec128_to_gpr: Vec<(VReg, VReg, VReg)> = Vec::new();
        let mut post_canon: Vec<(VReg, Option<ScalarAbi>, Option<kfrc_body::TyId>)> = Vec::new();

        match ret_mode {
            PassMode::Vector { bytes } => {
                if self.vec_class_of_ty(self.func.ty(v)).is_some() || bytes != 16 {
                    let dst_x = self.vreg_of(v);
                    xmm_rets.push((0, XmmOperand::Virt(dst_x)));
                } else {
                    // Legacy non-`TypeShape::Simd` 16B return passed via `Vector { bytes: 16 }`.
                    let lo = self.vreg_of(v);
                    let hi = self.alloc_vreg();
                    self.val_to_vreg_hi[v.index()] = Some(hi);
                    let tmp_x = self.alloc_xmm_vreg(RegClass::Vec128);
                    xmm_rets.push((0, XmmOperand::Virt(tmp_x)));
                    post_vec128_to_gpr.push((lo, hi, tmp_x));
                }
            }
            PassMode::DirectScalar(ScalarAbi {
                is_float: true,
                bits,
                ..
            }) => {
                if self.is_float_val(v) {
                    let dst_f = self.vreg_of(v);
                    xmm_rets.push((0, XmmOperand::Virt(dst_f)));
                } else {
                    // Transparent GPR wrapper (e.g. `struct Meters(f64)`).
                    let dst_g = self.vreg_of(v);
                    let tmp_f = self.alloc_xmm_vreg(RegClass::Float);
                    xmm_rets.push((0, XmmOperand::Virt(tmp_f)));
                    post_xmm_to_gpr.push((dst_g, tmp_f, bits == 32));
                }
            }
            PassMode::Cast(cast)
                if cast.lanes[0].is_some_and(|l| l.is_float)
                    || cast.lanes[1].is_some_and(|l| l.is_float) =>
            {
                let dst = self.vreg_of(v);
                let hi_vreg = cast.lanes[1].map(|_| {
                    let hi = self.alloc_vreg();
                    self.val_to_vreg_hi[v.index()] = Some(hi);
                    hi
                });
                let mut xmm_r = 0u8;
                if let Some(l0) = cast.lanes[0] {
                    if l0.is_float {
                        if cast.lanes[1].is_none() && self.is_float_val(v) {
                            xmm_rets.push((xmm_r, XmmOperand::Virt(dst)));
                        } else {
                            let tmp_f = self.alloc_xmm_vreg(RegClass::Float);
                            xmm_rets.push((xmm_r, XmmOperand::Virt(tmp_f)));
                            post_xmm_to_gpr.push((dst, tmp_f, l0.bytes <= 4));
                        }
                        xmm_r += 1;
                    } else {
                        self.reg_hints.insert(dst, PReg::Rax);
                        gpr_ret = Some(Reg::Virt(dst));
                    }
                }
                if let Some(l1) = cast.lanes[1]
                    && let Some(hi) = hi_vreg
                {
                    if l1.is_float {
                        let tmp_f = self.alloc_xmm_vreg(RegClass::Float);
                        xmm_rets.push((xmm_r, XmmOperand::Virt(tmp_f)));
                        post_xmm_to_gpr.push((hi, tmp_f, l1.bytes <= 4));
                    } else if gpr_ret.is_none() {
                        self.reg_hints.insert(hi, PReg::Rax);
                        gpr_ret = Some(Reg::Virt(hi));
                    } else {
                        self.reg_hints.insert(hi, PReg::Rdx);
                        gpr_ret2 = Some(Reg::Virt(hi));
                    }
                }
            }
            PassMode::ScalarPair(p) if p[0].is_float || p[1].is_float => {
                let dst = self.vreg_of(v);
                let hi = self.alloc_vreg();
                self.val_to_vreg_hi[v.index()] = Some(hi);
                let mut xmm_r = 0u8;
                if p[0].is_float {
                    let tmp_f = self.alloc_xmm_vreg(RegClass::Float);
                    xmm_rets.push((xmm_r, XmmOperand::Virt(tmp_f)));
                    post_xmm_to_gpr.push((dst, tmp_f, p[0].bits == 32));
                    xmm_r += 1;
                } else {
                    self.reg_hints.insert(dst, PReg::Rax);
                    gpr_ret = Some(Reg::Virt(dst));
                }
                if p[1].is_float {
                    let tmp_f = self.alloc_xmm_vreg(RegClass::Float);
                    xmm_rets.push((xmm_r, XmmOperand::Virt(tmp_f)));
                    post_xmm_to_gpr.push((hi, tmp_f, p[1].bits == 32));
                } else if gpr_ret.is_none() {
                    self.reg_hints.insert(hi, PReg::Rax);
                    gpr_ret = Some(Reg::Virt(hi));
                } else {
                    self.reg_hints.insert(hi, PReg::Rdx);
                    gpr_ret2 = Some(Reg::Virt(hi));
                }
                let pair_tys = self.func.types.abi_pair(self.func.ty(v));
                if !p[0].is_float {
                    post_canon.push((dst, Some(p[0]), pair_tys.map(|pt| pt[0].ty)));
                }
                if !p[1].is_float {
                    post_canon.push((hi, Some(p[1]), pair_tys.map(|pt| pt[1].ty)));
                }
            }
            _ => {
                let dst = self.vreg_of(v);
                self.reg_hints.insert(dst, PReg::Rax);
                let is_pair_ret = matches!(ret_mode, PassMode::Pair | PassMode::ScalarPair(_))
                    || matches!(ret_mode, PassMode::Cast(c) if c.lanes[1].is_some())
                    || is_dual_channel
                    || self
                        .func
                        .types
                        .size_align(self.func.ty(v))
                        .is_some_and(|sa| sa.size > 8 && sa.size <= 16);
                let hi_opt = if is_pair_ret {
                    let hi = self.alloc_vreg();
                    self.val_to_vreg_hi[v.index()] = Some(hi);
                    self.reg_hints.insert(hi, PReg::Rdx);
                    Some(hi)
                } else {
                    None
                };
                gpr_ret = Some(Reg::Virt(dst));
                gpr_ret2 = hi_opt.map(Reg::Virt);
                match ret_mode {
                    PassMode::ScalarPair(p) => {
                        let pair_tys = self.func.types.abi_pair(self.func.ty(v));
                        post_canon.push((dst, Some(p[0]), pair_tys.map(|pt| pt[0].ty)));
                        if let Some(hi) = hi_opt {
                            post_canon.push((hi, Some(p[1]), pair_tys.map(|pt| pt[1].ty)));
                        }
                    }
                    PassMode::DirectScalar(s) if !s.is_float && s.bits < 64 => {
                        post_canon.push((dst, Some(s), Some(self.func.ty(v))));
                    }
                    _ if !is_pair_ret => {
                        post_canon.push((dst, None, Some(self.func.ty(v))));
                    }
                    _ => {}
                }
            }
        }

        match call_target {
            CallTarget::Direct(symbol) => out.push(MInst::CallDirect {
                symbol,
                args: expanded.gpr_args,
                stack_args: expanded.stack_args,
                ret: gpr_ret,
                ret2: gpr_ret2,
                xmm_args: expanded.xmm_args,
                xmm_rets,
                has_wide_vec_arg,
                varargs_al,
                preserve_most,
                extra_rets: Vec::new(),
            }),
            CallTarget::Indirect(target) => out.push(MInst::CallIndirect {
                target,
                args: expanded.gpr_args,
                stack_args: expanded.stack_args,
                ret: gpr_ret,
                ret2: gpr_ret2,
                xmm_args: expanded.xmm_args,
                xmm_rets,
                has_wide_vec_arg,
                varargs_al,
            }),
        }

        for (dst_g, tmp_f, is_f32) in post_xmm_to_gpr {
            out.push(MInst::MovFromXmm {
                dst: Reg::Virt(dst_g),
                xmm: XmmOperand::Virt(tmp_f),
                is_f32,
            });
        }
        for (lo, hi, tmp_x) in post_vec128_to_gpr {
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
        for (reg, scalar_opt, ty_opt) in post_canon {
            if let Some(scalar) = scalar_opt {
                self.emit_canonicalize_scalar_abi_in_place(reg, scalar, ty_opt, out);
            } else if let Some(ty) = ty_opt {
                self.emit_canonicalize_narrow_in_place(reg, ty, out);
            }
        }
    }
}

enum CallTarget {
    Direct(String),
    Indirect(Reg),
}
