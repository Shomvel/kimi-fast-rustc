//! Bridge between `kfrc-cfg-x64`'s `MFunc` and Forge's Wimmer live-range splitting
//! SSA register allocator (`wimmer::RegAllocator`).
//!
//! Pipeline:
//! 1. Normalize `MFunc` blocks (split multi-terminator blocks after `Jcc`, add explicit
//!    fallthrough `Jmp`, prune unreachable blocks, split critical edges).
//! 2. Lower compound fixed-register instructions (`CallDirect`, `CallIndirect`,
//!    `TailCallDirect`, `Div`, `MulHi`, `MulWide`, variable shifts, `RotateCl`, and
//!    entry/exit `Phys` `ParallelCopy`s) into explicit block-local `Phys` moves + ops.
//! 3. Construct strict SSA over `VReg`s (iterated dominance frontier + dominator-tree
//!    renaming for multi-def vregs & edge `ParallelCopy`s → `RaBlock::params`/`args`).
//! 4. Build `RaFunc` (including `Remat` for constants/symbols/stack slots and
//!    `RematBase` for `Lea`/`AddImm`), run `wimmer::RegAllocator` (attempting 0-frame
//!    `rbp_as_gpr` first when no local frame exists).
//! 5. Materialize `RaOutput` (`allocs`, `edits`, `dead_remat_defs`, spill slots) back into
//!    pure physical `MInst`s, then run post-RA peephole, dead-spill-store DCE, and CFG cleanup.

use kfrc_body::fx_hash::{HashMap, HashSet};
use crate::IpraClobberMask;
use crate::isel::SYSV_ARG_REGS;

use crate::isel::{AluOp, MBlock, MFunc, MInst, MemOp, PReg, Reg, VReg, align_up};
use crate::mir::{CallStackArg, MAsmXmmIn, XmmOperand, XmmReg};
use crate::regalloc::{
    RegAllocStats, eliminate_dead_spill_stores, peephole_phys_block, post_alloc_cfg_cleanup,
    shift_local_rbp_offsets,
};
use crate::wimmer::{
    Edit, INST_IS_MOVE, INST_REUSE_COMMUTES, INST_REUSE_HINT, Loc, NO_CLOBBER, Operand,
    OperandKind, PReg as WPReg, PRegSet, RaFunc, RaOutput, Reg as WReg, RegAllocator, RegClass,
    RegEnv, VReg as WVReg,
};


mod call_moves;
mod frame;
mod gap_resolver;
mod operands;
mod pre_ra;
mod ssa;
mod spill_fold;
mod frequency;

use frame::{finalize_local_rsp_frame, needs_stack_to_stack_scratch, restore_local_rsp_to_rbp, rewrite_neg_rbp_to_rsp};
use gap_resolver::emit_gap_edits;
pub(crate) use operands::{
    rewrite_inst_defs, rewrite_inst_defs_xmm, rewrite_inst_uses, rewrite_inst_uses_xmm,
    visit_inst_defs, visit_inst_defs_xmm, visit_inst_uses, visit_inst_uses_xmm,
};
use operands::{apply_inst_allocs, push_inst_operands};
pub(crate) use pre_ra::expand_fixed_ops;
use pre_ra::{block_succ_indices, fuse_add_carry_adc, normalize_cfg};
use ssa::construct_strict_ssa;

#[inline]
fn to_wpreg(p: PReg) -> WPReg {
    WPReg(p as u8)
}

#[inline]
fn from_wpreg(p: WPReg) -> PReg {
    PReg::from_u8(p.0)
}

#[inline]
fn to_wreg(r: Reg) -> WReg {
    match r {
        Reg::Phys(p) => WReg::preg(to_wpreg(p)),
        Reg::Virt(v) => WReg::vreg(WVReg(v.0)),
    }
}

#[inline]
fn to_wxmm(x: u8) -> WPReg {
    WPReg(16 + (x & 15))
}

#[inline]
fn to_wxmm_op(x: XmmOperand) -> WReg {
    match x {
        XmmOperand::Phys(p) => WReg::preg(to_wxmm(p.0)),
        XmmOperand::Virt(v) => WReg::vreg(WVReg(v.0)),
    }
}

#[inline]
fn from_wxmm(p: WPReg) -> u8 {
    debug_assert!(p.0 >= 16 && p.0 < 32, "expected Bank-1 WPReg, got {p:?}");
    p.0 - 16
}

fn caller_saved_set() -> PRegSet {
    let mut set = PRegSet::EMPTY
        .with(to_wpreg(PReg::Rax))
        .with(to_wpreg(PReg::Rcx))
        .with(to_wpreg(PReg::Rdx))
        .with(to_wpreg(PReg::Rsi))
        .with(to_wpreg(PReg::Rdi))
        .with(to_wpreg(PReg::R8))
        .with(to_wpreg(PReg::R9))
        .with(to_wpreg(PReg::R10));
    // All 16 XMM/YMM/ZMM registers are caller-saved under SysV AMD64 ABI.
    for x in 0..16u8 {
        set.insert(to_wxmm(x));
    }
    set
}

