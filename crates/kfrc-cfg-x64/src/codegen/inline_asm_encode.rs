//! x86-64 inline assembly encoder (`#![forbid(unsafe_code)]`):
//! 1. Zero-subprocess native encoder for hot common templates (`syscall`, `cpuid`, `xgetbv`,
//!    `div`, `test`/`cmovnz`, `mov`/`xchg`, `vfmadd213sd`/`ss`, `pcmpeqb`/`pmovmskb`, fences).
//! 2. Globally-cached external assembler fallback (`as --64` on Linux, `clang` ELF fallback on macOS)
//!    with a compact pure-safe-Rust ELF64 `.text` + `.rela.text` extractor for arbitrary x86-64 ISA.

use std::io::Write as _;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{CodeRelocation, CodeRelocationKind};

type AsmCacheEntry = (Vec<u8>, Vec<CodeRelocation>);
type AsmCache = Mutex<HashMap<(bool, String), AsmCacheEntry>>;

static ASM_CACHE: OnceLock<AsmCache> = OnceLock::new();
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Assemble a concrete x86-64 inline assembly snippet (with physical registers already substituted)
/// into raw machine bytes and ELF relocations relative to byte offset 0 of this snippet.
pub fn encode_inline_asm(rendered: &str, att_syntax: bool) -> (Vec<u8>, Vec<CodeRelocation>) {
    if let Some(bytes) = try_encode_fast(rendered, att_syntax) {
        return (bytes, Vec::new());
    }
    let cache = ASM_CACHE.get_or_init(|| Mutex::new(HashMap::default()));
    let key = (att_syntax, rendered.to_owned());
    if let Ok(guard) = cache.lock()
        && let Some(hit) = guard.get(&key)
    {
        return hit.clone();
    }
    let assembled = assemble_external(rendered, att_syntax).unwrap_or_else(|err| {
        panic!("kfrc-cfg-x64: failed to assemble inline asm `{rendered}`: {err}")
    });
    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, assembled.clone());
    }
    assembled
}

/// Parse a register token (`rax`, `eax`, `ax`, `al`, `%rax`, `xmm0`, `%xmm0`, ...).
/// Returns `(reg_num 0..15, width_bytes)` for GPRs.
fn parse_gpr(tok: &str, att: bool) -> Option<(u8, u8)> {
    let s = tok.trim();
    let s = if att { s.strip_prefix('%')? } else { s };
    let lower = s.to_ascii_lowercase();
    Some(match lower.as_str() {
        "rax" => (0, 8),
        "rcx" => (1, 8),
        "rdx" => (2, 8),
        "rbx" => (3, 8),
        "rsp" => (4, 8),
        "rbp" => (5, 8),
        "rsi" => (6, 8),
        "rdi" => (7, 8),
        "r8" => (8, 8),
        "r9" => (9, 8),
        "r10" => (10, 8),
        "r11" => (11, 8),
        "r12" => (12, 8),
        "r13" => (13, 8),
        "r14" => (14, 8),
        "r15" => (15, 8),
        "eax" => (0, 4),
        "ecx" => (1, 4),
        "edx" => (2, 4),
        "ebx" => (3, 4),
        "esp" => (4, 4),
        "ebp" => (5, 4),
        "esi" => (6, 4),
        "edi" => (7, 4),
        "r8d" => (8, 4),
        "r9d" => (9, 4),
        "r10d" => (10, 4),
        "r11d" => (11, 4),
        "r12d" => (12, 4),
        "r13d" => (13, 4),
        "r14d" => (14, 4),
        "r15d" => (15, 4),
        "ax" => (0, 2),
        "cx" => (1, 2),
        "dx" => (2, 2),
        "bx" => (3, 2),
        "sp" => (4, 2),
        "bp" => (5, 2),
        "si" => (6, 2),
        "di" => (7, 2),
        "r8w" => (8, 2),
        "r9w" => (9, 2),
        "r10w" => (10, 2),
        "r11w" => (11, 2),
        "r12w" => (12, 2),
        "r13w" => (13, 2),
        "r14w" => (14, 2),
        "r15w" => (15, 2),
        "al" => (0, 1),
        "cl" => (1, 1),
        "dl" => (2, 1),
        "bl" => (3, 1),
        "spl" => (4, 1),
        "bpl" => (5, 1),
        "sil" => (6, 1),
        "dil" => (7, 1),
        "r8b" => (8, 1),
        "r9b" => (9, 1),
        "r10b" => (10, 1),
        "r11b" => (11, 1),
        "r12b" => (12, 1),
        "r13b" => (13, 1),
        "r14b" => (14, 1),
        "r15b" => (15, 1),
        _ => return None,
    })
}

