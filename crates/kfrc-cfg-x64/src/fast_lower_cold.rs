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
use crate::ra_bridge::expand_fixed_ops;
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
    mfunc.max_local_slot_align <= 16
        && !matches!(mfunc.calling_conv, CallingConv::WideMultiRegReturn { .. })
        && !mfunc.uses_wide_vectors()
        && !mfunc.blocks.iter().flat_map(|block| &block.insts).any(|inst| {
            matches!(inst, MInst::InlineAsm { .. } | MInst::InlineAsmRendered(_) | MInst::DivRem { .. })
        })
}

/// Only memory transfers, scratch choices and register numbers depend on
/// the register file. Keep the two machine operand types separate.
trait Physical: Copy {
    type Operand: Copy + Eq;

    const SCRATCH: Self;
    const TEMP_BYTES: i32;
    fn bit(self) -> u16;
    fn operand(self) -> Self::Operand;
    fn split(op: Self::Operand) -> Location<Self>;
    fn load(self, mem: MemOp, wide: bool) -> MInst;
    fn store(self, mem: MemOp, wide: bool) -> MInst;
    fn copy(self, src: Self) -> MInst;
}

#[derive(Clone, Copy)]
enum Location<R> {
    Reg(R),
    Home(VReg),
    Temp(i32),
}

impl Physical for PReg {
    type Operand = Reg;
    const SCRATCH: Self = PReg::R10;
    const TEMP_BYTES: i32 = 8;

    fn bit(self) -> u16 {
        1 << self as u8
    }

    fn operand(self) -> Reg {
        Reg::Phys(self)
    }

    fn split(op: Reg) -> Location<Self> {
        match op {
            Reg::Phys(p) => Location::Reg(p),
            Reg::Virt(v) => Location::Home(v),
        }
    }

    fn load(self, mem: MemOp, _: bool) -> MInst {
        MInst::load(self, mem, 8)
    }

    fn store(self, mem: MemOp, _: bool) -> MInst {
        MInst::store(mem, self, 8)
    }

    fn copy(self, src: Self) -> MInst {
        MInst::mov(self, src)
    }
}

impl Physical for XmmReg {
    type Operand = XmmOperand;
    const SCRATCH: Self = XmmReg(14);
    const TEMP_BYTES: i32 = 16;

    fn bit(self) -> u16 {
        1 << self.index()
    }

    fn operand(self) -> XmmOperand {
        XmmOperand::Phys(self)
    }

    fn split(op: XmmOperand) -> Location<Self> {
        match op {
            XmmOperand::Phys(p) => Location::Reg(p),
            XmmOperand::Virt(v) => Location::Home(v),
        }
    }

    fn load(self, mem: MemOp, wide: bool) -> MInst {
        if wide {
            MInst::LoadXmm128 { xmm: self.operand(), mem }
        } else {
            MInst::LoadFloat { dst: self.operand(), mem, is_f32: false }
        }
    }

    fn store(self, mem: MemOp, wide: bool) -> MInst {
        if wide {
            MInst::StoreXmm128 { xmm: self.operand(), mem }
        } else {
            MInst::StoreFloat { src: self.operand(), mem, is_f32: false }
        }
    }

    fn copy(self, src: Self) -> MInst {
        MInst::MovXmm { dst: self.operand(), src: src.operand() }
    }
}

struct Frame {
    home_disp: Vec<i32>,
    is_vec128: Vec<bool>,
    copy_tmp_disp: i32,
}

fn stack(disp: i32) -> MemOp {
    MemOp::base_disp(Reg::Phys(PReg::Rbp), disp)
}

impl Frame {
    fn home(&self, v: VReg) -> (MemOp, bool) {
        let i = v.0 as usize;
        (stack(self.home_disp[i]), self.is_vec128[i])
    }

