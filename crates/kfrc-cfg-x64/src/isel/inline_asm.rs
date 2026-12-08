use super::*;

impl<'a> IselCtx<'a> {
    fn resolve_asm_slot_offset(&self, mut v: ValueId) -> i32 {
        loop {
            let rec = self.func.inst(v);
            match rec.op {
                Opcode::Copy => v = ValueId(rec.a),
                Opcode::SlotAddr => return self.slot_offsets[rec.aux as usize],
                other => panic!(
                    "kfrc-cfg-x64: expected SlotAddr for InlineAsm slot operand, got {other:?}"
                ),
            }
        }
    }

    pub(super) fn lower_inline_asm_inst(&mut self, rec: kfrc_cfg_ir::ir::InstRec, out: &mut Vec<MInst>) {
        use crate::mir::{MAsmXmmIn, MAsmXmmOut, MInlineAsm};
        use kfrc_body::{AsmReg, AsmRegClass, AsmRegSpec, AsmTemplatePiece};
        use kfrc_cfg_ir::ir::IrAsmOperand;

        self.flush_all_vec_slots(out);
        self.has_calls = true;

        let asm = self.func.inline_asms[rec.aux as usize].clone();
        let slice = self.func.extra_slice(rec.a, rec.b).to_vec();

        #[derive(Clone, Copy)]
        enum AssignedReg {
            Gpr(PReg),
            Xmm(u8),
            None,
        }

        let mut assigned: Vec<AssignedReg> = vec![AssignedReg::None; asm.operands.len()];
        // Track occupied physical registers for inputs & outputs separately to honor early-clobber vs `lateout`.
        let mut in_gpr_mask: u16 = 0;
        let mut out_gpr_mask: u16 = 0;
        let mut in_xmm_mask: u32 = 0;
        let mut out_xmm_mask: u32 = 0;

        // Pass 1: pin all explicit register operands first.
        for (i, op) in asm.operands.iter().enumerate() {
            let (spec, is_in, is_out, is_late) = match op {
                IrAsmOperand::In { reg, .. } => (*reg, true, false, false),
                IrAsmOperand::Out { reg, late, .. } => (*reg, false, true, *late),
                IrAsmOperand::InOut { reg, late, .. } => (*reg, true, true, *late),
                IrAsmOperand::Const(_) | IrAsmOperand::SymFn(_) | IrAsmOperand::SymStatic(_) => {
                    continue;
                }
            };
            if let AsmRegSpec::Explicit(r) = spec {
                match r {
                    AsmReg::Gpr(n) => {
                        let preg = PReg::from_u8(n);
                        let bit = 1u16 << (preg as u8);
                        if is_in || (is_out && !is_late) {
                            in_gpr_mask |= bit;
                        }
                        if is_out {
                            out_gpr_mask |= bit;
                        }
                        assigned[i] = AssignedReg::Gpr(preg);
                    }
                    AsmReg::Xmm(n) | AsmReg::Ymm(n) | AsmReg::Zmm(n) => {
                        let bit = 1u32 << (n & 31);
                        if is_in || (is_out && !is_late) {
                            in_xmm_mask |= bit;
                        }
                        if is_out {
                            out_xmm_mask |= bit;
                        }
                        assigned[i] = AssignedReg::Xmm(n);
                    }
                    AsmReg::OtherClobber => {}
                }
            }
        }

        // Candidate GPRs for `reg` / `reg_byte`: exclude Rsp, Rbp, R11 (scratch), and Rbx
        // (LLVM reserves Rbx on x86-64; e.g. `core::arch::__cpuid_count` assumes `{0:r} != rbx`!).
        const REG_CANDS: &[PReg] = &[
            PReg::Rax,
            PReg::Rcx,
            PReg::Rdx,
            PReg::Rsi,
            PReg::Rdi,
            PReg::R8,
            PReg::R9,
            PReg::R10,
            PReg::R12,
            PReg::R13,
            PReg::R14,
            PReg::R15,
        ];
        const REG_ABCD_CANDS: &[PReg] = &[PReg::Rax, PReg::Rcx, PReg::Rdx, PReg::Rbx];

        // Pass 2: assign class-constrained operands (In/InOut & early-clobber Out first, then lateout).
        for pass_late in [false, true] {
            for (i, op) in asm.operands.iter().enumerate() {
                if !matches!(assigned[i], AssignedReg::None) {
                    continue;
                }
                let (spec, is_in, is_out, is_late) = match op {
                    IrAsmOperand::In { reg, .. } => (*reg, true, false, false),
                    IrAsmOperand::Out { reg, late, .. } => (*reg, false, true, *late),
                    IrAsmOperand::InOut { reg, late, .. } => (*reg, true, true, *late),
                    _ => continue,
                };
                if is_late != pass_late {
                    continue;
                }
                let AsmRegSpec::Class(cls) = spec else {
                    continue;
                };
                match cls {
                    AsmRegClass::Reg | AsmRegClass::RegByte | AsmRegClass::RegAbcd => {
                        let cands = if cls == AsmRegClass::RegAbcd {
                            REG_ABCD_CANDS
                        } else {
                            REG_CANDS
                        };
                        let busy = if is_late && !is_in {
                            // Prefer a completely free register; fall back to sharing an input reg.
                            let both = in_gpr_mask | out_gpr_mask;
                            if cands.iter().any(|&p| (both & (1 << (p as u8))) == 0) {
                                both
                            } else {
                                out_gpr_mask
                            }
                        } else if is_out {
                            in_gpr_mask | out_gpr_mask
                        } else {
                            // Input cannot collide with another input or any early-clobber output
                            // (early-clobber outputs already set their bit in `in_gpr_mask`).
                            in_gpr_mask
                        };
                        let chosen = cands
                            .iter()
                            .copied()
                            .find(|&p| (busy & (1 << (p as u8))) == 0)
                            .unwrap_or_else(|| {
                                panic!("kfrc-cfg-x64: ran out of GPRs for InlineAsm class {cls:?}")
                            });
                        let bit = 1u16 << (chosen as u8);
                        if is_in || (is_out && !is_late) {
                            in_gpr_mask |= bit;
                        }
                        if is_out {
                            out_gpr_mask |= bit;
                        }
                        assigned[i] = AssignedReg::Gpr(chosen);
                    }
                    AsmRegClass::XmmReg | AsmRegClass::YmmReg | AsmRegClass::ZmmReg => {
                        let busy = if is_late && !is_in {
                            let both = in_xmm_mask | out_xmm_mask;
                            if (0u8..16).any(|x| (both & (1 << x)) == 0) {
                                both
                            } else {
                                out_xmm_mask
                            }
                        } else if is_out {
                            in_xmm_mask | out_xmm_mask
                        } else {
                            in_xmm_mask
                        };
                        let chosen = (0u8..16)
                            .find(|&x| (busy & (1 << x)) == 0)
                            .expect("kfrc-cfg-x64: ran out of XMM registers for InlineAsm");
                        let bit = 1u32 << chosen;
                        if is_in || (is_out && !is_late) {
                            in_xmm_mask |= bit;
                        }
                        if is_out {
                            out_xmm_mask |= bit;
                        }
                        assigned[i] = AssignedReg::Xmm(chosen);
                    }
                }
            }
        }

        // Pass 3: collect concrete input/output moves & clobber mask.
        let mut in_gprs: Vec<(PReg, Reg)> = Vec::new();
        let mut in_xmms: Vec<MAsmXmmIn> = Vec::new();
        let mut out_gprs: Vec<(PReg, i32, u8)> = Vec::new();
        let mut out_xmms: Vec<MAsmXmmOut> = Vec::new();
        let mut clobber_mask: u16 = in_gpr_mask | out_gpr_mask;
        let mut xmm_clobber_mask: u16 = ((in_xmm_mask | out_xmm_mask) & 0xFFFF) as u16;
        if asm.options.clobber_abi_c {
            clobber_mask |= PReg::CALLER_SAVED_MASK;
            xmm_clobber_mask = 0xFFFF;
        }

        for (i, op) in asm.operands.iter().enumerate() {
            match op {
                IrAsmOperand::In {
                    extra_idx,
                    bytes,
                    is_slot,
                    ..
                } => {
                    let v_id = ValueId(slice[*extra_idx as usize]);
                    match assigned[i] {
                        AssignedReg::Gpr(preg) => {
                            let vr = self.ensure_gpr_vreg(v_id, out);
                            self.reg_hints.entry(vr).or_insert(preg);
                            in_gprs.push((preg, Reg::Virt(vr)));
                        }
                        AssignedReg::Xmm(xmm) => {
                            if *is_slot {
                                let off = self.resolve_asm_slot_offset(v_id);
                                in_xmms.push(MAsmXmmIn::FromSlot {
                                    xmm,
                                    slot_offset: off,
                                    bytes: *bytes,
                                });
                            } else if self.is_float_val(v_id) {
                                let fv = self.vreg_of(v_id);
                                in_xmms.push(MAsmXmmIn::FromXmm {
                                    xmm,
                                    src: XmmOperand::Virt(fv),
                                });
                            } else if let Some(xv) = self.val_to_vec128_vreg[v_id.index()] {
                                in_xmms.push(MAsmXmmIn::FromXmm {
                                    xmm,
                                    src: XmmOperand::Virt(xv),
                                });
                            } else {
                                let vr = self.ensure_gpr_vreg(v_id, out);
                                in_xmms.push(MAsmXmmIn::FromGpr {
                                    xmm,
                                    src: Reg::Virt(vr),
                                    is_f32: *bytes == 4,
                                });
                            }
                        }
                        AssignedReg::None => {}
                    }
                }
                IrAsmOperand::Out {
                    extra_idx, bytes, ..
                } => {
                    if let Some(oi) = extra_idx {
                        let off = self.resolve_asm_slot_offset(ValueId(slice[*oi as usize]));
                        match assigned[i] {
                            AssignedReg::Gpr(preg) => {
                                out_gprs.push((preg, off, (*bytes).clamp(1, 8)));
                            }
                            AssignedReg::Xmm(xmm) => {
                                out_xmms.push(MAsmXmmOut {
                                    xmm,
                                    slot_offset: off,
                                    bytes: *bytes,
                                    is_f32: *bytes == 4,
                                });
                            }
                            AssignedReg::None => {}
                        }
                    }
                }
                IrAsmOperand::InOut {
                    in_extra_idx,
                    in_bytes,
                    in_is_slot,
                    out_extra_idx,
                    out_bytes,
                    ..
                } => {
                    let in_v = ValueId(slice[*in_extra_idx as usize]);
                    match assigned[i] {
                        AssignedReg::Gpr(preg) => {
                            let vr = self.ensure_gpr_vreg(in_v, out);
                            self.reg_hints.entry(vr).or_insert(preg);
                            in_gprs.push((preg, Reg::Virt(vr)));
                            if let Some(oi) = out_extra_idx {
                                let off = self.resolve_asm_slot_offset(ValueId(slice[*oi as usize]));
                                out_gprs.push((preg, off, (*out_bytes).clamp(1, 8)));
                            }
                        }
                        AssignedReg::Xmm(xmm) => {
                            if *in_is_slot {
                                let off = self.resolve_asm_slot_offset(in_v);
                                in_xmms.push(MAsmXmmIn::FromSlot {
                                    xmm,
                                    slot_offset: off,
                                    bytes: *in_bytes,
                                });
                            } else if self.is_float_val(in_v) {
                                let fv = self.vreg_of(in_v);
                                in_xmms.push(MAsmXmmIn::FromXmm {
                                    xmm,
                                    src: XmmOperand::Virt(fv),
                                });
                            } else if let Some(xv) = self.val_to_vec128_vreg[in_v.index()] {
                                in_xmms.push(MAsmXmmIn::FromXmm {
                                    xmm,
                                    src: XmmOperand::Virt(xv),
                                });
                            } else {
                                let vr = self.ensure_gpr_vreg(in_v, out);
                                in_xmms.push(MAsmXmmIn::FromGpr {
                                    xmm,
                                    src: Reg::Virt(vr),
                                    is_f32: *in_bytes == 4,
                                });
                            }
                            if let Some(oi) = out_extra_idx {
                                let off = self.resolve_asm_slot_offset(ValueId(slice[*oi as usize]));
                                out_xmms.push(MAsmXmmOut {
                                    xmm,
                                    slot_offset: off,
                                    bytes: *out_bytes,
                                    is_f32: *out_bytes == 4,
                                });
                            }
                        }
                        AssignedReg::None => {}
                    }
                }
                IrAsmOperand::Const(_) | IrAsmOperand::SymFn(_) | IrAsmOperand::SymStatic(_) => {}
            }
        }

        // Pass 4: render template string with concrete physical registers & Rust modifiers.
        let att = asm.options.att_syntax;
        let mut rendered = String::new();
        for piece in &asm.template {
            match piece {
                AsmTemplatePiece::Str(s) => rendered.push_str(s),
                AsmTemplatePiece::Placeholder {
                    operand_idx,
                    modifier,
                } => {
                    let idx = *operand_idx as usize;
                    match &asm.operands[idx] {
                        IrAsmOperand::Const(s)
                        | IrAsmOperand::SymFn(s)
                        | IrAsmOperand::SymStatic(s) => {
                            rendered.push_str(s);
                        }
                        op => {
                            let default_bytes = match op {
                                IrAsmOperand::In { bytes, .. } => *bytes,
                                IrAsmOperand::Out { bytes, .. } => *bytes,
                                IrAsmOperand::InOut { in_bytes, .. } => *in_bytes,
                                _ => 8,
                            };
                            match assigned[idx] {
                                AssignedReg::Gpr(preg) => {
                                    rendered.push_str(&format_x86_gpr(
                                        preg,
                                        default_bytes,
                                        *modifier,
                                        att,
                                    ));
                                }
                                AssignedReg::Xmm(xmm) => {
                                    rendered.push_str(&format_x86_xmm(
                                        xmm,
                                        default_bytes,
                                        *modifier,
                                        att,
                                    ));
                                }
                                AssignedReg::None => {}
                            }
                        }
                    }
                }
            }
        }

        out.push(MInst::InlineAsmRendered(Box::new(MInlineAsm {
            rendered,
            att_syntax: att,
            preserves_flags: asm.options.preserves_flags,
            in_gprs,
            in_xmms,
            out_gprs,
            out_xmms,
            clobber_mask,
            xmm_clobber_mask,
        })));
    }
}

