use kfrc_body::BitCountKind;

use crate::mir::{CondCode, MemOp, PReg, Reg};

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_bit_op(
    bytes: &mut Vec<u8>,
    kind: BitCountKind,
    bits: u8,
    dst: PReg,
    src: PReg,
    nonzero: bool,
    is_cold_block: bool,
    has_bmi1: bool,
    has_lzcnt: bool,
) {
    // A nonzero low word fixes the first set bit regardless of any higher bits.
    // Otherwise set bit N as a sentinel: a zero low word now scans to N on
    // both BSF and TZCNT. Use the output register so a live source stays intact.
    let (src, bits, nonzero) = if kind == BitCountKind::TrailingZeros
        && matches!(bits, 8 | 16)
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_narrow_cttz")
    {
        if nonzero {
            (src, 32, true)
        } else {
            if dst != src {
                emit_mov_rr_w(bytes, false, dst, src);
            }
            emit_alu_ri_w(bytes, false, 1, dst, 1i32 << bits);
            (dst, 32, true)
        }
    } else if kind == BitCountKind::LeadingZeros
        && matches!(bits, 8 | 16)
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_narrow_ctlz")
    {
        // Align the low N bits with bit 31, shifting out all upper garbage.
        // A sentinel just below them gives CLZ32(0 << (32-N) | sentinel) = N
        // and also keeps BSR defined. Reuse the ordinary nonzero 32-bit path.
        if dst != src {
            emit_mov_rr_w(bytes, false, dst, src);
        }
        emit_rex(bytes, false, 0, 0, dst as u8);
        bytes.extend_from_slice(&[0xc1, modrm(3, 4, dst as u8), 32 - bits]); // shl r32, imm8
        if !nonzero {
            emit_alu_ri_w(bytes, false, 1, dst, 1i32 << (31 - bits));
        }
        (dst, 32, true)
    } else {
        (src, bits, nonzero)
    };
    // Fast direct 32/64-bit path without staging through `R11`!
    // x86-64 32-bit `popcnt`/`bsf`/`bsr`/`tzcnt`/`lzcnt` read only low 32 bits of `src`
    // and zero-extend `dst`.
    let (in_reg, rex_w) = if bits == 64 {
        (src, true)
    } else if bits == 32 {
        (src, false)
    } else {
        if src != PReg::R11 {
            emit_mov_rr(bytes, PReg::R11, src);
        }
        let mask = ((1u64 << bits) - 1) as i32;
        emit_alu_ri_w(bytes, false, 4, PReg::R11, mask);
        (PReg::R11, false)
    };
    // Break false output dependency on stale `dst` for `popcnt`/`bsf`/`bsr`/`tzcnt`/`lzcnt`
    // in non-cold blocks when `dst != in_reg` (0-cycle rename zero-idiom, 2B).
    if !is_cold_block && dst != in_reg {
        emit_xor_r32_zero(bytes, dst);
    }
    match kind {
        BitCountKind::Ones => {
            // popcnt dst{64|32}, in_reg
            bytes.push(0xF3);
            emit_rex(bytes, rex_w, dst as u8, 0, in_reg as u8);
            bytes.extend_from_slice(&[0x0F, 0xB8, modrm(3, dst as u8, in_reg as u8)]);
        }
        BitCountKind::TrailingZeros if has_bmi1 => {
            if !nonzero && bits < 32 {
                // Guarantee bit `bits` is set in `R11` so `tzcnt` returns `bits` for zero input.
                emit_alu_ri_w(bytes, false, 1, PReg::R11, 1i32 << bits);
            }
            // tzcnt dst{64|32}, in_reg (branchless for all inputs including 0)
            bytes.push(0xF3);
            emit_rex(bytes, rex_w, dst as u8, 0, in_reg as u8);
            bytes.extend_from_slice(&[0x0F, 0xBC, modrm(3, dst as u8, in_reg as u8)]);
        }
        BitCountKind::TrailingZeros => {
            // bsf dst{64|32}, in_reg
            emit_rex(bytes, rex_w, dst as u8, 0, in_reg as u8);
            bytes.extend_from_slice(&[0x0F, 0xBC, modrm(3, dst as u8, in_reg as u8)]);
            if !nonzero {
                bytes.extend_from_slice(&[0x75, 0x00]); // jnz done
                let jnz_off = bytes.len() - 1;
                emit_mov_r32_imm32(bytes, dst, u32::from(bits));
                let end = bytes.len();
                bytes[jnz_off] = (end - (jnz_off + 1)) as u8;
            }
        }
        BitCountKind::LeadingZeros if has_lzcnt => {
            // lzcnt dst{64|32}, in_reg (branchless for all inputs including 0)
            bytes.push(0xF3);
            emit_rex(bytes, rex_w, dst as u8, 0, in_reg as u8);
            bytes.extend_from_slice(&[0x0F, 0xBD, modrm(3, dst as u8, in_reg as u8)]);
            if bits < 32 {
                // `in_reg` is zero-extended from `bits` to 32 bits: `lzcnt32(x) - (32 - bits)`
                // equals `bits` when `x == 0` and exact `clz_bits(x)` otherwise.
                emit_alu_ri_w(bytes, false, 5, dst, i32::from(32 - bits));
            }
        }
        BitCountKind::LeadingZeros => {
            let xor_base = if rex_w { 63 } else { 31 };
            // bsr dst{64|32}, in_reg
            emit_rex(bytes, rex_w, dst as u8, 0, in_reg as u8);
            bytes.extend_from_slice(&[0x0F, 0xBD, modrm(3, dst as u8, in_reg as u8)]);
            if nonzero {
                if bits == 64 || bits == 32 {
                    emit_alu_ri_w(bytes, false, 6, dst, xor_base);
                } else {
                    // For `bits` in {8, 16}, `bsr` returns index `0..bits`; `(bits - 1) - idx == idx ^ (bits - 1)`.
                    emit_alu_ri_w(bytes, false, 6, dst, i32::from(bits - 1));
                }
            } else {
                bytes.extend_from_slice(&[0x74, 0x00]); // jz zero_case
                let jz_off = bytes.len() - 1;
                emit_alu_ri_w(bytes, false, 6, dst, xor_base);
                if bits < 32 {
                    emit_alu_ri_w(bytes, false, 5, dst, i32::from(32 - bits));
                }
                bytes.extend_from_slice(&[0xEB, 0x00]); // jmp done
                let jmp_off = bytes.len() - 1;
                let z_lbl = bytes.len();
                bytes[jz_off] = (z_lbl - (jz_off + 1)) as u8;
                emit_mov_r32_imm32(bytes, dst, u32::from(bits));
                let end = bytes.len();
                bytes[jmp_off] = (end - (jmp_off + 1)) as u8;
            }
        }
    }
}

