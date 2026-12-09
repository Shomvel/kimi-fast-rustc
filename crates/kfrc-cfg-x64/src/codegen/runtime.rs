//! Direct native x86-64 runtime stubs for opaque atomic, volatile, and PCLMULQDQ operations.
//!
//! Keeping atomic and volatile accesses behind opaque crate-private calls in the IR preserves
//! conservative read/write barriers so the optimizer never drops, forwards, merges, or reorders
//! them. Only referenced routines are emitted into the final ELF object.

use kfrc_body::{CodeRelocation, CodeRelocationKind, EncodedFunction};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicOperation {
    Load,
    Store,
    Sub,
    Add,
    And,
    Nand,
    Or,
    Xor,
    Smax,
    Smin,
    Umax,
    Umin,
    Exchange,
    CompareExchange,
    Fence,
}

impl AtomicOperation {
    pub const ALL: &'static [Self] = &[
        Self::Load,
        Self::Store,
        Self::Sub,
        Self::Add,
        Self::And,
        Self::Nand,
        Self::Or,
        Self::Xor,
        Self::Smax,
        Self::Smin,
        Self::Umax,
        Self::Umin,
        Self::Exchange,
        Self::CompareExchange,
        Self::Fence,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Load => "load",
            Self::Store => "store",
            Self::Sub => "sub",
            Self::Add => "add",
            Self::And => "and",
            Self::Nand => "nand",
            Self::Or => "or",
            Self::Xor => "xor",
            Self::Smax => "smax",
            Self::Smin => "smin",
            Self::Umax => "umax",
            Self::Umin => "umin",
            Self::Exchange => "exchange",
            Self::CompareExchange => "compare_exchange",
            Self::Fence => "fence",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolatileOperation {
    Load,
    Store,
}

impl VolatileOperation {
    pub const ALL: &'static [Self] = &[Self::Load, Self::Store];

    pub fn name(self) -> &'static str {
        match self {
            Self::Load => "load",
            Self::Store => "store",
        }
    }
}

fn emit_extend_rax(code: &mut Vec<u8>, bits: u8, signed: bool) {
    match (bits, signed) {
        (8, true) => code.extend_from_slice(&[0x48, 0x0f, 0xbe, 0xc0]), // movsbq %al, %rax
        (8, false) => code.extend_from_slice(&[0x0f, 0xb6, 0xc0]),      // movzbl %al, %eax
        (16, true) => code.extend_from_slice(&[0x48, 0x0f, 0xbf, 0xc0]), // movswq %ax, %rax
        (16, false) => code.extend_from_slice(&[0x0f, 0xb7, 0xc0]),     // movzwl %ax, %eax
        _ => {}
    }
}

fn emit_load_rdi_into_rax(code: &mut Vec<u8>, bits: u8, signed: bool) {
    match (bits, signed) {
        (8, true) => code.extend_from_slice(&[0x48, 0x0f, 0xbe, 0x07]), // movsbq (%rdi), %rax
        (8, false) => code.extend_from_slice(&[0x0f, 0xb6, 0x07]),      // movzbl (%rdi), %eax
        (16, true) => code.extend_from_slice(&[0x48, 0x0f, 0xbf, 0x07]), // movswq (%rdi), %rax
        (16, false) => code.extend_from_slice(&[0x0f, 0xb7, 0x07]),     // movzwl (%rdi), %eax
        (32, _) => code.extend_from_slice(&[0x8b, 0x07]),               // movl (%rdi), %eax
        (64, _) => code.extend_from_slice(&[0x48, 0x8b, 0x07]),         // movq (%rdi), %rax
        _ => unreachable!(),
    }
}