fn format_x86_gpr(preg: PReg, default_bytes: u8, modifier: Option<char>, att: bool) -> String {
    let idx = preg as usize;
    let m = modifier.unwrap_or(match default_bytes {
        1 => 'l',
        2 => 'x',
        4 => 'e',
        _ => 'r',
    });
    const R64: [&str; 16] = [
        "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12",
        "r13", "r14", "r15",
    ];
    const R32: [&str; 16] = [
        "eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi", "r8d", "r9d", "r10d", "r11d",
        "r12d", "r13d", "r14d", "r15d",
    ];
    const R16: [&str; 16] = [
        "ax", "cx", "dx", "bx", "sp", "bp", "si", "di", "r8w", "r9w", "r10w", "r11w", "r12w",
        "r13w", "r14w", "r15w",
    ];
    const R8L: [&str; 16] = [
        "al", "cl", "dl", "bl", "spl", "bpl", "sil", "dil", "r8b", "r9b", "r10b", "r11b", "r12b",
        "r13b", "r14b", "r15b",
    ];
    const R8H: [&str; 4] = ["ah", "ch", "dh", "bh"];
    let name = match m {
        'r' => R64[idx],
        'e' => R32[idx],
        'x' => R16[idx],
        'l' => R8L[idx],
        'h' if idx < 4 => R8H[idx],
        _ => R64[idx],
    };
    if att {
        format!("%{name}")
    } else {
        name.to_owned()
    }
}

fn format_x86_xmm(xmm: u8, default_bytes: u8, modifier: Option<char>, att: bool) -> String {
    let prefix = match modifier {
        Some('x') => "xmm",
        Some('y') => "ymm",
        Some('z') => "zmm",
        _ => match default_bytes {
            32 => "ymm",
            64 => "zmm",
            _ => "xmm",
        },
    };
    if att {
        format!("%{prefix}{xmm}")
    } else {
        format!("{prefix}{xmm}")
    }
}
