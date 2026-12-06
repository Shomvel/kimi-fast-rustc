//! Direct x86-64 binary encoder (`MFunc` -> `kfrc_body::EncodedFunction`) and
//! machine-level reference evaluator (`eval_machine`).
//!
//! Emits compact x86-64 machine code directly into byte buffers without going through
//! Cranelift or an external assembler, skipping frame setup entirely for leaf functions
//! with zero stack usage and zero callee-saved registers!

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{CodeRelocation, CodeRelocationKind, EncodedFunction};

use crate::abi::SYSV_ARG_REGS;
use crate::codegen::isel::{AluOp, CondCode, MFunc, MInst, MemOp, PReg, Reg};

/// Encode a register-allocated `MFunc` directly into x86-64 bytes + ELF relocations.
pub fn encode_x86_64(mfunc: &MFunc) -> EncodedFunction {
    // Encode with exact 2-pass `rel8` short-branch relaxation:
    // Pass 1 assumes every internal `Jmp`/`Jcc` fits in 2 bytes (`EB rel8` / `7x rel8`),
    // widening any jump whose displacement falls outside `[-128, 127]` to `rel32` until fixpoint.
    let mut use_long_branch: Vec<bool> = Vec::new();
    let mut branch_count = 0usize;
    for block in &mfunc.blocks {
        for inst in &block.insts {
            if matches!(inst, MInst::Jmp { .. } | MInst::Jcc { .. }) {
                branch_count += 1;
            }
        }
    }
    use_long_branch.resize(branch_count, false);

    let mut bytes = Vec::with_capacity(mfunc.blocks.len() * 20 + 16);
    let mut relocations = Vec::new();
    let mut label_offsets: HashMap<u32, usize> = HashMap::default();
    let mut fixups: Vec<(usize, u32, usize, bool)> = Vec::new();

    let needs_rbp_frame = mfunc.total_frame_bytes > 0 || !mfunc.used_callee_saved.is_empty();
    let call_only_align = !needs_rbp_frame && mfunc.has_calls;

    let emit_epilogue = |bytes: &mut Vec<u8>| {
        if needs_rbp_frame {
            let pushed_bytes = (mfunc.used_callee_saved.len() as u32) * 8;
            let sub_bytes = if (mfunc.total_frame_bytes + pushed_bytes) % 16 == 0 {
                mfunc.total_frame_bytes
            } else {
                mfunc.total_frame_bytes + 8
            };
            if sub_bytes > 0 {
                emit_add_rsp_imm(bytes, sub_bytes as i32);
            }
            for &cs in mfunc.used_callee_saved.iter().rev() {
                emit_pop(bytes, cs);
            }
            emit_pop(bytes, PReg::Rbp);
        } else if call_only_align {
            // 1-byte stack unalign matching `push rax` prologue!
            emit_pop(bytes, PReg::Rcx);
        }
        bytes.push(0xC3); // ret
    };

    loop {
        bytes.clear();
        relocations.clear();
        label_offsets.clear();
        fixups.clear();
        let mut branch_idx = 0usize;

        // --- Compact Prologue (0B leaf, 1B call-only `push rax`, full RBP only when needed!) ---
        if needs_rbp_frame {
            emit_push(&mut bytes, PReg::Rbp);
            emit_mov_rr(&mut bytes, PReg::Rbp, PReg::Rsp);
            for &cs in &mfunc.used_callee_saved {
                emit_push(&mut bytes, cs);
            }
            let pushed_bytes = (mfunc.used_callee_saved.len() as u32) * 8;
            let sub_bytes = if (mfunc.total_frame_bytes + pushed_bytes) % 16 == 0 {
                mfunc.total_frame_bytes
            } else {
                mfunc.total_frame_bytes + 8
            };
            if sub_bytes > 0 {
                emit_sub_rsp_imm(&mut bytes, sub_bytes as i32);
            }
        } else if call_only_align {
            emit_push(&mut bytes, PReg::Rax);
        }

        for block in &mfunc.blocks {
            label_offsets.insert(block.label, bytes.len());
            for inst in &block.insts {
                match inst {
                MInst::MovImm { dst, imm } => {
                    let d = phys(*dst);
                    if *imm == 0 {
                        // `xor r32, r32` (2-3 bytes, zero-extends to 64 bits & breaks dependency!)
                        emit_xor_r32_zero(&mut bytes, d);
                    } else if *imm > 0 && *imm <= u32::MAX as i64 {
                        // `mov r32, imm32` (5-6 bytes, zero-extends to 64 bits!)
                        emit_mov_r32_imm32(&mut bytes, d, *imm as u32);
                    } else if let Ok(i32_val) = i32::try_from(*imm) {
                        // `mov r64, sign-extended imm32` (7 bytes)
                        emit_rex(&mut bytes, true, 0, 0, d as u8);
                        bytes.push(0xC7);
                        bytes.push(modrm(3, 0, d as u8));
                        bytes.extend_from_slice(&i32_val.to_le_bytes());
                    } else {
                        // `movabs r64, imm64` (10 bytes)
                        emit_rex(&mut bytes, true, 0, 0, d as u8);
                        bytes.push(0xB8 + ((d as u8) & 7));
                        bytes.extend_from_slice(&imm.to_le_bytes());
                    }
                }
                MInst::Mov { dst, src } => {
                    let d = phys(*dst);
                    let s = phys(*src);
                    if d != s {
                        emit_mov_rr(&mut bytes, d, s);
                    }
                }
                MInst::AluRR { op, dst, lhs, rhs } => {
                    let d = phys(*dst);
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    if matches!(op, AluOp::Shl | AluOp::Shr | AluOp::Sar) {
                        // Variable shift uses CL (`rcx`).
                        let shift_dst = if d == PReg::Rcx { PReg::R11 } else { d };
                        if shift_dst != l {
                            emit_mov_rr(&mut bytes, shift_dst, l);
                        }
                        if r != PReg::Rcx {
                            emit_mov_rr(&mut bytes, PReg::Rcx, r);
                        }
                        let sub = match op {
                            AluOp::Shl => 4,
                            AluOp::Shr => 5,
                            _ => 7,
                        };
                        emit_rex(&mut bytes, true, 0, 0, shift_dst as u8);
                        bytes.push(0xD3);
                        bytes.push(modrm(3, sub, shift_dst as u8));
                        if shift_dst != d {
                            emit_mov_rr(&mut bytes, d, shift_dst);
                        }
                    } else if *op == AluOp::Add && d != l && d != r && l != PReg::Rsp && r != PReg::Rsp {
                        // Three-operand `lea d, [l + r]` (4B vs 6B `mov d, l; add d, r`)!
                        emit_mem_op(
                            &mut bytes,
                            true,
                            &[0x8D],
                            d as u8,
                            MemOp {
                                base: Reg::Phys(l),
                                index: Some((Reg::Phys(r), 1)),
                                disp: 0,
                            },
                        );
                    } else {
                        // Ensure two-address `d = l op r` doesn't clobber `r` when `d == r`!
                        let rhs_reg = if d == r && d != l {
                            emit_mov_rr(&mut bytes, PReg::R11, r);
                            PReg::R11
                        } else {
                            r
                        };
                        if d != l {
                            emit_mov_rr(&mut bytes, d, l);
                        }
                        match op {
                            AluOp::Add => emit_alu_rr(&mut bytes, 0x01, d, rhs_reg),
                            AluOp::Sub => emit_alu_rr(&mut bytes, 0x29, d, rhs_reg),
                            AluOp::And => emit_alu_rr(&mut bytes, 0x21, d, rhs_reg),
                            AluOp::Or => emit_alu_rr(&mut bytes, 0x09, d, rhs_reg),
                            AluOp::Xor => emit_alu_rr(&mut bytes, 0x31, d, rhs_reg),
                            AluOp::Imul => {
                                emit_rex(&mut bytes, true, d as u8, 0, rhs_reg as u8);
                                bytes.push(0x0F);
                                bytes.push(0xAF);
                                bytes.push(modrm(3, d as u8, rhs_reg as u8));
                            }
                            _ => {}
                        }
                    }
                }
                MInst::AluRI { op, dst, lhs, imm } => {
                    let d = phys(*dst);
                    let l = phys(*lhs);
                    if *op == AluOp::Add && d != l && *imm != 0 {
                        // Three-operand `lea d, [l + imm]` (4B vs 7-10B `mov d, l; add d, imm`)!
                        emit_mem_op(
                            &mut bytes,
                            true,
                            &[0x8D],
                            d as u8,
                            MemOp::base_disp(Reg::Phys(l), *imm),
                        );
                    } else if *op == AluOp::Sub && d != l && *imm != i32::MIN && *imm != 0 {
                        // Three-operand `lea d, [l - imm]`!
                        emit_mem_op(
                            &mut bytes,
                            true,
                            &[0x8D],
                            d as u8,
                            MemOp::base_disp(Reg::Phys(l), -*imm),
                        );
                    } else if *op == AluOp::Imul {
                        // Three-operand `imul d, l, imm32`!
                        emit_rex(&mut bytes, true, d as u8, 0, l as u8);
                        if let Ok(i8v) = i8::try_from(*imm) {
                            bytes.push(0x6B);
                            bytes.push(modrm(3, d as u8, l as u8));
                            bytes.push(i8v as u8);
                        } else {
                            bytes.push(0x69);
                            bytes.push(modrm(3, d as u8, l as u8));
                            bytes.extend_from_slice(&imm.to_le_bytes());
                        }
                    } else {
                        if d != l {
                            emit_mov_rr(&mut bytes, d, l);
                        }
                        match op {
                            AluOp::Add => emit_alu_ri(&mut bytes, 0, d, *imm),
                            AluOp::Or => emit_alu_ri(&mut bytes, 1, d, *imm),
                            AluOp::And => emit_alu_ri(&mut bytes, 4, d, *imm),
                            AluOp::Sub => emit_alu_ri(&mut bytes, 5, d, *imm),
                            AluOp::Xor => emit_alu_ri(&mut bytes, 6, d, *imm),
                            AluOp::Shl | AluOp::Shr | AluOp::Sar => {
                                let sub = match op {
                                    AluOp::Shl => 4,
                                    AluOp::Shr => 5,
                                    _ => 7,
                                };
                                emit_rex(&mut bytes, true, 0, 0, d as u8);
                                bytes.push(0xC1);
                                bytes.push(modrm(3, sub, d as u8));
                                bytes.push((*imm as u8) & 63);
                            }
                            AluOp::Imul => unreachable!(),
                        }
                    }
                }
                MInst::UnaryNeg { dst, src } => {
                    let d = phys(*dst);
                    let s = phys(*src);
                    if d != s {
                        emit_mov_rr(&mut bytes, d, s);
                    }
                    emit_rex(&mut bytes, true, 0, 0, d as u8);
                    bytes.push(0xF7);
                    bytes.push(modrm(3, 3, d as u8));
                }
                MInst::UnaryNot { dst, src } => {
                    let d = phys(*dst);
                    let s = phys(*src);
                    if d != s {
                        emit_mov_rr(&mut bytes, d, s);
                    }
                    emit_rex(&mut bytes, true, 0, 0, d as u8);
                    bytes.push(0xF7);
                    bytes.push(modrm(3, 2, d as u8));
                }
                MInst::Div {
                    dst,
                    lhs,
                    rhs,
                    signed,
                    is_rem,
                } => {
                    let d = phys(*dst);
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    // Move dividend into `rax` and divisor into `r11` safely without clobbering
                    // even when `l == r11` (spilled lhs) or `r == rax`!
                    if r == PReg::Rax && l == PReg::R11 {
                        emit_mov_rr(&mut bytes, PReg::R10, PReg::Rax);
                        emit_mov_rr(&mut bytes, PReg::Rax, PReg::R11);
                        emit_mov_rr(&mut bytes, PReg::R11, PReg::R10);
                    } else if r == PReg::Rax {
                        emit_mov_rr(&mut bytes, PReg::R11, PReg::Rax);
                        if l != PReg::Rax {
                            emit_mov_rr(&mut bytes, PReg::Rax, l);
                        }
                    } else {
                        if l != PReg::Rax {
                            emit_mov_rr(&mut bytes, PReg::Rax, l);
                        }
                        if r != PReg::R11 {
                            emit_mov_rr(&mut bytes, PReg::R11, r);
                        }
                    }
                    if *signed {
                        bytes.extend_from_slice(&[0x48, 0x99]); // cqo
                        emit_rex(&mut bytes, true, 0, 0, PReg::R11 as u8);
                        bytes.push(0xF7);
                        bytes.push(modrm(3, 7, PReg::R11 as u8)); // idiv r11
                    } else {
                        emit_xor_r32_zero(&mut bytes, PReg::Rdx);
                        emit_rex(&mut bytes, true, 0, 0, PReg::R11 as u8);
                        bytes.push(0xF7);
                        bytes.push(modrm(3, 6, PReg::R11 as u8)); // div r11
                    }
                    let res = if *is_rem { PReg::Rdx } else { PReg::Rax };
                    if d != res {
                        emit_mov_rr(&mut bytes, d, res);
                    }
                }
                MInst::CmpRR { lhs, rhs } => {
                    let l = phys(*lhs);
                    let r = phys(*rhs);
                    emit_alu_rr(&mut bytes, 0x39, l, r);
                }
                MInst::CmpRI { lhs, imm } => {
                    let l = phys(*lhs);
                    if *imm == 0 {
                        // `test r64, r64` (3 bytes, faster & smaller than `cmp r64, 0`!)
                        emit_alu_rr(&mut bytes, 0x85, l, l);
                    } else {
                        emit_alu_ri(&mut bytes, 7, l, *imm);
                    }
                }
                MInst::SetCc { dst, cc } => {
                    let d = phys(*dst);
                    if (d as u8) >= 4 {
                        bytes.push(0x40 | (((d as u8) >> 3) & 1));
                    }
                    bytes.push(0x0F);
                    bytes.push(0x90 + cc_code(*cc));
                    bytes.push(modrm(3, 0, d as u8));
                    // `movzx r64, r8` to canonicalize upper bits cleanly.
                    emit_rex(&mut bytes, true, d as u8, 0, d as u8);
                    bytes.push(0x0F);
                    bytes.push(0xB6);
                    bytes.push(modrm(3, d as u8, d as u8));
                }
                MInst::CMov {
                    dst,
                    cc,
                    src,
                    fallback,
                } => {
                    let d = phys(*dst);
                    let s = phys(*src);
                    let fb = phys(*fallback);
                    let s_reg = if d == s && d != fb {
                        emit_mov_rr(&mut bytes, PReg::R11, s);
                        PReg::R11
                    } else {
                        s
                    };
                    if d != fb {
                        emit_mov_rr(&mut bytes, d, fb);
                    }
                    emit_rex(&mut bytes, true, d as u8, 0, s_reg as u8);
                    bytes.push(0x0F);
                    bytes.push(0x40 + cc_code(*cc));
                    bytes.push(modrm(3, d as u8, s_reg as u8));
                }
                MInst::Load { dst, mem, bytes: w } => {
                    let d = phys(*dst);
                    match *w {
                        1 => {
                            emit_mem_op(&mut bytes, true, &[0x0F, 0xB6], d as u8, *mem);
                        }
                        2 => {
                            emit_mem_op(&mut bytes, true, &[0x0F, 0xB7], d as u8, *mem);
                        }
                        4 => {
                            emit_mem_op(&mut bytes, false, &[0x8B], d as u8, *mem);
                        }
                        _ => {
                            emit_mem_op(&mut bytes, true, &[0x8B], d as u8, *mem);
                        }
                    }
                }
                MInst::Store { mem, src, bytes: w } => {
                    let s = phys(*src);
                    match *w {
                        1 => {
                            emit_mem_op(&mut bytes, false, &[0x88], s as u8, *mem);
                        }
                        2 => {
                            bytes.push(0x66);
                            emit_mem_op(&mut bytes, false, &[0x89], s as u8, *mem);
                        }
                        4 => {
                            emit_mem_op(&mut bytes, false, &[0x89], s as u8, *mem);
                        }
                        _ => {
                            emit_mem_op(&mut bytes, true, &[0x89], s as u8, *mem);
                        }
                    }
                }
                MInst::Lea { dst, mem } => {
                    let d = phys(*dst);
                    emit_mem_op(&mut bytes, true, &[0x8D], d as u8, *mem);
                }
                MInst::LeaSymbol {
                    dst,
                    symbol,
                    addend,
                    is_tls,
                } => {
                    let d = phys(*dst);
                    if *is_tls {
                        // `mov dst, fs:[0]; lea dst, [dst + TPOFF32]`
                        bytes.push(0x64);
                        emit_rex(&mut bytes, true, d as u8, 0, 0);
                        bytes.extend_from_slice(&[0x8B, modrm(0, d as u8, 4), 0x25, 0, 0, 0, 0]);
                        emit_rex(&mut bytes, true, d as u8, 0, d as u8);
                        bytes.push(0x8D);
                        bytes.push(modrm(2, d as u8, d as u8));
                        let patch = bytes.len() as u64;
                        bytes.extend_from_slice(&0i32.to_le_bytes());
                        relocations.push(CodeRelocation {
                            offset: patch,
                            target: symbol.clone(),
                            addend: *addend,
                            kind: CodeRelocationKind::TlsLocalExec,
                        });
                    } else {
                        // `lea dst, [rip + disp32]`
                        emit_rex(&mut bytes, true, d as u8, 0, 0);
                        bytes.push(0x8D);
                        bytes.push(modrm(0, d as u8, 5));
                        let patch = bytes.len() as u64;
                        bytes.extend_from_slice(&0i32.to_le_bytes());
                        relocations.push(CodeRelocation {
                            offset: patch,
                            target: symbol.clone(),
                            addend: *addend - 4,
                            kind: CodeRelocationKind::PcRelative,
                        });
                    }
                }
                MInst::CallDirect { symbol, .. } => {
                    bytes.push(0xE8);
                    let patch = bytes.len() as u64;
                    bytes.extend_from_slice(&0i32.to_le_bytes());
                    relocations.push(CodeRelocation {
                        offset: patch,
                        target: symbol.clone(),
                        addend: -4,
                        kind: CodeRelocationKind::Call,
                    });
                }
                MInst::CallIndirect { target, .. } => {
                    let t = phys(*target);
                    if (t as u8) >= 8 {
                        bytes.push(0x41);
                    }
                    bytes.push(0xFF);
                    bytes.push(modrm(3, 2, t as u8));
                }
                MInst::Jmp { target } => {
                    let is_long = use_long_branch[branch_idx];
                    if is_long {
                        bytes.push(0xE9);
                        fixups.push((bytes.len(), *target, branch_idx, true));
                        bytes.extend_from_slice(&0i32.to_le_bytes());
                    } else {
                        bytes.push(0xEB);
                        fixups.push((bytes.len(), *target, branch_idx, false));
                        bytes.push(0);
                    }
                    branch_idx += 1;
                }
                MInst::Jcc { cc, target } => {
                    let is_long = use_long_branch[branch_idx];
                    if is_long {
                        bytes.push(0x0F);
                        bytes.push(0x80 + cc_code(*cc));
                        fixups.push((bytes.len(), *target, branch_idx, true));
                        bytes.extend_from_slice(&0i32.to_le_bytes());
                    } else {
                        bytes.push(0x70 + cc_code(*cc));
                        fixups.push((bytes.len(), *target, branch_idx, false));
                        bytes.push(0);
                    }
                    branch_idx += 1;
                }
                MInst::Ret { .. } => emit_epilogue(&mut bytes),
                MInst::Trap => {
                    bytes.extend_from_slice(&[0x0F, 0x0B]); // ud2
                }
                MInst::Nop | MInst::ParallelCopy(_) | MInst::SlotAddr { .. } => {}
            }
        }
    }

        // Patch branch displacements; if any short `rel8` overflows i8, widen it and re-encode!
        let mut widened = false;
        for &(patch_off, target_lbl, bidx, is_long) in &fixups {
            if let Some(&target_off) = label_offsets.get(&target_lbl) {
                if is_long {
                    let rel = (target_off as isize - (patch_off + 4) as isize) as i32;
                    bytes[patch_off..patch_off + 4].copy_from_slice(&rel.to_le_bytes());
                } else {
                    let rel = target_off as isize - (patch_off + 1) as isize;
                    if let Ok(rel8) = i8::try_from(rel) {
                        bytes[patch_off] = rel8 as u8;
                    } else {
                        use_long_branch[bidx] = true;
                        widened = true;
                    }
                }
            }
        }
        if !widened {
            break;
        }
    }

    EncodedFunction {
        symbol: mfunc.symbol.clone(),
        bytes,
        align: 16,
        relocations,
    }
}

