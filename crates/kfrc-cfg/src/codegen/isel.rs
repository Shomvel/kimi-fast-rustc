//! Direct L-IR → x86-64 Instruction Selection with Cold-Path Reordering (Issue #24 P0.5).
//!
//! Zero intermediate Cranelift/LLVM IR layer: directly lowers flat L-IR into compact x86-64
//! machine virtual instructions (`MInst`), applying:
//! 1. **Hot/Cold Block Layout**: Hot blocks stay contiguous in RPO with fallthrough jump
//!    elision; all `is_cold` blocks (traps/panics/unlikely errors) are pushed to the tail.
//! 2. **Fused Compare-and-Branch**: `BinOp(Cmp)` feeding `Terminator::Branch` emits a single
//!    `Cmp + Jcc` instead of materializing a boolean via `setcc` + `test`.
//! 3. **Addressing-Mode Fusion**: Folds `FieldAddr` / `IndexAddr` + `Load`/`Store` into
//!    native x86-64 `[base + idx*scale + disp]` SIB memory operands.
//! 4. **Custom Internal ABI**: Supports `SysV`, `InternalFast` (4 return GPRs), and
//!    `DualChannelResult` (`Ok` payload in `rax`, tag in `rdx`).

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{BinaryOp, CastKind, PassMode, TypeOracle, UnaryOp};

use crate::abi::{INTERNAL_FAST_RET_REGS, SYSV_ARG_REGS, SYSV_RET_REGS};
use crate::ir::{
    BlockId, CallingConv, ConstData, Function, JumpTarget, Opcode, Terminator, ValueId,
    decode_binop, decode_cast, decode_unop,
};
use crate::summary::FuncTier;

/// Virtual register before register allocation (`VReg(0..)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VReg(pub u32);

/// Physical x86-64 64-bit GPR encoding (matches Intel/AMD hardware register numbers 0..15).
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PReg {
    Rax = 0,
    Rcx = 1,
    Rdx = 2,
    Rbx = 3,
    Rsp = 4,
    Rbp = 5,
    Rsi = 6,
    Rdi = 7,
    R8 = 8,
    R9 = 9,
    R10 = 10,
    R11 = 11,
    R12 = 12,
    R13 = 13,
    R14 = 14,
    R15 = 15,
}

impl PReg {
    pub const fn from_u8(v: u8) -> Self {
        match v & 15 {
            0 => Self::Rax,
            1 => Self::Rcx,
            2 => Self::Rdx,
            3 => Self::Rbx,
            4 => Self::Rsp,
            5 => Self::Rbp,
            6 => Self::Rsi,
            7 => Self::Rdi,
            8 => Self::R8,
            9 => Self::R9,
            10 => Self::R10,
            11 => Self::R11,
            12 => Self::R12,
            13 => Self::R13,
            14 => Self::R14,
            _ => Self::R15,
        }
    }

    pub const fn is_callee_saved(self) -> bool {
        matches!(
            self,
            Self::Rbx | Self::Rbp | Self::R12 | Self::R13 | Self::R14 | Self::R15
        )
    }

    /// Allocatable registers (reserving `Rsp`, `Rbp`, and `R11` as parallel-copy/spill scratch).
    pub const ALLOCATABLE: [PReg; 13] = [
        PReg::Rax,
        PReg::Rcx,
        PReg::Rdx,
        PReg::Rsi,
        PReg::Rdi,
        PReg::R8,
        PReg::R9,
        PReg::R10,
        PReg::Rbx,
        PReg::R12,
        PReg::R13,
        PReg::R14,
        PReg::R15,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CondCode {
    E,
    Ne,
    L,
    Le,
    G,
    Ge,
    B,
    Be,
    A,
    Ae,
}

impl CondCode {
    pub const fn invert(self) -> Self {
        match self {
            Self::E => Self::Ne,
            Self::Ne => Self::E,
            Self::L => Self::Ge,
            Self::Le => Self::G,
            Self::G => Self::Le,
            Self::Ge => Self::L,
            Self::B => Self::Ae,
            Self::Be => Self::A,
            Self::A => Self::Be,
            Self::Ae => Self::B,
        }
    }
}

/// Operand of a virtual/machine instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reg {
    Virt(VReg),
    Phys(PReg),
}

/// x86-64 memory operand `[base + index * scale + disp]` (or `[rbp - frame_off]` for slots).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemOp {
    pub base: Reg,
    pub index: Option<(Reg, u8)>, // scale in {1, 2, 4, 8}
    pub disp: i32,
}

impl MemOp {
    pub const fn base_disp(base: Reg, disp: i32) -> Self {
        Self {
            base,
            index: None,
            disp,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AluOp {
    Add,
    Sub,
    Imul,
    And,
    Or,
    Xor,
    Shl,
    Shr,
    Sar,
}

/// Compact x86-64 virtual/physical machine instruction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MInst {
    MovImm { dst: Reg, imm: i64 },
    Mov { dst: Reg, src: Reg },
    /// Compact 32-bit zero-extending register move (`movl r32, r32`, 2B vs 3B `movq`).
    Mov32 { dst: Reg, src: Reg },
    AluRR { op: AluOp, dst: Reg, lhs: Reg, rhs: Reg, is_32: bool },
    AluRI { op: AluOp, dst: Reg, lhs: Reg, imm: i32, is_32: bool },
    UnaryNeg { dst: Reg, src: Reg, is_32: bool },
    UnaryNot { dst: Reg, src: Reg, is_32: bool },
    Div { dst: Reg, lhs: Reg, rhs: Reg, signed: bool, is_rem: bool },
    CmpRR { lhs: Reg, rhs: Reg, is_32: bool },
    CmpRI { lhs: Reg, imm: i32, is_32: bool },
    /// Bit-test immediate (`test reg, imm`), fusing `(x & imm) == 0 / != 0` without scratch regs!
    TestRI { lhs: Reg, imm: i32, is_32: bool },
    /// Memory-operand comparison (`cmp [mem], reg` if `mem_is_lhs`, else `cmp reg, [mem]`).
    CmpRM { reg: Reg, mem: MemOp, mem_is_lhs: bool, is_32: bool },
    /// Direct memory-immediate comparison (`cmp [mem], imm`).
    CmpMI { mem: MemOp, imm: i32, is_32: bool },
    /// Memory-operand ALU (`op dst, [mem]`, for Add/Sub/And/Or/Xor).
    AluRM { op: AluOp, dst: Reg, mem: MemOp, is_32: bool },
    SetCc { dst: Reg, cc: CondCode },
    CMov { dst: Reg, cc: CondCode, src: Reg, fallback: Reg, is_32: bool },
    Load { dst: Reg, mem: MemOp, bytes: u8 },
    Store { mem: MemOp, src: Reg, bytes: u8 },
    /// Direct immediate-to-memory store (`mov [mem], imm32/imm16/imm8`), avoiding scratch regs!
    StoreImm { mem: MemOp, imm: i32, bytes: u8 },
    Lea { dst: Reg, mem: MemOp },
    LeaSymbol { dst: Reg, symbol: String, addend: i64, is_tls: bool },
    /// Load/store to an explicitly allocated local frame slot offset (`[rbp - offset]`).
    SlotAddr { dst: Reg, slot_offset: i32 },
    CallDirect { symbol: String, args: Vec<Reg>, ret: Option<Reg>, ret2: Option<Reg> },
    /// Sibling tail call (`jmp symbol`) when caller has zero local frame (`local_frame_bytes == 0`).
    TailCallDirect { symbol: String, args: Vec<Reg> },
    CallIndirect { target: Reg, args: Vec<Reg>, ret: Option<Reg> },
    /// Parallel copy emitted for CFG block-argument edges before branching.
    ParallelCopy(Vec<(Reg, Reg)>),
    Jmp { target: u32 },
    Jcc { cc: CondCode, target: u32 },
    Ret { ret_regs: Vec<PReg> },
    /// Hardware memory fence (`mfence`, 3 bytes: `0f ae f0`), zero register clobbers!
    MFence,
    Trap,
    Nop,
}

#[derive(Clone, Debug)]
pub struct MBlock {
    pub label: u32,
    pub loop_depth: u16,
    pub is_cold: bool,
    /// True if this block terminates by diverging (`Trap`/`Unreachable` or diverging panic call)
    /// and never returns to any hot block — so calls inside it never force hot values to spill!
    pub is_diverging: bool,
    pub insts: Vec<MInst>,
}

/// Machine-level function ready for tiered register allocation and binary encoding.
#[derive(Clone, Debug)]
pub struct MFunc {
    pub symbol: String,
    pub tier: FuncTier,
    pub calling_conv: CallingConv,
    pub blocks: Vec<MBlock>,
    pub vreg_count: u32,
    /// Constant values associated with VRegs for zero-spill constant rematerialization!
    pub remat_consts: HashMap<VReg, i64>,
    /// Physical register hints for ABI parameters / returns / copy coalescing.
    pub reg_hints: HashMap<VReg, PReg>,
    /// Total byte size of user local stack slots (before regalloc spill slots).
    pub local_frame_bytes: u32,
    /// Populated by register allocator: callee-saved registers to preserve.
    pub used_callee_saved: Vec<PReg>,
    /// Total final stack frame size (16-byte aligned).
    pub total_frame_bytes: u32,
    /// True if function contains any Call instruction (affects red-zone / stack alignment).
    pub has_calls: bool,
}

/// Lower a verified Layout-stage `Function` directly into x86-64 `MFunc` (no Cranelift!).
pub fn select_instructions(func: &Function) -> MFunc {
    let tier = if func.has_loops {
        FuncTier::HotLoop
    } else {
        FuncTier::FastScalar
    };

    let mut isel = IselCtx {
        func,
        val_to_vreg: vec![None; func.insts.len()],
        val_to_vreg_hi: vec![None; func.insts.len()],
        slot_offsets: Vec::with_capacity(func.slots.len()),
        next_vreg: 0,
        remat_consts: HashMap::default(),
        reg_hints: HashMap::default(),
        local_frame_bytes: 0,
        has_calls: false,
    };

    // Order blocks: HOT blocks first in RPO, COLD blocks pushed to the tail!
    let rpo = func.compute_rpo();

    // Assign frame offsets to live materialized StackSlots using interval coloring so
    // non-overlapping local temporaries share `[rbp - off]` slots (keeping offsets in disp8!).
    assign_colored_slot_offsets(func, &rpo, &mut isel.slot_offsets, &mut isel.local_frame_bytes);

    // Pre-allocate VRegs for all entry parameters and block params so cross-block uses resolve.
    // Respect `PassMode::Ignore` (0 ABI regs) and `PassMode::Pair | ScalarPair` (2 ABI regs: lo + hi)!
    let mut abi_reg_idx = 0usize;
    for (i, &pv) in func.param_values.iter().enumerate() {
        let mode = func.abi.args.get(i).copied().unwrap_or(PassMode::Direct);
        let vr = isel.alloc_vreg();
        isel.val_to_vreg[pv.index()] = Some(vr);
        if mode == PassMode::Ignore {
            continue;
        }
        if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
            isel.reg_hints.insert(vr, PReg::from_u8(pr));
        }
        abi_reg_idx += 1;
        if matches!(mode, PassMode::Pair | PassMode::ScalarPair(_)) {
            let hi = isel.alloc_vreg();
            isel.val_to_vreg_hi[pv.index()] = Some(hi);
            if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                isel.reg_hints.insert(hi, PReg::from_u8(pr));
            }
            abi_reg_idx += 1;
        }
    }
    for block in &func.blocks {
        for &bp in &block.params {
            let vr = isel.alloc_vreg();
            isel.val_to_vreg[bp.index()] = Some(vr);
            // Allocate a second VReg for 2-word SSA block parameters (`&str`, `&[T]`,
            // `Option<usize>`, `Result<T, E>`, 16-byte tuples) so high words never drop across merges!
            if func
                .types
                .size_align(func.ty(bp))
                .is_some_and(|sa| sa.size > 8 && sa.size <= 16)
            {
                let hi = isel.alloc_vreg();
                isel.val_to_vreg_hi[bp.index()] = Some(hi);
            }
        }
    }