    fn transfer<R: Physical>(&self, dst: Location<R>, src: Location<R>, out: &mut Vec<MInst>) {
        use Location::{Home, Reg, Temp};
        let memory = |loc: Location<R>| match loc {
            Home(v) => self.home(v),
            Temp(disp) => (stack(disp), true),
            Reg(_) => unreachable!(),
        };
        match (dst, src) {
            (Reg(d), Reg(s)) => out.push(d.copy(s)),
            (Reg(d), src) => {
                let (mem, wide) = memory(src);
                out.push(d.load(mem, wide));
            }
            (dst, Reg(s)) => {
                let (mem, wide) = memory(dst);
                out.push(s.store(mem, wide));
            }
            (dst, src) => {
                let (from, mut read_wide) = memory(src);
                let (to, mut write_wide) = memory(dst);
                // A direct home-to-home move preserves the larger payload.
                // Staging always saves an entire XMM but the home access
                // must stay scalar for a scalar's eight-byte slot.
                if matches!((dst, src), (Home(_), Home(_))) {
                    read_wide |= write_wide;
                    write_wide = read_wide;
                }
                out.push(R::SCRATCH.load(from, read_wide));
                out.push(R::SCRATCH.store(to, write_wide));
            }
        }
    }
}

#[derive(Default)]
struct Operands {
    uses: Vec<(VReg, usize)>,
    defs: Vec<(VReg, usize)>,
    pinned: u16,
    clobbered: u16,
}

impl Operands {
    fn record<R: Physical>(&mut self, op: R::Operand, def: bool) {
        match R::split(op) {
            Location::Reg(reg) => {
                self.pinned |= reg.bit();
                if def {
                    self.clobbered |= reg.bit();
                }
            }
            Location::Home(v) => {
                let list = if def { &mut self.defs } else { &mut self.uses };
                if !list.iter().any(|&(other, _)| v == other) {
                    list.push((v, 0));
                }
            }
            Location::Temp(_) => unreachable!(),
        }
    }
}

struct Cache<R, const N: usize> {
    pool: [R; N],
    slots: [Option<(VReg, bool)>; N],
    next: usize,
    touched: u16,
}

impl<R: Physical, const N: usize> Cache<R, N> {
    fn new(pool: [R; N]) -> Self {
        Self { pool, slots: [None; N], next: 0, touched: 0 }
    }

    fn evict(&mut self, idx: usize, frame: &Frame, out: &mut Vec<MInst>) {
        if let Some((v, true)) = self.slots[idx].take() {
            let (mem, wide) = frame.home(v);
            out.push(self.pool[idx].store(mem, wide));
        }
    }

    fn flush(&mut self, mask: u16, frame: &Frame, out: &mut Vec<MInst>) {
        if mask != 0 {
            for i in 0..N {
                if mask & self.pool[i].bit() != 0 {
                    self.evict(i, frame, out);
                }
            }
        }
    }

    /// Prefer an empty slot in pool order. Among occupied slots prefer
    /// clean ones and break ties in round-robin order.
    fn allocate(&mut self, pinned: u16, frame: &Frame, out: &mut Vec<MInst>) -> usize {
        for i in 0..N {
            if self.slots[i].is_none() && pinned & self.pool[i].bit() == 0 {
                return i;
            }
        }
        let mut first = None;
        for k in 0..N {
            let i = (self.next + k) % N;
            if pinned & self.pool[i].bit() != 0 {
                continue;
            }
            first.get_or_insert(i);
            if matches!(self.slots[i], Some((_, false))) {
                first = Some(i);
                break;
            }
        }
        let i = first.expect("cold instruction exceeds the available register pool");
        self.evict(i, frame, out);
        self.next = (i + 1) % N;
        i
    }

    fn load_uses(&mut self, ops: &mut Operands, frame: &Frame, out: &mut Vec<MInst>) {
        for (v, idx) in &mut ops.uses {
            *idx = (0..N).find(|&i| {
                self.slots[i].is_some_and(|(other, _)| other == *v)
                    && ops.pinned & self.pool[i].bit() == 0
            }).unwrap_or_else(|| {
                let i = self.allocate(ops.pinned, frame, out);
                let reg = self.pool[i];
                let (mem, wide) = frame.home(*v);
                out.push(reg.load(mem, wide));
                self.touched |= reg.bit();
                self.slots[i] = Some((*v, false));
                i
            });
            ops.pinned |= self.pool[*idx].bit();
        }
    }

