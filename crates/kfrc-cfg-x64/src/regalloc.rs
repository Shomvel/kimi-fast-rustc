//! Tiered Register Allocator (Issue #24 P0.5 & P1.5).
//!
//! - `FuncTier::FastScalar`: Ultra-fast single-pass linear scan over flattened RPO intervals
//!   with ABI register hinting and caller-saved preference.
//! - `FuncTier::HotLoop`: Loop-depth weighted priority allocation (SSA tree-scan / chordal
//!   spill prioritization) with **constant rematerialization** — constants are never spilled
//!   to stack slots; they are rematerialized directly via `MovImm` when evicted.
//! - Resolves `MInst::ParallelCopy` cleanly (including register swap cycles via scratch `R11`).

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
    let mut label_to_idx: HashMap<u32, usize> = HashMap::default();
    for (bi, block) in mfunc.blocks.iter().enumerate() {
        label_to_idx.insert(block.label, bi);
    }

    // 1. Scan linear instruction positions, collect per-block `use` / `def` bitsets,
    //    and collect ABI + 2-address + copy coalescing hints.
    let words = n_vregs.div_ceil(64);
    let mut block_use = vec![vec![0u64; words]; n_blocks];
    let mut block_def = vec![vec![0u64; words]; n_blocks];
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
                        block_use[bi][w] |= mask;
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
                        block_def[bi][w] |= mask;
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
    let mut live_in = vec![vec![0u64; words]; n_blocks];
    let mut live_out = vec![vec![0u64; words]; n_blocks];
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
                let tstart = block_tail_idx[bi];
                if tstart == usize::MAX {
                    for w in 0..words {
                        let mut out_w = 0u64;
                        for &si in &succs[bi] {
                            out_w |= live_in[si][w];
                        }
                        let in_w = block_use[bi][w] | (out_w & !block_def[bi][w]);
                        if out_w != live_out[bi][w] || in_w != live_in[bi][w] {
                            live_out[bi][w] = out_w;
                            live_in[bi][w] = in_w;
                            changed = true;
                        }
                    }
                } else {
                    // Exact reverse intra-block transfer across post-branch edge copies so
                    // `BlockParam` defs emitted after `Jcc` NEVER leak backward into `live_in[bi]`!
                    if block_falls_through[bi] && bi + 1 < n_blocks {
                        tail_live.copy_from_slice(&live_in[bi + 1]);
                    } else {
                        tail_live.fill(0);
                    }
                    for inst in mfunc.blocks[bi].insts[tstart..].iter().rev() {
                        match inst {
                            MInst::Jmp { target } => {
                                if let Some(&ti) = label_to_idx.get(target) {
                                    tail_live.copy_from_slice(&live_in[ti]);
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
                                        for w in 0..words {
                                            tail_live[w] |= live_in[ti][w];
                                        }
                                    }
                                }
                            }
                            MInst::Jcc { target, .. } => {
                                if let Some(&ti) = label_to_idx.get(target) {
                                    for w in 0..words {
                                        tail_live[w] |= live_in[ti][w];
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
                            out_w |= live_in[si][w];
                        }
                        let in_w = block_use[bi][w] | (tail_live[w] & !block_def[bi][w]);
                        if out_w != live_out[bi][w] || in_w != live_in[bi][w] {
                            live_out[bi][w] = out_w;
                            live_in[bi][w] = in_w;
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
            let bs = block_start_pos[bi];
            let be = block_end_pos[bi];
            let touches = &block_touches[bi];
            // Emit segments for all vregs live-in or live-out of block `bi`.
            for w in 0..words {
                let mut bits_any = live_in[bi][w] | live_out[bi][w];
                while bits_any != 0 {
                    let tz = bits_any.trailing_zeros() as usize;
                    let mask = 1u64 << tz;
                    bits_any &= bits_any - 1;
                    let i = w * 64 + tz;
                    if i >= n_vregs {
                        continue;
                    }
                    let is_in = (live_in[bi][w] & mask) != 0;
                    let is_out = (live_out[bi][w] & mask) != 0;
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
                if ((live_in[bi][w] | live_out[bi][w]) & mask) == 0 {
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
                MInst::SlotAddr { .. } => true,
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
                    } else if iv.crosses_div || iv.crosses_shift {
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
            let inst = std::mem::replace(&mut blk.insts[bi_idx], MInst::Nop);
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
        peephole_phys_block(&mut out, r10_is_scratch, rbp_is_frame);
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
            eliminate_dead_spill_stores(mfunc, &spill_offsets);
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

fn shift_local_rbp_offsets(inst: &mut MInst, shift: i32) {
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
        _ => {}
    }
}

/// Inter-block backward liveness-driven Dead Spill Store Elimination.
///
/// Regalloc spill slots (`spill_offsets`, sorted `[rbp + disp]`) are purely compiler-generated
/// and never have their address taken. After `peephole_phys_block`'s `mem_cache` forwards
/// intra-block spill reloads to registers, many spill stores become completely dead (0 remaining
/// reads on any reachable path, or overwritten before any read). Removing them directly eliminates
/// Store-Queue saturation in high-pressure loops (e.g. `base64`, `semver`, `ryu`).
pub(crate) fn eliminate_dead_spill_stores(mfunc: &mut MFunc, spill_offsets: &[i32]) {
    let n_blocks = mfunc.blocks.len();
    let n_spills = spill_offsets.len();
    if n_blocks == 0 || n_spills == 0 {
        return;
    }
    let words = n_spills.div_ceil(64);
    let mut lbl_to_bi: HashMap<u32, usize> = HashMap::default();
    for (bi, b) in mfunc.blocks.iter().enumerate() {
        lbl_to_bi.insert(b.label, bi);
    }

    // Build exact physical CFG successors for each block.
    let mut succs: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
    for (bi, b) in mfunc.blocks.iter().enumerate() {
        let mut falls_through = true;
        for inst in &b.insts {
            match *inst {
                MInst::Jmp { target } => {
                    if let Some(&tbi) = lbl_to_bi.get(&target)
                        && !succs[bi].contains(&tbi)
                    {
                        succs[bi].push(tbi);
                    }
                    falls_through = false;
                }
                MInst::Jcc { target, .. } => {
                    if let Some(&tbi) = lbl_to_bi.get(&target)
                        && !succs[bi].contains(&tbi)
                    {
                        succs[bi].push(tbi);
                    }
                }
                MInst::JumpTable { ref targets, .. } => {
                    for &t in targets {
                        if let Some(&tbi) = lbl_to_bi.get(&t)
                            && !succs[bi].contains(&tbi)
                        {
                            succs[bi].push(tbi);
                        }
                    }
                    falls_through = false;
                }
                MInst::Ret { .. } | MInst::TailCallDirect { .. } | MInst::Trap => {
                    falls_through = false;
                }
                _ => {}
            }
        }
        if falls_through && bi + 1 < n_blocks && !succs[bi].contains(&(bi + 1)) {
            succs[bi].push(bi + 1);
        }
    }

    let spill_index = |disp: i32| -> Option<usize> { spill_offsets.binary_search(&disp).ok() };
    let mark_overlapping_reads = |mem: MemOp, access_bytes: i64, f: &mut dyn FnMut(usize)| {
        if mem.base != Reg::Phys(PReg::Rbp) || mem.index.is_some() {
            return;
        }
        let lo = i64::from(mem.disp);
        let hi = lo + access_bytes;
        // Fast exact check (99.9% of cases: 8-byte aligned spill reload).
        if access_bytes == 8
            && let Some(si) = spill_index(mem.disp)
        {
            f(si);
            return;
        }
        // Conservative range check for any partial or wide `[rbp + disp]` access.
        let start = spill_offsets.partition_point(|&off| i64::from(off) + 8 <= lo);
        for (si, &off) in spill_offsets.iter().enumerate().skip(start) {
            if i64::from(off) >= hi {
                break;
            }
            f(si);
        }
    };

    let visit_inst_mem = |inst: &MInst, on_access: &mut dyn FnMut(usize, bool)| {
        match inst {
            MInst::Store { mem, bytes: 8, .. }
                if mem.base == Reg::Phys(PReg::Rbp) && mem.index.is_none() =>
            {
                if let Some(si) = spill_index(mem.disp) {
                    on_access(si, true);
                }
            }
            MInst::Store { mem, bytes, .. }
            | MInst::AtomicStore { mem, bytes, .. }
            | MInst::StoreImm { mem, bytes, .. } => {
                // Partial non-8B store overlapping a spill slot: conservatively treat as read.
                mark_overlapping_reads(*mem, i64::from(*bytes), &mut |si| on_access(si, false));
            }
            MInst::Load { mem, bytes, .. } | MInst::AtomicLoad { mem, bytes, .. } => {
                mark_overlapping_reads(*mem, i64::from(*bytes), &mut |si| on_access(si, false));
            }
            MInst::CmpRM { mem, is_32, .. }
            | MInst::CmpMI { mem, is_32, .. }
            | MInst::AluRM { mem, is_32, .. } => {
                mark_overlapping_reads(*mem, if *is_32 { 4 } else { 8 }, &mut |si| {
                    on_access(si, false)
                });
            }
            MInst::Lea { mem, .. } => {
                mark_overlapping_reads(*mem, 8, &mut |si| on_access(si, false));
            }
            MInst::LoadXmm128 { mem, .. } | MInst::StoreXmm128 { mem, .. } => {
                mark_overlapping_reads(*mem, 16, &mut |si| on_access(si, false));
            }
            MInst::LoadVecWide { mem, is_512, .. } | MInst::StoreVecWide { mem, is_512, .. } => {
                mark_overlapping_reads(*mem, if *is_512 { 64 } else { 32 }, &mut |si| {
                    on_access(si, false)
                });
            }
            MInst::SimdWideXmm {
                rhs_mem: Some(mem),
                is_512,
                ..
            } => {
                mark_overlapping_reads(*mem, if *is_512 { 64 } else { 32 }, &mut |si| {
                    on_access(si, false)
                });
            }
            MInst::InlineAsm { .. } => {
                // Conservatively mark all spill slots read across inline asm memory effects.
                for si in 0..spill_offsets.len() {
                    on_access(si, false);
                }
            }
            MInst::MovImm { .. }
            | MInst::Mov { .. }
            | MInst::Mov32 { .. }
            | MInst::AluRR { .. }
            | MInst::AluRI { .. }
            | MInst::UnaryNeg { .. }
            | MInst::UnaryNot { .. }
            | MInst::Div { .. }
            | MInst::MulHi { .. }
            | MInst::MulWide { .. }
            | MInst::BitOp { .. }
            | MInst::Bswap { .. }
            | MInst::ShrdImm { .. }
            | MInst::RotateImm { .. }
            | MInst::RotateCl { .. }
            | MInst::AddCarry { .. }
            | MInst::AluOverflow { .. }
            | MInst::AdcRR { .. }
            | MInst::AdcRI { .. }
            | MInst::CmpRR { .. }
            | MInst::CmpRI { .. }
            | MInst::TestRI { .. }
            | MInst::SetCc { .. }
            | MInst::CMov { .. }
            | MInst::LeaSymbol { .. }
            | MInst::SlotAddr { .. }
            | MInst::CallDirect { .. }
            | MInst::TailCallDirect { .. }
            | MInst::CallIndirect { .. }
            | MInst::ParallelCopy(_)
            | MInst::Jmp { .. }
            | MInst::Jcc { .. }
            | MInst::JumpTable { .. }
            | MInst::Ret { .. }
            | MInst::MFence
            | MInst::MovToXmm { .. }
            | MInst::MovHiToXmm { .. }
            | MInst::MovFromXmm { .. }
            | MInst::MovHiFromXmm { .. }
            | MInst::MovXmm { .. }
            | MInst::FloatBinOpXmm { .. }
            | MInst::FloatCmpXmm { .. }
            | MInst::FloatCastXmm { .. }
            | MInst::FloatUnaryXmm { .. }
            | MInst::Simd128Xmm { .. }
            | MInst::MovVecWide { .. }
            | MInst::BroadcastVec256 { .. }
            | MInst::SimdWideXmm { rhs_mem: None, .. }
            | MInst::VZeroUpper
            | MInst::Trap
            | MInst::Nop => {}
        }
    };

    // 1. Compute per-block `use_bits` (upward-exposed reads) and `def_bits` (kills).
    let mut use_bits = vec![vec![0u64; words]; n_blocks];
    let mut def_bits = vec![vec![0u64; words]; n_blocks];
    for (bi, b) in mfunc.blocks.iter().enumerate() {
        let u = &mut use_bits[bi];
        let d = &mut def_bits[bi];
        for inst in &b.insts {
            visit_inst_mem(inst, &mut |si, is_kill| {
                let mask = 1u64 << (si & 63);
                if is_kill {
                    d[si >> 6] |= mask;
                } else if (d[si >> 6] & mask) == 0 {
                    u[si >> 6] |= mask;
                }
            });
        }
    }

    // 2. Standard backward liveness fixpoint.
    let mut live_in = vec![vec![0u64; words]; n_blocks];
    let mut live_out = vec![vec![0u64; words]; n_blocks];
    for _ in 0..64 {
        let mut changed = false;
        for bi in (0..n_blocks).rev() {
            for w in 0..words {
                let mut out_w = 0u64;
                for &s in &succs[bi] {
                    out_w |= live_in[s][w];
                }
                let in_w = use_bits[bi][w] | (out_w & !def_bits[bi][w]);
                if out_w != live_out[bi][w] || in_w != live_in[bi][w] {
                    live_out[bi][w] = out_w;
                    live_in[bi][w] = in_w;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    // 3. Backward sweep per block: delete any spill store to a dead spill slot.
    let mut live = vec![0u64; words];
    for (bi, b) in mfunc.blocks.iter_mut().enumerate() {
        live.copy_from_slice(&live_out[bi]);
        let mut keep = vec![true; b.insts.len()];
        let mut removed_any = false;
        for (ii, inst) in b.insts.iter().enumerate().rev() {
            let mut is_dead_store = false;
            visit_inst_mem(inst, &mut |si, is_kill| {
                let mask = 1u64 << (si & 63);
                if is_kill {
                    if (live[si >> 6] & mask) == 0 {
                        is_dead_store = true;
                    } else {
                        live[si >> 6] &= !mask;
                    }
                } else {
                    live[si >> 6] |= mask;
                }
            });
            if is_dead_store {
                keep[ii] = false;
                removed_any = true;
            }
        }
        if removed_any {
            let mut idx = 0usize;
            b.insts.retain(|_| {
                let k = keep[idx];
                idx += 1;
                k
            });
        }
    }
}

/// Post-regalloc physical CFG cleanup:
/// 1. For 0-epilogue leaf functions (`total_frame_bytes == 0 && used_callee_saved.is_empty() && !has_calls`),
///    replace `Jmp { target: ret_blk }` where `ret_blk` is `[Ret]` (1B) directly with `Ret`!
/// 2. Merge byte-identical physical tail blocks (`Trap`, `Ret`, `TailCallDirect`, `Jmp` up to 10 insts).
pub(crate) fn post_alloc_cfg_cleanup(mfunc: &mut MFunc) {
    let zero_epilogue = mfunc.total_frame_bytes == 0
        && mfunc.used_callee_saved.is_empty()
        && !mfunc.has_calls;

    if zero_epilogue && mfunc.blocks.len() >= 2 {
        let mut bare_rets: HashMap<u32, Vec<MInst>> = HashMap::default();
        for blk in &mfunc.blocks {
            if blk.insts.len() == 1 && matches!(blk.insts[0], MInst::Ret { .. }) {
                bare_rets.insert(blk.label, blk.insts.clone());
            }
        }
        if !bare_rets.is_empty() {
            for blk in &mut mfunc.blocks {
                if let Some(MInst::Jmp { target }) = blk.insts.last()
                    && let Some(ret_seq) = bare_rets.get(target)
                {
                    blk.insts.pop();
                    blk.insts.extend_from_slice(ret_seq);
                }
            }
        }
    }

    // Merge identical physical tail blocks across the function!
    if mfunc.blocks.len() < 2 {
        return;
    }
    let mut remap: HashMap<u32, u32> = HashMap::default();
    let mut seen: Vec<(u32, usize)> = Vec::new();
    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        if bi == 0 {
            continue;
        }
        // Never remove a block that the preceding block falls through into!
        let prev_falls_through = !mfunc.blocks[bi - 1].is_diverging
            && !matches!(
                mfunc.blocks[bi - 1].insts.last(),
                Some(MInst::Jmp { .. } | MInst::Ret { .. } | MInst::Trap | MInst::TailCallDirect { .. })
            );
        if prev_falls_through {
            continue;
        }
        let is_tail = blk.is_diverging
            || matches!(
                blk.insts.last(),
                Some(MInst::Trap | MInst::Ret { .. } | MInst::TailCallDirect { .. } | MInst::Jmp { .. })
            );
        if !is_tail || blk.insts.is_empty() || blk.insts.len() > 10 {
            continue;
        }
        if let Some(&(canon, _)) = seen
            .iter()
            .find(|&&(_, prev_bi)| mfunc.blocks[prev_bi].insts == blk.insts)
        {
            if blk.label != canon {
                remap.insert(blk.label, canon);
            }
        } else {
            seen.push((blk.label, bi));
        }
    }
    if !remap.is_empty() {
        for blk in &mut mfunc.blocks {
            for inst in &mut blk.insts {
                match inst {
                    MInst::Jmp { target } | MInst::Jcc { target, .. } => {
                        if let Some(&c) = remap.get(target) {
                            *target = c;
                        }
                    }
                    MInst::JumpTable { targets, .. } => {
                        for t in targets.iter_mut() {
                            if let Some(&c) = remap.get(t) {
                                *t = c;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        mfunc.blocks.retain(|b| !remap.contains_key(&b.label));
    }

    // Generalized Physical Tail-Suffix Merging (`MachineBranchFolding`):
    // Merge shared trailing straight-line instruction sequences across terminating/diverging
    // blocks (panic tails, `Err`/`None` returns, shared epilogues) into a single shared suffix!
    tail_merge_phys_blocks(mfunc);

    // Strip trampoline `[Jmp t]` redirects and redundant fallthrough `Jmp next_block` (`jmp +0`)!
    let mut tramp: HashMap<u32, u32> = HashMap::default();
    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        if bi != 0 && blk.insts.len() == 1
            && let MInst::Jmp { target } = blk.insts[0]
            && target != blk.label
        {
            tramp.insert(blk.label, target);
        }
    }
    if !tramp.is_empty() {
        for blk in &mut mfunc.blocks {
            for inst in &mut blk.insts {
                match inst {
                    MInst::Jmp { target } | MInst::Jcc { target, .. } => {
                        let mut cur = *target;
                        for _ in 0..8 {
                            if let Some(&next) = tramp.get(&cur) {
                                cur = next;
                            } else {
                                break;
                            }
                        }
                        *target = cur;
                    }
                    MInst::JumpTable { targets, .. } => {
                        for t in targets.iter_mut() {
                            let mut cur = *t;
                            for _ in 0..8 {
                                if let Some(&next) = tramp.get(&cur) {
                                    cur = next;
                                } else {
                                    break;
                                }
                            }
                            *t = cur;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // Prune any completely unreachable blocks (e.g. a bare `ret` block whose jumps were all inlined!).
    let mut referenced = vec![false; mfunc.blocks.len()];
    let mut lbl_to_bi: HashMap<u32, usize> = HashMap::default();
    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        lbl_to_bi.insert(blk.label, bi);
    }
    let mut stack = vec![0usize];
    while let Some(bi) = stack.pop() {
        if referenced[bi] {
            continue;
        }
        referenced[bi] = true;
        let mut falls_through = !mfunc.blocks[bi].is_diverging;
        for inst in &mfunc.blocks[bi].insts {
            match inst {
                MInst::Jmp { target } => {
                    if let Some(&ti) = lbl_to_bi.get(target) {
                        stack.push(ti);
                    }
                    falls_through = false;
                }
                MInst::Jcc { target, .. } => {
                    if let Some(&ti) = lbl_to_bi.get(target) {
                        stack.push(ti);
                    }
                }
                MInst::JumpTable { targets, .. } => {
                    for t in targets {
                        if let Some(&ti) = lbl_to_bi.get(t) {
                            stack.push(ti);
                        }
                    }
                    falls_through = false;
                }
                MInst::Ret { .. } | MInst::Trap | MInst::TailCallDirect { .. } => {
                    falls_through = false;
                }
                _ => {}
            }
        }
        if falls_through && bi + 1 < mfunc.blocks.len() {
            stack.push(bi + 1);
        }
    }
    if referenced.iter().any(|&r| !r) {
        let mut keep = Vec::with_capacity(mfunc.blocks.len());
        for (bi, blk) in mfunc.blocks.drain(..).enumerate() {
            if referenced[bi] {
                keep.push(blk);
            }
        }
        mfunc.blocks = keep;
    }

    // Invert `Jcc(cc, next_lbl); Jmp(other)` -> `Jcc(!cc, other)` (removes taken `Jmp` + shrinks `.text`!).
    for bi in 0..mfunc.blocks.len().saturating_sub(1) {
        let next_lbl = mfunc.blocks[bi + 1].label;
        let insts = &mut mfunc.blocks[bi].insts;
        if insts.len() >= 2
            && let MInst::Jmp { target: other } = insts[insts.len() - 1]
            && let MInst::Jcc { cc, target: jcc_t } = insts[insts.len() - 2]
            && jcc_t == next_lbl
            && other != next_lbl
        {
            insts.pop();
            *insts.last_mut().unwrap() = MInst::Jcc {
                cc: cc.invert(),
                target: other,
            };
        }
    }

    // Strip zero-offset fallthrough `Jmp`/`Jcc` targeting the immediately following block
    // (and any dead `Cmp`/`Test` whose sole consumer was that stripped `Jcc`)!
    for bi in 0..mfunc.blocks.len().saturating_sub(1) {
        let next_lbl = mfunc.blocks[bi + 1].label;
        while let Some(last) = mfunc.blocks[bi].insts.last() {
            match *last {
                MInst::Jmp { target } if target == next_lbl => {
                    mfunc.blocks[bi].insts.pop();
                }
                MInst::Jcc { target, .. } if target == next_lbl => {
                    mfunc.blocks[bi].insts.pop();
                    if matches!(
                        mfunc.blocks[bi].insts.last(),
                        Some(
                            MInst::CmpRR { .. }
                                | MInst::CmpRI { .. }
                                | MInst::CmpRM { .. }
                                | MInst::CmpMI { .. }
                                | MInst::TestRI { .. }
                        )
                    ) {
                        mfunc.blocks[bi].insts.pop();
                    }
                }
                _ => break,
            }
        }
    }
}

fn est_phys_inst_bytes(inst: &MInst, epilogue_bytes: usize) -> usize {
    match inst {
        MInst::Ret { .. } => epilogue_bytes,
        MInst::TailCallDirect { .. } => epilogue_bytes.saturating_sub(1) + 5,
        MInst::MFence => 3,
        MInst::Trap => 2,
        MInst::CallDirect { .. } => 5,
        MInst::CallIndirect { .. } => 3,
        MInst::LeaSymbol { .. } => 7,
        MInst::MovImm { imm, .. } => {
            if *imm == 0 {
                2
            } else if u32::try_from(*imm).is_ok() {
                5
            } else {
                10
            }
        }
        MInst::StoreImm { .. } => 7,
        MInst::Load { .. }
        | MInst::AtomicLoad { .. }
        | MInst::LoadXmm128 { .. }
        | MInst::LoadVecWide { .. }
        | MInst::Store { .. }
        | MInst::AtomicStore { .. }
        | MInst::StoreXmm128 { .. }
        | MInst::StoreVecWide { .. }
        | MInst::Lea { .. }
        | MInst::CmpRM { .. }
        | MInst::CmpMI { .. }
        | MInst::AluRM { .. } => 4,
        MInst::Jmp { .. } | MInst::Mov32 { .. } => 2,
        MInst::Nop => 0,
        _ => 3,
    }
}

fn is_non_branch_phys_inst(inst: &MInst) -> bool {
    !matches!(
        inst,
        MInst::Jmp { .. }
            | MInst::Jcc { .. }
            | MInst::JumpTable { .. }
            | MInst::Ret { .. }
            | MInst::Trap
            | MInst::TailCallDirect { .. }
    )
}

/// Generalized physical tail-suffix merging (`MachineBranchFolding`):
/// Identifies non-fallthrough blocks sharing a common trailing suffix of straight-line
/// physical instructions (panic calls, `Err`/`None` returns, shared epilogues), splits the
/// canonical block with zero fallthrough overhead, and replaces duplicate suffixes with `Jmp`.
fn tail_merge_phys_blocks(mfunc: &mut MFunc) {
    if mfunc.blocks.len() < 2 {
        return;
    }
    let has_frame = mfunc.total_frame_bytes > 0;
    let has_cs = !mfunc.used_callee_saved.is_empty();
    let epilogue_bytes = 1
        + mfunc.used_callee_saved.len() * 2
        + if has_frame {
            5
        } else if mfunc.has_calls && (mfunc.used_callee_saved.len() % 2 == 0) {
            1
        } else if has_cs {
            0
        } else {
            0
        };

    for _round in 0..48 {
        let eligible: Vec<usize> = mfunc
            .blocks
            .iter()
            .enumerate()
            .filter(|(_, b)| {
                !b.insts.is_empty()
                    && (b.is_diverging
                        || matches!(
                            b.insts.last(),
                            Some(
                                MInst::Ret { .. }
                                    | MInst::Trap
                                    | MInst::TailCallDirect { .. }
                                    | MInst::Jmp { .. }
                            )
                        ))
                    && !matches!(b.insts.last(), Some(MInst::Jcc { .. }))
            })
            .map(|(i, _)| i)
            .collect();
        if eligible.len() < 2 || eligible.len() > 1024 {
            break;
        }

        // Find the `(canon_bi, suffix_len, matching_other_bis)` with maximum estimated byte savings.
        let mut best: Option<(usize, usize, usize, Vec<usize>)> = None; // (savings, canon, k, others)

        for idx_a in 0..eligible.len() {
            let bi = eligible[idx_a];
            let a_insts = &mfunc.blocks[bi].insts;
            let a_last = a_insts.last().unwrap();
            let a_is_cold_or_div = mfunc.blocks[bi].is_cold || mfunc.blocks[bi].is_diverging;
            // Quick scan for other blocks ending in the exact same last instruction.
            let mut max_k = 0usize;
            for &bj in &eligible[idx_a + 1..] {
                let b_insts = &mfunc.blocks[bj].insts;
                if b_insts.last() != Some(a_last) {
                    continue;
                }
                let mut k = 1usize;
                let limit = a_insts.len().min(b_insts.len());
                while k < limit {
                    let ai = &a_insts[a_insts.len() - 1 - k];
                    let bi_inst = &b_insts[b_insts.len() - 1 - k];
                    if ai == bi_inst && is_non_branch_phys_inst(ai) {
                        k += 1;
                    } else {
                        break;
                    }
                }
                if k > max_k {
                    max_k = k;
                }
            }
            if max_k == 0 {
                continue;
            }
            // Test longest match, 2-inst panic/return tail, and 1-inst `ret`/tailcall/diverging call.
            let tried_ks = [max_k, max_k.min(2), 1];
            for k in tried_ks {
                if k == 0 || k > a_insts.len() {
                    continue;
                }
                if k == 1
                    && !matches!(
                        a_last,
                        MInst::Ret { .. } | MInst::TailCallDirect { .. }
                    )
                    && !(a_is_cold_or_div && matches!(a_last, MInst::CallDirect { .. }))
                {
                    continue;
                }
                let suffix = &a_insts[a_insts.len() - k..];
                let suffix_bytes: usize = suffix
                    .iter()
                    .map(|inst| est_phys_inst_bytes(inst, epilogue_bytes))
                    .sum();
                let min_bytes = if a_is_cold_or_div { 5 } else { 6 };
                if suffix_bytes < min_bytes {
                    continue;
                }
                let mut group = Vec::new();
                for &bj in &eligible {
                    if bj == bi {
                        continue;
                    }
                    let b_insts = &mfunc.blocks[bj].insts;
                    if b_insts.len() >= k && &b_insts[b_insts.len() - k..] == suffix {
                        group.push(bj);
                    }
                }
                if group.is_empty() || (suffix_bytes == 5 && group.len() < 2) {
                    continue;
                }
                let savings = group.len() * suffix_bytes.saturating_sub(3);
                if savings == 0 {
                    continue;
                }
                if best.as_ref().is_none_or(|b| savings > b.0) {
                    best = Some((savings, bi, k, group));
                }
            }
        }

        let Some((_, canon_bi, k, others)) = best else {
            break;
        };

        // Check if any non-entry block in the group IS already the exact suffix!
        // Never reuse block 0 as a jump target (encode.rs prepends the prologue at block 0!).
        let existing_full = std::iter::once(canon_bi)
            .chain(others.iter().copied())
            .find(|&bi| bi != 0 && mfunc.blocks[bi].insts.len() == k);

        if let Some(target_bi) = existing_full {
            let target_lbl = mfunc.blocks[target_bi].label;
            for bi in std::iter::once(canon_bi).chain(others.into_iter()) {
                if bi == target_bi {
                    continue;
                }
                let new_len = mfunc.blocks[bi].insts.len() - k;
                mfunc.blocks[bi].insts.truncate(new_len);
                mfunc.blocks[bi].insts.push(MInst::Jmp { target: target_lbl });
                mfunc.blocks[bi].is_diverging = false;
            }
        } else {
            // Split `canon_bi` right before its last `k` instructions into a fresh fallthrough block!
            let max_label = mfunc.blocks.iter().map(|b| b.label).max().unwrap_or(0);
            let new_lbl = max_label + 1;
            let split_at = mfunc.blocks[canon_bi].insts.len() - k;
            let suffix = mfunc.blocks[canon_bi].insts.split_off(split_at);
            let new_blk = MBlock {
                label: new_lbl,
                loop_depth: mfunc.blocks[canon_bi].loop_depth,
                is_cold: mfunc.blocks[canon_bi].is_cold,
                is_diverging: mfunc.blocks[canon_bi].is_diverging,
                insts: suffix,
            };
            mfunc.blocks[canon_bi].is_diverging = false;
            for bi in others {
                let new_len = mfunc.blocks[bi].insts.len() - k;
                mfunc.blocks[bi].insts.truncate(new_len);
                mfunc.blocks[bi].insts.push(MInst::Jmp { target: new_lbl });
                mfunc.blocks[bi].is_diverging = false;
            }
            mfunc.blocks.insert(canon_bi + 1, new_blk);
        }
    }
}

/// Fast local physical-register peephole after allocation:
/// removes redundant `mov a, a`, `mov a, b; mov b, a`, duplicate `mov`, and folds
/// `mov_imm/lea_sym/load %tmp; mov %tmp, %dst` when `%tmp` is a scratch or dead right before `Call`.
pub(crate) fn peephole_phys_block(insts: &mut Vec<MInst>, r10_is_scratch: bool, rbp_is_frame: bool) {
    let is_scratch = |r: Reg| -> bool {
        r == Reg::Phys(PReg::R11) || (r10_is_scratch && r == Reg::Phys(PReg::R10))
    };
    let mut out = Vec::with_capacity(insts.len());
    for inst in insts.drain(..) {
        match inst {
            MInst::Mov { dst, src } => {
                if dst == src {
                    continue;
                }
                if let Some(&MInst::Mov {
                    dst: prev_d,
                    src: prev_s,
                }) = out.last()
                    && ((prev_d == src && prev_s == dst) || (prev_d == dst && prev_s == src))
                {
                    continue;
                }
                // Fold `MovImm/LeaSymbol/Load/Mov -> scratch; Mov dst, scratch` directly into `dst`!
                if is_scratch(src) {
                    match out.last_mut() {
                        Some(MInst::MovImm { dst: pd, .. }) if *pd == src => {
                            *pd = dst;
                            continue;
                        }
                        Some(MInst::LeaSymbol { dst: pd, .. }) if *pd == src => {
                            *pd = dst;
                            continue;
                        }
                        Some(MInst::Load { dst: pd, .. }) if *pd == src => {
                            *pd = dst;
                            continue;
                        }
                        Some(MInst::Mov { dst: pd, src: ps }) if *pd == src => {
                            if dst == *ps {
                                out.pop();
                            } else {
                                *pd = dst;
                            }
                            continue;
                        }
                        _ => {}
                    }
                }
                // Dead pure overwrite: `Mov/MovImm/Lea/LeaSymbol d, _; Mov d, s` (with `s != d`)
                if matches!(
                    out.last(),
                    Some(
                        MInst::Mov { dst: pd, .. }
                            | MInst::MovImm { dst: pd, .. }
                            | MInst::Lea { dst: pd, .. }
                            | MInst::LeaSymbol { dst: pd, .. }
                    ) if *pd == dst
                ) {
                    out.pop();
                }
                out.push(MInst::Mov { dst, src });
            }
            // Fuse `Mov d, s; AluRI(Add|Sub|Imul|Shl1, d, d, imm)` -> 3-operand `AluRI(op, d, s, imm)`
            // so `encode.rs` emits 1 compact `lea d, [s + imm]` / `imul d, s, imm` (3-4B vs 7-10B)!
            MInst::AluRI {
                op,
                dst,
                lhs,
                imm,
                is_32,
            } => {
                if dst == lhs
                    && (matches!(
                        op,
                        crate::isel::AluOp::Add
                            | crate::isel::AluOp::Sub
                            | crate::isel::AluOp::Imul
                    ) || (op == crate::isel::AluOp::Shl && imm == 1))
                    && let Some(&MInst::Mov { dst: md, src: ms }) = out.last()
                    && md == dst
                    && ms != dst
                {
                    out.pop();
                    out.push(MInst::AluRI {
                        op,
                        dst,
                        lhs: ms,
                        imm,
                        is_32,
                    });
                    continue;
                }
                // Peephole: eliminate duplicate `and $M, r; and $M, r` AND dead `shl 56/48; sar 56/48`
                // immediately overwritten by `and $0xff/$0xffff`!
                if dst == lhs && op == crate::isel::AluOp::And {
                    if let Some(&MInst::AluRI {
                        op: crate::isel::AluOp::And,
                        dst: pd,
                        lhs: pl,
                        imm: pimm,
                        is_32: p32,
                    }) = out.last()
                        && pd == dst
                        && pl == dst
                        && pimm == imm
                        && p32 == is_32
                    {
                        continue;
                    }
                    let dead_sext_sh = match imm {
                        0xff => Some(56),
                        0xffff => Some(48),
                        _ => None,
                    };
                    if let Some(sh) = dead_sext_sh
                        && out.len() >= 2
                        && matches!(
                            (&out[out.len() - 2], &out[out.len() - 1]),
                            (
                                MInst::AluRI {
                                    op: crate::isel::AluOp::Shl,
                                    dst: d1,
                                    lhs: l1,
                                    imm: s1,
                                    is_32: false,
                                },
                                MInst::AluRI {
                                    op: crate::isel::AluOp::Sar,
                                    dst: d2,
                                    lhs: l2,
                                    imm: s2,
                                    is_32: false,
                                },
                            ) if *d1 == dst && *l1 == dst && *d2 == dst && *l2 == dst && *s1 == sh && *s2 == sh
                        )
                    {
                        out.pop();
                        out.pop();
                    }
                }
                // Peephole: eliminate duplicate `shl $K; sar $K; shl $K; sar $K` and dead `and $0xff/$0xffff`
                // immediately before `shl 56/48; sar 56/48`!
                if dst == lhs
                    && !is_32
                    && op == crate::isel::AluOp::Sar
                    && matches!(imm, 32 | 48 | 56)
                    && let Some(&MInst::AluRI {
                        op: crate::isel::AluOp::Shl,
                        dst: d1,
                        lhs: l1,
                        imm: s1,
                        is_32: false,
                    }) = out.last()
                    && d1 == dst
                    && l1 == dst
                    && s1 == imm
                {
                    if out.len() >= 3
                        && matches!(
                            (&out[out.len() - 3], &out[out.len() - 2]),
                            (
                                MInst::AluRI {
                                    op: crate::isel::AluOp::Shl,
                                    dst: p1,
                                    lhs: pl1,
                                    imm: ps1,
                                    is_32: false,
                                },
                                MInst::AluRI {
                                    op: crate::isel::AluOp::Sar,
                                    dst: p2,
                                    lhs: pl2,
                                    imm: ps2,
                                    is_32: false,
                                },
                            ) if *p1 == dst && *pl1 == dst && *p2 == dst && *pl2 == dst && *ps1 == imm && *ps2 == imm
                        )
                    {
                        out.pop();
                        continue;
                    }
                    let dead_mask = match imm {
                        56 => Some(0xff),
                        48 => Some(0xffff),
                        _ => None,
                    };
                    if let Some(dm) = dead_mask
                        && out.len() >= 2
                        && matches!(
                            out[out.len() - 2],
                            MInst::AluRI {
                                op: crate::isel::AluOp::And,
                                dst: ad,
                                lhs: al,
                                imm: am,
                                ..
                            } if ad == dst && al == dst && am == dm
                        )
                    {
                        out.remove(out.len() - 2);
                    }
                }
                out.push(MInst::AluRI {
                    op,
                    dst,
                    lhs,
                    imm,
                    is_32,
                });
            }
            // Fuse `Mov d, s; AluRR(Add, d, d, r)` -> 3-operand `lea d, [s + r]`!
            MInst::AluRR {
                op,
                dst,
                lhs,
                rhs,
                is_32,
            } => {
                if op == crate::isel::AluOp::Add
                    && dst == lhs
                    && rhs != dst
                    && let Some(&MInst::Mov { dst: md, src: ms }) = out.last()
                    && md == dst
                    && ms != dst
                {
                    out.pop();
                    out.push(MInst::AluRR {
                        op,
                        dst,
                        lhs: ms,
                        rhs,
                        is_32,
                    });
                    continue;
                }
                out.push(MInst::AluRR {
                    op,
                    dst,
                    lhs,
                    rhs,
                    is_32,
                });
            }
            // Fold `MovImm scratch, imm32; Store [mem], scratch` -> direct `StoreImm [mem], imm32`!
            MInst::Store { mem, src, bytes } => {
                if is_scratch(src)
                    && mem.base != src
                    && mem.index.is_none_or(|(ir, _)| ir != src)
                    && let Some(&MInst::MovImm { dst: pd, imm }) = out.last()
                    && pd == src
                    && let Ok(i32v) = i32::try_from(imm)
                {
                    out.pop();
                    out.push(MInst::StoreImm {
                        mem,
                        imm: i32v,
                        bytes,
                    });
                    continue;
                }
                out.push(MInst::Store { mem, src, bytes });
            }
            // Fold `MovImm scratch, imm32; CmpRR lhs, scratch` -> `CmpRI lhs, imm32`!
            MInst::CmpRR { lhs, rhs, is_32 } => {
                if is_scratch(rhs)
                    && lhs != rhs
                    && let Some(&MInst::MovImm { dst: pd, imm }) = out.last()
                    && pd == rhs
                    && let Ok(i32v) = i32::try_from(imm)
                {
                    out.pop();
                    out.push(MInst::CmpRI {
                        lhs,
                        imm: i32v,
                        is_32,
                    });
                    continue;
                }
                out.push(MInst::CmpRR { lhs, rhs, is_32 });
            }
            // Eliminate immediate redundant reload right after a matching store:
            // `Store [mem], s (8B); Load d, [mem] (8B)` -> `Store [mem], s; Mov d, s` (or drop if `d == s`)!
            MInst::Load { dst, mem, bytes } => {
                if let Some(&MInst::Store {
                    mem: sm,
                    src: ss,
                    bytes: sb,
                }) = out.last()
                    && sm == mem
                    && sb == bytes
                    && bytes >= 4
                {
                    if dst != ss {
                        out.push(MInst::Mov { dst, src: ss });
                    }
                    continue;
                }
                if let Some(&MInst::Load {
                    dst: pd,
                    mem: pm,
                    bytes: pb,
                }) = out.last()
                    && pm == mem
                    && pb == bytes
                    && pm.base != pd
                    && pm.index.is_none_or(|(ir, _)| ir != pd)
                {
                    if dst != pd {
                        out.push(MInst::Mov { dst, src: pd });
                    }
                    continue;
                }
                out.push(MInst::Load { dst, mem, bytes });
            }
            other => out.push(other),
        }
    }

    // Pass 1.5: Intra-block physical register constant & memory-load forwarding cache!
    // Eliminates repeated `[rbp-off]` spill reloads, `Store [rbp-off], r; ...; Load d, [rbp-off]`,
    // and duplicate `MovImm` separated by non-clobbering instructions (`cmp`/`lea`/`sub`/`mov`).
    let mut mem_cache: Vec<(MemOp, u8, PReg, bool)> = Vec::new(); // (mem, bytes, reg, from_store)
    let mut reg_imm: [Option<i64>; 16] = [None; 16];
    let mut cached_out = Vec::with_capacity(out.len());

    let inval_reg = |p: PReg,
                     mc: &mut Vec<(MemOp, u8, PReg, bool)>,
                     ri: &mut [Option<i64>; 16]| {
        ri[p as usize] = None;
        mc.retain(|&(m, _, r, _)| {
            r != p
                && m.base != Reg::Phys(p)
                && m.index.is_none_or(|(ir, _)| ir != Reg::Phys(p))
        });
    };
    let inval_mem_write =
        |wmem: MemOp, wbytes: u8, mc: &mut Vec<(MemOp, u8, PReg, bool)>| {
            if rbp_is_frame && wmem.base == Reg::Phys(PReg::Rbp) && wmem.index.is_none() {
                let w_lo = wmem.disp as i64;
                let w_hi = w_lo + wbytes as i64;
                mc.retain(|&(m, b, _, _)| {
                    if m.base != Reg::Phys(PReg::Rbp) || m.index.is_some() {
                        return false;
                    }
                    let m_lo = m.disp as i64;
                    let m_hi = m_lo + b as i64;
                    !(w_lo < m_hi && m_lo < w_hi)
                });
            } else {
                mc.clear();
            }
        };

    for inst in out {
        match inst {
            MInst::AtomicLoad {
                dst: Reg::Phys(d),
                mem,
                bytes,
            } => {
                // Hard acquire/compiler memory barrier: clear ALL cached loads and never
                // cache or forward the atomic load itself!
                mem_cache.clear();
                reg_imm[d as usize] = None;
                cached_out.push(MInst::AtomicLoad {
                    dst: Reg::Phys(d),
                    mem,
                    bytes,
                });
            }
            MInst::AtomicStore {
                mem,
                src,
                bytes,
                seq_cst,
            } => {
                // Hard release/seq_cst compiler memory barrier: clear ALL cached loads
                // and never elide, forward, or merge the atomic store!
                mem_cache.clear();
                cached_out.push(MInst::AtomicStore {
                    mem,
                    src,
                    bytes,
                    seq_cst,
                });
            }
            MInst::Load {
                dst: Reg::Phys(d),
                mem,
                bytes,
            } => {
                if let Some(&(_, _, cached_reg, from_store)) =
                    mem_cache.iter().find(|&&(m, b, _, _)| m == mem && b == bytes)
                {
                    if from_store && bytes == 4 {
                        // A 4-byte Store only wrote low 32 bits; 4-byte Load must zero-extend!
                        inval_reg(d, &mut mem_cache, &mut reg_imm);
                        cached_out.push(MInst::Mov32 {
                            dst: Reg::Phys(d),
                            src: Reg::Phys(cached_reg),
                        });
                        if d != PReg::R11
                            && mem.base != Reg::Phys(d)
                            && mem.index.is_none_or(|(ir, _)| ir != Reg::Phys(d))
                        {
                            mem_cache.push((mem, bytes, d, false));
                        }
                    } else if d == cached_reg {
                        // Exact value already in `d`!
                    } else {
                        let cached_imm = reg_imm[cached_reg as usize];
                        inval_reg(d, &mut mem_cache, &mut reg_imm);
                        if d != PReg::R11 {
                            reg_imm[d as usize] = cached_imm;
                        }
                        cached_out.push(MInst::Mov {
                            dst: Reg::Phys(d),
                            src: Reg::Phys(cached_reg),
                        });
                        if d != PReg::R11
                            && mem.base != Reg::Phys(d)
                            && mem.index.is_none_or(|(ir, _)| ir != Reg::Phys(d))
                        {
                            mem_cache.push((mem, bytes, d, false));
                        }
                    }
                    continue;
                }
                inval_reg(d, &mut mem_cache, &mut reg_imm);
                if d != PReg::R11
                    && mem.base != Reg::Phys(d)
                    && mem.index.is_none_or(|(ir, _)| ir != Reg::Phys(d))
                {
                    mem_cache.push((mem, bytes, d, false));
                }
                cached_out.push(MInst::Load {
                    dst: Reg::Phys(d),
                    mem,
                    bytes,
                });
            }
            MInst::StoreXmm128 { mem, xmm } => {
                inval_mem_write(mem, 16, &mut mem_cache);
                cached_out.push(MInst::StoreXmm128 { mem, xmm });
            }
            MInst::StoreVecWide { mem, reg, is_512 } => {
                inval_mem_write(mem, if is_512 { 64 } else { 32 }, &mut mem_cache);
                cached_out.push(MInst::StoreVecWide { mem, reg, is_512 });
            }
            MInst::Store {
                mem,
                src: Reg::Phys(s),
                bytes,
            } => {
                inval_mem_write(mem, bytes, &mut mem_cache);
                if s != PReg::R11 && (bytes == 8 || bytes == 4) {
                    mem_cache.push((mem, bytes, s, true));
                }
                cached_out.push(MInst::Store {
                    mem,
                    src: Reg::Phys(s),
                    bytes,
                });
            }
            MInst::StoreImm { mem, imm, bytes } => {
                inval_mem_write(mem, bytes, &mut mem_cache);
                cached_out.push(MInst::StoreImm { mem, imm, bytes });
            }
            MInst::MovImm {
                dst: Reg::Phys(d),
                imm,
            } => {
                if reg_imm[d as usize] == Some(imm) {
                    continue;
                }
                inval_reg(d, &mut mem_cache, &mut reg_imm);
                reg_imm[d as usize] = Some(imm);
                cached_out.push(MInst::MovImm {
                    dst: Reg::Phys(d),
                    imm,
                });
            }
            MInst::Mov {
                dst: Reg::Phys(d),
                src: Reg::Phys(s),
            } => {
                if d == s {
                    continue;
                }
                let s_imm = reg_imm[s as usize];
                inval_reg(d, &mut mem_cache, &mut reg_imm);
                reg_imm[d as usize] = s_imm;
                cached_out.push(MInst::Mov {
                    dst: Reg::Phys(d),
                    src: Reg::Phys(s),
                });
            }
            MInst::Mov32 {
                dst: Reg::Phys(d),
                src: Reg::Phys(s),
            } => {
                let s_imm = reg_imm[s as usize].map(|v| (v as u32) as i64);
                inval_reg(d, &mut mem_cache, &mut reg_imm);
                reg_imm[d as usize] = s_imm;
                cached_out.push(MInst::Mov32 {
                    dst: Reg::Phys(d),
                    src: Reg::Phys(s),
                });
            }
            MInst::MFence => {
                mem_cache.clear();
                cached_out.push(MInst::MFence);
            }
            MInst::InlineAsm {
                ref outputs,
                ref clobbers,
                ..
            } => {
                mem_cache.clear();
                for &(_, pr) in outputs {
                    reg_imm[pr as usize] = None;
                }
                for &pr in clobbers {
                    reg_imm[pr as usize] = None;
                }
                cached_out.push(inst);
            }
            MInst::CallDirect { .. } | MInst::CallIndirect { .. } => {
                mem_cache.clear();
                for p in [
                    PReg::Rax,
                    PReg::Rcx,
                    PReg::Rdx,
                    PReg::Rsi,
                    PReg::Rdi,
                    PReg::R8,
                    PReg::R9,
                    PReg::R10,
                    PReg::R11,
                ] {
                    reg_imm[p as usize] = None;
                }
                cached_out.push(inst);
            }
            MInst::Div {
                dst: Reg::Phys(d), ..
            }
            | MInst::MulHi {
                dst: Reg::Phys(d), ..
            } => {
                inval_reg(PReg::Rax, &mut mem_cache, &mut reg_imm);
                inval_reg(PReg::Rdx, &mut mem_cache, &mut reg_imm);
                inval_reg(PReg::R11, &mut mem_cache, &mut reg_imm);
                inval_reg(d, &mut mem_cache, &mut reg_imm);
                cached_out.push(inst);
            }
            MInst::MulWide {
                dst_lo: Reg::Phys(dl),
                dst_hi: Reg::Phys(dh),
                ..
            } => {
                inval_reg(PReg::Rax, &mut mem_cache, &mut reg_imm);
                inval_reg(PReg::Rdx, &mut mem_cache, &mut reg_imm);
                inval_reg(PReg::R11, &mut mem_cache, &mut reg_imm);
                inval_reg(dl, &mut mem_cache, &mut reg_imm);
                inval_reg(dh, &mut mem_cache, &mut reg_imm);
                cached_out.push(inst);
            }
            MInst::AddCarry {
                dst_lo: Reg::Phys(dl),
                carry,
                ..
            } => {
                inval_reg(dl, &mut mem_cache, &mut reg_imm);
                if let Some(Reg::Phys(c)) = carry {
                    inval_reg(c, &mut mem_cache, &mut reg_imm);
                }
                cached_out.push(inst);
            }
            MInst::AluOverflow {
                dst: Reg::Phys(d),
                ovf: Reg::Phys(o),
                ..
            } => {
                inval_reg(d, &mut mem_cache, &mut reg_imm);
                inval_reg(o, &mut mem_cache, &mut reg_imm);
                inval_reg(PReg::R11, &mut mem_cache, &mut reg_imm);
                cached_out.push(inst);
            }
            MInst::RotateCl {
                dst: Reg::Phys(d),
                ..
            } => {
                inval_reg(PReg::Rcx, &mut mem_cache, &mut reg_imm);
                inval_reg(PReg::R11, &mut mem_cache, &mut reg_imm);
                inval_reg(d, &mut mem_cache, &mut reg_imm);
                cached_out.push(inst);
            }
            MInst::AluRR {
                op: AluOp::Shl | AluOp::Shr | AluOp::Sar,
                dst: Reg::Phys(d),
                ..
            } => {
                inval_reg(PReg::Rcx, &mut mem_cache, &mut reg_imm);
                inval_reg(PReg::R11, &mut mem_cache, &mut reg_imm);
                inval_reg(d, &mut mem_cache, &mut reg_imm);
                cached_out.push(inst);
            }
            other => {
                if let Some(Reg::Phys(d)) = match &other {
                    MInst::AluRR { dst, .. }
                    | MInst::AluRI { dst, .. }
                    | MInst::AluRM { dst, .. }
                    | MInst::UnaryNeg { dst, .. }
                    | MInst::UnaryNot { dst, .. }
                    | MInst::SetCc { dst, .. }
                    | MInst::CMov { dst, .. }
                    | MInst::Lea { dst, .. }
                    | MInst::LeaSymbol { dst, .. }
                    | MInst::SlotAddr { dst, .. }
                    | MInst::Load { dst, .. }
                    | MInst::AtomicLoad { dst, .. }
                    | MInst::Mov { dst, .. }
                    | MInst::Mov32 { dst, .. }
                    | MInst::MovImm { dst, .. }
                    | MInst::Div { dst, .. }
                    | MInst::MulHi { dst, .. }
                    | MInst::BitOp { dst, .. }
                    | MInst::Bswap { dst, .. }
                    | MInst::RotateImm { dst, .. }
                    | MInst::ShrdImm { dst, .. }
                    | MInst::AdcRR { dst, .. }
                    | MInst::AdcRI { dst, .. }
                    | MInst::MovFromXmm { dst, .. }
                    | MInst::MovHiFromXmm { dst, .. }
                    | MInst::FloatCmpXmm { dst, .. }
                    | MInst::FloatCastXmm { dst, .. } => Some(*dst),
                    MInst::Simd128Xmm {
                        bitmask_dst: Some(dst),
                        ..
                    }
                    | MInst::SimdWideXmm {
                        bitmask_dst: Some(dst),
                        ..
                    } => Some(*dst),
                    MInst::JumpTable { tmp, .. } => Some(*tmp),
                    _ => None,
                } {
                    inval_reg(d, &mut mem_cache, &mut reg_imm);
                }
                if matches!(
                    other,
                    MInst::AluRR { .. }
                        | MInst::CMov { .. }
                        | MInst::FloatCmpXmm { .. }
                        | MInst::FloatCastXmm { .. }
                        | MInst::Simd128Xmm { .. }
                        | MInst::BitOp { .. }
                        | MInst::Bswap { .. }
                        | MInst::ShrdImm { .. }
                        | MInst::JumpTable { .. }
                ) {
                    inval_reg(PReg::R11, &mut mem_cache, &mut reg_imm);
                }
                cached_out.push(other);
            }
        }
    }
    let out = cached_out;

    // Pass 2: Provable zero-extended 32-bit register narrowing (`movq` -> 2B `movl`,
    // `testq`/`cmpq` -> 2B `testl`/`cmpl`, `cmovq` -> 3B `cmovl`) + redundant `test reg, reg`
    // elision right after flag-setting `sub`/`and`/`or`/`xor`/`add`/`dec`/`inc`!
    let mut zext32: u16 = 0;
    let reg_bit = |r: Reg| -> Option<u16> {
        match r {
            Reg::Phys(p) => Some(1u16 << (p as u8)),
            Reg::Virt(_) => None,
        }
    };
    let is_z = |mask: u16, r: Reg| -> bool { reg_bit(r).is_some_and(|b| (mask & b) != 0) };
    let set_z = |mask: &mut u16, r: Reg, val: bool| {
        if let Some(b) = reg_bit(r) {
            if val {
                *mask |= b;
            } else {
                *mask &= !b;
            }
        }
    };
    let caller_saved_mask: u16 = (1 << (PReg::Rax as u8))
        | (1 << (PReg::Rcx as u8))
        | (1 << (PReg::Rdx as u8))
        | (1 << (PReg::Rsi as u8))
        | (1 << (PReg::Rdi as u8))
        | (1 << (PReg::R8 as u8))
        | (1 << (PReg::R9 as u8))
        | (1 << (PReg::R10 as u8))
        | (1 << (PReg::R11 as u8));

    let mut narrowed = Vec::with_capacity(out.len());
    let len = out.len();
    for i in 0..len {
        let next_cc = out.get(i + 1).and_then(|ni| match *ni {
            MInst::Jcc { cc, .. } | MInst::SetCc { cc, .. } | MInst::CMov { cc, .. } => Some(cc),
            _ => None,
        });
        let next_is_eq_or_unsigned = next_cc.is_some_and(|cc| {
            matches!(
                cc,
                crate::isel::CondCode::E
                    | crate::isel::CondCode::Ne
                    | crate::isel::CondCode::B
                    | crate::isel::CondCode::Be
                    | crate::isel::CondCode::A
                    | crate::isel::CondCode::Ae
            )
        });
        let next_is_eq_only = next_cc.is_some_and(|cc| {
            matches!(
                cc,
                crate::isel::CondCode::E | crate::isel::CondCode::Ne
            )
        });

        let mut cur = out[i].clone();
        // Elide redundant `CmpRI { lhs, imm: 0, is_32 }` right after a flag-setting ALU op on `lhs`
        // when the immediately following instruction ONLY tests ZF (`E`/`Ne`)!
        if let MInst::CmpRI { lhs, imm: 0, is_32 } = cur
            && next_is_eq_only
            && let Some(prev) = narrowed.last()
        {
            let flags_already_set = match *prev {
                MInst::AluRR {
                    op,
                    dst,
                    is_32: a32,
                    ..
                } => {
                    dst == lhs
                        && a32 == is_32
                        && matches!(
                            op,
                            crate::isel::AluOp::Sub
                                | crate::isel::AluOp::And
                                | crate::isel::AluOp::Or
                                | crate::isel::AluOp::Xor
                        )
                }
                MInst::AluRI {
                    op,
                    dst,
                    lhs: alhs,
                    imm,
                    is_32: a32,
                } => {
                    let eff_32 = a32 || (op == crate::isel::AluOp::And && imm >= 0);
                    dst == lhs
                        && dst == alhs
                        && eff_32 == is_32
                        && matches!(
                            op,
                            crate::isel::AluOp::Add
                                | crate::isel::AluOp::Sub
                                | crate::isel::AluOp::And
                                | crate::isel::AluOp::Or
                                | crate::isel::AluOp::Xor
                        )
                }
                _ => false,
            };
            if flags_already_set {
                continue;
            }
        }

        match &mut cur {
            MInst::Mov { dst, src } => {
                if is_z(zext32, *src) {
                    let (d, s) = (*dst, *src);
                    set_z(&mut zext32, d, true);
                    narrowed.push(MInst::Mov32 { dst: d, src: s });
                    continue;
                }
                set_z(&mut zext32, *dst, false);
            }
            MInst::Mov32 { dst, src } => {
                if dst == src && is_z(zext32, *src) {
                    continue;
                }
                set_z(&mut zext32, *dst, true);
            }
            MInst::MovImm { dst, imm } => {
                let z = *imm >= 0 && *imm <= u32::MAX as i64;
                set_z(&mut zext32, *dst, z);
            }
            MInst::Load { dst, bytes, .. } | MInst::AtomicLoad { dst, bytes, .. } => {
                set_z(&mut zext32, *dst, *bytes <= 4);
            }
            MInst::SetCc { dst, .. } => {
                set_z(&mut zext32, *dst, true);
            }
            MInst::AluRR {
                op,
                dst,
                lhs,
                rhs,
                is_32,
            } => {
                if !*is_32
                    && matches!(
                        op,
                        crate::isel::AluOp::And
                            | crate::isel::AluOp::Or
                            | crate::isel::AluOp::Xor
                    )
                    && is_z(zext32, *lhs)
                    && is_z(zext32, *rhs)
                {
                    *is_32 = true;
                }
                if matches!(op, AluOp::Shl | AluOp::Shr | AluOp::Sar) {
                    set_z(&mut zext32, Reg::Phys(PReg::Rcx), false);
                }
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
                set_z(&mut zext32, *dst, *is_32);
            }
            MInst::AluRI {
                op,
                dst,
                lhs,
                imm,
                is_32,
            } => {
                if !*is_32
                    && *imm >= 0
                    && matches!(
                        op,
                        crate::isel::AluOp::And
                            | crate::isel::AluOp::Or
                            | crate::isel::AluOp::Xor
                    )
                    && is_z(zext32, *lhs)
                {
                    *is_32 = true;
                }
                let eff_z = *is_32 || (*op == crate::isel::AluOp::And && *imm >= 0);
                set_z(&mut zext32, *dst, eff_z);
            }
            MInst::AluRM { dst, is_32, .. }
            | MInst::UnaryNeg { dst, is_32, .. }
            | MInst::UnaryNot { dst, is_32, .. } => {
                set_z(&mut zext32, *dst, *is_32);
            }
            MInst::CMov {
                dst,
                src,
                fallback,
                is_32,
                ..
            } => {
                if !*is_32 && is_z(zext32, *src) && is_z(zext32, *fallback) {
                    *is_32 = true;
                }
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
                set_z(&mut zext32, *dst, *is_32);
            }
            MInst::CmpRR { lhs, rhs, is_32 } => {
                if !*is_32 && next_is_eq_or_unsigned && is_z(zext32, *lhs) && is_z(zext32, *rhs) {
                    *is_32 = true;
                }
            }
            MInst::CmpRI { lhs, imm, is_32 } => {
                if !*is_32 && *imm >= 0 && next_is_eq_or_unsigned && is_z(zext32, *lhs) {
                    *is_32 = true;
                }
            }
            MInst::Lea { dst, .. }
            | MInst::LeaSymbol { dst, .. }
            | MInst::SlotAddr { dst, .. } => {
                set_z(&mut zext32, *dst, false);
            }
            MInst::Div { dst, .. } | MInst::MulHi { dst, .. } => {
                set_z(&mut zext32, Reg::Phys(PReg::Rax), false);
                set_z(&mut zext32, Reg::Phys(PReg::Rdx), false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
                set_z(&mut zext32, *dst, false);
            }
            MInst::MulWide { dst_lo, dst_hi, .. } => {
                set_z(&mut zext32, Reg::Phys(PReg::Rax), false);
                set_z(&mut zext32, Reg::Phys(PReg::Rdx), false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
                set_z(&mut zext32, *dst_lo, false);
                set_z(&mut zext32, *dst_hi, false);
            }
            MInst::BitOp { dst, .. } => {
                set_z(&mut zext32, *dst, true);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::Bswap { dst, bits, .. } => {
                set_z(&mut zext32, *dst, *bits <= 32);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::RotateImm { dst, bits, .. } => {
                set_z(&mut zext32, *dst, *bits <= 32);
            }
            MInst::RotateCl { dst, bits, .. } => {
                set_z(&mut zext32, *dst, *bits <= 32);
                set_z(&mut zext32, Reg::Phys(PReg::Rcx), false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::AluOverflow {
                dst,
                ovf,
                is_32,
                ..
            } => {
                set_z(&mut zext32, *dst, *is_32);
                set_z(&mut zext32, *ovf, true);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::ShrdImm { dst, .. } => {
                set_z(&mut zext32, *dst, false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::AddCarry { dst_lo, carry, .. } => {
                set_z(&mut zext32, *dst_lo, false);
                if let Some(c) = carry {
                    set_z(&mut zext32, *c, true);
                }
            }
            MInst::AdcRR { dst, .. } | MInst::AdcRI { dst, .. } => {
                set_z(&mut zext32, *dst, false);
            }
            MInst::InlineAsm {
                outputs, clobbers, ..
            } => {
                for &mut (_, pr) in outputs {
                    set_z(&mut zext32, Reg::Phys(pr), false);
                }
                for &mut pr in clobbers {
                    set_z(&mut zext32, Reg::Phys(pr), false);
                }
            }
            MInst::CallDirect { .. } | MInst::CallIndirect { .. } => {
                zext32 &= !caller_saved_mask;
            }
            MInst::MovFromXmm { dst, is_f32, .. } => {
                set_z(&mut zext32, *dst, *is_f32);
            }
            MInst::MovHiFromXmm { dst, .. } | MInst::FloatCastXmm { dst, .. } => {
                set_z(&mut zext32, *dst, false);
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            MInst::FloatCmpXmm { dst, .. } => {
                set_z(&mut zext32, *dst, true);
            }
            MInst::Simd128Xmm { bitmask_dst, .. }
            | MInst::SimdWideXmm { bitmask_dst, .. } => {
                if let Some(dst) = bitmask_dst {
                    set_z(&mut zext32, *dst, true);
                }
                set_z(&mut zext32, Reg::Phys(PReg::R11), false);
            }
            _ => {}
        }
        narrowed.push(cur);
    }
    *insts = narrowed;
}

fn resolve_read(
    r: Reg,
    locs: &[Location],
    remat_syms: &[SymRemat],
    scratch: PReg,
    out: &mut Vec<MInst>,
) -> PReg {
    match r {
        Reg::Phys(p) => p,
        Reg::Virt(v) => match locs[v.0 as usize] {
            Location::Reg(p) => p,
            Location::Remat(imm) => {
                out.push(MInst::MovImm {
                    dst: Reg::Phys(scratch),
                    imm,
                });
                scratch
            }
            Location::RematSym(sidx) => {
                let s = &remat_syms[sidx as usize];
                out.push(MInst::LeaSymbol {
                    dst: Reg::Phys(scratch),
                    symbol: s.symbol.clone(),
                    addend: s.addend,
                    is_tls: s.is_tls,
                });
                scratch
            }
            Location::RematSlot(off) => {
                out.push(MInst::Lea {
                    dst: Reg::Phys(scratch),
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), off),
                });
                scratch
            }
            Location::Spill(off) => {
                out.push(MInst::Load {
                    dst: Reg::Phys(scratch),
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), off),
                    bytes: 8,
                });
                scratch
            }
        },
    }
}

fn dst_reg_and_store(r: Reg, locs: &[Location], scratch: PReg) -> (PReg, Option<i32>, bool) {
    match r {
        Reg::Phys(p) => (p, None, false),
        Reg::Virt(v) => match locs[v.0 as usize] {
            Location::Reg(p) => (p, None, false),
            Location::Spill(off) => (scratch, Some(off), false),
            Location::Remat(_) | Location::RematSym(_) | Location::RematSlot(_) => {
                (scratch, None, true)
            }
        },
    }
}

fn finish_write(pr: PReg, spill: Option<i32>, out: &mut Vec<MInst>) {
    if let Some(off) = spill {
        out.push(MInst::Store {
            mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), off),
            src: Reg::Phys(pr),
            bytes: 8,
        });
    }
}

/// Exact static check for whether rewriting `mfunc` under `locs` requires `PReg::R10` as a
/// secondary scratch register. When this returns `false`, `PReg::R10` is safe to allocate as
/// a 13th general-purpose register EVEN when the function has stack spills!
fn needs_r10_scratch(mfunc: &MFunc, locs: &[Location]) -> bool {
    let loc_of = |r: Reg| -> Location {
        match r {
            Reg::Phys(p) => Location::Reg(p),
            Reg::Virt(v) => locs[v.0 as usize],
        }
    };
    let needs_sc = |r: Reg| -> bool { !matches!(loc_of(r), Location::Reg(_)) };
    let mem_base_needs_sc = |mem: MemOp| -> bool {
        if let Reg::Virt(v) = mem.base
            && let Location::RematSlot(slot_off) = locs[v.0 as usize]
            && mem.disp.checked_add(slot_off).is_some()
        {
            return false;
        }
        needs_sc(mem.base)
    };
    let mem_idx_needs_sc = |mem: MemOp| -> bool { mem.index.is_some_and(|(ir, _)| needs_sc(ir)) };
    let mem_needs_r10 = |mem: MemOp| -> bool { mem_base_needs_sc(mem) && mem_idx_needs_sc(mem) };
    let mem_uses_r11 = |mem: MemOp| -> bool { mem_base_needs_sc(mem) || mem_idx_needs_sc(mem) };

    for blk in &mfunc.blocks {
        for inst in &blk.insts {
            match *inst {
                MInst::CallIndirect { .. } => return true,
                MInst::JumpTable { idx, tmp, .. } => {
                    if needs_sc(idx) || needs_sc(tmp) {
                        return true;
                    }
                }
                MInst::Load { mem, .. }
                | MInst::AtomicLoad { mem, .. }
                | MInst::LoadXmm128 { mem, .. }
                | MInst::StoreXmm128 { mem, .. }
                | MInst::LoadVecWide { mem, .. }
                | MInst::StoreVecWide { mem, .. }
                | MInst::StoreImm { mem, .. }
                | MInst::Lea { mem, .. }
                | MInst::CmpMI { mem, .. }
                | MInst::AluRM { mem, .. } => {
                    if mem_needs_r10(mem) {
                        return true;
                    }
                }
                MInst::SimdWideXmm {
                    rhs_mem: Some(mem), ..
                } => {
                    if mem_needs_r10(mem) {
                        return true;
                    }
                }
                        MInst::Store { mem, src, .. } | MInst::AtomicStore { mem, src, .. } => {
                    if mem_needs_r10(mem) || (mem_uses_r11(mem) && needs_sc(src)) {
                        return true;
                    }
                }
                MInst::CmpRM { reg, mem, .. } => {
                    if mem_needs_r10(mem) || (mem_uses_r11(mem) && needs_sc(reg)) {
                        return true;
                    }
                }
                MInst::AluRR { op, lhs, rhs, .. } => {
                    let is_mem_op = matches!(
                        op,
                        crate::isel::AluOp::Add
                            | crate::isel::AluOp::Sub
                            | crate::isel::AluOp::And
                            | crate::isel::AluOp::Or
                            | crate::isel::AluOp::Xor
                    );
                    let folded_spill = is_mem_op
                        && matches!(
                            (loc_of(lhs), loc_of(rhs)),
                            (Location::Spill(_), Location::Spill(_))
                                | (Location::Reg(_), Location::Spill(_))
                                | (Location::Spill(_), Location::Reg(_))
                        );
                    if !folded_spill && needs_sc(lhs) && needs_sc(rhs) {
                        return true;
                    }
                }
                MInst::CmpRR { lhs, rhs, .. } => {
                    let folded = matches!(
                        (loc_of(lhs), loc_of(rhs)),
                        (Location::Spill(_), Location::Spill(_))
                            | (Location::Reg(_), Location::Spill(_))
                            | (Location::Spill(_), Location::Reg(_))
                    );
                    if !folded && needs_sc(lhs) && needs_sc(rhs) {
                        return true;
                    }
                }
                MInst::Div { lhs, rhs, .. }
                | MInst::MulHi { lhs, rhs, .. }
                | MInst::AdcRR { lhs, rhs, .. } => {
                    if needs_sc(lhs) && needs_sc(rhs) {
                        return true;
                    }
                }
                MInst::ShrdImm { lo, hi, .. } => {
                    if needs_sc(lo) && needs_sc(hi) {
                        return true;
                    }
                }
                MInst::RotateCl { src, cnt, .. } => {
                    if needs_sc(src) && needs_sc(cnt) {
                        return true;
                    }
                }
                MInst::AluOverflow {
                    dst,
                    ovf,
                    lhs,
                    rhs,
                    ..
                } => {
                    if (needs_sc(lhs) && needs_sc(rhs)) || (needs_sc(dst) && needs_sc(ovf)) {
                        return true;
                    }
                }
                MInst::CMov { src, fallback, .. } => {
                    if needs_sc(src) && needs_sc(fallback) {
                        return true;
                    }
                }
                MInst::MulWide {
                    dst_lo,
                    dst_hi,
                    lhs,
                    rhs,
                    ..
                } => {
                    if (needs_sc(lhs) && needs_sc(rhs))
                        || (loc_of(dst_lo) == Location::Reg(PReg::Rdx) && needs_sc(dst_hi))
                    {
                        return true;
                    }
                }
                MInst::AddCarry {
                    dst_lo,
                    carry,
                    lhs,
                    rhs,
                } => {
                    if (needs_sc(lhs) && needs_sc(rhs))
                        || (carry.is_some_and(needs_sc) && needs_sc(dst_lo))
                    {
                        return true;
                    }
                }
                MInst::ParallelCopy(ref pairs) => {
                    let mut moves: Vec<(Location, Location)> = pairs
                        .iter()
                        .map(|&(d, s)| (loc_of(d), loc_of(s)))
                        .filter(|&(d, s)| {
                            d != s
                                && !matches!(
                                    d,
                                    Location::Remat(_)
                                        | Location::RematSym(_)
                                        | Location::RematSlot(_)
                                )
                        })
                        .collect();
                    // Simulate `emit_parallel_loc_moves`: R10 is ONLY needed if a
                    // `Spill <- Spill/Remat64/RematSym/RematSlot` move occurs while `R11`
                    // is live as a cycle breaker.
                    while !moves.is_empty() {
                        if let Some(pos) = moves
                            .iter()
                            .position(|&(d, _)| !moves.iter().any(|&(_, s)| s == d))
                        {
                            let (d, s) = moves.swap_remove(pos);
                            let r11_busy = moves
                                .iter()
                                .any(|&(_, src)| src == Location::Reg(PReg::R11));
                            if r11_busy && single_move_needs_tmp(d, s) {
                                return true;
                            }
                        } else {
                            let (_, s) = moves[0];
                            for (_, src) in moves.iter_mut() {
                                if *src == s {
                                    *src = Location::Reg(PReg::R11);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    false
}

#[inline]
fn single_move_needs_tmp(d: Location, s: Location) -> bool {
    match (d, s) {
        (Location::Spill(doff), Location::Spill(soff)) => doff != soff,
        (Location::Spill(_), Location::Remat(imm)) => i32::try_from(imm).is_err(),
        (Location::Spill(_), Location::RematSym(_))
        | (Location::Spill(_), Location::RematSlot(_)) => true,
        _ => false,
    }
}

fn resolve_mem(mem: MemOp, locs: &[Location], remat_syms: &[SymRemat], out: &mut Vec<MInst>) -> MemOp {
    let (base, disp) = if let Reg::Virt(v) = mem.base
        && let Location::RematSlot(slot_off) = locs[v.0 as usize]
        && let Some(new_disp) = mem.disp.checked_add(slot_off)
    {
        (PReg::Rbp, new_disp)
    } else {
        (resolve_read(mem.base, locs, remat_syms, PReg::R11, out), mem.disp)
    };
    let idx_scratch = if base == PReg::R11 {
        PReg::R10
    } else {
        PReg::R11
    };
    let index = mem.index.map(|(ir, scale)| {
        let idx_p = resolve_read(ir, locs, remat_syms, idx_scratch, out);
        (Reg::Phys(idx_p), scale)
    });
    MemOp {
        base: Reg::Phys(base),
        index,
        disp,
    }
}

fn rewrite_inst(
    inst: MInst,
    locs: &[Location],
    remat_syms: &[SymRemat],
    read_count: &[u32],
    r10_is_scratch: bool,
    out: &mut Vec<MInst>,
) {
    match inst {
        MInst::MovImm { dst, imm } => {
            match dst {
                Reg::Virt(v) => match locs[v.0 as usize] {
                    Location::Remat(_) | Location::RematSym(_) | Location::RematSlot(_) => return,
                    Location::Reg(dp) => out.push(MInst::MovImm {
                        dst: Reg::Phys(dp),
                        imm,
                    }),
                    Location::Spill(off) => {
                        if let Ok(i32_val) = i32::try_from(imm) {
                            out.push(MInst::StoreImm {
                                mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), off),
                                imm: i32_val,
                                bytes: 8,
                            });
                        } else {
                            out.push(MInst::MovImm {
                                dst: Reg::Phys(PReg::R11),
                                imm,
                            });
                            out.push(MInst::Store {
                                mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), off),
                                src: Reg::Phys(PReg::R11),
                                bytes: 8,
                            });
                        }
                    }
                },
                Reg::Phys(dp) => out.push(MInst::MovImm {
                    dst: Reg::Phys(dp),
                    imm,
                }),
            }
        }
        MInst::Mov { dst, src } => {
            let dloc = match dst {
                Reg::Phys(p) => Location::Reg(p),
                Reg::Virt(v) => locs[v.0 as usize],
            };
            if matches!(
                dloc,
                Location::Remat(_) | Location::RematSym(_) | Location::RematSlot(_)
            ) {
                return;
            }
            let sloc = match src {
                Reg::Phys(p) => Location::Reg(p),
                Reg::Virt(v) => locs[v.0 as usize],
            };
            if dloc == sloc {
                return;
            }
            emit_single_loc_move(dloc, sloc, PReg::R11, remat_syms, out);
        }
        MInst::Mov32 { dst, src } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let s = resolve_read(src, locs, remat_syms, PReg::R11, out);
            out.push(MInst::Mov32 {
                dst: Reg::Phys(d),
                src: Reg::Phys(s),
            });
            finish_write(d, spill, out);
        }
        MInst::AluRR {
            op,
            dst,
            lhs,
            rhs,
            is_32,
        } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            // Memory-operand ALU folding: `op dst_reg, [rbp+off]` directly when one operand is spilled!
            let is_mem_alu = matches!(
                op,
                crate::isel::AluOp::Add
                    | crate::isel::AluOp::Sub
                    | crate::isel::AluOp::And
                    | crate::isel::AluOp::Or
                    | crate::isel::AluOp::Xor
            );
            let is_comm = matches!(
                op,
                crate::isel::AluOp::Add
                    | crate::isel::AluOp::And
                    | crate::isel::AluOp::Or
                    | crate::isel::AluOp::Xor
            );
            let l_loc = match lhs {
                Reg::Phys(p) => Location::Reg(p),
                Reg::Virt(v) => locs[v.0 as usize],
            };
            let r_loc = match rhs {
                Reg::Phys(p) => Location::Reg(p),
                Reg::Virt(v) => locs[v.0 as usize],
            };
            if is_mem_alu && spill.is_none() {
                if let (Location::Reg(lp), Location::Spill(off)) = (l_loc, r_loc) {
                    if d != lp {
                        out.push(MInst::Mov {
                            dst: Reg::Phys(d),
                            src: Reg::Phys(lp),
                        });
                    }
                    out.push(MInst::AluRM {
                        op,
                        dst: Reg::Phys(d),
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), off),
                        is_32,
                    });
                    return;
                }
                if is_comm && let (Location::Spill(off), Location::Reg(rp)) = (l_loc, r_loc) {
                    if d != rp {
                        out.push(MInst::Mov {
                            dst: Reg::Phys(d),
                            src: Reg::Phys(rp),
                        });
                    }
                    out.push(MInst::AluRM {
                        op,
                        dst: Reg::Phys(d),
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), off),
                        is_32,
                    });
                    return;
                }
            }
            // Wave E3: Fold 2-spilled `AluRR` (`Add|Sub|And|Or|Xor`) via `Load R11; AluRM(R11, [rbp+roff])`
            // — 1 fewer instruction AND zero `PReg::R10` scratch clobber!
            if is_mem_alu
                && let (Location::Spill(loff), Location::Spill(roff)) = (l_loc, r_loc)
            {
                let tmp = if spill.is_none() { d } else { PReg::R11 };
                out.push(MInst::Load {
                    dst: Reg::Phys(tmp),
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), loff),
                    bytes: 8,
                });
                out.push(MInst::AluRM {
                    op,
                    dst: Reg::Phys(tmp),
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), roff),
                    is_32,
                });
                finish_write(tmp, spill, out);
                return;
            }
            let l = resolve_read(lhs, locs, remat_syms, PReg::R11, out);
            let r_scratch = if l == PReg::R11 { PReg::R10 } else { PReg::R11 };
            debug_assert!(r10_is_scratch || r_scratch != PReg::R10 || matches!(r_loc, Location::Reg(_)));
            let r = resolve_read(rhs, locs, remat_syms, r_scratch, out);
            out.push(MInst::AluRR {
                op,
                dst: Reg::Phys(d),
                lhs: Reg::Phys(l),
                rhs: Reg::Phys(r),
                is_32,
            });
            finish_write(d, spill, out);
        }
        MInst::AluRI {
            op,
            dst,
            lhs,
            imm,
            is_32,
        } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let l = resolve_read(lhs, locs, remat_syms, PReg::R11, out);
            out.push(MInst::AluRI {
                op,
                dst: Reg::Phys(d),
                lhs: Reg::Phys(l),
                imm,
                is_32,
            });
            finish_write(d, spill, out);
        }
        MInst::UnaryNeg { dst, src, is_32 } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let s = resolve_read(src, locs, remat_syms, PReg::R11, out);
            out.push(MInst::UnaryNeg {
                dst: Reg::Phys(d),
                src: Reg::Phys(s),
                is_32,
            });
            finish_write(d, spill, out);
        }
        MInst::UnaryNot { dst, src, is_32 } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let s = resolve_read(src, locs, remat_syms, PReg::R11, out);
            out.push(MInst::UnaryNot {
                dst: Reg::Phys(d),
                src: Reg::Phys(s),
                is_32,
            });
            finish_write(d, spill, out);
        }
        MInst::Div {
            dst,
            lhs,
            rhs,
            signed,
            is_rem,
        } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let l = resolve_read(lhs, locs, remat_syms, PReg::R11, out);
            let r_scratch = if l == PReg::R11 { PReg::R10 } else { PReg::R11 };
            let r = resolve_read(rhs, locs, remat_syms, r_scratch, out);
            out.push(MInst::Div {
                dst: Reg::Phys(d),
                lhs: Reg::Phys(l),
                rhs: Reg::Phys(r),
                signed,
                is_rem,
            });
            finish_write(d, spill, out);
        }
        MInst::CmpRR { lhs, rhs, is_32 } => {
            let l_loc = match lhs {
                Reg::Phys(p) => Location::Reg(p),
                Reg::Virt(v) => locs[v.0 as usize],
            };
            let r_loc = match rhs {
                Reg::Phys(p) => Location::Reg(p),
                Reg::Virt(v) => locs[v.0 as usize],
            };
            // Memory-operand comparison folding (`cmp [rbp+off], reg` / `cmp reg, [rbp+off]`):
            // 4 bytes instead of `mov -off(%rbp), %r11; cmp %r11, %reg` = 7-10 bytes!
            match (l_loc, r_loc) {
                (Location::Spill(off), Location::Reg(rp)) => {
                    out.push(MInst::CmpRM {
                        reg: Reg::Phys(rp),
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), off),
                        mem_is_lhs: true,
                        is_32,
                    });
                }
                (Location::Reg(lp), Location::Spill(off)) => {
                    out.push(MInst::CmpRM {
                        reg: Reg::Phys(lp),
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), off),
                        mem_is_lhs: false,
                        is_32,
                    });
                }
                (Location::Spill(loff), Location::Spill(roff)) => {
                    out.push(MInst::Load {
                        dst: Reg::Phys(PReg::R11),
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), loff),
                        bytes: 8,
                    });
                    out.push(MInst::CmpRM {
                        reg: Reg::Phys(PReg::R11),
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), roff),
                        mem_is_lhs: false,
                        is_32,
                    });
                }
                _ => {
                    let l = resolve_read(lhs, locs, remat_syms, PReg::R11, out);
                    let r_scratch = if l == PReg::R11 { PReg::R10 } else { PReg::R11 };
                    let r = resolve_read(rhs, locs, remat_syms, r_scratch, out);
                    out.push(MInst::CmpRR {
                        lhs: Reg::Phys(l),
                        rhs: Reg::Phys(r),
                        is_32,
                    });
                }
            }
        }
        MInst::CmpRI { lhs, imm, is_32 } => {
            if let Reg::Virt(v) = lhs
                && let Location::Spill(off) = locs[v.0 as usize]
            {
                out.push(MInst::CmpMI {
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), off),
                    imm,
                    is_32,
                });
            } else {
                let l = resolve_read(lhs, locs, remat_syms, PReg::R11, out);
                out.push(MInst::CmpRI {
                    lhs: Reg::Phys(l),
                    imm,
                    is_32,
                });
            }
        }
        MInst::TestRI { lhs, imm, is_32 } => {
            let l = resolve_read(lhs, locs, remat_syms, PReg::R11, out);
            out.push(MInst::TestRI {
                lhs: Reg::Phys(l),
                imm,
                is_32,
            });
        }
        MInst::CmpRM {
            reg,
            mem,
            mem_is_lhs,
            is_32,
        } => {
            let m = resolve_mem(mem, locs, remat_syms, out);
            let r_scratch = if m.base == Reg::Phys(PReg::R11)
                || m.index.is_some_and(|(r, _)| r == Reg::Phys(PReg::R11))
            {
                PReg::R10
            } else {
                PReg::R11
            };
            let r = resolve_read(reg, locs, remat_syms, r_scratch, out);
            out.push(MInst::CmpRM {
                reg: Reg::Phys(r),
                mem: m,
                mem_is_lhs,
                is_32,
            });
        }
        MInst::CmpMI { mem, imm, is_32 } => {
            let m = resolve_mem(mem, locs, remat_syms, out);
            out.push(MInst::CmpMI {
                mem: m,
                imm,
                is_32,
            });
        }
        MInst::AluRM {
            op,
            dst,
            mem,
            is_32,
        } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let m = resolve_mem(mem, locs, remat_syms, out);
            out.push(MInst::AluRM {
                op,
                dst: Reg::Phys(d),
                mem: m,
                is_32,
            });
            finish_write(d, spill, out);
        }
        MInst::SetCc { dst, cc } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            out.push(MInst::SetCc {
                dst: Reg::Phys(d),
                cc,
            });
            finish_write(d, spill, out);
        }
        MInst::CMov {
            dst,
            cc,
            src,
            fallback,
            is_32,
        } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let fb = resolve_read(fallback, locs, remat_syms, PReg::R11, out);
            let s_scratch = if fb == PReg::R11 { PReg::R10 } else { PReg::R11 };
            let s = resolve_read(src, locs, remat_syms, s_scratch, out);
            out.push(MInst::CMov {
                dst: Reg::Phys(d),
                cc,
                src: Reg::Phys(s),
                fallback: Reg::Phys(fb),
                is_32,
            });
            finish_write(d, spill, out);
        }
        MInst::Load { dst, mem, bytes } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let m = resolve_mem(mem, locs, remat_syms, out);
            out.push(MInst::Load {
                dst: Reg::Phys(d),
                mem: m,
                bytes,
            });
            finish_write(d, spill, out);
        }
        MInst::AtomicLoad { dst, mem, bytes } => {
            // Never elide an atomic load even if its result is unused!
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            let m = resolve_mem(mem, locs, remat_syms, out);
            let target_reg = if skip { PReg::R11 } else { d };
            out.push(MInst::AtomicLoad {
                dst: Reg::Phys(target_reg),
                mem: m,
                bytes,
            });
            if !skip {
                finish_write(d, spill, out);
            }
        }
        MInst::AtomicStore {
            mem,
            src,
            bytes,
            seq_cst,
        } => {
            let mut m = resolve_mem(mem, locs, remat_syms, out);
            let base_is_r11 = m.base == Reg::Phys(PReg::R11);
            let idx_is_r10 = m.index.is_some_and(|(r, _)| r == Reg::Phys(PReg::R10));
            if base_is_r11 && idx_is_r10 {
                out.push(MInst::Lea {
                    dst: Reg::Phys(PReg::R11),
                    mem: m,
                });
                m = MemOp::base_disp(Reg::Phys(PReg::R11), 0);
            }
            let src_scratch = if m.base == Reg::Phys(PReg::R11)
                || m.index.is_some_and(|(r, _)| r == Reg::Phys(PReg::R11))
            {
                PReg::R10
            } else {
                PReg::R11
            };
            let s = resolve_read(src, locs, remat_syms, src_scratch, out);
            out.push(MInst::AtomicStore {
                mem: m,
                src: Reg::Phys(s),
                bytes,
                seq_cst,
            });
        }
        MInst::Store { mem, src, bytes } => {
            let mut m = resolve_mem(mem, locs, remat_syms, out);
            // If BOTH base and index used scratches `R11` and `R10`, fold address into `R11`
            // via `Lea` so `R10` is guaranteed free for `src`!
            let base_is_r11 = m.base == Reg::Phys(PReg::R11);
            let idx_is_r10 = m.index.is_some_and(|(r, _)| r == Reg::Phys(PReg::R10));
            if base_is_r11 && idx_is_r10 {
                out.push(MInst::Lea {
                    dst: Reg::Phys(PReg::R11),
                    mem: m,
                });
                m = MemOp::base_disp(Reg::Phys(PReg::R11), 0);
            }
            let src_scratch = if m.base == Reg::Phys(PReg::R11)
                || m.index.is_some_and(|(r, _)| r == Reg::Phys(PReg::R11))
            {
                PReg::R10
            } else {
                PReg::R11
            };
            let s = resolve_read(src, locs, remat_syms, src_scratch, out);
            out.push(MInst::Store {
                mem: m,
                src: Reg::Phys(s),
                bytes,
            });
        }
        MInst::StoreImm { mem, imm, bytes } => {
            let m = resolve_mem(mem, locs, remat_syms, out);
            out.push(MInst::StoreImm {
                mem: m,
                imm,
                bytes,
            });
        }
        MInst::Lea { dst, mem } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let m = resolve_mem(mem, locs, remat_syms, out);
            out.push(MInst::Lea {
                dst: Reg::Phys(d),
                mem: m,
            });
            finish_write(d, spill, out);
        }
        MInst::LeaSymbol {
            dst,
            symbol,
            addend,
            is_tls,
        } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            out.push(MInst::LeaSymbol {
                dst: Reg::Phys(d),
                symbol,
                addend,
                is_tls,
            });
            finish_write(d, spill, out);
        }
        MInst::SlotAddr { dst, slot_offset } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            out.push(MInst::Lea {
                dst: Reg::Phys(d),
                mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), slot_offset),
            });
            finish_write(d, spill, out);
        }
        MInst::CallDirect {
            symbol,
            args,
            ret,
            ret2,
        } => {
            // Move call arguments into SysV ABI argument registers via parallel copy,
            // then materialize any Remat/Spill arguments directly into their ABI target regs!
            let mut reg_moves = Vec::new();
            let mut late_loads: Vec<(PReg, Location)> = Vec::new();
            let mut phys_args = Vec::new();
            // SysV stack arguments (args 6..): allocate 16-byte-aligned stack space and store
            // each overflow argument at `[rsp + (i - 6) * 8]` BEFORE register arg moves!
            let n_stack_args = args.len().saturating_sub(SYSV_ARG_REGS.len());
            let stack_alloc = ((n_stack_args * 8 + 15) & !15) as i32;
            if stack_alloc > 0 {
                out.push(MInst::AluRI {
                    op: AluOp::Sub,
                    dst: Reg::Phys(PReg::Rsp),
                    lhs: Reg::Phys(PReg::Rsp),
                    imm: stack_alloc,
                    is_32: false,
                });
                for (si, &a) in args[SYSV_ARG_REGS.len()..].iter().enumerate() {
                    let src_reg = match a {
                        Reg::Phys(p) => p,
                        Reg::Virt(v) => match locs[v.0 as usize] {
                            Location::Reg(p) => p,
                            other @ (Location::Remat(_)
                            | Location::RematSym(_)
                            | Location::RematSlot(_)
                            | Location::Spill(_)) => {
                                emit_single_loc_move(Location::Reg(PReg::R11), other, PReg::R11, remat_syms, out);
                                PReg::R11
                            }
                        },
                    };
                    out.push(MInst::Store {
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rsp), (si * 8) as i32),
                        src: Reg::Phys(src_reg),
                        bytes: 8,
                    });
                }
            }
            for (i, a) in args.into_iter().take(SYSV_ARG_REGS.len()).enumerate() {
                let target = PReg::from_u8(SYSV_ARG_REGS[i]);
                match a {
                    Reg::Phys(p) => reg_moves.push((target, p)),
                    Reg::Virt(v) => match locs[v.0 as usize] {
                        Location::Reg(p) => reg_moves.push((target, p)),
                        other @ (Location::Remat(_)
                        | Location::RematSym(_)
                        | Location::RematSlot(_)
                        | Location::Spill(_)) => {
                            late_loads.push((target, other));
                        }
                    },
                }
                phys_args.push(Reg::Phys(target));
            }
            emit_parallel_reg_moves(&mut reg_moves, out);
            for (target, loc) in late_loads {
                emit_single_loc_move(Location::Reg(target), loc, PReg::R11, remat_syms, out);
            }
            let ret_live = ret.is_some_and(|r| match r {
                Reg::Phys(_) => true,
                Reg::Virt(v) => read_count.get(v.0 as usize).copied().unwrap_or(1) > 0,
            });
            let ret2_live = ret2.is_some_and(|r| match r {
                Reg::Phys(_) => true,
                Reg::Virt(v) => read_count.get(v.0 as usize).copied().unwrap_or(1) > 0,
            });
            out.push(MInst::CallDirect {
                symbol,
                args: phys_args,
                ret: ret_live.then_some(Reg::Phys(PReg::Rax)),
                ret2: ret2_live.then_some(Reg::Phys(PReg::Rdx)),
            });
            if stack_alloc > 0 {
                out.push(MInst::AluRI {
                    op: AluOp::Add,
                    dst: Reg::Phys(PReg::Rsp),
                    lhs: Reg::Phys(PReg::Rsp),
                    imm: stack_alloc,
                    is_32: false,
                });
            }
            emit_call_ret_moves(ret, ret_live, ret2, ret2_live, locs, out);
        }
        MInst::TailCallDirect { symbol, args } => {
            let mut reg_moves = Vec::new();
            let mut late_loads: Vec<(PReg, Location)> = Vec::new();
            let mut phys_args = Vec::new();
            for (i, a) in args.into_iter().enumerate() {
                if let Some(&pr_code) = SYSV_ARG_REGS.get(i) {
                    let target = PReg::from_u8(pr_code);
                    match a {
                        Reg::Phys(p) => reg_moves.push((target, p)),
                        Reg::Virt(v) => match locs[v.0 as usize] {
                            Location::Reg(p) => reg_moves.push((target, p)),
                            other @ (Location::Remat(_)
                            | Location::RematSym(_)
                            | Location::RematSlot(_)
                            | Location::Spill(_)) => {
                                late_loads.push((target, other));
                            }
                        },
                    }
                    phys_args.push(Reg::Phys(target));
                }
            }
            emit_parallel_reg_moves(&mut reg_moves, out);
            for (target, loc) in late_loads {
                emit_single_loc_move(Location::Reg(target), loc, PReg::R11, remat_syms, out);
            }
            out.push(MInst::TailCallDirect {
                symbol,
                args: phys_args,
            });
        }
        MInst::CallIndirect {
            target,
            args,
            ret,
            ret2,
        } => {
            let mut reg_moves = Vec::new();
            let mut late_loads: Vec<(PReg, Location)> = Vec::new();
            let mut phys_args = Vec::new();
            let n_stack_args = args.len().saturating_sub(SYSV_ARG_REGS.len());
            let stack_alloc = ((n_stack_args * 8 + 15) & !15) as i32;
            if stack_alloc > 0 {
                out.push(MInst::AluRI {
                    op: AluOp::Sub,
                    dst: Reg::Phys(PReg::Rsp),
                    lhs: Reg::Phys(PReg::Rsp),
                    imm: stack_alloc,
                    is_32: false,
                });
                for (si, &a) in args[SYSV_ARG_REGS.len()..].iter().enumerate() {
                    let src_reg = match a {
                        Reg::Phys(p) => p,
                        Reg::Virt(v) => match locs[v.0 as usize] {
                            Location::Reg(p) => p,
                            other @ (Location::Remat(_)
                            | Location::RematSym(_)
                            | Location::RematSlot(_)
                            | Location::Spill(_)) => {
                                emit_single_loc_move(Location::Reg(PReg::R11), other, PReg::R11, remat_syms, out);
                                PReg::R11
                            }
                        },
                    };
                    out.push(MInst::Store {
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rsp), (si * 8) as i32),
                        src: Reg::Phys(src_reg),
                        bytes: 8,
                    });
                }
            }
            // Place call target safely in `R10` (never clobbered by arg moves or `R11` cycle break!).
            let target_loc = match target {
                Reg::Phys(p) => Location::Reg(p),
                Reg::Virt(v) => locs[v.0 as usize],
            };
            match target_loc {
                Location::Reg(p) => reg_moves.push((PReg::R10, p)),
                other @ (Location::Remat(_)
                | Location::RematSym(_)
                | Location::RematSlot(_)
                | Location::Spill(_)) => {
                    late_loads.push((PReg::R10, other));
                }
            }
            for (i, a) in args.into_iter().take(SYSV_ARG_REGS.len()).enumerate() {
                let dst_r = PReg::from_u8(SYSV_ARG_REGS[i]);
                match a {
                    Reg::Phys(p) => reg_moves.push((dst_r, p)),
                    Reg::Virt(v) => match locs[v.0 as usize] {
                        Location::Reg(p) => reg_moves.push((dst_r, p)),
                        other @ (Location::Remat(_)
                        | Location::RematSym(_)
                        | Location::RematSlot(_)
                        | Location::Spill(_)) => {
                            late_loads.push((dst_r, other));
                        }
                    },
                }
                phys_args.push(Reg::Phys(dst_r));
            }
            emit_parallel_reg_moves(&mut reg_moves, out);
            for (dst_r, loc) in late_loads {
                emit_single_loc_move(Location::Reg(dst_r), loc, PReg::R11, remat_syms, out);
            }
            let ret_live = ret.is_some_and(|r| match r {
                Reg::Phys(_) => true,
                Reg::Virt(v) => read_count.get(v.0 as usize).copied().unwrap_or(1) > 0,
            });
            let ret2_live = ret2.is_some_and(|r| match r {
                Reg::Phys(_) => true,
                Reg::Virt(v) => read_count.get(v.0 as usize).copied().unwrap_or(1) > 0,
            });
            out.push(MInst::CallIndirect {
                target: Reg::Phys(PReg::R10),
                args: phys_args,
                ret: ret_live.then_some(Reg::Phys(PReg::Rax)),
                ret2: ret2_live.then_some(Reg::Phys(PReg::Rdx)),
            });
            if stack_alloc > 0 {
                out.push(MInst::AluRI {
                    op: AluOp::Add,
                    dst: Reg::Phys(PReg::Rsp),
                    lhs: Reg::Phys(PReg::Rsp),
                    imm: stack_alloc,
                    is_32: false,
                });
            }
            emit_call_ret_moves(ret, ret_live, ret2, ret2_live, locs, out);
        }
        MInst::ParallelCopy(pairs) => {
            // Unified cycle-safe parallel move sequencer over ALL `Location`s (`Reg`, `Spill`, `Remat`)!
            // Guarantees sound lowering even for swap cycles involving spilled VRegs, while
            // emitting direct 1-instruction `Load`/`Store`/`MovImm` without `%r11` trampolines.
            let mut moves: Vec<(Location, Location)> = Vec::with_capacity(pairs.len());
            for (dst, src) in pairs {
                let dloc = match dst {
                    Reg::Phys(p) => Location::Reg(p),
                    Reg::Virt(v) => locs[v.0 as usize],
                };
                if matches!(
                dloc,
                Location::Remat(_) | Location::RematSym(_) | Location::RematSlot(_)
            ) {
                    continue;
                }
                let sloc = match src {
                    Reg::Phys(p) => Location::Reg(p),
                    Reg::Virt(v) => locs[v.0 as usize],
                };
                if dloc != sloc {
                    moves.push((dloc, sloc));
                }
            }
            emit_parallel_loc_moves(&mut moves, remat_syms, out);
        }
        MInst::MulHi {
            dst,
            lhs,
            rhs,
            signed,
        } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let l = resolve_read(lhs, locs, remat_syms, PReg::R11, out);
            let r_scratch = if l == PReg::R11 { PReg::R10 } else { PReg::R11 };
            let r = resolve_read(rhs, locs, remat_syms, r_scratch, out);
            out.push(MInst::MulHi {
                dst: Reg::Phys(d),
                lhs: Reg::Phys(l),
                rhs: Reg::Phys(r),
                signed,
            });
            finish_write(d, spill, out);
        }
        MInst::MulWide {
            dst_lo,
            dst_hi,
            lhs,
            rhs,
            signed,
        } => {
            let (dlo, spill_lo, skip_lo) = dst_reg_and_store(dst_lo, locs, PReg::Rax);
            let hi_scratch = if dlo == PReg::Rdx { PReg::R10 } else { PReg::Rdx };
            let (dhi, spill_hi, skip_hi) = dst_reg_and_store(dst_hi, locs, hi_scratch);
            if skip_lo && skip_hi {
                return;
            }
            let l = resolve_read(lhs, locs, remat_syms, PReg::R11, out);
            let r_scratch = if l == PReg::R11 { PReg::R10 } else { PReg::R11 };
            let r = resolve_read(rhs, locs, remat_syms, r_scratch, out);
            let out_lo = if skip_lo { PReg::Rax } else { dlo };
            let out_hi = if skip_hi { PReg::Rdx } else { dhi };
            out.push(MInst::MulWide {
                dst_lo: Reg::Phys(out_lo),
                dst_hi: Reg::Phys(out_hi),
                lhs: Reg::Phys(l),
                rhs: Reg::Phys(r),
                signed,
            });
            if !skip_lo {
                finish_write(dlo, spill_lo, out);
            }
            if !skip_hi {
                finish_write(dhi, spill_hi, out);
            }
        }
        MInst::BitOp {
            kind,
            bits,
            dst,
            src,
            nonzero,
        } => {
            let s = resolve_read(src, locs, remat_syms, PReg::R11, out);
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if !skip {
                out.push(MInst::BitOp {
                    kind,
                    bits,
                    dst: Reg::Phys(d),
                    src: Reg::Phys(s),
                    nonzero,
                });
                finish_write(d, spill, out);
            }
        }
        MInst::RotateImm {
            dst,
            src,
            imm,
            left,
            bits,
        } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let s = resolve_read(src, locs, remat_syms, PReg::R11, out);
            out.push(MInst::RotateImm {
                dst: Reg::Phys(d),
                src: Reg::Phys(s),
                imm,
                left,
                bits,
            });
            finish_write(d, spill, out);
        }
        MInst::RotateCl {
            dst,
            src,
            cnt,
            left,
            bits,
        } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let s = resolve_read(src, locs, remat_syms, PReg::R11, out);
            let c_scratch = if s == PReg::R11 { PReg::R10 } else { PReg::R11 };
            let c = resolve_read(cnt, locs, remat_syms, c_scratch, out);
            out.push(MInst::RotateCl {
                dst: Reg::Phys(d),
                src: Reg::Phys(s),
                cnt: Reg::Phys(c),
                left,
                bits,
            });
            finish_write(d, spill, out);
        }
        MInst::AluOverflow {
            is_sub,
            signed,
            is_32,
            dst,
            ovf,
            lhs,
            rhs,
        } => {
            let (d, spill_d, skip_d) = dst_reg_and_store(dst, locs, PReg::R11);
            let out_d = if skip_d { PReg::R11 } else { d };
            let o_scratch = if out_d == PReg::R11 { PReg::R10 } else { PReg::R11 };
            let (o, spill_o, skip_o) = dst_reg_and_store(ovf, locs, o_scratch);
            if skip_d && skip_o {
                return;
            }
            let out_o = if skip_o { o_scratch } else { o };
            let l = resolve_read(lhs, locs, remat_syms, PReg::R11, out);
            let r_scratch = if l == PReg::R11 { PReg::R10 } else { PReg::R11 };
            let r = resolve_read(rhs, locs, remat_syms, r_scratch, out);
            out.push(MInst::AluOverflow {
                is_sub,
                signed,
                is_32,
                dst: Reg::Phys(out_d),
                ovf: Reg::Phys(out_o),
                lhs: Reg::Phys(l),
                rhs: Reg::Phys(r),
            });
            if !skip_d {
                finish_write(d, spill_d, out);
            }
            if !skip_o {
                finish_write(o, spill_o, out);
            }
        }
        MInst::ShrdImm { dst, lo, hi, imm } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let l = resolve_read(lo, locs, remat_syms, PReg::R11, out);
            let h_scratch = if l == PReg::R11 { PReg::R10 } else { PReg::R11 };
            let h = resolve_read(hi, locs, remat_syms, h_scratch, out);
            out.push(MInst::ShrdImm {
                dst: Reg::Phys(d),
                lo: Reg::Phys(l),
                hi: Reg::Phys(h),
                imm,
            });
            finish_write(d, spill, out);
        }
        MInst::AddCarry {
            dst_lo,
            carry,
            lhs,
            rhs,
        } => {
            let (dlo, spill_lo, skip_lo) = dst_reg_and_store(dst_lo, locs, PReg::R11);
            let l = resolve_read(lhs, locs, remat_syms, PReg::R11, out);
            let r_scratch = if l == PReg::R11 { PReg::R10 } else { PReg::R11 };
            let r = resolve_read(rhs, locs, remat_syms, r_scratch, out);
            let out_lo = if skip_lo { PReg::R11 } else { dlo };
            if let Some(c_reg) = carry {
                let c_scratch = if out_lo == PReg::R11 {
                    PReg::R10
                } else {
                    PReg::R11
                };
                let (dc, spill_c, skip_c) = dst_reg_and_store(c_reg, locs, c_scratch);
                if skip_lo && skip_c {
                    return;
                }
                out.push(MInst::AddCarry {
                    dst_lo: Reg::Phys(out_lo),
                    carry: if skip_c { None } else { Some(Reg::Phys(dc)) },
                    lhs: Reg::Phys(l),
                    rhs: Reg::Phys(r),
                });
                if !skip_lo {
                    finish_write(dlo, spill_lo, out);
                }
                if !skip_c {
                    finish_write(dc, spill_c, out);
                }
            } else {
                // `carry == None` means flags (`CF`) are consumed by an immediately following `Adc*`!
                // Always emit `addq` even if `dst_lo` is dead so `CF` is set.
                out.push(MInst::AddCarry {
                    dst_lo: Reg::Phys(out_lo),
                    carry: None,
                    lhs: Reg::Phys(l),
                    rhs: Reg::Phys(r),
                });
                if !skip_lo {
                    finish_write(dlo, spill_lo, out);
                }
            }
        }
        MInst::AdcRR { dst, lhs, rhs } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let l = resolve_read(lhs, locs, remat_syms, PReg::R11, out);
            let r_scratch = if l == PReg::R11 { PReg::R10 } else { PReg::R11 };
            let r = resolve_read(rhs, locs, remat_syms, r_scratch, out);
            out.push(MInst::AdcRR {
                dst: Reg::Phys(d),
                lhs: Reg::Phys(l),
                rhs: Reg::Phys(r),
            });
            finish_write(d, spill, out);
        }
        MInst::AdcRI { dst, lhs, imm } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let l = resolve_read(lhs, locs, remat_syms, PReg::R11, out);
            out.push(MInst::AdcRI {
                dst: Reg::Phys(d),
                lhs: Reg::Phys(l),
                imm,
            });
            finish_write(d, spill, out);
        }
        MInst::Bswap { bits, dst, src } => {
            let s = resolve_read(src, locs, remat_syms, PReg::R11, out);
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if !skip {
                out.push(MInst::Bswap {
                    bits,
                    dst: Reg::Phys(d),
                    src: Reg::Phys(s),
                });
                finish_write(d, spill, out);
            }
        }
        MInst::MovToXmm { xmm, src, is_f32 } => {
            let s = resolve_read(src, locs, remat_syms, PReg::R11, out);
            out.push(MInst::MovToXmm {
                xmm,
                src: Reg::Phys(s),
                is_f32,
            });
        }
        MInst::MovHiToXmm { xmm, src } => {
            let s = resolve_read(src, locs, remat_syms, PReg::R11, out);
            out.push(MInst::MovHiToXmm {
                xmm,
                src: Reg::Phys(s),
            });
        }
        MInst::MovFromXmm { dst, xmm, is_f32 } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if !skip {
                out.push(MInst::MovFromXmm {
                    dst: Reg::Phys(d),
                    xmm,
                    is_f32,
                });
                finish_write(d, spill, out);
            }
        }
        MInst::MovHiFromXmm { dst, xmm } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if !skip {
                out.push(MInst::MovHiFromXmm {
                    dst: Reg::Phys(d),
                    xmm,
                });
                finish_write(d, spill, out);
            }
        }
        MInst::LoadXmm128 { xmm, mem } => {
            let m = resolve_mem(mem, locs, remat_syms, out);
            out.push(MInst::LoadXmm128 { xmm, mem: m });
        }
        MInst::StoreXmm128 { mem, xmm } => {
            let m = resolve_mem(mem, locs, remat_syms, out);
            out.push(MInst::StoreXmm128 { mem: m, xmm });
        }
        MInst::BroadcastVec256 { dst, src } => {
            let s = resolve_read(src, locs, remat_syms, PReg::R11, out);
            out.push(MInst::BroadcastVec256 {
                dst,
                src: Reg::Phys(s),
            });
        }
        MInst::LoadVecWide { reg, mem, is_512 } => {
            let m = resolve_mem(mem, locs, remat_syms, out);
            out.push(MInst::LoadVecWide {
                reg,
                mem: m,
                is_512,
            });
        }
        MInst::StoreVecWide { mem, reg, is_512 } => {
            let m = resolve_mem(mem, locs, remat_syms, out);
            out.push(MInst::StoreVecWide {
                mem: m,
                reg,
                is_512,
            });
        }
        MInst::MovVecWide { dst, src, is_512 } => {
            out.push(MInst::MovVecWide { dst, src, is_512 });
        }
        MInst::VZeroUpper => {
            out.push(MInst::VZeroUpper);
        }
        MInst::SimdWideXmm {
            op,
            dst,
            lhs,
            rhs,
            rhs_mem,
            is_512,
            bitmask_dst,
        } => {
            let new_mem = rhs_mem.map(|m| resolve_mem(m, locs, remat_syms, out));
            if let Some(b_dst) = bitmask_dst {
                let (d, spill, skip) = dst_reg_and_store(b_dst, locs, PReg::R11);
                if !skip {
                    out.push(MInst::SimdWideXmm {
                        op,
                        dst,
                        lhs,
                        rhs,
                        rhs_mem: new_mem,
                        is_512,
                        bitmask_dst: Some(Reg::Phys(d)),
                    });
                    finish_write(d, spill, out);
                }
            } else {
                out.push(MInst::SimdWideXmm {
                    op,
                    dst,
                    lhs,
                    rhs,
                    rhs_mem: new_mem,
                    is_512,
                    bitmask_dst: None,
                });
            }
        }
        MInst::FloatCmpXmm {
            op,
            is_f32,
            dst,
            lhs,
            rhs,
        } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if !skip {
                out.push(MInst::FloatCmpXmm {
                    op,
                    is_f32,
                    dst: Reg::Phys(d),
                    lhs,
                    rhs,
                });
                finish_write(d, spill, out);
            }
        }
        MInst::FloatCastXmm {
            kind,
            src_bits,
            src_signed,
            dst_bits,
            dst_signed,
            dst,
            src,
        } => {
            let s = resolve_read(src, locs, remat_syms, PReg::R11, out);
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if !skip {
                out.push(MInst::FloatCastXmm {
                    kind,
                    src_bits,
                    src_signed,
                    dst_bits,
                    dst_signed,
                    dst: Reg::Phys(d),
                    src: Reg::Phys(s),
                });
                finish_write(d, spill, out);
            }
        }
        MInst::Simd128Xmm {
            op,
            dst,
            rhs,
            bitmask_dst,
        } => {
            if let Some(bdst) = bitmask_dst {
                let (d, spill, skip) = dst_reg_and_store(bdst, locs, PReg::R11);
                if !skip {
                    out.push(MInst::Simd128Xmm {
                        op,
                        dst,
                        rhs,
                        bitmask_dst: Some(Reg::Phys(d)),
                    });
                    finish_write(d, spill, out);
                }
            } else {
                out.push(MInst::Simd128Xmm {
                    op,
                    dst,
                    rhs,
                    bitmask_dst: None,
                });
            }
        }
        MInst::InlineAsm {
            code,
            inputs,
            outputs,
            clobbers,
            relocs,
            align,
        } => {
            let mut reg_moves = Vec::new();
            let mut late_loads: Vec<(PReg, Location)> = Vec::new();
            let mut phys_inputs = Vec::with_capacity(inputs.len());
            for (pr, src) in inputs {
                match src {
                    Reg::Phys(p) => reg_moves.push((pr, p)),
                    Reg::Virt(v) => match locs[v.0 as usize] {
                        Location::Reg(p) => reg_moves.push((pr, p)),
                        other => late_loads.push((pr, other)),
                    },
                }
                phys_inputs.push((pr, Reg::Phys(pr)));
            }
            emit_parallel_reg_moves(&mut reg_moves, out);
            for (pr, loc) in late_loads {
                emit_single_loc_move(Location::Reg(pr), loc, PReg::R11, remat_syms, out);
            }
            let phys_outputs: Vec<(Reg, PReg)> =
                outputs.iter().map(|&(_, pr)| (Reg::Phys(pr), pr)).collect();
            out.push(MInst::InlineAsm {
                code,
                inputs: phys_inputs,
                outputs: phys_outputs,
                clobbers,
                relocs,
                align,
            });
            for (dst, pr) in outputs {
                let dloc = match dst {
                    Reg::Phys(p) => Location::Reg(p),
                    Reg::Virt(v) => locs[v.0 as usize],
                };
                if dloc != Location::Reg(pr) {
                    emit_single_loc_move(dloc, Location::Reg(pr), PReg::R11, remat_syms, out);
                }
            }
        }
        MInst::JumpTable { idx, tmp, targets } => {
            let ip = resolve_read(idx, locs, remat_syms, PReg::R10, out);
            let tp = match tmp {
                Reg::Phys(p) => p,
                Reg::Virt(v) => match locs[v.0 as usize] {
                    Location::Reg(p) => p,
                    _ => PReg::R10,
                },
            };
            out.push(MInst::JumpTable {
                idx: Reg::Phys(ip),
                tmp: Reg::Phys(tp),
                targets,
            });
        }
        other @ (MInst::Jmp { .. }
        | MInst::Jcc { .. }
        | MInst::Ret { .. }
        | MInst::MFence
        | MInst::MovXmm { .. }
        | MInst::FloatBinOpXmm { .. }
        | MInst::FloatUnaryXmm { .. }
        | MInst::Trap
        | MInst::Nop) => {
            out.push(other);
        }
    }
}

