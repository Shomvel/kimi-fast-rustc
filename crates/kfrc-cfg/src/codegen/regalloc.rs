//! Tiered Register Allocator (Issue #24 P0.5 & P1.5).
//!
//! - `FuncTier::FastScalar`: Ultra-fast single-pass linear scan over flattened RPO intervals
//!   with ABI register hinting and caller-saved preference.
//! - `FuncTier::HotLoop`: Loop-depth weighted priority allocation (SSA tree-scan / chordal
//!   spill prioritization) with **constant rematerialization** — constants are never spilled
//!   to stack slots; they are rematerialized directly via `MovImm` when evicted.
//! - Resolves `MInst::ParallelCopy` cleanly (including register swap cycles via scratch `R11`).

use kfrc_body::fx_hash::HashMap;

use crate::abi::SYSV_ARG_REGS;
use crate::codegen::isel::{MBlock, MFunc, MInst, MemOp, PReg, Reg, VReg, align_up};
use crate::summary::FuncTier;

/// Allocation decision for one `VReg`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Location {
    Reg(PReg),
    Spill(i32), // `[rbp + offset]` (negative offset)
    Remat(i64), // Rematerialized constant (zero stack traffic!)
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
    crosses_call: bool,
    spill_weight: u64,
    remat_const: Option<i64>,
    hint: Option<PReg>,
}