    fn define(&mut self, ops: &mut Operands, frame: &Frame, out: &mut Vec<MInst>) {
        for (_, idx) in &mut ops.defs {
            *idx = self.allocate(ops.pinned, frame, out);
            let bit = self.pool[*idx].bit();
            ops.pinned |= bit;
            self.touched |= bit;
        }
        // Invalidate old copies only after all victims have been selected.
        for &(v, idx) in &ops.defs {
            for slot in &mut self.slots {
                if slot.is_some_and(|(other, _)| other == v) {
                    *slot = None;
                }
            }
            self.slots[idx] = Some((v, true));
        }
    }

    fn rewrite(&self, op: &mut R::Operand, assigned: &[(VReg, usize)]) {
        if let Location::Home(v) = R::split(*op)
            && let Some(&(_, i)) = assigned.iter().find(|&&(other, _)| other == v)
        {
            *op = self.pool[i].operand();
        }
    }

    fn parallel_copy(
        &mut self,
        pairs: &[(R::Operand, R::Operand)],
        frame: &Frame,
        out: &mut Vec<MInst>,
    ) {
        self.flush(u16::MAX, frame, out);
        if pairs.is_empty() {
            return;
        }
        self.touched |= R::SCRATCH.bit();
        if pairs.len() > 1 && pairs.iter().any(|&(_, s)| pairs.iter().any(|&(d, _)| s == d)) {
            let temp = |k: usize| Location::<R>::Temp(frame.copy_tmp_disp - k as i32 * R::TEMP_BYTES);
            for (k, &(_, src)) in pairs.iter().enumerate() {
                frame.transfer(temp(k), R::split(src), out);
            }
            for (k, &(dst, _)) in pairs.iter().enumerate() {
                frame.transfer(R::split(dst), temp(k), out);
            }
        } else {
            for &(dst, src) in pairs {
                if dst != src {
                    frame.transfer(R::split(dst), R::split(src), out);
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
            let bytes = match inst {
                MInst::ParallelCopy(pairs) if pairs.len() > 1 => pairs.len() as u32 * 8,
                MInst::ParallelCopyXmm(pairs) if pairs.len() > 1 => pairs.len() as u32 * 16,
                _ => 0,
            };
            max_copy_bytes = max_copy_bytes.max(bytes);
            let mut gpr = |r| {
                if let Reg::Virt(v) = r {
                    vreg_used[v.0 as usize] = true;
                }
            };
            inst.for_each_use_reg(&mut gpr);
            inst.for_each_def_reg(gpr);
            let mut xmm = |r| {
                if let XmmOperand::Virt(v) = r {
                    let i = v.0 as usize;
                    vreg_used[i] = true;
                    if matches!(
                        inst,
                        MInst::Simd128Xmm { .. }
                            | MInst::LoadXmm128 { .. }
                            | MInst::StoreXmm128 { .. }
                            | MInst::MovHiToXmm { .. }
                            | MInst::MovHiFromXmm { .. }
                    ) {
                        is_vec128[i] = true;
                    }
                }
            };
            inst.for_each_use_xmm(&mut xmm);
            inst.for_each_def_xmm(xmm);
        }
    }
    for &v in mfunc.entry_bindings.keys().chain(mfunc.entry_bindings_xmm.keys()) {
        if let Some(used) = vreg_used.get_mut(v.0 as usize) {
            *used = true;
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
    let frame = Frame { home_disp, is_vec128, copy_tmp_disp };
    let mut gprs = Cache::new(GPR_POOL);
    let mut xmms = Cache::new(XMM_POOL);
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
                    gprs.parallel_copy(&pairs, &frame, &mut out);
                    continue;
                }
                MInst::ParallelCopyXmm(pairs) => {
                    xmms.parallel_copy(&pairs, &frame, &mut out);
                    continue;
                }
                MInst::SlotAddr { dst, slot_offset } => {
                    // Lower `SlotAddr` to `Lea [rbp + slot_offset]` (matching `ra_bridge`;
                    // `encode_x86_64` treats raw `SlotAddr` as a no-op).
                    inst = MInst::lea(dst, MemOp::base_disp(Reg::Phys(PReg::Rbp), slot_offset));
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
                gprs.flush(u16::MAX, &frame, &mut out);
                xmms.flush(u16::MAX, &frame, &mut out);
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
                inst.for_each_def_reg(|r| {
                    if let Reg::Phys(pr) = r {
                        extra_preserved_mask |= 1u16 << (pr as u8);
                    }
                });
            }

            let mut g = Operands::default();
            let mut x = Operands::default();
            inst.for_each_use_reg(|r| g.record::<PReg>(r, false));
            inst.for_each_def_reg(|r| g.record::<PReg>(r, true));
            inst.for_each_use_xmm(|r| x.record::<XmmReg>(r, false));
            inst.for_each_def_xmm(|r| x.record::<XmmReg>(r, true));

            // Flush physical definitions before allocating uses. Keep the
            // same spill and reload order even for mixed-bank operations.
            gprs.flush(g.clobbered, &frame, &mut out);
            xmms.flush(x.clobbered, &frame, &mut out);
            gprs.load_uses(&mut g, &frame, &mut out);
            xmms.load_uses(&mut x, &frame, &mut out);
            gprs.define(&mut g, &frame, &mut out);
            xmms.define(&mut x, &frame, &mut out);
            if !g.uses.is_empty() {
                inst.for_each_use_reg_mut(|r| gprs.rewrite(r, &g.uses));
            }
            if !g.defs.is_empty() {
                inst.for_each_def_reg_mut(|r| gprs.rewrite(r, &g.defs));
            }
            if !x.uses.is_empty() {
                inst.for_each_use_xmm_mut(|r| xmms.rewrite(r, &x.uses));
            }
            if !x.defs.is_empty() {
                inst.for_each_def_xmm_mut(|r| xmms.rewrite(r, &x.defs));
            }

            // Mirror `apply_inst_allocs`: unary and bitmask `Simd128Xmm` leave
            // dummy `rhs` (and `dst` for bitmask) skipped by `for_each_*_xmm`,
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
        }

        // Flush any dirty cached values at block fallthrough end.
        gprs.flush(u16::MAX, &frame, &mut out);
        xmms.flush(u16::MAX, &frame, &mut out);
        blk.insts = out;
    }

    // 5. Compute exact callee-saved register list for prologue/epilogue.
    let all_touched = gprs.touched | extra_preserved_mask;
    let mut used_callee = Vec::new();
    for bit in 0..16u8 {
        if (all_touched & (1u16 << bit)) == 0 {
            continue;
        }
        let pr = PReg::from_u8(bit);
        let must_save = if is_cold_preserve_most {
            !matches!(pr, PReg::Rax | PReg::R11 | PReg::Rsp | PReg::Rbp)
        } else {
            PReg::CALLEE_SAVED.contains(&pr)
        };
        if must_save {
            used_callee.push(pr);
        }
    }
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

#[test]
fn staging_a_scalar_cycle_preserves_adjacent_homes() {
    let frame = Frame {
        home_disp: vec![-8, -16],
        is_vec128: vec![false, false],
        copy_tmp_disp: -32,
    };
    let mut cache = Cache::new(XMM_POOL);
    let [a, b] = [VReg(0), VReg(1)].map(XmmOperand::Virt);
    let mut out = Vec::new();
    cache.parallel_copy(&[(a, b), (b, a)], &frame, &mut out);
    assert!(matches!(out.as_slice(), [
        MInst::LoadFloat { mem: MemOp { disp: -16, .. }, is_f32: false, .. },
        MInst::StoreXmm128 { mem: MemOp { disp: -32, .. }, .. },
        MInst::LoadFloat { mem: MemOp { disp: -8, .. }, is_f32: false, .. },
        MInst::StoreXmm128 { mem: MemOp { disp: -48, .. }, .. },
        MInst::LoadXmm128 { mem: MemOp { disp: -32, .. }, .. },
        MInst::StoreFloat { mem: MemOp { disp: -8, .. }, is_f32: false, .. },
        MInst::LoadXmm128 { mem: MemOp { disp: -48, .. }, .. },
        MInst::StoreFloat { mem: MemOp { disp: -16, .. }, is_f32: false, .. },
    ]));
}