/// Cycle-safe lowering of `(ret <- Rax, ret2 <- Rdx)` after a call:
/// emits spill stores first while `Rax`/`Rdx` are untouched, then executes
/// register-to-register moves via `emit_parallel_reg_moves` so `(Rdx <- Rax, Rax <- Rdx)`
/// swaps cleanly through `R11` without clobbering `Rdx`.
fn emit_call_ret_moves(
    ret: Option<Reg>,
    ret_live: bool,
    ret2: Option<Reg>,
    ret2_live: bool,
    locs: &[Location],
    out: &mut Vec<MInst>,
) {
    let mut reg_moves: Vec<(PReg, PReg)> = Vec::new();
    for (opt_r, live, src_pr) in [
        (ret, ret_live, PReg::Rax),
        (ret2, ret2_live, PReg::Rdx),
    ] {
        if !live {
            continue;
        }
        if let Some(r) = opt_r {
            match r {
                Reg::Virt(v) => match locs[v.0 as usize] {
                    Location::Reg(d) if d != src_pr => reg_moves.push((d, src_pr)),
                    Location::Spill(off) => out.push(MInst::Store {
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), off),
                        src: Reg::Phys(src_pr),
                        bytes: 8,
                    }),
                    _ => {}
                },
                Reg::Phys(d) if d != src_pr => reg_moves.push((d, src_pr)),
                Reg::Phys(_) => {}
            }
        }
    }
    emit_parallel_reg_moves(&mut reg_moves, out);
}

