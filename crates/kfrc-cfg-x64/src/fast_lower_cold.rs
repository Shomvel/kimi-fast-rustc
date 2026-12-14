//! Tier 0 (`ColdGlue`) single-pass streaming register allocation and x86-64 lowering
//! (`Backend v3` M1, inspired by V8 Sparkplug and TPDE).
//!
//! Bypasses CFG critical-edge splitting, dominator-tree / IDF strict-SSA construction,
//! Wimmer live-interval construction, and multi-pass post-RA peepholes. Every virtual
//! register receives a fixed `[rbp - off]` home slot, backed by a block-local scratch
//! register cache drawn strictly from ABI-disjoint registers:
//! - GPR pool: `[R10, Rbx, R12, R13, R14, R15]` (disjoint from `SYSV_ARG_REGS`, `Rax`, `R11`, `Rsp`, `Rbp`).
//! - XMM pool: `[Xmm8..=Xmm14]` (disjoint from `Xmm0..=Xmm7` and encoder scratch `Xmm15`).
//!
//! Because all cache loads/flushes are `mov`/`movsd`/`movdqu` (which never touch `EFLAGS`),
//! flushing before branches or terminators preserves condition flags unconditionally.

use kfrc_body::fx_hash::HashMap;
use kfrc_cfg_ir::LirFunction;
use kfrc_cfg_ir::ir::CallingConv;
use kfrc_cfg_regalloc::RegClass;

use crate::{IpraClobberMask, LoweredMachine, compute_ipra_clobber_mask};
use crate::codegen::encode::encode_x86_64;
use crate::isel::{AluOp, MFunc, MInst, MemOp, PReg, Reg, VReg, XmmOperand, XmmReg, align_up, select_instructions};
use crate::ra_bridge::{
    expand_fixed_ops, rewrite_inst_defs, rewrite_inst_defs_xmm, rewrite_inst_uses,
    rewrite_inst_uses_xmm, visit_inst_defs, visit_inst_defs_xmm, visit_inst_uses,
    visit_inst_uses_xmm,
};
use crate::regalloc::{RegAllocStats, allocate_registers_with_ipra};

/// ABI-disjoint GPR scratch/cache pool (`R10` first so tiny SysV cold fns avoid callee-saved pushes).
const GPR_POOL: [PReg; 6] = [
    PReg::R10,
    PReg::Rbx,
    PReg::R12,
    PReg::R13,
    PReg::R14,
    PReg::R15,
];

/// ABI-disjoint Bank-1 XMM scratch/cache pool (`Xmm8..=Xmm14`, keeping `Xmm0..=Xmm7` & `Xmm15` free).
const XMM_POOL: [XmmReg; 7] = [
    XmmReg(8),
    XmmReg(9),
    XmmReg(10),
    XmmReg(11),
    XmmReg(12),
    XmmReg(13),
    XmmReg(14),
];

/// Tier 0 (`ColdGlue`) streaming x86-64 lowering entrypoint.
///
/// Accepts a verified, sealed [`LirFunction`] (maintaining the Stage 3 compile-time gate),
/// runs direct instruction selection followed by O(N) fixed-frame + block-local scratch
/// allocation (falling back to Wimmer only for exotic >16B-aligned / inline-asm / wide-vec
/// functions), and emits ELF bytes tagged with `CodeSectionTier::Cold`.
pub fn fast_lower_cold(func: &LirFunction) -> LoweredMachine {
    fast_lower_cold_with_ipra(func, None)
}

pub(crate) fn fast_lower_cold_with_ipra(
    func: &LirFunction,
    callee_ipra: Option<&HashMap<String, IpraClobberMask>>,
) -> LoweredMachine {
    let mut mfunc = select_instructions(func);
    let regalloc = if is_fast_alloc_eligible(&mfunc) {
        fast_alloc_cold(&mut mfunc)
    } else {
        allocate_registers_with_ipra(&mut mfunc, callee_ipra)
    };
    let ipra_clobber = compute_ipra_clobber_mask(&mfunc, callee_ipra);
    let encoded = encode_x86_64(&mfunc);
    LoweredMachine {
        mfunc,
        encoded,
        regalloc,
        ipra_clobber,
    }
}

fn is_fast_alloc_eligible(mfunc: &MFunc) -> bool {
    if mfunc.max_local_slot_align > 16
        || mfunc.ret_is_wide_vec
        || matches!(mfunc.calling_conv, CallingConv::WideMultiRegReturn { .. })
    {
        return false;
    }
    if mfunc
        .vreg_classes
        .iter()
        .any(|c| matches!(c, RegClass::Vec256 | RegClass::Vec512))
    {
        return false;
    }
    for blk in &mfunc.blocks {
        for inst in &blk.insts {
            if matches!(
                inst,
                MInst::InlineAsm { .. }
                    | MInst::InlineAsmRendered(_)
                    | MInst::ZeroVecWide { .. }
                    | MInst::LoadVecWide { .. }
                    | MInst::StoreVecWide { .. }
                    | MInst::MovVecWide { .. }
                    | MInst::BroadcastVecWide { .. }
                    | MInst::SimdWideXmm { .. }
                    | MInst::Vpternlogq512 { .. }
                    | MInst::DivRem { .. }
            ) {
                return false;
            }
        }
    }
    true
}

