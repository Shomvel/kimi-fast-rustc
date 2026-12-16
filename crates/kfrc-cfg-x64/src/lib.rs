//! Direct native x86-64 code generation backend (zero Cranelift/LLVM middle layer).
//!
//! Compile-time stage boundary (Stage 3): all public lowering entrypoints accept
//! [`kfrc_cfg_ir::LirFunction`] exclusively, guaranteeing that every function entering
//! instruction selection has passed `LirFunction::try_seal` (`verify_lir_data`).

#![forbid(unsafe_code)]

pub mod codegen;
pub mod eval;
pub mod fast_lower_cold;
mod flow;
pub mod isel;
pub mod mir;
pub mod post_ra;
pub mod ra_bridge;
pub mod regalloc;
pub mod wimmer;

pub use codegen::{asm, encode, inline_asm_encode, runtime};
pub use fast_lower_cold::fast_lower_cold;
pub use isel::{SYSV_ARG_REGS, SYSV_RET_REGS, WIDE_RET_REGS};

use kfrc_body::EncodedFunction;
use kfrc_body::fx_hash::HashMap;
use kfrc_cfg_ir::LirFunction;

use crate::codegen::encode::encode_x86_64;
use crate::isel::{AluOp, MFunc, MInst, PReg, Reg, XmmOperand, select_instructions};
use crate::ra_bridge::{visit_inst_defs, visit_inst_defs_xmm};
use crate::regalloc::{RegAllocStats, allocate_registers_with_ipra};

/// Bitmask of all x86-64 System V caller-saved GPRs (`rax, rcx, rdx, rsi, rdi, r8, r9, r10, r11`).
pub const SYSV_CALLER_SAVED_GPR_MASK: u16 = (1 << (PReg::Rax as u8))
    | (1 << (PReg::Rcx as u8))
    | (1 << (PReg::Rdx as u8))
    | (1 << (PReg::Rsi as u8))
    | (1 << (PReg::Rdi as u8))
    | (1 << (PReg::R8 as u8))
    | (1 << (PReg::R9 as u8))
    | (1 << (PReg::R10 as u8))
    | (1 << (PReg::R11 as u8));

/// Exact physical register clobber summary computed after physical register allocation
/// (Backend v3 M2 / Pillar 2 bottom-up IPRA).
///
/// Bit `i` in `gpr_mask` (`0..16`) is set iff `PReg::from_u8(i)` may be modified across a
/// call to this function (registers saved & restored by prologue/epilogue are excluded).
/// Bit `i` in `xmm_mask` (`0..16`) is set iff `xmm{i}` may be modified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IpraClobberMask {
    pub gpr_mask: u16,
    pub xmm_mask: u16,
    pub is_leaf: bool,
    pub stack_frame_bytes: u32,
}

impl IpraClobberMask {
    #[inline]
    pub const fn conservative_sysv() -> Self {
        Self {
            gpr_mask: SYSV_CALLER_SAVED_GPR_MASK,
            xmm_mask: 0xFFFF,
            is_leaf: false,
            stack_frame_bytes: 0,
        }
    }
}

