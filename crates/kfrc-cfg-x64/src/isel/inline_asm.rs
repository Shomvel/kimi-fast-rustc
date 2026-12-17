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
        // Explicit operands and class operands reserve registers in the same
        // two sets, with late outputs allowed to share input registers.
        #[derive(Default)]
        struct Occupied {
            inputs: u32,
            outputs: u32,
        }
        impl Occupied {
            fn reserve(&mut self, n: u8, input: bool, output: bool, late: bool) {
                let bit = 1u32 << (n & 31);
                if input || (output && !late) {
                    self.inputs |= bit;
                }
                if output {
                    self.outputs |= bit;
                }
            }

            fn choose(
                &self,
                mut candidates: impl Iterator<Item = u8> + Clone,
                input: bool,
                output: bool,
                late: bool,
            ) -> Option<u8> {
                let busy = self.inputs | if output { self.outputs } else { 0 };
                let first = candidates.clone().find(|n| busy & (1 << n) == 0);
                if first.is_none() && late && !input {
                    candidates.find(|n| self.outputs & (1 << n) == 0)
                } else {
                    first
                }
            }
        }
        let mut gpr = Occupied::default();
        let mut xmm = Occupied::default();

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

        // Pin explicit operands first, then assign early and late classes.
        for pass in [None, Some(false), Some(true)] {
            for (i, op) in asm.operands.iter().enumerate() {
                let (spec, input, output, late) = match op {
                    IrAsmOperand::In { reg, .. } => (*reg, true, false, false),
                    IrAsmOperand::Out { reg, late, .. } => (*reg, false, true, *late),
                    IrAsmOperand::InOut { reg, late, .. } => (*reg, true, true, *late),
                    _ => continue,
                };
                let selected = match spec {
                    AsmRegSpec::Explicit(r) if pass.is_none() => match r {
                        AsmReg::Gpr(n) => AssignedReg::Gpr(PReg::from_u8(n)),
                        AsmReg::Xmm(n) | AsmReg::Ymm(n) | AsmReg::Zmm(n) => AssignedReg::Xmm(n),
                        AsmReg::OtherClobber => continue,
                    },
                    AsmRegSpec::Class(cls) if pass == Some(late) => match cls {
                        AsmRegClass::Reg | AsmRegClass::RegByte | AsmRegClass::RegAbcd => {
                            let regs = if cls == AsmRegClass::RegAbcd { REG_ABCD_CANDS } else { REG_CANDS };
                            let n = gpr.choose(regs.iter().map(|&p| p as u8), input, output, late)
                                .unwrap_or_else(|| {
                                    panic!("kfrc-cfg-x64: ran out of GPRs for InlineAsm class {cls:?}")
                                });
                            AssignedReg::Gpr(PReg::from_u8(n))
                        }
                        AsmRegClass::XmmReg | AsmRegClass::YmmReg | AsmRegClass::ZmmReg => {
                            let n = xmm.choose(0..16, input, output, late)
                                .expect("kfrc-cfg-x64: ran out of XMM registers for InlineAsm");
                            AssignedReg::Xmm(n)
                        }
                    },
                    _ => continue,
                };
                match selected {
                    AssignedReg::Gpr(p) => gpr.reserve(p as u8, input, output, late),
                    AssignedReg::Xmm(n) => xmm.reserve(n, input, output, late),
                    AssignedReg::None => unreachable!(),
                }
                assigned[i] = selected;
            }
        }

        // Pass 3: collect concrete input/output moves & clobber mask.
        let mut in_gprs: Vec<(PReg, Reg)> = Vec::new();
        let mut in_xmms: Vec<MAsmXmmIn> = Vec::new();
        let mut out_gprs: Vec<(PReg, i32, u8)> = Vec::new();
        let mut out_xmms: Vec<MAsmXmmOut> = Vec::new();
        let mut clobber_mask = (gpr.inputs | gpr.outputs) as u16;
        let mut xmm_clobber_mask = (xmm.inputs | xmm.outputs) as u16;
        if asm.options.clobber_abi_c {
            clobber_mask |= PReg::CALLER_SAVED_MASK;
            xmm_clobber_mask = 0xFFFF;
        }

        for (i, op) in asm.operands.iter().enumerate() {
            let (input, output) = match *op {
                IrAsmOperand::In { extra_idx, bytes, is_slot, .. } => {
                    (Some((extra_idx, bytes, is_slot)), None)
                }
                IrAsmOperand::Out { extra_idx, bytes, .. } => (None, extra_idx.map(|idx| (idx, bytes))),
                IrAsmOperand::InOut {
                    in_extra_idx, in_bytes, in_is_slot, out_extra_idx, out_bytes, ..
                } => (
                    Some((in_extra_idx, in_bytes, in_is_slot)),
                    out_extra_idx.map(|idx| (idx, out_bytes)),
                ),
                _ => continue,
            };
            if let Some((idx, bytes, is_slot)) = input {
                let v = ValueId(slice[idx as usize]);
                match assigned[i] {
                    AssignedReg::Gpr(preg) => {
                        let vr = self.ensure_gpr_vreg(v, out);
                        self.reg_hints.entry(vr).or_insert(preg);
                        in_gprs.push((preg, Reg::Virt(vr)));
                    }
                    AssignedReg::Xmm(xmm) => in_xmms.push(if is_slot {
                        MAsmXmmIn::FromSlot {
                            xmm,
                            slot_offset: self.resolve_asm_slot_offset(v),
                            bytes,
                        }
                    } else if self.is_bank1_val(v) {
                        MAsmXmmIn::FromXmm { xmm, src: XmmOperand::Virt(self.vreg_of(v)), bytes }
                    } else {
                        MAsmXmmIn::FromGpr {
                            xmm,
                            src: Reg::Virt(self.ensure_gpr_vreg(v, out)),
                            is_f32: bytes == 4,
                        }
                    }),
                    AssignedReg::None => {}
                }
            }
            if let Some((idx, bytes)) = output {
                if matches!(assigned[i], AssignedReg::None) && input.is_some() {
                    continue;
                }
                let slot_offset = self.resolve_asm_slot_offset(ValueId(slice[idx as usize]));
                match assigned[i] {
                    AssignedReg::Gpr(preg) => out_gprs.push((preg, slot_offset, bytes.clamp(1, 8))),
                    AssignedReg::Xmm(xmm) => out_xmms.push(MAsmXmmOut {
                        xmm, slot_offset, bytes, is_f32: bytes == 4,
                    }),
                    AssignedReg::None => {}
                }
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
    let name = crate::codegen::asm::gpr_name(idx, m).unwrap_or(crate::codegen::asm::GPRS[idx]);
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