    let mut ordered_blocks: Vec<BlockId> = Vec::with_capacity(rpo.len());
    for &bb in &rpo {
        if !func.blocks[bb.index()].is_cold {
            ordered_blocks.push(bb);
        }
    }
    for &bb in &rpo {
        if func.blocks[bb.index()].is_cold {
            ordered_blocks.push(bb);
        }
    }

    let mut mblocks = Vec::with_capacity(ordered_blocks.len());
    for (pos, &bb) in ordered_blocks.iter().enumerate() {
        let fallthrough = ordered_blocks.get(pos + 1).copied();
        let mb = isel.lower_block(bb, pos == 0, fallthrough);
        mblocks.push(mb);
    }

    let mut mfunc = MFunc {
        symbol: func.symbol.clone(),
        tier,
        calling_conv: func.calling_conv,
        blocks: mblocks,
        vreg_count: isel.next_vreg,
        remat_consts: isel.remat_consts,
        reg_hints: isel.reg_hints,
        local_frame_bytes: isel.local_frame_bytes,
        used_callee_saved: Vec::new(),
        total_frame_bytes: align_up(isel.local_frame_bytes, 16),
        has_calls: isel.has_calls,
    };
    eliminate_dead_vreg_defs(&mut mfunc);
    merge_identical_tail_blocks(&mut mfunc);
    mfunc
}

/// Color non-overlapping local `StackSlot` lifetimes into shared `[rbp - off]` frame intervals!
/// Shrinks multi-temporary frames (e.g. sequential `?` error slots in parsers) by 4x-8x,
/// turning 4-byte `disp32` `[rbp-0x1b0]` accesses into 1-byte `disp8` `[rbp-0x18]`.
fn assign_colored_slot_offsets(
    func: &Function,
    rpo: &[BlockId],
    slot_offsets: &mut Vec<i32>,
    local_frame_bytes: &mut u32,
) {
    let n_slots = func.slots.len();
    slot_offsets.resize(n_slots, 0);
    if n_slots == 0 {
        return;
    }

    // Track which slot(s) each SSA value derives from via `SlotAddr`/`Copy`/`FieldAddr`/`IndexAddr`.
    let mut val_slot: Vec<Option<usize>> = vec![None; func.insts.len()];
    let mut slot_min = vec![usize::MAX; n_slots];
    let mut slot_max = vec![0usize; n_slots];
    let mut slot_escaped = vec![false; n_slots];
    let n_rpo = rpo.len();

    for (ri, &bb) in rpo.iter().enumerate() {
        let block = &func.blocks[bb.index()];
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        val_slot[v.index()] = Some(si);
                        slot_min[si] = slot_min[si].min(ri);
                        slot_max[si] = slot_max[si].max(ri);
                    }
                }
                Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr => {
                    if let Some(si) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some(si);
                        slot_min[si] = slot_min[si].min(ri);
                        slot_max[si] = slot_max[si].max(ri);
                    }
                }
                Opcode::Load => {
                    if let Some(si) = val_slot[rec.a as usize] {
                        slot_min[si] = slot_min[si].min(ri);
                        slot_max[si] = slot_max[si].max(ri);
                    }
                }
                Opcode::Store => {
                    if let Some(si) = val_slot[rec.a as usize] {
                        slot_min[si] = slot_min[si].min(ri);
                        slot_max[si] = slot_max[si].max(ri);
                    }
                    if let Some(si) = val_slot[rec.b as usize] {
                        // Storing address of slot into memory -> conservatively live whole function!
                        slot_escaped[si] = true;
                    }
                }
                Opcode::Call | Opcode::CallIndirect => {
                    // Calls taking a slot pointer use it only at this block unless it escapes
                    // across blocks; conservatively mark function-wide if passed to a call
                    // unless single-block cold/epilogue, OR just record usage at `ri`?
                    // Wait: a callee could store `&slot` into another struct — conservatively
                    // mark call-passed slots as function-wide live if not pure!
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < val_slot.len()
                            && let Some(si) = val_slot[op.index()]
                        {
                            slot_escaped[si] = true;
                        }
                    });
                }
                _ => {
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < val_slot.len()
                            && let Some(si) = val_slot[op.index()]
                        {
                            slot_escaped[si] = true;
                        }
                    });
                }
            }
        }
        // Any slot passed across a terminator edge or returned is conservatively function-wide.
        if let Terminator::Return(Some(rv)) = block.term
            && let Some(si) = val_slot[rv.index()]
        {
            slot_escaped[si] = true;
        }
        block.term.for_each_target(|t| {
            for &arg in func.edge_arg_slice(t.args) {
                if let Some(si) = val_slot[arg.index()] {
                    slot_escaped[si] = true;
                }
            }
        });
    }

    // If a slot is touched inside any loop, extend its span conservatively across the whole
    // loop range (`0..n_rpo`) so back-edge re-entries never alias!
    for (ri, &bb) in rpo.iter().enumerate() {
        if func.blocks[bb.index()].loop_depth > 0 {
            for si in 0..n_slots {
                if slot_min[si] <= ri && ri <= slot_max[si] {
                    slot_escaped[si] = true;
                }
            }
        }
    }

    // Pack live slots greedily into `[start_off, end_off)` intervals in `[0, frame_size)`.
    // Each placed slot records `(min_ri, max_ri, low_byte, high_byte)`.
    let mut placed: Vec<(usize, usize, u32, u32)> = Vec::new();
    let mut order: Vec<usize> = (0..n_slots)
        .filter(|&si| func.slots[si].size > 0)
        .collect();
    // Place larger / wider-span slots first for tightest packing.
    order.sort_by_key(|&si| {
        let span = if slot_escaped[si] || func.slots[si].is_indirect_ret || slot_min[si] == usize::MAX {
            n_rpo
        } else {
            slot_max[si] - slot_min[si]
        };
        (std::cmp::Reverse(span), std::cmp::Reverse(func.slots[si].size))
    });

    for si in order {
        let slot = &func.slots[si];
        let align = slot.align.max(8);
        let size = align_up(slot.size.max(8), 8);
        let (s_min, s_max) = if slot_escaped[si]
            || slot.is_indirect_ret
            || slot_min[si] == usize::MAX
        {
            (0, n_rpo)
        } else {
            (slot_min[si], slot_max[si])
        };

        // Find lowest aligned byte offset `cand` that does not overlap any conflicting placed slot.
        let mut cand = 0u32;
        loop {
            cand = align_up(cand, align);
            let cand_end = cand + size;
            let mut conflict_end = None;
            for &(p_min, p_max, p_lo, p_hi) in &placed {
                let time_overlap = s_min <= p_max && p_min <= s_max;
                let space_overlap = cand < p_hi && p_lo < cand_end;
                if time_overlap && space_overlap {
                    conflict_end = Some(conflict_end.map_or(p_hi, |prev: u32| prev.max(p_hi)));
                }
            }
            if let Some(next) = conflict_end {
                cand = next;
            } else {
                placed.push((s_min, s_max, cand, cand_end));
                *local_frame_bytes = (*local_frame_bytes).max(cand_end);
                // Slot spans `[rbp - cand_end .. rbp - cand)`, so base pointer is `rbp - cand_end`.
                slot_offsets[si] = -(cand_end as i32);
                break;
            }
        }
    }
}