/// Unified cycle-safe parallel move sequencer over `Location`s (`Reg`, `Spill`, `Remat`, `RematSym`, `RematSlot`).
/// Uses reserved `PReg::R10` as temporary for Spill<-Spill/Remat moves when `R11` holds a
/// cycle-breaker value, and `PReg::R11` to break cycles across registers and/or spill slots.
fn emit_parallel_loc_moves(
    moves: &mut Vec<(Location, Location)>,
    remat_syms: &[SymRemat],
    out: &mut Vec<MInst>,
) {
    moves.retain(|&(d, s)| {
        d != s && !matches!(d, Location::Remat(_) | Location::RematSym(_) | Location::RematSlot(_))
    });
    while !moves.is_empty() {
        if let Some(pos) = moves
            .iter()
            .position(|&(d, _)| !moves.iter().any(|&(_, s)| s == d))
        {
            let (d, s) = moves.swap_remove(pos);
            let r11_busy = moves
                .iter()
                .any(|&(_, src)| src == Location::Reg(PReg::R11));
            let tmp = if r11_busy { PReg::R10 } else { PReg::R11 };
            emit_single_loc_move(d, s, tmp, remat_syms, out);
        } else {
            // Break cycle by saving the first move's source into `R11`.
            let (_, s) = moves[0];
            emit_single_loc_move(Location::Reg(PReg::R11), s, PReg::R11, remat_syms, out);
            for (_, src) in moves.iter_mut() {
                if *src == s {
                    *src = Location::Reg(PReg::R11);
                }
            }
        }
    }
}