/// Pillar 2 `ColdPreserveMost` caller-side clobber set: callee preserves every GPR except
/// `rax`/`r11` (while XMMs remain conservatively clobbered across cold calls).
fn cold_preserve_most_clobber_set() -> PRegSet {
    let mut set = PRegSet::EMPTY.with(to_wpreg(PReg::Rax));
    for x in 0..16u8 {
        set.insert(to_wxmm(x));
    }
    set
}

pub(super) fn ipra_mask_to_wimmer_clobber_set(mask: IpraClobberMask) -> PRegSet {
    let mut set = PRegSet::EMPTY;
    for bit in 0..16u8 {
        if (mask.gpr_mask & (1u16 << bit)) != 0 {
            let pr = PReg::from_u8(bit);
            if !matches!(pr, PReg::Rsp | PReg::Rbp | PReg::R11) {
                set.insert(to_wpreg(pr));
            }
        }
    }
    for x in 0..16u8 {
        if (mask.xmm_mask & (1u16 << x)) != 0 {
            set.insert(to_wxmm(x));
        }
    }
    set
}

fn div_clobber_set() -> PRegSet {
    PRegSet::EMPTY
        .with(to_wpreg(PReg::Rax))
        .with(to_wpreg(PReg::Rdx))
}

fn make_reg_env(allow_rbp: bool) -> RegEnv {
    // Caller-saved low-8 first (0 REX byte), then caller-saved r8-r10, then callee-saved.
    let mut ints = vec![
        to_wpreg(PReg::Rax),
        to_wpreg(PReg::Rcx),
        to_wpreg(PReg::Rdx),
        to_wpreg(PReg::Rsi),
        to_wpreg(PReg::Rdi),
        to_wpreg(PReg::R8),
        to_wpreg(PReg::R9),
        to_wpreg(PReg::R10),
        to_wpreg(PReg::Rbx),
        to_wpreg(PReg::R12),
        to_wpreg(PReg::R13),
        to_wpreg(PReg::R14),
        to_wpreg(PReg::R15),
    ];
    let mut callee_saved = PRegSet::EMPTY
        .with(to_wpreg(PReg::Rbx))
        .with(to_wpreg(PReg::R12))
        .with(to_wpreg(PReg::R13))
        .with(to_wpreg(PReg::R14))
        .with(to_wpreg(PReg::R15));
    if allow_rbp {
        ints.push(to_wpreg(PReg::Rbp));
        callee_saved.insert(to_wpreg(PReg::Rbp));
    }
    let xmms: Vec<WPReg> = (0..16u8).map(to_wxmm).collect();
    RegEnv {
        has_pair_ldst: false,
        allocatable: [ints, xmms],
        callee_saved,
        partially_saved: PRegSet::EMPTY,
    }
}

#[derive(Clone, Debug)]
enum RematKind {
    None,
    Imm(i64),
    Sym { symbol: String, addend: i64 },
    Slot(i32),
    /// 1-input `Lea(base, disp)` / `Add(base, imm)` rematerialization.
    AddBase(i32),
    /// Bank-1 zero vector/float rematerialization (`pxor`/`vpxor`).
    VecZero(RegClass),
}

/// Main entry point: allocate registers on `mfunc` using Forge's Wimmer live-range
/// splitting allocator. Returns `Ok(RegAllocStats)` on success, or `Err(reason)` if
/// an invariant check fails (caller can fall back to legacy).
pub fn allocate_registers_wimmer(mfunc: &mut MFunc) -> Result<RegAllocStats, String> {
    allocate_registers_wimmer_with_ipra(mfunc, None)
}