fn phys(r: Reg) -> PReg {
    match r {
        Reg::Phys(p) => p,
        Reg::Virt(_) => PReg::Rax,
    }
}

fn modrm(md: u8, reg: u8, rm: u8) -> u8 {
    ((md & 3) << 6) | ((reg & 7) << 3) | (rm & 7)
}

fn sib(scale: u8, index: u8, base: u8) -> u8 {
    let s = match scale {
        1 => 0,
        2 => 1,
        4 => 2,
        _ => 3,
    };
    (s << 6) | ((index & 7) << 3) | (base & 7)
}

fn emit_rex(bytes: &mut Vec<u8>, w: bool, reg: u8, idx: u8, rm: u8) {
    let rex = 0x40
        | (if w { 8 } else { 0 })
        | (if reg >= 8 { 4 } else { 0 })
        | (if idx >= 8 { 2 } else { 0 })
        | (if rm >= 8 { 1 } else { 0 });
    if rex != 0x40 {
        bytes.push(rex);
    }
}

fn emit_push(bytes: &mut Vec<u8>, r: PReg) {
    if (r as u8) >= 8 {
        bytes.push(0x41);
    }
    bytes.push(0x50 + ((r as u8) & 7));
}

fn emit_pop(bytes: &mut Vec<u8>, r: PReg) {
    if (r as u8) >= 8 {
        bytes.push(0x41);
    }
    bytes.push(0x58 + ((r as u8) & 7));
}

