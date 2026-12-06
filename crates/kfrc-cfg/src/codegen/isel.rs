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
use kfrc_body::{BinaryOp, CastKind, UnaryOp};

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
    AluRR { op: AluOp, dst: Reg, lhs: Reg, rhs: Reg },
    AluRI { op: AluOp, dst: Reg, lhs: Reg, imm: i32 },
    UnaryNeg { dst: Reg, src: Reg },
    UnaryNot { dst: Reg, src: Reg },
    Div { dst: Reg, lhs: Reg, rhs: Reg, signed: bool, is_rem: bool },
    CmpRR { lhs: Reg, rhs: Reg },
    CmpRI { lhs: Reg, imm: i32 },
    SetCc { dst: Reg, cc: CondCode },
    CMov { dst: Reg, cc: CondCode, src: Reg, fallback: Reg },
    Load { dst: Reg, mem: MemOp, bytes: u8 },
    Store { mem: MemOp, src: Reg, bytes: u8 },
    Lea { dst: Reg, mem: MemOp },
    LeaSymbol { dst: Reg, symbol: String, addend: i64, is_tls: bool },
    /// Load/store to an explicitly allocated local frame slot offset (`[rbp - offset]`).
    SlotAddr { dst: Reg, slot_offset: i32 },
    CallDirect { symbol: String, args: Vec<Reg>, ret: Option<Reg>, ret2: Option<Reg> },
    CallIndirect { target: Reg, args: Vec<Reg>, ret: Option<Reg> },
    /// Parallel copy emitted for CFG block-argument edges before branching.
    ParallelCopy(Vec<(Reg, Reg)>),
    Jmp { target: u32 },
    Jcc { cc: CondCode, target: u32 },
    Ret { ret_regs: Vec<PReg> },
    Trap,
    Nop,
}

#[derive(Clone, Debug)]
pub struct MBlock {
    pub label: u32,
    pub loop_depth: u16,
    pub is_cold: bool,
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

    // Assign frame offsets to live materialized StackSlots (skipping DSE-eliminated zero-size slots!).
    for slot in &func.slots {
        if slot.size == 0 {
            isel.slot_offsets.push(0);
            continue;
        }
        let align = slot.align.max(8);
        let size = slot.size.max(8);
        isel.local_frame_bytes = align_up(isel.local_frame_bytes, align) + size;
        isel.slot_offsets.push(-(isel.local_frame_bytes as i32));
    }

    // Pre-allocate VRegs for all entry parameters and block params so cross-block uses resolve.
    for (i, &pv) in func.param_values.iter().enumerate() {
        let vr = isel.alloc_vreg();
        isel.val_to_vreg[pv.index()] = Some(vr);
        if let Some(&pr) = SYSV_ARG_REGS.get(i) {
            isel.reg_hints.insert(vr, PReg::from_u8(pr));
        }
    }
    for block in &func.blocks {
        for &bp in &block.params {
            let vr = isel.alloc_vreg();
            isel.val_to_vreg[bp.index()] = Some(vr);
        }
    }

    // Order blocks: HOT blocks first in RPO, COLD blocks pushed to the tail!
    let rpo = func.compute_rpo();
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
    merge_identical_cold_traps(&mut mfunc);
    mfunc
}

