use kfrc_cfg_regalloc::RegClass;

use super::*;

impl<'a> IselCtx<'a> {
    pub(super) fn lower_call_inst(
        &mut self,
        v: ValueId,
        rec: kfrc_cfg_ir::ir::InstRec,
        out: &mut Vec<MInst>,
    ) {
        let callee = &self.func.callees[rec.aux as usize];
        let raw_args = self.func.extra_slice(rec.a, rec.b);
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
        if let Some(gprs) = callee.wide_return_gprs()
            && !raw_args.is_empty()
        {
            let dst_ptr = (!self.wide_edges.calls.contains_key(&v))
                .then(|| self.ensure_gpr_vreg(ValueId(raw_args[0]), out));
            let modes = callee.abi.args.get(1..).unwrap_or_default();
            let expanded = self.expand_call_args_abi(&raw_args[1..], modes, callee.abi.c_variadic, out);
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
                symbol: callee.symbol.clone(),
                args: expanded.gpr_args,
                stack_args: expanded.stack_args,
                ret: None,
                ret2: None,
                xmm_args: expanded.xmm_args,
                xmm_rets: Vec::new(),
                has_wide_vec_arg: expanded.has_wide_vec_arg,
                varargs_al: expanded.varargs_al,
                preserve_most: false,
                extra_rets,
            });
            let Some(dst_ptr) = dst_ptr else { return };
            for (k, rv) in ret_vregs.into_iter().enumerate() {
                out.push(MInst::store(MemOp::base_disp(Reg::Virt(dst_ptr), (k as i32) * 8), rv, 8));
            }
            if self.func.inst(v).uses > 0 {
                let rv = self.vreg_of(v);
                out.push(MInst::mov(rv, dst_ptr));
            }
            return;
        }
        self.emit_call_with_ret(
            v, CallTarget::Direct(callee.symbol.clone()), raw_args, Some(&callee.abi), callee.calling_conv, out,
        );
    }

    pub(super) fn lower_call_indirect_inst(
        &mut self,
        v: ValueId,
        rec: kfrc_cfg_ir::ir::InstRec,
        out: &mut Vec<MInst>,
    ) {
        self.has_calls = true;
        let slice = self.func.extra_slice(rec.a, rec.b);
        let abi = self.func.indirect_abis.get(rec.aux as usize);
        let target = Reg::Virt(self.ensure_gpr_vreg(ValueId(slice[0]), out));
        self.emit_call_with_ret(v, CallTarget::Indirect(target), &slice[1..], abi, CallingConv::SysV, out);
    }

    fn emit_call_with_ret(
        &mut self,
        v: ValueId,
        call_target: CallTarget,
        args: &[u32],
        abi: Option<&FunctionAbi>,
        conv: CallingConv,
        out: &mut Vec<MInst>,
    ) {
        let modes = abi.map(|a| a.args.as_slice()).unwrap_or_default();
        let expanded = self.expand_call_args_abi(args, modes, abi.is_some_and(|a| a.c_variadic), out);
        let ret_mode = abi.map(|a| a.ret).unwrap_or(PassMode::Direct);
        let mut gpr_ret: Option<Reg> = None;
        let mut gpr_ret2: Option<Reg> = None;
        let mut xmm_rets: Vec<(u8, XmmOperand)> = Vec::new();
        let mut post_xmm_to_gpr: Vec<(VReg, VReg, bool)> = Vec::new();
        let mut post_vec128_to_gpr: Vec<(VReg, VReg, VReg)> = Vec::new();
        let mut post_canon: Vec<(VReg, Option<ScalarAbi>, Option<kfrc_body::TyId>)> = Vec::new();

        match (ret_mode, abi::float_return(ret_mode)) {
            (PassMode::Vector { bytes }, _) => {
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
            (_, Some(lanes)) => {
                let lo = self.vreg_of(v);
                let hi = lanes[1].map(|_| {
                    let hi = self.alloc_vreg();
                    self.val_to_vreg_hi[v.index()] = Some(hi);
                    hi
                });
                for (i, lane) in lanes.into_iter().enumerate() {
                    let Some(lane) = lane else { continue };
                    let dst = if i == 0 { lo } else { hi.unwrap() };
                    match lane {
                        abi::ReturnLane::Rax => {
                            self.reg_hints.insert(dst, PReg::Rax);
                            gpr_ret = Some(Reg::Virt(dst));
                            if let PassMode::ScalarPair(pair) = ret_mode {
                                let ty = self.func.types.abi_pair(self.func.ty(v)).map(|p| p[i].ty);
                                post_canon.push((dst, Some(pair[i]), ty));
                            }
                        }
                        abi::ReturnLane::Xmm(reg, is_f32) => {
                            let value = if hi.is_none() && self.is_float_val(v) {
                                dst
                            } else {
                                let tmp = self.alloc_xmm_vreg(RegClass::Float);
                                post_xmm_to_gpr.push((dst, tmp, is_f32));
                                tmp
                            };
                            xmm_rets.push((reg.0, XmmOperand::Virt(value)));
                        }
                    }
                }
            }

            _ => {
                let dst = self.vreg_of(v);
                self.reg_hints.insert(dst, PReg::Rax);
                let is_pair_ret = matches!(ret_mode, PassMode::Pair | PassMode::ScalarPair(_))
                    || matches!(ret_mode, PassMode::Cast(c) if c.lanes[1].is_some())
                    || matches!(conv, CallingConv::DualChannelResult { .. })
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
                has_wide_vec_arg: expanded.has_wide_vec_arg,
                varargs_al: expanded.varargs_al,
                preserve_most: matches!(conv, CallingConv::ColdPreserveMost),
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
                has_wide_vec_arg: expanded.has_wide_vec_arg,
                varargs_al: expanded.varargs_al,
            }),
        }

        self.unpack_xmm_words(post_xmm_to_gpr, post_vec128_to_gpr, out);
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
