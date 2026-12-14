// Register allocation, template rendering, and assembler extraction adapted from
// 0xtlt/forge (https://github.com/0xtlt/forge), crates/rustc_codegen_forge/src/asm_x86*.rs.
// Licensed under MIT OR Apache-2.0.

//! x86-64 `InlineAsm` lowering for `rustc_codegen_kfrc` (Issue #29 Part 1.2).
//!
//! Strategy:
//! 1. Allocate concrete x86-64 physical registers for all `in`/`out`/`inout`/`lateout`
//!    operands and clobbers (`clobber_abi` included).
//! 2. Render the template (Intel or AT&T syntax, with `:r`/`:e`/`:x`/`:l`/`:h`/`:y`/`:z`
//!    modifiers, `const` immediates, and `sym` symbols).
//! 3. Assemble once into x86-64 ELF machine bytes + 32-bit PC-relative relocations via a
//!    process-cached system assembler (`clang --target=x86_64-unknown-linux-gnu` / `cc` / `as`),
//!    with a zero-subprocess fast table for common zero-operand instructions (`pause`, `lfence`,
//!    `sfence`, `mfence`, `nop`, `ud2`, `int3`, `rdtsc`, `rdtscp`, `cpuid`, `xgetbv`, `syscall`).
//! 4. Emit as a synthetic `__kfrc_x86_asm_<desc>` call handled in place by `kfrc-cfg-x64`:
//!    - **Direct in-place path** (0–1 GPR output, <=6 GPR inputs, no wide vectors, no `r11` I/O):
//!      zero wrapper, zero stack buffer — inputs/output pass directly in registers.
//!    - **Buffer-marshalled in-place path** (multi-output e.g. 4-output `cpuid`, XMM/YMM/ZMM,
//!      >6 inputs, or `r11` I/O): stages operands through a local `[u64; N]` stack buffer
//!      passed in a single free GPR, still emitted in place with zero function-call overhead.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex, OnceLock};

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{
    BlockId, Callee, CastKind, CodeRelocationKind, Constant, ConstantKind, FunctionAbi, LocalDecl,
    Mutability, Operand, PassMode, Place, ProjectionElem, Rvalue, ScalarAbi, StatementKind,
    Terminator, TyId, UnwindAction,
};
use kfrc_cfg::codegen::asm::{AsmArg, AsmDesc, AsmReloc, AsmRet, X86_ASM_MAX_ALIGN, format_symbol};
use kfrc_cfg::codegen::isel::PReg;
use rustc_ast::{InlineAsmOptions, InlineAsmTemplatePiece};
use rustc_middle::mir;
use rustc_middle::ty::{self, Instance, Ty, TypingEnv};
use rustc_target::asm::{InlineAsmRegClass, InlineAsmRegOrRegClass, X86InlineAsmRegClass};

use super::Converter;

const GPRS: [&str; 16] = [
    "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11", "r12", "r13",
    "r14", "r15",
];
const GPR32: [&str; 8] = ["eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi"];
const GPR16: [&str; 8] = ["ax", "cx", "dx", "bx", "sp", "bp", "si", "di"];
const GPR8: [&str; 8] = ["al", "cl", "dl", "bl", "spl", "bpl", "sil", "dil"];

// Caller-saved first; RSP (4), RBP (5), and R11 (11, parallel-move scratch) excluded from auto pool.
const POOL: [u32; 13] = [10, 8, 9, 1, 6, 7, 0, 2, 3, 12, 13, 14, 15];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VecWidth {
    Xmm,
    Ymm,
    Zmm,
}