pub(super) fn emit_bswap(bytes: &mut Vec<u8>, bits: u8, dst: PReg, src: PReg) {
    if dst != src {
        emit_mov_rr(bytes, dst, src);
    }
    let d = dst as u8;
    match bits {
        8 => {
            emit_alu_ri_w(bytes, false, 4, dst, 0xFF);
        }
        16 => {
            // rol d16, 8 (`66 [REX.B] C1 /0 08`) + movzx d32, d16 (`[REX] 0F B7 /r`)
            bytes.push(0x66);
            emit_rex(bytes, false, 0, 0, d);
            bytes.extend_from_slice(&[0xC1, modrm(3, 0, d), 8]);
            emit_rex(bytes, false, d, 0, d);
            bytes.extend_from_slice(&[0x0F, 0xB7, modrm(3, d, d)]);
        }
        32 => {
            emit_rex(bytes, false, 0, 0, d);
            bytes.extend_from_slice(&[0x0F, 0xC8 + (d & 7)]);
        }
        _ => {
            emit_rex(bytes, true, 0, 0, d);
            bytes.extend_from_slice(&[0x0F, 0xC8 + (d & 7)]);
        }
    }
}


pub(super) fn emit_shift_ri64(bytes: &mut Vec<u8>, subop: u8, dst: PReg, shift: u8) {
    emit_rex(bytes, true, 0, 0, dst as u8);
    bytes.extend_from_slice(&[0xC1, modrm(3, subop, dst as u8), shift]);
}