fn emit_single_loc_move(
    d: Location,
    s: Location,
    tmp: PReg,
    remat_syms: &[SymRemat],
    out: &mut Vec<MInst>,
) {
    match (d, s) {
        (Location::Reg(dp), Location::Reg(sp)) if dp != sp => {
            out.push(MInst::Mov {
                dst: Reg::Phys(dp),
                src: Reg::Phys(sp),
            });
        }
        (Location::Reg(dp), Location::Remat(imm)) => {
            out.push(MInst::MovImm {
                dst: Reg::Phys(dp),
                imm,
            });
        }
        (Location::Reg(dp), Location::RematSym(sidx)) => {
            let sym = &remat_syms[sidx as usize];
            out.push(MInst::LeaSymbol {
                dst: Reg::Phys(dp),
                symbol: sym.symbol.clone(),
                addend: sym.addend,
                is_tls: sym.is_tls,
            });
        }
        (Location::Reg(dp), Location::RematSlot(off)) => {
            out.push(MInst::Lea {
                dst: Reg::Phys(dp),
                mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), off),
            });
        }
        (Location::Reg(dp), Location::Spill(off)) => {
            out.push(MInst::Load {
                dst: Reg::Phys(dp),
                mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), off),
                bytes: 8,
            });
        }
        (Location::Spill(off), Location::Reg(sp)) => {
            out.push(MInst::Store {
                mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), off),
                src: Reg::Phys(sp),
                bytes: 8,
            });
        }
        (Location::Spill(doff), Location::Remat(imm)) => {
            if let Ok(i32_val) = i32::try_from(imm) {
                out.push(MInst::StoreImm {
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), doff),
                    imm: i32_val,
                    bytes: 8,
                });
            } else {
                out.push(MInst::MovImm {
                    dst: Reg::Phys(tmp),
                    imm,
                });
                out.push(MInst::Store {
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), doff),
                    src: Reg::Phys(tmp),
                    bytes: 8,
                });
            }
        }
        (Location::Spill(doff), Location::RematSym(sidx)) => {
            let sym = &remat_syms[sidx as usize];
            out.push(MInst::LeaSymbol {
                dst: Reg::Phys(tmp),
                symbol: sym.symbol.clone(),
                addend: sym.addend,
                is_tls: sym.is_tls,
            });
            out.push(MInst::Store {
                mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), doff),
                src: Reg::Phys(tmp),
                bytes: 8,
            });
        }
        (Location::Spill(doff), Location::RematSlot(soff)) => {
            out.push(MInst::Lea {
                dst: Reg::Phys(tmp),
                mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), soff),
            });
            out.push(MInst::Store {
                mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), doff),
                src: Reg::Phys(tmp),
                bytes: 8,
            });
        }
        (Location::Spill(doff), Location::Spill(soff)) if doff != soff => {
            out.push(MInst::Load {
                dst: Reg::Phys(tmp),
                mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), soff),
                bytes: 8,
            });
            out.push(MInst::Store {
                mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), doff),
                src: Reg::Phys(tmp),
                bytes: 8,
            });
        }
        _ => {}
    }
}

