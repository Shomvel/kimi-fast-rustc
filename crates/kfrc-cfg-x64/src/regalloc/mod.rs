//! Tiered Register Allocator (Issue #24 P0.5 & P1.5).
//!
//! - `FuncTier::FastScalar`: Ultra-fast single-pass linear scan over flattened RPO intervals
//!   with ABI register hinting and caller-saved preference.
//! - `FuncTier::HotLoop`: Loop-depth weighted priority allocation (SSA tree-scan / chordal
//!   spill prioritization) with **constant rematerialization** — constants are never spilled
//!   to stack slots; they are rematerialized directly via `MovImm` when evicted.
//! - Resolves `MInst::ParallelCopy` cleanly (including register swap cycles via scratch `R11`).

mod peephole;
mod post_cfg;
mod rewrite;

pub(crate) use self::peephole::peephole_phys_block;
pub(crate) use self::post_cfg::{eliminate_dead_spill_stores, post_alloc_cfg_cleanup};
use self::rewrite::{coalesce_block_parallel_copies, needs_r10_scratch, rewrite_inst};


use kfrc_body::fx_hash::HashMap;

use kfrc_cfg_ir::abi::SYSV_ARG_REGS;
use crate::isel::{AluOp, MBlock, MFunc, MInst, MemOp, PReg, Reg, VReg, align_up};

/// Allocation decision for one `VReg`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Location {
    Reg(PReg),
    Spill(i32),     // `[rbp + offset]` (negative offset)
    Remat(i64),     // Rematerialized integer constant (zero stack traffic!)
    RematSym(u32),  // Rematerialized `LeaSymbol` (index into `remat_syms`, zero stack traffic!)
    RematSlot(i32), // Rematerialized `SlotAddr` (`[rbp + offset]`, folds directly into MemOp!)
}