pub(super) fn emit_mov_r64_imm64(bytes: &mut Vec<u8>, dst: PReg, val: u64) {
    emit_rex(bytes, true, 0, 0, dst as u8);
    bytes.push(0xB8 + ((dst as u8) & 7));
    bytes.extend_from_slice(&val.to_le_bytes());
}

pub(super) fn emit_wide_mul(bytes: &mut Vec<u8>, lhs: PReg, rhs: PReg, signed: bool) {
    // The implicit accumulator can hold either factor. Keep the other in its
    // allocated register, including RDX (read before MUL writes the high word).
    let operand = if rhs == PReg::Rax {
        lhs
    } else {
        if lhs != PReg::Rax {
            emit_mov_rr(bytes, PReg::Rax, lhs);
        }
        rhs
    };
    emit_rex(bytes, true, 0, 0, operand as u8);
    bytes.extend_from_slice(&[0xF7, modrm(3, if signed { 5 } else { 4 }, operand as u8)]);
}

pub(super) fn emit_setcc_zext(bytes: &mut Vec<u8>, dst: PReg, cc: CondCode) {
    let opc = match cc {
        CondCode::E => 0x94,
        CondCode::Ne => 0x95,
        CondCode::L => 0x9C,
        CondCode::Le => 0x9E,
        CondCode::G => 0x9F,
        CondCode::Ge => 0x9D,
        CondCode::B => 0x92,
        CondCode::Be => 0x96,
        CondCode::A => 0x97,
        CondCode::Ae => 0x93,
    };
    let d = dst as u8;
    if d >= 4 {
        bytes.push(0x40 | if d >= 8 { 1 } else { 0 });
    }
    bytes.extend_from_slice(&[0x0F, opc, modrm(3, 0, d)]);
    // movzx d32, d8
    let mut rex = 0u8;
    if d >= 8 {
        rex |= 0x45; // REX.R | REX.B
    } else if d >= 4 {
        rex |= 0x40;
    }
    if rex != 0 {
        bytes.push(rex);
    }
    bytes.extend_from_slice(&[0x0F, 0xB6, modrm(3, d, d)]);
}


pub(super) fn emit_modrm_mem(
    bytes: &mut Vec<u8>,
    reg: u8,
    base: u8,
    idx: Option<(u8, u8)>,
    disp: i32,
    force_disp32: bool,
) {
    let needs_sib = idx.is_some() || (base & 7) == 4;
    let (md, disp_len) = if disp == 0 && (base & 7) != 5 {
        (0u8, 0usize)
    } else if !force_disp32 && i8::try_from(disp).is_ok() {
        (1u8, 1usize)
    } else {
        (2u8, 4usize)
    };
    if needs_sib {
        bytes.push(modrm(md, reg, 4));
        let (index_reg, scale) = idx.unwrap_or((4, 1));
        bytes.push(sib(scale, index_reg, base));
    } else {
        bytes.push(modrm(md, reg, base));
    }
    match disp_len {
        1 => bytes.push(disp as i8 as u8),
        4 => bytes.extend_from_slice(&disp.to_le_bytes()),
        _ => {}
    }
}