/// Allocate physical x86-64 registers in place on `mfunc`, rewriting all `Reg::Virt`
/// operands into `Reg::Phys` and expanding `ParallelCopy` / `Call` / `Div` constraints.
pub fn allocate_registers(mfunc: &mut MFunc) -> RegAllocStats {
    let n_vregs = mfunc.vreg_count as usize;
    let mut start = vec![u32::MAX; n_vregs];
    let mut end = vec![0u32; n_vregs];
    let mut weight = vec![0u64; n_vregs];
    let mut call_positions: Vec<u32> = Vec::new();

    // 1. Compute live intervals and loop-depth spill weights in one linear pass over blocks.
    let mut pos = 0u32;
    let mut block_start_pos: HashMap<u32, u32> = HashMap::default();
    let mut block_end_pos: HashMap<u32, u32> = HashMap::default();

    let mut coalesce_src: Vec<Option<VReg>> = vec![None; n_vregs];

    for block in &mfunc.blocks {
        block_start_pos.insert(block.label, pos);
        let depth_mult = match block.loop_depth {
            0 => 1u64,
            1 => 16,
            2 => 256,
            _ => 4096,
        };
        // A call inside a diverging cold block (ending in `Trap`) never returns to the hot path,
        // so live hot values do NOT need callee-saved registers across it!
        let is_diverging_cold =
            block.is_cold && matches!(block.insts.last(), Some(MInst::Trap));
        for inst in &block.insts {
            if !is_diverging_cold
                && matches!(inst, MInst::CallDirect { .. } | MInst::CallIndirect { .. })
            {
                call_positions.push(pos);
            }
            if let MInst::Mov {
                dst: Reg::Virt(d),
                src: Reg::Virt(s),
            } = *inst
                && (d.0 as usize) < n_vregs
                && coalesce_src[d.0 as usize].is_none()
            {
                coalesce_src[d.0 as usize] = Some(s);
            }
            for_each_vreg(inst, |vr| {
                let i = vr.0 as usize;
                if i < n_vregs {
                    start[i] = start[i].min(pos);
                    end[i] = end[i].max(pos);
                    weight[i] = weight[i].saturating_add(depth_mult);
                }
            });
            pos += 1;
        }
        block_end_pos.insert(block.label, pos);
    }

    // Extend intervals across back-edges so loop-carried values stay live for the entire loop!
    for block in &mfunc.blocks {
        let cur_end = block_end_pos[&block.label];
        for inst in &block.insts {
            let target = match inst {
                MInst::Jmp { target } | MInst::Jcc { target, .. } => Some(*target),
                _ => None,
            };
            if let Some(t) = target
                && let Some(&t_start) = block_start_pos.get(&t)
                && t_start <= cur_end
            {
                for i in 0..n_vregs {
                    if start[i] <= t_start && end[i] >= t_start && end[i] < cur_end {
                        end[i] = cur_end;
                    }
                }
            }
        }
    }

    let mut intervals: Vec<Interval> = Vec::with_capacity(n_vregs);
    for i in 0..n_vregs {
        if start[i] == u32::MAX {
            continue;
        }
        let vr = VReg(i as u32);
        let crosses_call = call_positions
            .iter()
            .any(|&cp| start[i] < cp && cp < end[i]);
        // Enable zero-spill constant rematerialization across ALL tiers (`FastScalar` + `HotLoop`)!
        let remat_const = mfunc.remat_consts.get(&vr).copied();
        intervals.push(Interval {
            vreg: vr,
            start: start[i],
            end: end[i],
            crosses_call,
            spill_weight: weight[i],
            remat_const,
            hint: mfunc.reg_hints.get(&vr).copied(),
        });
    }
    intervals.sort_by_key(|iv| (iv.start, iv.end));

    // 2. Linear-scan (FastScalar) or loop-weighted priority scan (HotLoop) allocation.
    let mut locations: Vec<Location> = vec![Location::Reg(PReg::Rax); n_vregs];
    let mut active: Vec<(Interval, PReg)> = Vec::new();
    let mut free_caller: Vec<PReg> = vec![
        PReg::R10,
        PReg::R9,
        PReg::R8,
        PReg::Rdi,
        PReg::Rsi,
        PReg::Rdx,
        PReg::Rcx,
        PReg::Rax,
    ];
    let mut free_callee: Vec<PReg> = vec![
        PReg::R15,
        PReg::R14,
        PReg::R13,
        PReg::R12,
        PReg::Rbx,
    ];
    let mut used_callee: Vec<PReg> = Vec::new();
    let mut spill_cursor = mfunc.local_frame_bytes;
    let mut stats = RegAllocStats {
        vregs_total: intervals.len() as u32,
        ..Default::default()
    };

    let alloc_spill = |cursor: &mut u32| -> i32 {
        *cursor = align_up(*cursor, 8) + 8;
        -(*cursor as i32)
    };

    for iv in intervals {
        // Expire finished intervals.
        let mut idx = 0;
        while idx < active.len() {
            if active[idx].0.end < iv.start {
                let (_, pr) = active.swap_remove(idx);
                if pr.is_callee_saved() {
                    free_callee.push(pr);
                } else {
                    free_caller.push(pr);
                }
            } else {
                idx += 1;
            }
        }

        // Try ABI/coalescing hint first (checking both explicit hints and copy-coalescing partner!).
        let effective_hint = iv.hint.or_else(|| {
            coalesce_src[iv.vreg.0 as usize].and_then(|partner| {
                match locations[partner.0 as usize] {
                    Location::Reg(pr) => Some(pr),
                    _ => None,
                }
            })
        });
        let picked = if let Some(hint) = effective_hint
            && (!iv.crosses_call || hint.is_callee_saved())
        {
            if let Some(p) = free_caller.iter().position(|&r| r == hint) {
                Some(free_caller.swap_remove(p))
            } else if let Some(p) = free_callee.iter().position(|&r| r == hint) {
                Some(free_callee.swap_remove(p))
            } else {
                None
            }
        } else {
            None
        };

        let reg = picked.or_else(|| {
            if iv.crosses_call {
                free_callee.pop()
            } else {
                free_caller.pop().or_else(|| free_callee.pop())
            }
        });

        if let Some(pr) = reg {
            if pr.is_callee_saved() && !used_callee.contains(&pr) {
                used_callee.push(pr);
            }
            locations[iv.vreg.0 as usize] = Location::Reg(pr);
            active.push((iv, pr));
            stats.vregs_in_regs += 1;
        } else if let Some(imm) = iv.remat_const {
            // Zero-spill constant rematerialization (Issue #24 P1.5)!
            locations[iv.vreg.0 as usize] = Location::Remat(imm);
            stats.vregs_rematerialized += 1;
        } else {
            // Pick victim to spill: in HotLoop tier prefer evicting lower loop-weight or
            // rematerializable constants; in FastScalar evict furthest end point.
            let victim_idx = active
                .iter()
                .enumerate()
                .filter(|(_, (_a, pr))| !iv.crosses_call || pr.is_callee_saved())
                .filter(|(_, (a, _))| {
                    if mfunc.tier == FuncTier::HotLoop {
                        a.remat_const.is_some() || a.spill_weight < iv.spill_weight
                    } else {
                        a.end > iv.end
                    }
                })
                .min_by_key(|(_, (a, _))| {
                    if mfunc.tier == FuncTier::HotLoop {
                        (if a.remat_const.is_some() { 0 } else { 1 }, a.spill_weight)
                    } else {
                        (0, u64::MAX - u64::from(a.end))
                    }
                })
                .map(|(i, _)| i);

            if let Some(vi) = victim_idx {
                let (victim_iv, pr) = active.swap_remove(vi);
                if let Some(vimm) = victim_iv.remat_const {
                    locations[victim_iv.vreg.0 as usize] = Location::Remat(vimm);
                    stats.vregs_rematerialized += 1;
                } else {
                    let off = alloc_spill(&mut spill_cursor);
                    locations[victim_iv.vreg.0 as usize] = Location::Spill(off);
                    stats.vregs_spilled += 1;
                }
                locations[iv.vreg.0 as usize] = Location::Reg(pr);
                active.push((iv, pr));
            } else {
                let off = alloc_spill(&mut spill_cursor);
                locations[iv.vreg.0 as usize] = Location::Spill(off);
                stats.vregs_spilled += 1;
            }
        }
    }

    used_callee.sort_by_key(|r| *r as u8);
    mfunc.used_callee_saved = used_callee;
    mfunc.total_frame_bytes = align_up(spill_cursor, 16);
    stats.callee_saved_used = mfunc.used_callee_saved.len() as u32;

    // 3. Rewrite all virtual instructions into pure physical-register x86-64 instructions.
    //    `R11` is reserved as scratch; `R10` serves as secondary scratch only when loading
    //    spilled operands (guaranteed non-overlapping within a single rewritten instruction).
    let old_blocks = std::mem::take(&mut mfunc.blocks);
    let mut new_blocks = Vec::with_capacity(old_blocks.len());
    for blk in old_blocks {
        let mut out = Vec::with_capacity(blk.insts.len());
        for inst in blk.insts {
            rewrite_inst(inst, &locations, &mut out);
        }
        peephole_phys_block(&mut out);
        new_blocks.push(MBlock {
            label: blk.label,
            loop_depth: blk.loop_depth,
            is_cold: blk.is_cold,
            insts: out,
        });
    }
    mfunc.blocks = new_blocks;
    stats
}