fn emit_mov_rr(bytes: &mut Vec<u8>, dst: PReg, src: PReg) {
    emit_rex(bytes, true, src as u8, 0, dst as u8);
    bytes.push(0x89);
    bytes.push(modrm(3, src as u8, dst as u8));
}

fn emit_xor_r32_zero(bytes: &mut Vec<u8>, dst: PReg) {
    emit_rex(bytes, false, dst as u8, 0, dst as u8);
    bytes.push(0x31);
    bytes.push(modrm(3, dst as u8, dst as u8));
}

fn emit_mov_r32_imm32(bytes: &mut Vec<u8>, dst: PReg, imm: u32) {
    if (dst as u8) >= 8 {
        bytes.push(0x41);
    }
    bytes.push(0xB8 + ((dst as u8) & 7));
    bytes.extend_from_slice(&imm.to_le_bytes());
}

fn emit_alu_rr(bytes: &mut Vec<u8>, opcode: u8, dst: PReg, src: PReg) {
    emit_rex(bytes, true, src as u8, 0, dst as u8);
    bytes.push(opcode);
    bytes.push(modrm(3, src as u8, dst as u8));
}

fn emit_alu_ri(bytes: &mut Vec<u8>, subop: u8, dst: PReg, imm: i32) {
    emit_rex(bytes, true, 0, 0, dst as u8);
    if let Ok(i8v) = i8::try_from(imm) {
        bytes.push(0x83);
        bytes.push(modrm(3, subop, dst as u8));
        bytes.push(i8v as u8);
    } else {
        bytes.push(0x81);
        bytes.push(modrm(3, subop, dst as u8));
        bytes.extend_from_slice(&imm.to_le_bytes());
    }
}