/// Emit optimal multi-byte Intel/AMD x86-64 NOP padding (`n` bytes) for 16B loop alignment.
pub(super) fn emit_nop_padding(bytes: &mut Vec<u8>, mut n: usize) {
    while n > 0 {
        let slice: &[u8] = match n {
            1 => &[0x90],
            2 => &[0x66, 0x90],
            3 => &[0x0F, 0x1F, 0x00],
            4 => &[0x0F, 0x1F, 0x40, 0x00],
            5 => &[0x0F, 0x1F, 0x44, 0x00, 0x00],
            6 => &[0x66, 0x0F, 0x1F, 0x44, 0x00, 0x00],
            7 => &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00],
            8 => &[0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
            _ => &[0x66, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        };
        bytes.extend_from_slice(slice);
        n -= slice.len();
    }
}


pub(crate) fn phys(r: Reg) -> PReg {
    match r {
        Reg::Phys(p) => p,
        Reg::Virt(v) => panic!("unallocated virtual register {v:?} reached x86-64 encoder"),
    }
}

pub(super) fn modrm(md: u8, reg: u8, rm: u8) -> u8 {
    ((md & 3) << 6) | ((reg & 7) << 3) | (rm & 7)
}

pub(super) fn sib(scale: u8, index: u8, base: u8) -> u8 {
    let s = match scale {
        1 => 0,
        2 => 1,
        4 => 2,
        _ => 3,
    };
    (s << 6) | ((index & 7) << 3) | (base & 7)
}

pub(super) fn emit_rex(bytes: &mut Vec<u8>, w: bool, reg: u8, idx: u8, rm: u8) {
    let rex = 0x40
        | (if w { 8 } else { 0 })
        | (if reg >= 8 { 4 } else { 0 })
        | (if idx >= 8 { 2 } else { 0 })
        | (if rm >= 8 { 1 } else { 0 });
    if rex != 0x40 {
        bytes.push(rex);
    }
}

pub(super) fn emit_push(bytes: &mut Vec<u8>, r: PReg) {
    if (r as u8) >= 8 {
        bytes.push(0x41);
    }
    bytes.push(0x50 + ((r as u8) & 7));
}

pub(super) fn emit_pop(bytes: &mut Vec<u8>, r: PReg) {
    if (r as u8) >= 8 {
        bytes.push(0x41);
    }
    bytes.push(0x58 + ((r as u8) & 7));
}

pub(super) fn emit_mov_rr(bytes: &mut Vec<u8>, dst: PReg, src: PReg) {
    emit_mov_rr_w(bytes, true, dst, src);
}

pub(super) fn emit_mov_rr_w(bytes: &mut Vec<u8>, rex_w: bool, dst: PReg, src: PReg) {
    emit_rex(bytes, rex_w, src as u8, 0, dst as u8);
    bytes.push(0x89);
    bytes.push(modrm(3, src as u8, dst as u8));
}

pub(super) fn emit_xor_r32_zero(bytes: &mut Vec<u8>, dst: PReg) {
    emit_rex(bytes, false, dst as u8, 0, dst as u8);
    bytes.push(0x31);
    bytes.push(modrm(3, dst as u8, dst as u8));
}

pub(super) fn emit_mov_r32_imm32(bytes: &mut Vec<u8>, dst: PReg, imm: u32) {
    if (dst as u8) >= 8 {
        bytes.push(0x41);
    }
    bytes.push(0xB8 + ((dst as u8) & 7));
    bytes.extend_from_slice(&imm.to_le_bytes());
}

pub(super) fn emit_alu_rr_w(bytes: &mut Vec<u8>, rex_w: bool, opcode: u8, dst: PReg, src: PReg) {
    emit_rex(bytes, rex_w, src as u8, 0, dst as u8);
    bytes.push(opcode);
    bytes.push(modrm(3, src as u8, dst as u8));
}

pub(super) fn emit_alu_ri_w(bytes: &mut Vec<u8>, rex_w: bool, subop: u8, dst: PReg, imm: i32) {
    emit_rex(bytes, rex_w, 0, 0, dst as u8);
    if let Ok(i8v) = i8::try_from(imm) {
        bytes.push(0x83);
        bytes.push(modrm(3, subop, dst as u8));
        bytes.push(i8v as u8);
    } else if dst == PReg::Rax {
        // Dedicated 1-byte-shorter accumulator encoding (`05/0D/25/2D/35/3D imm32`, no ModRM)!
        bytes.push(0x05 + (subop << 3));
        bytes.extend_from_slice(&imm.to_le_bytes());
    } else {
        bytes.push(0x81);
        bytes.push(modrm(3, subop, dst as u8));
        bytes.extend_from_slice(&imm.to_le_bytes());
    }
}

pub(super) fn emit_sub_rsp_imm(bytes: &mut Vec<u8>, imm: i32) {
    emit_alu_ri_w(bytes, true, 5, PReg::Rsp, imm);
}

pub(super) fn emit_add_rsp_imm(bytes: &mut Vec<u8>, imm: i32) {
    emit_alu_ri_w(bytes, true, 0, PReg::Rsp, imm);
}

/// The byte forms of the group-1 ALU, CMP and TEST opcodes precede the
/// corresponding word/dword/qword opcode by one. Byte registers 4..7 need REX.
pub(super) fn emit_int_mem_reg(out: &mut Vec<u8>, width: u8, opcode: u8, reg: u8, mem: MemOp) {
    match width {
        1 => emit_mem_op_byte(out, &[opcode - 1], reg, mem),
        2 | 4 | 8 => {
            if width == 2 {
                out.push(0x66);
            }
            emit_mem_op(out, width == 8, &[opcode], reg, mem);
        }
        _ => unreachable!("invalid x86 ALU width {width}"),
    }
}

pub(super) fn emit_group1_mem_imm(out: &mut Vec<u8>, width: u8, sub: u8, mem: MemOp, imm: i32) {
    if width == 1 {
        emit_mem_op(out, false, &[0x80], sub, mem);
        out.push(imm as u8);
        return;
    }
    if width == 2 {
        out.push(0x66);
    }
    let imm = if width == 2 { i32::from(imm as i16) } else { imm };
    if let Ok(short) = i8::try_from(imm) {
        emit_mem_op(out, width == 8, &[0x83], sub, mem);
        out.push(short as u8);
    } else {
        emit_mem_op(out, width == 8, &[0x81], sub, mem);
        out.extend_from_slice(&imm.to_le_bytes()[..usize::from(width.min(4))]);
    }
}

#[inline]
pub(super) fn canonicalize_sib_base_idx(
    base: u8,
    idx: Option<(u8, u8)>,
    disp: i32,
) -> (u8, Option<(u8, u8)>) {
    // Avoid `mod=01 disp8=0` (1 extra byte AND slow 3-source LEA on Zen 4 / Intel)
    // when `base` is `rbp`/`r13` (`base & 7 == 5`), `disp == 0`, and `scale == 1`.
    if disp == 0
        && (base & 7) == 5
        && let Some((ir, 1)) = idx
        && (ir & 7) != 5
        && ir != 4
    {
        (ir, Some((base, 1)))
    } else {
        (base, idx)
    }
}

pub(super) fn emit_mem_op_byte(bytes: &mut Vec<u8>, opcodes: &[u8], reg: u8, mem: MemOp) {
    let raw_base = phys(mem.base) as u8;
    let raw_idx = mem.index.map(|(ir, sc)| (phys(ir) as u8, sc));
    let (base, idx) = canonicalize_sib_base_idx(raw_base, raw_idx, mem.disp);
    let idx_num = idx.map_or(0, |(r, _)| r);
    let rex = 0x40
        | (if reg >= 8 { 4 } else { 0 })
        | (if idx_num >= 8 { 2 } else { 0 })
        | (if base >= 8 { 1 } else { 0 });
    if rex != 0x40 || (4..=7).contains(&reg) {
        bytes.push(rex);
    }
    bytes.extend_from_slice(opcodes);
    emit_modrm_sib_disp(bytes, reg, base, idx, mem.disp);
}

pub(super) fn emit_mem_op(bytes: &mut Vec<u8>, rex_w: bool, opcodes: &[u8], reg: u8, mem: MemOp) {
    let raw_base = phys(mem.base) as u8;
    let raw_idx = mem.index.map(|(ir, sc)| (phys(ir) as u8, sc));
    let (base, idx) = canonicalize_sib_base_idx(raw_base, raw_idx, mem.disp);
    let idx_num = idx.map_or(0, |(r, _)| r);

    emit_rex(bytes, rex_w, reg, idx_num, base);
    bytes.extend_from_slice(opcodes);
    emit_modrm_sib_disp(bytes, reg, base, idx, mem.disp);
}

pub(super) fn emit_modrm_sib_disp(
    bytes: &mut Vec<u8>,
    reg: u8,
    base: u8,
    idx: Option<(u8, u8)>,
    disp: i32,
) {
    emit_modrm_mem(bytes, reg, base, idx, disp, false);
}

pub(super) fn cc_code(cc: CondCode) -> u8 {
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

#[cfg(test)]
mod tests {
    use super::*;

    // Decode the emitted instructions for eax <- eax/r9d. The MIR evaluator
    // masks operands before scanning, so it can't catch a wrong sentinel or
    // destructive register reuse in the encoder.
    fn scan(code: &[u8], input: u32, same: bool, bmi1: bool) -> u32 {
        let mut eax = if same { input } else { 0xdead_beef };
        let mut code = match code {
            [0x44, 0x89, 0xc8, rest @ ..] => { // mov eax, r9d
                assert!(!same);
                eax = input;
                rest
            }
            [0x31, 0xc0, rest @ ..] => { // xor eax, eax
                eax = 0;
                rest
            }
            _ => code,
        };
        if let [0x0d, a, b, c, d, rest @ ..] = code { // or eax, imm32
            eax |= u32::from_le_bytes([*a, *b, *c, *d]);
            code = rest;
        }
        if bmi1 {
            code = code.strip_prefix(&[0xf3]).expect("missing TZCNT prefix");
        }
        let operand = match code {
            [0x0f, 0xbc, 0xc0] => eax,
            [0x41, 0x0f, 0xbc, 0xc1] if !same => input,
            _ => panic!("unexpected scan: {code:02x?}"),
        };
        assert_ne!(operand, 0, "BSF on zero is undefined");
        operand.trailing_zeros()
    }

    #[test]
    fn narrow_cttz_ignores_high_bits_and_handles_zero() {
        for bits in [8, 16] {
            let mask = (1u32 << bits) - 1;
            for src in [PReg::Rax, PReg::R9] {
                for bmi1 in [false, true] {
                    for nonzero in [false, true] {
                        let mut code = Vec::new();
                        emit_bit_op(
                            &mut code, BitCountKind::TrailingZeros, bits, PReg::Rax, src,
                            nonzero, false, bmi1, false,
                        );
                        for low in u32::from(nonzero)..=mask {
                            let expected = low.trailing_zeros().min(u32::from(bits));
                            for high in [0, u32::MAX, 0xa5a5_5a5a] {
                                let word = low | (high & !mask);
                                assert_eq!(scan(&code, word, src == PReg::Rax, bmi1), expected);
                            }
                        }
                    }
                }
            }
        }
    }

    // Decode the hot extended-register form, r8d <- r8d/eax. A 64-bit SHL,
    // a stale high bit, or a mispositioned sentinel changes the observed count.
    fn leading_scan(code: &[u8], input: u32, same: bool, lzcnt: bool) -> u32 {
        let code = if same {
            code
        } else {
            code.strip_prefix(&[0x41, 0x89, 0xc0]).expect("mov r8d, eax")
        };
        let [0x41, 0xc1, 0xe0, shift, tail @ ..] = code else {
            panic!("missing shl r8d, imm8: {code:02x?}");
        };
        let mut operand = input << *shift;
        let rest = match tail {
            [0x41, 0x81, 0xc8, a, b, c, d, rest @ ..] => {
                operand |= u32::from_le_bytes([*a, *b, *c, *d]); // or r8d, imm32
                rest
            }
            _ => tail,
        };
        if lzcnt {
            assert_eq!(rest, [0xf3, 0x45, 0x0f, 0xbd, 0xc0]); // lzcnt r8d, r8d
            operand.leading_zeros()
        } else {
            assert_ne!(operand, 0, "BSR on zero is undefined");
            let [0x45, 0x0f, 0xbd, 0xc0, 0x41, 0x83, 0xf0, imm] = rest else {
                panic!("expected bsr r8d, r8d; xor r8d, imm8: {rest:02x?}");
            };
            operand.ilog2() ^ u32::from(*imm)
        }
    }

    #[test]
    fn narrow_ctlz_ignores_high_bits_and_handles_zero() {
        for bits in [8, 16] {
            let mask = (1u32 << bits) - 1;
            for src in [PReg::R8, PReg::Rax] {
                for lzcnt in [false, true] {
                    for nonzero in [false, true] {
                        let mut code = Vec::new();
                        emit_bit_op(
                            &mut code, BitCountKind::LeadingZeros, bits, PReg::R8, src,
                            nonzero, false, false, lzcnt,
                        );
                        for low in u32::from(nonzero)..=mask {
                            let expected = if bits == 8 {
                                (low as u8).leading_zeros()
                            } else {
                                (low as u16).leading_zeros()
                            };
                            for high in [0, u32::MAX, 0xa5a5_5a5a] {
                                let word = low | (high & !mask);
                                assert_eq!(leading_scan(&code, word, src == PReg::R8, lzcnt), expected);
                            }
                        }
                    }
                }
            }
        }
    }
}

