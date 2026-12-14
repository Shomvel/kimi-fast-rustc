//! Register allocation entrypoint and shared frame-offset helper.
//!
//! All register allocation runs exclusively through the Wimmer multi-bank SSA
//! live-range splitting allocator (`crate::ra_bridge::allocate_registers_wimmer`).

pub(crate) use crate::post_ra::{
    eliminate_dead_spill_stores, peephole_phys_block, post_alloc_cfg_cleanup,
};

use kfrc_body::fx_hash::HashMap;

use crate::IpraClobberMask;
use crate::isel::{MFunc, MInst, MemOp, PReg, Reg};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegAllocStats {
    pub vregs_total: u32,
    pub vregs_in_regs: u32,
    pub vregs_rematerialized: u32,
    pub vregs_spilled: u32,
    pub callee_saved_used: u32,
}

/// Allocate physical x86-64 registers in place on `mfunc`, rewriting all virtual
/// Bank-0 (GPR) and Bank-1 (XMM/YMM/ZMM) operands into physical registers using
/// the Wimmer SSA live-range splitting allocator (zero `mfunc.clone()`, fail-fast).
pub fn allocate_registers(mfunc: &mut MFunc) -> RegAllocStats {
    allocate_registers_with_ipra(mfunc, None)
}

/// Allocate physical x86-64 registers with optional bottom-up IPRA callee clobber masks.
pub fn allocate_registers_with_ipra(
    mfunc: &mut MFunc,
    callee_ipra: Option<&HashMap<String, IpraClobberMask>>,
) -> RegAllocStats {
    crate::wimmer::bridge::allocate_registers_wimmer_with_ipra(mfunc, callee_ipra).unwrap_or_else(
        |err| {
            panic!(
                "kfrc-cfg-x64: Wimmer regalloc failed on `{}`: {err}",
                mfunc.symbol
            )
        },
    )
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
        | MInst::AluMR { mem, .. } => shift_mem_if_local(mem, shift),
        MInst::SimdWideXmm {
            rhs_mem: Some(mem), ..
        }
        | MInst::Vpternlogq512 {
            src3_mem: Some(mem),
            ..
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
