use super::*;

impl<'a> IselCtx<'a> {
    pub(super) fn lower_call_inst(&mut self, v: ValueId, rec: kfrc_cfg_ir::ir::InstRec, out: &mut Vec<MInst>) {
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
                                let vr = self.vreg_of(arg_v);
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
                        // Native x86-64 TSO atomic load lowering: `MInst::AtomicLoad` emits
                        // an aligned `mov` load while acting as a hard memory barrier in
                        // post-RA peepholes (never forwarded, cached, or merged).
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
                        // Native x86-64 TSO atomic store lowering: Relaxed/Release emit a
                        // single aligned `mov` store (TSO guarantees release ordering);
                        // SeqCst appends `mfence`. Acts as a hard compiler memory barrier.
                        let mem = self.select_mem_op(ValueId(raw_args[0]), 0);
                        let src = self.vreg_of(ValueId(raw_args[1]));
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
                self.invalidate_xmm_cache();
                let (args, xmm_used) = self.expand_call_args_abi(&raw_args, Some(&callee.abi), out);
                let has_wide_vec_arg = callee
                    .abi
                    .args
                    .iter()
                    .any(|m| matches!(m, PassMode::Vector { bytes } if *bytes > 16));
                let varargs_al = callee.abi.c_variadic.then_some(xmm_used);
                let dst = self.vreg_of(v);
                match callee.abi.ret {
                    PassMode::Vector { bytes: 16 } => {
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        out.push(MInst::CallDirect {
                            symbol: callee.symbol,
                            args,
                            ret: None,
                            ret2: None,
                            has_wide_vec_arg,
                            varargs_al,
                        });
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: 0,
                            is_f32: false,
                        });
                        out.push(MInst::MovHiFromXmm {
                            dst: Reg::Virt(hi),
                            xmm: 0,
                        });
                    }
                    PassMode::Cast(cast)
                        if cast.lanes[0].is_some_and(|l| l.is_float)
                            || cast.lanes[1].is_some_and(|l| l.is_float) =>
                    {
                        let hi_vreg = cast.lanes[1].map(|_| {
                            let hi = self.alloc_vreg();
                            self.val_to_vreg_hi[v.index()] = Some(hi);
                            hi
                        });
                        let mut gpr_ret = None;
                        let mut gpr_ret2 = None;
                        if let Some(l0) = cast.lanes[0]
                            && !l0.is_float
                        {
                            self.reg_hints.insert(dst, PReg::Rax);
                            gpr_ret = Some(Reg::Virt(dst));
                        }
                        if let Some(l1) = cast.lanes[1]
                            && !l1.is_float
                            && let Some(hi) = hi_vreg
                        {
                            if gpr_ret.is_none() {
                                self.reg_hints.insert(hi, PReg::Rax);
                                gpr_ret = Some(Reg::Virt(hi));
                            } else {
                                self.reg_hints.insert(hi, PReg::Rdx);
                                gpr_ret2 = Some(Reg::Virt(hi));
                            }
                        }
                        out.push(MInst::CallDirect {
                            symbol: callee.symbol,
                            args,
                            ret: gpr_ret,
                            ret2: gpr_ret2,
                            has_wide_vec_arg,
                            varargs_al,
                        });
                        let mut xmm_r = 0u8;
                        if let Some(l0) = cast.lanes[0]
                            && l0.is_float
                        {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(dst),
                                xmm: xmm_r,
                                is_f32: l0.bytes <= 4,
                            });
                            xmm_r += 1;
                        }
                        if let Some(l1) = cast.lanes[1]
                            && l1.is_float
                            && let Some(hi) = hi_vreg
                        {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(hi),
                                xmm: xmm_r,
                                is_f32: l1.bytes <= 4,
                            });
                        }
                    }
                    PassMode::DirectScalar(ScalarAbi {
                        is_float: true,
                        bits,
                        ..
                    }) => {
                        out.push(MInst::CallDirect {
                            symbol: callee.symbol,
                            args,
                            ret: None,
                            ret2: None,
                            has_wide_vec_arg,
                            varargs_al,
                        });
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: 0,
                            is_f32: bits == 32,
                        });
                    }
                    PassMode::ScalarPair(p) if p[0].is_float || p[1].is_float => {
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        let mut gpr_ret = None;
                        let mut gpr_ret2 = None;
                        if !p[0].is_float {
                            self.reg_hints.insert(dst, PReg::Rax);
                            gpr_ret = Some(Reg::Virt(dst));
                        }
                        if !p[1].is_float {
                            if gpr_ret.is_none() {
                                self.reg_hints.insert(hi, PReg::Rax);
                                gpr_ret = Some(Reg::Virt(hi));
                            } else {
                                self.reg_hints.insert(hi, PReg::Rdx);
                                gpr_ret2 = Some(Reg::Virt(hi));
                            }
                        }
                        out.push(MInst::CallDirect {
                            symbol: callee.symbol,
                            args,
                            ret: gpr_ret,
                            ret2: gpr_ret2,
                            has_wide_vec_arg,
                            varargs_al,
                        });
                        let mut xmm_r = 0u8;
                        if p[0].is_float {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(dst),
                                xmm: xmm_r,
                                is_f32: p[0].bits == 32,
                            });
                            xmm_r += 1;
                        }
                        if p[1].is_float {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(hi),
                                xmm: xmm_r,
                                is_f32: p[1].bits == 32,
                            });
                        }
                        let pair_tys = self.func.types.abi_pair(self.func.ty(v));
                        if !p[0].is_float {
                            self.emit_canonicalize_scalar_abi_in_place(
                                dst,
                                p[0],
                                pair_tys.map(|pt| pt[0].ty),
                                out,
                            );
                        }
                        if !p[1].is_float {
                            self.emit_canonicalize_scalar_abi_in_place(
                                hi,
                                p[1],
                                pair_tys.map(|pt| pt[1].ty),
                                out,
                            );
                        }
                    }
                    _ => {
                        self.reg_hints.insert(dst, PReg::Rax);
                        let is_pair_ret = matches!(
                            callee.abi.ret,
                            PassMode::Pair | PassMode::ScalarPair(_)
                        ) || matches!(callee.abi.ret, PassMode::Cast(c) if c.lanes[1].is_some())
                            || matches!(callee.calling_conv, CallingConv::DualChannelResult { .. })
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
                        out.push(MInst::CallDirect {
                            symbol: callee.symbol,
                            args,
                            ret: Some(Reg::Virt(dst)),
                            ret2: hi_opt.map(Reg::Virt),
                            has_wide_vec_arg,
                            varargs_al,
                        });
                        match callee.abi.ret {
                            PassMode::ScalarPair(p) => {
                                let pair_tys =
                                    self.func.types.abi_pair(self.func.ty(v));
                                self.emit_canonicalize_scalar_abi_in_place(
                                    dst,
                                    p[0],
                                    pair_tys.map(|pt| pt[0].ty),
                                    out,
                                );
                                if let Some(hi) = hi_opt {
                                    self.emit_canonicalize_scalar_abi_in_place(
                                        hi,
                                        p[1],
                                        pair_tys.map(|pt| pt[1].ty),
                                        out,
                                    );
                                }
                            }
                            PassMode::DirectScalar(s) if !s.is_float && s.bits < 64 => {
                                self.emit_canonicalize_scalar_abi_in_place(
                                    dst,
                                    s,
                                    Some(self.func.ty(v)),
                                    out,
                                );
                            }
                            _ if !is_pair_ret => {
                                self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                            }
                            _ => {}
                        }
                    }
                }
    }

    pub(super) fn lower_call_indirect_inst(&mut self, v: ValueId, rec: kfrc_cfg_ir::ir::InstRec, out: &mut Vec<MInst>) {
                self.has_calls = true;
                self.invalidate_xmm_cache();
                let slice = self.func.extra_slice(rec.a, rec.b).to_vec();
                let abi = self.func.indirect_abis.get(rec.aux as usize).cloned();
                let target = Reg::Virt(self.vreg_of(ValueId(slice[0])));
                let (args, xmm_used) = self.expand_call_args_abi(&slice[1..], abi.as_ref(), out);
                let has_wide_vec_arg = abi.as_ref().is_some_and(|a| {
                    a.args
                        .iter()
                        .any(|m| matches!(m, PassMode::Vector { bytes } if *bytes > 16))
                });
                let varargs_al = abi
                    .as_ref()
                    .and_then(|a| a.c_variadic.then_some(xmm_used));
                let dst = self.vreg_of(v);
                let ret_mode = abi.as_ref().map(|a| a.ret).unwrap_or(PassMode::Direct);
                match ret_mode {
                    PassMode::Vector { bytes: 16 } => {
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        out.push(MInst::CallIndirect {
                            target,
                            args,
                            ret: None,
                            ret2: None,
                            has_wide_vec_arg,
                            varargs_al,
                        });
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: 0,
                            is_f32: false,
                        });
                        out.push(MInst::MovHiFromXmm {
                            dst: Reg::Virt(hi),
                            xmm: 0,
                        });
                    }
                    PassMode::DirectScalar(ScalarAbi {
                        is_float: true,
                        bits,
                        ..
                    }) => {
                        out.push(MInst::CallIndirect {
                            target,
                            args,
                            ret: None,
                            ret2: None,
                            has_wide_vec_arg,
                            varargs_al,
                        });
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: 0,
                            is_f32: bits == 32,
                        });
                    }
                    PassMode::ScalarPair(p) if p[0].is_float || p[1].is_float => {
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        let mut gpr_ret = None;
                        let mut gpr_ret2 = None;
                        if !p[0].is_float {
                            self.reg_hints.insert(dst, PReg::Rax);
                            gpr_ret = Some(Reg::Virt(dst));
                        }
                        if !p[1].is_float {
                            if gpr_ret.is_none() {
                                self.reg_hints.insert(hi, PReg::Rax);
                                gpr_ret = Some(Reg::Virt(hi));
                            } else {
                                self.reg_hints.insert(hi, PReg::Rdx);
                                gpr_ret2 = Some(Reg::Virt(hi));
                            }
                        }
                        out.push(MInst::CallIndirect {
                            target,
                            args,
                            ret: gpr_ret,
                            ret2: gpr_ret2,
                            has_wide_vec_arg,
                            varargs_al,
                        });
                        let mut xmm_r = 0u8;
                        if p[0].is_float {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(dst),
                                xmm: xmm_r,
                                is_f32: p[0].bits == 32,
                            });
                            xmm_r += 1;
                        }
                        if p[1].is_float {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(hi),
                                xmm: xmm_r,
                                is_f32: p[1].bits == 32,
                            });
                        }
                        let pair_tys = self.func.types.abi_pair(self.func.ty(v));
                        if !p[0].is_float {
                            self.emit_canonicalize_scalar_abi_in_place(
                                dst,
                                p[0],
                                pair_tys.map(|pt| pt[0].ty),
                                out,
                            );
                        }
                        if !p[1].is_float {
                            self.emit_canonicalize_scalar_abi_in_place(
                                hi,
                                p[1],
                                pair_tys.map(|pt| pt[1].ty),
                                out,
                            );
                        }
                    }
                    _ => {
                        self.reg_hints.insert(dst, PReg::Rax);
                        let is_pair_ret = matches!(ret_mode, PassMode::Pair | PassMode::ScalarPair(_))
                            || matches!(ret_mode, PassMode::Cast(c) if c.lanes[1].is_some())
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
                        out.push(MInst::CallIndirect {
                            target,
                            args,
                            ret: Some(Reg::Virt(dst)),
                            ret2: hi_opt.map(Reg::Virt),
                            has_wide_vec_arg,
                            varargs_al,
                        });
                        match ret_mode {
                            PassMode::ScalarPair(p) => {
                                let pair_tys =
                                    self.func.types.abi_pair(self.func.ty(v));
                                self.emit_canonicalize_scalar_abi_in_place(
                                    dst,
                                    p[0],
                                    pair_tys.map(|pt| pt[0].ty),
                                    out,
                                );
                                if let Some(hi) = hi_opt {
                                    self.emit_canonicalize_scalar_abi_in_place(
                                        hi,
                                        p[1],
                                        pair_tys.map(|pt| pt[1].ty),
                                        out,
                                    );
                                }
                            }
                            PassMode::DirectScalar(s) if !s.is_float && s.bits < 64 => {
                                self.emit_canonicalize_scalar_abi_in_place(
                                    dst,
                                    s,
                                    Some(self.func.ty(v)),
                                    out,
                                );
                            }
                            _ if !is_pair_ret => {
                                self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                            }
                            _ => {}
                        }
                    }
                }
    }
}