fn parse_xmm(tok: &str, att: bool) -> Option<u8> {
    let s = tok.trim();
    let s = if att { s.strip_prefix('%')? } else { s };
    let lower = s.to_ascii_lowercase();
    let rest = lower.strip_prefix("xmm")?;
    let idx: u8 = rest.parse().ok()?;
    (idx < 16).then_some(idx)
}

#[inline]
fn emit_rex(out: &mut Vec<u8>, w: bool, r: u8, b: u8, force: bool) {
    let rex = 0x40
        | (u8::from(w) << 3)
        | (u8::from(r >= 8) << 2)
        | u8::from(b >= 8);
    if rex != 0x40 || force {
        out.push(rex);
    }
}

#[inline]
fn modrm(reg: u8, rm: u8) -> u8 {
    0xC0 | ((reg & 7) << 3) | (rm & 7)
}

/// Zero-subprocess fast encoder for common single/multi-line x86-64 inline asm templates.
fn try_encode_fast(rendered: &str, att: bool) -> Option<Vec<u8>> {
    // Bail out immediately if there are C-style block comments, labels, or directives.
    if rendered.contains("/*") || rendered.contains(':') || rendered.contains('.') {
        return None;
    }
    let mut out = Vec::new();
    for raw_line in rendered.split('\n') {
        // Strip `# ...` and `// ...` line comments.
        let line = raw_line
            .split('#')
            .next()
            .unwrap_or("")
            .split("//")
            .next()
            .unwrap_or("");
        for stmt in line.split(';') {
            let s = stmt.trim();
            if s.is_empty() {
                continue;
            }
            encode_fast_stmt(s, att, &mut out)?;
        }
    }
    Some(out)
}