#[derive(Clone, Copy)]
struct GprSlot {
    preg: PReg,
    occupant: Option<(VReg, bool)>, // (vreg, dirty)
}

#[derive(Clone, Copy)]
struct XmmSlot {
    xreg: XmmReg,
    occupant: Option<(VReg, bool, bool)>, // (vreg, dirty, is_vec128)
}

struct ColdAllocState {
    gpr_cache: [GprSlot; 6],
    xmm_cache: [XmmSlot; 7],
    gpr_rr: usize,
    xmm_rr: usize,
    home_disp: Vec<i32>,
    is_vec128: Vec<bool>,
    touched_gprs: u16,
    copy_tmp_disp: i32,
}

impl ColdAllocState {
    fn new(nv: usize, home_disp: Vec<i32>, is_vec128: Vec<bool>, copy_tmp_disp: i32) -> Self {
        debug_assert_eq!(home_disp.len(), nv);
        debug_assert_eq!(is_vec128.len(), nv);
        Self {
            gpr_cache: GPR_POOL.map(|preg| GprSlot {
                preg,
                occupant: None,
            }),
            xmm_cache: XMM_POOL.map(|xreg| XmmSlot {
                xreg,
                occupant: None,
            }),
            gpr_rr: 0,
            xmm_rr: 0,
            home_disp,
            is_vec128,
            touched_gprs: 0,
            copy_tmp_disp,
        }
    }

    #[inline]
    fn mark_gpr(&mut self, pr: PReg) {
        self.touched_gprs |= 1u16 << (pr as u8);
    }