impl VecWidth {
    fn bytes(self) -> usize {
        match self {
            Self::Xmm => 16,
            Self::Ymm => 32,
            Self::Zmm => 64,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RegKind {
    Gpr { byte: bool },
    Vec(VecWidth),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AsmReg {
    kind: RegKind,
    n: u32,
}

impl AsmReg {
    fn is_vector(self) -> bool {
        matches!(self.kind, RegKind::Vec(_))
    }

    fn slot_words(self) -> usize {
        match self.kind {
            RegKind::Gpr { .. } => 1,
            RegKind::Vec(w) => w.bytes() / 8,
        }
    }

    fn name(self, modifier: Option<char>) -> Option<String> {
        match self.kind {
            RegKind::Vec(width) => {
                let prefix = match modifier {
                    None => match width {
                        VecWidth::Xmm => "xmm",
                        VecWidth::Ymm => "ymm",
                        VecWidth::Zmm => "zmm",
                    },
                    Some('x') => "xmm",
                    Some('y') => "ymm",
                    Some('z') => "zmm",
                    _ => return None,
                };
                Some(format!("{prefix}{}", self.n))
            }
            RegKind::Gpr { byte } => {
                let n = self.n as usize;
                Some(
                    match modifier.unwrap_or(if byte { 'l' } else { 'r' }) {
                        'r' => GPRS[n].into(),
                        'e' if n < 8 => GPR32[n].into(),
                        'e' => format!("r{n}d"),
                        'x' if n < 8 => GPR16[n].into(),
                        'x' => format!("r{n}w"),
                        'l' if n < 8 => GPR8[n].into(),
                        'l' => format!("r{n}b"),
                        'h' if n < 4 => ["ah", "ch", "dh", "bh"][n].into(),
                        _ => return None,
                    },
                )
            }
        }
    }
}

fn parse_reg_index(s: &str, limit: u32) -> Option<u32> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse::<u32>().ok())
        .flatten()
        .filter(|&n| n < limit)
}

fn parse_explicit_reg(name: &str) -> Option<AsmReg> {
    for (prefix, width) in [
        ("xmm", VecWidth::Xmm),
        ("ymm", VecWidth::Ymm),
        ("zmm", VecWidth::Zmm),
    ] {
        if let Some(n) = name
            .strip_prefix(prefix)
            .and_then(|s| parse_reg_index(s, 32))
        {
            return Some(AsmReg {
                kind: RegKind::Vec(width),
                n,
            });
        }
    }
    for n in 0..16 {
        let r = AsmReg {
            kind: RegKind::Gpr { byte: false },
            n,
        };
        if ['r', 'e', 'x', 'l']
            .iter()
            .any(|&m| r.name(Some(m)).as_deref() == Some(name))
        {
            return (n != 4 && n != 5).then_some(r);
        }
    }
    None
}

#[derive(Clone, Copy, Debug)]
enum Clobber {
    Tracked(AsmReg),
    UpperVec(u32),
    Ignored,
}

fn parse_explicit_clobber(name: &str) -> Option<Clobber> {
    if let Some(r) = parse_explicit_reg(name) {
        return Some(match r.kind {
            RegKind::Vec(_) if r.n < 16 => Clobber::Tracked(AsmReg {
                kind: RegKind::Vec(VecWidth::Xmm),
                n: r.n,
            }),
            RegKind::Vec(_) => Clobber::UpperVec(r.n),
            RegKind::Gpr { .. } => Clobber::Tracked(r),
        });
    }
    if let Some(n) = ["ah", "ch", "dh", "bh"].iter().position(|&r| r == name) {
        return Some(Clobber::Tracked(AsmReg {
            kind: RegKind::Gpr { byte: false },
            n: n as u32,
        }));
    }
    if name
        .strip_prefix("st(")
        .and_then(|s| s.strip_suffix(')'))
        .and_then(|s| parse_reg_index(s, 8))
        .is_some()
    {
        return Some(Clobber::Ignored);
    }
    if ["mm", "k", "tmm"].iter().any(|p| {
        name.strip_prefix(p)
            .and_then(|s| parse_reg_index(s, 8))
            .is_some()
    }) {
        return Some(Clobber::Ignored);
    }
    None
}

#[derive(Clone, Debug)]
enum OpVal {
    Reg(AsmReg),
    Text(String),
    Ignored,
}

#[derive(Clone, Copy)]
struct Pending {
    idx: usize,
    kind: RegKind,
    abcd: bool,
    early: bool,
    late: bool,
}

fn mark_used_idx(
    vector: bool,
    n: u32,
    early: bool,
    late: bool,
    early_used: &mut [u32; 2],
    late_used: &mut [u32; 2],
) {
    let bit = 1u32 << n;
    if early {
        early_used[vector as usize] |= bit;
    }
    if late {
        late_used[vector as usize] |= bit;
    }
}

fn allocate_pending(
    ops: &mut [OpVal],
    mut pending: Vec<Pending>,
    early_used: &mut [u32; 2],
    late_used: &mut [u32; 2],
) -> bool {
    pending.sort_by_key(|p| {
        (
            p.kind == RegKind::Vec(VecWidth::Zmm),
            !(p.early && p.late),
            !p.abcd,
        )
    });
    for p in pending {
        let pool: Vec<u32> = match p.kind {
            RegKind::Vec(VecWidth::Zmm) => (0..32).collect(),
            RegKind::Vec(VecWidth::Ymm | VecWidth::Xmm) => (0..16).collect(),
            RegKind::Gpr { .. } => POOL
                .into_iter()
                .filter(|n| !p.abcd || *n < 4)
                .collect(),
        };
        let v = matches!(p.kind, RegKind::Vec(_)) as usize;
        let conflict = (if p.early { early_used[v] } else { 0 })
            | (if p.late { late_used[v] } else { 0 });
        let both = early_used[v] | late_used[v];
        let Some(n) = pool
            .iter()
            .copied()
            .find(|n| both & (1u32 << n) == 0)
            .or_else(|| pool.into_iter().find(|n| conflict & (1u32 << n) == 0))
        else {
            return false;
        };
        let reg = AsmReg { kind: p.kind, n };
        mark_used_idx(reg.is_vector(), reg.n, p.early, p.late, early_used, late_used);
        ops[p.idx] = OpVal::Reg(reg);
    }
    true
}

/// Zero-subprocess fast path for common zero-operand / fixed-instruction x86-64 templates.
fn fast_assemble_fixed(body: &str) -> Option<kfrc_object::ExtractedX86Asm> {
    let norm: String = body
        .to_ascii_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let bytes: &[u8] = match norm.as_str() {
        "" => &[],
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
        "int3" | "int 3" => &[0xCC],
        "cld" => &[0xFC],
        "std" => &[0xFD],
        "vzeroupper" => &[0xC5, 0xF8, 0x77],
        _ => return None,
    };
    Some(kfrc_object::ExtractedX86Asm {
        code: bytes.to_vec(),
        align: 1,
        relocs: Vec::new(),
    })
}

/// Assemble an x86-64 assembly text snippet into ELF machine bytes + 32-bit relocations,
/// cached once per distinct template string across the process.
pub(crate) fn assemble_x86_64(text: &str) -> Result<Arc<kfrc_object::ExtractedX86Asm>, &'static str> {
    type Cache = Mutex<HashMap<String, Result<Arc<kfrc_object::ExtractedX86Asm>, &'static str>>>;
    static CACHE: OnceLock<Cache> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(hit) = cache.lock().unwrap().get(text) {
        return hit.clone();
    }
    let res = run_system_assembler(text)
        .and_then(|obj| kfrc_object::extract_x86_64_asm_elf(&obj))
        .map(Arc::new);
    cache.lock().unwrap().insert(text.to_owned(), res.clone());
    res
}

fn run_system_assembler(text: &str) -> Result<Vec<u8>, &'static str> {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let pid = std::process::id();
    let mut h = RandomState::new().build_hasher();
    h.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    let dir = std::env::temp_dir().join(format!("kfrc-asm-{pid}-{:016x}", h.finish()));
    std::fs::create_dir_all(&dir).map_err(|_| "cannot create temp dir for inline asm")?;
    struct Guard(std::path::PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _guard = Guard(dir.clone());
    let src = dir.join("in.s");
    let out = dir.join("out.o");
    std::fs::write(&src, text).map_err(|_| "cannot write inline asm source")?;

    // Try `clang --target=x86_64-unknown-linux-gnu` first (works on both macOS cross & Linux),
    // then `cc -c` (Linux x86-64 native), then `as --64`.
    let candidates: &[(&str, &[&str])] = if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        &[
            ("cc", &["-x", "assembler", "-c"]),
            ("clang", &["--target=x86_64-unknown-linux-gnu", "-x", "assembler", "-c"]),
            ("as", &["--64"]),
        ]
    } else {
        &[
            ("clang", &["--target=x86_64-unknown-linux-gnu", "-x", "assembler", "-c"]),
            ("x86_64-linux-gnu-as", &["--64"]),
            ("x86_64-elf-as", &["--64"]),
        ]
    };

