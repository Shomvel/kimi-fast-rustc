use super::*;


/// Permute whole, already-colored slots within each width class. This preserves
/// physical alignment, frame size and any sharing chosen by the allocator.
pub(super) fn prioritize_spills(ra: &RaFunc, blocks: &[MBlock], out: &mut RaOutput, base: u32) {
    if base >= 128 || base + out.num_spill_slots * 8 <= 128 {
        return;
    }
    let n = out.num_spill_slots as usize;
    let mut heat = vec![0u64; n];
    let mut widths = vec![0u32; n];
    let mut b = 0;
    for edit in &out.edits {
        while b + 1 < blocks.len() && edit.gap >= ra.blocks[b].inst_end {
            b += 1;
        }
        let weight = if blocks[b].is_cold { 1 } else { 8 << blocks[b].loop_depth.min(6) };
        for loc in [edit.from, edit.to] {
            if let Loc::Stack(s) = loc {
                let si = s as usize;
                widths[si] = edit.class.slot_units();
                heat[si] += weight;
            }
        }
    }
    let mut remap: Vec<u32> = (0..out.num_spill_slots).collect();
    for width in RegClass::BUCKET_UNITS {
        let positions: Vec<_> = (0..n).filter(|&i| widths[i] == width).collect();
        if !positions.first().is_some_and(|&p| base + (p as u32) * 8 < 128)
            || !positions.last().is_some_and(|&p| base + (p as u32 + width) * 8 > 128)
        {
            continue;
        }
        let mut ranked = positions.clone();
        ranked.sort_by_key(|&p| (std::cmp::Reverse(heat[p]), p));
        for (old, new) in ranked.into_iter().zip(positions) {
            remap[old] = new as u32;
        }
    }
    for edit in &mut out.edits {
        for loc in [&mut edit.from, &mut edit.to] {
            if let Loc::Stack(s) = loc {
                *s = remap[*s as usize];
            }
        }
    }
}

pub(super) fn needs_stack_to_stack_scratch(edits: &[Edit]) -> bool {
    let mut i = 0;
    while i < edits.len() {
        let gap = edits[i].gap;
        let mut r11_live = false;
        while i < edits.len() && edits[i].gap == gap {
            let e = edits[i];
            if r11_live
                && matches!(e.to, Loc::Stack(_))
                && matches!(e.from, Loc::Stack(_) | Loc::Remat(_) | Loc::RematBase(_, _))
            {
                return true;
            }
            if e.to == Loc::Scratch {
                r11_live = true;
            } else if e.from.uses_scratch() {
                // Keep conservative until end of gap unless no later edit in gap reads scratch.
                let still_read = edits[i + 1..]
                    .iter()
                    .take_while(|x| x.gap == gap)
                    .any(|x| x.from.uses_scratch());
                if !still_read {
                    r11_live = false;
                }
            }
            i += 1;
        }
    }
    false
}

pub(super) fn rewrite_neg_rbp_to_rsp(inst: &mut MInst, local_top: i32) {
    let rw_mem = |mem: &mut MemOp| {
        if mem.base == Reg::Phys(PReg::Rbp) && mem.disp < 0 {
            mem.base = Reg::Phys(PReg::Rsp);
            mem.disp += local_top;
        }
    };
    match inst {
        MInst::SlotAddr { slot_offset, .. } if *slot_offset < 0 => *slot_offset += local_top,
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
        | MInst::AluMR { mem, .. } => rw_mem(mem),
        MInst::SimdWideXmm {
            rhs_mem: Some(mem), ..
        }
        | MInst::Vpternlogq512 {
            src3_mem: Some(mem),
            ..
        } => rw_mem(mem),
        _ => {}
    }
}

pub(super) fn finalize_local_rsp_frame(inst: &mut MInst, local_top: i32) {
    let rw_mem = |mem: &mut MemOp| {
        if mem.base == Reg::Phys(PReg::Rsp) && mem.disp < 0 {
            mem.disp += local_top;
        }
    };
    match inst {
        MInst::SlotAddr { slot_offset, .. } if *slot_offset < 0 => *slot_offset += local_top,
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
        | MInst::AluMR { mem, .. } => rw_mem(mem),
        MInst::SimdWideXmm {
            rhs_mem: Some(mem), ..
        }
        | MInst::Vpternlogq512 {
            src3_mem: Some(mem),
            ..
        } => rw_mem(mem),
        _ => {}
    }
}

pub(super) fn restore_local_rsp_to_rbp(inst: &mut MInst, local_shift: i32) {
    let rw_mem = |mem: &mut MemOp| {
        if mem.base == Reg::Phys(PReg::Rsp) && mem.disp < 0 {
            mem.base = Reg::Phys(PReg::Rbp);
            mem.disp -= local_shift;
        }
    };
    match inst {
        MInst::SlotAddr { slot_offset, .. } if *slot_offset < 0 => *slot_offset -= local_shift,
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
        | MInst::AluMR { mem, .. } => rw_mem(mem),
        MInst::SimdWideXmm {
            rhs_mem: Some(mem), ..
        }
        | MInst::Vpternlogq512 {
            src3_mem: Some(mem),
            ..
        } => rw_mem(mem),
        _ => {}
    }
}