/// Cycle-safe parallel register move sequencer using reserved scratch `PReg::R11`.
fn emit_parallel_reg_moves(moves: &mut Vec<(PReg, PReg)>, out: &mut Vec<MInst>) {
    moves.retain(|&(d, s)| d != s);
    while !moves.is_empty() {
        // Find a move whose destination is not read as a source by any other pending move.
        if let Some(pos) = moves
            .iter()
            .position(|&(d, _)| !moves.iter().any(|&(_, s)| s == d))
        {
            let (d, s) = moves.swap_remove(pos);
            out.push(MInst::Mov {
                dst: Reg::Phys(d),
                src: Reg::Phys(s),
            });
        } else {
            // Break cycle by saving the first destination's source into `R11`.
            let (d, s) = moves[0];
            out.push(MInst::Mov {
                dst: Reg::Phys(PReg::R11),
                src: Reg::Phys(s),
            });
            for (_, src) in moves.iter_mut() {
                if *src == s {
                    *src = PReg::R11;
                }
            }
            let _ = d;
        }
    }
}

/// In-place loop-backedge `ParallelCopy` coalescing before linear scan!
/// When a single-use, single-def virtual register `src_v` is computed right before a block's
/// `ParallelCopy` `(dst_v <- src_v)` (e.g. `v_new = Sub(v_size, half); ParallelCopy(v_size <- v_new)`),
/// and `dst_v` is not read or written between `def_idx` and `pc_idx` nor read by any other pair in
/// the `ParallelCopy`, rewrite `def_idx` in place to define `dst_v` directly!
/// Turns 9-byte `mov tmp, acc; sub tmp, x; mov acc, tmp` loops into 3-byte `sub acc, x`!
fn coalesce_block_parallel_copies(mfunc: &mut MFunc) {
    let n_vregs = mfunc.vreg_count as usize;
    if n_vregs == 0 {
        return;
    }
    let mut def_count = vec![0u32; n_vregs];
    let mut read_count = vec![0u32; n_vregs];
    for blk in &mfunc.blocks {
        for inst in &blk.insts {
            for_each_def_vreg(inst, |v| {
                if (v.0 as usize) < n_vregs {
                    def_count[v.0 as usize] = def_count[v.0 as usize].saturating_add(1);
                }
            });
            for_each_use_vreg(inst, |v| {
                if (v.0 as usize) < n_vregs {
                    read_count[v.0 as usize] = read_count[v.0 as usize].saturating_add(1);
                }
            });
        }
    }

    for blk in &mut mfunc.blocks {
        let mut pc_indices: Vec<usize> = Vec::new();
        for (idx, inst) in blk.insts.iter().enumerate() {
            if matches!(inst, MInst::ParallelCopy(_)) {
                pc_indices.push(idx);
            }
        }
        for pc_idx in pc_indices {
            let pairs = match &blk.insts[pc_idx] {
                MInst::ParallelCopy(p) => p.clone(),
                _ => continue,
            };
            let mut keep = vec![true; pairs.len()];
            let mut changed = false;

            for (pi, &(d_reg, s_reg)) in pairs.iter().enumerate() {
                let (Reg::Virt(dst_v), Reg::Virt(src_v)) = (d_reg, s_reg) else {
                    continue;
                };
                if dst_v == src_v
                    || (src_v.0 as usize) >= n_vregs
                    || def_count[src_v.0 as usize] != 1
                    || read_count[src_v.0 as usize] != 1
                {
                    continue;
                }
                // `dst_v` must not be read by ANY surviving pair in this ParallelCopy,
                // and must appear only once as a destination.
                let dst_read_in_pc = pairs
                    .iter()
                    .enumerate()
                    .any(|(j, &(_, s))| keep[j] && s == Reg::Virt(dst_v));
                let dst_written_multi = pairs
                    .iter()
                    .enumerate()
                    .filter(|&(j, &(d, _))| keep[j] && d == Reg::Virt(dst_v))
                    .count()
                    > 1;
                if dst_read_in_pc || dst_written_multi {
                    continue;
                }

                // Scan backward from `pc_idx` for the unique def of `src_v` with no intervening
                // branch or read/write of `dst_v`.
                let mut found_def: Option<usize> = None;
                for idx in (0..pc_idx).rev() {
                    let inst = &blk.insts[idx];
                    if matches!(
                        inst,
                        MInst::Jmp { .. }
                            | MInst::Jcc { .. }
                            | MInst::Ret { .. }
                            | MInst::TailCallDirect { .. }
                            | MInst::Trap
                    ) {
                        break;
                    }
                    let mut defs_src = false;
                    for_each_def_vreg(inst, |v| {
                        if v == src_v {
                            defs_src = true;
                        }
                    });
                    if defs_src {
                        found_def = Some(idx);
                        break;
                    }
                    let mut touches_dst = false;
                    for_each_use_vreg(inst, |v| {
                        if v == dst_v {
                            touches_dst = true;
                        }
                    });
                    for_each_def_vreg(inst, |v| {
                        if v == dst_v {
                            touches_dst = true;
                        }
                    });
                    if touches_dst {
                        break;
                    }
                }

                let Some(def_idx) = found_def else {
                    continue;
                };
                let can_rewrite = match &blk.insts[def_idx] {
                    MInst::CMov { src, .. } => *src != Reg::Virt(dst_v),
                    MInst::AluRR { op, lhs, rhs, .. } => {
                        let non_comm = matches!(
                            op,
                            crate::isel::AluOp::Sub
                                | crate::isel::AluOp::Shl
                                | crate::isel::AluOp::Shr
                                | crate::isel::AluOp::Sar
                        );
                        !(non_comm && *rhs == Reg::Virt(dst_v) && *lhs != Reg::Virt(dst_v))
                    }
                    MInst::AluRI { .. }
                    | MInst::UnaryNeg { .. }
                    | MInst::UnaryNot { .. }
                    | MInst::Lea { .. }
                    | MInst::Load { .. }
                    | MInst::Mov { .. }
                    | MInst::Mov32 { .. }
                    | MInst::MovImm { .. }
                    | MInst::SetCc { .. }
                    | MInst::LeaSymbol { .. }
                    | MInst::SlotAddr { .. } => true,
                    _ => false,
                };
                if !can_rewrite {
                    continue;
                }

                match &mut blk.insts[def_idx] {
                    MInst::CMov { dst, .. }
                    | MInst::AluRR { dst, .. }
                    | MInst::AluRI { dst, .. }
                    | MInst::UnaryNeg { dst, .. }
                    | MInst::UnaryNot { dst, .. }
                    | MInst::Lea { dst, .. }
                    | MInst::Load { dst, .. }
                    | MInst::AtomicLoad { dst, .. }
                    | MInst::Mov { dst, .. }
                    | MInst::Mov32 { dst, .. }
                    | MInst::MovImm { dst, .. }
                    | MInst::SetCc { dst, .. }
                    | MInst::LeaSymbol { dst, .. }
                    | MInst::SlotAddr { dst, .. } => {
                        *dst = Reg::Virt(dst_v);
                    }
                    _ => unreachable!(),
                }
                keep[pi] = false;
                changed = true;
            }

            if changed {
                let new_pairs: Vec<(Reg, Reg)> = pairs
                    .into_iter()
                    .enumerate()
                    .filter_map(|(i, p)| if keep[i] { Some(p) } else { None })
                    .collect();
                if new_pairs.is_empty() {
                    blk.insts[pc_idx] = MInst::Nop;
                } else {
                    blk.insts[pc_idx] = MInst::ParallelCopy(new_pairs);
                }
            }
        }
        blk.insts.retain(|i| !matches!(i, MInst::Nop));
    }
}