/// Compute the exact post-RA hardware register clobber summary for a register-allocated `MFunc`.
pub fn compute_ipra_clobber_mask(
    mfunc: &MFunc,
    callee_ipra: Option<&HashMap<String, IpraClobberMask>>,
) -> IpraClobberMask {
    // `R11` is the encoder scratch register; conservatively mark it clobbered.
    let mut body_gpr: u16 = 1 << (PReg::R11 as u8);
    let mut body_xmm: u16 = 0;
    let mut tail_gpr: u16 = 0;
    let mut tail_xmm: u16 = 0;
    let mut is_leaf = true;

    for blk in &mfunc.blocks {
        for inst in &blk.insts {
            visit_inst_defs(inst, |r| {
                if let Reg::Phys(pr) = r {
                    body_gpr |= 1 << (pr as u8);
                }
            });
            visit_inst_defs_xmm(inst, |x| {
                if let XmmOperand::Phys(xr) = x {
                    body_xmm |= 1 << (xr.index() & 15);
                }
            });
            match inst {
                MInst::Div { .. }
                | MInst::DivRem { .. }
                | MInst::MulHi { .. }
                | MInst::MulWide { .. } => {
                    body_gpr |= (1 << (PReg::Rax as u8)) | (1 << (PReg::Rdx as u8));
                }
                MInst::AluRR {
                    op: AluOp::Shl | AluOp::Shr | AluOp::Sar,
                    ..
                }
                | MInst::RotateCl { .. }
                | MInst::ShrdCl { .. } => {
                    body_gpr |= 1 << (PReg::Rcx as u8);
                }
                MInst::InlineAsm {
                    clobbers,
                    xmm_clobber_mask,
                    ..
                } => {
                    for &pr in clobbers {
                        body_gpr |= 1 << (pr as u8);
                    }
                    body_xmm |= *xmm_clobber_mask;
                    is_leaf = false;
                }
                MInst::InlineAsmRendered(asm) => {
                    body_gpr |= asm.clobber_mask;
                    body_xmm |= asm.xmm_clobber_mask;
                    is_leaf = false;
                }
                MInst::CallDirect {
                    symbol,
                    preserve_most,
                    ..
                } => {
                    is_leaf = false;
                    if let Some(c) = callee_ipra.and_then(|m| m.get(symbol)) {
                        body_gpr |= c.gpr_mask;
                        body_xmm |= c.xmm_mask;
                    } else if *preserve_most {
                        body_gpr |= (1 << (PReg::Rax as u8)) | (1 << (PReg::R11 as u8));
                        body_xmm = 0xFFFF;
                    } else {
                        body_gpr |= SYSV_CALLER_SAVED_GPR_MASK;
                        body_xmm = 0xFFFF;
                    }
                }
                MInst::CallIndirect { .. } => {
                    is_leaf = false;
                    body_gpr |= SYSV_CALLER_SAVED_GPR_MASK;
                    body_xmm = 0xFFFF;
                }
                MInst::TailCallDirect { symbol, .. } => {
                    is_leaf = false;
                    if let Some(c) = callee_ipra.and_then(|m| m.get(symbol)) {
                        tail_gpr |= c.gpr_mask;
                        tail_xmm |= c.xmm_mask;
                    } else {
                        tail_gpr |= SYSV_CALLER_SAVED_GPR_MASK;
                        tail_xmm = 0xFFFF;
                    }
                }
                _ => {}
            }
        }
    }

    if mfunc.ret_is_wide_vec {
        body_xmm |= 1 << 0;
    }

    // Soundness: mirror `encode/frame.rs`:
    // 1. If the callee emits `vzeroupper` (`uses_wide_vec && func_allows_avx`), the upper
    //    bits of ALL 16 YMM/ZMM registers are clobbered upon return.
    let uses_wide_vec = mfunc.ret_is_wide_vec
        || mfunc.vreg_classes.iter().any(|c| {
            matches!(
                c,
                kfrc_cfg_regalloc::RegClass::Vec256 | kfrc_cfg_regalloc::RegClass::Vec512
            )
        })
        || mfunc.blocks.iter().any(|b| {
            b.insts.iter().any(|i| {
                matches!(
                    i,
                    MInst::ZeroVecWide { .. }
                        | MInst::LoadVecWide { .. }
                        | MInst::BroadcastVecWide { .. }
                        | MInst::StoreVecWide { .. }
                        | MInst::MovVecWide { .. }
                        | MInst::SimdWideXmm { .. }
                        | MInst::Vpternlogq512 { .. }
                ) || matches!(
                    i,
                    MInst::InlineAsmRendered(asm)
                        if asm.rendered.contains("ymm") || asm.rendered.contains("zmm")
                )
            })
        });
    if uses_wide_vec && mfunc.func_allows_avx {
        body_xmm = 0xFFFF;
    }

    // 2. When `need_no_rbp_align` holds (`encode/frame.rs`), the epilogue emits `pop rcx`
    //    to unwind the 16B stack alignment dummy push, clobbering `Rcx`.
    if mfunc.has_calls
        && mfunc.total_frame_bytes == 0
        && mfunc.max_local_slot_align <= 16
        && mfunc.used_callee_saved.len().is_multiple_of(2)
    {
        body_gpr |= 1 << (PReg::Rcx as u8);
    }

    // Any GPR saved/restored by this function's prologue/epilogue (plus rsp/rbp) is NOT
    // clobbered as observed by callers — except when a tail callee clobbers it after epilogue.
    let mut preserved_gpr: u16 = 1 << (PReg::Rsp as u8);
    if !mfunc.rbp_as_gpr || mfunc.used_callee_saved.contains(&PReg::Rbp) {
        preserved_gpr |= 1 << (PReg::Rbp as u8);
    }
    for &pr in &mfunc.used_callee_saved {
        preserved_gpr |= 1 << (pr as u8);
    }
    let gpr_mask = (body_gpr & !preserved_gpr) | tail_gpr;
    let xmm_mask = body_xmm | tail_xmm;

    IpraClobberMask {
        gpr_mask,
        xmm_mask,
        is_leaf,
        stack_frame_bytes: mfunc.total_frame_bytes,
    }
}

#[derive(Clone, Debug)]
pub struct LoweredMachine {
    pub mfunc: MFunc,
    pub encoded: EncodedFunction,
    pub regalloc: RegAllocStats,
    pub ipra_clobber: IpraClobberMask,
}

/// Directly lower a verified, sealed L2 [`LirFunction`] to native x86-64 machine code.
///
/// Passing an unlowered [`kfrc_cfg_ir::SirFunction`] is a compile-time type error:
///
/// ```compile_fail
/// use kfrc_body::{FunctionAbi, PassMode, RecordedTypes, SizeAlign, TypeShape};
/// use kfrc_cfg_ir::ir::Function;
/// use kfrc_cfg_ir::SirFunction;
///
/// let mut types = RecordedTypes::default();
/// let unit = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
/// let sir = SirFunction::new(Function::new(
///     "reject_sir",
///     FunctionAbi { args: vec![], ret: PassMode::Ignore, c_variadic: false },
///     unit,
///     types,
/// ));
/// let _ = kfrc_cfg_x64::lower_to_x86_64(&sir);
/// ```
pub fn lower_to_x86_64(func: &LirFunction) -> LoweredMachine {
    lower_to_x86_64_with_ipra(func, None)
}

/// Lower a verified, sealed L2 [`LirFunction`] to native x86-64 machine code using
/// optional bottom-up IPRA clobber masks for crate-internal callees (Backend v3 M2).
pub fn lower_to_x86_64_with_ipra(
    func: &LirFunction,
    callee_ipra: Option<&HashMap<String, IpraClobberMask>>,
) -> LoweredMachine {
    if func.compile_tier == kfrc_cfg_ir::ir::CompileTier::Tier0Cold
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("fast_lower_cold")
    {
        return fast_lower_cold::fast_lower_cold_with_ipra(func, callee_ipra);
    }
    let mut mfunc = select_instructions(func);
    let regalloc = allocate_registers_with_ipra(&mut mfunc, callee_ipra);
    let ipra_clobber = compute_ipra_clobber_mask(&mfunc, callee_ipra);
    let encoded = encode_x86_64(&mfunc);
    LoweredMachine {
        mfunc,
        encoded,
        regalloc,
        ipra_clobber,
    }
}