fn encode_fast_stmt(stmt: &str, att: bool, out: &mut Vec<u8>) -> Option<()> {
    let mut parts = stmt.splitn(2, char::is_whitespace);
    let mnem = parts.next()?.trim().to_ascii_lowercase();
    let rest = parts.next().unwrap_or("").trim();

    if rest.is_empty() {
        match mnem.as_str() {
            "nop" => out.push(0x90),
            "pause" => out.extend_from_slice(&[0xF3, 0x90]),
            "syscall" => out.extend_from_slice(&[0x0F, 0x05]),
            "cpuid" => out.extend_from_slice(&[0x0F, 0xA2]),
            "xgetbv" => out.extend_from_slice(&[0x0F, 0x01, 0xD0]),
            "rdtsc" => out.extend_from_slice(&[0x0F, 0x31]),
            "rdtscp" => out.extend_from_slice(&[0x0F, 0x01, 0xF9]),
            "mfence" => out.extend_from_slice(&[0x0F, 0xAE, 0xF0]),
            "lfence" => out.extend_from_slice(&[0x0F, 0xAE, 0xE8]),
            "sfence" => out.extend_from_slice(&[0x0F, 0xAE, 0xF8]),
            "ud2" => out.extend_from_slice(&[0x0F, 0x0B]),
            "int3" => out.push(0xCC),
            "cld" => out.push(0xFC),
            "std" => out.push(0xFD),
            "vzeroupper" => out.extend_from_slice(&[0xC5, 0xF8, 0x77]),
            "endbr64" => out.extend_from_slice(&[0xF3, 0x0F, 0x1E, 0xFA]),
            _ => return None,
        }
        return Some(());
    }

    let ops: Vec<&str> = rest.split(',').map(str::trim).collect();
    match ops.len() {
        1 => {
            // Unary GPR ops: `div r`, `idiv r`, `mul r` (Intel & AT&T `divq`, `divl`).
            let (r, w) = parse_gpr(ops[0], att)?;
            let ext = match mnem.as_str() {
                "div" | "divq" | "divl" | "divw" | "divb" => 6u8,
                "idiv" | "idivq" | "idivl" | "idivw" | "idivb" => 7u8,
                "mul" | "mulq" | "mull" | "mulw" | "mulb" => 4u8,
                _ => return None,
            };
            match w {
                8 => {
                    emit_rex(out, true, 0, r, false);
                    out.extend_from_slice(&[0xF7, modrm(ext, r)]);
                }
                4 => {
                    emit_rex(out, false, 0, r, false);
                    out.extend_from_slice(&[0xF7, modrm(ext, r)]);
                }
                2 => {
                    out.push(0x66);
                    emit_rex(out, false, 0, r, false);
                    out.extend_from_slice(&[0xF7, modrm(ext, r)]);
                }
                1 => {
                    emit_rex(out, false, 0, r, r >= 4);
                    out.extend_from_slice(&[0xF6, modrm(ext, r)]);
                }
                _ => return None,
            }
            Some(())
        }
        2 => {
            // Note operand order: Intel is `op dst, src`; AT&T is `op src, dst`.
            let (dst_tok, src_tok) = if att {
                (ops[1], ops[0])
            } else {
                (ops[0], ops[1])
            };
            if !att && mnem == "shl"
                && let Some((d, 8)) = parse_gpr(dst_tok, false)
                && let Ok(imm) = src_tok.parse::<u8>()
            {
                emit_rex(out, true, 0, d, false);
                out.extend_from_slice(&[0xC1, modrm(4, d), imm]);
                return Some(());
            }
            if mnem == "pcmpeqb" {
                let d = parse_xmm(dst_tok, att)?;
                let s = parse_xmm(src_tok, att)?;
                out.push(0x66);
                emit_rex(out, false, d, s, false);
                out.extend_from_slice(&[0x0F, 0x74, modrm(d, s)]);
                return Some(());
            }
            if mnem == "pmovmskb" {
                let (d, w) = parse_gpr(dst_tok, att)?;
                if w < 4 {
                    return None;
                }
                let s = parse_xmm(src_tok, att)?;
                out.push(0x66);
                emit_rex(out, false, d, s, false);
                out.extend_from_slice(&[0x0F, 0xD7, modrm(d, s)]);
                return Some(());
            }
            let (d, dw) = parse_gpr(dst_tok, att)?;
            let (s, sw) = parse_gpr(src_tok, att)?;
            if dw != sw {
                return None;
            }
            let base_mnem = if att {
                mnem.strip_suffix(['q', 'l', 'w', 'b']).unwrap_or(&mnem)
            } else {
                mnem.as_str()
            };
            match base_mnem {
                "mov" => {
                    match dw {
                        8 => {
                            emit_rex(out, true, s, d, false);
                            out.extend_from_slice(&[0x89, modrm(s, d)]);
                        }
                        4 => {
                            emit_rex(out, false, s, d, false);
                            out.extend_from_slice(&[0x89, modrm(s, d)]);
                        }
                        2 => {
                            out.push(0x66);
                            emit_rex(out, false, s, d, false);
                            out.extend_from_slice(&[0x89, modrm(s, d)]);
                        }
                        1 => {
                            emit_rex(out, false, s, d, s >= 4 || d >= 4);
                            out.extend_from_slice(&[0x88, modrm(s, d)]);
                        }
                        _ => return None,
                    }
                    Some(())
                }
                "xchg" => {
                    match dw {
                        8 => {
                            emit_rex(out, true, s, d, false);
                            out.extend_from_slice(&[0x87, modrm(s, d)]);
                        }
                        4 => {
                            emit_rex(out, false, s, d, false);
                            out.extend_from_slice(&[0x87, modrm(s, d)]);
                        }
                        2 => {
                            out.push(0x66);
                            emit_rex(out, false, s, d, false);
                            out.extend_from_slice(&[0x87, modrm(s, d)]);
                        }
                        1 => {
                            emit_rex(out, false, s, d, s >= 4 || d >= 4);
                            out.extend_from_slice(&[0x86, modrm(s, d)]);
                        }
                        _ => return None,
                    }
                    Some(())
                }
                "test" => {
                    match dw {
                        8 => {
                            emit_rex(out, true, s, d, false);
                            out.extend_from_slice(&[0x85, modrm(s, d)]);
                        }
                        4 => {
                            emit_rex(out, false, s, d, false);
                            out.extend_from_slice(&[0x85, modrm(s, d)]);
                        }
                        2 => {
                            out.push(0x66);
                            emit_rex(out, false, s, d, false);
                            out.extend_from_slice(&[0x85, modrm(s, d)]);
                        }
                        1 => {
                            emit_rex(out, false, s, d, s >= 4 || d >= 4);
                            out.extend_from_slice(&[0x84, modrm(s, d)]);
                        }
                        _ => return None,
                    }
                    Some(())
                }
                "cmovnz" | "cmovne" | "cmovz" | "cmove" => {
                    let op2 = if matches!(base_mnem, "cmovnz" | "cmovne") {
                        0x45
                    } else {
                        0x44
                    };
                    match dw {
                        8 => {
                            emit_rex(out, true, d, s, false);
                            out.extend_from_slice(&[0x0F, op2, modrm(d, s)]);
                        }
                        4 => {
                            emit_rex(out, false, d, s, false);
                            out.extend_from_slice(&[0x0F, op2, modrm(d, s)]);
                        }
                        2 => {
                            out.push(0x66);
                            emit_rex(out, false, d, s, false);
                            out.extend_from_slice(&[0x0F, op2, modrm(d, s)]);
                        }
                        _ => return None,
                    }
                    Some(())
                }
                "xor" | "add" | "sub" | "and" | "or" => {
                    let (op8, op_full) = match base_mnem {
                        "add" => (0x00u8, 0x01u8),
                        "or" => (0x08, 0x09),
                        "and" => (0x20, 0x21),
                        "sub" => (0x28, 0x29),
                        "xor" => (0x30, 0x31),
                        _ => unreachable!(),
                    };
                    match dw {
                        8 => {
                            emit_rex(out, true, s, d, false);
                            out.extend_from_slice(&[op_full, modrm(s, d)]);
                        }
                        4 => {
                            emit_rex(out, false, s, d, false);
                            out.extend_from_slice(&[op_full, modrm(s, d)]);
                        }
                        2 => {
                            out.push(0x66);
                            emit_rex(out, false, s, d, false);
                            out.extend_from_slice(&[op_full, modrm(s, d)]);
                        }
                        1 => {
                            emit_rex(out, false, s, d, s >= 4 || d >= 4);
                            out.extend_from_slice(&[op8, modrm(s, d)]);
                        }
                        _ => return None,
                    }
                    Some(())
                }
                _ => None,
            }
        }
        3 => {
            // FMA3 scalar ops (`libm::fma_with_fma`): `vfmadd{132,213,231}{sd,ss}`
            let (opcode, w_bit) = match mnem.as_str() {
                "vfmadd132ss" => (0x99u8, 0u8),
                "vfmadd132sd" => (0x99u8, 1u8),
                "vfmadd213ss" => (0xA9u8, 0u8),
                "vfmadd213sd" => (0xA9u8, 1u8),
                "vfmadd231ss" => (0xB9u8, 0u8),
                "vfmadd231sd" => (0xB9u8, 1u8),
                _ => return None,
            };
            let (dst, src1, src2) = if att {
                (
                    parse_xmm(ops[2], true)?,
                    parse_xmm(ops[1], true)?,
                    parse_xmm(ops[0], true)?,
                )
            } else {
                (
                    parse_xmm(ops[0], false)?,
                    parse_xmm(ops[1], false)?,
                    parse_xmm(ops[2], false)?,
                )
            };
            // VEX.LIG.66.0F38.W{0|1} opcode /r
            let r = u8::from(dst < 8);
            let b = u8::from(src2 < 8);
            let vvvv = (!src1) & 0x0F;
            out.push(0xC4);
            out.push((r << 7) | (1 << 6) | (b << 5) | 2); // mmmmm = 0F38 (2)
            out.push((w_bit << 7) | (vvvv << 3) | 1); // L=0, pp=66 (1)
            out.push(opcode);
            out.push(modrm(dst, src2));
            Some(())
        }
        _ => None,
    }
}

