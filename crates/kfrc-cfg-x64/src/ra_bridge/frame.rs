use super::*;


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
        } => rw_mem(mem),
        _ => {}
    }
}