/// Emit a SysV x86-64 sequentially-consistent atomic runtime stub.
pub fn lower_atomic_runtime(
    symbol: &str,
    operation: AtomicOperation,
    bits: u8,
    signed: bool,
) -> Result<EncodedFunction, String> {
    if operation != AtomicOperation::Fence && !matches!(bits, 8 | 16 | 32 | 64) {
        return Err(format!("unsupported {bits}-bit atomic runtime"));
    }
    let mut code = Vec::with_capacity(48);
    match operation {
        AtomicOperation::Fence => {
            code.extend_from_slice(&[0x0f, 0xae, 0xf0]); // mfence
        }
        AtomicOperation::Load => {
            // x86-64 TSO guarantees aligned loads have acquire + SeqCst semantics
            // paired with locked/xchg SeqCst stores.
            emit_load_rdi_into_rax(&mut code, bits, signed);
        }
        AtomicOperation::Store => {
            // `xchg` with a memory operand carries an implicit LOCK prefix, giving
            // a full SeqCst atomic store in one instruction.
            match bits {
                8 => code.extend_from_slice(&[0x40, 0x86, 0x37]),  // xchgb %sil, (%rdi)
                16 => code.extend_from_slice(&[0x66, 0x87, 0x37]), // xchgw %si, (%rdi)
                32 => code.extend_from_slice(&[0x87, 0x37]),       // xchgl %esi, (%rdi)
                64 => code.extend_from_slice(&[0x48, 0x87, 0x37]), // xchgq %rsi, (%rdi)
                _ => unreachable!(),
            }
        }
        AtomicOperation::Exchange => {
            code.extend_from_slice(&[0x48, 0x89, 0xf0]); // movq %rsi, %rax
            match bits {
                8 => code.extend_from_slice(&[0x86, 0x07]),        // xchgb %al, (%rdi)
                16 => code.extend_from_slice(&[0x66, 0x87, 0x07]), // xchgw %ax, (%rdi)
                32 => code.extend_from_slice(&[0x87, 0x07]),       // xchgl %eax, (%rdi)
                64 => code.extend_from_slice(&[0x48, 0x87, 0x07]), // xchgq %rax, (%rdi)
                _ => unreachable!(),
            }
            emit_extend_rax(&mut code, bits, signed);
        }
        AtomicOperation::Add | AtomicOperation::Sub => {
            code.extend_from_slice(&[0x48, 0x89, 0xf0]); // movq %rsi, %rax
            if operation == AtomicOperation::Sub {
                code.extend_from_slice(&[0x48, 0xf7, 0xd8]); // negq %rax
            }
            match bits {
                8 => code.extend_from_slice(&[0xf0, 0x0f, 0xc0, 0x07]), // lock xaddb %al, (%rdi)
                16 => code.extend_from_slice(&[0xf0, 0x66, 0x0f, 0xc1, 0x07]), // lock xaddw %ax, (%rdi)
                32 => code.extend_from_slice(&[0xf0, 0x0f, 0xc1, 0x07]), // lock xaddl %eax, (%rdi)
                64 => code.extend_from_slice(&[0xf0, 0x48, 0x0f, 0xc1, 0x07]), // lock xaddq %rax, (%rdi)
                _ => unreachable!(),
            }
            emit_extend_rax(&mut code, bits, signed);
        }
        AtomicOperation::CompareExchange => {
            // (rdi = ptr, rsi = expected, rdx = desired) -> (rax = old, rdx = success: u8)
            code.extend_from_slice(&[0x48, 0x89, 0xf0]); // movq %rsi, %rax
            match bits {
                8 => code.extend_from_slice(&[0xf0, 0x0f, 0xb0, 0x17]), // lock cmpxchgb %dl, (%rdi)
                16 => code.extend_from_slice(&[0xf0, 0x66, 0x0f, 0xb1, 0x17]), // lock cmpxchgw %dx, (%rdi)
                32 => code.extend_from_slice(&[0xf0, 0x0f, 0xb1, 0x17]), // lock cmpxchgl %edx, (%rdi)
                64 => code.extend_from_slice(&[0xf0, 0x48, 0x0f, 0xb1, 0x17]), // lock cmpxchgq %rdx, (%rdi)
                _ => unreachable!(),
            }
            code.extend_from_slice(&[0x0f, 0x94, 0xc2]); // sete %dl
            code.extend_from_slice(&[0x0f, 0xb6, 0xd2]); // movzbl %dl, %edx
            emit_extend_rax(&mut code, bits, signed);
        }
        AtomicOperation::And
        | AtomicOperation::Nand
        | AtomicOperation::Or
        | AtomicOperation::Xor
        | AtomicOperation::Smax
        | AtomicOperation::Smin
        | AtomicOperation::Umax
        | AtomicOperation::Umin => {
            // CAS retry loop: load initial value into rax, compute desired into rcx,
            // lock cmpxchg [rdi], rcx until ZF=1.
            emit_load_rdi_into_rax(&mut code, bits, false);
            let loop_start = code.len();
            code.extend_from_slice(&[0x48, 0x89, 0xc1]); // movq %rax, %rcx
            match operation {
                AtomicOperation::And => {
                    code.extend_from_slice(&[0x48, 0x21, 0xf1]); // andq %rsi, %rcx
                }
                AtomicOperation::Nand => {
                    code.extend_from_slice(&[0x48, 0x21, 0xf1]); // andq %rsi, %rcx
                    code.extend_from_slice(&[0x48, 0xf7, 0xd1]); // notq %rcx
                }
                AtomicOperation::Or => {
                    code.extend_from_slice(&[0x48, 0x09, 0xf1]); // orq %rsi, %rcx
                }
                AtomicOperation::Xor => {
                    code.extend_from_slice(&[0x48, 0x31, 0xf1]); // xorq %rsi, %rcx
                }
                AtomicOperation::Smax
                | AtomicOperation::Smin
                | AtomicOperation::Umax
                | AtomicOperation::Umin => {
                    // Compare at exact width (rax - rsi), then cmov rsi -> rcx if rsi wins.
                    match bits {
                        8 => code.extend_from_slice(&[0x40, 0x38, 0xf0]), // cmpb %sil, %al
                        16 => code.extend_from_slice(&[0x66, 0x39, 0xf0]), // cmpw %si, %ax
                        32 => code.extend_from_slice(&[0x39, 0xf0]),      // cmpl %esi, %eax
                        64 => code.extend_from_slice(&[0x48, 0x39, 0xf0]), // cmpq %rsi, %rax
                        _ => unreachable!(),
                    }
                    let cmov_op = match operation {
                        AtomicOperation::Smax => 0x4c, // cmovl (rax <s rsi => take rsi)
                        AtomicOperation::Smin => 0x4f, // cmovg (rax >s rsi => take rsi)
                        AtomicOperation::Umax => 0x42, // cmovb (rax <u rsi => take rsi)
                        AtomicOperation::Umin => 0x47, // cmova (rax >u rsi => take rsi)
                        _ => unreachable!(),
                    };
                    code.extend_from_slice(&[0x48, 0x0f, cmov_op, 0xce]); // cmovccq %rsi, %rcx
                }
                _ => unreachable!(),
            }
            match bits {
                8 => code.extend_from_slice(&[0xf0, 0x0f, 0xb0, 0x0f]), // lock cmpxchgb %cl, (%rdi)
                16 => code.extend_from_slice(&[0xf0, 0x66, 0x0f, 0xb1, 0x0f]), // lock cmpxchgw %cx, (%rdi)
                32 => code.extend_from_slice(&[0xf0, 0x0f, 0xb1, 0x0f]), // lock cmpxchgl %ecx, (%rdi)
                64 => code.extend_from_slice(&[0xf0, 0x48, 0x0f, 0xb1, 0x0f]), // lock cmpxchgq %rcx, (%rdi)
                _ => unreachable!(),
            }
            let rel = (loop_start as isize) - ((code.len() + 2) as isize);
            debug_assert!((-128..=127).contains(&rel));
            code.extend_from_slice(&[0x75, rel as i8 as u8]); // jne loop_start
            emit_extend_rax(&mut code, bits, signed);
        }
    }
    code.push(0xc3); // ret
    Ok(EncodedFunction {
        symbol: symbol.to_owned(),
        bytes: code,
        align: 16,
        relocations: Vec::new(),
        section_tier: kfrc_body::CodeSectionTier::Normal,
    })
}