    fn flush_gpr_slot(&mut self, idx: usize, out: &mut Vec<MInst>) {
        if let Some((v, dirty)) = self.gpr_cache[idx].occupant
            && dirty
        {
            let pr = self.gpr_cache[idx].preg;
            out.push(MInst::Store {
                mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), self.home_disp[v.0 as usize]),
                src: Reg::Phys(pr),
                bytes: 8,
            });
            self.gpr_cache[idx].occupant = Some((v, false));
        }
    }

    fn flush_xmm_slot(&mut self, idx: usize, out: &mut Vec<MInst>) {
        if let Some((v, dirty, vec128)) = self.xmm_cache[idx].occupant
            && dirty
        {
            let xr = self.xmm_cache[idx].xreg;
            let mem = MemOp::base_disp(Reg::Phys(PReg::Rbp), self.home_disp[v.0 as usize]);
            if vec128 {
                out.push(MInst::StoreXmm128 {
                    mem,
                    xmm: XmmOperand::Phys(xr),
                });
            } else {
                out.push(MInst::StoreFloat {
                    src: XmmOperand::Phys(xr),
                    mem,
                    is_f32: false,
                });
            }
            self.xmm_cache[idx].occupant = Some((v, false, vec128));
        }
    }

    fn flush_and_clear_all(&mut self, out: &mut Vec<MInst>) {
        for i in 0..self.gpr_cache.len() {
            self.flush_gpr_slot(i, out);
            self.gpr_cache[i].occupant = None;
        }
        for i in 0..self.xmm_cache.len() {
            self.flush_xmm_slot(i, out);
            self.xmm_cache[i].occupant = None;
        }
    }

    fn flush_and_clear_gprs(&mut self, out: &mut Vec<MInst>) {
        for i in 0..self.gpr_cache.len() {
            self.flush_gpr_slot(i, out);
            self.gpr_cache[i].occupant = None;
        }
    }

    fn flush_and_clear_xmms(&mut self, out: &mut Vec<MInst>) {
        for i in 0..self.xmm_cache.len() {
            self.flush_xmm_slot(i, out);
            self.xmm_cache[i].occupant = None;
        }
    }

    fn alloc_gpr_slot(&mut self, pinned_mask: u16, out: &mut Vec<MInst>) -> usize {
        // 1. Prefer an empty unpinned slot (R10 first -> zero callee-saved pushes on small fns).
        for (i, slot) in self.gpr_cache.iter().enumerate() {
            if slot.occupant.is_none() && (pinned_mask & (1u16 << (slot.preg as u8))) == 0 {
                return i;
            }
        }
        // 2. Prefer a clean unpinned slot.
        for k in 0..self.gpr_cache.len() {
            let i = (self.gpr_rr + k) % self.gpr_cache.len();
            let slot = self.gpr_cache[i];
            if (pinned_mask & (1u16 << (slot.preg as u8))) == 0
                && slot.occupant.is_some_and(|(_, dirty)| !dirty)
            {
                self.gpr_rr = (i + 1) % self.gpr_cache.len();
                self.gpr_cache[i].occupant = None;
                return i;
            }
        }
        // 3. Evict a dirty unpinned slot (flushing it to its home slot first).
        for k in 0..self.gpr_cache.len() {
            let i = (self.gpr_rr + k) % self.gpr_cache.len();
            let slot = self.gpr_cache[i];
            if (pinned_mask & (1u16 << (slot.preg as u8))) == 0 {
                self.flush_gpr_slot(i, out);
                self.gpr_cache[i].occupant = None;
                self.gpr_rr = (i + 1) % self.gpr_cache.len();
                return i;
            }
        }
        unreachable!("GPR_POOL has 6 ABI-disjoint registers, sufficient for every x86-64 MInst")
    }

    fn alloc_xmm_slot(&mut self, pinned_mask: u16, out: &mut Vec<MInst>) -> usize {
        for (i, slot) in self.xmm_cache.iter().enumerate() {
            if slot.occupant.is_none() && (pinned_mask & (1u16 << slot.xreg.index())) == 0 {
                return i;
            }
        }
        for k in 0..self.xmm_cache.len() {
            let i = (self.xmm_rr + k) % self.xmm_cache.len();
            let slot = self.xmm_cache[i];
            if (pinned_mask & (1u16 << slot.xreg.index())) == 0
                && slot.occupant.is_some_and(|(_, dirty, _)| !dirty)
            {
                self.xmm_rr = (i + 1) % self.xmm_cache.len();
                self.xmm_cache[i].occupant = None;
                return i;
            }
        }
        for k in 0..self.xmm_cache.len() {
            let i = (self.xmm_rr + k) % self.xmm_cache.len();
            let slot = self.xmm_cache[i];
            if (pinned_mask & (1u16 << slot.xreg.index())) == 0 {
                self.flush_xmm_slot(i, out);
                self.xmm_cache[i].occupant = None;
                self.xmm_rr = (i + 1) % self.xmm_cache.len();
                return i;
            }
        }
        unreachable!("XMM_POOL has 7 ABI-disjoint registers, sufficient for every x86-64 MInst")
    }

    fn load_gpr_use(&mut self, v: VReg, pinned_mask: &mut u16, out: &mut Vec<MInst>) -> PReg {
        // Cache hit!
        for slot in &self.gpr_cache {
            if let Some((occ, _)) = slot.occupant
                && occ == v
                && (*pinned_mask & (1u16 << (slot.preg as u8))) == 0
            {
                *pinned_mask |= 1u16 << (slot.preg as u8);
                return slot.preg;
            }
        }
        let idx = self.alloc_gpr_slot(*pinned_mask, out);
        let pr = self.gpr_cache[idx].preg;
        self.mark_gpr(pr);
        out.push(MInst::Load {
            dst: Reg::Phys(pr),
            mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), self.home_disp[v.0 as usize]),
            bytes: 8,
        });
        self.gpr_cache[idx].occupant = Some((v, false));
        *pinned_mask |= 1u16 << (pr as u8);
        pr
    }

    fn load_xmm_use(&mut self, v: VReg, pinned_mask: &mut u16, out: &mut Vec<MInst>) -> XmmReg {
        for slot in &self.xmm_cache {
            if let Some((occ, _, _)) = slot.occupant
                && occ == v
                && (*pinned_mask & (1u16 << slot.xreg.index())) == 0
            {
                *pinned_mask |= 1u16 << slot.xreg.index();
                return slot.xreg;
            }
        }
        let idx = self.alloc_xmm_slot(*pinned_mask, out);
        let xr = self.xmm_cache[idx].xreg;
        let vec128 = self.is_vec128[v.0 as usize];
        let mem = MemOp::base_disp(Reg::Phys(PReg::Rbp), self.home_disp[v.0 as usize]);
        if vec128 {
            out.push(MInst::LoadXmm128 {
                xmm: XmmOperand::Phys(xr),
                mem,
            });
        } else {
            out.push(MInst::LoadFloat {
                dst: XmmOperand::Phys(xr),
                mem,
                is_f32: false,
            });
        }
        self.xmm_cache[idx].occupant = Some((v, false, vec128));
        *pinned_mask |= 1u16 << xr.index();
        xr
    }

    fn emit_parallel_copy_gpr(&mut self, pairs: Vec<(Reg, Reg)>, out: &mut Vec<MInst>) {
        self.flush_and_clear_gprs(out);
        if pairs.is_empty() {
            return;
        }
        let scratch = PReg::R10;
        self.mark_gpr(scratch);
        let needs_staging = pairs.len() > 1
            && pairs
                .iter()
                .any(|&(_, src)| pairs.iter().any(|&(dst, _)| dst == src));
        if !needs_staging {
            for (dst, src) in pairs {
                if dst == src {
                    continue;
                }
                match (dst, src) {
                    (Reg::Phys(d), Reg::Phys(s)) => out.push(MInst::Mov {
                        dst: Reg::Phys(d),
                        src: Reg::Phys(s),
                    }),
                    (Reg::Phys(d), Reg::Virt(sv)) => out.push(MInst::Load {
                        dst: Reg::Phys(d),
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), self.home_disp[sv.0 as usize]),
                        bytes: 8,
                    }),
                    (Reg::Virt(dv), Reg::Phys(s)) => out.push(MInst::Store {
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), self.home_disp[dv.0 as usize]),
                        src: Reg::Phys(s),
                        bytes: 8,
                    }),
                    (Reg::Virt(dv), Reg::Virt(sv)) => {
                        out.push(MInst::Load {
                            dst: Reg::Phys(scratch),
                            mem: MemOp::base_disp(
                                Reg::Phys(PReg::Rbp),
                                self.home_disp[sv.0 as usize],
                            ),
                            bytes: 8,
                        });
                        out.push(MInst::Store {
                            mem: MemOp::base_disp(
                                Reg::Phys(PReg::Rbp),
                                self.home_disp[dv.0 as usize],
                            ),
                            src: Reg::Phys(scratch),
                            bytes: 8,
                        });
                    }
                }
            }
            return;
        }
        // Cycle-free staging through `[rbp - copy_tmp_disp - k*8]`.
        for (k, &(_, src)) in pairs.iter().enumerate() {
            let tmp_mem =
                MemOp::base_disp(Reg::Phys(PReg::Rbp), self.copy_tmp_disp - (k as i32) * 8);
            match src {
                Reg::Phys(s) => out.push(MInst::Store {
                    mem: tmp_mem,
                    src: Reg::Phys(s),
                    bytes: 8,
                }),
                Reg::Virt(sv) => {
                    out.push(MInst::Load {
                        dst: Reg::Phys(scratch),
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), self.home_disp[sv.0 as usize]),
                        bytes: 8,
                    });
                    out.push(MInst::Store {
                        mem: tmp_mem,
                        src: Reg::Phys(scratch),
                        bytes: 8,
                    });
                }
            }
        }
        for (k, &(dst, _)) in pairs.iter().enumerate() {
            let tmp_mem =
                MemOp::base_disp(Reg::Phys(PReg::Rbp), self.copy_tmp_disp - (k as i32) * 8);
            match dst {
                Reg::Phys(d) => out.push(MInst::Load {
                    dst: Reg::Phys(d),
                    mem: tmp_mem,
                    bytes: 8,
                }),
                Reg::Virt(dv) => {
                    out.push(MInst::Load {
                        dst: Reg::Phys(scratch),
                        mem: tmp_mem,
                        bytes: 8,
                    });
                    out.push(MInst::Store {
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), self.home_disp[dv.0 as usize]),
                        src: Reg::Phys(scratch),
                        bytes: 8,
                    });
                }
            }
        }
    }

    fn emit_parallel_copy_xmm(
        &mut self,
        pairs: Vec<(XmmOperand, XmmOperand)>,
        out: &mut Vec<MInst>,
    ) {
        self.flush_and_clear_xmms(out);
        if pairs.is_empty() {
            return;
        }
        let scratch = XmmReg(14);
        let needs_staging = pairs.len() > 1
            && pairs
                .iter()
                .any(|&(_, src)| pairs.iter().any(|&(dst, _)| dst == src));
        if !needs_staging {
            for (dst, src) in pairs {
                if dst == src {
                    continue;
                }
                match (dst, src) {
                    (XmmOperand::Phys(d), XmmOperand::Phys(s)) => out.push(MInst::MovXmm {
                        dst: XmmOperand::Phys(d),
                        src: XmmOperand::Phys(s),
                    }),
                    (XmmOperand::Phys(d), XmmOperand::Virt(sv)) => {
                        let mem =
                            MemOp::base_disp(Reg::Phys(PReg::Rbp), self.home_disp[sv.0 as usize]);
                        if self.is_vec128[sv.0 as usize] {
                            out.push(MInst::LoadXmm128 {
                                xmm: XmmOperand::Phys(d),
                                mem,
                            });
                        } else {
                            out.push(MInst::LoadFloat {
                                dst: XmmOperand::Phys(d),
                                mem,
                                is_f32: false,
                            });
                        }
                    }
                    (XmmOperand::Virt(dv), XmmOperand::Phys(s)) => {
                        let mem =
                            MemOp::base_disp(Reg::Phys(PReg::Rbp), self.home_disp[dv.0 as usize]);
                        if self.is_vec128[dv.0 as usize] {
                            out.push(MInst::StoreXmm128 {
                                mem,
                                xmm: XmmOperand::Phys(s),
                            });
                        } else {
                            out.push(MInst::StoreFloat {
                                src: XmmOperand::Phys(s),
                                mem,
                                is_f32: false,
                            });
                        }
                    }
                    (XmmOperand::Virt(dv), XmmOperand::Virt(sv)) => {
                        let smem =
                            MemOp::base_disp(Reg::Phys(PReg::Rbp), self.home_disp[sv.0 as usize]);
                        let dmem =
                            MemOp::base_disp(Reg::Phys(PReg::Rbp), self.home_disp[dv.0 as usize]);
                        let wide = self.is_vec128[sv.0 as usize] || self.is_vec128[dv.0 as usize];
                        if wide {
                            out.push(MInst::LoadXmm128 {
                                xmm: XmmOperand::Phys(scratch),
                                mem: smem,
                            });
                            out.push(MInst::StoreXmm128 {
                                mem: dmem,
                                xmm: XmmOperand::Phys(scratch),
                            });
                        } else {
                            out.push(MInst::LoadFloat {
                                dst: XmmOperand::Phys(scratch),
                                mem: smem,
                                is_f32: false,
                            });
                            out.push(MInst::StoreFloat {
                                src: XmmOperand::Phys(scratch),
                                mem: dmem,
                                is_f32: false,
                            });
                        }
                    }
                }
            }
            return;
        }
        // Cycle-free staging through 16B-aligned temp slots.
        for (k, &(_, src)) in pairs.iter().enumerate() {
            let tmp_mem =
                MemOp::base_disp(Reg::Phys(PReg::Rbp), self.copy_tmp_disp - (k as i32) * 16);
            match src {
                XmmOperand::Phys(s) => out.push(MInst::StoreXmm128 {
                    mem: tmp_mem,
                    xmm: XmmOperand::Phys(s),
                }),
                XmmOperand::Virt(sv) => {
                    let smem =
                        MemOp::base_disp(Reg::Phys(PReg::Rbp), self.home_disp[sv.0 as usize]);
                    if self.is_vec128[sv.0 as usize] {
                        out.push(MInst::LoadXmm128 {
                            xmm: XmmOperand::Phys(scratch),
                            mem: smem,
                        });
                    } else {
                        out.push(MInst::LoadFloat {
                            dst: XmmOperand::Phys(scratch),
                            mem: smem,
                            is_f32: false,
                        });
                    }
                    out.push(MInst::StoreXmm128 {
                        mem: tmp_mem,
                        xmm: XmmOperand::Phys(scratch),
                    });
                }
            }
        }
        for (k, &(dst, _)) in pairs.iter().enumerate() {
            let tmp_mem =
                MemOp::base_disp(Reg::Phys(PReg::Rbp), self.copy_tmp_disp - (k as i32) * 16);
            match dst {
                XmmOperand::Phys(d) => out.push(MInst::LoadXmm128 {
                    xmm: XmmOperand::Phys(d),
                    mem: tmp_mem,
                }),
                XmmOperand::Virt(dv) => {
                    let dmem =
                        MemOp::base_disp(Reg::Phys(PReg::Rbp), self.home_disp[dv.0 as usize]);
                    out.push(MInst::LoadXmm128 {
                        xmm: XmmOperand::Phys(scratch),
                        mem: tmp_mem,
                    });
                    if self.is_vec128[dv.0 as usize] {
                        out.push(MInst::StoreXmm128 {
                            mem: dmem,
                            xmm: XmmOperand::Phys(scratch),
                        });
                    } else {
                        out.push(MInst::StoreFloat {
                            src: XmmOperand::Phys(scratch),
                            mem: dmem,
                            is_f32: false,
                        });
                    }
                }
            }
        }
    }
}