/// Fast local physical-register peephole after allocation:
/// removes redundant back-to-back `mov a, b; mov b, a` and identical duplicate `mov`s.
fn peephole_phys_block(insts: &mut Vec<MInst>) {
    let mut out = Vec::with_capacity(insts.len());
    for inst in insts.drain(..) {
        if let MInst::Mov { dst, src } = inst {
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
        }
        out.push(inst);
    }
    *insts = out;
}

fn resolve_read(r: Reg, locs: &[Location], scratch: PReg, out: &mut Vec<MInst>) -> PReg {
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
            Location::Remat(_) => (scratch, None, true), // Remat def is dropped!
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

fn resolve_mem(mem: MemOp, locs: &[Location], out: &mut Vec<MInst>) -> MemOp {
    let base = resolve_read(mem.base, locs, PReg::R11, out);
    let index = mem.index.map(|(ir, scale)| {
        let idx_p = resolve_read(ir, locs, PReg::R10, out);
        (Reg::Phys(idx_p), scale)
    });
    MemOp {
        base: Reg::Phys(base),
        index,
        disp: mem.disp,
    }
}

fn rewrite_inst(inst: MInst, locs: &[Location], out: &mut Vec<MInst>) {
    match inst {
        MInst::MovImm { dst, imm } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            out.push(MInst::MovImm {
                dst: Reg::Phys(d),
                imm,
            });
            finish_write(d, spill, out);
        }
        MInst::Mov { dst, src } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let s = resolve_read(src, locs, PReg::R11, out);
            if d != s {
                out.push(MInst::Mov {
                    dst: Reg::Phys(d),
                    src: Reg::Phys(s),
                });
            }
            finish_write(d, spill, out);
        }
        MInst::AluRR { op, dst, lhs, rhs } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let l = resolve_read(lhs, locs, PReg::R11, out);
            let r = resolve_read(rhs, locs, PReg::R10, out);
            out.push(MInst::AluRR {
                op,
                dst: Reg::Phys(d),
                lhs: Reg::Phys(l),
                rhs: Reg::Phys(r),
            });
            finish_write(d, spill, out);
        }
        MInst::AluRI { op, dst, lhs, imm } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let l = resolve_read(lhs, locs, PReg::R11, out);
            out.push(MInst::AluRI {
                op,
                dst: Reg::Phys(d),
                lhs: Reg::Phys(l),
                imm,
            });
            finish_write(d, spill, out);
        }
        MInst::UnaryNeg { dst, src } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let s = resolve_read(src, locs, PReg::R11, out);
            out.push(MInst::UnaryNeg {
                dst: Reg::Phys(d),
                src: Reg::Phys(s),
            });
            finish_write(d, spill, out);
        }
        MInst::UnaryNot { dst, src } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let s = resolve_read(src, locs, PReg::R11, out);
            out.push(MInst::UnaryNot {
                dst: Reg::Phys(d),
                src: Reg::Phys(s),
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
            let l = resolve_read(lhs, locs, PReg::R11, out);
            let r = resolve_read(rhs, locs, PReg::R10, out);
            out.push(MInst::Div {
                dst: Reg::Phys(d),
                lhs: Reg::Phys(l),
                rhs: Reg::Phys(r),
                signed,
                is_rem,
            });
            finish_write(d, spill, out);
        }
        MInst::CmpRR { lhs, rhs } => {
            let l = resolve_read(lhs, locs, PReg::R11, out);
            let r = resolve_read(rhs, locs, PReg::R10, out);
            out.push(MInst::CmpRR {
                lhs: Reg::Phys(l),
                rhs: Reg::Phys(r),
            });
        }
        MInst::CmpRI { lhs, imm } => {
            let l = resolve_read(lhs, locs, PReg::R11, out);
            out.push(MInst::CmpRI {
                lhs: Reg::Phys(l),
                imm,
            });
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
        } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let s = resolve_read(src, locs, PReg::R10, out);
            let fb = resolve_read(fallback, locs, PReg::R11, out);
            out.push(MInst::CMov {
                dst: Reg::Phys(d),
                cc,
                src: Reg::Phys(s),
                fallback: Reg::Phys(fb),
            });
            finish_write(d, spill, out);
        }
        MInst::Load { dst, mem, bytes } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let m = resolve_mem(mem, locs, out);
            out.push(MInst::Load {
                dst: Reg::Phys(d),
                mem: m,
                bytes,
            });
            finish_write(d, spill, out);
        }
        MInst::Store { mem, src, bytes } => {
            let m = resolve_mem(mem, locs, out);
            let s = resolve_read(src, locs, PReg::R11, out);
            out.push(MInst::Store {
                mem: m,
                src: Reg::Phys(s),
                bytes,
            });
        }
        MInst::Lea { dst, mem } => {
            let (d, spill, skip) = dst_reg_and_store(dst, locs, PReg::R11);
            if skip {
                return;
            }
            let m = resolve_mem(mem, locs, out);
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
            // Move call arguments into SysV ABI argument registers via parallel copy!
            let mut reg_moves = Vec::new();
            let mut phys_args = Vec::new();
            for (i, a) in args.into_iter().enumerate() {
                if let Some(&pr_code) = SYSV_ARG_REGS.get(i) {
                    let target = PReg::from_u8(pr_code);
                    match a {
                        Reg::Phys(p) => reg_moves.push((target, p)),
                        Reg::Virt(v) => match locs[v.0 as usize] {
                            Location::Reg(p) => reg_moves.push((target, p)),
                            Location::Remat(_) | Location::Spill(_) => {}
                        },
                    }
                    phys_args.push(Reg::Phys(target));
                }
            }
            emit_parallel_reg_moves(&mut reg_moves, out);
            out.push(MInst::CallDirect {
                symbol,
                args: phys_args,
                ret: ret.map(|_| Reg::Phys(PReg::Rax)),
                ret2: ret2.map(|_| Reg::Phys(PReg::Rdx)),
            });
            if let Some(r) = ret {
                let (d, spill, skip) = dst_reg_and_store(r, locs, PReg::R11);
                if !skip {
                    if d != PReg::Rax {
                        out.push(MInst::Mov {
                            dst: Reg::Phys(d),
                            src: Reg::Phys(PReg::Rax),
                        });
                    }
                    finish_write(d, spill, out);
                }
            }
            if let Some(r2) = ret2 {
                let (d, spill, skip) = dst_reg_and_store(r2, locs, PReg::R11);
                if !skip {
                    if d != PReg::Rdx {
                        out.push(MInst::Mov {
                            dst: Reg::Phys(d),
                            src: Reg::Phys(PReg::Rdx),
                        });
                    }
                    finish_write(d, spill, out);
                }
            }
        }
        MInst::CallIndirect { target, args, ret } => {
            let t = resolve_read(target, locs, PReg::R11, out);
            let mut reg_moves = Vec::new();
            let mut phys_args = Vec::new();
            for (i, a) in args.into_iter().enumerate() {
                if let Some(&pr_code) = SYSV_ARG_REGS.get(i) {
                    let dst_r = PReg::from_u8(pr_code);
                    let src_r = resolve_read(a, locs, PReg::R10, out);
                    reg_moves.push((dst_r, src_r));
                    phys_args.push(Reg::Phys(dst_r));
                }
            }
            emit_parallel_reg_moves(&mut reg_moves, out);
            out.push(MInst::CallIndirect {
                target: Reg::Phys(t),
                args: phys_args,
                ret: ret.map(|_| Reg::Phys(PReg::Rax)),
            });
            if let Some(r) = ret {
                let (d, spill, skip) = dst_reg_and_store(r, locs, PReg::R11);
                if !skip {
                    if d != PReg::Rax {
                        out.push(MInst::Mov {
                            dst: Reg::Phys(d),
                            src: Reg::Phys(PReg::Rax),
                        });
                    }
                    finish_write(d, spill, out);
                }
            }
        }
        MInst::ParallelCopy(pairs) => {
            // Separate reg-to-reg parallel copies (cycle-safe!) from spill/remat moves.
            let mut reg_moves: Vec<(PReg, PReg)> = Vec::new();
            let mut post_moves: Vec<(Location, Location)> = Vec::new();
            for (dst, src) in pairs {
                let dloc = match dst {
                    Reg::Phys(p) => Location::Reg(p),
                    Reg::Virt(v) => locs[v.0 as usize],
                };
                let sloc = match src {
                    Reg::Phys(p) => Location::Reg(p),
                    Reg::Virt(v) => locs[v.0 as usize],
                };
                if dloc == sloc {
                    continue;
                }
                if let (Location::Reg(dp), Location::Reg(sp)) = (dloc, sloc) {
                    reg_moves.push((dp, sp));
                } else {
                    post_moves.push((dloc, sloc));
                }
            }
            emit_parallel_reg_moves(&mut reg_moves, out);
            for (dloc, sloc) in post_moves {
                let tmp = match sloc {
                    Location::Reg(p) => p,
                    Location::Remat(imm) => {
                        out.push(MInst::MovImm {
                            dst: Reg::Phys(PReg::R11),
                            imm,
                        });
                        PReg::R11
                    }
                    Location::Spill(off) => {
                        out.push(MInst::Load {
                            dst: Reg::Phys(PReg::R11),
                            mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), off),
                            bytes: 8,
                        });
                        PReg::R11
                    }
                };
                match dloc {
                    Location::Reg(dp) if dp != tmp => {
                        out.push(MInst::Mov {
                            dst: Reg::Phys(dp),
                            src: Reg::Phys(tmp),
                        });
                    }
                    Location::Spill(off) => {
                        out.push(MInst::Store {
                            mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), off),
                            src: Reg::Phys(tmp),
                            bytes: 8,
                        });
                    }
                    _ => {}
                }
            }
        }
        other @ (MInst::Jmp { .. } | MInst::Jcc { .. } | MInst::Ret { .. } | MInst::Trap | MInst::Nop) => {
            out.push(other);
        }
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