/// Emit a SysV x86-64 scalar volatile load/store stub without alignment assumptions.
pub fn lower_volatile_runtime(
    symbol: &str,
    operation: VolatileOperation,
    bits: u8,
    signed: bool,
) -> Result<EncodedFunction, String> {
    if !matches!(bits, 8 | 16 | 32 | 64) {
        return Err(format!("unsupported {bits}-bit volatile runtime"));
    }
    let mut code = Vec::with_capacity(16);
    match operation {
        VolatileOperation::Load => emit_load_rdi_into_rax(&mut code, bits, signed),
        VolatileOperation::Store => match bits {
            8 => code.extend_from_slice(&[0x40, 0x88, 0x37]),  // movb %sil, (%rdi)
            16 => code.extend_from_slice(&[0x66, 0x89, 0x37]), // movw %si, (%rdi)
            32 => code.extend_from_slice(&[0x89, 0x37]),       // movl %esi, (%rdi)
            64 => code.extend_from_slice(&[0x48, 0x89, 0x37]), // movq %rsi, (%rdi)
            _ => unreachable!(),
        },
    }
    code.push(0xc3); // ret
    Ok(EncodedFunction {
        symbol: symbol.to_owned(),
        bytes: code,
        align: 16,
        relocations: Vec::new(),
        section_tier: kfrc_body::CodeSectionTier::Normal,
    })
}