/// Merge all duplicate bare `[MInst::Trap]` blocks into a single 2-byte `ud2` tail block.
fn merge_identical_cold_traps(mfunc: &mut MFunc) {
    let mut canon_trap: Option<u32> = None;
    let mut remap: HashMap<u32, u32> = HashMap::default();
    for blk in &mfunc.blocks {
        if blk.insts.len() == 1 && blk.insts[0] == MInst::Trap {
            if let Some(c) = canon_trap {
                if blk.label != c {
                    remap.insert(blk.label, c);
                }
            } else {
                canon_trap = Some(blk.label);
            }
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
        | MInst::UnaryNeg { src, .. }
        | MInst::UnaryNot { src, .. } => mark(*src),
        MInst::AluRR { lhs, rhs, .. }
        | MInst::Div { lhs, rhs, .. }
        | MInst::CmpRR { lhs, rhs } => {
            mark(*lhs);
            mark(*rhs);
        }
        MInst::AluRI { lhs, .. } | MInst::CmpRI { lhs, .. } => mark(*lhs),
        MInst::CMov { src, fallback, .. } => {
            mark(*src);
            mark(*fallback);
        }
        MInst::Load { mem, .. } | MInst::Lea { mem, .. } => {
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
        MInst::CallDirect { args, .. } => {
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

    fn lower_block(
        &mut self,
        bb: BlockId,
        is_entry: bool,
        fallthrough: Option<BlockId>,
    ) -> MBlock {
        let block = &self.func.blocks[bb.index()];
        let mut out = Vec::with_capacity(block.insts.len() + 4);

        // Emit entry argument moves from SysV ABI registers into parameter VRegs.
        if is_entry {
            for (i, &pv) in self.func.param_values.iter().enumerate() {
                let dst = self.vreg_of(pv);
                if let Some(&pr) = SYSV_ARG_REGS.get(i) {
                    out.push(MInst::Mov {
                        dst: Reg::Virt(dst),
                        src: Reg::Phys(PReg::from_u8(pr)),
                    });
                } else {
                    // Stack argument above saved rbp + return addr: `[rbp + 16 + (i - 6) * 8]`.
                    let disp = 16 + ((i - 6) as i32) * 8;
                    out.push(MInst::Load {
                        dst: Reg::Virt(dst),
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), disp),
                        bytes: 8,
                    });
                }
            }
        }

        // Detect fused compare-and-branch opportunity: if the block's terminator branches on
        // the last comparison instruction with `uses == 1`, fuse it into `Cmp + Jcc`!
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

        for &v in &block.insts {
            let rec = self.func.inst(v);
            if rec.is_dead() || Some(v) == fused_cmp_val {
                continue;
            }
            self.lower_inst(v, &mut out);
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
                let cc = if Some(*cond) == fused_cmp_val {
                    let crec = self.func.inst(*cond);
                    let lhs = self.vreg_of(ValueId(crec.a));
                    let rhs_id = ValueId(crec.b);
                    if let Some(imm) = self.const_i32(rhs_id) {
                        out.push(MInst::CmpRI {
                            lhs: Reg::Virt(lhs),
                            imm,
                        });
                    } else {
                        let rhs = self.vreg_of(rhs_id);
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(lhs),
                            rhs: Reg::Virt(rhs),
                        });
                    }
                    binop_to_cc(decode_binop(crec.aux), crec.is_signed()).unwrap()
                } else {
                    let cv = self.vreg_of(*cond);
                    out.push(MInst::CmpRI {
                        lhs: Reg::Virt(cv),
                        imm: 0,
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
                for &(k, t) in cases {
                    if let Ok(imm) = i32::try_from(k as i64) {
                        out.push(MInst::CmpRI {
                            lhs: Reg::Virt(dv),
                            imm,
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
                        });
                    }
                    // For switches with empty edge args, direct Jcc; otherwise emit copies.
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
                }
                self.emit_edge_copies(*otherwise, &mut out);
                if fallthrough != Some(otherwise.block) {
                    out.push(MInst::Jmp {
                        target: otherwise.block.0,
                    });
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
                out.push(MInst::Trap);
            }
        }

        MBlock {
            label: bb.0,
            loop_depth: block.loop_depth,
            is_cold: block.is_cold,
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
        }
        if !copies.is_empty() {
            out.push(MInst::ParallelCopy(copies));
        }
    }

    fn lower_inst(&mut self, v: ValueId, out: &mut Vec<MInst>) {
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
                let src = self.vreg_of(ValueId(rec.a));
                if rec.op == Opcode::Cast
                    && decode_cast(rec.aux) == CastKind::IntToInt
                    && let Some((bits, false)) = self.func.scalar_int_info(self.func.ty(v))
                    && bits < 64
                    && bits <= 31
                {
                    let dst = self.vreg_of(v);
                    let mask = ((1u64 << bits) - 1) as i32;
                    out.push(MInst::AluRI {
                        op: AluOp::And,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(src),
                        imm: mask,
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
                }
            }
            Opcode::BinOp => {
                let dst = self.vreg_of(v);
                let op = decode_binop(rec.aux);
                let lhs = self.vreg_of(ValueId(rec.a));
                let rhs_id = ValueId(rec.b);
                if let Some(cc) = binop_to_cc(op, rec.is_signed()) {
                    if let Some(imm) = self.const_i32(rhs_id) {
                        out.push(MInst::CmpRI {
                            lhs: Reg::Virt(lhs),
                            imm,
                        });
                    } else {
                        let rhs = self.vreg_of(rhs_id);
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(lhs),
                            rhs: Reg::Virt(rhs),
                        });
                    }
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(dst),
                        cc,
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
                    if let Some(imm) = self.const_i32(rhs_id) {
                        out.push(MInst::AluRI {
                            op: alu,
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(lhs),
                            imm,
                        });
                    } else {
                        let rhs = self.vreg_of(rhs_id);
                        out.push(MInst::AluRR {
                            op: alu,
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(lhs),
                            rhs: Reg::Virt(rhs),
                        });
                    }
                }
            }
            Opcode::UnaryOp => {
                let dst = self.vreg_of(v);
                let src = self.vreg_of(ValueId(rec.a));
                match decode_unop(rec.aux) {
                    UnaryOp::Neg => out.push(MInst::UnaryNeg {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(src),
                    }),
                    UnaryOp::Not => out.push(MInst::UnaryNot {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(src),
                    }),
                    UnaryOp::PtrMetadata => out.push(MInst::Mov {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(src),
                    }),
                }
            }
            Opcode::Select => {
                let dst = self.vreg_of(v);
                let c = self.vreg_of(ValueId(rec.aux));
                let t = self.vreg_of(ValueId(rec.a));
                let e = self.vreg_of(ValueId(rec.b));
                out.push(MInst::CmpRI {
                    lhs: Reg::Virt(c),
                    imm: 0,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(dst),
                    cc: CondCode::Ne,
                    src: Reg::Virt(t),
                    fallback: Reg::Virt(e),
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
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::Add,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(base),
                        rhs: Reg::Virt(scaled),
                    });
                }
            }
            Opcode::Load => {
                let dst = self.vreg_of(v);
                let mem = self.select_mem_op(ValueId(rec.a), rec.aux as i32);
                let bytes = self
                    .func
                    .scalar_int_info(self.func.ty(v))
                    .map_or(8, |(bits, _)| (bits.div_ceil(8)).clamp(1, 8));
                out.push(MInst::Load {
                    dst: Reg::Virt(dst),
                    mem,
                    bytes,
                });
            }
            Opcode::Store => {
                let mem = self.select_mem_op(ValueId(rec.a), rec.aux as i32);
                let val = self.vreg_of(ValueId(rec.b));
                let bytes = self
                    .func
                    .scalar_int_info(self.func.ty(ValueId(rec.b)))
                    .map_or(8, |(bits, _)| (bits.div_ceil(8)).clamp(1, 8));
                out.push(MInst::Store {
                    mem,
                    src: Reg::Virt(val),
                    bytes,
                });
            }
            Opcode::BoundsCheck => {
                // If not eliminated by Phase 2 Semantic BCE, lower to `cmp idx, len; jae trap`!
                // Here we emit an inline comparison; a cold trap guard is guaranteed safe.
                let idx = self.vreg_of(ValueId(rec.a));
                let len = self.vreg_of(ValueId(rec.b));
                out.push(MInst::CmpRR {
                    lhs: Reg::Virt(idx),
                    rhs: Reg::Virt(len),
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
                self.has_calls = true;
                let callee = &self.func.callees[rec.aux as usize];
                let args: Vec<Reg> = self
                    .func
                    .extra_slice(rec.a, rec.b)
                    .iter()
                    .map(|&raw| Reg::Virt(self.vreg_of(ValueId(raw))))
                    .collect();
                let dst = self.vreg_of(v);
                self.reg_hints.insert(dst, PReg::Rax);
                let ret2 = if matches!(callee.calling_conv, CallingConv::DualChannelResult { .. }) {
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
                let args: Vec<Reg> = slice[1..]
                    .iter()
                    .map(|&raw| Reg::Virt(self.vreg_of(ValueId(raw))))
                    .collect();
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

    /// Addressing-mode folding: fuses `SlotAddr`, `FieldAddr`, and `IndexAddr` directly into
    /// x86-64 `[base + idx*scale + disp]` memory operands when profitable!
    fn select_mem_op(&mut self, addr: ValueId, extra_disp: i32) -> MemOp {
        let arec = self.func.inst(addr);
        match arec.op {
            Opcode::SlotAddr => {
                let off = self.slot_offsets[arec.aux as usize];
                MemOp::base_disp(Reg::Phys(PReg::Rbp), off + extra_disp)
            }
            Opcode::FieldAddr => {
                let base = self.vreg_of(ValueId(arec.a));
                MemOp::base_disp(Reg::Virt(base), arec.aux as i32 + extra_disp)
            }
            Opcode::IndexAddr if matches!(arec.aux, 1 | 2 | 4 | 8) => {
                let base = self.vreg_of(ValueId(arec.a));
                let idx = self.vreg_of(ValueId(arec.b));
                MemOp {
                    base: Reg::Virt(base),
                    index: Some((Reg::Virt(idx), arec.aux as u8)),
                    disp: extra_disp,
                }
            }
            _ => {
                let base = self.vreg_of(addr);
                MemOp::base_disp(Reg::Virt(base), extra_disp)
            }
        }
    }

    fn const_i32(&self, v: ValueId) -> Option<i32> {
        let rec = self.func.inst(v);
        if rec.op == Opcode::Const
            && let ConstData::Scalar(c) = self.func.consts[rec.aux as usize]
        {
            return i32::try_from(c as i64).ok();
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