fn for_each_use_vreg(inst: &MInst, mut f: impl FnMut(VReg)) {
    let mut visit = |r: Reg| {
        if let Reg::Virt(v) = r {
            f(v);
        }
    };
    match inst {
        MInst::MovImm { .. }
        | MInst::SetCc { .. }
        | MInst::LeaSymbol { .. }
        | MInst::SlotAddr { .. }
        | MInst::MovFromXmm { .. }
        | MInst::MovHiFromXmm { .. }
        | MInst::MovXmm { .. }
        | MInst::FloatBinOpXmm { .. }
        | MInst::FloatCmpXmm { .. }
        | MInst::FloatUnaryXmm { .. }
        | MInst::Simd128Xmm { .. }
        | MInst::Jmp { .. }
        | MInst::Jcc { .. }
        | MInst::Ret { .. }
        | MInst::MFence
        | MInst::Trap
        | MInst::Nop => {}
        MInst::Mov { src, .. }
        | MInst::Mov32 { src, .. }
        | MInst::UnaryNeg { src, .. }
        | MInst::UnaryNot { src, .. }
        | MInst::MovToXmm { src, .. }
        | MInst::MovHiToXmm { src, .. }
        | MInst::FloatCastXmm { src, .. }
        | MInst::BitOp { src, .. }
        | MInst::Bswap { src, .. }
        | MInst::RotateImm { src, .. } => {
            visit(*src);
        }
        MInst::RotateCl { src, cnt, .. } => {
            visit(*src);
            visit(*cnt);
        }
        MInst::AluRR { lhs, rhs, .. }
        | MInst::Div { lhs, rhs, .. }
        | MInst::MulHi { lhs, rhs, .. }
        | MInst::MulWide { lhs, rhs, .. }
        | MInst::AddCarry { lhs, rhs, .. }
        | MInst::AluOverflow { lhs, rhs, .. }
        | MInst::AdcRR { lhs, rhs, .. } => {
            visit(*lhs);
            visit(*rhs);
        }
        MInst::ShrdImm { lo, hi, .. } => {
            visit(*lo);
            visit(*hi);
        }
        MInst::AluRI { lhs, .. } | MInst::AdcRI { lhs, .. } => visit(*lhs),
        MInst::JumpTable { idx, .. } => visit(*idx),
        MInst::CmpRR { lhs, rhs, .. } => {
            visit(*lhs);
            visit(*rhs);
        }
        MInst::CmpRI { lhs, .. } | MInst::TestRI { lhs, .. } => visit(*lhs),
        MInst::CMov { src, fallback, .. } => {
            visit(*src);
            visit(*fallback);
        }
        MInst::Load { mem, .. }
        | MInst::AtomicLoad { mem, .. }
        | MInst::LoadXmm128 { mem, .. }
        | MInst::StoreXmm128 { mem, .. }
        | MInst::LoadVecWide { mem, .. }
        | MInst::StoreVecWide { mem, .. }
        | MInst::Lea { mem, .. }
        | MInst::StoreImm { mem, .. }
        | MInst::CmpMI { mem, .. } => {
            visit(mem.base);
            if let Some((ir, _)) = mem.index {
                visit(ir);
            }
        }
        MInst::CmpRM { reg, mem, .. } => {
            visit(*reg);
            visit(mem.base);
            if let Some((ir, _)) = mem.index {
                visit(ir);
            }
        }
        MInst::AluRM { dst, mem, .. } => {
            visit(*dst);
            visit(mem.base);
            if let Some((ir, _)) = mem.index {
                visit(ir);
            }
        }
        MInst::BroadcastVec256 { src, .. } => {
            visit(*src);
        }
        MInst::Store { mem, src, .. } | MInst::AtomicStore { mem, src, .. } => {
            visit(mem.base);
            if let Some((ir, _)) = mem.index {
                visit(ir);
            }
            visit(*src);
        }
        MInst::CallDirect { args, .. } | MInst::TailCallDirect { args, .. } => {
            for &a in args {
                visit(a);
            }
        }
        MInst::CallIndirect { target, args, .. } => {
            visit(*target);
            for &a in args {
                visit(a);
            }
        }
        MInst::InlineAsm { inputs, .. } => {
            for &(_, s) in inputs {
                visit(s);
            }
        }
        MInst::ParallelCopy(pairs) => {
            for &(_, s) in pairs {
                visit(s);
            }
        }
        MInst::SimdWideXmm { rhs_mem, .. } => {
            if let Some(mem) = rhs_mem {
                visit(mem.base);
                if let Some((ir, _)) = mem.index {
                    visit(ir);
                }
            }
        }
        MInst::MovVecWide { .. } | MInst::VZeroUpper => {}
    }
}