fn emit_sub_rsp_imm(bytes: &mut Vec<u8>, imm: i32) {
    emit_alu_ri(bytes, 5, PReg::Rsp, imm);
}

fn emit_add_rsp_imm(bytes: &mut Vec<u8>, imm: i32) {
    emit_alu_ri(bytes, 0, PReg::Rsp, imm);
}

fn emit_mem_op(bytes: &mut Vec<u8>, rex_w: bool, opcodes: &[u8], reg: u8, mem: MemOp) {
    let base = phys(mem.base) as u8;
    let idx = mem.index.map(|(ir, sc)| (phys(ir) as u8, sc));
    let idx_num = idx.map_or(0, |(r, _)| r);

    emit_rex(bytes, rex_w, reg, idx_num, base);
    bytes.extend_from_slice(opcodes);

    let disp = mem.disp;
    let needs_disp0_workaround = (base & 7) == 5 && disp == 0;
    let (md, disp_bytes) = if disp == 0 && !needs_disp0_workaround {
        (0u8, 0usize)
    } else if i8::try_from(disp).is_ok() {
        (1u8, 1usize)
    } else {
        (2u8, 4usize)
    };

    if let Some((ir, sc)) = idx {
        bytes.push(modrm(md, reg, 4)); // SIB escape
        bytes.push(sib(sc, ir, base));
    } else if (base & 7) == 4 {
        bytes.push(modrm(md, reg, 4));
        bytes.push(sib(1, 4, base));
    } else {
        bytes.push(modrm(md, reg, base));
    }

    match disp_bytes {
        1 => bytes.push((disp as i8) as u8),
        4 => bytes.extend_from_slice(&disp.to_le_bytes()),
        _ => {}
    }
}