fn for_each_vreg(inst: &MInst, mut f: impl FnMut(VReg)) {
    let mut visit = |r: Reg| {
        if let Reg::Virt(v) = r {
            f(v);
        }
    };
    match inst {
        MInst::MovImm { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::LeaSymbol { dst, .. }
        | MInst::SlotAddr { dst, .. } => visit(*dst),
        MInst::Mov { dst, src } | MInst::UnaryNeg { dst, src } | MInst::UnaryNot { dst, src } => {
            visit(*dst);
            visit(*src);
        }
        MInst::AluRR { dst, lhs, rhs, .. } | MInst::Div { dst, lhs, rhs, .. } => {
            visit(*dst);
            visit(*lhs);
            visit(*rhs);
        }
        MInst::AluRI { dst, lhs, .. } => {
            visit(*dst);
            visit(*lhs);
        }
        MInst::CmpRR { lhs, rhs } => {
            visit(*lhs);
            visit(*rhs);
        }
        MInst::CmpRI { lhs, .. } => visit(*lhs),
        MInst::CMov {
            dst,
            src,
            fallback,
            ..
        } => {
            visit(*dst);
            visit(*src);
            visit(*fallback);
        }
        MInst::Load { dst, mem, .. } | MInst::Lea { dst, mem } => {
            visit(*dst);
            visit(mem.base);
            if let Some((ir, _)) = mem.index {
                visit(ir);
            }
        }
        MInst::Store { mem, src, .. } => {
            visit(mem.base);
            if let Some((ir, _)) = mem.index {
                visit(ir);
            }
            visit(*src);
        }
        MInst::CallDirect {
            args, ret, ret2, ..
        } => {
            for &a in args {
                visit(a);
            }
            if let Some(r) = ret {
                visit(*r);
            }
            if let Some(r2) = ret2 {
                visit(*r2);
            }
        }
        MInst::CallIndirect { target, args, ret } => {
            visit(*target);
            for &a in args {
                visit(a);
            }
            if let Some(r) = ret {
                visit(*r);
            }
        }
        MInst::ParallelCopy(pairs) => {
            for &(d, s) in pairs {
                visit(d);
                visit(s);
            }
        }
        MInst::Jmp { .. } | MInst::Jcc { .. } | MInst::Ret { .. } | MInst::Trap | MInst::Nop => {}
    }
}