fn for_each_def_vreg(inst: &MInst, mut f: impl FnMut(VReg)) {
    let mut visit = |r: Reg| {
        if let Reg::Virt(v) = r {
            f(v);
        }
    };
    match inst {
        MInst::MovImm { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::LeaSymbol { dst, .. }
        | MInst::SlotAddr { dst, .. }
        | MInst::Mov { dst, .. }
        | MInst::Mov32 { dst, .. }
        | MInst::UnaryNeg { dst, .. }
        | MInst::UnaryNot { dst, .. }
        | MInst::AluRR { dst, .. }
        | MInst::AluRM { dst, .. }
        | MInst::Div { dst, .. }
        | MInst::MulHi { dst, .. }
        | MInst::BitOp { dst, .. }
        | MInst::Bswap { dst, .. }
        | MInst::RotateImm { dst, .. }
        | MInst::RotateCl { dst, .. }
        | MInst::ShrdImm { dst, .. }
        | MInst::AdcRR { dst, .. }
        | MInst::AdcRI { dst, .. }
        | MInst::AluRI { dst, .. }
        | MInst::CMov { dst, .. }
        | MInst::Load { dst, .. }
        | MInst::AtomicLoad { dst, .. }
        | MInst::Lea { dst, .. }
        | MInst::MovFromXmm { dst, .. }
        | MInst::MovHiFromXmm { dst, .. }
        | MInst::FloatCmpXmm { dst, .. }
        | MInst::FloatCastXmm { dst, .. } => visit(*dst),
        MInst::JumpTable { tmp, .. } => visit(*tmp),
        MInst::MulWide { dst_lo, dst_hi, .. } => {
            visit(*dst_lo);
            visit(*dst_hi);
        }
        MInst::AddCarry { dst_lo, carry, .. } => {
            visit(*dst_lo);
            if let Some(c) = carry {
                visit(*c);
            }
        }
        MInst::AluOverflow { dst, ovf, .. } => {
            visit(*dst);
            visit(*ovf);
        }
        MInst::Simd128Xmm { bitmask_dst, .. }
        | MInst::SimdWideXmm { bitmask_dst, .. } => {
            if let Some(d) = bitmask_dst {
                visit(*d);
            }
        }
        MInst::CallDirect { ret, ret2, .. } => {
            if let Some(r) = ret {
                visit(*r);
            }
            if let Some(r2) = ret2 {
                visit(*r2);
            }
        }
        MInst::CallIndirect { ret, ret2, .. } => {
            if let Some(r) = ret {
                visit(*r);
            }
            if let Some(r2) = ret2 {
                visit(*r2);
            }
        }
        MInst::InlineAsm { outputs, .. } => {
            for &(d, _) in outputs {
                visit(d);
            }
        }
        MInst::ParallelCopy(pairs) => {
            for &(d, _) in pairs {
                visit(d);
            }
        }
        MInst::CmpRR { .. }
        | MInst::CmpRI { .. }
        | MInst::TestRI { .. }
        | MInst::CmpRM { .. }
        | MInst::CmpMI { .. }
        | MInst::Store { .. }
        | MInst::AtomicStore { .. }
        | MInst::StoreImm { .. }
        | MInst::TailCallDirect { .. }
        | MInst::Jmp { .. }
        | MInst::Jcc { .. }
        | MInst::Ret { .. }
        | MInst::MFence
        | MInst::MovToXmm { .. }
        | MInst::MovHiToXmm { .. }
        | MInst::MovXmm { .. }
        | MInst::LoadXmm128 { .. }
        | MInst::StoreXmm128 { .. }
        | MInst::LoadVecWide { .. }
        | MInst::BroadcastVec256 { .. }
        | MInst::StoreVecWide { .. }
        | MInst::MovVecWide { .. }
        | MInst::VZeroUpper
        | MInst::FloatBinOpXmm { .. }
        | MInst::FloatUnaryXmm { .. }
        | MInst::Trap
        | MInst::Nop => {}
    }
}