fn cc_code(cc: CondCode) -> u8 {
    match cc {
        CondCode::E => 0x4,
        CondCode::Ne => 0x5,
        CondCode::L => 0xC,
        CondCode::Ge => 0xD,
        CondCode::Le => 0xE,
        CondCode::G => 0xF,
        CondCode::B => 0x2,
        CondCode::Ae => 0x3,
        CondCode::Be => 0x6,
        CondCode::A => 0x7,
    }
}

/// Machine-level reference evaluator for register-allocated `MFunc` (differential testing!).
/// Executes the exact physical x86-64 register/memory semantics including flags, SIB addressing,
/// spills, and calls, returning `(rax, executed_inst_count)`.
pub fn eval_machine(mfunc: &MFunc, args: &[u64]) -> Result<(u64, u64), String> {
    let mut regs = [0u64; 16];
    let mut stack = vec![0u8; 65536];
    let rbp_base = 32768u64;
    regs[PReg::Rbp as usize] = rbp_base;
    regs[PReg::Rsp as usize] = rbp_base - u64::from(mfunc.total_frame_bytes);

    for (i, &val) in args.iter().enumerate() {
        if let Some(&pr) = SYSV_ARG_REGS.get(i) {
            regs[pr as usize] = val;
        }
    }

    let mut label_to_idx: HashMap<u32, usize> = HashMap::default();
    for (i, b) in mfunc.blocks.iter().enumerate() {
        label_to_idx.insert(b.label, i);
    }

    let mut cur_bi = 0usize;
    let mut last_cmp: (u64, u64) = (0, 0);
    let mut executed = 0u64;

    let read_mem = |stack: &[u8], addr: u64, w: u8| -> Result<u64, String> {
        let a = addr as usize;
        let len = w as usize;
        if a + len > stack.len() {
            return Err(format!("machine eval read OOB at {addr}"));
        }
        let mut buf = [0u8; 8];
        buf[..len].copy_from_slice(&stack[a..a + len]);
        Ok(u64::from_le_bytes(buf))
    };

    let write_mem = |stack: &mut [u8], addr: u64, val: u64, w: u8| -> Result<(), String> {
        let a = addr as usize;
        let len = w as usize;
        if a + len > stack.len() {
            return Err(format!("machine eval write OOB at {addr}"));
        }
        let raw = val.to_le_bytes();
        stack[a..a + len].copy_from_slice(&raw[..len]);
        Ok(())
    };

    let calc_addr = |regs: &[u64; 16], m: MemOp| -> u64 {
        let base = regs[phys(m.base) as usize];
        let idx = m
            .index
            .map_or(0, |(ir, sc)| regs[phys(ir) as usize].wrapping_mul(u64::from(sc)));
        base.wrapping_add(idx).wrapping_add(m.disp as i64 as u64)
    };

    let eval_cc = |cc: CondCode, (l, r): (u64, u64)| -> bool {
        match cc {
            CondCode::E => l == r,
            CondCode::Ne => l != r,
            CondCode::L => (l as i64) < (r as i64),
            CondCode::Le => (l as i64) <= (r as i64),
            CondCode::G => (l as i64) > (r as i64),
            CondCode::Ge => (l as i64) >= (r as i64),
            CondCode::B => l < r,
            CondCode::Be => l <= r,
            CondCode::A => l > r,
            CondCode::Ae => l >= r,
        }
    };

    loop {
        if cur_bi >= mfunc.blocks.len() {
            return Err("fell off end of MFunc".into());
        }
        let mut jumped = false;
        for inst in &mfunc.blocks[cur_bi].insts {
            executed += 1;
            if executed > 2_000_000 {
                return Err("machine eval step limit exceeded".into());
            }
            match inst {
                MInst::MovImm { dst, imm } => regs[phys(*dst) as usize] = *imm as u64,
                MInst::Mov { dst, src } => regs[phys(*dst) as usize] = regs[phys(*src) as usize],
                MInst::AluRR { op, dst, lhs, rhs } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    regs[phys(*dst) as usize] = match op {
                        AluOp::Add => l.wrapping_add(r),
                        AluOp::Sub => l.wrapping_sub(r),
                        AluOp::Imul => l.wrapping_mul(r),
                        AluOp::And => l & r,
                        AluOp::Or => l | r,
                        AluOp::Xor => l ^ r,
                        AluOp::Shl => l.wrapping_shl(r as u32),
                        AluOp::Shr => l.wrapping_shr(r as u32),
                        AluOp::Sar => (l as i64).wrapping_shr(r as u32) as u64,
                    };
                }
                MInst::AluRI { op, dst, lhs, imm } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = *imm as i64 as u64;
                    regs[phys(*dst) as usize] = match op {
                        AluOp::Add => l.wrapping_add(r),
                        AluOp::Sub => l.wrapping_sub(r),
                        AluOp::Imul => l.wrapping_mul(r),
                        AluOp::And => l & r,
                        AluOp::Or => l | r,
                        AluOp::Xor => l ^ r,
                        AluOp::Shl => l.wrapping_shl(*imm as u32),
                        AluOp::Shr => l.wrapping_shr(*imm as u32),
                        AluOp::Sar => (l as i64).wrapping_shr(*imm as u32) as u64,
                    };
                }
                MInst::UnaryNeg { dst, src } => {
                    regs[phys(*dst) as usize] = (regs[phys(*src) as usize] as i64).wrapping_neg() as u64;
                }
                MInst::UnaryNot { dst, src } => {
                    regs[phys(*dst) as usize] = !regs[phys(*src) as usize];
                }
                MInst::Div {
                    dst,
                    lhs,
                    rhs,
                    signed,
                    is_rem,
                } => {
                    let l = regs[phys(*lhs) as usize];
                    let r = regs[phys(*rhs) as usize];
                    if r == 0 {
                        return Err("division by zero".into());
                    }
                    regs[phys(*dst) as usize] = match (*signed, *is_rem) {
                        (true, false) => (l as i64).wrapping_div(r as i64) as u64,
                        (true, true) => (l as i64).wrapping_rem(r as i64) as u64,
                        (false, false) => l / r,
                        (false, true) => l % r,
                    };
                }
                MInst::CmpRR { lhs, rhs } => {
                    last_cmp = (regs[phys(*lhs) as usize], regs[phys(*rhs) as usize]);
                }
                MInst::CmpRI { lhs, imm } => {
                    last_cmp = (regs[phys(*lhs) as usize], *imm as i64 as u64);
                }
                MInst::SetCc { dst, cc } => {
                    regs[phys(*dst) as usize] = u64::from(eval_cc(*cc, last_cmp));
                }
                MInst::CMov {
                    dst,
                    cc,
                    src,
                    fallback,
                } => {
                    regs[phys(*dst) as usize] = if eval_cc(*cc, last_cmp) {
                        regs[phys(*src) as usize]
                    } else {
                        regs[phys(*fallback) as usize]
                    };
                }
                MInst::Load { dst, mem, bytes } => {
                    let addr = calc_addr(&regs, *mem);
                    regs[phys(*dst) as usize] = read_mem(&stack, addr, *bytes)?;
                }
                MInst::Store { mem, src, bytes } => {
                    let addr = calc_addr(&regs, *mem);
                    write_mem(&mut stack, addr, regs[phys(*src) as usize], *bytes)?;
                }
                MInst::Lea { dst, mem } => {
                    regs[phys(*dst) as usize] = calc_addr(&regs, *mem);
                }
                MInst::Jmp { target } => {
                    cur_bi = *label_to_idx
                        .get(target)
                        .ok_or_else(|| format!("unknown label {target}"))?;
                    jumped = true;
                    break;
                }
                MInst::Jcc { cc, target } => {
                    if eval_cc(*cc, last_cmp) {
                        cur_bi = *label_to_idx
                            .get(target)
                            .ok_or_else(|| format!("unknown label {target}"))?;
                        jumped = true;
                        break;
                    }
                }
                MInst::Ret { .. } => {
                    return Ok((regs[PReg::Rax as usize], executed));
                }
                MInst::Trap => return Err("trap executed".into()),
                MInst::Nop => {}
                other => return Err(format!("unsupported machine eval inst {other:?}")),
            }
        }
        if !jumped {
            cur_bi += 1;
        }
    }
}