/// Main entry point with optional bottom-up IPRA callee clobber masks (Backend v3 M2).
pub fn allocate_registers_wimmer_with_ipra(
    mfunc: &mut MFunc,
    callee_ipra: Option<&HashMap<String, IpraClobberMask>>,
) -> Result<RegAllocStats, String> {
    if mfunc.blocks.is_empty() {
        return Ok(RegAllocStats::default());
    }

    // 1. Normalize CFG & split critical edges.
    normalize_cfg(mfunc);
    // 2. Fuse `AddCarry(lo, Some(c)) + Add(..., c)` into `AddCarry(lo, None) + AdcRI/AdcRR`.
    fuse_add_carry_adc(mfunc);
    // 3. Expand compound fixed-reg instructions.
    expand_fixed_ops(mfunc);
    // 4. Construct strict SSA over all VRegs (eliminating all ParallelCopys).
    let (block_params, block_args) = construct_strict_ssa(mfunc);

    if !kfrc_cfg_ir::PassEnv::get().is_disabled("x64_sink_ptr") {
        for block in &mut mfunc.blocks {
            if block.loop_depth > 0 && !block.is_cold {
                pre_ra::sink_pointer_updates(&mut block.insts);
            }
        }
    }

    let nv = mfunc.vreg_count as usize;
    let n_blocks = mfunc.blocks.len();
    let mut label_to_idx: HashMap<u32, usize> = HashMap::default();
    for (bi, b) in mfunc.blocks.iter().enumerate() {
        label_to_idx.insert(b.label, bi);
    }

    let use_dynamic_realign = mfunc.max_local_slot_align > 16;

    // Wave 2: Detect whether this function is eligible for fixed-frame RSP addressing
    // (freeing `%rbp` as a 14th allocatable callee-saved GPR and omitting `push rbp; mov rsp, rbp`!).
    // Eligible whenever there is NO dynamic realignment (`max_local_slot_align <= 16`),
    // NO incoming stack arguments (`[rbp + disp]` with `disp >= 0`),
    // NO index-reg `%rbp` memory refs, and NO mid-function `%rsp` adjustments.
    let mut uses_pos_rbp_mem = false;
    let mut has_rsp_adjust = false;
    let mut rbp_mem_refs = 0usize;
    for b in &mfunc.blocks {
        for inst in &b.insts {
            match inst {
                MInst::InlineAsm { .. } | MInst::InlineAsmRendered(_) => {
                    has_rsp_adjust = true;
                }
                MInst::AluRI {
                    dst: Reg::Phys(PReg::Rsp),
                    ..
                } => {
                    has_rsp_adjust = true;
                }
                MInst::Load { mem, .. }
                | MInst::LoadSx { mem, .. }
                | MInst::AtomicLoad { mem, .. }
                | MInst::LoadFloat { mem, .. }
                | MInst::LoadXmm128 { mem, .. } | MInst::LoadXmmInt { mem, .. }
                | MInst::LoadVecWide { mem, .. }
                | MInst::Store { mem, .. }
                | MInst::AtomicStore { mem, .. }
                | MInst::StoreFloat { mem, .. }
                | MInst::StoreXmm128 { mem, .. }
                | MInst::StoreVecWide { mem, .. }
                | MInst::StoreImm { mem, .. }
                | MInst::Lea { mem, .. }
                | MInst::CmpRM { mem, .. } | MInst::TestRM { mem, .. }
                | MInst::CmpMI { mem, .. } | MInst::TestMI { mem, .. }
                | MInst::AluRM { mem, .. }
                | MInst::AluMI { mem, .. }
                | MInst::AluMR { mem, .. } => {
                    if (mem.base == Reg::Phys(PReg::Rsp)
                        && !(mem.index.is_none() && (0..mfunc.outgoing_stack_bytes as i32).contains(&mem.disp)))
                        || mem.index.is_some_and(|(r, _)| r == Reg::Phys(PReg::Rsp))
                    {
                        has_rsp_adjust = true;
                    }
                    if mem.index.is_some_and(|(r, _)| r == Reg::Phys(PReg::Rbp)) {
                        uses_pos_rbp_mem = true;
                    }
                    if mem.base == Reg::Phys(PReg::Rbp) {
                        rbp_mem_refs += 1;
                        if mem.disp >= 0 {
                            uses_pos_rbp_mem = true;
                        }
                    }
                }
                MInst::SimdWideXmm {
                    rhs_mem: Some(mem), ..
                }
                | MInst::Vpternlogq512 {
                    src3_mem: Some(mem),
                    ..
                } => {
                    if (mem.base == Reg::Phys(PReg::Rsp)
                        && !(mem.index.is_none() && (0..mfunc.outgoing_stack_bytes as i32).contains(&mem.disp)))
                        || mem.index.is_some_and(|(r, _)| r == Reg::Phys(PReg::Rsp))
                    {
                        has_rsp_adjust = true;
                    }
                    if mem.index.is_some_and(|(r, _)| r == Reg::Phys(PReg::Rbp)) {
                        uses_pos_rbp_mem = true;
                    }
                    if mem.base == Reg::Phys(PReg::Rbp) {
                        rbp_mem_refs += 1;
                        if mem.disp >= 0 {
                            uses_pos_rbp_mem = true;
                        }
                    }
                }
                MInst::SlotAddr { slot_offset, .. } => {
                    rbp_mem_refs += 1;
                    if *slot_offset >= 0 {
                        uses_pos_rbp_mem = true;
                    }
                }
                other => {
                    visit_inst_defs(other, |r| {
                        if matches!(r, Reg::Phys(PReg::Rsp | PReg::Rbp)) {
                            has_rsp_adjust = true;
                        }
                    });
                    visit_inst_uses(other, |r| {
                        if matches!(r, Reg::Phys(PReg::Rsp | PReg::Rbp)) {
                            has_rsp_adjust = true;
                        }
                    });
                }
            }
        }
    }
    let can_use_rsp_frame = !use_dynamic_realign && !uses_pos_rbp_mem && !has_rsp_adjust;

    // 4. Build `RaFunc` + collect remat metadata.
    let mut ra = RaFunc::default();
    ra.vreg_class.resize(nv, RegClass::Int);
    for (i, &cls) in mfunc.vreg_classes.iter().enumerate() {
        if i < nv {
            ra.vreg_class[i] = cls;
        }
    }
    ra.remat.resize(nv, false);
    ra.remat_base.resize(nv, WVReg(u32::MAX));
    ra.block_cold.resize(n_blocks, false);

    let mut remat_info: Vec<RematKind> = vec![RematKind::None; nv];
    let mut inst_op_starts: Vec<u32> = Vec::new();

    let call_clobber_id = ra.add_clobber_set(caller_saved_set());
    let cold_preserve_most_clobber_id = ra.add_clobber_set(cold_preserve_most_clobber_set());
    let div_clobber_id = ra.add_clobber_set(div_clobber_set());
    // Compute exact `use_vex_128` matching `encode.rs` so `push_inst_operands` knows whether
    // non-commutative 128-bit SSE2 ops need `EarlyDef` (`!use_vex_128`) or have 3-operand VEX.
    let uses_wide_vec = mfunc.ret_is_wide_vec
        || mfunc
            .vreg_classes
            .iter()
            .any(|c| matches!(c, RegClass::Vec256 | RegClass::Vec512))
        || mfunc.blocks.iter().any(|b| {
            b.insts.iter().any(|i| {
                matches!(
                    i,
                    MInst::ZeroVecWide { .. }
                        | MInst::LoadVecWide { .. }
                        | MInst::StoreVecWide { .. }
                        | MInst::MovVecWide { .. }
                        | MInst::BroadcastVecWide { .. }
                        | MInst::SimdWideXmm { .. }
                        | MInst::Vpternlogq512 { .. }
                ) || matches!(
                    i,
                    MInst::InlineAsmRendered(asm)
                        if asm.rendered.contains("ymm") || asm.rendered.contains("zmm")
                )
            })
        });
    let use_vex_128 = uses_wide_vec && mfunc.func_allows_avx;
    // Track the deepest loop depth at which each GPR VReg is used so 10-byte 64-bit `movabs`
    // constants hoisted outside a loop are NOT unconditionally rematerialized inside the loop.
    let no_loop_movabs_remat =
        !kfrc_cfg_ir::PassEnv::get().is_disabled("ra_no_loop_movabs_remat");
    let mut max_use_loop_depth = if no_loop_movabs_remat {
        vec![0u16; nv]
    } else {
        Vec::new()
    };
    if no_loop_movabs_remat {
        for blk in &mfunc.blocks {
            let depth = blk.loop_depth;
            if depth == 0 {
                continue;
            }
            for inst in &blk.insts {
                inst.for_each_use_reg(|r| {
                    if let Reg::Virt(v) = r
                        && (v.0 as usize) < nv
                        && depth > max_use_loop_depth[v.0 as usize]
                    {
                        max_use_loop_depth[v.0 as usize] = depth;
                    }
                });
            }
        }
    }

    for bi in 0..n_blocks {
        ra.block_cold[bi] = mfunc.blocks[bi].is_cold;
        ra.begin_block();
        for &pv in &block_params[bi] {
            ra.add_param(WVReg(pv.0));
        }
        let block_inst_len = mfunc.blocks[bi].insts.len();
        let is_div_blk = mfunc.blocks[bi].is_diverging;
        let ends_with_trap = matches!(mfunc.blocks[bi].insts.last(), Some(MInst::Trap));

        for (ii, inst) in mfunc.blocks[bi].insts.iter().enumerate() {
            let op_start = ra.operands.len() as u32;
            inst_op_starts.push(op_start);

            // Record remat / remat_base info on defining instructions.
            match inst {
                MInst::MovImm {
                    dst: Reg::Virt(v),
                    imm,
                } => {
                    let is_loop_movabs = no_loop_movabs_remat
                        && i32::try_from(*imm).is_err()
                        && (*imm as u64) > u32::MAX as u64
                        && max_use_loop_depth[v.0 as usize] > mfunc.blocks[bi].loop_depth;
                    if !is_loop_movabs {
                        ra.remat[v.0 as usize] = true;
                        remat_info[v.0 as usize] = RematKind::Imm(*imm);
                    }
                }
                MInst::LeaSymbol {
                    dst: Reg::Virt(v),
                    symbol,
                    addend,
                    is_tls: false,
                } => {
                    ra.remat[v.0 as usize] = true;
                    remat_info[v.0 as usize] = RematKind::Sym {
                        symbol: symbol.clone(),
                        addend: *addend,
                    };
                }
                MInst::SlotAddr {
                    dst: Reg::Virt(v),
                    slot_offset,
                } if !use_dynamic_realign || *slot_offset < 0 => {
                    ra.remat[v.0 as usize] = true;
                    remat_info[v.0 as usize] = RematKind::Slot(*slot_offset);
                }
                MInst::Lea {
                    dst: Reg::Virt(v),
                    mem:
                        MemOp {
                            base: Reg::Virt(b),
                            index: None,
                            disp,
                        },
                } if *b != *v => {
                    ra.remat_base[v.0 as usize] = WVReg(b.0);
                    remat_info[v.0 as usize] = RematKind::AddBase(*disp);
                }
                MInst::AluRI {
                    op: AluOp::Add,
                    dst: Reg::Virt(v),
                    lhs: Reg::Virt(b),
                    imm,
                    is_32: false,
                } if *b != *v => {
                    ra.remat_base[v.0 as usize] = WVReg(b.0);
                    remat_info[v.0 as usize] = RematKind::AddBase(*imm);
                }
                MInst::ZeroXmm {
                    dst: XmmOperand::Virt(v),
                }
                | MInst::ZeroVecWide {
                    dst: XmmOperand::Virt(v),
                    ..
                } => {
                    ra.remat[v.0 as usize] = true;
                    remat_info[v.0 as usize] = RematKind::VecZero(ra.vreg_class[v.0 as usize]);
                }
                _ => {}
            }

            let is_final_diverging_call = (is_div_blk && ii + 1 == block_inst_len)
                || (ii + 2 == block_inst_len && ends_with_trap);

            let (flags, clobber) = push_inst_operands(
                inst,
                &mut ra,
                call_clobber_id,
                cold_preserve_most_clobber_id,
                div_clobber_id,
                callee_ipra,
                is_final_diverging_call,
                can_use_rsp_frame,
                use_vex_128,
            );
            ra.add_inst(op_start, flags, clobber);
        }

        for s in block_succ_indices(&mfunc.blocks, bi, &label_to_idx) {
            ra.add_succ(s as u32);
        }
        for &av in &block_args[bi] {
            ra.add_arg(WVReg(av.0));
        }
    }

    if !kfrc_cfg_ir::PassEnv::get().is_disabled("static_freq") {
        frequency::estimate(&mut ra, &mfunc.blocks);
    }

    // 5. Run Wimmer allocator (try `rbp_as_gpr` first if zero-frame candidate).
    if kfrc_cfg_ir::PassEnv::get().dump_wimmer {
        eprintln!("=== PRE-WIMMER {} ===", mfunc.symbol);
        for (bi, b) in mfunc.blocks.iter().enumerate() {
            eprintln!("  bb{bi} (lbl={}, params={:?}, args={:?}):", b.label, block_params[bi], block_args[bi]);
            for inst in &b.insts {
                eprintln!("    {inst:?}");
            }
        }
    }
    let mut allocator = RegAllocator::default();
    let mut ra_out = RaOutput::default();
    let env_used = if can_use_rsp_frame {
        // Wave 2: Single-pass Wimmer run with `%rbp` available as the 14th GPR (last in alloc order).
        // If Wimmer uses `%rbp` (high pressure) OR local frame refs are tiny (`<= 4`), we emit a
        // compact RSP-relative fixed frame; otherwise we keep an RBP frame to avoid SIB bytes!
        let env_rbp = make_reg_env(true);
        allocator.run(&ra, &env_rbp, &mut ra_out)?;
        env_rbp
    } else {
        let env_no_rbp = make_reg_env(false);
        allocator.run(&ra, &env_no_rbp, &mut ra_out)?;
        env_no_rbp
    };

    // 6. Compute frame layout, callee-saved registers, and spill slot offsets.
    let is_cold_preserve_most =
        mfunc.calling_conv == kfrc_cfg_ir::ir::CallingConv::ColdPreserveMost;
    let mut used_callee: Vec<PReg> = if is_cold_preserve_most {
        // Pillar 2 `ColdPreserveMost`: preserve EVERY allocated GPR except `rax`, `r11`, `rsp`
        // (and `rbp` is saved/restored by the RBP frame unless `rbp_as_gpr` holds).
        let mut regs = Vec::new();
        for pr in [
            PReg::Rcx,
            PReg::Rdx,
            PReg::Rbx,
            PReg::Rsi,
            PReg::Rdi,
            PReg::R8,
            PReg::R9,
            PReg::R10,
            PReg::R12,
            PReg::R13,
            PReg::R14,
            PReg::R15,
            PReg::Rbp,
        ] {
            if ra_out.used.contains(to_wpreg(pr)) {
                regs.push(pr);
            }
        }
        regs
    } else {
        env_used
            .callee_saved
            .intersect(ra_out.used)
            .iter()
            .map(from_wpreg)
            .collect()
    };
    // Explicitly merge any callee-saved GPRs touched or clobbered by InlineAsm / InlineAsmRendered
    // (and under `ColdPreserveMost`, any GPR clobbered by inner SysV calls / Div / MulHi / MulWide).
    let mut merge_callee = |pr: PReg| {
        let must_save = if is_cold_preserve_most {
            !matches!(pr, PReg::Rax | PReg::R11 | PReg::Rsp | PReg::Rbp)
        } else {
            matches!(
                pr,
                PReg::Rbx | PReg::R12 | PReg::R13 | PReg::R14 | PReg::R15
            )
        };
        if must_save && !used_callee.contains(&pr) {
            used_callee.push(pr);
        }
    };
    for b in &mfunc.blocks {
        for inst in &b.insts {
            match inst {
                MInst::CallDirect {
                    preserve_most: false,
                    ..
                }
                | MInst::CallIndirect { .. }
                    if is_cold_preserve_most =>
                {
                    for &pr in &[
                        PReg::Rcx,
                        PReg::Rdx,
                        PReg::Rsi,
                        PReg::Rdi,
                        PReg::R8,
                        PReg::R9,
                        PReg::R10,
                    ] {
                        merge_callee(pr);
                    }
                }
                MInst::CallDirect {
                    preserve_most: true,
                    args,
                    extra_rets,
                    ..
                } if is_cold_preserve_most => {
                    for &pr_idx in SYSV_ARG_REGS.iter().take(args.len()) {
                        merge_callee(PReg::from_u8(pr_idx));
                    }
                    for &(pr, _) in extra_rets {
                        merge_callee(pr);
                    }
                }
                MInst::Div { .. }
                | MInst::DivRem { .. }
                | MInst::MulHi { .. }
                | MInst::MulWide { .. }
                    if is_cold_preserve_most =>
                {
                    merge_callee(PReg::Rdx);
                }
                MInst::AluRR {
                    op: AluOp::Shl | AluOp::Shr | AluOp::Sar,
                    ..
                }
                | MInst::RotateCl { .. }
                | MInst::ShrdCl { .. }
                    if is_cold_preserve_most =>
                {
                    merge_callee(PReg::Rcx);
                }
                MInst::InlineAsm {
                    clobbers, outputs, ..
                } => {
                    for &c in clobbers {
                        merge_callee(c);
                    }
                    for &(_, pr) in outputs {
                        merge_callee(pr);
                    }
                }
                MInst::InlineAsmRendered(asm) => {
                    for &(pr, _) in &asm.in_gprs {
                        merge_callee(pr);
                    }
                    for bit in 0..16u8 {
                        if (asm.clobber_mask & (1u16 << bit)) != 0 {
                            merge_callee(PReg::from_u8(bit));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    used_callee.sort_by_key(|r| *r as u8);

    // Check if any gap needs an emergency spill slot for `Stack -> Stack` while `R11` holds `Loc::Scratch`.
    let needs_emergency_slot = needs_stack_to_stack_scratch(&ra_out.edits);
    let total_spill_slots = ra_out.num_spill_slots + u32::from(needs_emergency_slot);
    let rbp_used_as_gpr = ra_out.used.contains(to_wpreg(PReg::Rbp));
    let has_any_frame =
        total_spill_slots > 0 || mfunc.local_frame_bytes > 0 || mfunc.outgoing_stack_bytes > 0;
    // Choose RSP fixed-frame whenever `%rbp` is needed as a GPR, OR when there is a frame
    // eligible for RSP addressing with few `[rbp - off]` refs (saves `push rbp; mov rsp, rbp; leave`).
    let relax_rsp = !kfrc_cfg_ir::PassEnv::get().is_disabled("ra_rsp_frame_relax");
    let use_rsp_frame = can_use_rsp_frame
        && (rbp_used_as_gpr
            || mfunc.outgoing_stack_bytes != 0
            || (has_any_frame
                && ((rbp_mem_refs <= 4 && total_spill_slots <= 2)
                    || (relax_rsp
                        && !mfunc.has_calls
                        && total_spill_slots == 0
                        && rbp_mem_refs <= 10
                        && mfunc.local_frame_bytes <= 96))));
    let rbp_as_gpr = !use_dynamic_realign && (rbp_used_as_gpr || use_rsp_frame);

    let frame_reg = if use_rsp_frame || use_dynamic_realign {
        PReg::Rsp
    } else {
        PReg::Rbp
    };
    let mut rsp_local_top: i32 = 0;
    let mut local_shift: i32 = 0;
    let spill_first =
        !use_rsp_frame && !use_dynamic_realign && total_spill_slots > 0 && mfunc.local_frame_bytes > 0;
    let spill_base: u32;

    if use_dynamic_realign {
        // Dynamic frame realignment for `max_local_slot_align > 16`:
        //   [rsp + 0 .. outgoing_bytes)                   : static outgoing stack args
        //   [rsp + spill_base .. spill_base + spills*8)   : Wimmer spill slots (16B aligned base)
        //   [rsp + local_base .. rsp + top)               : local slots (max_align aligned top)
        // Incoming stack args stay at `[rbp + 16 + ...]` (untouched positive RBP offsets).
        let max_align = mfunc.max_local_slot_align.max(16);
        spill_base = align_up(mfunc.outgoing_stack_bytes, 16);
        let local_base = align_up(spill_base + total_spill_slots * 8, max_align);
        let top = align_up(local_base + mfunc.local_frame_bytes, max_align);
        rsp_local_top = top as i32;
        for rk in &mut remat_info {
            if let RematKind::Slot(off) = rk
                && *off < 0
            {
                *off = rsp_local_top + *off;
            }
        }
        mfunc.total_frame_bytes = top;
    } else if use_rsp_frame {
        spill_base = mfunc.outgoing_stack_bytes;
        let local_base = align_up(spill_base + total_spill_slots * 8, 16);
        let top = if has_any_frame {
            align_up(local_base + mfunc.local_frame_bytes, 16)
        } else {
            0
        };
        rsp_local_top = top as i32;
        for rk in &mut remat_info {
            if let RematKind::Slot(off) = rk
                && *off < 0
            {
                *off = rsp_local_top + *off;
            }
        }
        mfunc.total_frame_bytes = top;
    } else {
        if spill_first {
            local_shift = align_up(total_spill_slots * 8, 16) as i32;
            for rk in &mut remat_info {
                if let RematKind::Slot(off) = rk
                    && *off < 0
                {
                    *off -= local_shift;
                }
            }
            spill_base = 0;
        } else {
            spill_base = align_up(mfunc.local_frame_bytes, 16);
        }
        mfunc.total_frame_bytes = if !has_any_frame {
            0
        } else if spill_first {
            align_up(local_shift as u32 + mfunc.local_frame_bytes, 16)
        } else {
            align_up(spill_base + total_spill_slots * 8, 16)
        } + mfunc.outgoing_stack_bytes;
    }

    frame::prioritize_spills(&ra, &mfunc.blocks, &mut ra_out, spill_base);
    let spill_disp = |slot: u32, class: RegClass| -> i32 {
        if use_rsp_frame || use_dynamic_realign {
            (spill_base + slot * 8) as i32
        } else {
            -((spill_base + (slot + class.slot_units()) * 8) as i32)
        }
    };
    let emergency_disp = spill_disp(ra_out.num_spill_slots, RegClass::Int);

    mfunc.rbp_as_gpr = rbp_as_gpr;
    mfunc.used_callee_saved = used_callee;

    // Build dead-remat-def lookup set.
    let dead_insts: HashSet<u32> = ra_out
        .dead_remat_defs
        .iter()
        .map(|&(_, inst_idx)| inst_idx)
        .collect();

    // 7. Emit allocated instructions + allocator `Edits` per block.
    let mut edit_cursor = 0usize;
    let edits = &ra_out.edits;
    let allocs = &ra_out.allocs;
    let mut global_i = 0u32;
    let frame_opt = if use_rsp_frame || use_dynamic_realign || !mfunc.rbp_as_gpr {
        Some(frame_reg)
    } else {
        None
    };
    let spill_range = if frame_opt.is_some() && total_spill_slots > 0 {
        if use_rsp_frame || use_dynamic_realign {
            (
                spill_base as i32,
                (spill_base + total_spill_slots * 8) as i32,
            )
        } else if spill_first {
            (-local_shift, 0)
        } else {
            (
                spill_disp(total_spill_slots - 1, RegClass::Int),
                -(spill_base as i32),
            )
        }
    } else {
        (0, 0)
    };

    let mut new_blocks = Vec::with_capacity(n_blocks);
    let mut reloads = Vec::new();
    for mut blk in std::mem::take(&mut mfunc.blocks) {
        reloads.clear();
        let mut out: Vec<MInst> = Vec::with_capacity(blk.insts.len() + 8);
        for mut inst in blk.insts.drain(..) {
            // Emit all edits scheduled for gap `global_i` (immediately before this instruction).
            if edit_cursor < edits.len() && edits[edit_cursor].gap == global_i {
                let start = edit_cursor;
                while edit_cursor < edits.len() && edits[edit_cursor].gap == global_i {
                    edit_cursor += 1;
                }
                emit_gap_edits(
                    &edits[start..edit_cursor],
                    &remat_info,
                    frame_reg,
                    &spill_disp,
                    emergency_disp,
                    &mut out,
                    &mut reloads,
                );
            }

            let op_start = inst_op_starts[global_i as usize] as usize;
            let skip = dead_insts.contains(&global_i);
            global_i += 1;
            if skip {
                continue;
            }

            apply_inst_allocs(&mut inst, allocs, op_start);
            // Finalize local frame-pointer operands AFTER `apply_inst_allocs`:
            // - When `use_dynamic_realign`: rewrite ONLY negative `[rbp - off]` locals to
            //   `[rsp + rsp_local_top + off]`, leaving positive `[rbp + 16 + ...]` incoming args untouched.
            // - When `can_use_rsp_frame`: pre-RA local `[rbp - off]` operands were handed to Wimmer
            //   as `PReg::Rsp`, so they arrive here as `mem.base == PReg::Rsp && disp < 0`.
            // Record whether `SlotAddr` started non-negative (incoming RBP-relative arg) BEFORE
            // `rewrite_neg_rbp_to_rsp` turns negative local offsets into non-negative RSP offsets!
            let orig_slot_was_pos =
                matches!(inst, MInst::SlotAddr { slot_offset, .. } if slot_offset >= 0);
            if use_dynamic_realign {
                rewrite_neg_rbp_to_rsp(&mut inst, rsp_local_top);
            } else if can_use_rsp_frame {
                if use_rsp_frame {
                    finalize_local_rsp_frame(&mut inst, rsp_local_top);
                } else {
                    restore_local_rsp_to_rbp(&mut inst, local_shift);
                }
            } else if local_shift > 0 {
                shift_local_rbp_offsets(&mut inst, local_shift);
            }
            // Lower `SlotAddr` to `Lea [frame_reg + off]` (matches `eval_machine` & `peephole_phys_block`).
            if let MInst::SlotAddr { dst, slot_offset } = inst {
                let base_reg = if use_dynamic_realign && orig_slot_was_pos {
                    // Positive pre-rewrite SlotAddr refers to incoming RBP-relative stack args.
                    PReg::Rbp
                } else {
                    frame_reg
                };
                inst = MInst::Lea {
                    dst,
                    mem: MemOp::base_disp(Reg::Phys(base_reg), slot_offset),
                };
            }
            // Elide trivial no-op register moves (`dst == src`).
            if matches!(
                inst,
                MInst::Mov { dst, src } if dst == src
            ) || matches!(
                inst,
                MInst::MovXmm { dst, src } | MInst::MovVecWide { dst, src, .. } if dst == src
            ) {
                continue;
            }
            out.push(inst);
        }
        spill_fold::fold_reloads(&mut out, &reloads);
        if mfunc.has_calls && !kfrc_cfg_ir::PassEnv::get().is_disabled("call_moves") {
            call_moves::fold(&mut out, callee_ipra);
        }
        new_blocks.push(MBlock {
            label: blk.label,
            loop_depth: blk.loop_depth,
            is_cold: blk.is_cold,
            is_diverging: blk.is_diverging,
            insts: out,
        });
    }
    // Analyze the actual physical instructions after gap edits. A branch can
    // pass its flags through any number of edge blocks to a second consumer.
    let live_out = |bi: usize, live: &[bool]| ra.block_succs(bi).iter().any(|&s| live[s as usize]);
    let live_in = crate::mir::flags_live_in(n_blocks, |i| &new_blocks[i].insts, live_out);
    for (bi, b) in new_blocks.iter_mut().enumerate() {
        peephole_phys_block(&mut b.insts, false, frame_opt, spill_range, live_out(bi, &live_in));
    }
    mfunc.blocks = new_blocks;

    // 8. Post-RA dead spill-store elimination + CFG/tail-merge cleanup.
    if frame_opt.is_some() && total_spill_slots > 0 {
        let mut spill_offsets: Vec<i32> = (0..total_spill_slots)
            .map(|s| spill_disp(s, RegClass::Int))
            .collect();
        spill_offsets.sort_unstable();
        eliminate_dead_spill_stores(mfunc, frame_reg, &spill_offsets);
    }
    if !kfrc_cfg_ir::PassEnv::get().is_disabled("edge_hoist") {
        crate::post_ra::edge_hoist::run(&mut mfunc.blocks, frame_opt, spill_range);
    }
    post_alloc_cfg_cleanup(mfunc);
    if kfrc_cfg_ir::PassEnv::get().dump_wimmer {
        eprintln!("=== POST-WIMMER {} ===", mfunc.symbol);
        for (bi, b) in mfunc.blocks.iter().enumerate() {
            eprintln!("  bb{bi} (lbl={}):", b.label);
            for inst in &b.insts {
                eprintln!("    {inst:?}");
            }
        }
    }

    let stats = RegAllocStats {
        vregs_total: nv as u32,
        vregs_in_regs: (nv as u32).saturating_sub(ra_out.num_spill_slots),
        vregs_rematerialized: ra_out.dead_remat_defs.len() as u32,
        vregs_spilled: ra_out.num_spill_slots,
        callee_saved_used: mfunc.used_callee_saved.len() as u32,
    };
    Ok(stats)
}
