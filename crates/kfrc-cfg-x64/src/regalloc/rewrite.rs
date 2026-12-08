use super::*;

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
pub(super) fn needs_r10_scratch(mfunc: &MFunc, locs: &[Location]) -> bool {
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

pub(super) fn rewrite_inst(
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
            has_wide_vec_arg,
            varargs_al,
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
            if let Some(al) = varargs_al {
                out.push(MInst::MovImm {
                    dst: Reg::Phys(PReg::Rax),
                    imm: al as i64,
                });
            }
            out.push(MInst::CallDirect {
                symbol,
                args: phys_args,
                ret: ret_live.then_some(Reg::Phys(PReg::Rax)),
                ret2: ret2_live.then_some(Reg::Phys(PReg::Rdx)),
                has_wide_vec_arg,
                varargs_al,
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
        MInst::TailCallDirect {
            symbol,
            args,
            has_wide_vec_arg,
            varargs_al,
        } => {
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
            if let Some(al) = varargs_al {
                out.push(MInst::MovImm {
                    dst: Reg::Phys(PReg::Rax),
                    imm: al as i64,
                });
            }
            out.push(MInst::TailCallDirect {
                symbol,
                args: phys_args,
                has_wide_vec_arg,
                varargs_al,
            });
        }
        MInst::CallIndirect {
            target,
            args,
            ret,
            ret2,
            has_wide_vec_arg,
            varargs_al,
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
            if let Some(al) = varargs_al {
                out.push(MInst::MovImm {
                    dst: Reg::Phys(PReg::Rax),
                    imm: al as i64,
                });
            }
            out.push(MInst::CallIndirect {
                target: Reg::Phys(PReg::R10),
                args: phys_args,
                ret: ret_live.then_some(Reg::Phys(PReg::Rax)),
                ret2: ret2_live.then_some(Reg::Phys(PReg::Rdx)),
                has_wide_vec_arg,
                varargs_al,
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
        MInst::InlineAsmRendered(mut asm) => {
            use crate::mir::MAsmXmmIn;

            // 1. Load XMM/YMM inputs BEFORE GPR parallel copy (so `FromGpr` reads live GPRs untouched).
            let in_xmms = std::mem::take(&mut asm.in_xmms);
            for xmm_in in in_xmms {
                match xmm_in {
                    MAsmXmmIn::FromGpr { xmm, src, is_f32 } => {
                        let pr = match src {
                            Reg::Phys(p) => p,
                            Reg::Virt(v) => match locs[v.0 as usize] {
                                Location::Reg(p) => p,
                                other => {
                                    emit_single_loc_move(
                                        Location::Reg(PReg::R11),
                                        other,
                                        PReg::R11,
                                        remat_syms,
                                        out,
                                    );
                                    PReg::R11
                                }
                            },
                        };
                        out.push(MInst::MovToXmm {
                            xmm,
                            src: Reg::Phys(pr),
                            is_f32,
                        });
                    }
                    MAsmXmmIn::FromSlot {
                        xmm,
                        slot_offset,
                        bytes,
                    } => {
                        let mem = MemOp::base_disp(Reg::Phys(PReg::Rbp), slot_offset);
                        if bytes <= 16 {
                            out.push(MInst::LoadXmm128 { xmm, mem });
                        } else {
                            out.push(MInst::LoadVecWide {
                                reg: xmm,
                                mem,
                                is_512: bytes >= 64,
                            });
                        }
                    }
                }
            }

            // 2. Parallel-copy GPR inputs into their target physical registers.
            let in_gprs = std::mem::take(&mut asm.in_gprs);
            let mut reg_moves: Vec<(PReg, PReg)> = Vec::new();
            let mut late_loads: Vec<(PReg, Location)> = Vec::new();
            for (target, src) in in_gprs {
                match src {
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
            }
            emit_parallel_reg_moves(&mut reg_moves, out);
            for (target, loc) in late_loads {
                emit_single_loc_move(Location::Reg(target), loc, PReg::R11, remat_syms, out);
            }

            // 3. Emit the raw inline assembly instruction.
            let out_gprs = std::mem::take(&mut asm.out_gprs);
            let out_xmms = std::mem::take(&mut asm.out_xmms);
            out.push(MInst::InlineAsmRendered(asm));

            // 4. Store physical GPR and XMM/YMM outputs directly into their `[rbp + slot_offset]` slots.
            for (preg, slot_offset, bytes) in out_gprs {
                out.push(MInst::Store {
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), slot_offset),
                    src: Reg::Phys(preg),
                    bytes: bytes.clamp(1, 8),
                });
            }
            for xmm_out in out_xmms {
                let mem = MemOp::base_disp(Reg::Phys(PReg::Rbp), xmm_out.slot_offset);
                if xmm_out.bytes <= 8 {
                    out.push(MInst::MovFromXmm {
                        dst: Reg::Phys(PReg::R11),
                        xmm: xmm_out.xmm,
                        is_f32: xmm_out.is_f32,
                    });
                    out.push(MInst::Store {
                        mem,
                        src: Reg::Phys(PReg::R11),
                        bytes: xmm_out.bytes.clamp(1, 8),
                    });
                } else if xmm_out.bytes <= 16 {
                    out.push(MInst::StoreXmm128 {
                        mem,
                        xmm: xmm_out.xmm,
                    });
                } else {
                    out.push(MInst::StoreVecWide {
                        mem,
                        reg: xmm_out.xmm,
                        is_512: xmm_out.bytes >= 64,
                    });
                }
            }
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
        MInst::LoadFloat { dst, mem, is_f32 } => {
            let new_mem = resolve_mem(mem, locs, remat_syms, out);
            out.push(MInst::LoadFloat {
                dst,
                mem: new_mem,
                is_f32,
            });
        }
        MInst::StoreFloat { src, mem, is_f32 } => {
            let new_mem = resolve_mem(mem, locs, remat_syms, out);
            out.push(MInst::StoreFloat {
                src,
                mem: new_mem,
                is_f32,
            });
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
            xmm_clobber_mask,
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
                xmm_clobber_mask,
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
       ) => {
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
pub(super) fn coalesce_block_parallel_copies(mfunc: &mut MFunc) {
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
        let mut drop_indices: Vec<usize> = Vec::new();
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
                    drop_indices.push(pc_idx);
                } else {
                    blk.insts[pc_idx] = MInst::ParallelCopy(new_pairs);
                }
            }
        }
        for &idx in drop_indices.iter().rev() {
            blk.insts.remove(idx);
        }
    }
}