/// O(N) fixed-frame + block-local scratch register allocator for Tier 0 (`ColdGlue`).
fn fast_alloc_cold(mfunc: &mut MFunc) -> RegAllocStats {
    if mfunc.blocks.is_empty() {
        return RegAllocStats::default();
    }

    // 1. Separate compound fixed-register ABI ops (`CallDirect`, `Div`, shifts, etc.).
    expand_fixed_ops(mfunc);

    let nv = mfunc.vreg_count as usize;
    let mut is_vec128 = vec![false; nv];
    for (i, &cls) in mfunc.vreg_classes.iter().enumerate() {
        if i < nv && matches!(cls, RegClass::Vec128) {
            is_vec128[i] = true;
        }
    }

    // 2. Scan for max parallel-copy staging size and referenced VRegs.
    let mut vreg_used = vec![false; nv];
    let mut max_copy_bytes = 0u32;
    for blk in &mfunc.blocks {
        for inst in &blk.insts {
            match inst {
                MInst::ParallelCopy(pairs) => {
                    if pairs.len() > 1 {
                        max_copy_bytes = max_copy_bytes.max((pairs.len() as u32) * 8);
                    }
                    for &(d, s) in pairs {
                        if let Reg::Virt(v) = d {
                            vreg_used[v.0 as usize] = true;
                        }
                        if let Reg::Virt(v) = s {
                            vreg_used[v.0 as usize] = true;
                        }
                    }
                }
                MInst::ParallelCopyXmm(pairs) => {
                    if pairs.len() > 1 {
                        max_copy_bytes = max_copy_bytes.max((pairs.len() as u32) * 16);
                    }
                    for &(d, s) in pairs {
                        if let XmmOperand::Virt(v) = d {
                            vreg_used[v.0 as usize] = true;
                        }
                        if let XmmOperand::Virt(v) = s {
                            vreg_used[v.0 as usize] = true;
                        }
                    }
                }
                _ => {
                    visit_inst_uses(inst, |r| {
                        if let Reg::Virt(v) = r {
                            vreg_used[v.0 as usize] = true;
                        }
                    });
                    visit_inst_defs(inst, |r| {
                        if let Reg::Virt(v) = r {
                            vreg_used[v.0 as usize] = true;
                        }
                    });
                    visit_inst_uses_xmm(inst, |x| {
                        if let XmmOperand::Virt(v) = x {
                            vreg_used[v.0 as usize] = true;
                            if matches!(
                                inst,
                                MInst::Simd128Xmm { .. }
                                    | MInst::LoadXmm128 { .. }
                                    | MInst::StoreXmm128 { .. }
                                    | MInst::MovHiToXmm { .. }
                                    | MInst::MovHiFromXmm { .. }
                            ) {
                                is_vec128[v.0 as usize] = true;
                            }
                        }
                    });
                    visit_inst_defs_xmm(inst, |x| {
                        if let XmmOperand::Virt(v) = x {
                            vreg_used[v.0 as usize] = true;
                            if matches!(
                                inst,
                                MInst::Simd128Xmm { .. }
                                    | MInst::LoadXmm128 { .. }
                                    | MInst::StoreXmm128 { .. }
                                    | MInst::MovHiToXmm { .. }
                                    | MInst::MovHiFromXmm { .. }
                            ) {
                                is_vec128[v.0 as usize] = true;
                            }
                        }
                    });
                }
            }
        }
    }
    for &v in mfunc.entry_bindings.keys() {
        if (v.0 as usize) < nv {
            vreg_used[v.0 as usize] = true;
        }
    }
    for &v in mfunc.entry_bindings_xmm.keys() {
        if (v.0 as usize) < nv {
            vreg_used[v.0 as usize] = true;
        }
    }

    // 3. Assign fixed `[rbp - off]` home slots above `local_frame_bytes`.
    let mut frame_off = align_up(mfunc.local_frame_bytes, 16);
    let mut home_disp = vec![0i32; nv];
    let mut spilled_count = 0u32;
    for i in 0..nv {
        if !vreg_used[i] {
            continue;
        }
        spilled_count += 1;
        if is_vec128[i] {
            frame_off = align_up(frame_off, 16) + 16;
        } else {
            frame_off += 8;
        }
        home_disp[i] = -(frame_off as i32);
    }
    let copy_tmp_disp = if max_copy_bytes > 0 {
        frame_off = align_up(frame_off, 16);
        let first_slot = -(frame_off as i32) - 16;
        frame_off = align_up(frame_off + max_copy_bytes + 16, 16);
        first_slot
    } else {
        0
    };
    mfunc.total_frame_bytes = align_up(frame_off, 16) + mfunc.outgoing_stack_bytes;
    mfunc.rbp_as_gpr = false;

    let is_cold_preserve_most = mfunc.calling_conv == CallingConv::ColdPreserveMost;
    let mut state = ColdAllocState::new(nv, home_disp, is_vec128, copy_tmp_disp);
    let mut extra_preserved_mask = 0u16;

    // 4. Single O(N) pass across all blocks.
    for blk in &mut mfunc.blocks {
        let old = std::mem::take(&mut blk.insts);
        let mut out = Vec::with_capacity(old.len() * 2 + 4);

        for mut inst in old {
            match inst {
                MInst::ParallelCopy(pairs) => {
                    if is_cold_preserve_most {
                        for &(d, _) in &pairs {
                            if let Reg::Phys(pr) = d {
                                extra_preserved_mask |= 1u16 << (pr as u8);
                            }
                        }
                    }
                    state.emit_parallel_copy_gpr(pairs, &mut out);
                    continue;
                }
                MInst::ParallelCopyXmm(pairs) => {
                    state.emit_parallel_copy_xmm(pairs, &mut out);
                    continue;
                }
                MInst::SlotAddr { dst, slot_offset } => {
                    // Lower `SlotAddr` to `Lea [rbp + slot_offset]` (matching `ra_bridge`;
                    // `encode_x86_64` treats raw `SlotAddr` as a no-op).
                    inst = MInst::Lea {
                        dst,
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), slot_offset),
                    };
                }
                _ => {}
            }

            let is_term_or_call = matches!(
                inst,
                MInst::CallDirect { .. }
                    | MInst::CallIndirect { .. }
                    | MInst::TailCallDirect { .. }
                    | MInst::Jmp { .. }
                    | MInst::Jcc { .. }
                    | MInst::JumpTable { .. }
                    | MInst::Ret { .. }
                    | MInst::Trap
            );
            if is_term_or_call {
                state.flush_and_clear_all(&mut out);
            }

            if is_cold_preserve_most {
                match &inst {
                    MInst::CallDirect {
                        preserve_most: false,
                        ..
                    }
                    | MInst::CallIndirect { .. } => {
                        for &pr in &[
                            PReg::Rcx,
                            PReg::Rdx,
                            PReg::Rsi,
                            PReg::Rdi,
                            PReg::R8,
                            PReg::R9,
                            PReg::R10,
                        ] {
                            extra_preserved_mask |= 1u16 << (pr as u8);
                        }
                    }
                    MInst::Div { .. }
                    | MInst::DivRem { .. }
                    | MInst::MulHi { .. }
                    | MInst::MulWide { .. } => {
                        extra_preserved_mask |= 1u16 << (PReg::Rdx as u8);
                    }
                    MInst::AluRR {
                        op: AluOp::Shl | AluOp::Shr | AluOp::Sar,
                        ..
                    }
                    | MInst::RotateCl { .. }
                    | MInst::ShrdCl { .. } => {
                        extra_preserved_mask |= 1u16 << (PReg::Rcx as u8);
                    }
                    _ => {}
                }
                visit_inst_defs(&inst, |r| {
                    if let Reg::Phys(pr) = r {
                        extra_preserved_mask |= 1u16 << (pr as u8);
                    }
                });
            }

            // Collect distinct virtual uses & defs for this instruction.
            let mut use_gprs: Vec<VReg> = Vec::new();
            let mut def_gprs: Vec<VReg> = Vec::new();
            let mut use_xmms: Vec<VReg> = Vec::new();
            let mut def_xmms: Vec<VReg> = Vec::new();
            let mut fixed_gpr_mask = 0u16;
            let mut fixed_xmm_mask = 0u16;
            let mut fixed_def_gpr_mask = 0u16;
            let mut fixed_def_xmm_mask = 0u16;

            visit_inst_uses(&inst, |r| match r {
                Reg::Virt(v) => {
                    if !use_gprs.contains(&v) {
                        use_gprs.push(v);
                    }
                }
                Reg::Phys(pr) => fixed_gpr_mask |= 1u16 << (pr as u8),
            });
            visit_inst_defs(&inst, |r| match r {
                Reg::Virt(v) => {
                    if !def_gprs.contains(&v) {
                        def_gprs.push(v);
                    }
                }
                Reg::Phys(pr) => {
                    let bit = 1u16 << (pr as u8);
                    fixed_gpr_mask |= bit;
                    fixed_def_gpr_mask |= bit;
                }
            });
            visit_inst_uses_xmm(&inst, |x| match x {
                XmmOperand::Virt(v) => {
                    if !use_xmms.contains(&v) {
                        use_xmms.push(v);
                    }
                }
                XmmOperand::Phys(xr) => fixed_xmm_mask |= 1u16 << xr.index(),
            });
            visit_inst_defs_xmm(&inst, |x| match x {
                XmmOperand::Virt(v) => {
                    if !def_xmms.contains(&v) {
                        def_xmms.push(v);
                    }
                }
                XmmOperand::Phys(xr) => {
                    let bit = 1u16 << xr.index();
                    fixed_xmm_mask |= bit;
                    fixed_def_xmm_mask |= bit;
                }
            });

            // Any fixed physical register written by this instruction (e.g. `Mov { dst: Phys(R10), .. }`
            // before `CallIndirect`) must flush and invalidate any cached VReg occupying that register
            // BEFORE loading uses or executing the instruction.
            if fixed_def_gpr_mask != 0 {
                for i in 0..state.gpr_cache.len() {
                    if (fixed_def_gpr_mask & (1u16 << (state.gpr_cache[i].preg as u8))) != 0 {
                        state.flush_gpr_slot(i, &mut out);
                        state.gpr_cache[i].occupant = None;
                    }
                }
            }
            if fixed_def_xmm_mask != 0 {
                for i in 0..state.xmm_cache.len() {
                    if (fixed_def_xmm_mask & (1u16 << state.xmm_cache[i].xreg.index())) != 0 {
                        state.flush_xmm_slot(i, &mut out);
                        state.xmm_cache[i].occupant = None;
                    }
                }
            }

            let mut pinned_gpr = fixed_gpr_mask;
            let mut pinned_xmm = fixed_xmm_mask;

            // Load/pin virtual uses.
            let mut use_gpr_map: Vec<(VReg, PReg)> = Vec::with_capacity(use_gprs.len());
            for v in use_gprs {
                let pr = state.load_gpr_use(v, &mut pinned_gpr, &mut out);
                use_gpr_map.push((v, pr));
            }
            let mut use_xmm_map: Vec<(VReg, XmmReg)> = Vec::with_capacity(use_xmms.len());
            for v in use_xmms {
                let xr = state.load_xmm_use(v, &mut pinned_xmm, &mut out);
                use_xmm_map.push((v, xr));
            }

            // Allocate fresh distinct registers for every virtual def (prevents all EarlyDef hazards).
            let mut def_gpr_map: Vec<(VReg, usize, PReg)> = Vec::with_capacity(def_gprs.len());
            for d in def_gprs {
                let idx = state.alloc_gpr_slot(pinned_gpr, &mut out);
                let pr = state.gpr_cache[idx].preg;
                state.mark_gpr(pr);
                pinned_gpr |= 1u16 << (pr as u8);
                def_gpr_map.push((d, idx, pr));
            }
            let mut def_xmm_map: Vec<(VReg, usize, XmmReg)> = Vec::with_capacity(def_xmms.len());
            for d in def_xmms {
                let idx = state.alloc_xmm_slot(pinned_xmm, &mut out);
                let xr = state.xmm_cache[idx].xreg;
                pinned_xmm |= 1u16 << xr.index();
                def_xmm_map.push((d, idx, xr));
            }

            // Rewrite virtual operands in place.
            if !use_gpr_map.is_empty() {
                rewrite_inst_uses(&mut inst, |r| {
                    if let Reg::Virt(v) = *r
                        && let Some(&(_, pr)) = use_gpr_map.iter().find(|&&(uv, _)| uv == v)
                    {
                        *r = Reg::Phys(pr);
                    }
                });
            }
            if !def_gpr_map.is_empty() {
                rewrite_inst_defs(&mut inst, |r| {
                    if let Reg::Virt(v) = *r
                        && let Some(&(_, _, pr)) = def_gpr_map.iter().find(|&&(dv, _, _)| dv == v)
                    {
                        *r = Reg::Phys(pr);
                    }
                });
            }
            if !use_xmm_map.is_empty() {
                rewrite_inst_uses_xmm(&mut inst, |x| {
                    if let XmmOperand::Virt(v) = *x
                        && let Some(&(_, xr)) = use_xmm_map.iter().find(|&&(uv, _)| uv == v)
                    {
                        *x = XmmOperand::Phys(xr);
                    }
                });
            }
            if !def_xmm_map.is_empty() {
                rewrite_inst_defs_xmm(&mut inst, |x| {
                    if let XmmOperand::Virt(v) = *x
                        && let Some(&(_, _, xr)) = def_xmm_map.iter().find(|&&(dv, _, _)| dv == v)
                    {
                        *x = XmmOperand::Phys(xr);
                    }
                });
            }

            // Mirror `apply_inst_allocs`: unary and bitmask `Simd128Xmm` leave
            // dummy `rhs` (and `dst` for bitmask) skipped by `visit/rewrite_inst_*_xmm`,
            // while `encode_x86_64` calls `.to_phys()` on all three fields.
            if let MInst::Simd128Xmm {
                op, dst, lhs, rhs, ..
            } = &mut inst
            {
                if op.is_bitmask() {
                    *dst = *lhs;
                    *rhs = *lhs;
                } else if op.is_unary() {
                    *rhs = *lhs;
                }
            }

            out.push(inst);

            // Commit new dirty definitions into the block-local cache (invalidating any stale copy).
            for (d, idx, _) in def_gpr_map {
                for slot in &mut state.gpr_cache {
                    if slot.occupant.is_some_and(|(ov, _)| ov == d) {
                        slot.occupant = None;
                    }
                }
                state.gpr_cache[idx].occupant = Some((d, true));
            }
            for (d, idx, _) in def_xmm_map {
                let vec128 = state.is_vec128[d.0 as usize];
                for slot in &mut state.xmm_cache {
                    if slot.occupant.is_some_and(|(ov, _, _)| ov == d) {
                        slot.occupant = None;
                    }
                }
                state.xmm_cache[idx].occupant = Some((d, true, vec128));
            }
        }

        // Flush any dirty cached values at block fallthrough end.
        state.flush_and_clear_all(&mut out);
        blk.insts = out;
    }

    // 5. Compute exact callee-saved register list for prologue/epilogue.
    let all_touched = state.touched_gprs | extra_preserved_mask;
    let mut used_callee = Vec::new();
    for bit in 0..16u8 {
        if (all_touched & (1u16 << bit)) == 0 {
            continue;
        }
        let pr = PReg::from_u8(bit);
        let must_save = if is_cold_preserve_most {
            !matches!(pr, PReg::Rax | PReg::R11 | PReg::Rsp | PReg::Rbp)
        } else {
            matches!(
                pr,
                PReg::Rbx | PReg::R12 | PReg::R13 | PReg::R14 | PReg::R15
            )
        };
        if must_save {
            used_callee.push(pr);
        }
    }
    used_callee.sort_by_key(|r| *r as u8);
    let callee_saved_used = used_callee.len() as u32;
    mfunc.used_callee_saved = used_callee;

    RegAllocStats {
        vregs_total: nv as u32,
        vregs_in_regs: 0,
        vregs_rematerialized: 0,
        vregs_spilled: spilled_count,
        callee_saved_used,
    }
}