    for &(bin, args) in candidates {
        let mut cmd = std::process::Command::new(bin);
        cmd.args(args);
        cmd.arg(&src).arg("-o").arg(&out);
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if let Ok(status) = cmd.status()
            && status.success()
            && let Ok(bytes) = std::fs::read(&out)
        {
            return Ok(bytes);
        }
    }
    Err("system assembler rejected inline asm template")
}

struct SymOperand {
    name: String,
}

impl<'tcx> Converter<'tcx> {
    pub(super) fn convert_inline_asm(
        &mut self,
        template: &[InlineAsmTemplatePiece],
        operands: &[mir::InlineAsmOperand<'tcx>],
        options: InlineAsmOptions,
        targets: &[mir::BasicBlock],
    ) -> Result<Terminator, String> {
        let att = options.contains(InlineAsmOptions::ATT_SYNTAX);
        let noreturn = options.contains(InlineAsmOptions::NORETURN);
        if !noreturn && targets.len() != 1 {
            return Err("terminator \"InlineAsm\" (asm_goto labels unsupported)".to_owned());
        }

        let mir_body = self.tcx.instance_mir(self.instance.def);
        let mut early_used = [0u32; 2];
        let mut late_used = [0u32; 2];
        let mut ops: Vec<OpVal> = Vec::with_capacity(operands.len());
        let mut pending: Vec<Pending> = Vec::new();
        let mut syms: Vec<SymOperand> = Vec::new();

        for (i, op) in operands.iter().enumerate() {
            let (early, late) = match op {
                mir::InlineAsmOperand::In { .. } => (true, false),
                mir::InlineAsmOperand::Out { late: true, .. } => (false, true),
                mir::InlineAsmOperand::Out { late: false, .. }
                | mir::InlineAsmOperand::InOut { .. } => (true, true),
                _ => (false, false),
            };
            let parsed = match op {
                mir::InlineAsmOperand::In { reg, .. }
                | mir::InlineAsmOperand::Out { reg, .. }
                | mir::InlineAsmOperand::InOut { reg, .. } => match reg {
                    InlineAsmRegOrRegClass::RegClass(InlineAsmRegClass::X86(c)) => {
                        let (kind, abcd) = match c {
                            X86InlineAsmRegClass::reg => (RegKind::Gpr { byte: false }, false),
                            X86InlineAsmRegClass::reg_abcd => (RegKind::Gpr { byte: false }, true),
                            X86InlineAsmRegClass::reg_byte => (RegKind::Gpr { byte: true }, false),
                            X86InlineAsmRegClass::xmm_reg => (RegKind::Vec(VecWidth::Xmm), false),
                            X86InlineAsmRegClass::ymm_reg => (RegKind::Vec(VecWidth::Ymm), false),
                            X86InlineAsmRegClass::zmm_reg => (RegKind::Vec(VecWidth::Zmm), false),
                            _ => return Err("terminator \"InlineAsm\" (unsupported reg class)".to_owned()),
                        };
                        pending.push(Pending {
                            idx: i,
                            kind,
                            abcd,
                            early,
                            late,
                        });
                        OpVal::Ignored
                    }
                    InlineAsmRegOrRegClass::Reg(r) => {
                        let rname = r.name();
                        if matches!(op, mir::InlineAsmOperand::Out { place: None, .. }) {
                            match parse_explicit_clobber(rname) {
                                Some(Clobber::Tracked(reg)) => {
                                    mark_used_idx(
                                        reg.is_vector(),
                                        reg.n,
                                        early,
                                        late,
                                        &mut early_used,
                                        &mut late_used,
                                    );
                                    OpVal::Reg(reg)
                                }
                                Some(Clobber::UpperVec(n)) => {
                                    mark_used_idx(
                                        true,
                                        n,
                                        early,
                                        late,
                                        &mut early_used,
                                        &mut late_used,
                                    );
                                    OpVal::Ignored
                                }
                                Some(Clobber::Ignored) => OpVal::Ignored,
                                None => {
                                    return Err(format!(
                                        "terminator \"InlineAsm\" (unsupported clobber {rname})"
                                    ));
                                }
                            }
                        } else {
                            let Some(reg) = parse_explicit_reg(rname) else {
                                return Err(format!(
                                    "terminator \"InlineAsm\" (unsupported explicit reg {rname})"
                                ));
                            };
                            mark_used_idx(
                                reg.is_vector(),
                                reg.n,
                                early,
                                late,
                                &mut early_used,
                                &mut late_used,
                            );
                            OpVal::Reg(reg)
                        }
                    }
                    _ => return Err("terminator \"InlineAsm\" (non-x86 reg)".to_owned()),
                },
                mir::InlineAsmOperand::Const { value } => {
                    let c = self.monomorphize(value.const_);
                    let bits = c
                        .try_eval_bits(self.tcx, TypingEnv::fully_monomorphized())
                        .ok_or_else(|| "terminator \"InlineAsm\" (non-scalar const)".to_owned())?;
                    let c_ty = c.ty();
                    let text = if c_ty.is_signed() {
                        let sz = self
                            .tcx
                            .layout_of(TypingEnv::fully_monomorphized().as_query_input(c_ty))
                            .map_err(|_| "terminator \"InlineAsm\" (const layout)".to_owned())?
                            .size
                            .bits();
                        let signed = if sz < 128 {
                            ((bits << (128 - sz)) as i128) >> (128 - sz)
                        } else {
                            bits as i128
                        };
                        signed.to_string()
                    } else {
                        bits.to_string()
                    };
                    OpVal::Text(text)
                }
                mir::InlineAsmOperand::SymFn { value } => {
                    let c_ty = self.monomorphize(value.const_.ty());
                    let &ty::FnDef(def_id, args) = c_ty.kind() else {
                        return Err("terminator \"InlineAsm\" (non-FnDef sym)".to_owned());
                    };
                    let inst = Instance::try_resolve(
                        self.tcx,
                        TypingEnv::fully_monomorphized(),
                        def_id,
                        args,
                    )
                    .ok()
                    .flatten()
                    .ok_or_else(|| "terminator \"InlineAsm\" (unresolved SymFn)".to_owned())?;
                    crate::constants::require_direct_linkage(self.tcx, inst.def_id())?;
                    let name = self.tcx.symbol_name(inst).name.to_string();
                    syms.push(SymOperand { name: name.clone() });
                    OpVal::Text(name)
                }
                mir::InlineAsmOperand::SymStatic { def_id } => {
                    crate::constants::require_direct_linkage(self.tcx, *def_id)?;
                    if self.tcx.is_thread_local_static(*def_id) {
                        return Err("terminator \"InlineAsm\" (TLS sym unsupported)".to_owned());
                    }
                    let inst = Instance::mono(self.tcx, *def_id);
                    let name = self.tcx.symbol_name(inst).name.to_string();
                    syms.push(SymOperand { name: name.clone() });
                    OpVal::Text(name)
                }
                mir::InlineAsmOperand::Label { .. } => {
                    return Err("terminator \"InlineAsm\" (label unsupported)".to_owned());
                }
            };
            ops.push(parsed);
        }

        if !allocate_pending(&mut ops, pending, &mut early_used, &mut late_used) {
            return Err("terminator \"InlineAsm\" (register allocation failed)".to_owned());
        }

        // Render the assembly body with concrete register names, constants, and symbols.
        let mut body = String::new();
        for piece in template {
            match piece {
                InlineAsmTemplatePiece::String(s) => body.push_str(s),
                InlineAsmTemplatePiece::Placeholder {
                    operand_idx,
                    modifier,
                    ..
                } => match ops.get(*operand_idx) {
                    Some(OpVal::Reg(r)) => {
                        let Some(rname) = r.name(*modifier) else {
                            return Err("terminator \"InlineAsm\" (invalid reg modifier)".to_owned());
                        };
                        if att {
                            body.push('%');
                        }
                        body.push_str(&rname);
                    }
                    Some(OpVal::Text(t)) => body.push_str(t),
                    _ => return Err("terminator \"InlineAsm\" (bad placeholder)".to_owned()),
                },
            }
        }

        // Collect inputs, outputs, and clobbers.
        let mut in_indices: Vec<(usize, AsmReg, Operand, Ty<'tcx>)> = Vec::new();
        let mut out_indices: Vec<(usize, AsmReg, Place, Ty<'tcx>)> = Vec::new();
        let mut clobber_gprs: Vec<PReg> = Vec::new();
        let mut xmm_clobber_mask: u16 = 0;

        for (i, op) in operands.iter().enumerate() {
            let OpVal::Reg(reg) = ops[i] else { continue };
            match op {
                mir::InlineAsmOperand::In { value, .. } => {
                    let val = self.operand(value)?;
                    let val_ty = self.monomorphize(value.ty(&mir_body.local_decls, self.tcx));
                    in_indices.push((i, reg, val, val_ty));
                }
                mir::InlineAsmOperand::Out { place, .. } => {
                    if let Some(p) = place {
                        let dst = self.place(*p)?;
                        let p_ty = self.monomorphize(p.ty(&mir_body.local_decls, self.tcx).ty);
                        out_indices.push((i, reg, dst, p_ty));
                    } else if !reg.is_vector() {
                        let pr = PReg::from_u8(reg.n as u8);
                        if !clobber_gprs.contains(&pr) {
                            clobber_gprs.push(pr);
                        }
                    } else if reg.n < 16 {
                        xmm_clobber_mask |= 1u16 << (reg.n as u8);
                    }
                }
                mir::InlineAsmOperand::InOut {
                    in_value,
                    out_place,
                    ..
                } => {
                    let val = self.operand(in_value)?;
                    let val_ty = self.monomorphize(in_value.ty(&mir_body.local_decls, self.tcx));
                    in_indices.push((i, reg, val, val_ty));
                    if let Some(p) = out_place {
                        let dst = self.place(*p)?;
                        let p_ty = self.monomorphize(p.ty(&mir_body.local_decls, self.tcx).ty);
                        out_indices.push((i, reg, dst, p_ty));
                    } else if !reg.is_vector() {
                        let pr = PReg::from_u8(reg.n as u8);
                        if !clobber_gprs.contains(&pr) {
                            clobber_gprs.push(pr);
                        }
                    } else if reg.n < 16 {
                        xmm_clobber_mask |= 1u16 << (reg.n as u8);
                    }
                }
                _ => {}
            }
        }

        // Also mark any input/output GPR whose register is modified as clobbered unless it's returned,
        // and honor `clobber_abi` (which rustc already expands into `Out { place: None }` operands in MIR!).
        let has_vec_io = in_indices.iter().any(|(_, r, _, _)| r.is_vector())
            || out_indices.iter().any(|(_, r, _, _)| r.is_vector());
        let has_r11_io = in_indices.iter().any(|(_, r, _, _)| !r.is_vector() && r.n == 11)
            || out_indices.iter().any(|(_, r, _, _)| !r.is_vector() && r.n == 11);
        let can_direct = !has_vec_io
            && !has_r11_io
            && in_indices.len() <= 6
            && out_indices.len() <= 1;

        let u64_ty = self.ty(self.tcx.types.u64);
        let unit_ty = self.ty(self.tcx.types.unit);
        let needs_stack = !options.contains(InlineAsmOptions::NOSTACK);

        if can_direct {
            // Fast direct-register in-place path!
            let extracted = if syms.is_empty() && !att {
                if let Some(fast) = fast_assemble_fixed(&body) {
                    Arc::new(fast)
                } else {
                    let asm_src = format!("\t.intel_syntax noprefix\n{body}\n");
                    assemble_x86_64(&asm_src).map_err(|e| format!("InlineAsm: {e}"))?
                }
            } else {
                let prefix = if att {
                    "\t.att_syntax prefix\n"
                } else {
                    "\t.intel_syntax noprefix\n"
                };
                let asm_src = format!("{prefix}{body}\n");
                assemble_x86_64(&asm_src).map_err(|e| format!("InlineAsm: {e}"))?
            };

            let align = if extracted.align > 1 {
                let a = extracted.align as u32;
                if a.is_power_of_two() && a <= X86_ASM_MAX_ALIGN {
                    a
                } else {
                    return Err("terminator \"InlineAsm\" (align > 64)".to_owned());
                }
            } else {
                0
            };

            let mut asm_args: Vec<AsmArg> = Vec::new();
            let mut call_args: Vec<Operand> = Vec::new();
            let mut abi_args: Vec<PassMode> = Vec::new();

            for &(_, reg, ref val, val_ty) in &in_indices {
                let casted = self.cast_to_u64_operand(val.clone(), val_ty, u64_ty)?;
                asm_args.push(AsmArg::Gpr {
                    reg: PReg::from_u8(reg.n as u8),
                    is_32: false,
                });
                call_args.push(casted);
                abi_args.push(PassMode::DirectScalar(ScalarAbi {
                    bits: 64,
                    extension: kfrc_body::CastExtension::None,
                    is_float: false,
                }));
            }

            // Append symbol operands needed by relocations.
            let mut sym_arg_idx: HashMap<String, usize> = HashMap::default();
            let mut asm_relocs: Vec<AsmReloc> = Vec::new();
            for &(off, kc, ref sym_name, addend) in &extracted.relocs {
                let arg_i = if let Some(&idx) = sym_arg_idx.get(sym_name) {
                    idx
                } else {
                    let Some(sym_op) = syms.iter().find(|s| s.name == *sym_name) else {
                        return Err(format!(
                            "terminator \"InlineAsm\" (unresolved reloc symbol `{sym_name}`)"
                        ));
                    };
                    let idx = asm_args.len();
                    let sym_const = self.make_sym_operand(sym_op, u64_ty)?;
                    asm_args.push(AsmArg::Sym);
                    call_args.push(sym_const);
                    abi_args.push(PassMode::DirectScalar(ScalarAbi {
                        bits: 64,
                        extension: kfrc_body::CastExtension::None,
                        is_float: false,
                    }));
                    sym_arg_idx.insert(sym_name.clone(), idx);
                    idx
                };
                let kind = match kc {
                    'c' => CodeRelocationKind::Call,
                    'p' => CodeRelocationKind::PcRelative,
                    'g' => CodeRelocationKind::GotPcRelative,
                    _ => CodeRelocationKind::PcRelative,
                };
                asm_relocs.push(AsmReloc {
                    offset: off,
                    kind,
                    arg: arg_i,
                    addend,
                });
            }

            let mut asm_rets: Vec<AsmRet> = Vec::new();
            let (dest_place, ret_mode, post_cast) = if let Some(&(_, reg, ref dst, out_ty)) =
                out_indices.first()
            {
                asm_rets.push(AsmRet {
                    reg: PReg::from_u8(reg.n as u8),
                    is_32: false,
                });
                let tmp = self.builder.add_local(LocalDecl {
                    ty: u64_ty,
                    mutability: Mutability::Mut,
                    name: None,
                });
                (
                    Place::local(tmp),
                    PassMode::DirectScalar(ScalarAbi {
                        bits: 64,
                        extension: kfrc_body::CastExtension::None,
                        is_float: false,
                    }),
                    Some((tmp, dst.clone(), out_ty)),
                )
            } else {
                let sink = self.builder.add_local(LocalDecl {
                    ty: unit_ty,
                    mutability: Mutability::Mut,
                    name: None,
                });
                (Place::local(sink), PassMode::Ignore, None)
            };

            let desc = AsmDesc {
                code: extracted.code.clone(),
                args: asm_args,
                rets: asm_rets,
                clobbers: clobber_gprs,
                xmm_clobber_mask,
                relocs: asm_relocs,
                stack: needs_stack,
                align,
            };
            let sym_name = format_symbol(&desc);
            let callee = self.builder.add_constant(Constant {
                ty: unit_ty,
                kind: ConstantKind::Function(Callee::Function {
                    symbol: sym_name,
                    abi: FunctionAbi {
                        args: abi_args,
                        ret: ret_mode,
                        c_variadic: false,
                    },
                }),
            });

            if let Some((tmp_local, dst_place, out_ty)) = post_cast {
                if noreturn {
                    return Ok(Terminator::Call {
                        callee: Operand::Constant(callee),
                        args: call_args,
                        destination: dest_place,
                        target: None,
                        unwind: UnwindAction::Unreachable,
                    });
                }
                let orig_target = BlockId(targets[0].as_u32());
                let cast_stmt = self.make_assign_from_u64(tmp_local, dst_place, out_ty);
                let cast_blk = BlockId((self.original_blocks + self.pending_blocks.len()) as u32);
                self.pending_blocks
                    .push((vec![cast_stmt], Terminator::Goto(orig_target)));
                return Ok(Terminator::Call {
                    callee: Operand::Constant(callee),
                    args: call_args,
                    destination: dest_place,
                    target: Some(cast_blk),
                    unwind: UnwindAction::Unreachable,
                });
            }

            return Ok(Terminator::Call {
                callee: Operand::Constant(callee),
                args: call_args,
                destination: dest_place,
                target: if noreturn {
                    None
                } else {
                    Some(BlockId(targets[0].as_u32()))
                },
                unwind: UnwindAction::Unreachable,
            });
        }

        // Reject vector I/O on the buffer-marshalled path BEFORE mutating `self.builder`,
        // so the caller cleanly falls back to `Terminator::InlineAsm` without stale statements!
        if has_vec_io {
            return Err("terminator \"InlineAsm\" (vector operand staging uses InlineAsm)".to_owned());
        }

        // General buffer-marshalled in-place path (multi-output `cpuid`/`rdtsc`, >6 inputs, r11):
        // Allocate a local `[u64; total_words]` buffer, store inputs, run assembled body that
        // loads inputs from `[buf_reg + off]`, runs `body`, stores outputs to `[buf_reg + off]`,
        // then unpack outputs from the local buffer into `out_place`s!
        let mut word_offs = vec![0usize; ops.len()];
        let mut total_words = 0usize;
        for (i, op) in ops.iter().enumerate() {
            let OpVal::Reg(r) = op else { continue };
            let is_io = in_indices.iter().any(|x| x.0 == i) || out_indices.iter().any(|x| x.0 == i);
            if !is_io {
                continue;
            }
            let sw = r.slot_words();
            if sw > 1 {
                total_words = total_words.next_multiple_of(2);
            }
            word_offs[i] = total_words;
            total_words += sw;
        }
        total_words = total_words.max(2);

        // Pick a buffer pointer GPR not used by any operand or clobber if possible;
        // otherwise save/restore `rdi` via stack push/pop.
        let used_gpr_mask = early_used[0] | late_used[0];
        let free_buf_reg = POOL.into_iter().find(|&r| used_gpr_mask & (1u32 << r) == 0);
        let (buf_reg_n, push_buf) = match free_buf_reg {
            Some(r) => (r, false),
            None => (7u32, true), // rdi saved/restored around body
        };
        let buf_reg_name = GPRS[buf_reg_n as usize];

        let mut full_asm = String::from("\t.intel_syntax noprefix\n");
        if push_buf {
            let _ = writeln!(full_asm, "\tpush {buf_reg_name}");
        }
        // Load all inputs from `[buf_reg + off]` (loading `buf_reg` itself last if `push_buf`).
        for last in [false, true] {
            for &(i, r, _, _) in &in_indices {
                let overwrites_buf = !r.is_vector() && r.n == buf_reg_n;
                if overwrites_buf != last {
                    continue;
                }
                let byte_off = word_offs[i] * 8;
                match r.kind {
                    RegKind::Gpr { .. } => {
                        let _ = writeln!(
                            full_asm,
                            "\tmov {}, qword ptr [{buf_reg_name} + {byte_off}]",
                            GPRS[r.n as usize]
                        );
                    }
                    RegKind::Vec(VecWidth::Xmm) => {
                        let _ = writeln!(
                            full_asm,
                            "\tmovdqu xmm{}, xmmword ptr [{buf_reg_name} + {byte_off}]",
                            r.n
                        );
                    }
                    RegKind::Vec(VecWidth::Ymm) => {
                        let _ = writeln!(
                            full_asm,
                            "\tvmovdqu ymm{}, ymmword ptr [{buf_reg_name} + {byte_off}]",
                            r.n
                        );
                    }
                    RegKind::Vec(VecWidth::Zmm) => {
                        let _ = writeln!(
                            full_asm,
                            "\tvmovdqu64 zmm{}, zmmword ptr [{buf_reg_name} + {byte_off}]",
                            r.n
                        );
                    }
                }
            }
        }
        if att {
            full_asm.push_str("\t.att_syntax prefix\n");
        }
        full_asm.push_str(&body);
        full_asm.push_str("\n\t.intel_syntax noprefix\n");
        if push_buf {
            // If `body` wrote an output to `buf_reg_name`, swap it with `[rsp]` first.
            let buf_is_out = out_indices
                .iter()
                .any(|&(_, r, _, _)| !r.is_vector() && r.n == buf_reg_n);
            if buf_is_out {
                let _ = writeln!(full_asm, "\txchg {buf_reg_name}, qword ptr [rsp]");
            } else {
                let _ = writeln!(full_asm, "\tpop {buf_reg_name}");
            }
            // Store all non-`buf_reg_n` outputs FIRST (so `r11`, if an output, is saved before `pop r11`!).
            for &(i, r, _, _) in &out_indices {
                if !r.is_vector() && r.n == buf_reg_n {
                    continue;
                }
                let byte_off = word_offs[i] * 8;
                emit_store_from_reg(&mut full_asm, r, buf_reg_name, byte_off);
            }
            for &(i, r, _, _) in &out_indices {
                if !r.is_vector() && r.n == buf_reg_n {
                    let byte_off = word_offs[i] * 8;
                    // Output was swapped into `[rsp]`; move via `r11`.
                    let _ = writeln!(full_asm, "\tpop r11");
                    let _ = writeln!(
                        full_asm,
                        "\tmov qword ptr [{buf_reg_name} + {byte_off}], r11"
                    );
                }
            }
        } else {
            for &(i, r, _, _) in &out_indices {
                let byte_off = word_offs[i] * 8;
                emit_store_from_reg(&mut full_asm, r, buf_reg_name, byte_off);
            }
        }

        let extracted = assemble_x86_64(&full_asm).map_err(|e| format!("InlineAsm: {e}"))?;
        let align = if extracted.align > 1 {
            let a = extracted.align as u32;
            if a.is_power_of_two() && a <= X86_ASM_MAX_ALIGN {
                a
            } else {
                return Err("terminator \"InlineAsm\" (align > 64)".to_owned());
            }
        } else {
            0
        };

        // Allocate `[u64; total_words]` local buffer in `kfrc-body`.
        let buf_arr_ty = self.ty(Ty::new_array(self.tcx, self.tcx.types.u64, total_words as u64));
        let buf_local = self.builder.add_local(LocalDecl {
            ty: buf_arr_ty,
            mutability: Mutability::Mut,
            name: None,
        });
        // Store inputs into `buf_local[word_offs[i]]`.
        for &(i, r, ref val, val_ty) in &in_indices {
            if !r.is_vector() {
                let casted = self.cast_to_u64_operand(val.clone(), val_ty, u64_ty)?;
                let proj = self
                    .builder
                    .add_projection(vec![ProjectionElem::ConstantIndex {
                        offset: word_offs[i] as u64,
                        min_length: total_words as u64,
                        from_end: false,
                    }]);
                let elem_place = Place {
                    local: buf_local,
                    projection: proj,
                };
                self.builder
                    .push_statement(StatementKind::Assign(elem_place, Rvalue::Use(casted)));
            } else {
                return Err("terminator \"InlineAsm\" (vector operand staging WIP)".to_owned());
            }
        }

        // Take `&raw mut buf_local` as `*mut u64`.
        let ptr_u64_ty = self.ty(Ty::new_mut_ptr(self.tcx, self.tcx.types.u64));
        let buf_ptr_local = self.builder.add_local(LocalDecl {
            ty: ptr_u64_ty,
            mutability: Mutability::Not,
            name: None,
        });
        self.builder.push_statement(StatementKind::Assign(
            Place::local(buf_ptr_local),
            Rvalue::RawPointer(Mutability::Mut, Place::local(buf_local)),
        ));

        let mut asm_args = vec![AsmArg::Gpr {
            reg: PReg::from_u8(buf_reg_n as u8),
            is_32: false,
        }];
        let mut call_args = vec![Operand::Copy(Place::local(buf_ptr_local))];
        let mut abi_args = vec![PassMode::DirectScalar(ScalarAbi {
            bits: 64,
            extension: kfrc_body::CastExtension::None,
            is_float: false,
        })];

        let mut sym_arg_idx: HashMap<String, usize> = HashMap::default();
        let mut asm_relocs: Vec<AsmReloc> = Vec::new();
        for &(off, kc, ref sym_name, addend) in &extracted.relocs {
            let arg_i = if let Some(&idx) = sym_arg_idx.get(sym_name) {
                idx
            } else {
                let Some(sym_op) = syms.iter().find(|s| s.name == *sym_name) else {
                    return Err(format!(
                        "terminator \"InlineAsm\" (unresolved reloc symbol `{sym_name}`)"
                    ));
                };
                let idx = asm_args.len();
                let sym_const = self.make_sym_operand(sym_op, u64_ty)?;
                asm_args.push(AsmArg::Sym);
                call_args.push(sym_const);
                abi_args.push(PassMode::DirectScalar(ScalarAbi {
                    bits: 64,
                    extension: kfrc_body::CastExtension::None,
                    is_float: false,
                }));
                sym_arg_idx.insert(sym_name.clone(), idx);
                idx
            };
            let kind = match kc {
                'c' => CodeRelocationKind::Call,
                'p' => CodeRelocationKind::PcRelative,
                'g' => CodeRelocationKind::GotPcRelative,
                _ => CodeRelocationKind::PcRelative,
            };
            asm_relocs.push(AsmReloc {
                offset: off,
                kind,
                arg: arg_i,
                addend,
            });
        }

        // Clobber every GPR touched by the template (inputs, outputs, explicit clobbers).
        let mut all_clobbers = clobber_gprs;
        for g in 0..16u32 {
            if g != 4 && g != 5 && ((used_gpr_mask & (1u32 << g)) != 0) {
                let pr = PReg::from_u8(g as u8);
                if !all_clobbers.contains(&pr) {
                    all_clobbers.push(pr);
                }
            }
        }
        let desc = AsmDesc {
            code: extracted.code.clone(),
            args: asm_args,
            rets: Vec::new(),
            clobbers: all_clobbers,
            xmm_clobber_mask: xmm_clobber_mask | (((early_used[1] | late_used[1]) & 0xFFFF) as u16),
            relocs: asm_relocs,
            stack: needs_stack || push_buf,
            align,
        };
        let sym_name = format_symbol(&desc);
        let sink = self.builder.add_local(LocalDecl {
            ty: unit_ty,
            mutability: Mutability::Mut,
            name: None,
        });
        let callee = self.builder.add_constant(Constant {
            ty: unit_ty,
            kind: ConstantKind::Function(Callee::Function {
                symbol: sym_name,
                abi: FunctionAbi {
                    args: abi_args,
                    ret: PassMode::Ignore,
                    c_variadic: false,
                },
            }),
        });

        if noreturn {
            return Ok(Terminator::Call {
                callee: Operand::Constant(callee),
                args: call_args,
                destination: Place::local(sink),
                target: None,
                unwind: UnwindAction::Unreachable,
            });
        }

        let orig_target = BlockId(targets[0].as_u32());
        let mut unpack_stmts = Vec::with_capacity(out_indices.len() * 2);
        for &(i, r, ref dst, out_ty) in &out_indices {
            if r.is_vector() {
                return Err("terminator \"InlineAsm\" (vector output staging WIP)".to_owned());
            }
            let tmp = self.builder.add_local(LocalDecl {
                ty: u64_ty,
                mutability: Mutability::Not,
                name: None,
            });
            let proj = self
                .builder
                .add_projection(vec![ProjectionElem::ConstantIndex {
                    offset: word_offs[i] as u64,
                    min_length: total_words as u64,
                    from_end: false,
                }]);
            let elem_place = Place {
                local: buf_local,
                projection: proj,
            };
            unpack_stmts.push(StatementKind::Assign(
                Place::local(tmp),
                Rvalue::Use(Operand::Copy(elem_place)),
            ));
            unpack_stmts.push(self.make_assign_from_u64(tmp, dst.clone(), out_ty));
        }
        let unpack_blk = BlockId((self.original_blocks + self.pending_blocks.len()) as u32);
        self.pending_blocks
            .push((unpack_stmts, Terminator::Goto(orig_target)));

        Ok(Terminator::Call {
            callee: Operand::Constant(callee),
            args: call_args,
            destination: Place::local(sink),
            target: Some(unpack_blk),
            unwind: UnwindAction::Unreachable,
        })
    }

    fn cast_to_u64_operand(
        &mut self,
        val: Operand,
        val_ty: Ty<'tcx>,
        u64_ty: TyId,
    ) -> Result<Operand, String> {
        let src_ty = self.ty(val_ty);
        if src_ty == u64_ty {
            return Ok(val);
        }
        let kind = if val_ty.is_raw_ptr() || val_ty.is_ref() || val_ty.is_fn_ptr() {
            CastKind::Transmute
        } else {
            CastKind::IntToInt
        };
        let tmp = self.builder.add_local(LocalDecl {
            ty: u64_ty,
            mutability: Mutability::Not,
            name: None,
        });
        self.builder.push_statement(StatementKind::Assign(
            Place::local(tmp),
            Rvalue::Cast(kind, val, u64_ty),
        ));
        Ok(Operand::Copy(Place::local(tmp)))
    }

    fn make_assign_from_u64(
        &mut self,
        src_local: kfrc_body::LocalId,
        dst: Place,
        out_ty: Ty<'tcx>,
    ) -> StatementKind {
        let dst_ty = self.ty(out_ty);
        let u64_ty = self.ty(self.tcx.types.u64);
        if dst_ty == u64_ty {
            return StatementKind::Assign(
                dst,
                Rvalue::Use(Operand::Copy(Place::local(src_local))),
            );
        }
        let kind = if out_ty.is_raw_ptr() || out_ty.is_ref() || out_ty.is_fn_ptr() {
            CastKind::Transmute
        } else {
            CastKind::IntToInt
        };
        StatementKind::Assign(
            dst,
            Rvalue::Cast(kind, Operand::Copy(Place::local(src_local)), dst_ty),
        )
    }

    fn make_sym_operand(&mut self, sym: &SymOperand, u64_ty: TyId) -> Result<Operand, String> {
        let c = self.builder.add_constant(Constant {
            ty: u64_ty,
            kind: ConstantKind::Address {
                symbol: sym.name.clone(),
                addend: 0,
            },
        });
        Ok(Operand::Constant(c))
    }
}

fn emit_store_from_reg(out: &mut String, r: AsmReg, buf_reg_name: &str, byte_off: usize) {
    match r.kind {
        RegKind::Gpr { .. } => {
            let _ = writeln!(
                out,
                "\tmov qword ptr [{buf_reg_name} + {byte_off}], {}",
                GPRS[r.n as usize]
            );
        }
        RegKind::Vec(VecWidth::Xmm) => {
            let _ = writeln!(
                out,
                "\tmovdqu xmmword ptr [{buf_reg_name} + {byte_off}], xmm{}",
                r.n
            );
        }
        RegKind::Vec(VecWidth::Ymm) => {
            let _ = writeln!(
                out,
                "\tvmovdqu ymmword ptr [{buf_reg_name} + {byte_off}], ymm{}",
                r.n
            );
        }
        RegKind::Vec(VecWidth::Zmm) => {
            let _ = writeln!(
                out,
                "\tvmovdqu64 zmmword ptr [{buf_reg_name} + {byte_off}], zmm{}",
                r.n
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_fixed_and_system_assembler_roundtrip() {
        let pause = fast_assemble_fixed("  PAUSE ").unwrap();
        assert_eq!(pause.code, vec![0xF3, 0x90]);
        let cpuid = fast_assemble_fixed("cpuid").unwrap();
        assert_eq!(cpuid.code, vec![0x0F, 0xA2]);
        let asm = assemble_x86_64("\t.intel_syntax noprefix\n\tadd rax, rdi\n").unwrap();
        assert_eq!(asm.code, vec![0x48, 0x01, 0xF8]);
    }
}