#[derive(Clone, Debug)]
struct SymRemat {
    symbol: String,
    addend: i64,
    is_tls: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegAllocStats {
    pub vregs_total: u32,
    pub vregs_in_regs: u32,
    pub vregs_rematerialized: u32,
    pub vregs_spilled: u32,
    pub callee_saved_used: u32,
}

#[derive(Clone, Copy, Debug)]
struct Interval {
    vreg: VReg,
    start: u32,
    end: u32,
    /// Total covered instruction positions across exact live-range segments (for spill-weight density).
    live_len: u32,
    crosses_call: bool,
    crosses_div: bool,
    crosses_shift: bool,
    asm_forbidden_mask: u16,
    spill_weight: u64,
    remat_const: Option<i64>,
    remat_sym: Option<u32>,
    hint: Option<PReg>,
}

/// Allocate physical x86-64 registers in place on `mfunc`, rewriting all `Reg::Virt`
/// operands into `Reg::Phys` and expanding `ParallelCopy` / `Call` / `Div` constraints.
///
/// Uses Forge's Wimmer live-range splitting SSA allocator by default (Issue #29 Part 1.1).
/// Set `KFRC_REGALLOC=legacy` to force the legacy non-splitting allocator for A/B benchmarking.
pub fn allocate_registers(mfunc: &mut MFunc) -> RegAllocStats {
    static USE_LEGACY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let use_legacy = *USE_LEGACY.get_or_init(|| {
        std::env::var("KFRC_REGALLOC")
            .is_ok_and(|v| v.eq_ignore_ascii_case("legacy") || v == "0")
    });
    if !use_legacy {
        let mut cloned = mfunc.clone();
        match crate::wimmer::bridge::allocate_registers_wimmer(&mut cloned) {
            Ok(stats) => {
                *mfunc = cloned;
                return stats;
            }
            Err(_err) => {
                #[cfg(debug_assertions)]
                eprintln!(
                    "kfrc-cfg-x64: wimmer regalloc fallback on `{}`: {_err}",
                    mfunc.symbol
                );
            }
        }
    }
    allocate_registers_legacy(mfunc)
}

fn allocate_registers_legacy(mfunc: &mut MFunc) -> RegAllocStats {
    coalesce_block_parallel_copies(mfunc);
    let n_vregs = mfunc.vreg_count as usize;
    let n_blocks = mfunc.blocks.len();
    let mut start = vec![u32::MAX; n_vregs];
    let mut end = vec![0u32; n_vregs];
    let mut weight = vec![0u64; n_vregs];
    let mut read_count = vec![0u32; n_vregs];
    let mut non_copy_read = vec![false; n_vregs];
    let mut call_positions: Vec<u32> = Vec::new();
    let mut div_positions: Vec<u32> = Vec::new();
    let mut shift_positions: Vec<u32> = Vec::new();
    let mut asm_clobber_positions: Vec<(u32, u16)> = Vec::new();
    let mut asm_all_clobbers: u16 = 0;
    let mut label_to_idx: HashMap<u32, usize> = HashMap::default();
    for (bi, block) in mfunc.blocks.iter().enumerate() {
        label_to_idx.insert(block.label, bi);
    }

    // 1. Scan linear instruction positions, collect per-block `use` / `def` bitsets,
    //    and collect ABI + 2-address + copy coalescing hints.
    let words = n_vregs.div_ceil(64);
    let mut block_use = vec![0u64; n_blocks * words];
    let mut block_def = vec![0u64; n_blocks * words];
    let mut block_start_pos = vec![0u32; n_blocks];
    let mut block_end_pos = vec![0u32; n_blocks];
    // Per-block touched `(first_pos, last_pos)` for exact per-block live-range segments!
    let mut block_touches: Vec<HashMap<u32, (u32, u32)>> = vec![HashMap::default(); n_blocks];
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
    let mut block_falls_through = vec![false; n_blocks];
    let mut block_tail_idx = vec![usize::MAX; n_blocks];

    let mut coalesce_partner: Vec<Option<VReg>> = vec![None; n_vregs];
    let mut coalesce_handover_ok: Vec<bool> = vec![false; n_vregs];
    let mut avoid_partner: Vec<Option<VReg>> = vec![None; n_vregs];
    let mut avoid_rcx: Vec<bool> = vec![false; n_vregs];
    let mut has_indirect_call = false;
    let mut remat_syms: Vec<SymRemat> = Vec::new();
    let mut vreg_remat_sym: Vec<Option<u32>> = vec![None; n_vregs];
    let mut vreg_remat_slot: Vec<Option<i32>> = vec![None; n_vregs];
    let mut vreg_def_count: Vec<u32> = vec![0; n_vregs];
    let mut inferred_hint: Vec<Option<PReg>> = vec![None; n_vregs];
    for (&vr, &pr) in &mfunc.reg_hints {
        if (vr.0 as usize) < n_vregs {
            inferred_hint[vr.0 as usize] = Some(pr);
        }
    }

    // Start at `pos = 1` so every block `bi` has an unused pre-entry sentinel `bs - 1`
    // (allowing live-in values to begin at `bs - 1` and strictly cross instruction 0 at `bs`!).
    let mut pos = 1u32;
    let mut local_def = vec![0u64; words];
    for (bi, block) in mfunc.blocks.iter().enumerate() {
        block_start_pos[bi] = pos;
        local_def.fill(0);
        let mut seen_branch = false;
        let depth_mult = if block.is_cold {
            1u64
        } else {
            match block.loop_depth {
                0 => 16u64,
                1 => 256,
                2 => 4096,
                _ => 65536,
            }
        };
        // Only the FINAL call immediately before `Trap` (or the last instruction of a diverging
        // block) never returns! Earlier calls inside the same cold block DO return and clobber
        // all caller-saved registers, so they MUST be recorded in `call_positions`!
        let mut falls_through = !block.is_diverging;
        let block_inst_len = block.insts.len();
        for (inst_idx, inst) in block.insts.iter().enumerate() {
            let is_final_diverging_call = (block.is_diverging && inst_idx + 1 == block_inst_len)
                || (inst_idx + 2 == block_inst_len
                    && matches!(block.insts.last(), Some(MInst::Trap)));
            if !is_final_diverging_call
                && matches!(inst, MInst::CallDirect { .. } | MInst::CallIndirect { .. })
            {
                call_positions.push(pos);
            }
            if matches!(
                inst,
                MInst::Div { .. } | MInst::MulHi { .. } | MInst::MulWide { .. }
            ) {
                div_positions.push(pos);
            }
            if matches!(
                inst,
                MInst::AluRR {
                    op: AluOp::Shl | AluOp::Shr | AluOp::Sar,
                    ..
                } | MInst::RotateCl { .. }
            ) {
                shift_positions.push(pos);
            }
            if let MInst::InlineAsmRendered(asm) = inst {
                asm_clobber_positions.push((pos, asm.clobber_mask));
                asm_all_clobbers |= asm.clobber_mask;
            }
            let prev_seen_branch = seen_branch;
            match inst {
                MInst::Jmp { target } => {
                    if let Some(&ti) = label_to_idx.get(target) {
                        succs[bi].push(ti);
                    }
                    falls_through = false;
                    seen_branch = true;
                }
                MInst::Jcc { target, .. } => {
                    if let Some(&ti) = label_to_idx.get(target) {
                        succs[bi].push(ti);
                    }
                    seen_branch = true;
                }
                MInst::JumpTable { targets, .. } => {
                    for t in targets {
                        if let Some(&ti) = label_to_idx.get(t)
                            && !succs[bi].contains(&ti)
                        {
                            succs[bi].push(ti);
                        }
                    }
                    falls_through = false;
                    seen_branch = true;
                }
                MInst::Ret { .. } | MInst::Trap => {
                    falls_through = false;
                    seen_branch = true;
                }
                MInst::TailCallDirect { args, .. } => {
                    falls_through = false;
                    seen_branch = true;
                    for (ai, &a) in args.iter().enumerate() {
                        if let Reg::Virt(v) = a
                            && let Some(&pr_code) = SYSV_ARG_REGS.get(ai)
                            && (v.0 as usize) < n_vregs
                            && inferred_hint[v.0 as usize].is_none()
                        {
                            inferred_hint[v.0 as usize] = Some(PReg::from_u8(pr_code));
                        }
                    }
                }
                _ => {}
            }
            if !prev_seen_branch && seen_branch && inst_idx + 1 < block_inst_len {
                block_tail_idx[bi] = inst_idx;
            }
            match inst {
                MInst::Jmp { .. }
                | MInst::Jcc { .. }
                | MInst::JumpTable { .. }
                | MInst::Ret { .. }
                | MInst::Trap
                | MInst::TailCallDirect { .. } => {}
                MInst::Mov {
                    dst: Reg::Phys(pr),
                    src: Reg::Virt(s),
                } => {
                    if (s.0 as usize) < n_vregs && inferred_hint[s.0 as usize].is_none() {
                        inferred_hint[s.0 as usize] = Some(*pr);
                    }
                }
                MInst::Mov {
                    dst: Reg::Virt(d),
                    src: Reg::Virt(s),
                }
                | MInst::Mov32 {
                    dst: Reg::Virt(d),
                    src: Reg::Virt(s),
                }
                | MInst::UnaryNeg {
                    dst: Reg::Virt(d),
                    src: Reg::Virt(s),
                    ..
                }
                | MInst::UnaryNot {
                    dst: Reg::Virt(d),
                    src: Reg::Virt(s),
                    ..
                }
                | MInst::BitOp {
                    dst: Reg::Virt(d),
                    src: Reg::Virt(s),
                    ..
                }
                | MInst::Bswap {
                    dst: Reg::Virt(d),
                    src: Reg::Virt(s),
                    ..
                } => {
                    if (d.0 as usize) < n_vregs && coalesce_partner[d.0 as usize].is_none() {
                        coalesce_partner[d.0 as usize] = Some(*s);
                        coalesce_handover_ok[d.0 as usize] = true;
                    }
                }
                MInst::AluRR {
                    op,
                    dst: Reg::Virt(d),
                    lhs: Reg::Virt(l),
                    rhs,
                    ..
                } => {
                    if (d.0 as usize) < n_vregs && coalesce_partner[d.0 as usize].is_none() {
                        coalesce_partner[d.0 as usize] = Some(*l);
                        coalesce_handover_ok[d.0 as usize] = true;
                    }
                    // Non-commutative 2-address `d = l - r` / `l << r` / `l >> r`: avoid assigning
                    // `d` to `r`'s physical register (which forces a 12-byte scratch swap!).
                    if matches!(
                        op,
                        crate::isel::AluOp::Sub
                            | crate::isel::AluOp::Shl
                            | crate::isel::AluOp::Shr
                            | crate::isel::AluOp::Sar
                    ) && let Reg::Virt(rv) = *rhs
                        && (d.0 as usize) < n_vregs
                        && avoid_partner[d.0 as usize].is_none()
                    {
                        avoid_partner[d.0 as usize] = Some(rv);
                    }
                    // Variable shift uses `cl` (`rcx`) on x86-64: hint `rhs -> Rcx` and avoid
                    // assigning `dst`/`lhs` to `Rcx` (eliminates 12-byte `%r11` shift swap dance!).
                    if matches!(
                        op,
                        crate::isel::AluOp::Shl
                            | crate::isel::AluOp::Shr
                            | crate::isel::AluOp::Sar
                    ) {
                        if (d.0 as usize) < n_vregs {
                            avoid_rcx[d.0 as usize] = true;
                        }
                        if (l.0 as usize) < n_vregs {
                            avoid_rcx[l.0 as usize] = true;
                        }
                        if let Reg::Virt(rv) = *rhs
                            && (rv.0 as usize) < n_vregs
                            && inferred_hint[rv.0 as usize].is_none()
                        {
                            inferred_hint[rv.0 as usize] = Some(PReg::Rcx);
                        }
                    }
                }
                MInst::RotateImm {
                    dst: Reg::Virt(d),
                    src: Reg::Virt(s),
                    ..
                } => {
                    if (d.0 as usize) < n_vregs && coalesce_partner[d.0 as usize].is_none() {
                        coalesce_partner[d.0 as usize] = Some(*s);
                        coalesce_handover_ok[d.0 as usize] = true;
                    }
                }
                MInst::RotateCl {
                    dst: Reg::Virt(d),
                    src: Reg::Virt(s),
                    cnt,
                    ..
                } => {
                    if (d.0 as usize) < n_vregs {
                        if coalesce_partner[d.0 as usize].is_none() {
                            coalesce_partner[d.0 as usize] = Some(*s);
                            coalesce_handover_ok[d.0 as usize] = true;
                        }
                        avoid_rcx[d.0 as usize] = true;
                    }
                    if (s.0 as usize) < n_vregs {
                        avoid_rcx[s.0 as usize] = true;
                    }
                    if let Reg::Virt(cv) = *cnt
                        && (cv.0 as usize) < n_vregs
                    {
                        if (d.0 as usize) < n_vregs && avoid_partner[d.0 as usize].is_none() {
                            avoid_partner[d.0 as usize] = Some(cv);
                        }
                        if inferred_hint[cv.0 as usize].is_none() {
                            inferred_hint[cv.0 as usize] = Some(PReg::Rcx);
                        }
                    }
                }
                MInst::AluOverflow {
                    is_sub,
                    dst: Reg::Virt(d),
                    lhs: Reg::Virt(l),
                    rhs,
                    ..
                } => {
                    if (d.0 as usize) < n_vregs && coalesce_partner[d.0 as usize].is_none() {
                        coalesce_partner[d.0 as usize] = Some(*l);
                        coalesce_handover_ok[d.0 as usize] = true;
                    }
                    if *is_sub
                        && let Reg::Virt(rv) = *rhs
                        && (d.0 as usize) < n_vregs
                        && avoid_partner[d.0 as usize].is_none()
                    {
                        avoid_partner[d.0 as usize] = Some(rv);
                    }
                }
                MInst::ShrdImm {
                    dst: Reg::Virt(d),
                    lo: Reg::Virt(l),
                    hi,
                    ..
                } => {
                    if (d.0 as usize) < n_vregs && coalesce_partner[d.0 as usize].is_none() {
                        coalesce_partner[d.0 as usize] = Some(*l);
                        coalesce_handover_ok[d.0 as usize] = true;
                    }
                    if let Reg::Virt(hv) = *hi
                        && (d.0 as usize) < n_vregs
                        && avoid_partner[d.0 as usize].is_none()
                    {
                        avoid_partner[d.0 as usize] = Some(hv);
                    }
                }
                MInst::AddCarry {
                    dst_lo: Reg::Virt(d),
                    lhs: Reg::Virt(l),
                    ..
                }
                | MInst::AdcRR {
                    dst: Reg::Virt(d),
                    lhs: Reg::Virt(l),
                    ..
                }
                | MInst::AdcRI {
                    dst: Reg::Virt(d),
                    lhs: Reg::Virt(l),
                    ..
                } => {
                    if (d.0 as usize) < n_vregs && coalesce_partner[d.0 as usize].is_none() {
                        coalesce_partner[d.0 as usize] = Some(*l);
                        coalesce_handover_ok[d.0 as usize] = true;
                    }
                }
                MInst::AluRI {
                    dst: Reg::Virt(d),
                    lhs: Reg::Virt(l),
                    ..
                } => {
                    if (d.0 as usize) < n_vregs && coalesce_partner[d.0 as usize].is_none() {
                        coalesce_partner[d.0 as usize] = Some(*l);
                        coalesce_handover_ok[d.0 as usize] = true;
                    }
                }
                MInst::Lea {
                    dst: Reg::Virt(d),
                    mem,
                } => {
                    if let Reg::Virt(base_v) = mem.base
                        && mem.index.is_none()
                        && (d.0 as usize) < n_vregs
                        && coalesce_partner[d.0 as usize].is_none()
                    {
                        coalesce_partner[d.0 as usize] = Some(base_v);
                        coalesce_handover_ok[d.0 as usize] = true;
                    }
                }
                MInst::CMov {
                    dst: Reg::Virt(d),
                    src,
                    fallback: Reg::Virt(fb),
                    ..
                } => {
                    if (d.0 as usize) < n_vregs && coalesce_partner[d.0 as usize].is_none() {
                        coalesce_partner[d.0 as usize] = Some(*fb);
                        coalesce_handover_ok[d.0 as usize] = true;
                    }
                    if let Reg::Virt(sv) = *src
                        && (d.0 as usize) < n_vregs
                        && avoid_partner[d.0 as usize].is_none()
                    {
                        avoid_partner[d.0 as usize] = Some(sv);
                    }
                }
                MInst::Div {
                    dst,
                    lhs,
                    is_rem,
                    ..
                } => {
                    if let Reg::Virt(l) = *lhs
                        && (l.0 as usize) < n_vregs
                        && inferred_hint[l.0 as usize].is_none()
                    {
                        inferred_hint[l.0 as usize] = Some(PReg::Rax);
                    }
                    if let Reg::Virt(d) = *dst
                        && (d.0 as usize) < n_vregs
                        && inferred_hint[d.0 as usize].is_none()
                    {
                        inferred_hint[d.0 as usize] =
                            Some(if *is_rem { PReg::Rdx } else { PReg::Rax });
                    }
                }
                MInst::MulHi { dst, lhs, .. } => {
                    if let Reg::Virt(l) = *lhs
                        && (l.0 as usize) < n_vregs
                        && inferred_hint[l.0 as usize].is_none()
                    {
                        inferred_hint[l.0 as usize] = Some(PReg::Rax);
                    }
                    if let Reg::Virt(d) = *dst
                        && (d.0 as usize) < n_vregs
                        && inferred_hint[d.0 as usize].is_none()
                    {
                        inferred_hint[d.0 as usize] = Some(PReg::Rdx);
                    }
                }
                MInst::MulWide {
                    dst_lo,
                    dst_hi,
                    lhs,
                    ..
                } => {
                    if let Reg::Virt(l) = *lhs
                        && (l.0 as usize) < n_vregs
                        && inferred_hint[l.0 as usize].is_none()
                    {
                        inferred_hint[l.0 as usize] = Some(PReg::Rax);
                    }
                    if let Reg::Virt(dl) = *dst_lo
                        && (dl.0 as usize) < n_vregs
                        && inferred_hint[dl.0 as usize].is_none()
                    {
                        inferred_hint[dl.0 as usize] = Some(PReg::Rax);
                    }
                    if let Reg::Virt(dh) = *dst_hi
                        && (dh.0 as usize) < n_vregs
                        && inferred_hint[dh.0 as usize].is_none()
                    {
                        inferred_hint[dh.0 as usize] = Some(PReg::Rdx);
                    }
                }
                MInst::CallDirect { args, ret, ret2, .. } => {
                    for (ai, &a) in args.iter().enumerate() {
                        if let Reg::Virt(v) = a
                            && let Some(&pr_code) = SYSV_ARG_REGS.get(ai)
                            && (v.0 as usize) < n_vregs
                            && inferred_hint[v.0 as usize].is_none()
                        {
                            inferred_hint[v.0 as usize] = Some(PReg::from_u8(pr_code));
                        }
                    }
                    if let Some(Reg::Virt(r)) = *ret
                        && (r.0 as usize) < n_vregs
                        && inferred_hint[r.0 as usize].is_none()
                    {
                        inferred_hint[r.0 as usize] = Some(PReg::Rax);
                    }
                    if let Some(Reg::Virt(r2)) = *ret2
                        && (r2.0 as usize) < n_vregs
                        && inferred_hint[r2.0 as usize].is_none()
                    {
                        inferred_hint[r2.0 as usize] = Some(PReg::Rdx);
                    }
                }
                MInst::CallIndirect { args, ret, ret2, .. } => {
                    has_indirect_call = true;
                    for (ai, &a) in args.iter().enumerate() {
                        if let Reg::Virt(v) = a
                            && let Some(&pr_code) = SYSV_ARG_REGS.get(ai)
                            && (v.0 as usize) < n_vregs
                            && inferred_hint[v.0 as usize].is_none()
                        {
                            inferred_hint[v.0 as usize] = Some(PReg::from_u8(pr_code));
                        }
                    }
                    if let Some(Reg::Virt(r)) = *ret
                        && (r.0 as usize) < n_vregs
                        && inferred_hint[r.0 as usize].is_none()
                    {
                        inferred_hint[r.0 as usize] = Some(PReg::Rax);
                    }
                    if let Some(Reg::Virt(r2)) = *ret2
                        && (r2.0 as usize) < n_vregs
                        && inferred_hint[r2.0 as usize].is_none()
                    {
                        inferred_hint[r2.0 as usize] = Some(PReg::Rdx);
                    }
                }
                MInst::SlotAddr {
                    dst: Reg::Virt(d),
                    slot_offset,
                } => {
                    if (d.0 as usize) < n_vregs && vreg_remat_slot[d.0 as usize].is_none() {
                        vreg_remat_slot[d.0 as usize] = Some(*slot_offset);
                    }
                }
                MInst::LeaSymbol {
                    dst: Reg::Virt(d),
                    symbol,
                    addend,
                    is_tls,
                } if !*is_tls => {
                    if (d.0 as usize) < n_vregs && vreg_remat_sym[d.0 as usize].is_none() {
                        let idx = remat_syms.len() as u32;
                        remat_syms.push(SymRemat {
                            symbol: symbol.clone(),
                            addend: *addend,
                            is_tls: false,
                        });
                        vreg_remat_sym[d.0 as usize] = Some(idx);
                    }
                }
                MInst::ParallelCopy(pairs) => {
                    for &(d, s) in pairs {
                        if let (Reg::Virt(dv), Reg::Virt(sv)) = (d, s)
                            && (dv.0 as usize) < n_vregs
                            && coalesce_partner[dv.0 as usize].is_none()
                        {
                            coalesce_partner[dv.0 as usize] = Some(sv);
                        }
                    }
                }
                MInst::InlineAsmRendered(asm) => {
                    for &(preg, src) in &asm.in_gprs {
                        if let Reg::Virt(v) = src
                            && (v.0 as usize) < n_vregs
                            && inferred_hint[v.0 as usize].is_none()
                        {
                            inferred_hint[v.0 as usize] = Some(preg);
                        }
                    }
                }
                _ => {}
            }

            // Record reads FIRST (upward-exposed if not yet defined in this block), then defs!
            // Note: defs occurring AFTER a mid-block `Jcc`/`Jmp` do NOT kill values live-in to
            // the earlier branch's target, so they only update `local_def`, not `block_def[bi]`!
            let is_copy_only_reader = matches!(
                inst,
                MInst::Mov { .. }
                    | MInst::ParallelCopy(_)
                    | MInst::CallDirect { .. }
                    | MInst::TailCallDirect { .. }
                    | MInst::CallIndirect { .. }
                    | MInst::InlineAsm { .. }
                    | MInst::InlineAsmRendered(_)
            );
            for_each_use_vreg(inst, |vr| {
                let i = vr.0 as usize;
                if i < n_vregs {
                    start[i] = start[i].min(pos);
                    end[i] = end[i].max(pos);
                    block_touches[bi]
                        .entry(vr.0)
                        .and_modify(|e| {
                            e.0 = e.0.min(pos);
                            e.1 = e.1.max(pos);
                        })
                        .or_insert((pos, pos));
                    weight[i] = weight[i].saturating_add(depth_mult);
                    read_count[i] = read_count[i].saturating_add(1);
                    if !is_copy_only_reader {
                        non_copy_read[i] = true;
                    }
                    let w = i / 64;
                    let mask = 1u64 << (i % 64);
                    if block_tail_idx[bi] == usize::MAX && (local_def[w] & mask) == 0 {
                        block_use[bi * words + w] |= mask;
                    }
                }
            });
            for_each_def_vreg(inst, |vr| {
                let i = vr.0 as usize;
                if i < n_vregs {
                    vreg_def_count[i] = vreg_def_count[i].saturating_add(1);
                    start[i] = start[i].min(pos);
                    end[i] = end[i].max(pos);
                    block_touches[bi]
                        .entry(vr.0)
                        .and_modify(|e| {
                            e.0 = e.0.min(pos);
                            e.1 = e.1.max(pos);
                        })
                        .or_insert((pos, pos));
                    weight[i] = weight[i].saturating_add(depth_mult);
                    let w = i / 64;
                    let mask = 1u64 << (i % 64);
                    local_def[w] |= mask;
                    if block_tail_idx[bi] == usize::MAX {
                        block_def[bi * words + w] |= mask;
                    }
                }
            });
            pos += 1;
        }
        block_falls_through[bi] = falls_through;
        if falls_through && bi + 1 < n_blocks {
            succs[bi].push(bi + 1);
        }
        block_end_pos[bi] = pos;
        // 2-slot sentinel gap between blocks: `block_end_pos[bi] = P`, next block's live-in
        // pre-entry sentinel is `P + 1` (`bs - 1`), and next block's first instruction is `P + 2` (`bs`).
        pos += 2;
    }

    // 2. True backward block-level bitset liveness (`live_in` / `live_out`) + exact per-VReg
    //    sorted live-range segments (`live_ranges[i]`) preserving lifetime holes across cold blocks
    //    and sibling branches!
    let mut live_in = vec![0u64; n_blocks * words];
    let mut live_out = vec![0u64; n_blocks * words];
    let mut live_ranges: Vec<Vec<(u32, u32)>> = vec![Vec::new(); n_vregs];
    let push_seg = |segs: &mut Vec<(u32, u32)>, lo: u32, hi: u32| {
        if let Some(last) = segs.last_mut()
            && last.1.saturating_add(1) >= lo
        {
            last.1 = last.1.max(hi);
        } else {
            segs.push((lo, hi));
        }
    };
    if words > 0 {
        let mut tail_live = vec![0u64; words];
        loop {
            let mut changed = false;
            for bi in (0..n_blocks).rev() {
                let b_base = bi * words;
                let tstart = block_tail_idx[bi];
                if tstart == usize::MAX {
                    for w in 0..words {
                        let mut out_w = 0u64;
                        for &si in &succs[bi] {
                            out_w |= live_in[si * words + w];
                        }
                        let in_w =
                            block_use[b_base + w] | (out_w & !block_def[b_base + w]);
                        if out_w != live_out[b_base + w] || in_w != live_in[b_base + w] {
                            live_out[b_base + w] = out_w;
                            live_in[b_base + w] = in_w;
                            changed = true;
                        }
                    }
                } else {
                    // Exact reverse intra-block transfer across post-branch edge copies so
                    // `BlockParam` defs emitted after `Jcc` NEVER leak backward into `live_in[bi]`!
                    if block_falls_through[bi] && bi + 1 < n_blocks {
                        let next_base = (bi + 1) * words;
                        tail_live.copy_from_slice(&live_in[next_base..next_base + words]);
                    } else {
                        tail_live.fill(0);
                    }
                    for inst in mfunc.blocks[bi].insts[tstart..].iter().rev() {
                        match inst {
                            MInst::Jmp { target } => {
                                if let Some(&ti) = label_to_idx.get(target) {
                                    let t_base = ti * words;
                                    tail_live.copy_from_slice(&live_in[t_base..t_base + words]);
                                } else {
                                    tail_live.fill(0);
                                }
                            }
                            MInst::Ret { .. } | MInst::Trap | MInst::TailCallDirect { .. } => {
                                tail_live.fill(0);
                            }
                            MInst::JumpTable { targets, .. } => {
                                tail_live.fill(0);
                                for t in targets {
                                    if let Some(&ti) = label_to_idx.get(t) {
                                        let t_base = ti * words;
                                        for w in 0..words {
                                            tail_live[w] |= live_in[t_base + w];
                                        }
                                    }
                                }
                            }
                            MInst::Jcc { target, .. } => {
                                if let Some(&ti) = label_to_idx.get(target) {
                                    let t_base = ti * words;
                                    for w in 0..words {
                                        tail_live[w] |= live_in[t_base + w];
                                    }
                                }
                            }
                            _ => {}
                        }
                        for_each_def_vreg(inst, |vr| {
                            let i = vr.0 as usize;
                            if i < n_vregs {
                                tail_live[i / 64] &= !(1u64 << (i % 64));
                            }
                        });
                        for_each_use_vreg(inst, |vr| {
                            let i = vr.0 as usize;
                            if i < n_vregs {
                                tail_live[i / 64] |= 1u64 << (i % 64);
                            }
                        });
                    }
                    for w in 0..words {
                        let mut out_w = 0u64;
                        for &si in &succs[bi] {
                            out_w |= live_in[si * words + w];
                        }
                        let in_w =
                            block_use[b_base + w] | (tail_live[w] & !block_def[b_base + w]);
                        if out_w != live_out[b_base + w] || in_w != live_in[b_base + w] {
                            live_out[b_base + w] = out_w;
                            live_in[b_base + w] = in_w;
                            changed = true;
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }
        for bi in 0..n_blocks {
            let b_base = bi * words;
            let bs = block_start_pos[bi];
            let be = block_end_pos[bi];
            let touches = &block_touches[bi];
            // Emit segments for all vregs live-in or live-out of block `bi`.
            for w in 0..words {
                let mut bits_any = live_in[b_base + w] | live_out[b_base + w];
                while bits_any != 0 {
                    let tz = bits_any.trailing_zeros() as usize;
                    let mask = 1u64 << tz;
                    bits_any &= bits_any - 1;
                    let i = w * 64 + tz;
                    if i >= n_vregs {
                        continue;
                    }
                    let is_in = (live_in[b_base + w] & mask) != 0;
                    let is_out = (live_out[b_base + w] & mask) != 0;
                    let touch = touches.get(&(i as u32)).copied();
                    let seg_lo = if is_in {
                        bs - 1
                    } else {
                        touch.map_or(bs, |(lo, _)| lo)
                    };
                    let seg_hi = if is_out {
                        be
                    } else {
                        touch.map_or(bs, |(_, hi)| hi)
                    };
                    push_seg(&mut live_ranges[i], seg_lo, seg_hi.max(seg_lo));
                    start[i] = start[i].min(seg_lo);
                    end[i] = end[i].max(seg_hi);
                }
            }
            // Emit segments for strictly block-local vregs (neither live-in nor live-out of `bi`).
            for (&vr_raw, &(lo, hi)) in touches {
                let i = vr_raw as usize;
                let w = i / 64;
                let mask = 1u64 << (i % 64);
                if ((live_in[b_base + w] | live_out[b_base + w]) & mask) == 0 {
                    push_seg(&mut live_ranges[i], lo, hi);
                }
            }
        }
    }

    let ranges_cross_any = |segs: &[(u32, u32)], points: &[u32]| -> bool {
        if segs.is_empty() || points.is_empty() {
            return false;
        }
        let mut pi = 0usize;
        for &(lo, hi) in segs {
            if lo >= hi {
                continue;
            }
            if pi < points.len() && points[pi] <= lo {
                pi += points[pi..].partition_point(|&p| p <= lo);
            }
            if pi < points.len() && points[pi] < hi {
                return true;
            }
        }
        false
    };

    let ranges_overlap = |a: &[(u32, u32)], b: &[(u32, u32)]| -> bool {
        let (mut i, mut j) = (0usize, 0usize);
        while i < a.len() && j < b.len() {
            let (a0, a1) = a[i];
            let (b0, b1) = b[j];
            if a0 <= b1 && b0 <= a1 {
                return true;
            }
            if a1 < b1 {
                i += 1;
            } else {
                j += 1;
            }
        }
        false
    };

    // Propagate fixed ABI/return/shift hints backward along coalescing chains (`dst -> partner`)
    // so e.g. `val -> shift -> and -> return Rax` allocates `val` directly into `Rax`!
    for _ in 0..3 {
        for i in (0..n_vregs).rev() {
            if let Some(h) = inferred_hint[i]
                && let Some(p) = coalesce_partner[i]
                && (p.0 as usize) < n_vregs
                && inferred_hint[p.0 as usize].is_none()
            {
                inferred_hint[p.0 as usize] = Some(h);
            }
        }
    }

    // Pre-rematerialize copy-only `MovImm` constants BEFORE linear scan!
    // When a constant is only consumed by `Mov`/`ParallelCopy`/`Call` args, emitting `MovImm`
    // directly into the target register eliminates both the intermediate register AND the `mov`!
    let mut locations: Vec<Location> = vec![Location::Reg(PReg::Rax); n_vregs];
    let mut pre_remat_count = 0u32;
    let mut intervals: Vec<Interval> = Vec::with_capacity(n_vregs);
    for i in 0..n_vregs {
        if start[i] == u32::MAX {
            continue;
        }
        let vr = VReg(i as u32);
        let remat_const = mfunc.remat_consts.get(&vr).copied();
        let remat_sym = if vreg_def_count[i] == 1 {
            vreg_remat_sym[i]
        } else {
            None
        };
        if let Some(imm) = remat_const
            && !non_copy_read[i]
            && read_count[i] <= 2
            && i32::try_from(imm).is_ok()
        {
            locations[i] = Location::Remat(imm);
            pre_remat_count += 1;
            continue;
        }
        // Pre-rematerialize every single-def `SlotAddr` (`lea [rbp - off]`)!
        // `resolve_mem` folds `RematSlot(off)` straight into `[rbp + off + disp]` with
        // ZERO `lea` instructions and ZERO physical registers occupied (freeing rbx/r12-r15!).
        if vreg_def_count[i] == 1
            && let Some(slot_off) = vreg_remat_slot[i]
        {
            locations[i] = Location::RematSlot(slot_off);
            pre_remat_count += 1;
            continue;
        }
        // Pre-rematerialize single-use `LeaSymbol` outside loops (e.g. cold panic `&'static Location`
        // strings), while keeping loop-resident table addresses (`weight > 32`) in a hoisted register!
        if let Some(sidx) = remat_sym && read_count[i] <= 1 && weight[i] <= 32 {
            locations[i] = Location::RematSym(sidx);
            pre_remat_count += 1;
            continue;
        }
        // Exact per-segment crossing tests: cold/sibling calls/divs/shifts in lifetime holes
        // never falsely restrict hot-loop variables to callee-saved registers!
        let segs = &live_ranges[i];
        let crosses_call = ranges_cross_any(segs, &call_positions);
        let crosses_div = ranges_cross_any(segs, &div_positions);
        let crosses_shift = ranges_cross_any(segs, &shift_positions);
        let mut asm_forbidden_mask = 0u16;
        if !asm_clobber_positions.is_empty() {
            for &(apos, cmask) in &asm_clobber_positions {
                if segs.iter().any(|&(s, e)| s < apos && e > apos) {
                    asm_forbidden_mask |= cmask;
                }
            }
        }
        let live_len = segs
            .iter()
            .fold(0u32, |acc, &(s, e)| acc.saturating_add(e.saturating_sub(s).saturating_add(1)))
            .max(1);
        intervals.push(Interval {
            vreg: vr,
            start: start[i],
            end: end[i],
            live_len,
            crosses_call,
            crosses_div,
            crosses_shift,
            asm_forbidden_mask,
            spill_weight: weight[i],
            remat_const,
            remat_sym,
            hint: inferred_hint[i],
        });
    }
    intervals.sort_by_key(|iv| (iv.start, iv.end));

    // 3. Linear-scan (FastScalar) or loop-weighted priority scan (HotLoop) allocation
    //    with spill-slot reuse (free list), dynamic `R10` reclaim, and frameless `Rbp` reclaim
    //    (up to 14 allocatable GPRs when 0 frame/spills occur!).
    let base_locations = locations;
    let spill_first = mfunc.local_frame_bytes > 48;
    let base_uses_rbp = mfunc.local_frame_bytes > 0
        || base_locations
            .iter()
            .any(|l| matches!(l, Location::RematSlot(_)))
        || mfunc.blocks.iter().any(|b| {
            b.insts.iter().any(|inst| match inst {
                MInst::SlotAddr { .. }
                | MInst::InlineAsm { .. }
                | MInst::InlineAsmRendered(_) => true,
                MInst::Load { mem, .. }
                | MInst::AtomicLoad { mem, .. }
                | MInst::LoadXmm128 { mem, .. }
                | MInst::LoadVecWide { mem, .. }
                | MInst::Store { mem, .. }
                | MInst::AtomicStore { mem, .. }
                | MInst::StoreXmm128 { mem, .. }
                | MInst::StoreVecWide { mem, .. }
                | MInst::StoreImm { mem, .. }
                | MInst::Lea { mem, .. }
                | MInst::CmpRM { mem, .. }
                | MInst::CmpMI { mem, .. }
                | MInst::AluRM { mem, .. } => {
                    mem.base == Reg::Phys(PReg::Rbp)
                        || mem.index.is_some_and(|(r, _)| r == Reg::Phys(PReg::Rbp))
                }
                MInst::SimdWideXmm {
                    rhs_mem: Some(mem), ..
                } => {
                    mem.base == Reg::Phys(PReg::Rbp)
                        || mem.index.is_some_and(|(r, _)| r == Reg::Phys(PReg::Rbp))
                }
                _ => false,
            })
        });
    // Wave E3: When `!has_indirect_call`, allow `(allow_r10=true, allow_rbp=false)` EVEN WITH
    // spills whenever `needs_r10_scratch` is false — unlocking 13 GPRs (instead of 12) for
    // high-pressure functions like `ryu::format64`, `base64`, and `itoa`!
    let attempts: &[(bool, bool)] = match (has_indirect_call, base_uses_rbp) {
        (false, false) => &[(true, true), (false, true), (true, false), (false, false)],
        (true, false) => &[(false, true), (false, false)],
        (false, true) => &[(true, false), (false, false)],
        (true, true) => &[(false, false)],
    };
    let mut final_locations = Vec::new();
    let mut used_callee: Vec<PReg> = Vec::new();
    let mut spill_cursor = 0u32;
    let mut stats = RegAllocStats::default();
    let mut r10_is_scratch = true;

    // Wave E3: Spill-weight density (`base_weight * 32 / live_len`) so short high-frequency
    // live ranges inside tight loops beat long, sparsely-used cross-function values!
    let eff_weight = |a: &Interval| -> u64 {
        let base_w = if let Some(c) = a.remat_const {
            if i32::try_from(c).is_ok() {
                a.spill_weight / 8
            } else {
                // Keep 10-byte 64-bit `movabsq` constants pinned in hot loops over colder values.
                a.spill_weight / 2
            }
        } else if a.remat_sym.is_some() {
            // Keep 7-byte `leaq sym(%rip)` symbol addresses pinned in hot loops over colder values.
            a.spill_weight / 2
        } else {
            a.spill_weight
        };
        let density = base_w.saturating_mul(32) / u64::from(a.live_len.max(2));
        if base_w > 0 { density.max(1) } else { 0 }
    };
    let is_cheap_remat = |a: &Interval| -> bool {
        a.remat_const.is_some_and(|c| i32::try_from(c).is_ok()) && a.spill_weight < 16
    };

    for &(allow_r10, allow_rbp) in attempts {
        let mut locations = base_locations.clone();
        // Per-physical-register active intervals (pairwise disjoint by `live_ranges`!).
        let mut reg_users: [Vec<Interval>; 16] = std::array::from_fn(|_| Vec::new());
        let mut active_spills: Vec<(u32, i32)> = Vec::new();
        let mut free_spills: Vec<(u32, i32)> = Vec::new();
        let mut free_caller: Vec<PReg> = if allow_r10 {
            vec![
                PReg::R10,
                PReg::R9,
                PReg::R8,
                PReg::Rdi,
                PReg::Rsi,
                PReg::Rdx,
                PReg::Rcx,
                PReg::Rax,
            ]
        } else {
            vec![
                PReg::R9,
                PReg::R8,
                PReg::Rdi,
                PReg::Rsi,
                PReg::Rdx,
                PReg::Rcx,
                PReg::Rax,
            ]
        };
        let mut free_callee: Vec<PReg> = if allow_rbp {
            vec![
                PReg::Rbp,
                PReg::R15,
                PReg::R14,
                PReg::R13,
                PReg::R12,
                PReg::Rbx,
            ]
        } else {
            vec![
                PReg::R15,
                PReg::R14,
                PReg::R13,
                PReg::R12,
                PReg::Rbx,
            ]
        };
        let all_attempt_regs: Vec<PReg> = free_caller
            .iter()
            .rev()
            .chain(free_callee.iter().rev())
            .copied()
            .collect();
        let mut cur_used_callee: Vec<PReg> = Vec::new();
        let mut cur_spill_cursor = if spill_first {
            0u32
        } else {
            mfunc.local_frame_bytes
        };
        let mut cur_stats = RegAllocStats {
            vregs_total: intervals.len() as u32 + pre_remat_count,
            vregs_rematerialized: pre_remat_count,
            ..Default::default()
        };

        let alloc_spill = |iv_start: u32,
                           iv_end: u32,
                           cursor: &mut u32,
                           free_spills: &mut Vec<(u32, i32)>,
                           active_spills: &mut Vec<(u32, i32)>|
         -> i32 {
            // Stage S4: Prefer reusing the spill slot closest to `-8` (`>= -128` `disp8`!)
            // so reloads/stores stay 4-5B instead of 7-8B `disp32`.
            let best_pos = free_spills
                .iter()
                .enumerate()
                .filter(|&(_, &(ended, _))| ended < iv_start)
                .max_by_key(|&(_, &(_, off))| off)
                .map(|(i, _)| i);
            let off = if let Some(pos) = best_pos {
                free_spills.swap_remove(pos).1
            } else {
                *cursor = align_up(*cursor, 8) + 8;
                -(*cursor as i32)
            };
            active_spills.push((iv_end, off));
            off
        };

        let pop_avoiding = |pool: &mut Vec<PReg>, avoid: Option<PReg>| -> Option<PReg> {
            // Stage S1: Always prefer low-8 GPRs (`rax..rdi`, 0 REX byte!) before `r8..r15`.
            for want_low in [true, false] {
                if let Some(av) = avoid
                    && pool.len() > 1
                    && let Some(pos) = pool
                        .iter()
                        .rposition(|&r| ((r as u8) < 8) == want_low && r != av)
                {
                    return Some(pool.remove(pos));
                }
            }
            for want_low in [true, false] {
                if let Some(pos) = pool.iter().rposition(|&r| ((r as u8) < 8) == want_low) {
                    return Some(pool.remove(pos));
                }
            }
            pool.pop()
        };

        for &iv in &intervals {
            // Expire finished register intervals AND finished spill slots!
            for &pr in &all_attempt_regs {
                let users = &mut reg_users[pr as usize];
                if users.is_empty() {
                    continue;
                }
                users.retain(|a| !(a.end <= iv.start && a.start < iv.start));
                if users.is_empty() {
                    if pr.is_callee_saved() {
                        free_callee.push(pr);
                    } else {
                        free_caller.push(pr);
                    }
                }
            }
            let mut sidx = 0;
            while sidx < active_spills.len() {
                if active_spills[sidx].0 < iv.start {
                    let (ended, off) = active_spills.swap_remove(sidx);
                    free_spills.push((ended, off));
                } else {
                    sidx += 1;
                }
            }

            let iv_segs = &live_ranges[iv.vreg.0 as usize];
            let avoid_pr = avoid_partner[iv.vreg.0 as usize]
                .and_then(|ap| match locations[ap.0 as usize] {
                    Location::Reg(pr) => Some(pr),
                    _ => None,
                })
                .or_else(|| avoid_rcx[iv.vreg.0 as usize].then_some(PReg::Rcx));
            let effective_hint = iv.hint.or_else(|| {
                coalesce_partner[iv.vreg.0 as usize].and_then(|partner| {
                    match locations[partner.0 as usize] {
                        Location::Reg(pr) if Some(pr) != avoid_pr => Some(pr),
                        _ => None,
                    }
                })
            });
            let is_reg_allowed = |r: PReg| -> bool {
                (!iv.crosses_call || r.is_callee_saved())
                    && (!iv.crosses_div || (r != PReg::Rax && r != PReg::Rdx))
                    && (!iv.crosses_shift || r != PReg::Rcx)
                    && (iv.asm_forbidden_mask & (1u16 << (r as u8))) == 0
            };
            let reg_hole_disjoint = |pr: PReg, users: &[Interval]| -> bool {
                let _ = pr;
                users
                    .iter()
                    .all(|a| !ranges_overlap(&live_ranges[a.vreg.0 as usize], iv_segs))
            };
            let picked = if let Some(hint) = effective_hint
                && Some(hint) != avoid_pr
                && is_reg_allowed(hint)
            {
                if let Some(p) = free_caller.iter().position(|&r| r == hint) {
                    Some(free_caller.swap_remove(p))
                } else if let Some(p) = free_callee.iter().position(|&r| r == hint) {
                    Some(free_callee.swap_remove(p))
                } else if coalesce_handover_ok[iv.vreg.0 as usize]
                    && vreg_def_count[iv.vreg.0 as usize] == 1
                    && let Some(partner) = coalesce_partner[iv.vreg.0 as usize]
                    && let Some(ai) = reg_users[hint as usize]
                        .iter()
                        .position(|a| a.vreg == partner && a.end == iv.start)
                    && reg_users[hint as usize]
                        .iter()
                        .enumerate()
                        .all(|(ui, a)| {
                            ui == ai || !ranges_overlap(&live_ranges[a.vreg.0 as usize], iv_segs)
                        })
                {
                    // 2-address live-range handover (`dst = lhs op rhs` where `lhs` dies at this
                    // exact instruction): reuse `lhs`'s physical register in-place with 0 moves!
                    reg_users[hint as usize].swap_remove(ai);
                    Some(hint)
                } else if all_attempt_regs.contains(&hint)
                    && reg_hole_disjoint(hint, &reg_users[hint as usize])
                {
                    Some(hint)
                } else {
                    None
                }
            } else {
                None
            };

            let pop_filtered = |pool: &mut Vec<PReg>| -> Option<PReg> {
                // Stage S1: Continuous low-8 GPR (`rax..rdi`) priority avoids +1B REX prefixes
                // even after `r8..r15` intervals expire back into `free_caller`/`free_callee`!
                for want_low in [true, false] {
                    if let Some(av) = avoid_pr
                        && let Some(pos) = pool.iter().rposition(|&r| {
                            ((r as u8) < 8) == want_low && r != av && is_reg_allowed(r)
                        })
                    {
                        return Some(pool.remove(pos));
                    }
                }
                for want_low in [true, false] {
                    if let Some(pos) = pool
                        .iter()
                        .rposition(|&r| ((r as u8) < 8) == want_low && is_reg_allowed(r))
                    {
                        return Some(pool.remove(pos));
                    }
                }
                None
            };

            let reg = picked
                .or_else(|| {
                    if iv.crosses_call {
                        pop_filtered(&mut free_callee)
                    } else if iv.crosses_div || iv.crosses_shift || iv.asm_forbidden_mask != 0 {
                        pop_filtered(&mut free_caller).or_else(|| pop_filtered(&mut free_callee))
                    } else {
                        pop_avoiding(&mut free_caller, avoid_pr)
                            .or_else(|| pop_avoiding(&mut free_callee, avoid_pr))
                    }
                })
                .or_else(|| {
                    // Lifetime-hole reuse: pack `iv` into an active register whose existing
                    // live segments are 100% disjoint from `iv`'s live segments (ZERO spills!).
                    all_attempt_regs
                        .iter()
                        .copied()
                        .find(|&pr| {
                            Some(pr) != avoid_pr
                                && is_reg_allowed(pr)
                                && !reg_users[pr as usize].is_empty()
                                && reg_hole_disjoint(pr, &reg_users[pr as usize])
                        })
                        .or_else(|| {
                            all_attempt_regs.iter().copied().find(|&pr| {
                                is_reg_allowed(pr)
                                    && !reg_users[pr as usize].is_empty()
                                    && reg_hole_disjoint(pr, &reg_users[pr as usize])
                            })
                        })
                });

            if let Some(pr) = reg {
                if pr.is_callee_saved() && !cur_used_callee.contains(&pr) {
                    cur_used_callee.push(pr);
                }
                locations[iv.vreg.0 as usize] = Location::Reg(pr);
                reg_users[pr as usize].push(iv);
                cur_stats.vregs_in_regs += 1;
            } else if is_cheap_remat(&iv) {
                locations[iv.vreg.0 as usize] = Location::Remat(iv.remat_const.unwrap());
                cur_stats.vregs_rematerialized += 1;
            } else {
                let iv_w = eff_weight(&iv);
                let iv_is_remat = iv.remat_const.is_some() || iv.remat_sym.is_some();
                // Pick the best allowed register whose overlapping intervals are ALL cheaper than `iv`.
                let victim_pr = all_attempt_regs
                    .iter()
                    .copied()
                    .filter(|&pr| is_reg_allowed(pr) && !reg_users[pr as usize].is_empty())
                    .filter_map(|pr| {
                        let users = &reg_users[pr as usize];
                        let mut sum_w = 0u64;
                        let mut all_cheap = true;
                        let mut all_remat = true;
                        let mut max_end = 0u32;
                        let mut overlap_cnt = 0usize;
                        for a in users {
                            if !ranges_overlap(&live_ranges[a.vreg.0 as usize], iv_segs) {
                                continue;
                            }
                            overlap_cnt += 1;
                            let aw = eff_weight(a);
                            let a_cheap = is_cheap_remat(a);
                            let a_remat = a.remat_const.is_some() || a.remat_sym.is_some();
                            let can_evict = if iv_is_remat {
                                aw < iv_w
                            } else {
                                a_cheap || aw < iv_w || (aw == iv_w && (a_remat || a.end > iv.end))
                            };
                            if !can_evict {
                                return None;
                            }
                            sum_w = sum_w.saturating_add(aw);
                            all_cheap &= a_cheap;
                            all_remat &= a_remat;
                            max_end = max_end.max(a.end);
                        }
                        if overlap_cnt == 0 || (overlap_cnt > 1 && sum_w >= iv_w) {
                            return None;
                        }
                        Some((
                            (
                                if all_cheap { 0u8 } else { 1u8 },
                                sum_w,
                                if all_remat { 0u8 } else { 1u8 },
                                u32::MAX - max_end,
                            ),
                            pr,
                        ))
                    })
                    .min_by_key(|&(key, _)| key)
                    .map(|(_, pr)| pr);

                if let Some(pr) = victim_pr {
                    let users = &mut reg_users[pr as usize];
                    let mut ui = 0usize;
                    while ui < users.len() {
                        if ranges_overlap(&live_ranges[users[ui].vreg.0 as usize], iv_segs) {
                            let victim_iv = users.swap_remove(ui);
                            if let Some(vimm) = victim_iv.remat_const {
                                locations[victim_iv.vreg.0 as usize] = Location::Remat(vimm);
                                cur_stats.vregs_rematerialized += 1;
                            } else if let Some(sidx) = victim_iv.remat_sym {
                                locations[victim_iv.vreg.0 as usize] = Location::RematSym(sidx);
                                cur_stats.vregs_rematerialized += 1;
                            } else {
                                let off = alloc_spill(
                                    victim_iv.start,
                                    victim_iv.end,
                                    &mut cur_spill_cursor,
                                    &mut free_spills,
                                    &mut active_spills,
                                );
                                locations[victim_iv.vreg.0 as usize] = Location::Spill(off);
                                cur_stats.vregs_spilled += 1;
                            }
                        } else {
                            ui += 1;
                        }
                    }
                    locations[iv.vreg.0 as usize] = Location::Reg(pr);
                    users.push(iv);
                } else if let Some(imm) = iv.remat_const {
                    locations[iv.vreg.0 as usize] = Location::Remat(imm);
                    cur_stats.vregs_rematerialized += 1;
                } else if let Some(sidx) = iv.remat_sym {
                    locations[iv.vreg.0 as usize] = Location::RematSym(sidx);
                    cur_stats.vregs_rematerialized += 1;
                } else {
                    let off = alloc_spill(
                        iv.start,
                        iv.end,
                        &mut cur_spill_cursor,
                        &mut free_spills,
                        &mut active_spills,
                    );
                    locations[iv.vreg.0 as usize] = Location::Spill(off);
                    cur_stats.vregs_spilled += 1;
                }
            }
            // Early-exit frameless `Rbp` attempts immediately on the first spill!
            // Note: `(allow_r10=true, allow_rbp=false)` allows spills if `!needs_r10_scratch`.
            if allow_rbp && cur_stats.vregs_spilled > 0 {
                break;
            }
        }

        let rbp_ok = !allow_rbp || cur_stats.vregs_spilled == 0;
        let r10_ok = !allow_r10 || (rbp_ok && !needs_r10_scratch(mfunc, &locations));
        if r10_ok && rbp_ok {
            final_locations = locations;
            used_callee = cur_used_callee;
            spill_cursor = cur_spill_cursor;
            stats = cur_stats;
            r10_is_scratch = !allow_r10;
            break;
        }
    }
    let mut locations = final_locations;

    for &cs in PReg::CALLEE_SAVED {
        if (asm_all_clobbers & (1u16 << (cs as u8))) != 0 && !used_callee.contains(&cs) {
            used_callee.push(cs);
        }
    }
    used_callee.sort_by_key(|r| *r as u8);
    mfunc.rbp_as_gpr = used_callee.contains(&PReg::Rbp);
    mfunc.used_callee_saved = used_callee;
    let local_shift = if spill_first && spill_cursor > 0 {
        align_up(spill_cursor, 16) as i32
    } else {
        0
    };
    if local_shift > 0 {
        for loc in &mut locations {
            if let Location::RematSlot(off) = loc
                && *off < 0
            {
                *off -= local_shift;
            }
        }
    }
    mfunc.total_frame_bytes = if spill_first {
        align_up(local_shift as u32 + mfunc.local_frame_bytes, 16)
    } else {
        align_up(spill_cursor, 16)
    };
    stats.callee_saved_used = mfunc.used_callee_saved.len() as u32;

    // 4. Rewrite all virtual instructions into pure physical-register x86-64 instructions.
    //    `R11` and `R10` are strictly reserved clobber-free scratches.
    let old_blocks = std::mem::take(&mut mfunc.blocks);
    let mut new_blocks = Vec::with_capacity(old_blocks.len());
    let rbp_is_frame = !mfunc.rbp_as_gpr;
    let spill_range: (i32, i32) = if !rbp_is_frame {
        (0, 0)
    } else if spill_first {
        (-local_shift, 0)
    } else {
        (i32::MIN, -(mfunc.local_frame_bytes as i32))
    };
    for mut blk in old_blocks {
        if local_shift > 0 {
            for inst in &mut blk.insts {
                shift_local_rbp_offsets(inst, local_shift);
            }
        }
        let mut out = Vec::with_capacity(blk.insts.len());
        let loc_of = |r: Reg| -> Location {
            match r {
                Reg::Phys(p) => Location::Reg(p),
                Reg::Virt(v) => locations[v.0 as usize],
            }
        };
        let needs_sc = |r: Reg| -> bool { !matches!(loc_of(r), Location::Reg(_)) };
        let mut bi_idx = 0usize;
        while bi_idx < blk.insts.len() {
            // Wave E3: Fuse `AddCarry(lo, carry)` + high-word `Add(..., carry)` into hardware
            // `addq` (`AddCarry(carry: None)`) + `adcq $0` (`AdcRI`) / `adcq` (`AdcRR`)!
            if let MInst::AddCarry {
                dst_lo,
                carry: Some(Reg::Virt(c_vr)),
                lhs,
                rhs,
            } = blk.insts[bi_idx]
                && read_count[c_vr.0 as usize] == 1
            {
                let dlo_loc = loc_of(dst_lo);
                // Pattern 1 (`u128 + u64`): `AddCarry(lo, c)` + `AluRR Add(dst_hi, hi, c)`
                if bi_idx + 1 < blk.insts.len()
                    && let MInst::AluRR {
                        op: crate::isel::AluOp::Add,
                        dst: dst_hi,
                        lhs: h_lhs,
                        rhs: h_rhs,
                        is_32: false,
                    } = blk.insts[bi_idx + 1]
                {
                    let other_hi = if h_lhs == Reg::Virt(c_vr) && h_rhs != Reg::Virt(c_vr) {
                        Some(h_rhs)
                    } else if h_rhs == Reg::Virt(c_vr) && h_lhs != Reg::Virt(c_vr) {
                        Some(h_lhs)
                    } else {
                        None
                    };
                    if let Some(oh) = other_hi
                        && loc_of(oh) != dlo_loc
                    {
                        rewrite_inst(
                            MInst::AddCarry {
                                dst_lo,
                                carry: None,
                                lhs,
                                rhs,
                            },
                            &locations,
                            &remat_syms,
                            &read_count,
                            r10_is_scratch,
                            &mut out,
                        );
                        rewrite_inst(
                            MInst::AdcRI {
                                dst: dst_hi,
                                lhs: oh,
                                imm: 0,
                            },
                            &locations,
                            &remat_syms,
                            &read_count,
                            r10_is_scratch,
                            &mut out,
                        );
                        bi_idx += 2;
                        continue;
                    }
                }
                // Pattern 2 (`u128 + u128`): `AddCarry(lo, c)` + `AluRR Add(sum_hi, a_hi, b_hi)` + `AluRR Add(dst_hi, sum_hi, c)`
                if bi_idx + 2 < blk.insts.len()
                    && let MInst::AluRR {
                        op: crate::isel::AluOp::Add,
                        dst: Reg::Virt(sum_hi_vr),
                        lhs: a_hi,
                        rhs: b_hi,
                        is_32: false,
                    } = blk.insts[bi_idx + 1]
                    && read_count[sum_hi_vr.0 as usize] == 1
                    && a_hi != Reg::Virt(c_vr)
                    && b_hi != Reg::Virt(c_vr)
                    && loc_of(a_hi) != dlo_loc
                    && loc_of(b_hi) != dlo_loc
                    && !(needs_sc(a_hi) && needs_sc(b_hi))
                    && let MInst::AluRR {
                        op: crate::isel::AluOp::Add,
                        dst: dst_hi,
                        lhs: h2_l,
                        rhs: h2_r,
                        is_32: false,
                    } = blk.insts[bi_idx + 2]
                    && ((h2_l == Reg::Virt(sum_hi_vr) && h2_r == Reg::Virt(c_vr))
                        || (h2_r == Reg::Virt(sum_hi_vr) && h2_l == Reg::Virt(c_vr)))
                {
                    rewrite_inst(
                        MInst::AddCarry {
                            dst_lo,
                            carry: None,
                            lhs,
                            rhs,
                        },
                        &locations,
                        &remat_syms,
                        &read_count,
                        r10_is_scratch,
                        &mut out,
                    );
                    rewrite_inst(
                        MInst::AdcRR {
                            dst: dst_hi,
                            lhs: a_hi,
                            rhs: b_hi,
                        },
                        &locations,
                        &remat_syms,
                        &read_count,
                        r10_is_scratch,
                        &mut out,
                    );
                    bi_idx += 3;
                    continue;
                }
            }
            let inst = std::mem::replace(&mut blk.insts[bi_idx], MInst::Trap);
            rewrite_inst(
                inst,
                &locations,
                &remat_syms,
                &read_count,
                r10_is_scratch,
                &mut out,
            );
            bi_idx += 1;
        }
        peephole_phys_block(
            &mut out,
            r10_is_scratch,
            rbp_is_frame.then_some(PReg::Rbp),
            spill_range,
        );
        new_blocks.push(MBlock {
            label: blk.label,
            loop_depth: blk.loop_depth,
            is_cold: blk.is_cold,
            is_diverging: blk.is_diverging,
            insts: out,
        });
    }
    mfunc.blocks = new_blocks;
    // Eliminate dead regalloc spill stores (e.g. stores whose intra-block reloads were
    // forwarded in registers by `peephole_phys_block`'s `mem_cache`, or overwritten spills).
    if rbp_is_frame {
        let mut spill_offsets: Vec<i32> = locations
            .iter()
            .filter_map(|l| match *l {
                Location::Spill(off) => Some(off),
                _ => None,
            })
            .collect();
        if !spill_offsets.is_empty() {
            spill_offsets.sort_unstable();
            spill_offsets.dedup();
            eliminate_dead_spill_stores(mfunc, PReg::Rbp, &spill_offsets);
        }
    }
    // Post-allocation physical tail merging & zero-frame `jmp ret -> ret` folding!
    post_alloc_cfg_cleanup(mfunc);
    stats
}

fn shift_mem_if_local(mem: &mut MemOp, shift: i32) {
    if mem.base == Reg::Phys(PReg::Rbp) && mem.disp < 0 {
        mem.disp -= shift;
    }
}

pub(crate) fn shift_local_rbp_offsets(inst: &mut MInst, shift: i32) {
    match inst {
        MInst::SlotAddr { slot_offset, .. } if *slot_offset < 0 => *slot_offset -= shift,
        MInst::Load { mem, .. }
        | MInst::AtomicLoad { mem, .. }
        | MInst::LoadXmm128 { mem, .. }
        | MInst::LoadVecWide { mem, .. }
        | MInst::Store { mem, .. }
        | MInst::AtomicStore { mem, .. }
        | MInst::StoreXmm128 { mem, .. }
        | MInst::StoreVecWide { mem, .. }
        | MInst::StoreImm { mem, .. }
        | MInst::Lea { mem, .. }
        | MInst::CmpRM { mem, .. }
        | MInst::CmpMI { mem, .. }
        | MInst::AluRM { mem, .. } => shift_mem_if_local(mem, shift),
        MInst::SimdWideXmm {
            rhs_mem: Some(mem), ..
        } => shift_mem_if_local(mem, shift),
        MInst::InlineAsmRendered(asm) => {
            for xmm_in in &mut asm.in_xmms {
                if let crate::mir::MAsmXmmIn::FromSlot { slot_offset, .. } = xmm_in
                    && *slot_offset < 0
                {
                    *slot_offset -= shift;
                }
            }
            for &mut (_, ref mut slot_offset, _) in &mut asm.out_gprs {
                if *slot_offset < 0 {
                    *slot_offset -= shift;
                }
            }
            for xmm_out in &mut asm.out_xmms {
                if xmm_out.slot_offset < 0 {
                    xmm_out.slot_offset -= shift;
                }
            }
        }
        _ => {}
    }
}


fn for_each_use_vreg(inst: &MInst, mut f: impl FnMut(VReg)) {
    inst.for_each_use_reg(|r| {
        if let Reg::Virt(v) = r {
            f(v);
        }
    });
}

fn for_each_def_vreg(inst: &MInst, mut f: impl FnMut(VReg)) {
    inst.for_each_def_reg(|r| {
        if let Reg::Virt(v) = r {
            f(v);
        }
    });
}