/// Merge identical terminating tail blocks (bare `Trap`, identical `Ret`, identical `TailCallDirect`,
/// or identical cold panic blocks) into one canonical block!
fn merge_identical_tail_blocks(mfunc: &mut MFunc) {
    if mfunc.blocks.len() < 2 {
        return;
    }
    let mut remap: HashMap<u32, u32> = HashMap::default();
    let mut seen: Vec<(u32, usize)> = Vec::new();
    for (bi, blk) in mfunc.blocks.iter().enumerate() {
        if bi == 0 {
            continue;
        }
        let prev_falls_through = !matches!(
            mfunc.blocks[bi - 1].insts.last(),
            Some(MInst::Jmp { .. } | MInst::Ret { .. } | MInst::Trap | MInst::TailCallDirect { .. })
        );
        if prev_falls_through {
            continue;
        }
        let is_self_contained_tail = matches!(
            blk.insts.last(),
            Some(MInst::Trap | MInst::Ret { .. } | MInst::TailCallDirect { .. } | MInst::Jmp { .. })
        );
        if !is_self_contained_tail || blk.insts.is_empty() || blk.insts.len() > 8 {
            continue;
        }
        if let Some(&(canon_lbl, _)) = seen
            .iter()
            .find(|&&(_, prev_bi)| mfunc.blocks[prev_bi].insts == blk.insts)
        {
            if blk.label != canon_lbl {
                remap.insert(blk.label, canon_lbl);
            }
        } else {
            seen.push((blk.label, bi));
        }
    }
    if remap.is_empty() {
        return;
    }
    for blk in &mut mfunc.blocks {
        for inst in &mut blk.insts {
            match inst {
                MInst::Jmp { target } | MInst::Jcc { target, .. } => {
                    if let Some(&c) = remap.get(target) {
                        *target = c;
                    }
                }
                _ => {}
            }
        }
    }
    mfunc.blocks.retain(|b| !remap.contains_key(&b.label));
}

/// Fast 2-pass post-ISel dead virtual register elimination:
/// strips every `MovImm`, `Mov`, `Alu*`, `SetCc`, `Lea`, `LeaSymbol`, `SlotAddr`, `Unary*`
/// whose destination `VReg` is never read (e.g., constants folded into `AluRI`/`CmpRI`
/// or `Assume` predicates). Iterates up to 3 sweeps to catch cascading dead chains.
fn eliminate_dead_vreg_defs(mfunc: &mut MFunc) {
    let n = mfunc.vreg_count as usize;
    if n == 0 {
        return;
    }
    let mut used = vec![false; n];
    for _ in 0..3 {
        used.fill(false);
        for blk in &mfunc.blocks {
            for inst in &blk.insts {
                mark_read_vregs(inst, &mut used);
            }
        }
        let mut removed_any = false;
        for blk in &mut mfunc.blocks {
            let before = blk.insts.len();
            blk.insts.retain(|inst| match pure_def_vreg(inst) {
                Some(vr) => used[vr.0 as usize],
                None => true,
            });
            if blk.insts.len() < before {
                removed_any = true;
            }
        }
        if !removed_any {
            break;
        }
    }
}

fn pure_def_vreg(inst: &MInst) -> Option<VReg> {
    let dst = match inst {
        MInst::MovImm { dst, .. }
        | MInst::Mov { dst, .. }
        | MInst::Mov32 { dst, .. }
        | MInst::AluRR { dst, .. }
        | MInst::AluRI { dst, .. }
        | MInst::UnaryNeg { dst, .. }
        | MInst::UnaryNot { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::CMov { dst, .. }
        | MInst::Lea { dst, .. }
        | MInst::LeaSymbol { dst, .. }
        | MInst::SlotAddr { dst, .. } => *dst,
        _ => return None,
    };
    match dst {
        Reg::Virt(v) => Some(v),
        Reg::Phys(_) => None,
    }
}

fn mark_read_vregs(inst: &MInst, used: &mut [bool]) {
    let mut mark = |r: Reg| {
        if let Reg::Virt(v) = r
            && (v.0 as usize) < used.len()
        {
            used[v.0 as usize] = true;
        }
    };
    match inst {
        MInst::Mov { src, .. }
        | MInst::Mov32 { src, .. }
        | MInst::UnaryNeg { src, .. }
        | MInst::UnaryNot { src, .. } => mark(*src),
        MInst::AluRR { lhs, rhs, .. }
        | MInst::Div { lhs, rhs, .. }
        | MInst::CmpRR { lhs, rhs, .. } => {
            mark(*lhs);
            mark(*rhs);
        }
        MInst::AluRI { lhs, .. } | MInst::CmpRI { lhs, .. } | MInst::TestRI { lhs, .. } => {
            mark(*lhs)
        }
        MInst::CMov { src, fallback, .. } => {
            mark(*src);
            mark(*fallback);
        }
        MInst::Load { mem, .. }
        | MInst::Lea { mem, .. }
        | MInst::StoreImm { mem, .. }
        | MInst::CmpMI { mem, .. } => {
            mark(mem.base);
            if let Some((ir, _)) = mem.index {
                mark(ir);
            }
        }
        MInst::CmpRM { reg, mem, .. } => {
            mark(*reg);
            mark(mem.base);
            if let Some((ir, _)) = mem.index {
                mark(ir);
            }
        }
        MInst::AluRM { dst, mem, .. } => {
            mark(*dst);
            mark(mem.base);
            if let Some((ir, _)) = mem.index {
                mark(ir);
            }
        }
        MInst::Store { mem, src, .. } => {
            mark(mem.base);
            if let Some((ir, _)) = mem.index {
                mark(ir);
            }
            mark(*src);
        }
        MInst::CallDirect { args, .. } | MInst::TailCallDirect { args, .. } => {
            for &a in args {
                mark(a);
            }
        }
        MInst::CallIndirect { target, args, .. } => {
            mark(*target);
            for &a in args {
                mark(a);
            }
        }
        MInst::ParallelCopy(pairs) => {
            for &(_, s) in pairs {
                mark(s);
            }
        }
        MInst::MovImm { .. }
        | MInst::SetCc { .. }
        | MInst::LeaSymbol { .. }
        | MInst::SlotAddr { .. }
        | MInst::Jmp { .. }
        | MInst::Jcc { .. }
        | MInst::Ret { .. }
        | MInst::MFence
        | MInst::Trap
        | MInst::Nop => {}
    }
}

struct IselCtx<'a> {
    func: &'a Function,
    val_to_vreg: Vec<Option<VReg>>,
    /// Optional second word VReg for `PackWords` / `ScalarPair` / `DualChannelResult` values.
    val_to_vreg_hi: Vec<Option<VReg>>,
    slot_offsets: Vec<i32>,
    next_vreg: u32,
    remat_consts: HashMap<VReg, i64>,
    reg_hints: HashMap<VReg, PReg>,
    local_frame_bytes: u32,
    has_calls: bool,
}

impl<'a> IselCtx<'a> {
    fn alloc_vreg(&mut self) -> VReg {
        let v = VReg(self.next_vreg);
        self.next_vreg += 1;
        v
    }

    fn vreg_of(&mut self, v: ValueId) -> VReg {
        if let Some(existing) = self.val_to_vreg[v.index()] {
            return existing;
        }
        let vr = self.alloc_vreg();
        self.val_to_vreg[v.index()] = Some(vr);
        vr
    }

    fn expand_call_args(&mut self, raw_args: &[u32]) -> Vec<Reg> {
        let mut args = Vec::with_capacity(raw_args.len() + 2);
        for &raw in raw_args {
            let av = ValueId(raw);
            if self
                .func
                .types
                .size_align(self.func.ty(av))
                .is_some_and(|sa| sa.size == 0)
            {
                continue;
            }
            args.push(Reg::Virt(self.vreg_of(av)));
            if let Some(hi) = self.val_to_vreg_hi[av.index()] {
                args.push(Reg::Virt(hi));
            }
        }
        args
    }