/// Byte-by-byte volatile copy `(rdi: dst, rsi: src, rdx: len)` for non-scalar or arbitrary-size
/// volatile loads and stores. Neither side is assumed aligned.
pub fn lower_volatile_copy(symbol: &str) -> EncodedFunction {
    let mut code = Vec::with_capacity(32);
    code.extend_from_slice(&[0x31, 0xc9]); // xorl %ecx, %ecx
    let loop_start = code.len();
    code.extend_from_slice(&[0x48, 0x39, 0xd1]); // cmpq %rdx, %rcx
    code.push(0x73); // jae exit
    let jae_disp_idx = code.len();
    code.push(0x00);
    code.extend_from_slice(&[0x0f, 0xb6, 0x04, 0x0e]); // movzbl (%rsi,%rcx,1), %eax
    code.extend_from_slice(&[0x88, 0x04, 0x0f]); // movb %al, (%rdi,%rcx,1)
    code.extend_from_slice(&[0x48, 0xff, 0xc1]); // incq %rcx
    let back_rel = (loop_start as isize) - ((code.len() + 2) as isize);
    debug_assert!((-128..=127).contains(&back_rel));
    code.extend_from_slice(&[0xeb, back_rel as i8 as u8]); // jmp loop_start
    let exit_pos = code.len();
    let fwd_rel = (exit_pos as isize) - ((jae_disp_idx + 1) as isize);
    debug_assert!((-128..=127).contains(&fwd_rel));
    code[jae_disp_idx] = fwd_rel as i8 as u8;
    code.push(0xc3); // ret
    EncodedFunction {
        symbol: symbol.to_owned(),
        bytes: code,
        align: 16,
        relocations: Vec::new(),
        section_tier: kfrc_body::CodeSectionTier::Normal,
    }
}

/// Native x86-64 PCLMULQDQ helper: `extern "C" fn(a: u64, b: u64) -> u128`.
/// Emitted only when a `#[target_feature(enable = "pclmulqdq")]` intrinsic
/// (`llvm.x86.pclmulqdq*`) references it.
pub fn lower_clmul_u64(symbol: &str) -> EncodedFunction {
    // movq %rdi, %xmm0          (66 48 0f 6e c7)
    // movq %rsi, %xmm1          (66 48 0f 6e ce)
    // pclmullqlqdq %xmm1, %xmm0 (66 0f 3a 44 c1 00)
    // movq %xmm0, %rax          (66 48 0f 7e c0)
    // psrldq $8, %xmm0          (66 0f 73 d8 08)
    // movq %xmm0, %rdx          (66 48 0f 7e c2)
    // ret                       (c3)
    const CODE: &[u8] = &[
        0x66, 0x48, 0x0f, 0x6e, 0xc7,
        0x66, 0x48, 0x0f, 0x6e, 0xce,
        0x66, 0x0f, 0x3a, 0x44, 0xc1, 0x00,
        0x66, 0x48, 0x0f, 0x7e, 0xc0,
        0x66, 0x0f, 0x73, 0xd8, 0x08,
        0x66, 0x48, 0x0f, 0x7e, 0xc2,
        0xc3,
    ];
    EncodedFunction {
        symbol: symbol.to_owned(),
        bytes: CODE.to_vec(),
        align: 16,
        relocations: Vec::new(),
        section_tier: kfrc_body::CodeSectionTier::Hot,
    }
}

/// Symbol name for the crate-shared cold panic/bounds-check abort trampoline (Backend v3 M1,
/// gated on `is_nounwind` / Pillar 6).
pub const SHARED_BOUNDS_TRAP_SYMBOL: &str = "__kfrc_bounds_trap";