/// General fallback: assemble arbitrary x86-64 syntax into an ELF64 `.o` using `as --64`
/// (with `clang --target=x86_64-unknown-linux-elf` fallback on non-Linux hosts) and extract
/// `.text` + `.rela.text` relocations.
fn assemble_external(rendered: &str, att_syntax: bool) -> Result<AsmCacheEntry, String> {
    let mut asm_src = String::with_capacity(rendered.len() + 64);
    asm_src.push_str(".text\n");
    if att_syntax {
        asm_src.push_str(".att_syntax prefix\n");
    } else {
        asm_src.push_str(".intel_syntax noprefix\n");
    }
    asm_src.push_str(rendered);
    asm_src.push('\n');

    let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_path = std::env::temp_dir().join(format!("kfrc_asm_{pid}_{id}.o"));

    let run_tool = |program: &str, args: &[&str]| -> Result<Vec<u8>, String> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("spawn `{program}`: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(asm_src.as_bytes());
        }
        let output = child
            .wait_with_output()
            .map_err(|e| format!("wait `{program}`: {e}"))?;
        if !output.status.success() {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(format!(
                "`{program}` exited {:?}: {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let obj = std::fs::read(&tmp_path).map_err(|e| format!("read tmp obj: {e}"))?;
        let _ = std::fs::remove_file(&tmp_path);
        Ok(obj)
    };

    let tmp_str = tmp_path.to_string_lossy().into_owned();
    let obj_bytes = if cfg!(target_os = "linux") {
        run_tool("as", &["--64", "-o", &tmp_str, "-"])?
    } else {
        // On macOS/BSD, use clang targeting x86_64 ELF so local unit tests exercise the exact ELF parser!
        run_tool(
            "clang",
            &[
                "--target=x86_64-unknown-linux-elf",
                "-c",
                "-x",
                "assembler",
                "-o",
                &tmp_str,
                "-",
            ],
        )
        .or_else(|_| run_tool("as", &["--64", "-o", &tmp_str, "-"]))?
    };

    parse_elf64_text_and_relocs(&obj_bytes)
}

fn read_u16(b: &[u8], off: usize) -> Result<u16, String> {
    let s = b.get(off..off + 2).ok_or("ELF u16 OOB")?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32(b: &[u8], off: usize) -> Result<u32, String> {
    let s = b.get(off..off + 4).ok_or("ELF u32 OOB")?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u64(b: &[u8], off: usize) -> Result<u64, String> {
    let s = b.get(off..off + 8).ok_or("ELF u64 OOB")?;
    Ok(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn read_i64(b: &[u8], off: usize) -> Result<i64, String> {
    let s = b.get(off..off + 8).ok_or("ELF i64 OOB")?;
    Ok(i64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

fn read_cstr(table: &[u8], off: usize) -> String {
    if off >= table.len() {
        return String::new();
    }
    let rest = &table[off..];
    let end = rest.iter().position(|&c| c == 0).unwrap_or(rest.len());
    String::from_utf8_lossy(&rest[..end]).into_owned()
}

/// Minimal pure-safe-Rust ELF64 relocatable object parser extracting `.text` and `.rela.text`.
fn parse_elf64_text_and_relocs(obj: &[u8]) -> Result<AsmCacheEntry, String> {
    if obj.len() < 64 || &obj[0..4] != b"\x7fELF" || obj[4] != 2 || obj[5] != 1 {
        return Err("not a little-endian ELF64 object".to_owned());
    }
    let e_shoff = read_u64(obj, 40)? as usize;
    let e_shentsize = read_u16(obj, 58)? as usize;
    let e_shnum = read_u16(obj, 60)? as usize;
    let e_shstrndx = read_u16(obj, 62)? as usize;
    if e_shentsize < 64 || e_shstrndx >= e_shnum {
        return Err("invalid ELF64 section header table".to_owned());
    }

    struct Shdr {
        sh_name: u32,
        sh_type: u32,
        sh_offset: usize,
        sh_size: usize,
        sh_link: u32,
        sh_info: u32,
        sh_entsize: usize,
    }

    let mut shdrs = Vec::with_capacity(e_shnum);
    for i in 0..e_shnum {
        let base = e_shoff + i * e_shentsize;
        shdrs.push(Shdr {
            sh_name: read_u32(obj, base)?,
            sh_type: read_u32(obj, base + 4)?,
            sh_offset: read_u64(obj, base + 24)? as usize,
            sh_size: read_u64(obj, base + 32)? as usize,
            sh_link: read_u32(obj, base + 40)?,
            sh_info: read_u32(obj, base + 44)?,
            sh_entsize: read_u64(obj, base + 56)? as usize,
        });
    }
    let shstr_hdr = &shdrs[e_shstrndx];
    let shstr = obj
        .get(shstr_hdr.sh_offset..shstr_hdr.sh_offset + shstr_hdr.sh_size)
        .ok_or("shstrtab OOB")?;

    let mut text_idx: Option<usize> = None;
    for (i, sh) in shdrs.iter().enumerate() {
        if sh.sh_type == 1 && read_cstr(shstr, sh.sh_name as usize) == ".text" {
            text_idx = Some(i);
            break;
        }
    }
    let Some(t_idx) = text_idx else {
        return Ok((Vec::new(), Vec::new()));
    };
    let text_hdr = &shdrs[t_idx];
    let text_bytes = obj
        .get(text_hdr.sh_offset..text_hdr.sh_offset + text_hdr.sh_size)
        .ok_or(".text OOB")?
        .to_vec();

    let mut relocs = Vec::new();
    for sh in &shdrs {
        // SHT_RELA == 4 targeting `.text`
        if sh.sh_type == 4 && sh.sh_info as usize == t_idx && sh.sh_size > 0 {
            let symtab = &shdrs[sh.sh_link as usize];
            let strtab = &shdrs[symtab.sh_link as usize];
            let str_slice = obj
                .get(strtab.sh_offset..strtab.sh_offset + strtab.sh_size)
                .ok_or("strtab OOB")?;
            let rela_es = sh.sh_entsize.max(24);
            let sym_es = symtab.sh_entsize.max(24);
            let count = sh.sh_size / rela_es;
            for ri in 0..count {
                let rbase = sh.sh_offset + ri * rela_es;
                let r_offset = read_u64(obj, rbase)?;
                let r_info = read_u64(obj, rbase + 8)?;
                let r_addend = read_i64(obj, rbase + 16)?;
                let r_type = (r_info & 0xFFFF_FFFF) as u32;
                let r_sym = (r_info >> 32) as usize;
                let sbase = symtab.sh_offset + r_sym * sym_es;
                let st_name = read_u32(obj, sbase)? as usize;
                let sym_name = read_cstr(str_slice, st_name);
                if sym_name.is_empty() {
                    return Err(format!(
                        "unsupported unnamed section relocation type={r_type} in inline asm"
                    ));
                }
                let kind = match r_type {
                    1 => CodeRelocationKind::Absolute64,        // R_X86_64_64
                    2 => CodeRelocationKind::PcRelative,        // R_X86_64_PC32
                    4 => CodeRelocationKind::Call,              // R_X86_64_PLT32
                    9 | 41 | 42 => CodeRelocationKind::GotPcRelative, // GOTPCREL / GOTPCRELX / REX_GOTPCRELX
                    19 => CodeRelocationKind::TlsGeneralDynamic, // R_X86_64_TLSGD
                    23 => CodeRelocationKind::TlsLocalExec,      // R_X86_64_TPOFF32
                    other => {
                        return Err(format!(
                            "unsupported x86-64 relocation type {other} for symbol `{sym_name}`"
                        ));
                    }
                };
                relocs.push(CodeRelocation {
                    offset: r_offset,
                    target: sym_name,
                    addend: r_addend,
                    kind,
                });
            }
        }
    }

    Ok((text_bytes, relocs))
}