    fn lower_block(
        &mut self,
        bb: BlockId,
        is_entry: bool,
        fallthrough: Option<BlockId>,
    ) -> MBlock {
        let block = &self.func.blocks[bb.index()];
        let mut out = Vec::with_capacity(block.insts.len() + 4);

        // Emit entry argument moves from SysV ABI registers into parameter VRegs as ONE
        // `ParallelCopy` so ABI registers are never clobbered before being read, and dead
        // parameters never occupy registers or emit moves!
        if is_entry {
            let mut reg_entries: Vec<(Reg, Reg)> = Vec::new();
            let mut stack_entries: Vec<(VReg, i32)> = Vec::new();
            let mut abi_reg_idx = 0usize;
            for (i, &pv) in self.func.param_values.iter().enumerate() {
                let mode = self
                    .func
                    .abi
                    .args
                    .get(i)
                    .copied()
                    .unwrap_or(PassMode::Direct);
                let live = self.func.inst(pv).uses > 0;
                if mode == PassMode::Ignore {
                    if live {
                        let dst = self.vreg_of(pv);
                        self.remat_consts.insert(dst, 0);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(dst),
                            imm: 0,
                        });
                    }
                    continue;
                }
                if live {
                    let dst = self.vreg_of(pv);
                    if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                        reg_entries.push((Reg::Virt(dst), Reg::Phys(PReg::from_u8(pr))));
                    } else {
                        let disp = 16 + ((abi_reg_idx - SYSV_ARG_REGS.len()) as i32) * 8;
                        stack_entries.push((dst, disp));
                    }
                }
                abi_reg_idx += 1;
                if matches!(mode, PassMode::Pair | PassMode::ScalarPair(_)) {
                    if live && let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                        if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                            reg_entries.push((Reg::Virt(hi), Reg::Phys(PReg::from_u8(pr))));
                        } else {
                            let disp = 16 + ((abi_reg_idx - SYSV_ARG_REGS.len()) as i32) * 8;
                            stack_entries.push((hi, disp));
                        }
                    }
                    abi_reg_idx += 1;
                }
            }
            if !reg_entries.is_empty() {
                out.push(MInst::ParallelCopy(reg_entries));
            }
            for (dst, disp) in stack_entries {
                out.push(MInst::Load {
                    dst: Reg::Virt(dst),
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), disp),
                    bytes: 8,
                });
            }
        }

        // Detect fused compare-and-branch AND `(x & mask) == 0 / != 0` (`TestRI + Jcc`)!
        let fused_cmp_val = if let Terminator::Branch { cond, .. } = block.term {
            let crec = self.func.inst(cond);
            if crec.op == Opcode::BinOp
                && crec.uses <= 1
                && binop_to_cc(decode_binop(crec.aux), crec.is_signed()).is_some()
                && block.insts.contains(&cond)
            {
                Some(cond)
            } else {
                None
            }
        } else {
            None
        };
        // If `fused_cmp_val` is `(and_v == 0)` or `(and_v != 0)` where `and_v = BitAnd(x, Const(imm))`
        // has `uses <= 1`, fuse BOTH into a single `TestRI(x, imm) + Jcc`!
        let mut fused_test_and: Option<(ValueId, ValueId, i32, bool, CondCode)> = None;
        if let Some(cv) = fused_cmp_val {
            let crec = self.func.inst(cv);
            let cop = decode_binop(crec.aux);
            if matches!(cop, BinaryOp::Eq | BinaryOp::Ne)
                && self.const_i32(ValueId(crec.b)) == Some(0)
            {
                let and_id = ValueId(crec.a);
                let arec = self.func.inst(and_id);
                if arec.op == Opcode::BinOp
                    && arec.uses <= 1
                    && decode_binop(arec.aux) == BinaryOp::BitAnd
                    && block.insts.contains(&and_id)
                    && let Some(mask) = self.const_i32(ValueId(arec.b))
                    && mask >= 0
                {
                    let is_32 = self.is_32_cmp(self.func.ty(ValueId(arec.a)), false)
                        || mask >= 0;
                    let cc = if cop == BinaryOp::Eq {
                        CondCode::E
                    } else {
                        CondCode::Ne
                    };
                    fused_test_and = Some((and_id, ValueId(arec.a), mask, is_32, cc));
                }
            }
        }
        // Also fuse direct `Branch(BitAnd(x, Const(mask)))` (testing `!= 0`)!
        if fused_cmp_val.is_none()
            && let Terminator::Branch { cond, .. } = block.term
        {
            let arec = self.func.inst(cond);
            if arec.op == Opcode::BinOp
                && arec.uses <= 1
                && decode_binop(arec.aux) == BinaryOp::BitAnd
                && block.insts.contains(&cond)
                && let Some(mask) = self.const_i32(ValueId(arec.b))
                && mask >= 0
            {
                fused_test_and = Some((cond, ValueId(arec.a), mask, true, CondCode::Ne));
            }
        }

        // Detect fused `Select(Cmp(a, b), t, e)` opportunities in the same block!
        let mut fused_select_cmps: HashMap<ValueId, ValueId> = HashMap::default();
        let mut skipped_cmps: HashMap<ValueId, ()> = HashMap::default();
        for &v in &block.insts {
            let rec = self.func.inst(v);
            if !rec.is_dead() && rec.op == Opcode::Select {
                let c = ValueId(rec.aux);
                let crec = self.func.inst(c);
                if crec.op == Opcode::BinOp
                    && crec.uses <= 1
                    && binop_to_cc(decode_binop(crec.aux), crec.is_signed()).is_some()
                    && Some(c) != fused_cmp_val
                    && block.insts.contains(&c)
                {
                    fused_select_cmps.insert(v, c);
                    skipped_cmps.insert(c, ());
                }
            }
        }

        // Detect Tail-Call Optimization (`CallDirect` immediately followed by `Return` or `Trap`)!
        let last_live_inst = block
            .insts
            .iter()
            .rev()
            .copied()
            .find(|&v| !self.func.inst(v).is_dead());
        let mut tail_call_inst: Option<ValueId> = None;
        let mut suppress_trap_after_diverge_call = false;
        if let Some(lv) = last_live_inst {
            let lrec = self.func.inst(lv);
            if lrec.op == Opcode::Call {
                let callee = &self.func.callees[lrec.aux as usize];
                let mut nargs = 0usize;
                for &raw in self.func.extra_slice(lrec.a, lrec.b) {
                    let av = ValueId(raw);
                    if self
                        .func
                        .types
                        .size_align(self.func.ty(av))
                        .is_some_and(|sa| sa.size == 0)
                    {
                        continue;
                    }
                    nargs += 1;
                    if self.val_to_vreg_hi[av.index()].is_some() {
                        nargs += 1;
                    }
                }
                let can_sibling_tco = self.local_frame_bytes == 0
                    && nargs <= SYSV_ARG_REGS.len()
                    && matches!(self.func.calling_conv, CallingConv::SysV)
                    && matches!(callee.calling_conv, CallingConv::SysV)
                    && !callee.symbol.contains("__kfrc_atomic_load_u")
                    && !callee.symbol.contains("__kfrc_atomic_fence_");
                match &block.term {
                    Terminator::Return(Some(rv)) if *rv == lv && can_sibling_tco => {
                        tail_call_inst = Some(lv);
                    }
                    Terminator::Return(None) if can_sibling_tco => {
                        tail_call_inst = Some(lv);
                    }
                    Terminator::Trap { .. } | Terminator::Unreachable => {
                        // Diverging call (`-> !`, e.g. `panic`, `panic_bounds_check`, `panic_fmt`):
                        // drop trailing `ud2` (saves 2B everywhere), and when `local_frame_bytes == 0`
                        // lower directly to sibling `jmp` (drops `push rax` + `ud2`!)!
                        if can_sibling_tco {
                            tail_call_inst = Some(lv);
                        } else {
                            suppress_trap_after_diverge_call = true;
                        }
                    }
                    _ => {}
                }
            }
        }

        // Detect fused `Load + Cmp -> CmpRM / CmpMI` opportunities in the same block!
        // A single-use 4B/8B `Load` whose byte width matches the `Cmp` width (4B for `is_32`,
        // 8B for 64-bit) with no intervening memory-writing instruction folds directly into
        // `cmp [mem], reg` / `cmp reg, [mem]` / `cmp [mem], imm` (3B vs 7B + frees 1 reg!).
        let mut inst_pos: HashMap<ValueId, usize> = HashMap::default();
        for (pi, &iv) in block.insts.iter().enumerate() {
            inst_pos.insert(iv, pi);
        }
        let mut fused_cmp_loads: HashMap<ValueId, (ValueId, bool)> = HashMap::default();
        let mut skipped_loads: HashMap<ValueId, ()> = HashMap::default();
        let has_mem_write_between = |lo_pos: usize, hi_pos: usize| -> bool {
            block.insts[(lo_pos + 1)..hi_pos].iter().any(|&iv| {
                let r = self.func.inst(iv);
                !r.is_dead()
                    && matches!(
                        r.op,
                        Opcode::Store
                            | Opcode::Call
                            | Opcode::CallIndirect
                            | Opcode::CopyBytes
                            | Opcode::HeapAlloc
                            | Opcode::HeapFree
                            | Opcode::Fence
                    )
            })
        };
        for (pi, &v) in block.insts.iter().enumerate() {
            let rec = self.func.inst(v);
            if rec.is_dead() || rec.op != Opcode::BinOp || fused_test_and.is_some() && Some(v) == fused_cmp_val {
                continue;
            }
            if binop_to_cc(decode_binop(rec.aux), rec.is_signed()).is_none() {
                continue;
            }
            // Determine the actual execution position of this `Cmp` in `block.insts`.
            let exec_pos = if Some(v) == fused_cmp_val {
                block.insts.len()
            } else if let Some((&sel_v, _)) = fused_select_cmps.iter().find(|&(_, &c)| c == v) {
                inst_pos.get(&sel_v).copied().unwrap_or(pi)
            } else {
                pi
            };
            let lhs_id = ValueId(rec.a);
            let rhs_id = ValueId(rec.b);
            let is_32 = self.is_32_cmp(self.func.ty(lhs_id), rec.is_signed());
            let req_bytes: u8 = if is_32 { 4 } else { 8 };
            let can_fuse_load = |cand: ValueId, skipped: &HashMap<ValueId, ()>| -> bool {
                let lrec = self.func.inst(cand);
                if lrec.is_dead()
                    || lrec.op != Opcode::Load
                    || lrec.uses != 1
                    || skipped.contains_key(&cand)
                {
                    return false;
                }
                let lbytes = self
                    .func
                    .scalar_int_info(self.func.ty(cand))
                    .map_or(8, |(bits, _)| (bits.div_ceil(8)).clamp(1, 8));
                if lbytes != req_bytes {
                    return false;
                }
                if let Some(&lpos) = inst_pos.get(&cand)
                    && lpos < exec_pos
                    && !has_mem_write_between(lpos, exec_pos)
                {
                    return true;
                }
                false
            };
            if can_fuse_load(lhs_id, &skipped_loads) {
                fused_cmp_loads.insert(v, (lhs_id, true));
                skipped_loads.insert(lhs_id, ());
            } else if self.const_i32(rhs_id).is_none() && can_fuse_load(rhs_id, &skipped_loads) {
                fused_cmp_loads.insert(v, (rhs_id, false));
                skipped_loads.insert(rhs_id, ());
            }
        }

        let skipped_test_and = fused_test_and.map(|t| t.0);
        for &v in &block.insts {
            let rec = self.func.inst(v);
            if rec.is_dead()
                || Some(v) == fused_cmp_val
                || Some(v) == skipped_test_and
                || skipped_cmps.contains_key(&v)
                || skipped_loads.contains_key(&v)
                || Some(v) == tail_call_inst
            {
                continue;
            }
            if let Some(&cmp_v) = fused_select_cmps.get(&v) {
                self.lower_fused_select(v, cmp_v, fused_cmp_loads.get(&cmp_v).copied(), &mut out);
                continue;
            }
            self.lower_inst(v, fused_cmp_loads.get(&v).copied(), &mut out);
        }

        if let Some(tv) = tail_call_inst {
            let trec = self.func.inst(tv);
            let callee = &self.func.callees[trec.aux as usize];
            let args = self.expand_call_args(self.func.extra_slice(trec.a, trec.b));
            out.push(MInst::TailCallDirect {
                symbol: callee.symbol.clone(),
                args,
            });
            return MBlock {
                label: bb.0,
                loop_depth: block.loop_depth,
                is_cold: block.is_cold,
                is_diverging: matches!(
                    block.term,
                    Terminator::Trap { .. } | Terminator::Unreachable
                ),
                insts: out,
            };
        }

        // Lower terminator with fallthrough jump elimination & parallel edge copies.
        match &block.term {
            Terminator::Goto(t) => {
                self.emit_edge_copies(*t, &mut out);
                if fallthrough != Some(t.block) {
                    out.push(MInst::Jmp { target: t.block.0 });
                }
            }
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => {
                let cc = if let Some((_, x_id, mask, is_32, cc)) = fused_test_and {
                    let xv = self.vreg_of(x_id);
                    out.push(MInst::TestRI {
                        lhs: Reg::Virt(xv),
                        imm: mask,
                        is_32,
                    });
                    cc
                } else if Some(*cond) == fused_cmp_val {
                    self.emit_cmp(*cond, fused_cmp_loads.get(cond).copied(), &mut out);
                    let crec = self.func.inst(*cond);
                    binop_to_cc(decode_binop(crec.aux), crec.is_signed()).unwrap()
                } else {
                    let cv = self.vreg_of(*cond);
                    let is_32 = self.is_32_cmp(self.func.ty(*cond), false);
                    out.push(MInst::CmpRI {
                        lhs: Reg::Virt(cv),
                        imm: 0,
                        is_32,
                    });
                    CondCode::Ne
                };

                let then_has_args = !then_target.args.is_empty();
                let else_has_args = !else_target.args.is_empty();

                if !then_has_args && !else_has_args {
                    if fallthrough == Some(else_target.block) {
                        out.push(MInst::Jcc {
                            cc,
                            target: then_target.block.0,
                        });
                    } else if fallthrough == Some(then_target.block) {
                        out.push(MInst::Jcc {
                            cc: cc.invert(),
                            target: else_target.block.0,
                        });
                    } else {
                        out.push(MInst::Jcc {
                            cc,
                            target: then_target.block.0,
                        });
                        out.push(MInst::Jmp {
                            target: else_target.block.0,
                        });
                    }
                } else {
                    // Emit clean split for edges carrying block arguments.
                    // Common case: at most one branch has args, or emit copies on the fallthrough/taken path.
                    if !then_has_args {
                        out.push(MInst::Jcc {
                            cc,
                            target: then_target.block.0,
                        });
                        self.emit_edge_copies(*else_target, &mut out);
                        if fallthrough != Some(else_target.block) {
                            out.push(MInst::Jmp {
                                target: else_target.block.0,
                            });
                        }
                    } else if !else_has_args {
                        out.push(MInst::Jcc {
                            cc: cc.invert(),
                            target: else_target.block.0,
                        });
                        self.emit_edge_copies(*then_target, &mut out);
                        if fallthrough != Some(then_target.block) {
                            out.push(MInst::Jmp {
                                target: then_target.block.0,
                            });
                        }
                    } else {
                        // Both branches carry args; jump to synthetic skip label via inverted branch.
                        let skip_lbl = 0x8000_0000u32 | bb.0;
                        out.push(MInst::Jcc {
                            cc: cc.invert(),
                            target: skip_lbl,
                        });
                        self.emit_edge_copies(*then_target, &mut out);
                        out.push(MInst::Jmp {
                            target: then_target.block.0,
                        });
                        // Note: rare case handled by emitting a direct Jcc trampoline block below if needed.
                        // Simplify by falling through to else copies directly when encoded.
                        let _ = skip_lbl;
                        self.emit_edge_copies(*else_target, &mut out);
                        out.push(MInst::Jmp {
                            target: else_target.block.0,
                        });
                    }
                }
            }
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                let dv = self.vreg_of(*discriminant);
                let is_32 = self.is_32_cmp(self.func.ty(*discriminant), false);

                // Group consecutive sorted keys sharing the exact same empty-arg target into
                // compact unsigned range checks: `(dv - lo) <= (hi - lo)` (9B vs 60B for `'0'..='9'`!).
                let mut sorted: Vec<(u64, JumpTarget)> = cases.clone();
                sorted.sort_by_key(|&(k, _)| k);

                // 64-bit Bitmask Switch Lowering: when ALL `>= 5` cases jump to one single
                // empty-arg target `t` (classic `matches!(b, b' ' | b'\t' | b',' | ...)`) and
                // span `< 64` (not a single contiguous range), emit one compact bitmask test!
                let all_same_target = sorted.len() >= 5
                    && otherwise.args.is_empty()
                    && sorted[0].1.args.is_empty()
                    && sorted.iter().all(|&(_, jt)| {
                        jt.block == sorted[0].1.block && jt.args.is_empty()
                    });
                if all_same_target {
                    let lo = sorted[0].0;
                    let hi = sorted[sorted.len() - 1].0;
                    let span = hi.wrapping_sub(lo);
                    let is_contiguous = span as usize + 1 == sorted.len();
                    if !is_contiguous
                        && span < 64
                        && let Ok(lo_i32) = i32::try_from(lo as i64)
                    {
                        let mut mask = 0u64;
                        for &(k, _) in &sorted {
                            mask |= 1u64 << (k - lo);
                        }
                        let shifted_idx = if lo_i32 == 0 {
                            dv
                        } else {
                            let tmp = self.alloc_vreg();
                            out.push(MInst::AluRI {
                                op: AluOp::Sub,
                                dst: Reg::Virt(tmp),
                                lhs: Reg::Virt(dv),
                                imm: lo_i32,
                                is_32,
                            });
                            tmp
                        };
                        out.push(MInst::CmpRI {
                            lhs: Reg::Virt(shifted_idx),
                            imm: span as i32,
                            is_32,
                        });
                        out.push(MInst::Jcc {
                            cc: CondCode::A,
                            target: otherwise.block.0,
                        });
                        let mask_v = self.alloc_vreg();
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(mask_v),
                            imm: mask as i64,
                        });
                        let bit_v = self.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::Shr,
                            dst: Reg::Virt(bit_v),
                            lhs: Reg::Virt(mask_v),
                            rhs: Reg::Virt(shifted_idx),
                            is_32: false,
                        });
                        out.push(MInst::TestRI {
                            lhs: Reg::Virt(bit_v),
                            imm: 1,
                            is_32: true,
                        });
                        out.push(MInst::Jcc {
                            cc: CondCode::Ne,
                            target: sorted[0].1.block.0,
                        });
                        if fallthrough != Some(otherwise.block) {
                            out.push(MInst::Jmp {
                                target: otherwise.block.0,
                            });
                        }
                        // Done lowering this Switch!
                        sorted.clear();
                    }
                }
                if !sorted.is_empty() {
                let mut idx = 0usize;
                while idx < sorted.len() {
                    let (lo, t) = sorted[idx];
                    let mut run_end = idx;
                    if t.args.is_empty() {
                        while run_end + 1 < sorted.len()
                            && sorted[run_end + 1].0 == sorted[run_end].0.wrapping_add(1)
                            && sorted[run_end + 1].1.block == t.block
                            && sorted[run_end + 1].1.args.is_empty()
                        {
                            run_end += 1;
                        }
                    }
                    let hi = sorted[run_end].0;
                    let span = hi.wrapping_sub(lo);
                    if run_end >= idx + 2
                        && let Ok(lo_i32) = i32::try_from(lo as i64)
                        && let Ok(span_i32) = i32::try_from(span as i64)
                        && span_i32 >= 0
                    {
                        let tested = if lo_i32 == 0 {
                            dv
                        } else {
                            let tmp = self.alloc_vreg();
                            out.push(MInst::AluRI {
                                op: AluOp::Sub,
                                dst: Reg::Virt(tmp),
                                lhs: Reg::Virt(dv),
                                imm: lo_i32,
                                is_32,
                            });
                            tmp
                        };
                        out.push(MInst::CmpRI {
                            lhs: Reg::Virt(tested),
                            imm: span_i32,
                            is_32,
                        });
                        out.push(MInst::Jcc {
                            cc: CondCode::Be,
                            target: t.block.0,
                        });
                        idx = run_end + 1;
                        continue;
                    }

                    let k = lo;
                    if let Ok(imm) = i32::try_from(k as i64) {
                        out.push(MInst::CmpRI {
                            lhs: Reg::Virt(dv),
                            imm,
                            is_32,
                        });
                    } else {
                        let tmp = self.alloc_vreg();
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(tmp),
                            imm: k as i64,
                        });
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(dv),
                            rhs: Reg::Virt(tmp),
                            is_32: false,
                        });
                    }
                    if t.args.is_empty() {
                        out.push(MInst::Jcc {
                            cc: CondCode::E,
                            target: t.block.0,
                        });
                    } else {
                        self.emit_edge_copies(t, &mut out);
                        out.push(MInst::Jcc {
                            cc: CondCode::E,
                            target: t.block.0,
                        });
                    }
                    idx += 1;
                }
                self.emit_edge_copies(*otherwise, &mut out);
                if fallthrough != Some(otherwise.block) {
                    out.push(MInst::Jmp {
                        target: otherwise.block.0,
                    });
                }
                }
            }
            Terminator::Return(ret_opt) => {
                let mut ret_regs = Vec::new();
                if let Some(rv) = ret_opt {
                    let lo = self.vreg_of(*rv);
                    let r0 = PReg::from_u8(match self.func.calling_conv {
                        CallingConv::InternalFast => INTERNAL_FAST_RET_REGS[0],
                        _ => SYSV_RET_REGS[0],
                    });
                    self.reg_hints.insert(lo, r0);
                    out.push(MInst::Mov {
                        dst: Reg::Phys(r0),
                        src: Reg::Virt(lo),
                    });
                    ret_regs.push(r0);

                    if let Some(hi) = self.val_to_vreg_hi[rv.index()] {
                        let r1 = PReg::from_u8(match self.func.calling_conv {
                            CallingConv::InternalFast => INTERNAL_FAST_RET_REGS[1],
                            _ => SYSV_RET_REGS[1],
                        });
                        self.reg_hints.insert(hi, r1);
                        out.push(MInst::Mov {
                            dst: Reg::Phys(r1),
                            src: Reg::Virt(hi),
                        });
                        ret_regs.push(r1);
                    }
                }
                out.push(MInst::Ret { ret_regs });
            }
            Terminator::Trap { .. } | Terminator::Unreachable => {
                if !suppress_trap_after_diverge_call {
                    out.push(MInst::Trap);
                }
            }
        }

        MBlock {
            label: bb.0,
            loop_depth: block.loop_depth,
            is_cold: block.is_cold,
            is_diverging: matches!(
                block.term,
                Terminator::Trap { .. } | Terminator::Unreachable
            ),
            insts: out,
        }
    }

    fn emit_edge_copies(&mut self, target: JumpTarget, out: &mut Vec<MInst>) {
        let arg_vals = self.func.edge_arg_slice(target.args);
        if arg_vals.is_empty() {
            return;
        }
        let dst_params = &self.func.blocks[target.block.index()].params;
        let mut copies = Vec::with_capacity(arg_vals.len());
        for (&dst_p, &src_v) in dst_params.iter().zip(arg_vals.iter()) {
            let d = self.vreg_of(dst_p);
            let s = self.vreg_of(src_v);
            if d != s {
                copies.push((Reg::Virt(d), Reg::Virt(s)));
            }
            if let Some(d_hi) = self.val_to_vreg_hi[dst_p.index()] {
                if let Some(s_hi) = self.val_to_vreg_hi[src_v.index()] {
                    if d_hi != s_hi {
                        copies.push((Reg::Virt(d_hi), Reg::Virt(s_hi)));
                    }
                } else {
                    let zero_vr = self.alloc_vreg();
                    self.remat_consts.insert(zero_vr, 0);
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(zero_vr),
                        imm: 0,
                    });
                    copies.push((Reg::Virt(d_hi), Reg::Virt(zero_vr)));
                }
            }
        }
        if !copies.is_empty() {
            out.push(MInst::ParallelCopy(copies));
        }
    }

    fn lower_inst(
        &mut self,
        v: ValueId,
        fused_load: Option<(ValueId, bool)>,
        out: &mut Vec<MInst>,
    ) {
        let rec = self.func.inst(v);
        match rec.op {
            Opcode::Const => {
                let dst = self.vreg_of(v);
                match &self.func.consts[rec.aux as usize] {
                    ConstData::Scalar(c) => {
                        let imm = *c as i64;
                        self.remat_consts.insert(dst, imm);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(dst),
                            imm,
                        });
                        if self
                            .func
                            .types
                            .size_align(self.func.ty(v))
                            .is_some_and(|sa| sa.size > 8 && sa.size <= 16)
                        {
                            let hi = self.alloc_vreg();
                            let hi_imm = (*c >> 64) as i64;
                            self.val_to_vreg_hi[v.index()] = Some(hi);
                            self.remat_consts.insert(hi, hi_imm);
                            out.push(MInst::MovImm {
                                dst: Reg::Virt(hi),
                                imm: hi_imm,
                            });
                        }
                    }
                    ConstData::ZeroSized => {
                        self.remat_consts.insert(dst, 0);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(dst),
                            imm: 0,
                        });
                    }
                    ConstData::SymbolAddress { symbol, addend } => {
                        out.push(MInst::LeaSymbol {
                            dst: Reg::Virt(dst),
                            symbol: self.func.symbols[symbol.index()].clone(),
                            addend: *addend,
                            is_tls: false,
                        });
                    }
                }
            }
            Opcode::SymbolAddr | Opcode::TlsAddr => {
                let dst = self.vreg_of(v);
                out.push(MInst::LeaSymbol {
                    dst: Reg::Virt(dst),
                    symbol: self.func.symbols[rec.aux as usize].clone(),
                    addend: 0,
                    is_tls: rec.op == Opcode::TlsAddr,
                });
            }
            Opcode::Copy | Opcode::Opaque | Opcode::Cast => {
                let src_id = ValueId(rec.a);
                let src = self.vreg_of(src_id);
                let need_trunc_mask = if rec.op == Opcode::Cast
                    && decode_cast(rec.aux) == CastKind::IntToInt
                    && let Some((dst_bits, false)) = self.func.scalar_int_info(self.func.ty(v))
                    && dst_bits < 64
                    && dst_bits <= 31
                {
                    // Skip redundant `and $mask` when widening an already-narrow unsigned value
                    // (e.g., `u8 -> u16`, `u8 -> u32`, `bool -> u8`)!
                    let already_narrow_unsigned = self
                        .func
                        .scalar_int_info(self.func.ty(src_id))
                        .is_some_and(|(src_bits, src_signed)| !src_signed && src_bits <= dst_bits);
                    if already_narrow_unsigned {
                        None
                    } else {
                        Some(((1u64 << dst_bits) - 1) as i32)
                    }
                } else {
                    None
                };
                if let Some(mask) = need_trunc_mask {
                    let dst = self.vreg_of(v);
                    out.push(MInst::AluRI {
                        op: AluOp::And,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(src),
                        imm: mask,
                        is_32: true,
                    });
                } else if self.val_to_vreg[v.index()].is_none() {
                    // Zero-copy VReg aliasing: no `mov` instruction emitted!
                    self.val_to_vreg[v.index()] = Some(src);
                    if let Some(hi) = self.val_to_vreg_hi[rec.a as usize] {
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                    }
                } else {
                    let dst = self.vreg_of(v);
                    if dst != src {
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(src),
                        });
                    }
                    if let Some(s_hi) = self.val_to_vreg_hi[rec.a as usize] {
                        if let Some(d_hi) = self.val_to_vreg_hi[v.index()] {
                            if d_hi != s_hi {
                                out.push(MInst::Mov {
                                    dst: Reg::Virt(d_hi),
                                    src: Reg::Virt(s_hi),
                                });
                            }
                        } else {
                            self.val_to_vreg_hi[v.index()] = Some(s_hi);
                        }
                    }
                }
            }
            Opcode::BinOp => {
                let dst = self.vreg_of(v);
                let op = decode_binop(rec.aux);
                let lhs_id = ValueId(rec.a);
                let lhs = self.vreg_of(lhs_id);
                let rhs_id = ValueId(rec.b);
                if let Some(cc) = binop_to_cc(op, rec.is_signed()) {
                    self.emit_cmp(v, fused_load, out);
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(dst),
                        cc,
                    });
                } else if op == BinaryOp::Cmp {
                    let is_32 = self.is_32_cmp(self.func.ty(lhs_id), rec.is_signed());
                    if let Some(imm) = self.const_i32(rhs_id) {
                        out.push(MInst::CmpRI {
                            lhs: Reg::Virt(lhs),
                            imm,
                            is_32,
                        });
                    } else {
                        let rhs = self.vreg_of(rhs_id);
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(lhs),
                            rhs: Reg::Virt(rhs),
                            is_32,
                        });
                    }
                    let (gt_cc, lt_cc) = if rec.is_signed() {
                        (CondCode::G, CondCode::L)
                    } else {
                        (CondCode::A, CondCode::B)
                    };
                    let tmp_lt = self.alloc_vreg();
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(dst),
                        cc: gt_cc,
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(tmp_lt),
                        cc: lt_cc,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::Sub,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(dst),
                        rhs: Reg::Virt(tmp_lt),
                        is_32: true,
                    });
                    // `Ordering` is `#[repr(i8)]` (`0xff` for Less, `0x00` for Equal, `0x01` for Greater).
                    out.push(MInst::AluRI {
                        op: AluOp::And,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(dst),
                        imm: 0xff,
                        is_32: true,
                    });
                } else if matches!(op, BinaryOp::Div | BinaryOp::DivExact | BinaryOp::Rem) {
                    let rhs = self.vreg_of(rhs_id);
                    out.push(MInst::Div {
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(lhs),
                        rhs: Reg::Virt(rhs),
                        signed: rec.is_signed(),
                        is_rem: op == BinaryOp::Rem,
                    });
                } else if let Some(alu) = binop_to_alu(op, rec.is_signed()) {
                    let is_32 = self.is_32_alu(self.func.ty(v), alu);
                    if let Some(imm) = self.const_i32(rhs_id) {
                        out.push(MInst::AluRI {
                            op: alu,
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(lhs),
                            imm,
                            is_32,
                        });
                    } else {
                        let rhs = self.vreg_of(rhs_id);
                        out.push(MInst::AluRR {
                            op: alu,
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(lhs),
                            rhs: Reg::Virt(rhs),
                            is_32,
                        });
                    }
                }
            }
            Opcode::UnaryOp => {
                let dst = self.vreg_of(v);
                let src = self.vreg_of(ValueId(rec.a));
                let is_32 = matches!(
                    self.func.scalar_int_info(self.func.ty(v)),
                    Some((32, _))
                ) || matches!(
                    self.func.scalar_int_info(self.func.ty(v)),
                    Some((bits, false)) if bits <= 32
                );
                match decode_unop(rec.aux) {
                    UnaryOp::Neg => out.push(MInst::UnaryNeg {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(src),
                        is_32,
                    }),
                    UnaryOp::Not => out.push(MInst::UnaryNot {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(src),
                        is_32,
                    }),
                    UnaryOp::PtrMetadata => out.push(MInst::Mov {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(src),
                    }),
                }
            }
            Opcode::Select => {
                let dst = self.vreg_of(v);
                let c_id = ValueId(rec.aux);
                let c = self.vreg_of(c_id);
                let t = self.vreg_of(ValueId(rec.a));
                let e = self.vreg_of(ValueId(rec.b));
                let is_32_cmp = self.is_32_cmp(self.func.ty(c_id), false);
                let is_32_val = matches!(
                    self.func.scalar_int_info(self.func.ty(v)),
                    Some((32, _))
                ) || matches!(
                    self.func.scalar_int_info(self.func.ty(v)),
                    Some((bits, false)) if bits <= 32
                );
                out.push(MInst::CmpRI {
                    lhs: Reg::Virt(c),
                    imm: 0,
                    is_32: is_32_cmp,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(dst),
                    cc: CondCode::Ne,
                    src: Reg::Virt(t),
                    fallback: Reg::Virt(e),
                    is_32: is_32_val,
                });
            }
            Opcode::SlotAddr => {
                let dst = self.vreg_of(v);
                let off = self.slot_offsets[rec.aux as usize];
                out.push(MInst::SlotAddr {
                    dst: Reg::Virt(dst),
                    slot_offset: off,
                });
            }
            Opcode::FieldAddr => {
                let dst = self.vreg_of(v);
                let base = self.vreg_of(ValueId(rec.a));
                out.push(MInst::Lea {
                    dst: Reg::Virt(dst),
                    mem: MemOp::base_disp(Reg::Virt(base), rec.aux as i32),
                });
            }
            Opcode::IndexAddr => {
                let dst = self.vreg_of(v);
                let base = self.vreg_of(ValueId(rec.a));
                let idx = self.vreg_of(ValueId(rec.b));
                let stride = rec.aux;
                if matches!(stride, 1 | 2 | 4 | 8) {
                    // Addressing-mode SIB LEA fusion: `lea dst, [base + idx * stride]`!
                    out.push(MInst::Lea {
                        dst: Reg::Virt(dst),
                        mem: MemOp {
                            base: Reg::Virt(base),
                            index: Some((Reg::Virt(idx), stride as u8)),
                            disp: 0,
                        },
                    });
                } else {
                    let scaled = self.alloc_vreg();
                    out.push(MInst::AluRI {
                        op: AluOp::Imul,
                        dst: Reg::Virt(scaled),
                        lhs: Reg::Virt(idx),
                        imm: stride as i32,
                        is_32: false,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::Add,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(base),
                        rhs: Reg::Virt(scaled),
                        is_32: false,
                    });
                }
            }
            Opcode::Load => {
                let dst = self.vreg_of(v);
                let mem = self.select_mem_op(ValueId(rec.a), rec.aux as i32);
                let ty = self.func.ty(v);
                let sa_size = self.func.types.size_align(ty).map_or(8, |sa| sa.size);
                if sa_size > 8 && sa_size <= 16 {
                    // 2-word load (`&[T]`, `&str`, 16B enum/struct/tuple): load lo @ +0 and hi @ +8!
                    out.push(MInst::Load {
                        dst: Reg::Virt(dst),
                        mem,
                        bytes: 8,
                    });
                    let hi = self.alloc_vreg();
                    self.val_to_vreg_hi[v.index()] = Some(hi);
                    let hi_bytes = match sa_size - 8 {
                        1 => 1,
                        2 => 2,
                        3..=4 => 4,
                        _ => 8,
                    };
                    let mut mem_hi = mem;
                    mem_hi.disp = mem.disp.wrapping_add(8);
                    out.push(MInst::Load {
                        dst: Reg::Virt(hi),
                        mem: mem_hi,
                        bytes: hi_bytes,
                    });
                } else {
                    let bytes = self.func.scalar_int_info(ty).map_or_else(
                        || match sa_size {
                            1 => 1,
                            2 => 2,
                            4 => 4,
                            _ => 8,
                        },
                        |(bits, _)| (bits.div_ceil(8)).clamp(1, 8),
                    );
                    out.push(MInst::Load {
                        dst: Reg::Virt(dst),
                        mem,
                        bytes,
                    });
                }
            }
            Opcode::Store => {
                let mem = self.select_mem_op(ValueId(rec.a), rec.aux as i32);
                let val_id = ValueId(rec.b);
                let val_ty = self.func.ty(val_id);
                let sa_size = self.func.types.size_align(val_ty).map_or(8, |sa| sa.size);
                if sa_size > 8 && sa_size <= 16 && let Some(hi) = self.val_to_vreg_hi[val_id.index()]
                {
                    let lo = self.vreg_of(val_id);
                    out.push(MInst::Store {
                        mem,
                        src: Reg::Virt(lo),
                        bytes: 8,
                    });
                    let hi_bytes = match sa_size - 8 {
                        1 => 1,
                        2 => 2,
                        3..=4 => 4,
                        _ => 8,
                    };
                    let mut mem_hi = mem;
                    mem_hi.disp = mem.disp.wrapping_add(8);
                    out.push(MInst::Store {
                        mem: mem_hi,
                        src: Reg::Virt(hi),
                        bytes: hi_bytes,
                    });
                } else {
                    let bytes = self.func.scalar_int_info(val_ty).map_or_else(
                        || match sa_size {
                            1 => 1,
                            2 => 2,
                            4 => 4,
                            _ => 8,
                        },
                        |(bits, _)| (bits.div_ceil(8)).clamp(1, 8),
                    );
                    if let Some(imm) = self.const_i32(val_id) {
                        out.push(MInst::StoreImm { mem, imm, bytes });
                    } else {
                        let val = self.vreg_of(val_id);
                        out.push(MInst::Store {
                            mem,
                            src: Reg::Virt(val),
                            bytes,
                        });
                    }
                }
            }
            Opcode::BoundsCheck => {
                // If not eliminated by Phase 2 Semantic BCE, lower to `cmp idx, len; jae trap`!
                // Here we emit an inline comparison; a cold trap guard is guaranteed safe.
                let idx = self.vreg_of(ValueId(rec.a));
                let len = self.vreg_of(ValueId(rec.b));
                out.push(MInst::CmpRR {
                    lhs: Reg::Virt(idx),
                    rhs: Reg::Virt(len),
                    is_32: false,
                });
            }
            Opcode::PackWords => {
                let lo = self.vreg_of(ValueId(rec.a));
                let hi = self.vreg_of(ValueId(rec.b));
                self.val_to_vreg[v.index()] = Some(lo);
                self.val_to_vreg_hi[v.index()] = Some(hi);
            }
            Opcode::ExtractWord => {
                let src_id = ValueId(rec.a);
                let chosen = if rec.aux == 1 {
                    self.val_to_vreg_hi[src_id.index()].unwrap_or_else(|| self.vreg_of(src_id))
                } else {
                    self.vreg_of(src_id)
                };
                if self.val_to_vreg[v.index()].is_none() {
                    self.val_to_vreg[v.index()] = Some(chosen);
                } else {
                    let dst = self.vreg_of(v);
                    if dst != chosen {
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(chosen),
                        });
                    }
                }
            }
            Opcode::Call => {
                let callee = &self.func.callees[rec.aux as usize];
                let raw_args = self.func.extra_slice(rec.a, rec.b);
                if callee.symbol.contains("__kfrc_atomic_fence_") {
                    out.push(MInst::MFence);
                    return;
                }
                // Native x86-64 TSO atomic load lowering: every aligned 1/2/4/8-byte `mov` load
                // on x86-64 is sequentially consistent / acquire / relaxed! Keeping `Opcode::Call`
                // through the optimizer preserves the compiler barrier, then lowering directly to
                // `MInst::Load` eliminates the out-of-line call and all caller-saved register spills!
                let atomic_load_bytes = if raw_args.len() == 1
                    && callee.symbol.contains("__kfrc_atomic_load_u")
                {
                    if callee.symbol.ends_with("__kfrc_atomic_load_u8")
                        || callee.symbol.contains("__kfrc_atomic_load_u8")
                    {
                        Some(1u8)
                    } else if callee.symbol.contains("__kfrc_atomic_load_u16") {
                        Some(2u8)
                    } else if callee.symbol.contains("__kfrc_atomic_load_u32") {
                        Some(4u8)
                    } else if callee.symbol.contains("__kfrc_atomic_load_u64") {
                        Some(8u8)
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(bytes) = atomic_load_bytes {
                    let dst = self.vreg_of(v);
                    let mem = self.select_mem_op(ValueId(raw_args[0]), 0);
                    out.push(MInst::Load {
                        dst: Reg::Virt(dst),
                        mem,
                        bytes,
                    });
                    return;
                }
                self.has_calls = true;
                let args = self.expand_call_args(raw_args);
                let dst = self.vreg_of(v);
                self.reg_hints.insert(dst, PReg::Rax);
                let is_pair_ret = matches!(callee.calling_conv, CallingConv::DualChannelResult { .. })
                    || self
                        .func
                        .types
                        .size_align(self.func.ty(v))
                        .is_some_and(|sa| sa.size > 8 && sa.size <= 16);
                let ret2 = if is_pair_ret {
                    let hi = self.alloc_vreg();
                    self.val_to_vreg_hi[v.index()] = Some(hi);
                    self.reg_hints.insert(hi, PReg::Rdx);
                    Some(Reg::Virt(hi))
                } else {
                    None
                };
                out.push(MInst::CallDirect {
                    symbol: callee.symbol.clone(),
                    args,
                    ret: Some(Reg::Virt(dst)),
                    ret2,
                });
            }
            Opcode::CallIndirect => {
                self.has_calls = true;
                let slice = self.func.extra_slice(rec.a, rec.b);
                let target = Reg::Virt(self.vreg_of(ValueId(slice[0])));
                let args = self.expand_call_args(&slice[1..]);
                let dst = self.vreg_of(v);
                self.reg_hints.insert(dst, PReg::Rax);
                out.push(MInst::CallIndirect {
                    target,
                    args,
                    ret: Some(Reg::Virt(dst)),
                });
            }
            Opcode::MakeAggregate => {
                let slice = self.func.extra_slice(rec.a, rec.b);
                if let Some(&f0) = slice.first() {
                    let lo = self.vreg_of(ValueId(f0));
                    self.val_to_vreg[v.index()] = Some(lo);
                }
                if let Some(&f1) = slice.get(1) {
                    let hi = self.vreg_of(ValueId(f1));
                    self.val_to_vreg_hi[v.index()] = Some(hi);
                }
            }
            Opcode::HeapAlloc => {
                self.has_calls = true;
                let sz = Reg::Virt(self.vreg_of(ValueId(rec.a)));
                let al = Reg::Virt(self.vreg_of(ValueId(rec.b)));
                let dst = self.vreg_of(v);
                self.reg_hints.insert(dst, PReg::Rax);
                out.push(MInst::CallDirect {
                    symbol: "__rust_alloc".to_owned(),
                    args: vec![sz, al],
                    ret: Some(Reg::Virt(dst)),
                    ret2: None,
                });
            }
            Opcode::HeapFree => {
                self.has_calls = true;
                let ptr = Reg::Virt(self.vreg_of(ValueId(rec.a)));
                let sz = Reg::Virt(self.vreg_of(ValueId(rec.b)));
                out.push(MInst::CallDirect {
                    symbol: "__rust_dealloc".to_owned(),
                    args: vec![ptr, sz],
                    ret: None,
                    ret2: None,
                });
            }
            Opcode::Escape | Opcode::Assume | Opcode::Fence => {}
            _ => {}
        }
    }

    /// Emit a comparison (`CmpMI`, `CmpRM`, `CmpRI`, or `CmpRR`), folding a single-use
    /// same-block 4B/8B `Load` directly into the memory operand whenever eligible!
    fn emit_cmp(
        &mut self,
        cmp_v: ValueId,
        fused_load: Option<(ValueId, bool)>,
        out: &mut Vec<MInst>,
    ) {
        let crec = self.func.inst(cmp_v);
        let lhs_id = ValueId(crec.a);
        let rhs_id = ValueId(crec.b);
        let is_32 = self.is_32_cmp(self.func.ty(lhs_id), crec.is_signed());
        if let Some((load_v, mem_is_lhs)) = fused_load {
            let lrec = self.func.inst(load_v);
            let mem = self.select_mem_op(ValueId(lrec.a), lrec.aux as i32);
            if mem_is_lhs {
                if let Some(imm) = self.const_i32(rhs_id) {
                    out.push(MInst::CmpMI { mem, imm, is_32 });
                } else {
                    let rhs = self.vreg_of(rhs_id);
                    out.push(MInst::CmpRM {
                        reg: Reg::Virt(rhs),
                        mem,
                        mem_is_lhs: true,
                        is_32,
                    });
                }
            } else {
                let lhs = self.vreg_of(lhs_id);
                out.push(MInst::CmpRM {
                    reg: Reg::Virt(lhs),
                    mem,
                    mem_is_lhs: false,
                    is_32,
                });
            }
            return;
        }
        let lhs = self.vreg_of(lhs_id);
        if let Some(imm) = self.const_i32(rhs_id) {
            out.push(MInst::CmpRI {
                lhs: Reg::Virt(lhs),
                imm,
                is_32,
            });
        } else {
            let rhs = self.vreg_of(rhs_id);
            out.push(MInst::CmpRR {
                lhs: Reg::Virt(lhs),
                rhs: Reg::Virt(rhs),
                is_32,
            });
        }
    }

    /// Lower `Select(Cmp(a, b), t, e)` directly into `Cmp(a, b) + CMov(cc, t, e)` without
    /// materializing the intermediate boolean (`setcc` + `test`)!
    fn lower_fused_select(
        &mut self,
        sel_v: ValueId,
        cmp_v: ValueId,
        fused_load: Option<(ValueId, bool)>,
        out: &mut Vec<MInst>,
    ) {
        let srec = self.func.inst(sel_v);
        let crec = self.func.inst(cmp_v);
        self.emit_cmp(cmp_v, fused_load, out);
        let cc = binop_to_cc(decode_binop(crec.aux), crec.is_signed()).unwrap();
        let dst = self.vreg_of(sel_v);
        let t_id = ValueId(srec.a);
        let e_id = ValueId(srec.b);
        if let (Some(tc), Some(ec)) = (self.const_i32(t_id), self.const_i32(e_id)) {
            if tc == 1 && ec == 0 {
                out.push(MInst::SetCc {
                    dst: Reg::Virt(dst),
                    cc,
                });
                return;
            }
            if tc == 0 && ec == 1 {
                out.push(MInst::SetCc {
                    dst: Reg::Virt(dst),
                    cc: cc.invert(),
                });
                return;
            }
        }
        let t = self.vreg_of(t_id);
        let e = self.vreg_of(e_id);
        let is_32_val = matches!(
            self.func.scalar_int_info(self.func.ty(sel_v)),
            Some((32, _))
        ) || matches!(
            self.func.scalar_int_info(self.func.ty(sel_v)),
            Some((bits, false)) if bits <= 32
        );
        out.push(MInst::CMov {
            dst: Reg::Virt(dst),
            cc,
            src: Reg::Virt(t),
            fallback: Reg::Virt(e),
            is_32: is_32_val,
        });
    }

    fn is_32_alu(&self, ty: kfrc_body::TyId, alu: AluOp) -> bool {
        match self.func.scalar_int_info(ty) {
            Some((32, _)) => true,
            Some((bits, false)) if bits <= 32 => alu != AluOp::Sar,
            _ => false,
        }
    }

    fn is_32_cmp(&self, ty: kfrc_body::TyId, signed_cmp: bool) -> bool {
        match self.func.scalar_int_info(ty) {
            Some((32, _)) => true,
            Some((bits, false)) if bits <= 32 && !signed_cmp => true,
            _ => false,
        }
    }

    /// Addressing-mode folding: recursively fuses `SlotAddr`, `FieldAddr`, `Copy`, and
    /// `IndexAddr` directly into native x86-64 `[base + idx*scale + disp]` memory operands!
    fn select_mem_op(&mut self, mut addr: ValueId, mut extra_disp: i32) -> MemOp {
        for _ in 0..4 {
            let arec = self.func.inst(addr);
            match arec.op {
                Opcode::Copy => {
                    addr = ValueId(arec.a);
                }
                Opcode::FieldAddr => {
                    if let Some(next_disp) = extra_disp.checked_add(arec.aux as i32) {
                        extra_disp = next_disp;
                        addr = ValueId(arec.a);
                    } else {
                        break;
                    }
                }
                Opcode::SlotAddr => {
                    let off = self.slot_offsets[arec.aux as usize];
                    return MemOp::base_disp(Reg::Phys(PReg::Rbp), off + extra_disp);
                }
                Opcode::IndexAddr if matches!(arec.aux, 1 | 2 | 4 | 8) => {
                    let stride = arec.aux as i32;
                    let idx_id = ValueId(arec.b);
                    // Fold constant index `IndexAddr(base, Const(k), stride)` directly into disp!
                    if let Some(k) = self.const_i32(idx_id)
                        && let Some(scaled) = k.checked_mul(stride)
                        && let Some(next_disp) = extra_disp.checked_add(scaled)
                    {
                        extra_disp = next_disp;
                        addr = ValueId(arec.a);
                        continue;
                    }
                    // Fold `IndexAddr(base, idx +/- Const(k), stride)` into `[base + idx*stride +/- k*stride]`!
                    let irec = self.func.inst(idx_id);
                    let mut final_idx = idx_id;
                    if irec.op == Opcode::BinOp
                        && let Some(k) = self.const_i32(ValueId(irec.b))
                    {
                        let op = decode_binop(irec.aux);
                        let delta = match op {
                            BinaryOp::Add | BinaryOp::AddUnchecked => k.checked_mul(stride),
                            BinaryOp::Sub | BinaryOp::SubUnchecked => {
                                k.checked_neg().and_then(|nk| nk.checked_mul(stride))
                            }
                            _ => None,
                        };
                        if let Some(d) = delta
                            && let Some(next_disp) = extra_disp.checked_add(d)
                        {
                            extra_disp = next_disp;
                            final_idx = ValueId(irec.a);
                        }
                    }
                    let base = self.vreg_of(ValueId(arec.a));
                    let idx = self.vreg_of(final_idx);
                    return MemOp {
                        base: Reg::Virt(base),
                        index: Some((Reg::Virt(idx), arec.aux as u8)),
                        disp: extra_disp,
                    };
                }
                _ => break,
            }
        }
        let base = self.vreg_of(addr);
        MemOp::base_disp(Reg::Virt(base), extra_disp)
    }

    fn const_i32(&self, mut v: ValueId) -> Option<i32> {
        for _ in 0..4 {
            if let crate::ir::ValueFact::Const(c) = self.func.fact(v) {
                return i32::try_from(c as i64).ok();
            }
            let rec = self.func.inst(v);
            match rec.op {
                Opcode::Const => {
                    if let ConstData::Scalar(c) = self.func.consts[rec.aux as usize] {
                        return i32::try_from(c as i64).ok();
                    }
                    return None;
                }
                Opcode::Copy => {
                    v = ValueId(rec.a);
                }
                _ => return None,
            }
        }
        None
    }
}