/// Emit a 2-byte cold abort trampoline (`ud2`) placed in `.text.cold.__kfrc_bounds_trap`.
pub fn emit_shared_bounds_trap_stub() -> EncodedFunction {
    EncodedFunction {
        symbol: SHARED_BOUNDS_TRAP_SYMBOL.to_owned(),
        bytes: vec![0x0F, 0x0B], // ud2
        align: 1,
        relocations: Vec::new(),
        section_tier: kfrc_body::CodeSectionTier::Cold,
    }
}

/// Emit a 5-byte x86-64 `jmp rel32` tail-call thunk (`0xE9 rel32`) targeting `target_symbol`
/// (used for Safe ICF identical-body deduplication and Pillar 4 `ShapeAliasExport` thunks).
pub fn emit_tail_jmp_thunk(symbol: &str, target_symbol: &str) -> EncodedFunction {
    EncodedFunction {
        symbol: symbol.to_owned(),
        bytes: vec![0xE9, 0x00, 0x00, 0x00, 0x00],
        relocations: vec![CodeRelocation {
            offset: 1,
            kind: CodeRelocationKind::Call,
            target: target_symbol.to_owned(),
            addend: -4,
        }],
        align: 1,
        section_tier: kfrc_body::CodeSectionTier::Cold,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emits_all_atomic_and_volatile_runtime_stubs() {
        for &op in AtomicOperation::ALL {
            for bits in [8u8, 16, 32, 64] {
                for signed in [false, true] {
                    if op == AtomicOperation::Fence && (bits != 64 || signed) {
                        continue;
                    }
                    let enc = lower_atomic_runtime("sym", op, bits, signed).unwrap();
                    assert_eq!(enc.bytes.last(), Some(&0xc3), "{op:?} {bits} {signed}");
                    assert!(enc.relocations.is_empty());
                }
            }
        }
        assert!(lower_atomic_runtime("bad", AtomicOperation::Load, 128, false).is_err());

        for &op in VolatileOperation::ALL {
            for bits in [8u8, 16, 32, 64] {
                for signed in [false, true] {
                    let enc = lower_volatile_runtime("sym", op, bits, signed).unwrap();
                    assert_eq!(enc.bytes.last(), Some(&0xc3), "{op:?} {bits} {signed}");
                }
            }
        }
        assert!(lower_volatile_runtime("bad", VolatileOperation::Load, 128, false).is_err());

        let copy = lower_volatile_copy("__kfrc_volatile_copy");
        assert_eq!(copy.bytes.last(), Some(&0xc3));
        assert_eq!(copy.bytes[5], 0x73); // jae rel8
        assert_eq!(copy.bytes[6], 12); // jae +12 over 4+3+3+2 = 12 byte loop body

        let clmul = lower_clmul_u64("__kfrc_clmul_u64");
        assert_eq!(clmul.bytes.last(), Some(&0xc3));
    }

    #[test]
    fn atomic_fence_and_rmw_exact_encodings() {
        let fence = lower_atomic_runtime("fence", AtomicOperation::Fence, 64, false).unwrap();
        assert_eq!(fence.bytes, &[0x0f, 0xae, 0xf0, 0xc3]);

        let store8 = lower_atomic_runtime("st8", AtomicOperation::Store, 8, false).unwrap();
        assert_eq!(store8.bytes, &[0x40, 0x86, 0x37, 0xc3]);

        let add32 = lower_atomic_runtime("add32", AtomicOperation::Add, 32, false).unwrap();
        assert_eq!(add32.bytes, &[0x48, 0x89, 0xf0, 0xf0, 0x0f, 0xc1, 0x07, 0xc3]);

        let cas64 =
            lower_atomic_runtime("cas64", AtomicOperation::CompareExchange, 64, false).unwrap();
        assert_eq!(
            cas64.bytes,
            &[
                0x48, 0x89, 0xf0, // movq %rsi, %rax
                0xf0, 0x48, 0x0f, 0xb1, 0x17, // lock cmpxchgq %rdx, (%rdi)
                0x0f, 0x94, 0xc2, // sete %dl
                0x0f, 0xb6, 0xd2, // movzbl %dl, %edx
                0xc3, // ret
            ]
        );
    }
}
