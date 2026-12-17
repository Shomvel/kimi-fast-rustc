// Ported from 0xtlt/forge (https://github.com/0xtlt/forge), crates/forge-x86_64/src/asm.rs.
// Licensed under MIT OR Apache-2.0.

//! Inline `asm!` descriptor carried in synthetic `__kfrc_x86_asm_<desc>` callee symbols
//! and emitted directly in place by `kfrc-cfg-x64`.

use kfrc_body::CodeRelocationKind;

use crate::isel::PReg;

pub const GPRS: [&str; 16] = [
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
pub const R8H: [&str; 4] = ["ah", "ch", "dh", "bh"];

/// Assembly names are indexed by hardware register number, including
/// RSP/RBP. Each allocator applies its own register exclusions.
pub fn gpr_name(index: usize, modifier: char) -> Option<&'static str> {
    match modifier {
        'r' => GPRS.get(index),
        'e' => R32.get(index),
        'x' => R16.get(index),
        'l' => R8L.get(index),
        'h' => R8H.get(index),
        _ => None,
    }.copied()
}

/// Parse a lowercase GPR name. High-byte aliases need separate handling
/// because their register codes conflict with REX prefixes.
pub fn gpr_encoding(name: &str) -> Option<(u8, u8)> {
    for (names, bytes) in [(&GPRS, 8), (&R32, 4), (&R16, 2), (&R8L, 1)] {
        if let Some(n) = names.iter().position(|&s| s == name) {
            return Some((n as u8, bytes));
        }
    }
    None
}

pub fn fixed_instruction(mnemonic: &str) -> Option<&'static [u8]> {
    Some(match mnemonic {
        "nop" => &[0x90],
        "pause" => &[0xF3, 0x90],
        "lfence" => &[0x0F, 0xAE, 0xE8],
        "mfence" => &[0x0F, 0xAE, 0xF0],
        "sfence" => &[0x0F, 0xAE, 0xF8],
        "rdtsc" => &[0x0F, 0x31],
        "rdtscp" => &[0x0F, 0x01, 0xF9],
        "cpuid" => &[0x0F, 0xA2],
        "xgetbv" => &[0x0F, 0x01, 0xD0],
        "syscall" => &[0x0F, 0x05],
        "ud2" => &[0x0F, 0x0B],
        "int3" => &[0xCC],
        "cld" => &[0xFC],
        "std" => &[0xFD],
        "vzeroupper" => &[0xC5, 0xF8, 0x77],
        _ => return None,
    })
}

/// Callee symbol prefix carrying an assembled x86-64 inline asm descriptor.
pub const X86_ASM_PREFIX: &str = "__kfrc_x86_asm_";