fn binop_to_cc(op: BinaryOp, signed: bool) -> Option<CondCode> {
    Some(match (op, signed) {
        (BinaryOp::Eq, _) => CondCode::E,
        (BinaryOp::Ne, _) => CondCode::Ne,
        (BinaryOp::Lt, true) => CondCode::L,
        (BinaryOp::Lt, false) => CondCode::B,
        (BinaryOp::Le, true) => CondCode::Le,
        (BinaryOp::Le, false) => CondCode::Be,
        (BinaryOp::Gt, true) => CondCode::G,
        (BinaryOp::Gt, false) => CondCode::A,
        (BinaryOp::Ge, true) => CondCode::Ge,
        (BinaryOp::Ge, false) => CondCode::Ae,
        _ => return None,
    })
}

fn binop_to_alu(op: BinaryOp, signed: bool) -> Option<AluOp> {
    Some(match op {
        BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset => AluOp::Add,
        BinaryOp::Sub | BinaryOp::SubUnchecked => AluOp::Sub,
        BinaryOp::Mul | BinaryOp::MulUnchecked => AluOp::Imul,
        BinaryOp::BitAnd => AluOp::And,
        BinaryOp::BitOr | BinaryOp::BitOrDisjoint => AluOp::Or,
        BinaryOp::BitXor => AluOp::Xor,
        BinaryOp::Shl | BinaryOp::ShlUnchecked => AluOp::Shl,
        BinaryOp::Shr | BinaryOp::ShrUnchecked => {
            if signed {
                AluOp::Sar
            } else {
                AluOp::Shr
            }
        }
        _ => return None,
    })
}

pub(crate) const fn align_up(v: u32, align: u32) -> u32 {
    if align <= 1 {
        return v;
    }
    let rem = v % align;
    if rem == 0 { v } else { v + (align - rem) }
}