/// Maximum code alignment requested by an inline asm block (bytes of NOP padding <= align - 1).
pub const X86_ASM_MAX_ALIGN: u32 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsmArg {
    /// Input value placed in this GPR before the asm bytes run (`bits`: 32 or 64).
    Gpr { reg: PReg, is_32: bool },
    /// A `SymbolAddr` operand referenced by one or more relocations inside `code`.
    Sym,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AsmRet {
    pub reg: PReg,
    pub is_32: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AsmReloc {
    pub offset: u32,
    pub kind: CodeRelocationKind,
    pub arg: usize,
    pub addend: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AsmDesc {
    pub code: Vec<u8>,
    pub args: Vec<AsmArg>,
    pub rets: Vec<AsmRet>,
    pub clobbers: Vec<PReg>,
    /// Bitmask of XMM/YMM/ZMM registers clobbered (`kx<n>` tokens).
    pub xmm_clobber_mask: u16,
    pub relocs: Vec<AsmReloc>,
    /// True if the asm did not specify `nostack` (needs 16B-aligned stack frame).
    pub stack: bool,
    /// Power-of-two code alignment in `2..=X86_ASM_MAX_ALIGN` (0 = unaligned).
    pub align: u32,
}

fn parse_gpr(s: &str) -> Option<PReg> {
    let n: u8 = s.parse().ok().filter(|&n| n < 16)?;
    let p = PReg::from_u8(n);
    (p != PReg::Rsp && p != PReg::Rbp).then_some(p)
}

fn parse_int(s: &str) -> Option<i64> {
    match s.strip_prefix('m') {
        Some(n) => n.parse::<i64>().ok().map(|n| -n),
        None => s.parse().ok(),
    }
}

/// Format an `AsmDesc` into a callee symbol name `__kfrc_x86_asm_<hex>_...`.
pub fn format_symbol(desc: &AsmDesc) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(X86_ASM_PREFIX.len() + desc.code.len() * 2 + 32);
    s.push_str(X86_ASM_PREFIX);
    for &b in &desc.code {
        let _ = write!(s, "{b:02x}");
    }
    for a in &desc.args {
        match *a {
            AsmArg::Gpr { reg, is_32 } => {
                let _ = write!(s, "_i{}{}", if is_32 { 'l' } else { 'q' }, reg as u8);
            }
            AsmArg::Sym => s.push_str("_s"),
        }
    }
    for r in &desc.rets {
        let _ = write!(s, "_o{}{}", if r.is_32 { 'l' } else { 'q' }, r.reg as u8);
    }
    for &c in &desc.clobbers {
        let _ = write!(s, "_kg{}", c as u8);
    }
    for r in &desc.relocs {
        let kc = match r.kind {
            CodeRelocationKind::Call => 'c',
            CodeRelocationKind::PcRelative => 'p',
            CodeRelocationKind::GotPcRelative => 'g',
            _ => 'p',
        };
        if r.addend < 0 {
            let _ = write!(s, "_r{}{kc}{}am{}", r.offset, r.arg, -r.addend);
        } else {
            let _ = write!(s, "_r{}{kc}{}a{}", r.offset, r.arg, r.addend);
        }
    }
    if desc.stack {
        s.push_str("_t");
    }
    if desc.align >= 2 {
        let _ = write!(s, "_a{}", desc.align);
    }
    s
}

/// Parse the descriptor portion after [`X86_ASM_PREFIX`].
pub fn parse(desc: &str) -> Option<AsmDesc> {
    let mut tokens = desc.split('_');
    let hex = tokens.next()?.as_bytes();
    if hex.len() % 2 != 0 {
        return None;
    }
    let code = hex
        .chunks(2)
        .map(|c| u8::from_str_radix(std::str::from_utf8(c).ok()?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    let mut d = AsmDesc {
        code,
        ..Default::default()
    };
    for tok in tokens {
        let (head, rest) = tok.split_at_checked(1)?;
        match head {
            "i" | "o" => {
                let is_32 = match *rest.as_bytes().first()? {
                    b'l' => true,
                    b'q' => false,
                    _ => return None,
                };
                let reg = parse_gpr(&rest[1..])?;
                if head == "i" {
                    d.args.push(AsmArg::Gpr { reg, is_32 });
                } else {
                    d.rets.push(AsmRet { reg, is_32 });
                }
            }
            "s" if rest.is_empty() => d.args.push(AsmArg::Sym),
            "k" => {
                match *rest.as_bytes().first()? {
                    b'g' => {
                        let reg = parse_gpr(&rest[1..])?;
                        if !d.clobbers.contains(&reg) {
                            d.clobbers.push(reg);
                        }
                    }
                    b'x' => {
                        let n: u8 = rest[1..].parse().ok().filter(|&n| n < 16)?;
                        d.xmm_clobber_mask |= 1u16 << n;
                    }
                    _ => return None,
                }
            }
            "r" => {
                let k = rest.find(|c: char| !c.is_ascii_digit())?;
                let offset: u32 = rest[..k].parse().ok()?;
                let kind = match rest.as_bytes()[k] {
                    b'c' => CodeRelocationKind::Call,
                    b'p' => CodeRelocationKind::PcRelative,
                    b'g' => CodeRelocationKind::GotPcRelative,
                    _ => return None,
                };
                let (arg, addend) = rest[k + 1..].split_once('a')?;
                d.relocs.push(AsmReloc {
                    offset,
                    kind,
                    arg: arg.parse().ok()?,
                    addend: parse_int(addend)?,
                });
            }
            "t" if rest.is_empty() => d.stack = true,
            "a" if d.align == 0 => {
                let a: u32 = rest
                    .parse()
                    .ok()
                    .filter(|a: &u32| a.is_power_of_two() && (2..=X86_ASM_MAX_ALIGN).contains(a))?;
                d.align = a;
            }
            _ => return None,
        }
    }
    let fits = |r: &AsmReloc| {
        r.offset as usize + 4 <= d.code.len() && d.args.get(r.arg) == Some(&AsmArg::Sym)
    };
    d.relocs.iter().all(fits).then_some(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_registers_relocs_and_flags() {
        let d = AsmDesc {
            code: vec![0x48, 0x8d, 0x05, 0, 0, 0, 0],
            args: vec![
                AsmArg::Gpr {
                    reg: PReg::R10,
                    is_32: false,
                },
                AsmArg::Sym,
            ],
            rets: vec![AsmRet {
                reg: PReg::Rax,
                is_32: true,
            }],
            clobbers: vec![PReg::Rdx],
            xmm_clobber_mask: 0,
            relocs: vec![AsmReloc {
                offset: 3,
                kind: CodeRelocationKind::PcRelative,
                arg: 1,
                addend: -4,
            }],
            stack: true,
            align: 16,
        };
        let sym = format_symbol(&d);
        let parsed = parse(sym.strip_prefix(X86_ASM_PREFIX).unwrap()).unwrap();
        assert_eq!(parsed, d);
    }

    #[test]
    fn rejects_invalid_descriptors() {
        for bad in ["90_iq4", "90_oq5", "90_kg4", "90_kg5", "9", "90_r0p0a0", "90_a3"] {
            assert!(parse(bad).is_none(), "{bad}");
        }
        assert_eq!(parse("f390").unwrap().code, vec![0xf3, 0x90]);
        assert!(parse("").unwrap().code.is_empty());
    }
}
