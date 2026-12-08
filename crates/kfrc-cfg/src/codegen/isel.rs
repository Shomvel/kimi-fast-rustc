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

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{
    BinaryOp, BitCountKind, CastKind, FloatIntrinsic, FunctionAbi, FunnelDirection,
    IntegerIntrinsic, PassMode, ScalarAbi, Simd128Op, TypeOracle, TypeShape, UnaryOp,
};

use crate::abi::{INTERNAL_FAST_RET_REGS, SYSV_ARG_REGS, SYSV_RET_REGS};
use crate::alias::AliasDomain;
use crate::ir::{
    BlockId, CallingConv, ConstData, Function, JumpTarget, Opcode, Terminator, ValueFact, ValueId,
    decode_binop, decode_cast, decode_float_intrinsic, decode_simd128, decode_unop,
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
    /// High 64 bits of 64×64→128 multiplication (`mul`/`imul`, clobbers `rax`/`rdx` like `Div`).
    MulHi { dst: Reg, lhs: Reg, rhs: Reg, signed: bool },
    /// Full 64×64→128 multiplication in ONE hardware `mul`/`imul` (`rax` -> `dst_lo`, `rdx` -> `dst_hi`).
    MulWide { dst_lo: Reg, dst_hi: Reg, lhs: Reg, rhs: Reg, signed: bool },
    /// Hardware bit-count (`popcnt` / `bsr` / `bsf`) for `u8/u16/u32/u64`.
    BitOp { kind: BitCountKind, bits: u8, dst: Reg, src: Reg, nonzero: bool },
    /// Double-precision right shift immediate (`shrdq $imm, hi, dst`):
    /// computes `(lo >> imm) | (hi << (64 - imm))` for `1 <= imm <= 63`.
    ShrdImm { dst: Reg, lo: Reg, hi: Reg, imm: u8 },
    /// 64-bit add capturing unsigned carry (`addq`, never `leaq`):
    /// `dst_lo = lhs + rhs`; if `carry` is `Some(c)`, `c = CF (0/1)`; always sets `CF`.
    AddCarry { dst_lo: Reg, carry: Option<Reg>, lhs: Reg, rhs: Reg },
    /// 64-bit add-with-carry register (`adcq rhs, dst`), consuming `CF` from preceding `AddCarry`.
    AdcRR { dst: Reg, lhs: Reg, rhs: Reg },
    /// 64-bit add-with-carry immediate (`adcq $imm, dst`), consuming `CF` from preceding `AddCarry`.
    AdcRI { dst: Reg, lhs: Reg, imm: i32 },
    /// Hardware bit-rotation immediate (`rol`/`ror $imm, dst`) for `8/16/32/64`-bit integers.
    RotateImm { dst: Reg, src: Reg, imm: u8, left: bool, bits: u8 },
    /// Hardware bit-rotation by `%cl` (`rol`/`ror %cl, dst`) for `8/16/32/64`-bit integers.
    RotateCl { dst: Reg, src: Reg, cnt: Reg, left: bool, bits: u8 },
    /// Hardware add/sub capturing `CF` (unsigned) or `OF` (signed) atomically (`add`/`sub` + `setc`/`seto`).
    AluOverflow {
        is_sub: bool,
        signed: bool,
        is_32: bool,
        dst: Reg,
        ovf: Reg,
        lhs: Reg,
        rhs: Reg,
    },
    /// Hardware byte-swap (`rol16` / `bswap32` / `bswap64`).
    Bswap { bits: u8, dst: Reg, src: Reg },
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
    /// Atomic TSO load: encodes identically to `Load`, but acts as a hard memory barrier
    /// in post-RA peepholes (never forwarded, cached, merged, or eliminated).
    AtomicLoad { dst: Reg, mem: MemOp, bytes: u8 },
    /// Atomic TSO store: emits `mov` (+ `mfence` when `seq_cst`), acts as a hard memory
    /// barrier in post-RA peepholes (never forwarded, cached, merged, or eliminated).
    AtomicStore { mem: MemOp, src: Reg, bytes: u8, seq_cst: bool },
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
    CallIndirect { target: Reg, args: Vec<Reg>, ret: Option<Reg>, ret2: Option<Reg> },
    /// Parallel copy emitted for CFG block-argument edges before branching.
    ParallelCopy(Vec<(Reg, Reg)>),
    Jmp { target: u32 },
    Jcc { cc: CondCode, target: u32 },
    /// Dense RIP-relative 32-bit offset jump table (`0 <= idx < targets.len()`, clobbers `tmp` & `R11`).
    JumpTable { idx: Reg, tmp: Reg, targets: Vec<u32> },
    Ret { ret_regs: Vec<PReg> },
    /// Hardware memory fence (`mfence`, 3 bytes: `0f ae f0`), zero register clobbers!
    MFence,
    /// Move 32/64-bit GPR bits into `xmm` (low lane) for float/SIMD/SysV ABI.
    MovToXmm { xmm: u8, src: Reg, is_f32: bool },
    /// Insert 64-bit GPR bits into high 64-bit lane of `xmm` (`punpcklqdq`).
    MovHiToXmm { xmm: u8, src: Reg },
    /// Extract 32/64-bit low lane of `xmm` into GPR.
    MovFromXmm { dst: Reg, xmm: u8, is_f32: bool },
    /// Extract high 64-bit lane of `xmm` into GPR (`movhlps` + `movq`).
    MovHiFromXmm { dst: Reg, xmm: u8 },
    /// Register-to-register 128-bit XMM move (`movdqa dst, src`).
    MovXmm { dst: u8, src: u8 },
    /// Direct 128-bit unaligned memory load into XMM (`movdqu xmm, [mem]`).
    LoadXmm128 { xmm: u8, mem: MemOp },
    /// Direct 128-bit unaligned store from XMM to memory (`movdqu [mem], xmm`).
    StoreXmm128 { mem: MemOp, xmm: u8 },
    /// Scalar SSE2 float binary op on `dst = dst op rhs` (`Add`/`Sub`/`Mul`/`Div`).
    FloatBinOpXmm {
        op: BinaryOp,
        is_f32: bool,
        dst: u8,
        rhs: u8,
    },
    /// Scalar SSE2 IEEE-754 float comparison `lhs cmp rhs` -> boolean `0/1` in `dst`.
    FloatCmpXmm {
        op: BinaryOp,
        is_f32: bool,
        dst: Reg,
        lhs: u8,
        rhs: u8,
    },
    /// Scalar SSE2 float/int conversion (`IntToFloat`, `FloatToInt`, `FloatToFloat`).
    FloatCastXmm {
        kind: CastKind,
        src_bits: u8,
        src_signed: bool,
        dst_bits: u8,
        dst_signed: bool,
        dst: Reg,
        src: Reg,
    },
    /// Scalar SSE2 float intrinsic on `xmm0[, xmm1] -> xmm0` (`Sqrt`/`MinNum`/`MaxNum`/`Minimum`/`Maximum`).
    FloatUnaryXmm { op: FloatIntrinsic, is_f32: bool },
    /// 128-bit integer SIMD op on `dst[, rhs]` -> `dst` (or `bitmask_dst` GPR for `Bitmask*`).
    Simd128Xmm {
        op: Simd128Op,
        dst: u8,
        rhs: u8,
        bitmask_dst: Option<Reg>,
    },
    /// Native 256-bit (AVX2 `ymm`) / 512-bit (AVX-512 `zmm`) unaligned memory load.
    LoadVecWide { reg: u8, mem: MemOp, is_512: bool },
    /// AVX2 `vmovd xmm_dst, src32; vpbroadcastb ymm_dst, xmm_dst` (zero-STLF 256-bit byte splat).
    BroadcastVec256 { dst: u8, src: Reg },
    /// Native 256-bit (AVX2 `ymm`) / 512-bit (AVX-512 `zmm`) unaligned memory store.
    StoreVecWide { mem: MemOp, reg: u8, is_512: bool },
    /// Native 256-bit / 512-bit vector register-to-register move (`vmovdqa`/`vmovdqa64`).
    MovVecWide { dst: u8, src: u8, is_512: bool },
    /// Native 3-operand VEX (256-bit `ymm`) / EVEX (512-bit `zmm`) SIMD operation.
    /// When `rhs_mem` is `Some(mem)`, encodes the reg-mem form (`op dst, lhs, [mem]`),
    /// eliminating an intermediate `LoadVecWide` and freeing a scratch vector register!
    SimdWideXmm {
        op: Simd128Op,
        dst: u8,
        lhs: u8,
        rhs: u8,
        rhs_mem: Option<MemOp>,
        is_512: bool,
        bitmask_dst: Option<Reg>,
    },
    /// Clear upper YMM/ZMM state before SSE/SysV transitions (`vzeroupper`).
    VZeroUpper,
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
    /// True if register allocator allocated `PReg::Rbp` as a callee-saved GPR (0-frame function).
    pub rbp_as_gpr: bool,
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
        slot_escaped: Vec::new(),
        slot_dead_at_block_exit: Vec::new(),
        next_vreg: 0,
        next_synth_label: func.blocks.len() as u32,
        extra_blocks: Vec::new(),
        remat_consts: HashMap::default(),
        reg_hints: HashMap::default(),
        local_frame_bytes: 0,
        has_calls: false,
        val_to_xmm: HashMap::default(),
        xmm_owner: [None; 16],
        xmm_alias_count: [0; 16],
        xmm_last_use: HashMap::default(),
        xmm_only_vals: HashSet::default(),
        xmm_cur_pos: 0,
        xmm_rr_cursor: 3,
        pinned_xmm_mask: 0,
        narrow_written_slots: HashSet::default(),
        cur_block_hot_loop: false,
        cur_block_is_cold: false,
        uses_avx2: false,
        uses_avx512: false,
        vec_slots: Vec::new(),
        vec_slot_last_use: HashMap::default(),
        vec_lru: 0,
        loop_vec_plans: Vec::new(),
        block_to_vec_plan: HashMap::default(),
        preheader_to_vec_plan: HashMap::default(),
        cur_loop_vec_plan: None,
        loop_xmm_plans: Vec::new(),
        block_to_xmm_plan: HashMap::default(),
        preheader_to_xmm_plan: HashMap::default(),
        cur_loop_xmm_plan: None,
        sole_pred_exit: HashMap::default(),
        cur_defer_exit_vals: None,
        deferred_exit_unpacks: HashMap::default(),
        loop_xmm_wb_tramps: HashMap::default(),
        loop_wb_tramps: HashMap::default(),
        const_div_cache: HashMap::default(),
        tail_blocks: Vec::new(),
    };
    let mut has_simd128 = false;
    for block in &func.blocks {
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            if rec.op == Opcode::SimdWide {
                let (is_512, _) = crate::ir::decode_simd_wide(rec.aux);
                if is_512 {
                    isel.uses_avx512 = true;
                } else {
                    isel.uses_avx2 = true;
                }
            } else if rec.op == Opcode::Simd128 {
                has_simd128 = true;
            }
        }
    }

    // Order blocks: HOT blocks first in RPO, COLD blocks pushed to the tail!
    let rpo = func.compute_rpo();

    // Assign frame offsets to live materialized StackSlots using interval coloring so
    // non-overlapping local temporaries share `[rbp - off]` slots (keeping offsets in disp8!).
    let (slot_escaped, slot_dead_at_block_exit) = assign_colored_slot_offsets(
        func,
        &rpo,
        &mut isel.slot_offsets,
        &mut isel.local_frame_bytes,
    );
    isel.slot_escaped = slot_escaped;
    isel.slot_dead_at_block_exit = slot_dead_at_block_exit;

    // Cross-block loop-resident `YMM`/`ZMM` vector slot pinning (only for AVX2/AVX-512 fns):
    // pins up to 8 hot loop vector accumulators/constants into `ymm/zmm8..=15` across loop
    // iterations with a single preheader `LoadVecWide` and exit-edge `StoreVecWide` writeback!
    if isel.uses_avx2 || isel.uses_avx512 {
        let (plans, b2p, pre2p) = compute_loop_vec_plans(
            func,
            &isel.slot_offsets,
            &isel.slot_escaped,
            &isel.slot_dead_at_block_exit,
        );
        isel.loop_vec_plans = plans;
        isel.block_to_vec_plan = b2p;
        isel.preheader_to_vec_plan = pre2p;
    }

    // Track slots written by `< 16B` stores so 16B `LoadXmm128` on non-narrow slots avoids STLF stalls.
    if has_simd128 {
        isel.narrow_written_slots = compute_narrow_written_slots(func);
        let (xplans, xb2p, xpre2p) = compute_loop_xmm_plans(
            func,
            &isel.slot_offsets,
            &isel.slot_escaped,
            &isel.slot_dead_at_block_exit,
            &isel.block_to_vec_plan,
        );
        isel.loop_xmm_plans = xplans;
        isel.block_to_xmm_plan = xb2p;
        isel.preheader_to_xmm_plan = xpre2p;
        if !isel.block_to_xmm_plan.is_empty() {
            let preds = func.predecessors();
            let rpo_set: HashSet<BlockId> = rpo.iter().copied().collect();
            for (&bb, &pi) in &isel.block_to_xmm_plan {
                let mut exit_succs: Vec<BlockId> = Vec::new();
                func.blocks[bb.index()].term.for_each_target(|t| {
                    if !isel.loop_xmm_plans[pi].hot_blocks.contains(&t.block)
                        && !exit_succs.contains(&t.block)
                    {
                        exit_succs.push(t.block);
                    }
                });
                if exit_succs.len() == 1 {
                    let exit_bb = exit_succs[0];
                    let rpreds: Vec<BlockId> = preds[exit_bb.index()]
                        .iter()
                        .copied()
                        .filter(|p| rpo_set.contains(p))
                        .collect();
                    if rpreds.len() == 1 && rpreds[0] == bb {
                        isel.sole_pred_exit.insert(bb, exit_bb);
                    }
                }
            }
        }
    }

    // Pre-allocate VRegs for all entry parameters and block params so cross-block uses resolve.
    // Respect `PassMode::Ignore` (0 ABI regs), float `DirectScalar` (`xmm0..7`), and `Pair`/`ScalarPair`!
    let mut abi_reg_idx = 0usize;
    for (i, &pv) in func.param_values.iter().enumerate() {
        let mode = func.abi.args.get(i).copied().unwrap_or(PassMode::Direct);
        let vr = isel.alloc_vreg();
        isel.val_to_vreg[pv.index()] = Some(vr);
        match mode {
            PassMode::Ignore => continue,
            PassMode::DirectScalar(ScalarAbi { is_float: true, .. }) => {
                // Passed in `xmm0..7`, no GPR slot consumed.
                continue;
            }
            PassMode::ScalarPair(p) => {
                if !p[0].is_float {
                    if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                        isel.reg_hints.insert(vr, PReg::from_u8(pr));
                    }
                    abi_reg_idx += 1;
                }
                let hi = isel.alloc_vreg();
                isel.val_to_vreg_hi[pv.index()] = Some(hi);
                if !p[1].is_float {
                    if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                        isel.reg_hints.insert(hi, PReg::from_u8(pr));
                    }
                    abi_reg_idx += 1;
                }
            }
            PassMode::Vector { bytes: 16 } => {
                // Passed in a full 128-bit `xmm0..7` register (2 words `(lo, hi)`).
                let hi = isel.alloc_vreg();
                isel.val_to_vreg_hi[pv.index()] = Some(hi);
                continue;
            }
            PassMode::Cast(cast) => {
                if let Some(l0) = cast.lanes[0]
                    && !l0.is_float
                {
                    if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                        isel.reg_hints.insert(vr, PReg::from_u8(pr));
                    }
                    abi_reg_idx += 1;
                }
                if let Some(l1) = cast.lanes[1] {
                    let hi = isel.alloc_vreg();
                    isel.val_to_vreg_hi[pv.index()] = Some(hi);
                    if !l1.is_float {
                        if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                            isel.reg_hints.insert(hi, PReg::from_u8(pr));
                        }
                        abi_reg_idx += 1;
                    }
                }
            }
            PassMode::Pair
            | PassMode::DirectScalar(ScalarAbi {
                is_float: false,
                bits: 128,
                ..
            }) => {
                if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                    isel.reg_hints.insert(vr, PReg::from_u8(pr));
                }
                abi_reg_idx += 1;
                let hi = isel.alloc_vreg();
                isel.val_to_vreg_hi[pv.index()] = Some(hi);
                if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                    isel.reg_hints.insert(hi, PReg::from_u8(pr));
                }
                abi_reg_idx += 1;
            }
            PassMode::Direct if isel.is_128_int(func.ty(pv)).is_some() => {
                if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                    isel.reg_hints.insert(vr, PReg::from_u8(pr));
                }
                abi_reg_idx += 1;
                let hi = isel.alloc_vreg();
                isel.val_to_vreg_hi[pv.index()] = Some(hi);
                if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                    isel.reg_hints.insert(hi, PReg::from_u8(pr));
                }
                abi_reg_idx += 1;
            }
            _ => {
                if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                    isel.reg_hints.insert(vr, PReg::from_u8(pr));
                }
                abi_reg_idx += 1;
            }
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
        if !isel.extra_blocks.is_empty() {
            mblocks.append(&mut isel.extra_blocks);
        }
    }
    if !isel.tail_blocks.is_empty() {
        mblocks.append(&mut isel.tail_blocks);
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
        rbp_as_gpr: false,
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
) -> (Vec<bool>, Vec<bool>) {
    let n_slots = func.slots.len();
    slot_offsets.resize(n_slots, 0);
    if n_slots == 0 {
        return (Vec::new(), Vec::new());
    }

    // Track which slot(s) each SSA value derives from via `SlotAddr`/`Copy`/`PtrToPtr`/`FieldAddr`.
    let mut val_slot: Vec<Option<(usize, u32)>> = vec![None; func.insts.len()];
    let mut slot_min = vec![usize::MAX; n_slots];
    let mut slot_max = vec![0usize; n_slots];
    let mut slot_addr_escaped = vec![false; n_slots];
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
                        val_slot[v.index()] = Some((si, 0));
                    }
                }
                Opcode::Copy => {
                    if let Some(so) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some(so);
                    }
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {
                    if let Some(so) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some(so);
                    }
                }
                Opcode::FieldAddr => {
                    if let Some((si, off)) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some((si, off.saturating_add(rec.aux)));
                    }
                }
                Opcode::IndexAddr => {
                    if let Some((si, _)) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some((si, u32::MAX));
                        slot_min[si] = slot_min[si].min(ri);
                        slot_max[si] = slot_max[si].max(ri);
                        // Dynamic index: `slot_info_of` cannot resolve static offset -> treat as escaped.
                        slot_addr_escaped[si] = true;
                    }
                }
                Opcode::Load => {
                    if let Some((si, _)) = val_slot[rec.a as usize] {
                        slot_min[si] = slot_min[si].min(ri);
                        slot_max[si] = slot_max[si].max(ri);
                    }
                }
                Opcode::Store => {
                    if let Some((si, _)) = val_slot[rec.a as usize] {
                        slot_min[si] = slot_min[si].min(ri);
                        slot_max[si] = slot_max[si].max(ri);
                    }
                    if let Some((si, _)) = val_slot[rec.b as usize] {
                        slot_addr_escaped[si] = true;
                    }
                }
                Opcode::SimdWide => {
                    for &raw in func.extra_slice(rec.a, rec.b) {
                        if (raw as usize) < val_slot.len()
                            && let Some((si, _)) = val_slot[raw as usize]
                        {
                            slot_min[si] = slot_min[si].min(ri);
                            slot_max[si] = slot_max[si].max(ri);
                        }
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    for (idx, &raw) in args.iter().enumerate() {
                        if (raw as usize) < val_slot.len()
                            && let Some((si, _)) = val_slot[raw as usize]
                        {
                            slot_min[si] = slot_min[si].min(ri);
                            slot_max[si] = slot_max[si].max(ri);
                            if idx >= 2 {
                                slot_addr_escaped[si] = true;
                            }
                        }
                    }
                }
                Opcode::Call | Opcode::CallIndirect => {
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < val_slot.len()
                            && let Some((si, _)) = val_slot[op.index()]
                        {
                            slot_addr_escaped[si] = true;
                        }
                    });
                }
                _ => {
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < val_slot.len()
                            && let Some((si, _)) = val_slot[op.index()]
                        {
                            slot_addr_escaped[si] = true;
                        }
                    });
                }
            }
        }
        // Any slot passed across a terminator edge or returned is conservatively function-wide.
        if let Terminator::Return(Some(rv)) = block.term
            && let Some((si, _)) = val_slot[rv.index()]
        {
            slot_addr_escaped[si] = true;
        }
        block.term.for_each_target(|t| {
            for &arg in func.edge_arg_slice(t.args) {
                if let Some((si, _)) = val_slot[arg.index()] {
                    slot_addr_escaped[si] = true;
                }
            }
        });
    }

    // Identify single-block unescaped vector/temp slots where every read inside the sole block
    // is strictly preceded by a write to those same bytes in that block (provably dead at block
    // exit even when the block is inside a loop, including multi-vector `[__m256i; 4]` temps!).
    let mut slot_dead_at_block_exit = vec![false; n_slots];
    let write_chunk_mask = |off: u32, len: u32| -> Option<u64> {
        if off % 4 != 0 || len == 0 || len % 4 != 0 {
            return None;
        }
        let end = off.checked_add(len)?;
        if end > 256 {
            return None;
        }
        let lo = off / 4;
        let hi = end / 4;
        let bits = hi - lo;
        let m = if bits == 64 {
            u64::MAX
        } else {
            ((1u64 << bits) - 1) << lo
        };
        Some(m)
    };
    let read_chunk_mask = |off: u32, len: u32| -> Option<u64> {
        if len == 0 {
            return Some(0);
        }
        let end = off.checked_add(len)?;
        let lo = off / 4;
        let hi = end.div_ceil(4);
        if hi > 64 {
            return None;
        }
        let bits = hi - lo;
        let m = if bits == 64 {
            u64::MAX
        } else {
            ((1u64 << bits) - 1) << lo
        };
        Some(m)
    };
    for si in 0..n_slots {
        if slot_addr_escaped[si]
            || func.slots[si].is_indirect_ret
            || func.slots[si].size == 0
            || slot_min[si] == usize::MAX
            || slot_min[si] != slot_max[si]
        {
            continue;
        }
        let bb = rpo[slot_min[si]];
        let slot_sz = func.slots[si].size;
        let mut written: u64 = 0;
        let mut any_write = false;
        let mut ok = slot_sz <= 256;
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr | Opcode::Copy | Opcode::FieldAddr => continue,
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => continue,
                Opcode::SimdWide => {
                    let (is_512, sop) = crate::ir::decode_simd_wide(rec.aux);
                    let wbytes: u32 = if is_512 { 64 } else { 32 };
                    let args = func.extra_slice(rec.a, rec.b);
                    if !sop.is_bitmask() && args.len() >= 2 {
                        let dst_s = val_slot[args[0] as usize];
                        let lhs_s = if sop.splat_bits().is_none() {
                            val_slot[args[1] as usize]
                        } else {
                            None
                        };
                        let rhs_s = if sop.splat_bits().is_none() && args.len() >= 3 {
                            val_slot[args[2] as usize]
                        } else {
                            None
                        };
                        let touched = dst_s.is_some_and(|(s, _)| s == si)
                            || lhs_s.is_some_and(|(s, _)| s == si)
                            || rhs_s.is_some_and(|(s, _)| s == si);
                        if !touched {
                            continue;
                        }
                        if !ok {
                            if dst_s == Some((si, 0))
                                && wbytes >= slot_sz
                                && lhs_s.is_none_or(|(s, _)| s != si)
                                && rhs_s.is_none_or(|(s, _)| s != si)
                            {
                                slot_dead_at_block_exit[si] = true;
                            }
                            break;
                        }
                        if let Some((s, off)) = lhs_s
                            && s == si
                            && read_chunk_mask(off, wbytes)
                                .is_none_or(|m| (written & m) != m)
                        {
                            ok = false;
                            break;
                        }
                        if let Some((s, off)) = rhs_s
                            && s == si
                            && read_chunk_mask(off, wbytes)
                                .is_none_or(|m| (written & m) != m)
                        {
                            ok = false;
                            break;
                        }
                        if let Some((s, off)) = dst_s
                            && s == si
                        {
                            if let Some(m) = write_chunk_mask(off, wbytes) {
                                written |= m;
                                any_write = true;
                            } else {
                                ok = false;
                                break;
                            }
                        }
                    } else if sop.is_bitmask() && !args.is_empty() {
                        let src_s = val_slot[args[0] as usize];
                        let other_touched = args[1..].iter().any(|&raw| {
                            (raw as usize) < val_slot.len()
                                && val_slot[raw as usize].is_some_and(|(s, _)| s == si)
                        });
                        if other_touched {
                            ok = false;
                            break;
                        }
                        if let Some((s, off)) = src_s
                            && s == si
                            && (!ok
                                || read_chunk_mask(off, wbytes)
                                    .is_none_or(|m| (written & m) != m))
                        {
                            ok = false;
                            break;
                        }
                    } else if args.iter().any(|&raw| {
                        (raw as usize) < val_slot.len()
                            && val_slot[raw as usize].is_some_and(|(s, _)| s == si)
                    }) {
                        ok = false;
                        break;
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        let dst_s = val_slot[args[0] as usize];
                        let src_s = val_slot[args[1] as usize];
                        let touched = dst_s.is_some_and(|(s, _)| s == si)
                            || src_s.is_some_and(|(s, _)| s == si);
                        if !touched {
                            continue;
                        }
                        let cnt_v = ValueId(args[2]);
                        let const_cnt = match func.fact(cnt_v) {
                            crate::ir::ValueFact::Const(c) => Some(c),
                            _ => {
                                let cr = func.inst(cnt_v);
                                if cr.op == Opcode::Const
                                    && let ConstData::Scalar(c) = func.consts[cr.aux as usize]
                                {
                                    Some(c as u64)
                                } else {
                                    None
                                }
                            }
                        };
                        let tot_u64 = const_cnt.and_then(|c| c.checked_mul(u64::from(rec.aux)));
                        if !ok {
                            if dst_s == Some((si, 0))
                                && src_s.is_none_or(|(s, _)| s != si)
                                && tot_u64.is_some_and(|tot| tot >= u64::from(slot_sz))
                            {
                                slot_dead_at_block_exit[si] = true;
                            }
                            break;
                        }
                        let Some(tot) = tot_u64.and_then(|t| u32::try_from(t).ok()) else {
                            ok = false;
                            break;
                        };
                        if let Some((s, off)) = src_s
                            && s == si
                            && read_chunk_mask(off, tot).is_none_or(|m| (written & m) != m)
                        {
                            ok = false;
                            break;
                        }
                        if let Some((s, off)) = dst_s
                            && s == si
                        {
                            if let Some(m) = write_chunk_mask(off, tot) {
                                written |= m;
                                any_write = true;
                            } else {
                                ok = false;
                                break;
                            }
                        }
                    }
                }
                Opcode::Load => {
                    if let Some((s, off)) = val_slot[rec.a as usize]
                        && s == si
                    {
                        let lbytes = func
                            .types
                            .size_align(func.ty(v))
                            .and_then(|sa| u32::try_from(sa.size).ok());
                        if !ok
                            || lbytes
                                .and_then(|lb| read_chunk_mask(off, lb))
                                .is_none_or(|m| (written & m) != m)
                        {
                            ok = false;
                            break;
                        }
                    }
                }
                Opcode::Store => {
                    if let Some((s, off)) = val_slot[rec.a as usize]
                        && s == si
                    {
                        let sbytes = func
                            .types
                            .size_align(func.ty(ValueId(rec.b)))
                            .and_then(|sa| u32::try_from(sa.size).ok());
                        if !ok {
                            break;
                        }
                        if let Some(m) = sbytes.and_then(|sb| write_chunk_mask(off, sb)) {
                            written |= m;
                            any_write = true;
                        } else {
                            ok = false;
                            break;
                        }
                    }
                }
                _ => {
                    let mut touched = false;
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < val_slot.len()
                            && val_slot[op.index()].is_some_and(|(s, _)| s == si)
                        {
                            touched = true;
                        }
                    });
                    if touched {
                        ok = false;
                        break;
                    }
                }
            }
        }
        if ok && any_write {
            slot_dead_at_block_exit[si] = true;
        }
    }

    // For frame interval coloring: if a slot is touched inside any loop, extend its coloring
    // span conservatively across the whole loop range (`0..n_rpo`) so back-edge re-entries never
    // alias another colored slot.
    let mut slot_escaped = slot_addr_escaped.clone();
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

    // Zero-sized slots are skipped above; never leave them at `[rbp + 0]` (saved `%rbp`).
    let mut used_zst = false;
    let zst_off = -((*local_frame_bytes).max(8) as i32);
    for off in slot_offsets.iter_mut() {
        if *off == 0 {
            *off = zst_off;
            used_zst = true;
        }
    }
    if used_zst {
        *local_frame_bytes = (*local_frame_bytes).max(8);
    }
    (slot_addr_escaped, slot_dead_at_block_exit)
}

/// Compute cross-block loop-resident `YMM`/`ZMM` vector slot pinning plans for functions
/// using AVX2/AVX-512. Pins up to 8 hot unescaped 32B/64B local slots (accumulators and
/// loop-invariant vector constants) into `ymm/zmm8..=15`, loading once in the loop
/// preheader and writing back once on loop exit edges!
fn compute_loop_vec_plans(
    func: &Function,
    slot_offsets: &[i32],
    slot_escaped: &[bool],
    slot_dead_at_block_exit: &[bool],
) -> (
    Vec<LoopVecPlan>,
    HashMap<BlockId, usize>,
    HashMap<BlockId, usize>,
) {
    let mut plans: Vec<LoopVecPlan> = Vec::new();
    let mut block_to_plan: HashMap<BlockId, usize> = HashMap::default();
    let mut preheader_to_plan: HashMap<BlockId, usize> = HashMap::default();
    let n_slots = func.slots.len();
    if n_slots == 0 || func.blocks.len() > 1024 {
        return (plans, block_to_plan, preheader_to_plan);
    }

    let dom = crate::ir::DomTree::build(func);
    let preds = func.predecessors();
    let mut val_slot: Vec<Option<(usize, u32)>> = vec![None; func.insts.len()];
    for &bb in &dom.rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        val_slot[v.index()] = Some((si, 0));
                    }
                }
                Opcode::Copy => {
                    val_slot[v.index()] = val_slot[rec.a as usize];
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {
                    val_slot[v.index()] = val_slot[rec.a as usize];
                }
                Opcode::FieldAddr => {
                    if let Some((si, off)) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some((si, off.saturating_add(rec.aux)));
                    }
                }
                _ => {}
            }
        }
    }

    // Visit deepest loops first so innermost hot loops get vector-register priority.
    let mut headers: Vec<BlockId> = dom
        .rpo
        .iter()
        .copied()
        .filter(|&bb| !func.blocks[bb.index()].is_cold && func.blocks[bb.index()].loop_depth > 0)
        .collect();
    headers.sort_by_key(|&bb| std::cmp::Reverse(func.blocks[bb.index()].loop_depth));

    let mut claimed_hot: HashSet<BlockId> = HashSet::default();
    for header in headers {
        if claimed_hot.contains(&header) || preheader_to_plan.contains_key(&header) {
            continue;
        }
        let h_pos = dom.rpo_pos[header.index()];
        let mut outside_preds = Vec::new();
        let mut back_preds = Vec::new();
        for &p in &preds[header.index()] {
            if dom.rpo_pos[p.index()] == u32::MAX {
                continue;
            }
            if dom.rpo_pos[p.index()] >= h_pos {
                back_preds.push(p);
            } else {
                outside_preds.push(p);
            }
        }
        if back_preds.is_empty() || outside_preds.len() != 1 {
            continue;
        }
        let preheader = outside_preds[0];
        if !dom.dominates(preheader, header)
            || claimed_hot.contains(&preheader)
            || preheader_to_plan.contains_key(&preheader)
            || !matches!(
                func.blocks[preheader.index()].term,
                Terminator::Goto(t) if t.block == header
            )
        {
            continue;
        }

        // Collect natural loop blocks.
        let mut loop_blocks: HashSet<BlockId> = HashSet::default();
        loop_blocks.insert(header);
        let mut work = back_preds;
        let mut is_natural = true;
        while let Some(b) = work.pop() {
            if !dom.dominates(header, b) {
                is_natural = false;
                break;
            }
            if loop_blocks.insert(b) {
                for &p in &preds[b.index()] {
                    if !loop_blocks.contains(&p) {
                        work.push(p);
                    }
                }
            }
        }
        if !is_natural {
            continue;
        }
        let hot_blocks: HashSet<BlockId> = loop_blocks
            .iter()
            .copied()
            .filter(|&b| !func.blocks[b.index()].is_cold)
            .collect();
        if hot_blocks.is_empty()
            || hot_blocks.len() > 32
            || hot_blocks
                .iter()
                .any(|b| claimed_hot.contains(b) || preheader_to_plan.contains_key(b))
        {
            continue;
        }

        // Verify hot loop blocks contain no YMM/ZMM-clobbering calls/Simd128/float ops or Returns,
        // and collect per-slot access counts, widths, and write flags.
        let mut loop_ok = true;
        let mut bad_slot: HashSet<usize> = HashSet::default();
        let mut slot_info: HashMap<usize, (u32, bool, bool)> = HashMap::default(); // (count, is_512, written)

        for &hb in &hot_blocks {
            let blk = &func.blocks[hb.index()];
            if matches!(blk.term, Terminator::Return(_)) {
                loop_ok = false;
                break;
            }
            for &v in &blk.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Call
                    | Opcode::CallIndirect
                    | Opcode::Simd128
                    | Opcode::FloatIntrinsic
                    | Opcode::HeapAlloc
                    | Opcode::HeapFree
                    | Opcode::Fence => {
                        loop_ok = false;
                        break;
                    }
                    Opcode::BinOp | Opcode::UnaryOp | Opcode::Cast => {
                        if matches!(
                            func.types.shape(func.ty(v)),
                            TypeShape::Float { .. }
                        ) || ((rec.a as usize) < func.insts.len()
                            && matches!(
                                func.types.shape(func.ty(ValueId(rec.a))),
                                TypeShape::Float { .. }
                            ))
                        {
                            loop_ok = false;
                            break;
                        }
                    }
                    Opcode::Load => {
                        if let Some((si, _)) = val_slot[rec.a as usize] {
                            bad_slot.insert(si);
                        }
                    }
                    Opcode::Store => {
                        if let Some((si, _)) = val_slot[rec.a as usize] {
                            bad_slot.insert(si);
                        }
                        if let Some((si, _)) = val_slot[rec.b as usize] {
                            bad_slot.insert(si);
                        }
                    }
                    Opcode::SimdWide => {
                        let (is_512, sop) = crate::ir::decode_simd_wide(rec.aux);
                        let args = func.extra_slice(rec.a, rec.b);
                        for (ai, &raw) in args.iter().enumerate() {
                            if sop.splat_bits().is_some() && ai > 0 {
                                continue;
                            }
                            if (raw as usize) < val_slot.len()
                                && let Some((si, off)) = val_slot[raw as usize]
                            {
                                let req_sz = if is_512 { 64 } else { 32 };
                                if off != 0
                                    || slot_escaped[si]
                                    || slot_dead_at_block_exit[si]
                                    || func.slots[si].size != req_sz
                                {
                                    bad_slot.insert(si);
                                } else {
                                    let is_write = !sop.is_bitmask() && ai == 0;
                                    slot_info
                                        .entry(si)
                                        .and_modify(|e| {
                                            if e.1 != is_512 {
                                                bad_slot.insert(si);
                                            }
                                            e.0 += 1;
                                            e.2 |= is_write;
                                        })
                                        .or_insert((1, is_512, is_write));
                                }
                            }
                        }
                    }
                    Opcode::CopyBytes => {
                        let args = func.extra_slice(rec.a, rec.b);
                        let bytes_opt = if args.len() >= 3 {
                            let cnt_v = ValueId(args[2]);
                            let c_opt = match func.fact(cnt_v) {
                                crate::ir::ValueFact::Const(c) => Some(c),
                                _ => {
                                    let cr = func.inst(cnt_v);
                                    if cr.op == Opcode::Const
                                        && let ConstData::Scalar(c) = func.consts[cr.aux as usize]
                                    {
                                        Some(c as u64)
                                    } else {
                                        None
                                    }
                                }
                            };
                            c_opt.and_then(|c| c.checked_mul(u64::from(rec.aux)))
                        } else {
                            None
                        };
                        if !matches!(bytes_opt, Some(32 | 64)) {
                            // Non-wide CopyBytes flushes all vec_slots -> reject loop pinning.
                            loop_ok = false;
                            break;
                        }
                        let total = bytes_opt.unwrap() as u32;
                        let is_512 = total == 64;
                        for (ai, &raw) in args.iter().take(2).enumerate() {
                            if (raw as usize) < val_slot.len()
                                && let Some((si, off)) = val_slot[raw as usize]
                            {
                                if off != 0
                                    || slot_escaped[si]
                                    || slot_dead_at_block_exit[si]
                                    || func.slots[si].size != total
                                {
                                    bad_slot.insert(si);
                                } else {
                                    let is_write = ai == 0;
                                    slot_info
                                        .entry(si)
                                        .and_modify(|e| {
                                            if e.1 != is_512 {
                                                bad_slot.insert(si);
                                            }
                                            e.0 += 1;
                                            e.2 |= is_write;
                                        })
                                        .or_insert((1, is_512, is_write));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if !loop_ok {
                break;
            }
        }
        if !loop_ok {
            continue;
        }

        let mut cands: Vec<(usize, u32, bool, bool)> = slot_info
            .into_iter()
            .filter(|(si, _)| !bad_slot.contains(si))
            .map(|(si, (cnt, is_512, written))| (si, cnt, is_512, written))
            .collect();
        if cands.is_empty() {
            continue;
        }
        cands.sort_by_key(|&(si, cnt, _, _)| (std::cmp::Reverse(cnt), si));

        let mut pinned_slots: Vec<LoopVecSlot> = Vec::new();
        let mut reg_mask = 0u16;
        let mut next_reg = 8u8;
        for (si, _, is_512, written) in cands {
            if next_reg >= 16 {
                break;
            }
            let so = slot_offsets[si];
            if pinned_slots.iter().any(|s| s.slot_offset == so) {
                continue;
            }
            pinned_slots.push(LoopVecSlot {
                slot_id: si,
                slot_offset: so,
                reg: next_reg,
                is_512,
                written,
            });
            reg_mask |= 1u16 << next_reg;
            next_reg += 1;
        }
        if pinned_slots.is_empty() {
            continue;
        }

        let has_written = pinned_slots.iter().any(|s| s.written);
        let pi = plans.len();
        for &hb in &hot_blocks {
            claimed_hot.insert(hb);
            block_to_plan.insert(hb, pi);
        }
        preheader_to_plan.insert(preheader, pi);
        plans.push(LoopVecPlan {
            hot_blocks,
            slots: pinned_slots,
            reg_mask,
            has_written,
        });
    }

    (plans, block_to_plan, preheader_to_plan)
}

/// Collect stack slot indices written by any `< 16B` store (or `< 16B` CopyBytes) so 16-byte
/// `LoadXmm128` avoids store-to-load forwarding (STLF) stalls on narrow-written slots.
fn compute_narrow_written_slots(func: &Function) -> HashSet<usize> {
    let mut narrow = HashSet::default();
    let mut val_slot: Vec<Option<usize>> = vec![None; func.insts.len()];
    let rpo = func.compute_rpo();
    for &bb in &rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => val_slot[v.index()] = Some(rec.aux as usize),
                Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr => {
                    val_slot[v.index()] = val_slot[rec.a as usize];
                }
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    val_slot[v.index()] = val_slot[rec.a as usize];
                }
                Opcode::Store => {
                    if let Some(si) = val_slot[rec.a as usize] {
                        let sz = func
                            .types
                            .size_align(func.ty(ValueId(rec.b)))
                            .map_or(8, |sa| sa.size);
                        if sz > 0 && sz < 16 {
                            narrow.insert(si);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    narrow
}

/// Cross-block loop-resident 128-bit `XMM` register pinning for `Opcode::Simd128` hot loops.
///
/// Pins up to 8 hot 128-bit values (loop-carried 16B `BlockParam`s, 16B local `StackSlot`s,
/// and loop-invariant 16B vectors like `memchr` needles / `crc32fast` folding constants /
/// `hashbrown` control splats) into `xmm8..=xmm15` across loop iterations!
fn compute_loop_xmm_plans(
    func: &Function,
    slot_offsets: &[i32],
    slot_escaped: &[bool],
    slot_dead_at_block_exit: &[bool],
    claimed_by_vec: &HashMap<BlockId, usize>,
) -> (
    Vec<LoopXmmPlan>,
    HashMap<BlockId, usize>,
    HashMap<BlockId, usize>,
) {
    let mut plans: Vec<LoopXmmPlan> = Vec::new();
    let mut block_to_plan: HashMap<BlockId, usize> = HashMap::default();
    let mut preheader_to_plan: HashMap<BlockId, usize> = HashMap::default();
    if func.blocks.len() > 256 {
        return (plans, block_to_plan, preheader_to_plan);
    }

    let dom = crate::ir::DomTree::build(func);
    let preds = func.predecessors();

    // Map values to their defining block and local `(slot_id, const_byte_off)`.
    let mut def_block: Vec<BlockId> = vec![BlockId::NONE; func.insts.len()];
    for &pv in &func.param_values {
        def_block[pv.index()] = BlockId(0);
    }
    let mut val_slot: Vec<Option<(usize, u32)>> = vec![None; func.insts.len()];
    for &bb in &dom.rpo {
        for &bp in &func.blocks[bb.index()].params {
            def_block[bp.index()] = bb;
        }
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            def_block[v.index()] = bb;
            match rec.op {
                Opcode::SlotAddr => {
                    let si = rec.aux as usize;
                    if si < func.slots.len() {
                        val_slot[v.index()] = Some((si, 0));
                    }
                }
                Opcode::Copy => val_slot[v.index()] = val_slot[rec.a as usize],
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    val_slot[v.index()] = val_slot[rec.a as usize];
                }
                Opcode::FieldAddr => {
                    if let Some((si, off)) = val_slot[rec.a as usize]
                        && let Some(no) = off.checked_add(rec.aux)
                    {
                        val_slot[v.index()] = Some((si, no));
                    }
                }
                _ => {}
            }
        }
    }

    let mut headers: Vec<BlockId> = dom.rpo.clone();
    headers.sort_by_key(|&bb| std::cmp::Reverse(func.blocks[bb.index()].loop_depth));
    let mut claimed_hot: HashSet<BlockId> = claimed_by_vec.keys().copied().collect();

    for header in headers {
        if func.blocks[header.index()].loop_depth == 0
            || func.blocks[header.index()].is_cold
            || claimed_hot.contains(&header)
            || preheader_to_plan.contains_key(&header)
        {
            continue;
        }
        let h_pos = dom.rpo_pos[header.index()];
        let mut outside_preds = Vec::new();
        let mut back_preds = Vec::new();
        for &p in &preds[header.index()] {
            if dom.rpo_pos[p.index()] == u32::MAX {
                continue;
            }
            if dom.rpo_pos[p.index()] >= h_pos {
                back_preds.push(p);
            } else {
                outside_preds.push(p);
            }
        }
        if back_preds.is_empty() || outside_preds.len() != 1 {
            continue;
        }
        let preheader = outside_preds[0];
        if !dom.dominates(preheader, header)
            || claimed_hot.contains(&preheader)
            || preheader_to_plan.contains_key(&preheader)
            || !matches!(
                func.blocks[preheader.index()].term,
                Terminator::Goto(t) if t.block == header
            )
        {
            continue;
        }

        let mut loop_blocks: HashSet<BlockId> = HashSet::default();
        loop_blocks.insert(header);
        let mut work = back_preds.clone();
        let mut is_natural = true;
        while let Some(b) = work.pop() {
            if !dom.dominates(header, b) {
                is_natural = false;
                break;
            }
            if loop_blocks.insert(b) {
                for &p in &preds[b.index()] {
                    if !loop_blocks.contains(&p) {
                        work.push(p);
                    }
                }
            }
        }
        if !is_natural {
            continue;
        }
        let hot_blocks: HashSet<BlockId> = loop_blocks
            .into_iter()
            .filter(|&b| !func.blocks[b.index()].is_cold)
            .collect();
        if hot_blocks.is_empty()
            || hot_blocks.len() > 32
            || hot_blocks
                .iter()
                .any(|b| claimed_hot.contains(b) || preheader_to_plan.contains_key(b))
        {
            continue;
        }

        let mut loop_ok = true;
        let mut has_simd = false;
        let mut bad_slot: HashSet<usize> = HashSet::default();
        let mut slot_info: HashMap<usize, (u32, bool)> = HashMap::default(); // (count, written)
        let mut inv_use_counts: HashMap<ValueId, u32> = HashMap::default();
        let mut inv_raw_aliases: HashMap<ValueId, Vec<ValueId>> = HashMap::default();

        // Trace back through 16B `Copy`/`Cast(Transmute)` to find root 16B loop-invariant values.
        let root_16b = |mut v: ValueId| -> ValueId {
            for _ in 0..4 {
                if !v.is_valid() || v.index() >= func.insts.len() {
                    break;
                }
                let r = func.inst(v);
                if r.op == Opcode::Copy
                    || (r.op == Opcode::Cast
                        && matches!(
                            decode_cast(r.aux),
                            CastKind::PtrToPtr | CastKind::Transmute
                        ))
                {
                    let prev = ValueId(r.a);
                    if func
                        .types
                        .size_align(func.ty(prev))
                        .is_some_and(|sa| sa.size == 16)
                    {
                        v = prev;
                        continue;
                    }
                }
                break;
            }
            v
        };

        for &hb in &hot_blocks {
            let blk = &func.blocks[hb.index()];
            if matches!(blk.term, Terminator::Return(_)) {
                loop_ok = false;
                break;
            }
            for &v in &blk.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Call
                    | Opcode::CallIndirect
                    | Opcode::SimdWide
                    | Opcode::FloatIntrinsic
                    | Opcode::HeapAlloc
                    | Opcode::HeapFree
                    | Opcode::Fence => {
                        loop_ok = false;
                        break;
                    }
                    Opcode::BinOp | Opcode::UnaryOp | Opcode::Cast => {
                        if matches!(
                            func.types.shape(func.ty(v)),
                            TypeShape::Float { .. }
                        ) || ((rec.a as usize) < func.insts.len()
                            && matches!(
                                func.types.shape(func.ty(ValueId(rec.a))),
                                TypeShape::Float { .. }
                            ))
                        {
                            loop_ok = false;
                            break;
                        }
                    }
                    Opcode::CopyBytes => {
                        // Any CopyBytes inside a Simd128 loop may use xmm2 or call memcpy;
                        // reject if it touches a candidate slot or could call memcpy.
                        let args = func.extra_slice(rec.a, rec.b);
                        let const_bytes = if args.len() >= 3 {
                            let cnt_v = ValueId(args[2]);
                            let cr = func.inst(cnt_v);
                            if cr.op == Opcode::Const
                                && let ConstData::Scalar(c) = func.consts[cr.aux as usize]
                            {
                                (c as u64).checked_mul(u64::from(rec.aux))
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if !const_bytes.is_some_and(|b| b <= 64) {
                            loop_ok = false;
                            break;
                        }
                        for &raw in args.iter().take(2) {
                            if (raw as usize) < val_slot.len()
                                && let Some((si, _)) = val_slot[raw as usize]
                            {
                                bad_slot.insert(si);
                            }
                        }
                    }
                    Opcode::Simd128 => {
                        has_simd = true;
                        let sop = decode_simd128(rec.aux);
                        let ops = func.extra_slice(rec.a, rec.b);
                        for (oi, &raw) in ops.iter().enumerate() {
                            if (oi == 0 && sop.splat_bits().is_some())
                                || (oi == 1 && sop.is_shift_i32())
                            {
                                continue;
                            }
                            let raw_v = ValueId(raw);
                            let rv = root_16b(raw_v);
                            let dbb = def_block[rv.index()];
                            if dbb.is_valid()
                                && !hot_blocks.contains(&dbb)
                                && dom.dominates(dbb, preheader)
                                && func
                                    .types
                                    .size_align(func.ty(rv))
                                    .is_some_and(|sa| sa.size == 16)
                            {
                                *inv_use_counts.entry(rv).or_insert(0) += 1;
                                if raw_v != rv {
                                    let entry = inv_raw_aliases.entry(rv).or_default();
                                    if !entry.contains(&raw_v) {
                                        entry.push(raw_v);
                                    }
                                }
                            }
                        }
                    }
                    Opcode::Load => {
                        let sz = func.types.size_align(func.ty(v)).map_or(8, |sa| sa.size);
                        if let Some((si, off)) = val_slot[rec.a as usize] {
                            let total_off = off.saturating_add(rec.aux);
                            if sz == 16
                                && total_off == 0
                                && !slot_escaped[si]
                                && !slot_dead_at_block_exit[si]
                                && func.slots[si].size == 16
                            {
                                slot_info
                                    .entry(si)
                                    .and_modify(|e| e.0 += 1)
                                    .or_insert((1, false));
                            } else {
                                bad_slot.insert(si);
                            }
                        }
                    }
                    Opcode::Store => {
                        let val_v = ValueId(rec.b);
                        let sz = func.types.size_align(func.ty(val_v)).map_or(8, |sa| sa.size);
                        if let Some((si, _)) = val_slot[val_v.index()] {
                            bad_slot.insert(si);
                        }
                        if let Some((si, off)) = val_slot[rec.a as usize] {
                            let total_off = off.saturating_add(rec.aux);
                            if sz == 16
                                && total_off == 0
                                && !slot_escaped[si]
                                && !slot_dead_at_block_exit[si]
                                && func.slots[si].size == 16
                            {
                                slot_info
                                    .entry(si)
                                    .and_modify(|e| {
                                        e.0 += 1;
                                        e.1 = true;
                                    })
                                    .or_insert((1, true));
                            } else {
                                bad_slot.insert(si);
                            }
                        }
                        if sz == 16 {
                            let rv = root_16b(val_v);
                            let dbb = def_block[rv.index()];
                            if dbb.is_valid()
                                && !hot_blocks.contains(&dbb)
                                && dom.dominates(dbb, preheader)
                            {
                                *inv_use_counts.entry(rv).or_insert(0) += 1;
                                if val_v != rv {
                                    let entry = inv_raw_aliases.entry(rv).or_default();
                                    if !entry.contains(&val_v) {
                                        entry.push(val_v);
                                    }
                                }
                            }
                        }
                    }
                    _ => {
                        func.for_each_operand(v, |op| {
                            if op.is_valid()
                                && op.index() < val_slot.len()
                                && let Some((si, _)) = val_slot[op.index()]
                            {
                                bad_slot.insert(si);
                            }
                        });
                    }
                }
            }
            if !loop_ok {
                break;
            }
        }
        if !loop_ok || !has_simd {
            continue;
        }

        // Identify pinnable 16-byte loop-carried `BlockParam`s on `header` whose EVERY use
        // inside `hot_blocks` is XMM-compatible (`Simd128`, 16B `Store`, 16B `Copy`/`Transmute`,
        // or backedge arg to `header`).
        let mut bp_cands: Vec<(ValueId, bool)> = Vec::new();
        for &bp in &func.blocks[header.index()].params {
            if !func
                .types
                .size_align(func.ty(bp))
                .is_some_and(|sa| sa.size == 16)
            {
                continue;
            }
            // Collect `bp` and any 16B `Copy`/`Cast(Transmute)` aliases inside `hot_blocks`.
            let mut family: HashSet<ValueId> = HashSet::default();
            family.insert(bp);
            for _ in 0..3 {
                let mut added = false;
                for &hb in &hot_blocks {
                    for &v in &func.blocks[hb.index()].insts {
                        let r = func.inst(v);
                        if r.is_dead() || family.contains(&v) {
                            continue;
                        }
                        if (r.op == Opcode::Copy
                            || (r.op == Opcode::Cast
                                && matches!(
                                    decode_cast(r.aux),
                                    CastKind::PtrToPtr | CastKind::Transmute
                                )))
                            && family.contains(&ValueId(r.a))
                            && func
                                .types
                                .size_align(func.ty(v))
                                .is_some_and(|sa| sa.size == 16)
                        {
                            family.insert(v);
                            added = true;
                        }
                    }
                }
                if !added {
                    break;
                }
            }
            let mut ok_bp = true;
            let mut used_in_simd = false;
            let mut used_outside = false;
            for &bb in &dom.rpo {
                let in_hot = hot_blocks.contains(&bb);
                let blk = &func.blocks[bb.index()];
                for &v in &blk.insts {
                    let r = func.inst(v);
                    if r.is_dead() {
                        continue;
                    }
                    let mut uses_fam = false;
                    func.for_each_operand(v, |op| {
                        if family.contains(&op) {
                            uses_fam = true;
                        }
                    });
                    if !uses_fam {
                        continue;
                    }
                    if !in_hot {
                        if family.contains(&bp) {
                            used_outside = true;
                        }
                        // Non-bp alias from inside hot_blocks used outside: reject to keep unpack clean.
                        let mut uses_alias_only = false;
                        func.for_each_operand(v, |op| {
                            if op != bp && family.contains(&op) {
                                uses_alias_only = true;
                            }
                        });
                        if uses_alias_only {
                            ok_bp = false;
                        }
                        continue;
                    }
                    match r.op {
                        Opcode::Simd128 => {
                            let sop = decode_simd128(r.aux);
                            let ops = func.extra_slice(r.a, r.b);
                            for (oi, &raw) in ops.iter().enumerate() {
                                if family.contains(&ValueId(raw)) {
                                    if (oi == 0 && sop.splat_bits().is_some())
                                        || (oi == 1 && sop.is_shift_i32())
                                    {
                                        ok_bp = false;
                                    } else {
                                        used_in_simd = true;
                                    }
                                }
                            }
                        }
                        Opcode::Store if family.contains(&ValueId(r.b)) && !family.contains(&ValueId(r.a)) => {
                            used_in_simd = true;
                        }
                        Opcode::Copy | Opcode::Cast if family.contains(&v) => {}
                        _ => {
                            ok_bp = false;
                        }
                    }
                }
                match &blk.term {
                    Terminator::Return(Some(rv)) if family.contains(rv) => {
                        if in_hot || *rv != bp {
                            ok_bp = false;
                        } else {
                            used_outside = true;
                        }
                    }
                    Terminator::Branch { cond, .. } if family.contains(cond) => ok_bp = false,
                    Terminator::Switch { discriminant, .. } if family.contains(discriminant) => {
                        ok_bp = false
                    }
                    _ => {}
                }
                blk.term.for_each_target(|t| {
                    let args = func.edge_arg_slice(t.args);
                    for (ai, &a) in args.iter().enumerate() {
                        if !family.contains(&a) {
                            continue;
                        }
                        if in_hot && t.block == header {
                            // Passing to a header param (must also be 16B).
                            let dst_p = func.blocks[header.index()].params[ai];
                            if !func
                                .types
                                .size_align(func.ty(dst_p))
                                .is_some_and(|sa| sa.size == 16)
                            {
                                ok_bp = false;
                            }
                        } else if !in_hot && a == bp {
                            used_outside = true;
                        } else if in_hot && !hot_blocks.contains(&t.block) && a == bp {
                            used_outside = true;
                        } else {
                            ok_bp = false;
                        }
                    }
                });
            }
            if ok_bp && used_in_simd {
                bp_cands.push((bp, used_outside));
            }
        }

        // Allocate pinned registers from `xmm8..=xmm15` (max 8):
        // Priority: 1) loop-carried 16B BlockParams, 2) 16B StackSlots, 3) loop-invariant 16B values.
        let mut next_reg = 8u8;
        let mut reg_mask = 0u16;
        let mut pinned_bps: Vec<LoopXmmBp> = Vec::new();
        for (bp, used_outside) in bp_cands {
            if next_reg >= 16 {
                break;
            }
            pinned_bps.push(LoopXmmBp {
                bp,
                reg: next_reg,
                used_outside,
            });
            reg_mask |= 1u16 << next_reg;
            next_reg += 1;
        }

        let mut slot_cands: Vec<(usize, u32, bool)> = slot_info
            .into_iter()
            .filter(|(si, _)| !bad_slot.contains(si))
            .map(|(si, (cnt, written))| (si, cnt, written))
            .collect();
        slot_cands.sort_by_key(|&(si, cnt, _)| (std::cmp::Reverse(cnt), si));
        let mut pinned_slots: Vec<LoopXmmSlot> = Vec::new();
        for (si, _, written) in slot_cands {
            if next_reg >= 16 {
                break;
            }
            let so = slot_offsets[si];
            if pinned_slots.iter().any(|s| s.slot_offset == so) {
                continue;
            }
            pinned_slots.push(LoopXmmSlot {
                slot_id: si,
                slot_offset: so,
                reg: next_reg,
                written,
            });
            reg_mask |= 1u16 << next_reg;
            next_reg += 1;
        }

        let mut inv_cands: Vec<(ValueId, u32)> = inv_use_counts.into_iter().collect();
        inv_cands.sort_by_key(|&(v, cnt)| (std::cmp::Reverse(cnt), v.0));
        let mut pinned_invs: Vec<(ValueId, u8)> = Vec::new();
        let mut pinned_inv_aliases: Vec<(ValueId, u8)> = Vec::new();
        for (iv, _) in inv_cands {
            if next_reg >= 16 {
                break;
            }
            pinned_invs.push((iv, next_reg));
            if let Some(aliases) = inv_raw_aliases.get(&iv) {
                for &al in aliases {
                    pinned_inv_aliases.push((al, next_reg));
                }
            }
            reg_mask |= 1u16 << next_reg;
            next_reg += 1;
        }

        if pinned_bps.is_empty() && pinned_slots.is_empty() && pinned_invs.is_empty() {
            continue;
        }

        let needs_exit_wb = pinned_slots.iter().any(|s| s.written)
            || pinned_bps.iter().any(|b| b.used_outside);
        let pi = plans.len();
        for &hb in &hot_blocks {
            claimed_hot.insert(hb);
            block_to_plan.insert(hb, pi);
        }
        preheader_to_plan.insert(preheader, pi);
        plans.push(LoopXmmPlan {
            header,
            hot_blocks,
            inv_vals: pinned_invs,
            inv_aliases: pinned_inv_aliases,
            bp_vals: pinned_bps,
            slots: pinned_slots,
            reg_mask,
            needs_exit_wb,
        });
    }

    (plans, block_to_plan, preheader_to_plan)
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
            Some(
                MInst::Jmp { .. }
                    | MInst::Ret { .. }
                    | MInst::Trap
                    | MInst::TailCallDirect { .. }
                    | MInst::JumpTable { .. }
            )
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
        | MInst::BitOp { dst, .. }
        | MInst::Bswap { dst, .. }
        | MInst::RotateImm { dst, .. }
        | MInst::RotateCl { dst, .. }
        | MInst::ShrdImm { dst, .. }
        | MInst::SetCc { dst, .. }
        | MInst::CMov { dst, .. }
        | MInst::Lea { dst, .. }
        | MInst::LeaSymbol { dst, .. }
        | MInst::SlotAddr { dst, .. }
        | MInst::MovFromXmm { dst, .. }
        | MInst::MovHiFromXmm { dst, .. } => *dst,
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
        | MInst::UnaryNot { src, .. }
        | MInst::RotateImm { src, .. } => mark(*src),
        MInst::RotateCl { src, cnt, .. } => {
            mark(*src);
            mark(*cnt);
        }
        MInst::AluRR { lhs, rhs, .. }
        | MInst::Div { lhs, rhs, .. }
        | MInst::MulHi { lhs, rhs, .. }
        | MInst::MulWide { lhs, rhs, .. }
        | MInst::AddCarry { lhs, rhs, .. }
        | MInst::AluOverflow { lhs, rhs, .. }
        | MInst::AdcRR { lhs, rhs, .. }
        | MInst::CmpRR { lhs, rhs, .. } => {
            mark(*lhs);
            mark(*rhs);
        }
        MInst::ShrdImm { lo, hi, .. } => {
            mark(*lo);
            mark(*hi);
        }
        MInst::AluRI { lhs, .. }
        | MInst::AdcRI { lhs, .. }
        | MInst::CmpRI { lhs, .. }
        | MInst::TestRI { lhs, .. } => {
            mark(*lhs)
        }
        MInst::JumpTable { idx, .. } => mark(*idx),
        MInst::CMov { src, fallback, .. } => {
            mark(*src);
            mark(*fallback);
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
        MInst::BroadcastVec256 { src, .. } => {
            mark(*src);
        }
        MInst::Store { mem, src, .. } | MInst::AtomicStore { mem, src, .. } => {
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
        MInst::MovToXmm { src, .. }
        | MInst::MovHiToXmm { src, .. }
        | MInst::FloatCastXmm { src, .. }
        | MInst::BitOp { src, .. }
        | MInst::Bswap { src, .. } => {
            mark(*src);
        }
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
        | MInst::MovVecWide { .. }
        | MInst::SimdWideXmm { .. }
        | MInst::VZeroUpper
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
    slot_escaped: Vec<bool>,
    slot_dead_at_block_exit: Vec<bool>,
    next_vreg: u32,
    next_synth_label: u32,
    extra_blocks: Vec<MBlock>,
    remat_consts: HashMap<VReg, i64>,
    reg_hints: HashMap<VReg, PReg>,
    local_frame_bytes: u32,
    has_calls: bool,
    // Block-local lightweight XMM register allocator (`xmm3..=xmm15`; `xmm0..=xmm2` reserved for ABI/scratch).
    val_to_xmm: HashMap<ValueId, u8>,
    xmm_owner: [Option<ValueId>; 16],
    xmm_alias_count: [u16; 16],
    xmm_last_use: HashMap<ValueId, usize>,
    xmm_only_vals: HashSet<ValueId>,
    xmm_cur_pos: usize,
    xmm_rr_cursor: u8,
    pinned_xmm_mask: u16,
    narrow_written_slots: HashSet<usize>,
    cur_block_hot_loop: bool,
    cur_block_is_cold: bool,
    uses_avx2: bool,
    uses_avx512: bool,
    vec_slots: Vec<VecCacheEntry>,
    vec_slot_last_use: HashMap<usize, usize>,
    vec_lru: u32,
    loop_vec_plans: Vec<LoopVecPlan>,
    block_to_vec_plan: HashMap<BlockId, usize>,
    preheader_to_vec_plan: HashMap<BlockId, usize>,
    cur_loop_vec_plan: Option<usize>,
    loop_xmm_plans: Vec<LoopXmmPlan>,
    block_to_xmm_plan: HashMap<BlockId, usize>,
    preheader_to_xmm_plan: HashMap<BlockId, usize>,
    cur_loop_xmm_plan: Option<usize>,
    /// Maps a hot `LoopXmmPlan` block `bb` to its unique non-hot exit successor `exit_bb`
    /// when `bb` is `exit_bb`'s sole reachable predecessor (so `xmm_only` 16B unpacks sink
    /// completely out of the hot loop onto the entry of `exit_bb`!).
    sole_pred_exit: HashMap<BlockId, BlockId>,
    cur_defer_exit_vals: Option<(BlockId, Vec<ValueId>)>,
    deferred_exit_unpacks: HashMap<BlockId, Vec<(ValueId, u8)>>,
    loop_xmm_wb_tramps: HashMap<(usize, u32), u32>,
    loop_wb_tramps: HashMap<(usize, u32), u32>,
    /// Per-block SSA quotient cache `(lhs_vreg, divisor, bits) -> q_vreg` so adjacent `x % d`
    /// and `x / d` (e.g. `itoa`/`ryu` `10000` & `100` loops) share ONE magic multiply!
    const_div_cache: HashMap<(VReg, u64, u8), VReg>,
    tail_blocks: Vec<MBlock>,
}

#[derive(Clone, Copy, Debug)]
struct LoopXmmSlot {
    slot_id: usize,
    slot_offset: i32,
    reg: u8,
    written: bool,
}

#[derive(Clone, Copy, Debug)]
struct LoopXmmBp {
    bp: ValueId,
    reg: u8,
    used_outside: bool,
}

#[derive(Clone, Debug)]
struct LoopXmmPlan {
    header: BlockId,
    hot_blocks: HashSet<BlockId>,
    inv_vals: Vec<(ValueId, u8)>,
    inv_aliases: Vec<(ValueId, u8)>,
    bp_vals: Vec<LoopXmmBp>,
    slots: Vec<LoopXmmSlot>,
    reg_mask: u16,
    needs_exit_wb: bool,
}

#[derive(Clone, Copy, Debug)]
struct LoopVecSlot {
    slot_id: usize,
    slot_offset: i32,
    reg: u8,
    is_512: bool,
    written: bool,
}

#[derive(Clone, Debug)]
struct LoopVecPlan {
    hot_blocks: HashSet<BlockId>,
    slots: Vec<LoopVecSlot>,
    reg_mask: u16,
    has_written: bool,
}

#[derive(Clone, Copy, Debug)]
struct VecCacheEntry {
    slot_id: usize,
    slot_offset: i32,
    reg: u8,
    is_512: bool,
    is_escaped: bool,
    dirty: bool,
    lru: u32,
}

impl<'a> IselCtx<'a> {
    fn invalidate_xmm_cache(&mut self) {
        self.val_to_xmm.clear();
        self.xmm_owner = [None; 16];
        self.xmm_alias_count = [0; 16];
    }

    fn bind_xmm(&mut self, v: ValueId, rx: u8) {
        if rx < 3 || rx >= 16 {
            return;
        }
        let idx = rx as usize;
        if self.xmm_alias_count[idx] > 0 {
            self.val_to_xmm.retain(|_, &mut r| r != rx);
        }
        self.xmm_owner[idx] = Some(v);
        self.xmm_alias_count[idx] = 1;
        self.val_to_xmm.insert(v, rx);
    }

    fn alias_xmm(&mut self, v: ValueId, rx: u8) {
        if rx < 3 || rx >= 16 {
            return;
        }
        self.val_to_xmm.insert(v, rx);
        self.xmm_alias_count[rx as usize] = self.xmm_alias_count[rx as usize].saturating_add(1);
    }

    fn is_xmm_reg_dead(&self, rx: u8) -> bool {
        if (self.pinned_xmm_mask & (1u16 << rx)) != 0 {
            return false;
        }
        let idx = rx as usize;
        if self.xmm_alias_count[idx] == 0 {
            return true;
        }
        // Check if EVERY live value currently mapped to `rx` has passed its last use in this block.
        self.val_to_xmm.iter().all(|(&val, &r)| {
            if r != rx {
                return true;
            }
            self.xmm_last_use
                .get(&val)
                .is_none_or(|&lu| lu < self.xmm_cur_pos)
        })
    }

    fn is_xmm_reg_pinned(&self, rx: u8) -> bool {
        if (self.pinned_xmm_mask & (1u16 << rx)) != 0 {
            return true;
        }
        self.val_to_xmm.iter().any(|(&val, &r)| {
            r == rx
                && self.xmm_only_vals.contains(&val)
                && self
                    .xmm_last_use
                    .get(&val)
                    .is_some_and(|&lu| lu >= self.xmm_cur_pos)
        })
    }

    fn alloc_xmm_reg(&mut self, avoid1: u8, avoid2: u8) -> Option<u8> {
        // 1. Prefer an empty or dead register in `xmm3..=xmm15` (excluding loop-pinned regs).
        for r in 3..16u8 {
            if r == avoid1 || r == avoid2 || (self.pinned_xmm_mask & (1u16 << r)) != 0 {
                continue;
            }
            if self.is_xmm_reg_dead(r) {
                return Some(r);
            }
        }
        // 2. Otherwise evict a non-pinned register (whose GPR copy already exists).
        for step in 0..13u8 {
            let r = 3 + ((self.xmm_rr_cursor - 3 + step) % 13);
            if r == avoid1 || r == avoid2 || (self.pinned_xmm_mask & (1u16 << r)) != 0 {
                continue;
            }
            if !self.is_xmm_reg_pinned(r) {
                self.xmm_rr_cursor = 3 + ((r - 3 + 1) % 13);
                return Some(r);
            }
        }
        None
    }

    fn can_reuse_xmm_in_place(&self, _v: ValueId, rx: u8, other_rx: u8) -> bool {
        if rx < 3 || rx >= 16 || rx == other_rx {
            return false;
        }
        if (self.pinned_xmm_mask & (1u16 << rx)) != 0 {
            // Wave F2: Allow in-place overwrite of a loop-pinned `BlockParam` register
            // (never a loop-invariant `inv_vals` register!) inside a single-block `LoopXmmPlan`
            // when the `bp` is never read outside the loop AND every alias currently in `rx`
            // has its last use at or before `self.xmm_cur_pos`!
            let Some(pi) = self.cur_loop_xmm_plan else {
                return false;
            };
            let plan = &self.loop_xmm_plans[pi];
            if plan.hot_blocks.len() != 1
                || !plan.bp_vals.iter().any(|b| b.reg == rx && !b.used_outside)
            {
                return false;
            }
        }
        // Safe to overwrite `rx` in-place whenever EVERY value currently mapped to `rx`
        // (including `Copy`/`Transmute` aliases!) has its last use at or before `cur_pos`.
        self.val_to_xmm.iter().all(|(&val, &r)| {
            if r != rx {
                return true;
            }
            self.xmm_last_use
                .get(&val)
                .is_none_or(|&lu| lu <= self.xmm_cur_pos)
        })
    }

    fn ptr_is_narrow_written_slot(&self, mut ptr: ValueId) -> bool {
        for _ in 0..6 {
            if !ptr.is_valid() || ptr.index() >= self.func.insts.len() {
                return false;
            }
            let r = self.func.inst(ptr);
            match r.op {
                Opcode::SlotAddr => return self.narrow_written_slots.contains(&(r.aux as usize)),
                Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr => ptr = ValueId(r.a),
                Opcode::Cast
                    if matches!(
                        decode_cast(r.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    ptr = ValueId(r.a);
                }
                _ => return false,
            }
        }
        false
    }

    fn pinned_xmm_slot_reg(&self, mut ptr: ValueId, aux_off: u32) -> Option<u8> {
        let pi = self.cur_loop_xmm_plan?;
        let mut total_off = aux_off;
        for _ in 0..6 {
            if !ptr.is_valid() || ptr.index() >= self.func.insts.len() {
                return None;
            }
            let r = self.func.inst(ptr);
            match r.op {
                Opcode::SlotAddr => {
                    if total_off != 0 {
                        return None;
                    }
                    let si = r.aux as usize;
                    return self.loop_xmm_plans[pi]
                        .slots
                        .iter()
                        .find(|s| s.slot_id == si)
                        .map(|s| s.reg);
                }
                Opcode::Copy => ptr = ValueId(r.a),
                Opcode::Cast
                    if matches!(
                        decode_cast(r.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    ptr = ValueId(r.a);
                }
                Opcode::FieldAddr => {
                    total_off = total_off.checked_add(r.aux)?;
                    ptr = ValueId(r.a);
                }
                _ => return None,
            }
        }
        None
    }

    fn prepare_block_xmm(&mut self, bb: BlockId) {
        self.invalidate_xmm_cache();
        self.xmm_last_use.clear();
        self.xmm_only_vals.clear();
        self.cur_defer_exit_vals = None;
        self.xmm_cur_pos = 0;
        self.xmm_rr_cursor = 3;
        self.pinned_xmm_mask = 0;

        // Pre-bind loop-pinned 128-bit XMM invariants & BlockParams when inside a `LoopXmmPlan`.
        if let Some(pi) = self.cur_loop_xmm_plan {
            self.pinned_xmm_mask = self.loop_xmm_plans[pi].reg_mask;
            let invs = self.loop_xmm_plans[pi].inv_vals.clone();
            let inv_als = self.loop_xmm_plans[pi].inv_aliases.clone();
            let bps = self.loop_xmm_plans[pi].bp_vals.clone();
            for (v, rx) in invs {
                self.val_to_xmm.insert(v, rx);
            }
            for (al, rx) in inv_als {
                self.val_to_xmm.insert(al, rx);
            }
            for b in bps {
                self.val_to_xmm.insert(b.bp, b.reg);
            }
        }

        let block = &self.func.blocks[bb.index()];
        let has_xmm_work = self.cur_loop_xmm_plan.is_some()
            || self.preheader_to_xmm_plan.contains_key(&bb)
            || block.insts.iter().any(|&v| {
                let r = self.func.inst(v);
                !r.is_dead()
                    && (r.op == Opcode::Simd128
                        || r.op == Opcode::FloatIntrinsic
                        || (r.op == Opcode::BinOp
                            && self.float_bits_of_ty(self.func.ty(ValueId(r.a))).is_some()))
            });
        if !has_xmm_work {
            return;
        }

        // Track block-local def positions, call positions, last uses, and XMM-only candidates.
        let mut def_pos: HashMap<ValueId, usize> = HashMap::default();
        let mut call_positions: Vec<usize> = Vec::new();
        let mut xmm_use_count: HashMap<ValueId, u32> = HashMap::default();
        // Values whose uses include a terminator edge arg directly consumed by a pinned XMM target.
        let mut term_xmm_use_vals: HashSet<ValueId> = HashSet::default();

        for (pos, &v) in block.insts.iter().enumerate() {
            let rec = self.func.inst(v);
            if rec.is_dead() {
                continue;
            }
            def_pos.insert(v, pos);
            let is_call = match rec.op {
                Opcode::Call => self.func.callees[rec.aux as usize].atomic_kind.is_none(),
                Opcode::CallIndirect | Opcode::HeapAlloc | Opcode::HeapFree | Opcode::CopyBytes => {
                    true
                }
                Opcode::BinOp => {
                    decode_binop(rec.aux) == BinaryOp::Rem
                        && self.float_bits_of_ty(self.func.ty(ValueId(rec.a))).is_some()
                }
                Opcode::FloatIntrinsic => matches!(
                    decode_float_intrinsic(rec.aux),
                    FloatIntrinsic::Floor
                        | FloatIntrinsic::Ceil
                        | FloatIntrinsic::Trunc
                        | FloatIntrinsic::Round
                        | FloatIntrinsic::RoundTiesEven
                        | FloatIntrinsic::Fma
                ),
                _ => false,
            };
            if is_call {
                call_positions.push(pos);
            }
            self.func.for_each_operand(v, |op| {
                self.xmm_last_use.insert(op, pos);
            });
            // Count direct XMM-compatible uses inside this block.
            match rec.op {
                Opcode::Simd128 => {
                    let sop = decode_simd128(rec.aux);
                    let ops = self.func.extra_slice(rec.a, rec.b);
                    if let Some(&a0) = ops.first()
                        && sop.splat_bits().is_none()
                    {
                        *xmm_use_count.entry(ValueId(a0)).or_insert(0) += 1;
                    }
                    if let Some(&b0) = ops.get(1)
                        && !sop.is_shift_i32()
                    {
                        *xmm_use_count.entry(ValueId(b0)).or_insert(0) += 1;
                    }
                }
                Opcode::BinOp => {
                    let op = decode_binop(rec.aux);
                    if op != BinaryOp::Rem
                        && self.float_bits_of_ty(self.func.ty(ValueId(rec.a))).is_some()
                    {
                        *xmm_use_count.entry(ValueId(rec.a)).or_insert(0) += 1;
                        *xmm_use_count.entry(ValueId(rec.b)).or_insert(0) += 1;
                    }
                }
                Opcode::Store => {
                    let val_id = ValueId(rec.b);
                    if self
                        .func
                        .types
                        .size_align(self.func.ty(val_id))
                        .is_some_and(|sa| sa.size == 16)
                    {
                        *xmm_use_count.entry(val_id).or_insert(0) += 1;
                    }
                }
                _ => {}
            }
        }
        // Check terminator uses: if an edge arg goes directly into a pinned `LoopXmmPlan`
        // header BlockParam, count it as an XMM use so the producer never unpacks to GPR!
        let term_pos = block.insts.len();
        let active_plan = self
            .cur_loop_xmm_plan
            .or_else(|| self.preheader_to_xmm_plan.get(&bb).copied());
        match &block.term {
            Terminator::Branch { cond, .. } => {
                self.xmm_last_use.insert(*cond, term_pos);
            }
            Terminator::Switch { discriminant, .. } => {
                self.xmm_last_use.insert(*discriminant, term_pos);
            }
            Terminator::Return(Some(rv)) => {
                self.xmm_last_use.insert(*rv, term_pos);
            }
            _ => {}
        }
        let mut targets_to_record: Vec<JumpTarget> = Vec::new();
        block.term.for_each_target(|t| targets_to_record.push(t));
        for t in targets_to_record {
            let args = self.func.edge_arg_slice(t.args);
            let dst_params = &self.func.blocks[t.block.index()].params;
            for (&dst_p, &a) in dst_params.iter().zip(args.iter()) {
                self.xmm_last_use.insert(a, term_pos);
                let is_pinned_header_edge = active_plan.is_some_and(|pi| {
                    self.loop_xmm_plans[pi].header == t.block
                        && self.loop_xmm_plans[pi]
                            .bp_vals
                            .iter()
                            .any(|b| b.bp == dst_p)
                });
                // Wave E4: Also count 16-byte loop-exit edge args defined in `bb` as XMM uses!
                // `emit_edge_copies` unpacks `xmm_only` values directly on the cold exit edge,
                // eliminating dead `movq`/`movhlps` cross-domain unpacks inside hot SIMD loops!
                let is_loop_exit_xmm_edge = self.cur_loop_xmm_plan.is_some_and(|pi| {
                    !self.loop_xmm_plans[pi].hot_blocks.contains(&t.block)
                        && def_pos.contains_key(&a)
                        && self
                            .func
                            .types
                            .size_align(self.func.ty(a))
                            .is_some_and(|sa| sa.size == 16)
                        && self
                            .func
                            .types
                            .size_align(self.func.ty(dst_p))
                            .is_some_and(|sa| sa.size == 16)
                });
                if is_pinned_header_edge || is_loop_exit_xmm_edge {
                    *xmm_use_count.entry(a).or_insert(0) += 1;
                    term_xmm_use_vals.insert(a);
                }
            }
        }
        // Wave F2: If `bb` has a sole-predecessor non-hot exit block `exit_bb` (e.g.
        // `check_tail_bb` after 2x SIMD runtime unrolling), count 16-byte uses in `exit_bb`
        // as XMM uses and defer `MovFromXmm`/`MovHiFromXmm` to the entry of `exit_bb`!
        let mut defer_cands: Option<(BlockId, Vec<ValueId>)> = None;
        if let Some(&exit_bb) = self.sole_pred_exit.get(&bb) {
            let mut exit_use_counts: HashMap<ValueId, u32> = HashMap::default();
            let mut record_exit_use = |op: ValueId| {
                if def_pos.contains_key(&op)
                    && self
                        .func
                        .types
                        .size_align(self.func.ty(op))
                        .is_some_and(|sa| sa.size == 16)
                {
                    *exit_use_counts.entry(op).or_insert(0) += 1;
                }
            };
            let exit_blk = &self.func.blocks[exit_bb.index()];
            for &ev in &exit_blk.insts {
                if !self.func.inst(ev).is_dead() {
                    self.func.for_each_operand(ev, &mut record_exit_use);
                }
            }
            match &exit_blk.term {
                Terminator::Branch { cond, .. } => record_exit_use(*cond),
                Terminator::Switch { discriminant, .. } => record_exit_use(*discriminant),
                Terminator::Return(Some(rv)) => record_exit_use(*rv),
                _ => {}
            }
            exit_blk.term.for_each_target(|t| {
                for &a in self.func.edge_arg_slice(t.args) {
                    record_exit_use(a);
                }
            });
            if !exit_use_counts.is_empty() {
                let mut cands = Vec::with_capacity(exit_use_counts.len());
                for (v, cnt) in exit_use_counts {
                    *xmm_use_count.entry(v).or_insert(0) += cnt;
                    self.xmm_last_use.insert(v, term_pos);
                    term_xmm_use_vals.insert(v);
                    cands.push(v);
                }
                defer_cands = Some((exit_bb, cands));
            }
        }
        // In a preheader, loop-invariant pinned values preloaded before the terminator also
        // consume their XMM register directly!
        if let Some(&pi) = self.preheader_to_xmm_plan.get(&bb) {
            for &(iv, _) in &self.loop_xmm_plans[pi].inv_vals {
                if def_pos.contains_key(&iv) {
                    self.xmm_last_use.insert(iv, term_pos);
                }
            }
        }

        // Walk block instructions in REVERSE order so 16-byte `Copy` / `Cast(Transmute)` chains
        // propagate `xmm_only_vals` and `xmm_use_count` cleanly back to `Load` / `Simd128`!
        for (pos, &v) in block.insts.iter().enumerate().rev() {
            let rec = self.func.inst(v);
            if rec.is_dead() || rec.uses == 0 || rec.uses == u8::MAX {
                continue;
            }
            let is_copy_16 = (rec.op == Opcode::Copy
                || (rec.op == Opcode::Cast
                    && matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    )))
                && self
                    .func
                    .types
                    .size_align(self.func.ty(v))
                    .is_some_and(|sa| sa.size == 16)
                && self
                    .func
                    .types
                    .size_align(self.func.ty(ValueId(rec.a)))
                    .is_some_and(|sa| sa.size == 16);
            let is_xmm_producer = is_copy_16
                || match rec.op {
                    Opcode::Simd128 => !decode_simd128(rec.aux).is_bitmask(),
                    Opcode::BinOp => {
                        let op = decode_binop(rec.aux);
                        !matches!(
                            op,
                            BinaryOp::Eq
                                | BinaryOp::Ne
                                | BinaryOp::Lt
                                | BinaryOp::Le
                                | BinaryOp::Gt
                                | BinaryOp::Ge
                                | BinaryOp::Rem
                        ) && self.float_bits_of_ty(self.func.ty(ValueId(rec.a))).is_some()
                    }
                    Opcode::Load => self
                        .func
                        .types
                        .size_align(self.func.ty(v))
                        .is_some_and(|sa| sa.size == 16),
                    _ => false,
                };
            if !is_xmm_producer {
                continue;
            }
            let xuses = xmm_use_count.get(&v).copied().unwrap_or(0);
            if xuses != u32::from(rec.uses) {
                continue;
            }
            let Some(&lu) = self.xmm_last_use.get(&v) else {
                continue;
            };
            if lu >= term_pos && !term_xmm_use_vals.contains(&v) {
                continue;
            }
            if call_positions.iter().any(|&cp| cp > pos && cp < lu) {
                continue;
            }
            self.xmm_only_vals.insert(v);
            if is_copy_16 {
                let src = ValueId(rec.a);
                *xmm_use_count.entry(src).or_insert(0) += 1;
                if term_xmm_use_vals.contains(&v) {
                    term_xmm_use_vals.insert(src);
                }
                let prev_lu = self.xmm_last_use.get(&src).copied().unwrap_or(0);
                self.xmm_last_use.insert(src, prev_lu.max(lu));
            }
        }
        if let Some((exit_bb, cands)) = defer_cands {
            let kept: Vec<ValueId> = cands
                .into_iter()
                .filter(|v| self.xmm_only_vals.contains(v))
                .collect();
            if !kept.is_empty() {
                self.cur_defer_exit_vals = Some((exit_bb, kept));
            }
        }
    }

    fn alloc_synth_label(&mut self) -> u32 {
        let lbl = self.next_synth_label;
        self.next_synth_label += 1;
        lbl
    }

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

    fn is_128_int(&self, ty: kfrc_body::TyId) -> Option<bool> {
        match self.func.types.shape(ty) {
            TypeShape::Int { width, signed } if width.bits(64) == 128 => Some(*signed),
            _ => None,
        }
    }

    /// Match 64-bit `(lo >> k) | (hi << (64 - k))` (either operand order) for `1 <= k <= 63`,
    /// returning `(lo, hi, k)` for single-instruction `shrdq $k, hi, dst`.
    fn match_shrd64_or(&self, a: ValueId, b: ValueId) -> Option<(ValueId, ValueId, u8)> {
        let try_pair = |shr_v: ValueId, shl_v: ValueId| -> Option<(ValueId, ValueId, u8)> {
            let sr = self.func.inst(shr_v);
            let sl = self.func.inst(shl_v);
            if sr.op != Opcode::BinOp || sl.op != Opcode::BinOp {
                return None;
            }
            let sr_op = decode_binop(sr.aux);
            let sl_op = decode_binop(sl.aux);
            if !matches!(sr_op, BinaryOp::Shr | BinaryOp::ShrUnchecked)
                || sr.is_signed()
                || !matches!(self.func.scalar_int_info(self.func.ty(shr_v)), Some((64, false)))
            {
                return None;
            }
            if !matches!(sl_op, BinaryOp::Shl | BinaryOp::ShlUnchecked)
                || !matches!(self.func.scalar_int_info(self.func.ty(shl_v)), Some((64, _)))
            {
                return None;
            }
            let k_r = self.const_i32(ValueId(sr.b))?;
            let k_l = self.const_i32(ValueId(sl.b))?;
            if (1..=63).contains(&k_r) && k_l == 64 - k_r {
                Some((ValueId(sr.a), ValueId(sl.a), k_r as u8))
            } else {
                None
            }
        };
        try_pair(a, b).or_else(|| try_pair(b, a))
    }

    fn vreg_hi_or_zero(&mut self, v: ValueId, out: &mut Vec<MInst>) -> VReg {
        if let Some(hi) = self.val_to_vreg_hi[v.index()] {
            return hi;
        }
        let z = self.alloc_vreg();
        self.remat_consts.insert(z, 0);
        out.push(MInst::MovImm {
            dst: Reg::Virt(z),
            imm: 0,
        });
        z
    }

    fn emit_sext_from_bits(&mut self, src: VReg, src_bits: u8, out: &mut Vec<MInst>) -> VReg {
        if src_bits >= 64 {
            return src;
        }
        let shift = (64 - src_bits) as i32;
        let tmp = self.alloc_vreg();
        out.push(MInst::AluRI {
            op: AluOp::Shl,
            dst: Reg::Virt(tmp),
            lhs: Reg::Virt(src),
            imm: shift,
            is_32: false,
        });
        let dst = self.alloc_vreg();
        out.push(MInst::AluRI {
            op: AluOp::Sar,
            dst: Reg::Virt(dst),
            lhs: Reg::Virt(tmp),
            imm: shift,
            is_32: false,
        });
        dst
    }

    fn emit_mask_bits(&mut self, src: VReg, bits: u8, out: &mut Vec<MInst>) -> VReg {
        if bits >= 64 {
            return src;
        }
        if bits == 32 {
            let dst = self.alloc_vreg();
            out.push(MInst::Mov32 {
                dst: Reg::Virt(dst),
                src: Reg::Virt(src),
            });
            return dst;
        }
        let dst = self.alloc_vreg();
        out.push(MInst::AluRI {
            op: AluOp::And,
            dst: Reg::Virt(dst),
            lhs: Reg::Virt(src),
            imm: ((1u64 << bits) - 1) as i32,
            is_32: true,
        });
        dst
    }

    fn emit_canonicalize_bits_in_place(
        &mut self,
        reg: VReg,
        bits: u8,
        signed: bool,
        out: &mut Vec<MInst>,
    ) {
        if bits == 0 || bits >= 64 {
            return;
        }
        if signed {
            let shift = (64 - bits) as i32;
            out.push(MInst::AluRI {
                op: AluOp::Shl,
                dst: Reg::Virt(reg),
                lhs: Reg::Virt(reg),
                imm: shift,
                is_32: false,
            });
            out.push(MInst::AluRI {
                op: AluOp::Sar,
                dst: Reg::Virt(reg),
                lhs: Reg::Virt(reg),
                imm: shift,
                is_32: false,
            });
        } else if bits == 32 {
            out.push(MInst::Mov32 {
                dst: Reg::Virt(reg),
                src: Reg::Virt(reg),
            });
        } else {
            out.push(MInst::AluRI {
                op: AluOp::And,
                dst: Reg::Virt(reg),
                lhs: Reg::Virt(reg),
                imm: ((1u64 << bits) - 1) as i32,
                is_32: true,
            });
        }
    }

    fn emit_canonicalize_narrow_in_place(
        &mut self,
        reg: VReg,
        ty: kfrc_body::TyId,
        out: &mut Vec<MInst>,
    ) {
        let Some((bits, signed)) = self.func.scalar_int_info(ty) else {
            return;
        };
        self.emit_canonicalize_bits_in_place(reg, bits, signed, out);
    }

    fn emit_canonicalize_scalar_abi_in_place(
        &mut self,
        reg: VReg,
        scalar: ScalarAbi,
        fallback_ty: Option<kfrc_body::TyId>,
        out: &mut Vec<MInst>,
    ) {
        if scalar.is_float || scalar.bits == 0 || scalar.bits >= 64 {
            return;
        }
        let (bits, signed) = fallback_ty
            .and_then(|ty| self.func.scalar_int_info(ty))
            .filter(|&(tb, _)| tb == scalar.bits)
            .unwrap_or((
                scalar.bits,
                scalar.extension == kfrc_body::CastExtension::Sign,
            ));
        self.emit_canonicalize_bits_in_place(reg, bits, signed, out);
    }

    fn float_bits_of_ty(&self, ty: kfrc_body::TyId) -> Option<bool> {
        match self.func.types.shape(ty) {
            TypeShape::Float { bits: 32 } => Some(true),
            TypeShape::Float { bits: 64 } => Some(false),
            _ => None,
        }
    }

    fn expand_call_args_abi(
        &mut self,
        raw_args: &[u32],
        abi: Option<&FunctionAbi>,
        out: &mut Vec<MInst>,
    ) -> Vec<Reg> {
        let mut gpr_args = Vec::with_capacity(raw_args.len() + 2);
        let mut xmm_idx = 0u8;
        for (i, &raw) in raw_args.iter().enumerate() {
            let av = ValueId(raw);
            let mode = abi.and_then(|a| a.args.get(i).copied());
            if mode == Some(PassMode::Ignore)
                || (mode.is_none()
                    && self
                        .func
                        .types
                        .size_align(self.func.ty(av))
                        .is_some_and(|sa| sa.size == 0))
            {
                continue;
            }
            match mode {
                Some(PassMode::DirectScalar(ScalarAbi {
                    is_float: true,
                    bits,
                    ..
                })) => {
                    let lo = self.vreg_of(av);
                    if xmm_idx < 8 {
                        out.push(MInst::MovToXmm {
                            xmm: xmm_idx,
                            src: Reg::Virt(lo),
                            is_f32: bits == 32,
                        });
                        xmm_idx += 1;
                    } else {
                        gpr_args.push(Reg::Virt(lo));
                    }
                }
                Some(PassMode::Vector { bytes: 16 }) => {
                    let lo = self.vreg_of(av);
                    let hi = self.vreg_hi_or_zero(av, out);
                    if xmm_idx < 8 {
                        out.push(MInst::MovToXmm {
                            xmm: xmm_idx,
                            src: Reg::Virt(lo),
                            is_f32: false,
                        });
                        out.push(MInst::MovHiToXmm {
                            xmm: xmm_idx,
                            src: Reg::Virt(hi),
                        });
                        xmm_idx += 1;
                    } else {
                        gpr_args.push(Reg::Virt(lo));
                        gpr_args.push(Reg::Virt(hi));
                    }
                }
                Some(PassMode::Cast(cast)) => {
                    let lo = self.vreg_of(av);
                    if let Some(l0) = cast.lanes[0] {
                        if l0.is_float && xmm_idx < 8 {
                            out.push(MInst::MovToXmm {
                                xmm: xmm_idx,
                                src: Reg::Virt(lo),
                                is_f32: l0.bytes <= 4,
                            });
                            xmm_idx += 1;
                        } else {
                            gpr_args.push(Reg::Virt(lo));
                        }
                    }
                    if let Some(l1) = cast.lanes[1] {
                        let hi = self.vreg_hi_or_zero(av, out);
                        if l1.is_float && xmm_idx < 8 {
                            out.push(MInst::MovToXmm {
                                xmm: xmm_idx,
                                src: Reg::Virt(hi),
                                is_f32: l1.bytes <= 4,
                            });
                            xmm_idx += 1;
                        } else {
                            gpr_args.push(Reg::Virt(hi));
                        }
                    }
                }
                Some(PassMode::ScalarPair(p)) => {
                    let lo = self.vreg_of(av);
                    if p[0].is_float && xmm_idx < 8 {
                        out.push(MInst::MovToXmm {
                            xmm: xmm_idx,
                            src: Reg::Virt(lo),
                            is_f32: p[0].bits == 32,
                        });
                        xmm_idx += 1;
                    } else {
                        gpr_args.push(Reg::Virt(lo));
                    }
                    let hi = self.val_to_vreg_hi[av.index()].unwrap_or_else(|| {
                        let z = self.alloc_vreg();
                        self.remat_consts.insert(z, 0);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(z),
                            imm: 0,
                        });
                        z
                    });
                    if p[1].is_float && xmm_idx < 8 {
                        out.push(MInst::MovToXmm {
                            xmm: xmm_idx,
                            src: Reg::Virt(hi),
                            is_f32: p[1].bits == 32,
                        });
                        xmm_idx += 1;
                    } else {
                        gpr_args.push(Reg::Virt(hi));
                    }
                }
                Some(PassMode::Direct) if self.is_128_int(self.func.ty(av)).is_some() => {
                    gpr_args.push(Reg::Virt(self.vreg_of(av)));
                    let hi = self.vreg_hi_or_zero(av, out);
                    gpr_args.push(Reg::Virt(hi));
                }
                Some(PassMode::Direct)
                | Some(PassMode::DirectScalar(ScalarAbi {
                    is_float: false,
                    bits: 1..=64,
                    ..
                })) => {
                    gpr_args.push(Reg::Virt(self.vreg_of(av)));
                }
                Some(PassMode::Pair)
                | Some(PassMode::DirectScalar(ScalarAbi {
                    is_float: false,
                    bits: 128,
                    ..
                })) => {
                    gpr_args.push(Reg::Virt(self.vreg_of(av)));
                    let hi = self.vreg_hi_or_zero(av, out);
                    gpr_args.push(Reg::Virt(hi));
                }
                _ => {
                    gpr_args.push(Reg::Virt(self.vreg_of(av)));
                    if self
                        .func
                        .types
                        .size_align(self.func.ty(av))
                        .is_none_or(|sa| sa.size > 8)
                        && let Some(hi) = self.val_to_vreg_hi[av.index()]
                    {
                        gpr_args.push(Reg::Virt(hi));
                    }
                }
            }
        }
        gpr_args
    }

    fn lower_block(
        &mut self,
        bb: BlockId,
        is_entry: bool,
        fallthrough: Option<BlockId>,
    ) -> MBlock {
        self.const_div_cache.clear();
        let block = &self.func.blocks[bb.index()];
        let mut out = Vec::with_capacity(block.insts.len() + 4);

        // Emit entry argument moves from SysV ABI registers into parameter VRegs as ONE
        // `ParallelCopy` so ABI registers are never clobbered before being read, and dead
        // parameters never occupy registers or emit moves!
        if is_entry {
            let mut reg_entries: Vec<(Reg, Reg)> = Vec::new();
            let mut stack_entries: Vec<(VReg, i32)> = Vec::new();
            let mut xmm_entries: Vec<(VReg, u8, bool)> = Vec::new();
            let mut xmm_hi_entries: Vec<(VReg, u8)> = Vec::new();
            let mut abi_reg_idx = 0usize;
            let mut abi_xmm_idx = 0u8;
            let mut stack_slot_idx = 0i32;
            for (i, &pv) in self.func.param_values.iter().enumerate() {
                let mode = self
                    .func
                    .abi
                    .args
                    .get(i)
                    .copied()
                    .unwrap_or(PassMode::Direct);
                let live = self.func.inst(pv).uses > 0;
                match mode {
                    PassMode::Ignore => {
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
                    PassMode::Vector { bytes: 16 } => {
                        if abi_xmm_idx < 8 {
                            if live {
                                let dst = self.vreg_of(pv);
                                xmm_entries.push((dst, abi_xmm_idx, false));
                                if let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                    xmm_hi_entries.push((hi, abi_xmm_idx));
                                }
                            }
                            abi_xmm_idx += 1;
                        } else {
                            if live {
                                let dst = self.vreg_of(pv);
                                stack_entries.push((dst, 16 + stack_slot_idx * 8));
                                if let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                    stack_entries.push((hi, 16 + (stack_slot_idx + 1) * 8));
                                }
                            }
                            stack_slot_idx += 2;
                        }
                    }
                    PassMode::Cast(cast) => {
                        if let Some(l0) = cast.lanes[0] {
                            if l0.is_float && abi_xmm_idx < 8 {
                                if live {
                                    let dst = self.vreg_of(pv);
                                    xmm_entries.push((dst, abi_xmm_idx, l0.bytes <= 4));
                                }
                                abi_xmm_idx += 1;
                            } else {
                                if live {
                                    let dst = self.vreg_of(pv);
                                    if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                                        reg_entries.push((Reg::Virt(dst), Reg::Phys(PReg::from_u8(pr))));
                                    } else {
                                        stack_entries.push((dst, 16 + stack_slot_idx * 8));
                                    }
                                }
                                if abi_reg_idx < SYSV_ARG_REGS.len() {
                                    abi_reg_idx += 1;
                                } else {
                                    stack_slot_idx += 1;
                                }
                            }
                        }
                        if let Some(l1) = cast.lanes[1] {
                            if l1.is_float && abi_xmm_idx < 8 {
                                if live && let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                    xmm_entries.push((hi, abi_xmm_idx, l1.bytes <= 4));
                                }
                                abi_xmm_idx += 1;
                            } else {
                                if live && let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                    if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                                        reg_entries.push((Reg::Virt(hi), Reg::Phys(PReg::from_u8(pr))));
                                    } else {
                                        stack_entries.push((hi, 16 + stack_slot_idx * 8));
                                    }
                                }
                                if abi_reg_idx < SYSV_ARG_REGS.len() {
                                    abi_reg_idx += 1;
                                } else {
                                    stack_slot_idx += 1;
                                }
                            }
                        }
                    }
                    PassMode::DirectScalar(ScalarAbi {
                        is_float: true,
                        bits,
                        ..
                    }) => {
                        if abi_xmm_idx < 8 {
                            if live {
                                let dst = self.vreg_of(pv);
                                xmm_entries.push((dst, abi_xmm_idx, bits == 32));
                            }
                            abi_xmm_idx += 1;
                        } else {
                            if live {
                                let dst = self.vreg_of(pv);
                                stack_entries.push((dst, 16 + stack_slot_idx * 8));
                            }
                            stack_slot_idx += 1;
                        }
                    }
                    PassMode::ScalarPair(p) => {
                        if p[0].is_float && abi_xmm_idx < 8 {
                            if live {
                                let dst = self.vreg_of(pv);
                                xmm_entries.push((dst, abi_xmm_idx, p[0].bits == 32));
                            }
                            abi_xmm_idx += 1;
                        } else {
                            if live {
                                let dst = self.vreg_of(pv);
                                if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                                    reg_entries.push((Reg::Virt(dst), Reg::Phys(PReg::from_u8(pr))));
                                } else {
                                    stack_entries.push((dst, 16 + stack_slot_idx * 8));
                                }
                            }
                            if abi_reg_idx < SYSV_ARG_REGS.len() {
                                abi_reg_idx += 1;
                            } else {
                                stack_slot_idx += 1;
                            }
                        }
                        if p[1].is_float && abi_xmm_idx < 8 {
                            if live && let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                xmm_entries.push((hi, abi_xmm_idx, p[1].bits == 32));
                            }
                            abi_xmm_idx += 1;
                        } else {
                            if live && let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                                    reg_entries.push((Reg::Virt(hi), Reg::Phys(PReg::from_u8(pr))));
                                } else {
                                    stack_entries.push((hi, 16 + stack_slot_idx * 8));
                                }
                            }
                            if abi_reg_idx < SYSV_ARG_REGS.len() {
                                abi_reg_idx += 1;
                            } else {
                                stack_slot_idx += 1;
                            }
                        }
                    }
                    _ => {
                        if live {
                            let dst = self.vreg_of(pv);
                            if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                                reg_entries.push((Reg::Virt(dst), Reg::Phys(PReg::from_u8(pr))));
                            } else {
                                stack_entries.push((dst, 16 + stack_slot_idx * 8));
                            }
                        }
                        if abi_reg_idx < SYSV_ARG_REGS.len() {
                            abi_reg_idx += 1;
                        } else {
                            stack_slot_idx += 1;
                        }
                        if matches!(
                            mode,
                            PassMode::Pair
                                | PassMode::DirectScalar(ScalarAbi {
                                    is_float: false,
                                    bits: 128,
                                    ..
                                })
                        ) || (mode == PassMode::Direct
                            && self.is_128_int(self.func.ty(pv)).is_some())
                        {
                            if live && let Some(hi) = self.val_to_vreg_hi[pv.index()] {
                                if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                                    reg_entries.push((Reg::Virt(hi), Reg::Phys(PReg::from_u8(pr))));
                                } else {
                                    stack_entries.push((hi, 16 + stack_slot_idx * 8));
                                }
                            }
                            if abi_reg_idx < SYSV_ARG_REGS.len() {
                                abi_reg_idx += 1;
                            } else {
                                stack_slot_idx += 1;
                            }
                        }
                    }
                }
            }
            if !reg_entries.is_empty() {
                out.push(MInst::ParallelCopy(reg_entries));
            }
            for (dst, xmm, is_f32) in xmm_entries {
                out.push(MInst::MovFromXmm {
                    dst: Reg::Virt(dst),
                    xmm,
                    is_f32,
                });
            }
            for (dst, xmm) in xmm_hi_entries {
                out.push(MInst::MovHiFromXmm {
                    dst: Reg::Virt(dst),
                    xmm,
                });
            }
            for (dst, disp) in stack_entries {
                out.push(MInst::Load {
                    dst: Reg::Virt(dst),
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), disp),
                    bytes: 8,
                });
            }
            // SysV x86-64 callers (including LLVM) may leave upper bits of narrow integer
            // arguments (`bool`/`u8`/`u16`/`u32`/`i8`/`i16`/`i32`) undefined in 64-bit GPRs.
            // Canonicalize live scalar narrow params once at entry.
            for (i, &pv) in self.func.param_values.iter().enumerate() {
                if self.func.inst(pv).is_dead() || self.func.inst(pv).uses == 0 {
                    continue;
                }
                let mode = self
                    .func
                    .abi
                    .args
                    .get(i)
                    .copied()
                    .unwrap_or(PassMode::Direct);
                match mode {
                    PassMode::ScalarPair(p) => {
                        let pair_tys = self.func.types.abi_pair(self.func.ty(pv));
                        if !p[0].is_float
                            && let Some(dst) = self.val_to_vreg[pv.index()]
                        {
                            self.emit_canonicalize_scalar_abi_in_place(
                                dst,
                                p[0],
                                pair_tys.map(|pt| pt[0].ty),
                                &mut out,
                            );
                        }
                        if !p[1].is_float
                            && let Some(hi) = self.val_to_vreg_hi[pv.index()]
                        {
                            self.emit_canonicalize_scalar_abi_in_place(
                                hi,
                                p[1],
                                pair_tys.map(|pt| pt[1].ty),
                                &mut out,
                            );
                        }
                    }
                    PassMode::DirectScalar(s) if !s.is_float && s.bits < 64 => {
                        if let Some(dst) = self.val_to_vreg[pv.index()] {
                            self.emit_canonicalize_scalar_abi_in_place(
                                dst,
                                s,
                                Some(self.func.ty(pv)),
                                &mut out,
                            );
                        }
                    }
                    PassMode::Ignore
                    | PassMode::Indirect
                    | PassMode::IndirectOnStack
                    | PassMode::Pair
                    | PassMode::Vector { .. }
                    | PassMode::Cast(_)
                    | PassMode::DirectScalar(_) => {}
                    PassMode::Direct => {
                        if let Some(dst) = self.val_to_vreg[pv.index()] {
                            self.emit_canonicalize_narrow_in_place(
                                dst,
                                self.func.ty(pv),
                                &mut out,
                            );
                        }
                    }
                }
            }
        }

        // Detect fused compare-and-branch AND `(x & mask) == 0 / != 0` (`TestRI + Jcc`)!
        let fused_cmp_val = if let Terminator::Branch { cond, .. } = block.term {
            let crec = self.func.inst(cond);
            if crec.op == Opcode::BinOp
                && crec.uses <= 1
                && binop_to_cc(decode_binop(crec.aux), crec.is_signed()).is_some()
                && self.float_bits_of_ty(self.func.ty(ValueId(crec.a))).is_none()
                && self.is_128_int(self.func.ty(ValueId(crec.a))).is_none()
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
                    && self.float_bits_of_ty(self.func.ty(ValueId(crec.a))).is_none()
                    && self.is_128_int(self.func.ty(ValueId(crec.a))).is_none()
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
                    && callee.atomic_kind.is_none();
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
            if binop_to_cc(decode_binop(rec.aux), rec.is_signed()).is_none()
                || self.float_bits_of_ty(self.func.ty(ValueId(rec.a))).is_some()
                || self.is_128_int(self.func.ty(ValueId(rec.a))).is_some()
            {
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
        self.cur_block_hot_loop = block.loop_depth > 0 && !block.is_cold;
        self.cur_block_is_cold = block.is_cold;
        self.cur_loop_vec_plan = self.block_to_vec_plan.get(&bb).copied();
        self.cur_loop_xmm_plan = self.block_to_xmm_plan.get(&bb).copied();
        self.vec_slots.clear();
        self.vec_slot_last_use.clear();
        if self.uses_avx2 || self.uses_avx512 {
            for (pos, &v) in block.insts.iter().enumerate() {
                let rec = self.func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                self.func.for_each_operand(v, |op| {
                    if let Some((si, _)) = self.slot_info_of(op)
                        && self
                            .slot_dead_at_block_exit
                            .get(si)
                            .copied()
                            .unwrap_or(false)
                    {
                        self.vec_slot_last_use.insert(si, pos);
                    }
                });
            }
        }
        self.prepare_block_xmm(bb);
        // Wave F2: Emit any 16B XMM->GPR unpacks deferred from our sole hot-loop predecessor!
        if let Some(unpacks) = self.deferred_exit_unpacks.remove(&bb) {
            for (v, rx) in unpacks {
                let lo = self.vreg_of(v);
                out.push(MInst::MovFromXmm {
                    dst: Reg::Virt(lo),
                    xmm: rx,
                    is_f32: false,
                });
                let hi = if let Some(existing) = self.val_to_vreg_hi[v.index()] {
                    existing
                } else {
                    let h = self.alloc_vreg();
                    self.val_to_vreg_hi[v.index()] = Some(h);
                    h
                };
                out.push(MInst::MovHiFromXmm {
                    dst: Reg::Virt(hi),
                    xmm: rx,
                });
            }
        }
        for (pos, &v) in block.insts.iter().enumerate() {
            self.xmm_cur_pos = pos;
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
            if !self.vec_slots.is_empty() {
                match rec.op {
                    Opcode::SimdWide
                    | Opcode::CopyBytes
                    | Opcode::Const
                    | Opcode::SlotAddr
                    | Opcode::FieldAddr
                    | Opcode::IndexAddr
                    | Opcode::Copy
                    | Opcode::BinOp
                    | Opcode::UnaryOp
                    | Opcode::Cast
                    | Opcode::Select
                    | Opcode::IntIntrinsic
                    | Opcode::SymbolAddr
                    | Opcode::TlsAddr
                    | Opcode::Assume
                    | Opcode::BoundsCheck => {}
                    Opcode::Load => {
                        if let Some((_, so)) = self.slot_info_of(ValueId(rec.a)) {
                            let bytes = crate::summary::mem_access_bytes(self.func, self.func.ty(v))
                                .max(1) as i32;
                            self.flush_overlapping_vec_slots(so + rec.aux as i32, bytes, &mut out);
                        } else {
                            self.flush_escaped_vec_slots(&mut out, false);
                        }
                    }
                    Opcode::Store => {
                        if let Some((_, so)) = self.slot_info_of(ValueId(rec.a)) {
                            let bytes = crate::summary::mem_access_bytes(
                                self.func,
                                self.func.ty(ValueId(rec.b)),
                            )
                            .max(1) as i32;
                            self.flush_overlapping_vec_slots(so + rec.aux as i32, bytes, &mut out);
                        } else {
                            self.flush_escaped_vec_slots(&mut out, true);
                        }
                    }
                    _ => {
                        self.flush_all_vec_slots(&mut out);
                    }
                }
            }
            if let Some(&cmp_v) = fused_select_cmps.get(&v) {
                self.lower_fused_select(v, cmp_v, fused_cmp_loads.get(&cmp_v).copied(), &mut out);
                continue;
            }
            self.lower_inst(v, fused_cmp_loads.get(&v).copied(), &mut out);
        }
        self.flush_vec_slots_at_exit(&mut out);

        // If `bb` is the preheader of a loop-resident `YMM`/`ZMM` plan, preload all pinned
        // loop vector slots into `ymm/zmm8..=15` ONCE before entering the loop header!
        if let Some(&pi) = self.preheader_to_vec_plan.get(&bb) {
            let slots = self.loop_vec_plans[pi].slots.clone();
            for s in slots {
                out.push(MInst::LoadVecWide {
                    reg: s.reg,
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), s.slot_offset),
                    is_512: s.is_512,
                });
            }
        }
        // Wave F2: Record any `xmm_only` values deferred to our sole-predecessor exit block.
        if let Some((exit_bb, vals)) = self.cur_defer_exit_vals.take() {
            for v in vals {
                if let Some(&rx) = self.val_to_xmm.get(&v)
                    && rx >= 3
                {
                    self.deferred_exit_unpacks
                        .entry(exit_bb)
                        .or_default()
                        .push((v, rx));
                }
            }
        }
        // If `bb` is the preheader of a loop-resident 128-bit `XMM` plan, preload all pinned
        // 16B slots and loop-invariant 128-bit values into `xmm8..=15` ONCE before entering!
        if let Some(&pi) = self.preheader_to_xmm_plan.get(&bb) {
            let slots = self.loop_xmm_plans[pi].slots.clone();
            let inv_vals = self.loop_xmm_plans[pi].inv_vals.clone();
            for s in slots {
                out.push(MInst::LoadXmm128 {
                    xmm: s.reg,
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), s.slot_offset),
                });
            }
            for (iv, rx) in inv_vals {
                if let Some(&cur_x) = self.val_to_xmm.get(&iv) {
                    if cur_x != rx {
                        out.push(MInst::MovXmm {
                            dst: rx,
                            src: cur_x,
                        });
                    }
                } else {
                    let lo = self.vreg_of(iv);
                    out.push(MInst::MovToXmm {
                        xmm: rx,
                        src: Reg::Virt(lo),
                        is_f32: false,
                    });
                    let hi = self.vreg_hi_or_zero(iv, &mut out);
                    out.push(MInst::MovHiToXmm {
                        xmm: rx,
                        src: Reg::Virt(hi),
                    });
                }
            }
        }

        // Disable fallthrough to an exit block when `bb` is inside a loop-resident vector plan
        // with written pinned slots so the exit edge routes cleanly through the writeback block!
        let cur_plan_needs_wb = self
            .cur_loop_vec_plan
            .is_some_and(|pi| self.loop_vec_plans[pi].has_written);
        let cur_xmm_needs_wb = self
            .cur_loop_xmm_plan
            .is_some_and(|pi| self.loop_xmm_plans[pi].needs_exit_wb);
        let fallthrough = if let Some(pi) = self.cur_loop_vec_plan
            && cur_plan_needs_wb
            && fallthrough.is_some_and(|fb| !self.loop_vec_plans[pi].hot_blocks.contains(&fb))
        {
            None
        } else if let Some(pi) = self.cur_loop_xmm_plan
            && cur_xmm_needs_wb
            && fallthrough.is_some_and(|fb| !self.loop_xmm_plans[pi].hot_blocks.contains(&fb))
        {
            None
        } else {
            fallthrough
        };
        let extra_start = self.extra_blocks.len();

        if let Some(tv) = tail_call_inst {
            let trec = self.func.inst(tv);
            let callee_sym = self.func.callees[trec.aux as usize].symbol.clone();
            let callee_abi = self.func.callees[trec.aux as usize].abi.clone();
            let args = self.expand_call_args_abi(
                self.func.extra_slice(trec.a, trec.b),
                Some(&callee_abi),
                &mut out,
            );
            out.push(MInst::TailCallDirect {
                symbol: callee_sym,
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
                    if let Some(hi) = self.val_to_vreg_hi[cond.index()] {
                        let tmp = self.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::Or,
                            dst: Reg::Virt(tmp),
                            lhs: Reg::Virt(cv),
                            rhs: Reg::Virt(hi),
                            is_32: false,
                        });
                        out.push(MInst::CmpRI {
                            lhs: Reg::Virt(tmp),
                            imm: 0,
                            is_32: false,
                        });
                    } else {
                        let is_32 = self.is_32_cmp(self.func.ty(*cond), false);
                        out.push(MInst::CmpRI {
                            lhs: Reg::Virt(cv),
                            imm: 0,
                            is_32,
                        });
                    }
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
                        // Both branches carry args: emit `then` copies inline, and emit a real
                        // trampoline `MBlock` for `else` copies immediately after this block.
                        let else_tramp_lbl = self.alloc_synth_label();
                        out.push(MInst::Jcc {
                            cc: cc.invert(),
                            target: else_tramp_lbl,
                        });
                        self.emit_edge_copies(*then_target, &mut out);
                        out.push(MInst::Jmp {
                            target: then_target.block.0,
                        });
                        let mut else_insts = Vec::new();
                        self.emit_edge_copies(*else_target, &mut else_insts);
                        if fallthrough != Some(else_target.block) {
                            else_insts.push(MInst::Jmp {
                                target: else_target.block.0,
                            });
                        }
                        self.extra_blocks.push(MBlock {
                            label: else_tramp_lbl,
                            loop_depth: block.loop_depth,
                            is_cold: block.is_cold,
                            is_diverging: false,
                            insts: else_insts,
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
                if !sorted.is_empty()
                    && otherwise.args.is_empty()
                    && sorted.len() >= 6
                    && sorted.iter().all(|(_, jt)| jt.args.is_empty())
                {
                    let lo = sorted[0].0;
                    let hi = sorted[sorted.len() - 1].0;
                    let span = hi.wrapping_sub(lo);
                    if span <= 255
                        && (sorted.len() as u64) * 10 >= (span + 1) * 3
                        && let Ok(lo_i32) = i32::try_from(lo as i64)
                    {
                        let mut distinct: Vec<u32> = Vec::new();
                        for &(_, jt) in &sorted {
                            if !distinct.contains(&jt.block.0) {
                                distinct.push(jt.block.0);
                            }
                        }
                        if distinct.len() >= 3 {
                            let idx_v = if lo_i32 == 0 {
                                if is_32 {
                                    let z = self.alloc_vreg();
                                    out.push(MInst::Mov32 {
                                        dst: Reg::Virt(z),
                                        src: Reg::Virt(dv),
                                    });
                                    z
                                } else {
                                    dv
                                }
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
                                lhs: Reg::Virt(idx_v),
                                imm: span as i32,
                                is_32,
                            });
                            out.push(MInst::Jcc {
                                cc: CondCode::A,
                                target: otherwise.block.0,
                            });
                            let mut targets = vec![otherwise.block.0; (span + 1) as usize];
                            for &(k, jt) in &sorted {
                                targets[(k - lo) as usize] = jt.block.0;
                            }
                            let jt_tmp = self.alloc_vreg();
                            out.push(MInst::JumpTable {
                                idx: Reg::Virt(idx_v),
                                tmp: Reg::Virt(jt_tmp),
                                targets,
                            });
                            sorted.clear();
                        }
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
                        let tramp_lbl = self.alloc_synth_label();
                        out.push(MInst::Jcc {
                            cc: CondCode::E,
                            target: tramp_lbl,
                        });
                        let mut tramp_insts = Vec::new();
                        self.emit_edge_copies(t, &mut tramp_insts);
                        tramp_insts.push(MInst::Jmp { target: t.block.0 });
                        self.extra_blocks.push(MBlock {
                            label: tramp_lbl,
                            loop_depth: block.loop_depth,
                            is_cold: block.is_cold,
                            is_diverging: false,
                            insts: tramp_insts,
                        });
                    }
                    idx += 1;
                }
                self.emit_edge_copies(*otherwise, &mut out);
                if !self.extra_blocks.is_empty() || fallthrough != Some(otherwise.block) {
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
                    match self.func.abi.ret {
                        PassMode::Vector { bytes: 16 } => {
                            let hi = self.vreg_hi_or_zero(*rv, &mut out);
                            out.push(MInst::MovToXmm {
                                xmm: 0,
                                src: Reg::Virt(lo),
                                is_f32: false,
                            });
                            out.push(MInst::MovHiToXmm {
                                xmm: 0,
                                src: Reg::Virt(hi),
                            });
                        }
                        PassMode::Cast(cast)
                            if cast.lanes[0].is_some_and(|l| l.is_float)
                                || cast.lanes[1].is_some_and(|l| l.is_float) =>
                        {
                            let mut xmm_r = 0u8;
                            let mut gpr_r = 0usize;
                            let mut ret_copies: Vec<(Reg, Reg)> = Vec::new();
                            if let Some(l0) = cast.lanes[0] {
                                if l0.is_float {
                                    out.push(MInst::MovToXmm {
                                        xmm: xmm_r,
                                        src: Reg::Virt(lo),
                                        is_f32: l0.bytes <= 4,
                                    });
                                    xmm_r += 1;
                                } else {
                                    let r = PReg::from_u8(SYSV_RET_REGS[gpr_r]);
                                    gpr_r += 1;
                                    self.reg_hints.insert(lo, r);
                                    ret_copies.push((Reg::Phys(r), Reg::Virt(lo)));
                                    ret_regs.push(r);
                                }
                            }
                            if let Some(l1) = cast.lanes[1] {
                                let hi = self.vreg_hi_or_zero(*rv, &mut out);
                                if l1.is_float {
                                    out.push(MInst::MovToXmm {
                                        xmm: xmm_r,
                                        src: Reg::Virt(hi),
                                        is_f32: l1.bytes <= 4,
                                    });
                                } else {
                                    let r = PReg::from_u8(SYSV_RET_REGS[gpr_r]);
                                    self.reg_hints.insert(hi, r);
                                    ret_copies.push((Reg::Phys(r), Reg::Virt(hi)));
                                    ret_regs.push(r);
                                }
                            }
                            if !ret_copies.is_empty() {
                                out.push(MInst::ParallelCopy(ret_copies));
                            }
                        }
                        PassMode::DirectScalar(ScalarAbi {
                            is_float: true,
                            bits,
                            ..
                        }) => {
                            out.push(MInst::MovToXmm {
                                xmm: 0,
                                src: Reg::Virt(lo),
                                is_f32: bits == 32,
                            });
                        }
                        PassMode::ScalarPair(p) if p[0].is_float || p[1].is_float => {
                            let mut xmm_r = 0u8;
                            let mut gpr_r = 0usize;
                            let mut ret_copies: Vec<(Reg, Reg)> = Vec::new();
                            if p[0].is_float {
                                out.push(MInst::MovToXmm {
                                    xmm: xmm_r,
                                    src: Reg::Virt(lo),
                                    is_f32: p[0].bits == 32,
                                });
                                xmm_r += 1;
                            } else {
                                let r = PReg::from_u8(SYSV_RET_REGS[gpr_r]);
                                gpr_r += 1;
                                self.reg_hints.insert(lo, r);
                                ret_copies.push((Reg::Phys(r), Reg::Virt(lo)));
                                ret_regs.push(r);
                            }
                            if let Some(hi) = self.val_to_vreg_hi[rv.index()] {
                                if p[1].is_float {
                                    out.push(MInst::MovToXmm {
                                        xmm: xmm_r,
                                        src: Reg::Virt(hi),
                                        is_f32: p[1].bits == 32,
                                    });
                                } else {
                                    let r = PReg::from_u8(SYSV_RET_REGS[gpr_r]);
                                    self.reg_hints.insert(hi, r);
                                    ret_copies.push((Reg::Phys(r), Reg::Virt(hi)));
                                    ret_regs.push(r);
                                }
                            }
                            if !ret_copies.is_empty() {
                                out.push(MInst::ParallelCopy(ret_copies));
                            }
                        }
                        _ => {
                            let r0 = PReg::from_u8(match self.func.calling_conv {
                                CallingConv::InternalFast => INTERNAL_FAST_RET_REGS[0],
                                _ => SYSV_RET_REGS[0],
                            });
                            self.reg_hints.insert(lo, r0);
                            ret_regs.push(r0);
                            let mut ret_copies = vec![(Reg::Phys(r0), Reg::Virt(lo))];

                            if let Some(hi) = self.val_to_vreg_hi[rv.index()] {
                                let r1 = PReg::from_u8(match self.func.calling_conv {
                                    CallingConv::InternalFast => INTERNAL_FAST_RET_REGS[1],
                                    _ => SYSV_RET_REGS[1],
                                });
                                self.reg_hints.insert(hi, r1);
                                ret_copies.push((Reg::Phys(r1), Reg::Virt(hi)));
                                ret_regs.push(r1);
                            }
                            out.push(MInst::ParallelCopy(ret_copies));
                        }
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

        // Route any exit edges leaving a loop-resident vector plan with written pinned slots
        // through a shared `StoreVecWide` writeback trampoline!
        if let Some(pi) = self.cur_loop_vec_plan
            && cur_plan_needs_wb
        {
            let hot_blocks = self.loop_vec_plans[pi].hot_blocks.clone();
            let written_slots: Vec<LoopVecSlot> = self.loop_vec_plans[pi]
                .slots
                .iter()
                .copied()
                .filter(|s| s.written)
                .collect();
            let mut extra_tail = self.extra_blocks.split_off(extra_start);
            let n_orig_blocks = self.func.blocks.len() as u32;
            let mut rewrite_targets = |insts: &mut [MInst], extra_out: &mut Vec<MBlock>| {
                let mut rewrite_one = |tgt: &mut u32| {
                    if *tgt < n_orig_blocks && !hot_blocks.contains(&BlockId(*tgt)) {
                        let orig = *tgt;
                        let orig_blk = &self.func.blocks[orig as usize];
                        // Unescaped local SIMD stack slots are dead on cold diverging aborts/traps.
                        if orig_blk.is_cold
                            && matches!(
                                orig_blk.term,
                                Terminator::Trap { .. } | Terminator::Unreachable
                            )
                        {
                            return;
                        }
                        if let Some(&wb_lbl) = self.loop_wb_tramps.get(&(pi, orig)) {
                            *tgt = wb_lbl;
                        } else {
                            let wb_lbl = self.alloc_synth_label();
                            self.loop_wb_tramps.insert((pi, orig), wb_lbl);
                            let mut wb_insts = Vec::with_capacity(written_slots.len() + 1);
                            for s in &written_slots {
                                wb_insts.push(MInst::StoreVecWide {
                                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), s.slot_offset),
                                    reg: s.reg,
                                    is_512: s.is_512,
                                });
                            }
                            wb_insts.push(MInst::Jmp { target: orig });
                            extra_out.push(MBlock {
                                label: wb_lbl,
                                loop_depth: orig_blk.loop_depth,
                                is_cold: orig_blk.is_cold,
                                is_diverging: false,
                                insts: wb_insts,
                            });
                            *tgt = wb_lbl;
                        }
                    }
                };
                for inst in insts.iter_mut() {
                    match inst {
                        MInst::Jmp { target } | MInst::Jcc { target, .. } => rewrite_one(target),
                        MInst::JumpTable { targets, .. } => {
                            for target in targets.iter_mut() {
                                rewrite_one(target);
                            }
                        }
                        _ => {}
                    }
                }
            };
            let mut new_tramps = Vec::new();
            rewrite_targets(&mut out, &mut new_tramps);
            for eb in &mut extra_tail {
                rewrite_targets(&mut eb.insts, &mut new_tramps);
            }
            self.extra_blocks.extend(extra_tail);
            // Append loop writeback trampolines to `tail_blocks` (placed after ALL ordered blocks)
            // so they NEVER break fallthrough between `bb` and `ordered_blocks[pos + 1]`!
            self.tail_blocks.extend(new_tramps);
        }

        // Route any exit edges leaving a loop-resident 128-bit `XMM` plan with written pinned
        // 16B slots or live-out pinned `BlockParam`s through a shared exit trampoline!
        if let Some(pi) = self.cur_loop_xmm_plan
            && cur_xmm_needs_wb
        {
            let hot_blocks = self.loop_xmm_plans[pi].hot_blocks.clone();
            let written_slots: Vec<LoopXmmSlot> = self.loop_xmm_plans[pi]
                .slots
                .iter()
                .copied()
                .filter(|s| s.written)
                .collect();
            let live_out_raw: Vec<(ValueId, u8)> = self.loop_xmm_plans[pi]
                .bp_vals
                .iter()
                .filter(|b| b.used_outside)
                .map(|b| (b.bp, b.reg))
                .collect();
            let live_out_bps: Vec<(VReg, Option<VReg>, u8)> = live_out_raw
                .into_iter()
                .map(|(bp, rx)| (self.vreg_of(bp), self.val_to_vreg_hi[bp.index()], rx))
                .collect();
            let mut extra_tail = self.extra_blocks.split_off(extra_start);
            let n_orig_blocks = self.func.blocks.len() as u32;
            let mut rewrite_targets = |insts: &mut [MInst], extra_out: &mut Vec<MBlock>| {
                let mut rewrite_one = |tgt: &mut u32| {
                    if *tgt < n_orig_blocks && !hot_blocks.contains(&BlockId(*tgt)) {
                        let orig = *tgt;
                        let orig_blk = &self.func.blocks[orig as usize];
                        if orig_blk.is_cold
                            && matches!(
                                orig_blk.term,
                                Terminator::Trap { .. } | Terminator::Unreachable
                            )
                        {
                            return;
                        }
                        if let Some(&wb_lbl) = self.loop_xmm_wb_tramps.get(&(pi, orig)) {
                            *tgt = wb_lbl;
                        } else {
                            let wb_lbl = self.alloc_synth_label();
                            self.loop_xmm_wb_tramps.insert((pi, orig), wb_lbl);
                            let mut wb_insts =
                                Vec::with_capacity(written_slots.len() + live_out_bps.len() * 2 + 1);
                            for s in &written_slots {
                                wb_insts.push(MInst::StoreXmm128 {
                                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), s.slot_offset),
                                    xmm: s.reg,
                                });
                            }
                            for &(bp_lo, bp_hi, rx) in &live_out_bps {
                                wb_insts.push(MInst::MovFromXmm {
                                    dst: Reg::Virt(bp_lo),
                                    xmm: rx,
                                    is_f32: false,
                                });
                                if let Some(hi) = bp_hi {
                                    wb_insts.push(MInst::MovHiFromXmm {
                                        dst: Reg::Virt(hi),
                                        xmm: rx,
                                    });
                                }
                            }
                            wb_insts.push(MInst::Jmp { target: orig });
                            extra_out.push(MBlock {
                                label: wb_lbl,
                                loop_depth: orig_blk.loop_depth,
                                is_cold: orig_blk.is_cold,
                                is_diverging: false,
                                insts: wb_insts,
                            });
                            *tgt = wb_lbl;
                        }
                    }
                };
                for inst in insts.iter_mut() {
                    match inst {
                        MInst::Jmp { target } | MInst::Jcc { target, .. } => rewrite_one(target),
                        MInst::JumpTable { targets, .. } => {
                            for target in targets.iter_mut() {
                                rewrite_one(target);
                            }
                        }
                        _ => {}
                    }
                }
            };
            let mut new_tramps = Vec::new();
            rewrite_targets(&mut out, &mut new_tramps);
            for eb in &mut extra_tail {
                rewrite_targets(&mut eb.insts, &mut new_tramps);
            }
            self.extra_blocks.extend(extra_tail);
            self.tail_blocks.extend(new_tramps);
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

    fn emit_load_exact(&mut self, dst: Reg, mem: MemOp, size: u64, out: &mut Vec<MInst>) {
        match size {
            0 => {
                out.push(MInst::MovImm { dst, imm: 0 });
            }
            1 | 2 | 4 | 8 => {
                out.push(MInst::Load {
                    dst,
                    mem,
                    bytes: size as u8,
                });
            }
            _ => {
                // Decompose non-power-of-two sizes (3, 5, 6, 7) into exact non-overlapping chunks
                // so we never read past the end of the object or pull garbage into high bits.
                let mut offset = 0u64;
                let mut rem = size.min(8);
                let mut first = true;
                while rem > 0 {
                    let chunk = if rem >= 4 {
                        4
                    } else if rem >= 2 {
                        2
                    } else {
                        1
                    };
                    let mut m = mem;
                    m.disp = mem.disp.wrapping_add(offset as i32);
                    if first {
                        out.push(MInst::Load {
                            dst,
                            mem: m,
                            bytes: chunk as u8,
                        });
                        first = false;
                    } else {
                        let part = self.alloc_vreg();
                        out.push(MInst::Load {
                            dst: Reg::Virt(part),
                            mem: m,
                            bytes: chunk as u8,
                        });
                        out.push(MInst::AluRI {
                            op: AluOp::Shl,
                            dst: Reg::Virt(part),
                            lhs: Reg::Virt(part),
                            imm: (offset * 8) as i32,
                            is_32: false,
                        });
                        out.push(MInst::AluRR {
                            op: AluOp::Or,
                            dst,
                            lhs: dst,
                            rhs: Reg::Virt(part),
                            is_32: false,
                        });
                    }
                    offset += chunk;
                    rem -= chunk;
                }
            }
        }
    }

    fn emit_store_exact(&mut self, mem: MemOp, src: Reg, size: u64, out: &mut Vec<MInst>) {
        match size {
            0 => {}
            1 | 2 | 4 | 8 => {
                out.push(MInst::Store {
                    mem,
                    src,
                    bytes: size as u8,
                });
            }
            _ => {
                // Decompose non-power-of-two sizes (3, 5, 6, 7) into exact non-overlapping stores
                // so we never overwrite neighboring fields or stack bytes.
                let mut offset = 0u64;
                let mut rem = size.min(8);
                while rem > 0 {
                    let chunk = if rem >= 4 {
                        4
                    } else if rem >= 2 {
                        2
                    } else {
                        1
                    };
                    let mut m = mem;
                    m.disp = mem.disp.wrapping_add(offset as i32);
                    let chunk_src = if offset == 0 {
                        src
                    } else {
                        let shifted = self.alloc_vreg();
                        out.push(MInst::AluRI {
                            op: AluOp::Shr,
                            dst: Reg::Virt(shifted),
                            lhs: src,
                            imm: (offset * 8) as i32,
                            is_32: false,
                        });
                        Reg::Virt(shifted)
                    };
                    out.push(MInst::Store {
                        mem: m,
                        src: chunk_src,
                        bytes: chunk as u8,
                    });
                    offset += chunk;
                    rem -= chunk;
                }
            }
        }
    }

    fn emit_edge_copies(&mut self, target: JumpTarget, out: &mut Vec<MInst>) {
        let arg_vals = self.func.edge_arg_slice(target.args);
        if arg_vals.is_empty() {
            return;
        }
        let target_xmm_plan = self
            .loop_xmm_plans
            .iter()
            .position(|p| p.header == target.block);
        let dst_params = &self.func.blocks[target.block.index()].params;
        let mut copies = Vec::with_capacity(arg_vals.len());
        let mut xmm_reg_moves: Vec<(u8, u8)> = Vec::new();
        let mut xmm_gpr_loads: Vec<(u8, ValueId)> = Vec::new();
        let mut xmm_exit_unpacks: Vec<(VReg, Option<VReg>, u8)> = Vec::new();

        for (&dst_p, &src_v) in dst_params.iter().zip(arg_vals.iter()) {
            // If `dst_p` is a loop-pinned 128-bit XMM BlockParam on `target.block`, transfer it
            // directly in XMM registers with zero GPR/stack traffic!
            if let Some(tpi) = target_xmm_plan
                && let Some(bp_info) = self.loop_xmm_plans[tpi]
                    .bp_vals
                    .iter()
                    .find(|b| b.bp == dst_p)
            {
                let dst_rx = bp_info.reg;
                if let Some(&src_rx) = self.val_to_xmm.get(&src_v) {
                    if dst_rx != src_rx {
                        xmm_reg_moves.push((dst_rx, src_rx));
                    }
                } else {
                    xmm_gpr_loads.push((dst_rx, src_v));
                }
                continue;
            }
            // If leaving a `LoopXmmPlan` and passing a pinned `bp` as a GPR edge arg, unpack it first!
            if let Some(cpi) = self.cur_loop_xmm_plan
                && self.loop_xmm_plans[cpi].header != target.block
                && let Some(bp_rx) = self.loop_xmm_plans[cpi]
                    .bp_vals
                    .iter()
                    .find(|b| b.bp == src_v)
                    .map(|b| b.reg)
            {
                let s = self.vreg_of(src_v);
                out.push(MInst::MovFromXmm {
                    dst: Reg::Virt(s),
                    xmm: bp_rx,
                    is_f32: false,
                });
                if let Some(s_hi) = self.val_to_vreg_hi[src_v.index()] {
                    out.push(MInst::MovHiFromXmm {
                        dst: Reg::Virt(s_hi),
                        xmm: bp_rx,
                    });
                }
            }
            // Wave E4: Unpack `xmm_only` 16-byte loop-produced values directly on exit edges!
            if self.xmm_only_vals.contains(&src_v)
                && let Some(&src_rx) = self.val_to_xmm.get(&src_v)
            {
                let d = self.vreg_of(dst_p);
                let d_hi = self.val_to_vreg_hi[dst_p.index()];
                xmm_exit_unpacks.push((d, d_hi, src_rx));
                continue;
            }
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
        for (d, d_hi, src_rx) in xmm_exit_unpacks {
            out.push(MInst::MovFromXmm {
                dst: Reg::Virt(d),
                xmm: src_rx,
                is_f32: false,
            });
            if let Some(hi) = d_hi {
                out.push(MInst::MovHiFromXmm {
                    dst: Reg::Virt(hi),
                    xmm: src_rx,
                });
            }
        }
        // Emit cycle-safe XMM parallel copies using `xmm0` scratch before any GPR->XMM loads.
        while !xmm_reg_moves.is_empty() {
            if let Some(pos) = xmm_reg_moves
                .iter()
                .position(|&(d, _)| !xmm_reg_moves.iter().any(|&(_, s)| s == d))
            {
                let (d, s) = xmm_reg_moves.swap_remove(pos);
                out.push(MInst::MovXmm { dst: d, src: s });
            } else {
                // Break cycle via `xmm0`.
                let (d0, s0) = xmm_reg_moves[0];
                out.push(MInst::MovXmm { dst: 0, src: d0 });
                for &mut (_, ref mut s) in &mut xmm_reg_moves {
                    if *s == d0 {
                        *s = 0;
                    }
                }
                let _ = s0;
            }
        }
        for (dst_rx, src_v) in xmm_gpr_loads {
            let lo = self.vreg_of(src_v);
            out.push(MInst::MovToXmm {
                xmm: dst_rx,
                src: Reg::Virt(lo),
                is_f32: false,
            });
            let hi = self.vreg_hi_or_zero(src_v, out);
            out.push(MInst::MovHiToXmm {
                xmm: dst_rx,
                src: Reg::Virt(hi),
            });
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
                if rec.op == Opcode::Cast {
                    let ckind = decode_cast(rec.aux);
                    if matches!(
                        ckind,
                        CastKind::IntToFloat | CastKind::FloatToInt | CastKind::FloatToFloat
                    ) {
                        let dst = self.vreg_of(v);
                        let (src_bits, src_signed) = match self.func.types.shape(self.func.ty(src_id)) {
                            TypeShape::Float { bits } => (*bits as u8, true),
                            _ => self.func.scalar_int_info(self.func.ty(src_id)).unwrap_or((64, false)),
                        };
                        let (dst_bits, dst_signed) = match self.func.types.shape(self.func.ty(v)) {
                            TypeShape::Float { bits } => (*bits as u8, true),
                            _ => self.func.scalar_int_info(self.func.ty(v)).unwrap_or((64, false)),
                        };
                        out.push(MInst::FloatCastXmm {
                            kind: ckind,
                            src_bits,
                            src_signed,
                            dst_bits,
                            dst_signed,
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(src),
                        });
                        return;
                    }
                    if ckind == CastKind::IntToInt {
                        let dst_128 = self.is_128_int(self.func.ty(v));
                        let src_128 = self.is_128_int(self.func.ty(src_id));
                        if dst_128.is_some() && src_128.is_none() {
                            let (src_bits, src_signed) = self
                                .func
                                .scalar_int_info(self.func.ty(src_id))
                                .unwrap_or((64, false));
                            let lo = if src_signed && src_bits < 64 {
                                self.emit_sext_from_bits(src, src_bits, out)
                            } else if !src_signed && src_bits < 64 {
                                self.emit_mask_bits(src, src_bits, out)
                            } else {
                                src
                            };
                            let dst = self.vreg_of(v);
                            if dst != lo {
                                out.push(MInst::Mov {
                                    dst: Reg::Virt(dst),
                                    src: Reg::Virt(lo),
                                });
                            }
                            let hi = self.alloc_vreg();
                            self.val_to_vreg_hi[v.index()] = Some(hi);
                            if src_signed {
                                out.push(MInst::AluRI {
                                    op: AluOp::Sar,
                                    dst: Reg::Virt(hi),
                                    lhs: Reg::Virt(lo),
                                    imm: 63,
                                    is_32: false,
                                });
                            } else {
                                self.remat_consts.insert(hi, 0);
                                out.push(MInst::MovImm {
                                    dst: Reg::Virt(hi),
                                    imm: 0,
                                });
                            }
                            return;
                        }
                        if dst_128.is_none()
                            && let Some((src_bits, true)) = self.func.scalar_int_info(self.func.ty(src_id))
                            && let Some((dst_bits, dst_signed)) = self.func.scalar_int_info(self.func.ty(v))
                            && src_bits < 64
                            && src_bits < dst_bits
                        {
                            let sext = self.emit_sext_from_bits(src, src_bits, out);
                            let fin = if !dst_signed && dst_bits < 64 {
                                self.emit_mask_bits(sext, dst_bits, out)
                            } else {
                                sext
                            };
                            if self.val_to_vreg[v.index()].is_none() {
                                self.val_to_vreg[v.index()] = Some(fin);
                            } else {
                                let dst = self.vreg_of(v);
                                out.push(MInst::Mov {
                                    dst: Reg::Virt(dst),
                                    src: Reg::Virt(fin),
                                });
                            }
                            return;
                        }
                    }
                    // Signed narrowing (`u64/u32/u8/i64/i32 -> i8/i16/i32`) for IntToInt & Transmute:
                    // must sign-extend from `dst_bits` so comparisons & `Div` see canonical signed bits!
                    // Skip sign-extension when `ValueFact` already proves the source fits in signed
                    // `dst_bits` (`[0 .. 2^(dst_bits-1)-1]` or signed range within `dst_bits`)!
                    if matches!(ckind, CastKind::IntToInt | CastKind::Transmute)
                        && self.is_128_int(self.func.ty(v)).is_none()
                        && self.float_bits_of_ty(self.func.ty(v)).is_none()
                        && let Some((dst_bits, true)) = self.func.scalar_int_info(self.func.ty(v))
                        && dst_bits < 64
                    {
                        let s_max = (1i64 << (dst_bits - 1)) - 1;
                        let s_min = -(1i64 << (dst_bits - 1));
                        let fact_fits_signed = match self.func.fact(src_id) {
                            ValueFact::Const(c) => (c as i64) >= 0 && (c as i64) <= s_max,
                            ValueFact::UnsignedRange { max, .. } => max <= (s_max as u64),
                            ValueFact::SignedRange { min, max } => min >= s_min && max <= s_max,
                            _ => false,
                        };
                        let already_narrow_signed = fact_fits_signed
                            || self
                                .func
                                .scalar_int_info(self.func.ty(src_id))
                                .is_some_and(|(sb, ss)| {
                                    (ss && sb <= dst_bits) || (!ss && sb < dst_bits)
                                });
                        if !already_narrow_signed {
                            let sext = self.emit_sext_from_bits(src, dst_bits, out);
                            if self.val_to_vreg[v.index()].is_none() {
                                self.val_to_vreg[v.index()] = Some(sext);
                            } else {
                                let dst = self.vreg_of(v);
                                out.push(MInst::Mov {
                                    dst: Reg::Virt(dst),
                                    src: Reg::Virt(sext),
                                });
                            }
                            return;
                        }
                    }
                }
                let need_trunc_mask = if rec.op == Opcode::Cast
                    && matches!(decode_cast(rec.aux), CastKind::IntToInt | CastKind::Transmute)
                    && let Some((dst_bits, false)) = self.func.scalar_int_info(self.func.ty(v))
                    && dst_bits < 64
                    && dst_bits <= 31
                {
                    // Skip redundant `and $mask` when widening an already-narrow unsigned value
                    // OR when `ValueFact` already proves the source fits in `0..=(1<<dst_bits)-1`!
                    let u_max = (1u64 << dst_bits) - 1;
                    let fact_fits_unsigned = match self.func.fact(src_id) {
                        ValueFact::Const(c) => c <= u_max,
                        ValueFact::UnsignedRange { max, .. } => max <= u_max,
                        ValueFact::SignedRange { min, max } => min >= 0 && (max as u64) <= u_max,
                        _ => false,
                    };
                    let already_narrow_unsigned = fact_fits_unsigned
                        || self
                            .func
                            .scalar_int_info(self.func.ty(src_id))
                            .is_some_and(|(src_bits, src_signed)| !src_signed && src_bits <= dst_bits);
                    if already_narrow_unsigned {
                        None
                    } else {
                        Some(u_max as i32)
                    }
                } else {
                    None
                };
                let need_zext_32 = rec.op == Opcode::Cast
                    && matches!(decode_cast(rec.aux), CastKind::IntToInt | CastKind::Transmute)
                    && self.func.scalar_int_info(self.func.ty(v)) == Some((32, false))
                    && !matches!(
                        self.func.fact(src_id),
                        ValueFact::Const(c) if c <= u32::MAX as u64
                    )
                    && !matches!(
                        self.func.fact(src_id),
                        ValueFact::UnsignedRange { max, .. } if max <= u32::MAX as u64
                    )
                    && self
                        .func
                        .scalar_int_info(self.func.ty(src_id))
                        .is_none_or(|(sb, ss)| ss || sb > 32);
                let dst_keeps_hi = rec.op != Opcode::Cast
                    || self
                        .func
                        .types
                        .size_align(self.func.ty(v))
                        .is_none_or(|sa| sa.size > 8);
                if let Some(mask) = need_trunc_mask {
                    let dst = self.vreg_of(v);
                    out.push(MInst::AluRI {
                        op: AluOp::And,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(src),
                        imm: mask,
                        is_32: true,
                    });
                } else if need_zext_32 {
                    // 32-bit `mov r32, r32` zero-extends to 64-bit in 2 bytes & 0 cycles on Zen 4!
                    let dst = self.vreg_of(v);
                    out.push(MInst::Mov32 {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(src),
                    });
                } else {
                    let dst_is_pair = self
                        .func
                        .types
                        .size_align(self.func.ty(v))
                        .is_some_and(|sa| sa.size == 16);
                    if (dst_is_pair || self.float_bits_of_ty(self.func.ty(v)).is_some())
                        && let Some(&rx) = self.val_to_xmm.get(&src_id)
                    {
                        self.alias_xmm(v, rx);
                        if dst_is_pair && self.xmm_only_vals.contains(&v) {
                            return;
                        }
                    }
                    if self.val_to_vreg[v.index()].is_none() {
                        // Zero-copy VReg aliasing: no `mov` instruction emitted!
                        self.val_to_vreg[v.index()] = Some(src);
                        if dst_keeps_hi
                            && let Some(hi) = self.val_to_vreg_hi[rec.a as usize]
                        {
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
                        if dst_keeps_hi
                            && let Some(s_hi) = self.val_to_vreg_hi[rec.a as usize]
                        {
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
            }
            Opcode::BinOp => {
                let dst = self.vreg_of(v);
                let op = decode_binop(rec.aux);
                let lhs_id = ValueId(rec.a);
                let lhs = self.vreg_of(lhs_id);
                let rhs_id = ValueId(rec.b);
                if let Some(is_f32) = self.float_bits_of_ty(self.func.ty(lhs_id)) {
                    let rhs = self.vreg_of(rhs_id);
                    if matches!(
                        op,
                        BinaryOp::Eq
                            | BinaryOp::Ne
                            | BinaryOp::Lt
                            | BinaryOp::Le
                            | BinaryOp::Gt
                            | BinaryOp::Ge
                    ) {
                        let lhs_x = if let Some(&rx) = self.val_to_xmm.get(&lhs_id) {
                            rx
                        } else {
                            out.push(MInst::MovToXmm {
                                xmm: 0,
                                src: Reg::Virt(lhs),
                                is_f32,
                            });
                            0
                        };
                        let rhs_x = if let Some(&rx) = self.val_to_xmm.get(&rhs_id) {
                            rx
                        } else {
                            out.push(MInst::MovToXmm {
                                xmm: 1,
                                src: Reg::Virt(rhs),
                                is_f32,
                            });
                            1
                        };
                        out.push(MInst::FloatCmpXmm {
                            op,
                            is_f32,
                            dst: Reg::Virt(dst),
                            lhs: lhs_x,
                            rhs: rhs_x,
                        });
                    } else if op == BinaryOp::Rem {
                        self.has_calls = true;
                        if let Some(&rx) = self.val_to_xmm.get(&lhs_id) {
                            out.push(MInst::MovXmm { dst: 0, src: rx });
                        } else {
                            out.push(MInst::MovToXmm {
                                xmm: 0,
                                src: Reg::Virt(lhs),
                                is_f32,
                            });
                        }
                        if let Some(&rx) = self.val_to_xmm.get(&rhs_id) {
                            out.push(MInst::MovXmm { dst: 1, src: rx });
                        } else {
                            out.push(MInst::MovToXmm {
                                xmm: 1,
                                src: Reg::Virt(rhs),
                                is_f32,
                            });
                        }
                        out.push(MInst::CallDirect {
                            symbol: if is_f32 { "fmodf" } else { "fmod" }.to_owned(),
                            args: Vec::new(),
                            ret: None,
                            ret2: None,
                        });
                        self.invalidate_xmm_cache();
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: 0,
                            is_f32,
                        });
                    } else {
                        let lhs_x = if let Some(&rx) = self.val_to_xmm.get(&lhs_id) {
                            rx
                        } else {
                            out.push(MInst::MovToXmm {
                                xmm: 0,
                                src: Reg::Virt(lhs),
                                is_f32,
                            });
                            0
                        };
                        let rhs_x = if let Some(&rx) = self.val_to_xmm.get(&rhs_id) {
                            rx
                        } else {
                            out.push(MInst::MovToXmm {
                                xmm: 1,
                                src: Reg::Virt(rhs),
                                is_f32,
                            });
                            1
                        };
                        let dst_x = if self.can_reuse_xmm_in_place(lhs_id, lhs_x, rhs_x) {
                            lhs_x
                        } else if let Some(rx) = self.alloc_xmm_reg(lhs_x, rhs_x) {
                            rx
                        } else {
                            0
                        };
                        if dst_x != lhs_x {
                            out.push(MInst::MovXmm {
                                dst: dst_x,
                                src: lhs_x,
                            });
                        }
                        out.push(MInst::FloatBinOpXmm {
                            op,
                            is_f32,
                            dst: dst_x,
                            rhs: rhs_x,
                        });
                        if dst_x >= 3 {
                            self.bind_xmm(v, dst_x);
                        }
                        if !self.xmm_only_vals.contains(&v) || dst_x < 3 {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(dst),
                                xmm: dst_x,
                                is_f32,
                            });
                        }
                    }
                    return;
                }
                if let Some(signed_128) = self.is_128_int(self.func.ty(lhs_id)) {
                    self.lower_binop_128(v, op, signed_128, lhs_id, rhs_id, out);
                    return;
                }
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
                    let int_info = self.func.scalar_int_info(self.func.ty(lhs_id));
                    let is_signed_div = rec.is_signed()
                        || matches!(int_info, Some((_, true)));
                    if !is_signed_div
                        && let Some(d_const) = self.const_u64(rhs_id)
                        && d_const >= 1
                        && self.try_lower_unsigned_const_div_rem(
                            dst,
                            lhs,
                            d_const,
                            int_info.map_or(64, |(b, _)| b),
                            op == BinaryOp::Rem,
                            self.func.ty(v),
                            out,
                        )
                    {
                        if let Some((bits, _)) = int_info
                            && bits < 32
                        {
                            self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                        }
                    } else {
                        let rhs = self.vreg_of(rhs_id);
                        let (div_lhs, div_rhs) = if let Some((bits, signed)) = int_info
                            && bits < 64
                        {
                            if signed || rec.is_signed() {
                                (
                                    self.emit_sext_from_bits(lhs, bits, out),
                                    self.emit_sext_from_bits(rhs, bits, out),
                                )
                            } else {
                                (
                                    self.emit_mask_bits(lhs, bits, out),
                                    self.emit_mask_bits(rhs, bits, out),
                                )
                            }
                        } else {
                            (lhs, rhs)
                        };
                        out.push(MInst::Div {
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(div_lhs),
                            rhs: Reg::Virt(div_rhs),
                            signed: rec.is_signed(),
                            is_rem: op == BinaryOp::Rem,
                        });
                        if let Some((bits, _)) = int_info
                            && bits < 32
                        {
                            self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                        }
                    }
                } else if let Some(alu) = binop_to_alu(op, rec.is_signed()) {
                    let dst_ty = self.func.ty(v);
                    // Wave E3: Fuse 64-bit `(lo >> k) | (hi << (64 - k))` (including `legalize_i128`
                    // constant 128-bit shifts!) into a single hardware `shrdq $k, hi, dst`.
                    if alu == AluOp::Or
                        && matches!(self.func.scalar_int_info(dst_ty), Some((64, _)))
                        && let Some((lo_id, hi_id, imm)) = self.match_shrd64_or(lhs_id, rhs_id)
                    {
                        let lo = self.vreg_of(lo_id);
                        let hi = self.vreg_of(hi_id);
                        out.push(MInst::ShrdImm {
                            dst: Reg::Virt(dst),
                            lo: Reg::Virt(lo),
                            hi: Reg::Virt(hi),
                            imm,
                        });
                        return;
                    }
                    let narrow_info = self
                        .func
                        .scalar_int_info(dst_ty)
                        .filter(|&(bits, _)| bits < 32);
                    let is_32 = self.is_32_alu(dst_ty, alu);
                    let is_shift = matches!(alu, AluOp::Shl | AluOp::Shr | AluOp::Sar);
                    if let Some(imm) = self.const_i32(rhs_id) {
                        let eff_imm = if is_shift
                            && let Some((bits, _)) = narrow_info
                            && bits.is_power_of_two()
                        {
                            imm & (i32::from(bits) - 1)
                        } else {
                            imm
                        };
                        out.push(MInst::AluRI {
                            op: alu,
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(lhs),
                            imm: eff_imm,
                            is_32,
                        });
                    } else {
                        let rhs_raw = self.vreg_of(rhs_id);
                        let rhs = if is_shift
                            && let Some((bits, _)) = narrow_info
                            && bits.is_power_of_two()
                        {
                            let masked = self.alloc_vreg();
                            out.push(MInst::AluRI {
                                op: AluOp::And,
                                dst: Reg::Virt(masked),
                                lhs: Reg::Virt(rhs_raw),
                                imm: i32::from(bits) - 1,
                                is_32: true,
                            });
                            masked
                        } else {
                            rhs_raw
                        };
                        out.push(MInst::AluRR {
                            op: alu,
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(lhs),
                            rhs: Reg::Virt(rhs),
                            is_32,
                        });
                    }
                    if narrow_info.is_some()
                        && matches!(alu, AluOp::Add | AluOp::Sub | AluOp::Imul | AluOp::Shl)
                    {
                        self.emit_canonicalize_narrow_in_place(dst, dst_ty, out);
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
                if self.is_128_int(self.func.ty(v)).is_some() {
                    let s_lo = src;
                    let s_hi = self.vreg_hi_or_zero(ValueId(rec.a), out);
                    let d_hi = self.alloc_vreg();
                    self.val_to_vreg_hi[v.index()] = Some(d_hi);
                    match decode_unop(rec.aux) {
                        UnaryOp::Not => {
                            out.push(MInst::UnaryNot {
                                dst: Reg::Virt(dst),
                                src: Reg::Virt(s_lo),
                                is_32: false,
                            });
                            out.push(MInst::UnaryNot {
                                dst: Reg::Virt(d_hi),
                                src: Reg::Virt(s_hi),
                                is_32: false,
                            });
                        }
                        UnaryOp::Neg => {
                            let z = self.alloc_vreg();
                            self.remat_consts.insert(z, 0);
                            out.push(MInst::MovImm {
                                dst: Reg::Virt(z),
                                imm: 0,
                            });
                            out.push(MInst::AluRR {
                                op: AluOp::Sub,
                                dst: Reg::Virt(dst),
                                lhs: Reg::Virt(z),
                                rhs: Reg::Virt(s_lo),
                                is_32: false,
                            });
                            let borrow = self.alloc_vreg();
                            out.push(MInst::CmpRI {
                                lhs: Reg::Virt(s_lo),
                                imm: 0,
                                is_32: false,
                            });
                            out.push(MInst::SetCc {
                                dst: Reg::Virt(borrow),
                                cc: CondCode::Ne,
                            });
                            let neg_hi = self.alloc_vreg();
                            out.push(MInst::UnaryNeg {
                                dst: Reg::Virt(neg_hi),
                                src: Reg::Virt(s_hi),
                                is_32: false,
                            });
                            out.push(MInst::AluRR {
                                op: AluOp::Sub,
                                dst: Reg::Virt(d_hi),
                                lhs: Reg::Virt(neg_hi),
                                rhs: Reg::Virt(borrow),
                                is_32: false,
                            });
                        }
                        UnaryOp::PtrMetadata => {
                            out.push(MInst::Mov {
                                dst: Reg::Virt(dst),
                                src: Reg::Virt(s_hi),
                            });
                        }
                    }
                    return;
                }
                match decode_unop(rec.aux) {
                    UnaryOp::Neg => {
                        if let Some(is_f32) = self.float_bits_of_ty(self.func.ty(v)) {
                            let mask_v = self.alloc_vreg();
                            let mask = if is_f32 {
                                0x8000_0000u64 as i64
                            } else {
                                0x8000_0000_0000_0000u64 as i64
                            };
                            self.remat_consts.insert(mask_v, mask);
                            out.push(MInst::MovImm {
                                dst: Reg::Virt(mask_v),
                                imm: mask,
                            });
                            out.push(MInst::AluRR {
                                op: AluOp::Xor,
                                dst: Reg::Virt(dst),
                                lhs: Reg::Virt(src),
                                rhs: Reg::Virt(mask_v),
                                is_32: is_f32,
                            });
                        } else {
                            out.push(MInst::UnaryNeg {
                                dst: Reg::Virt(dst),
                                src: Reg::Virt(src),
                                is_32,
                            });
                            if self
                                .func
                                .scalar_int_info(self.func.ty(v))
                                .is_some_and(|(bits, _)| bits < 32)
                            {
                                self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                            }
                        }
                    }
                    UnaryOp::Not => {
                        let dst_ty = self.func.ty(v);
                        if matches!(self.func.types.shape(dst_ty), TypeShape::Bool) {
                            // Logical `!bool` in Rust MIR is `UnaryOp::Not` — flip bit 0 only!
                            out.push(MInst::AluRI {
                                op: AluOp::Xor,
                                dst: Reg::Virt(dst),
                                lhs: Reg::Virt(src),
                                imm: 1,
                                is_32: true,
                            });
                        } else {
                            out.push(MInst::UnaryNot {
                                dst: Reg::Virt(dst),
                                src: Reg::Virt(src),
                                is_32,
                            });
                            if self
                                .func
                                .scalar_int_info(dst_ty)
                                .is_some_and(|(bits, signed)| !signed && bits < 32)
                            {
                                self.emit_canonicalize_narrow_in_place(dst, dst_ty, out);
                            }
                        }
                    }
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
                if self.val_to_vreg_hi[rec.a as usize].is_some()
                    || self.val_to_vreg_hi[rec.b as usize].is_some()
                {
                    let t_hi = self.vreg_hi_or_zero(ValueId(rec.a), out);
                    let e_hi = self.vreg_hi_or_zero(ValueId(rec.b), out);
                    let d_hi = self.val_to_vreg_hi[v.index()].unwrap_or_else(|| {
                        let h = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(h);
                        h
                    });
                    out.push(MInst::CmpRI {
                        lhs: Reg::Virt(c),
                        imm: 0,
                        is_32: is_32_cmp,
                    });
                    out.push(MInst::CMov {
                        dst: Reg::Virt(d_hi),
                        cc: CondCode::Ne,
                        src: Reg::Virt(t_hi),
                        fallback: Reg::Virt(e_hi),
                        is_32: false,
                    });
                }
            }
            Opcode::CheckedBinOp => {
                self.lower_checked_binop(v, out);
            }
            Opcode::IntIntrinsic => {
                self.lower_int_intrinsic(v, out);
            }
            Opcode::CopyBytes => {
                self.lower_copy_bytes(v, out);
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
                } else if stride.is_power_of_two() && stride > 8 {
                    let scaled = self.alloc_vreg();
                    out.push(MInst::AluRI {
                        op: AluOp::Shl,
                        dst: Reg::Virt(scaled),
                        lhs: Reg::Virt(idx),
                        imm: stride.trailing_zeros() as i32,
                        is_32: false,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::Add,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(base),
                        rhs: Reg::Virt(scaled),
                        is_32: false,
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
                if sa_size == 0 {
                    self.remat_consts.insert(dst, 0);
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(dst),
                        imm: 0,
                    });
                } else if sa_size == 16
                    && let Some(prx) = self.pinned_xmm_slot_reg(ValueId(rec.a), rec.aux)
                {
                    self.alias_xmm(v, prx);
                    if !self.xmm_only_vals.contains(&v) {
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: prx,
                            is_f32: false,
                        });
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        out.push(MInst::MovHiFromXmm {
                            dst: Reg::Virt(hi),
                            xmm: prx,
                        });
                    }
                } else if sa_size == 16
                    && self.xmm_only_vals.contains(&v)
                    && !self.ptr_is_narrow_written_slot(ValueId(rec.a))
                {
                    if let Some(rx) = self.alloc_xmm_reg(0, 0) {
                        out.push(MInst::LoadXmm128 { xmm: rx, mem });
                        self.bind_xmm(v, rx);
                    } else {
                        out.push(MInst::Load {
                            dst: Reg::Virt(dst),
                            mem,
                            bytes: 8,
                        });
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        let mut mem_hi = mem;
                        mem_hi.disp = mem.disp.wrapping_add(8);
                        self.emit_load_exact(Reg::Virt(hi), mem_hi, 8, out);
                    }
                } else if sa_size > 8 && sa_size <= 16 {
                    // 2-word load (`&[T]`, `&str`, 16B enum/struct/tuple): load lo @ +0 and hi @ +8!
                    out.push(MInst::Load {
                        dst: Reg::Virt(dst),
                        mem,
                        bytes: 8,
                    });
                    let hi = self.alloc_vreg();
                    self.val_to_vreg_hi[v.index()] = Some(hi);
                    let mut mem_hi = mem;
                    mem_hi.disp = mem.disp.wrapping_add(8);
                    self.emit_load_exact(Reg::Virt(hi), mem_hi, sa_size - 8, out);
                } else if let Some((bits, signed)) = self.func.scalar_int_info(ty) {
                    let bytes = (bits.div_ceil(8)).clamp(1, 8);
                    out.push(MInst::Load {
                        dst: Reg::Virt(dst),
                        mem,
                        bytes,
                    });
                    if signed && bits < 64 {
                        let shift = (64 - bits) as i32;
                        out.push(MInst::AluRI {
                            op: AluOp::Shl,
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(dst),
                            imm: shift,
                            is_32: false,
                        });
                        out.push(MInst::AluRI {
                            op: AluOp::Sar,
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(dst),
                            imm: shift,
                            is_32: false,
                        });
                    }
                } else {
                    self.emit_load_exact(Reg::Virt(dst), mem, sa_size.min(8), out);
                }
            }
            Opcode::Store => {
                let mem = self.select_mem_op(ValueId(rec.a), rec.aux as i32);
                let val_id = ValueId(rec.b);
                let val_ty = self.func.ty(val_id);
                let sa_size = self.func.types.size_align(val_ty).map_or(8, |sa| sa.size);
                if sa_size == 0 {
                    return;
                }
                if sa_size == 16
                    && let Some(prx) = self.pinned_xmm_slot_reg(ValueId(rec.a), rec.aux)
                {
                    if let Some(&vrx) = self.val_to_xmm.get(&val_id) {
                        if vrx != prx {
                            out.push(MInst::MovXmm { dst: prx, src: vrx });
                        }
                    } else {
                        let lo = self.vreg_of(val_id);
                        let hi = self.vreg_hi_or_zero(val_id, out);
                        out.push(MInst::MovToXmm {
                            xmm: prx,
                            src: Reg::Virt(lo),
                            is_f32: false,
                        });
                        out.push(MInst::MovHiToXmm {
                            xmm: prx,
                            src: Reg::Virt(hi),
                        });
                    }
                    return;
                }
                if sa_size == 16
                    && let Some(&rx) = self.val_to_xmm.get(&val_id)
                {
                    out.push(MInst::StoreXmm128 { mem, xmm: rx });
                    return;
                }
                if sa_size > 8 && sa_size <= 16 {
                    let lo = self.vreg_of(val_id);
                    let hi = self.vreg_hi_or_zero(val_id, out);
                    out.push(MInst::Store {
                        mem,
                        src: Reg::Virt(lo),
                        bytes: 8,
                    });
                    let mut mem_hi = mem;
                    mem_hi.disp = mem.disp.wrapping_add(8);
                    self.emit_store_exact(mem_hi, Reg::Virt(hi), sa_size - 8, out);
                } else if let Some((bits, _)) = self.func.scalar_int_info(val_ty) {
                    let bytes = (bits.div_ceil(8)).clamp(1, 8);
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
                } else {
                    let sz = sa_size.min(8);
                    if matches!(sz, 1 | 2 | 4 | 8)
                        && let Some(imm) = self.const_i32(val_id)
                    {
                        out.push(MInst::StoreImm {
                            mem,
                            imm,
                            bytes: sz as u8,
                        });
                    } else {
                        let val = self.vreg_of(val_id);
                        self.emit_store_exact(mem, Reg::Virt(val), sz, out);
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
                let dst_is_pair = self
                    .func
                    .types
                    .size_align(self.func.ty(v))
                    .is_some_and(|sa| sa.size > 8 && sa.size <= 16);
                let chosen = if rec.aux == 1 {
                    self.vreg_hi_or_zero(src_id, out)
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
                if rec.aux == 0
                    && dst_is_pair
                    && let Some(s_hi) = self.val_to_vreg_hi[src_id.index()]
                {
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
            Opcode::FloatIntrinsic => {
                let fop = decode_float_intrinsic(rec.aux);
                let ops = self.func.extra_slice(rec.a, rec.b).to_vec();
                let dst = self.vreg_of(v);
                let op0_ty = ops
                    .first()
                    .map(|&raw| self.func.ty(ValueId(raw)))
                    .unwrap_or_else(|| self.func.ty(v));
                let is_f32 = self
                    .float_bits_of_ty(op0_ty)
                    .or_else(|| self.float_bits_of_ty(self.func.ty(v)))
                    .unwrap_or(false);
                match fop {
                    FloatIntrinsic::Abs => {
                        let a = self.vreg_of(ValueId(ops[0]));
                        if is_f32 {
                            out.push(MInst::AluRI {
                                op: AluOp::And,
                                dst: Reg::Virt(dst),
                                lhs: Reg::Virt(a),
                                imm: 0x7fff_ffff,
                                is_32: true,
                            });
                        } else {
                            let tmp = self.alloc_vreg();
                            out.push(MInst::AluRI {
                                op: AluOp::Shl,
                                dst: Reg::Virt(tmp),
                                lhs: Reg::Virt(a),
                                imm: 1,
                                is_32: false,
                            });
                            out.push(MInst::AluRI {
                                op: AluOp::Shr,
                                dst: Reg::Virt(dst),
                                lhs: Reg::Virt(tmp),
                                imm: 1,
                                is_32: false,
                            });
                        }
                    }
                    FloatIntrinsic::CopySign => {
                        let a = self.vreg_of(ValueId(ops[0]));
                        let b = self.vreg_of(ValueId(ops[1]));
                        let sign_mask = if is_f32 {
                            0x8000_0000u64 as i64
                        } else {
                            0x8000_0000_0000_0000u64 as i64
                        };
                        let mag_mask = !sign_mask;
                        let sm_v = self.alloc_vreg();
                        self.remat_consts.insert(sm_v, sign_mask);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(sm_v),
                            imm: sign_mask,
                        });
                        let mm_v = self.alloc_vreg();
                        self.remat_consts.insert(mm_v, mag_mask);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(mm_v),
                            imm: mag_mask,
                        });
                        let mag = self.alloc_vreg();
                        let sgn = self.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::And,
                            dst: Reg::Virt(mag),
                            lhs: Reg::Virt(a),
                            rhs: Reg::Virt(mm_v),
                            is_32: is_f32,
                        });
                        out.push(MInst::AluRR {
                            op: AluOp::And,
                            dst: Reg::Virt(sgn),
                            lhs: Reg::Virt(b),
                            rhs: Reg::Virt(sm_v),
                            is_32: is_f32,
                        });
                        out.push(MInst::AluRR {
                            op: AluOp::Or,
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(mag),
                            rhs: Reg::Virt(sgn),
                            is_32: is_f32,
                        });
                    }
                    FloatIntrinsic::FloatToIntUnchecked => {
                        let a = self.vreg_of(ValueId(ops[0]));
                        let (dst_bits, dst_signed) = self
                            .func
                            .scalar_int_info(self.func.ty(v))
                            .unwrap_or((64, true));
                        out.push(MInst::FloatCastXmm {
                            kind: CastKind::FloatToInt,
                            src_bits: if is_f32 { 32 } else { 64 },
                            src_signed: true,
                            dst_bits,
                            dst_signed,
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(a),
                        });
                    }
                    FloatIntrinsic::Sqrt
                    | FloatIntrinsic::MinNum
                    | FloatIntrinsic::MaxNum
                    | FloatIntrinsic::Minimum
                    | FloatIntrinsic::Maximum => {
                        let a = self.vreg_of(ValueId(ops[0]));
                        out.push(MInst::MovToXmm {
                            xmm: 0,
                            src: Reg::Virt(a),
                            is_f32,
                        });
                        if ops.len() >= 2 {
                            let b = self.vreg_of(ValueId(ops[1]));
                            out.push(MInst::MovToXmm {
                                xmm: 1,
                                src: Reg::Virt(b),
                                is_f32,
                            });
                        }
                        out.push(MInst::FloatUnaryXmm { op: fop, is_f32 });
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: 0,
                            is_f32,
                        });
                    }
                    FloatIntrinsic::Floor
                    | FloatIntrinsic::Ceil
                    | FloatIntrinsic::Trunc
                    | FloatIntrinsic::Round
                    | FloatIntrinsic::RoundTiesEven
                    | FloatIntrinsic::Fma => {
                        self.has_calls = true;
                        for (idx, &raw) in ops.iter().enumerate() {
                            let av = self.vreg_of(ValueId(raw));
                            out.push(MInst::MovToXmm {
                                xmm: idx as u8,
                                src: Reg::Virt(av),
                                is_f32,
                            });
                        }
                        let sym = match (fop, is_f32) {
                            (FloatIntrinsic::Floor, true) => "floorf",
                            (FloatIntrinsic::Floor, false) => "floor",
                            (FloatIntrinsic::Ceil, true) => "ceilf",
                            (FloatIntrinsic::Ceil, false) => "ceil",
                            (FloatIntrinsic::Trunc, true) => "truncf",
                            (FloatIntrinsic::Trunc, false) => "trunc",
                            (FloatIntrinsic::Round, true) => "roundf",
                            (FloatIntrinsic::Round, false) => "round",
                            (FloatIntrinsic::RoundTiesEven, true) => "rintf",
                            (FloatIntrinsic::RoundTiesEven, false) => "rint",
                            (FloatIntrinsic::Fma, true) => "fmaf",
                            _ => "fma",
                        };
                        out.push(MInst::CallDirect {
                            symbol: sym.to_owned(),
                            args: Vec::new(),
                            ret: None,
                            ret2: None,
                        });
                        self.invalidate_xmm_cache();
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: 0,
                            is_f32,
                        });
                    }
                }
            }
            Opcode::SimdWide => {
                self.lower_simd_wide(v, out);
            }
            Opcode::Simd128 => {
                let sop = decode_simd128(rec.aux);
                let ops = self.func.extra_slice(rec.a, rec.b).to_vec();
                let need_hi = !sop.is_bitmask();
                let xmm_only = self.xmm_only_vals.contains(&v);
                let a_id = ValueId(ops[0]);
                let b_id_opt = ops.get(1).map(|&r| ValueId(r));
                let any_in_xmm = self.val_to_xmm.contains_key(&a_id)
                    || b_id_opt.is_some_and(|b| self.val_to_xmm.contains_key(&b));
                let use_gpr_fast = !xmm_only
                    && !any_in_xmm
                    && matches!(
                        sop,
                        Simd128Op::BitAnd
                            | Simd128Op::BitOr
                            | Simd128Op::BitXor
                            | Simd128Op::Add64
                            | Simd128Op::Sub64
                            | Simd128Op::Splat64
                    );
                let get_hi = |this: &mut Self, val: ValueId, out: &mut Vec<MInst>| -> VReg {
                    if let Some(hi) = this.val_to_vreg_hi[val.index()] {
                        hi
                    } else {
                        let z = this.alloc_vreg();
                        this.remat_consts.insert(z, 0);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(z),
                            imm: 0,
                        });
                        z
                    }
                };
                if use_gpr_fast {
                    let dst_lo = self.vreg_of(v);
                    let dst_hi = if let Some(existing) = self.val_to_vreg_hi[v.index()] {
                        existing
                    } else {
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        hi
                    };
                    if sop == Simd128Op::Splat64 {
                        let a_lo = self.vreg_of(a_id);
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst_lo),
                            src: Reg::Virt(a_lo),
                        });
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst_hi),
                            src: Reg::Virt(a_lo),
                        });
                    } else {
                        let alu = match sop {
                            Simd128Op::BitAnd => AluOp::And,
                            Simd128Op::BitOr => AluOp::Or,
                            Simd128Op::BitXor => AluOp::Xor,
                            Simd128Op::Add64 => AluOp::Add,
                            _ => AluOp::Sub,
                        };
                        let a_lo = self.vreg_of(a_id);
                        let a_hi = get_hi(self, a_id, out);
                        let b_id = b_id_opt.unwrap();
                        let b_lo = self.vreg_of(b_id);
                        let b_hi = get_hi(self, b_id, out);
                        out.push(MInst::AluRR {
                            op: alu,
                            dst: Reg::Virt(dst_lo),
                            lhs: Reg::Virt(a_lo),
                            rhs: Reg::Virt(b_lo),
                            is_32: false,
                        });
                        out.push(MInst::AluRR {
                            op: alu,
                            dst: Reg::Virt(dst_hi),
                            lhs: Reg::Virt(a_hi),
                            rhs: Reg::Virt(b_hi),
                            is_32: false,
                        });
                    }
                } else if sop.splat_bits().is_some() && self.const_i32(a_id) == Some(0) {
                    // Zero-vector splat fast path: single 3B `pxor xmm, xmm` (0 latency, dependency break!).
                    let dst_x = self.alloc_xmm_reg(0, 0).unwrap_or(0);
                    out.push(MInst::Simd128Xmm {
                        op: Simd128Op::BitXor,
                        dst: dst_x,
                        rhs: dst_x,
                        bitmask_dst: None,
                    });
                    if dst_x >= 3 {
                        self.bind_xmm(v, dst_x);
                    }
                    if !xmm_only || dst_x < 3 {
                        let dst_lo = self.vreg_of(v);
                        let dst_hi = if let Some(existing) = self.val_to_vreg_hi[v.index()] {
                            existing
                        } else {
                            let hi = self.alloc_vreg();
                            self.val_to_vreg_hi[v.index()] = Some(hi);
                            hi
                        };
                        self.remat_consts.insert(dst_lo, 0);
                        self.remat_consts.insert(dst_hi, 0);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(dst_lo),
                            imm: 0,
                        });
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(dst_hi),
                            imm: 0,
                        });
                    }
                } else {
                    let a_x = if sop.splat_bits().is_none()
                        && let Some(&rx) = self.val_to_xmm.get(&a_id)
                    {
                        rx
                    } else {
                        let a_lo = self.vreg_of(a_id);
                        out.push(MInst::MovToXmm {
                            xmm: 0,
                            src: Reg::Virt(a_lo),
                            is_f32: false,
                        });
                        if sop.splat_bits().is_none() {
                            let a_hi = get_hi(self, a_id, out);
                            out.push(MInst::MovHiToXmm {
                                xmm: 0,
                                src: Reg::Virt(a_hi),
                            });
                        }
                        0
                    };
                    let b_x = if let Some(b_id) = b_id_opt {
                        if sop.is_shift_i32() {
                            let b_lo = self.vreg_of(b_id);
                            out.push(MInst::MovToXmm {
                                xmm: 1,
                                src: Reg::Virt(b_lo),
                                is_f32: true,
                            });
                            1
                        } else if let Some(&rx) = self.val_to_xmm.get(&b_id) {
                            rx
                        } else {
                            let b_lo = self.vreg_of(b_id);
                            out.push(MInst::MovToXmm {
                                xmm: 1,
                                src: Reg::Virt(b_lo),
                                is_f32: false,
                            });
                            let b_hi = get_hi(self, b_id, out);
                            out.push(MInst::MovHiToXmm {
                                xmm: 1,
                                src: Reg::Virt(b_hi),
                            });
                            1
                        }
                    } else {
                        0
                    };
                    if sop.is_bitmask() {
                        let dst_lo = self.vreg_of(v);
                        out.push(MInst::Simd128Xmm {
                            op: sop,
                            dst: a_x,
                            rhs: 0,
                            bitmask_dst: Some(Reg::Virt(dst_lo)),
                        });
                    } else {
                        let is_comm = matches!(
                            sop,
                            Simd128Op::BitAnd
                                | Simd128Op::BitOr
                                | Simd128Op::BitXor
                                | Simd128Op::Add8
                                | Simd128Op::Add16
                                | Simd128Op::Add32
                                | Simd128Op::Add64
                                | Simd128Op::CmpEq8
                                | Simd128Op::CmpEq16
                                | Simd128Op::CmpEq32
                                | Simd128Op::CmpEq64
                                | Simd128Op::MinU8
                                | Simd128Op::MaxU8
                                | Simd128Op::MinS8
                                | Simd128Op::MaxS8
                        );
                        let (mut lhs_x, mut rhs_x) = (a_x, b_x);
                        let dst_x = if self.can_reuse_xmm_in_place(a_id, lhs_x, rhs_x) {
                            lhs_x
                        } else if is_comm
                            && let Some(b_id) = b_id_opt
                            && self.can_reuse_xmm_in_place(b_id, rhs_x, lhs_x)
                        {
                            std::mem::swap(&mut lhs_x, &mut rhs_x);
                            lhs_x
                        } else if let Some(rx) = self.alloc_xmm_reg(lhs_x, rhs_x) {
                            rx
                        } else {
                            0
                        };
                        if dst_x != lhs_x {
                            out.push(MInst::MovXmm {
                                dst: dst_x,
                                src: lhs_x,
                            });
                        }
                        out.push(MInst::Simd128Xmm {
                            op: sop,
                            dst: dst_x,
                            rhs: rhs_x,
                            bitmask_dst: None,
                        });
                        if dst_x >= 3 {
                            self.bind_xmm(v, dst_x);
                        }
                        if !xmm_only || dst_x < 3 {
                            let dst_lo = self.vreg_of(v);
                            let dst_hi = if need_hi {
                                if let Some(existing) = self.val_to_vreg_hi[v.index()] {
                                    Some(existing)
                                } else {
                                    let hi = self.alloc_vreg();
                                    self.val_to_vreg_hi[v.index()] = Some(hi);
                                    Some(hi)
                                }
                            } else {
                                None
                            };
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(dst_lo),
                                xmm: dst_x,
                                is_f32: false,
                            });
                            if let Some(hi) = dst_hi {
                                out.push(MInst::MovHiFromXmm {
                                    dst: Reg::Virt(hi),
                                    xmm: dst_x,
                                });
                            }
                        }
                    }
                }
            }
            Opcode::Call => {
                let callee = self.func.callees[rec.aux as usize].clone();
                let raw_args = self.func.extra_slice(rec.a, rec.b).to_vec();
                match callee.atomic_kind {
                    Some(crate::ir::AtomicCallKind::Fence) => {
                        out.push(MInst::MFence);
                        return;
                    }
                    Some(crate::ir::AtomicCallKind::Load { bytes, signed })
                        if raw_args.len() == 1 =>
                    {
                        // Native x86-64 TSO atomic load lowering: `MInst::AtomicLoad` emits
                        // an aligned `mov` load while acting as a hard memory barrier in
                        // post-RA peepholes (never forwarded, cached, or merged).
                        let dst = self.vreg_of(v);
                        let mem = self.select_mem_op(ValueId(raw_args[0]), 0);
                        out.push(MInst::AtomicLoad {
                            dst: Reg::Virt(dst),
                            mem,
                            bytes,
                        });
                        if signed && bytes < 8 {
                            self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                        }
                        return;
                    }
                    Some(crate::ir::AtomicCallKind::Store { bytes, seq_cst })
                        if raw_args.len() == 2 =>
                    {
                        // Native x86-64 TSO atomic store lowering: Relaxed/Release emit a
                        // single aligned `mov` store (TSO guarantees release ordering);
                        // SeqCst appends `mfence`. Acts as a hard compiler memory barrier.
                        let mem = self.select_mem_op(ValueId(raw_args[0]), 0);
                        let src = self.vreg_of(ValueId(raw_args[1]));
                        out.push(MInst::AtomicStore {
                            mem,
                            src: Reg::Virt(src),
                            bytes,
                            seq_cst,
                        });
                        return;
                    }
                    _ => {}
                }
                self.has_calls = true;
                self.invalidate_xmm_cache();
                let args = self.expand_call_args_abi(&raw_args, Some(&callee.abi), out);
                let dst = self.vreg_of(v);
                match callee.abi.ret {
                    PassMode::Vector { bytes: 16 } => {
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        out.push(MInst::CallDirect {
                            symbol: callee.symbol,
                            args,
                            ret: None,
                            ret2: None,
                        });
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: 0,
                            is_f32: false,
                        });
                        out.push(MInst::MovHiFromXmm {
                            dst: Reg::Virt(hi),
                            xmm: 0,
                        });
                    }
                    PassMode::Cast(cast)
                        if cast.lanes[0].is_some_and(|l| l.is_float)
                            || cast.lanes[1].is_some_and(|l| l.is_float) =>
                    {
                        let hi_vreg = cast.lanes[1].map(|_| {
                            let hi = self.alloc_vreg();
                            self.val_to_vreg_hi[v.index()] = Some(hi);
                            hi
                        });
                        let mut gpr_ret = None;
                        let mut gpr_ret2 = None;
                        if let Some(l0) = cast.lanes[0]
                            && !l0.is_float
                        {
                            self.reg_hints.insert(dst, PReg::Rax);
                            gpr_ret = Some(Reg::Virt(dst));
                        }
                        if let Some(l1) = cast.lanes[1]
                            && !l1.is_float
                            && let Some(hi) = hi_vreg
                        {
                            if gpr_ret.is_none() {
                                self.reg_hints.insert(hi, PReg::Rax);
                                gpr_ret = Some(Reg::Virt(hi));
                            } else {
                                self.reg_hints.insert(hi, PReg::Rdx);
                                gpr_ret2 = Some(Reg::Virt(hi));
                            }
                        }
                        out.push(MInst::CallDirect {
                            symbol: callee.symbol,
                            args,
                            ret: gpr_ret,
                            ret2: gpr_ret2,
                        });
                        let mut xmm_r = 0u8;
                        if let Some(l0) = cast.lanes[0]
                            && l0.is_float
                        {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(dst),
                                xmm: xmm_r,
                                is_f32: l0.bytes <= 4,
                            });
                            xmm_r += 1;
                        }
                        if let Some(l1) = cast.lanes[1]
                            && l1.is_float
                            && let Some(hi) = hi_vreg
                        {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(hi),
                                xmm: xmm_r,
                                is_f32: l1.bytes <= 4,
                            });
                        }
                    }
                    PassMode::DirectScalar(ScalarAbi {
                        is_float: true,
                        bits,
                        ..
                    }) => {
                        out.push(MInst::CallDirect {
                            symbol: callee.symbol,
                            args,
                            ret: None,
                            ret2: None,
                        });
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: 0,
                            is_f32: bits == 32,
                        });
                    }
                    PassMode::ScalarPair(p) if p[0].is_float || p[1].is_float => {
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        let mut gpr_ret = None;
                        let mut gpr_ret2 = None;
                        if !p[0].is_float {
                            self.reg_hints.insert(dst, PReg::Rax);
                            gpr_ret = Some(Reg::Virt(dst));
                        }
                        if !p[1].is_float {
                            if gpr_ret.is_none() {
                                self.reg_hints.insert(hi, PReg::Rax);
                                gpr_ret = Some(Reg::Virt(hi));
                            } else {
                                self.reg_hints.insert(hi, PReg::Rdx);
                                gpr_ret2 = Some(Reg::Virt(hi));
                            }
                        }
                        out.push(MInst::CallDirect {
                            symbol: callee.symbol,
                            args,
                            ret: gpr_ret,
                            ret2: gpr_ret2,
                        });
                        let mut xmm_r = 0u8;
                        if p[0].is_float {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(dst),
                                xmm: xmm_r,
                                is_f32: p[0].bits == 32,
                            });
                            xmm_r += 1;
                        }
                        if p[1].is_float {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(hi),
                                xmm: xmm_r,
                                is_f32: p[1].bits == 32,
                            });
                        }
                        let pair_tys = self.func.types.abi_pair(self.func.ty(v));
                        if !p[0].is_float {
                            self.emit_canonicalize_scalar_abi_in_place(
                                dst,
                                p[0],
                                pair_tys.map(|pt| pt[0].ty),
                                out,
                            );
                        }
                        if !p[1].is_float {
                            self.emit_canonicalize_scalar_abi_in_place(
                                hi,
                                p[1],
                                pair_tys.map(|pt| pt[1].ty),
                                out,
                            );
                        }
                    }
                    _ => {
                        self.reg_hints.insert(dst, PReg::Rax);
                        let is_pair_ret = matches!(
                            callee.abi.ret,
                            PassMode::Pair | PassMode::ScalarPair(_)
                        ) || matches!(callee.abi.ret, PassMode::Cast(c) if c.lanes[1].is_some())
                            || matches!(callee.calling_conv, CallingConv::DualChannelResult { .. })
                            || self
                                .func
                                .types
                                .size_align(self.func.ty(v))
                                .is_some_and(|sa| sa.size > 8 && sa.size <= 16);
                        let hi_opt = if is_pair_ret {
                            let hi = self.alloc_vreg();
                            self.val_to_vreg_hi[v.index()] = Some(hi);
                            self.reg_hints.insert(hi, PReg::Rdx);
                            Some(hi)
                        } else {
                            None
                        };
                        out.push(MInst::CallDirect {
                            symbol: callee.symbol,
                            args,
                            ret: Some(Reg::Virt(dst)),
                            ret2: hi_opt.map(Reg::Virt),
                        });
                        match callee.abi.ret {
                            PassMode::ScalarPair(p) => {
                                let pair_tys =
                                    self.func.types.abi_pair(self.func.ty(v));
                                self.emit_canonicalize_scalar_abi_in_place(
                                    dst,
                                    p[0],
                                    pair_tys.map(|pt| pt[0].ty),
                                    out,
                                );
                                if let Some(hi) = hi_opt {
                                    self.emit_canonicalize_scalar_abi_in_place(
                                        hi,
                                        p[1],
                                        pair_tys.map(|pt| pt[1].ty),
                                        out,
                                    );
                                }
                            }
                            PassMode::DirectScalar(s) if !s.is_float && s.bits < 64 => {
                                self.emit_canonicalize_scalar_abi_in_place(
                                    dst,
                                    s,
                                    Some(self.func.ty(v)),
                                    out,
                                );
                            }
                            _ if !is_pair_ret => {
                                self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                            }
                            _ => {}
                        }
                    }
                }
            }
            Opcode::CallIndirect => {
                self.has_calls = true;
                self.invalidate_xmm_cache();
                let slice = self.func.extra_slice(rec.a, rec.b).to_vec();
                let abi = self.func.indirect_abis.get(rec.aux as usize).cloned();
                let target = Reg::Virt(self.vreg_of(ValueId(slice[0])));
                let args = self.expand_call_args_abi(&slice[1..], abi.as_ref(), out);
                let dst = self.vreg_of(v);
                let ret_mode = abi.as_ref().map(|a| a.ret).unwrap_or(PassMode::Direct);
                match ret_mode {
                    PassMode::Vector { bytes: 16 } => {
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        out.push(MInst::CallIndirect {
                            target,
                            args,
                            ret: None,
                            ret2: None,
                        });
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: 0,
                            is_f32: false,
                        });
                        out.push(MInst::MovHiFromXmm {
                            dst: Reg::Virt(hi),
                            xmm: 0,
                        });
                    }
                    PassMode::DirectScalar(ScalarAbi {
                        is_float: true,
                        bits,
                        ..
                    }) => {
                        out.push(MInst::CallIndirect {
                            target,
                            args,
                            ret: None,
                            ret2: None,
                        });
                        out.push(MInst::MovFromXmm {
                            dst: Reg::Virt(dst),
                            xmm: 0,
                            is_f32: bits == 32,
                        });
                    }
                    PassMode::ScalarPair(p) if p[0].is_float || p[1].is_float => {
                        let hi = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                        let mut gpr_ret = None;
                        let mut gpr_ret2 = None;
                        if !p[0].is_float {
                            self.reg_hints.insert(dst, PReg::Rax);
                            gpr_ret = Some(Reg::Virt(dst));
                        }
                        if !p[1].is_float {
                            if gpr_ret.is_none() {
                                self.reg_hints.insert(hi, PReg::Rax);
                                gpr_ret = Some(Reg::Virt(hi));
                            } else {
                                self.reg_hints.insert(hi, PReg::Rdx);
                                gpr_ret2 = Some(Reg::Virt(hi));
                            }
                        }
                        out.push(MInst::CallIndirect {
                            target,
                            args,
                            ret: gpr_ret,
                            ret2: gpr_ret2,
                        });
                        let mut xmm_r = 0u8;
                        if p[0].is_float {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(dst),
                                xmm: xmm_r,
                                is_f32: p[0].bits == 32,
                            });
                            xmm_r += 1;
                        }
                        if p[1].is_float {
                            out.push(MInst::MovFromXmm {
                                dst: Reg::Virt(hi),
                                xmm: xmm_r,
                                is_f32: p[1].bits == 32,
                            });
                        }
                        let pair_tys = self.func.types.abi_pair(self.func.ty(v));
                        if !p[0].is_float {
                            self.emit_canonicalize_scalar_abi_in_place(
                                dst,
                                p[0],
                                pair_tys.map(|pt| pt[0].ty),
                                out,
                            );
                        }
                        if !p[1].is_float {
                            self.emit_canonicalize_scalar_abi_in_place(
                                hi,
                                p[1],
                                pair_tys.map(|pt| pt[1].ty),
                                out,
                            );
                        }
                    }
                    _ => {
                        self.reg_hints.insert(dst, PReg::Rax);
                        let is_pair_ret = matches!(ret_mode, PassMode::Pair | PassMode::ScalarPair(_))
                            || matches!(ret_mode, PassMode::Cast(c) if c.lanes[1].is_some())
                            || self
                                .func
                                .types
                                .size_align(self.func.ty(v))
                                .is_some_and(|sa| sa.size > 8 && sa.size <= 16);
                        let hi_opt = if is_pair_ret {
                            let hi = self.alloc_vreg();
                            self.val_to_vreg_hi[v.index()] = Some(hi);
                            self.reg_hints.insert(hi, PReg::Rdx);
                            Some(hi)
                        } else {
                            None
                        };
                        out.push(MInst::CallIndirect {
                            target,
                            args,
                            ret: Some(Reg::Virt(dst)),
                            ret2: hi_opt.map(Reg::Virt),
                        });
                        match ret_mode {
                            PassMode::ScalarPair(p) => {
                                let pair_tys =
                                    self.func.types.abi_pair(self.func.ty(v));
                                self.emit_canonicalize_scalar_abi_in_place(
                                    dst,
                                    p[0],
                                    pair_tys.map(|pt| pt[0].ty),
                                    out,
                                );
                                if let Some(hi) = hi_opt {
                                    self.emit_canonicalize_scalar_abi_in_place(
                                        hi,
                                        p[1],
                                        pair_tys.map(|pt| pt[1].ty),
                                        out,
                                    );
                                }
                            }
                            PassMode::DirectScalar(s) if !s.is_float && s.bits < 64 => {
                                self.emit_canonicalize_scalar_abi_in_place(
                                    dst,
                                    s,
                                    Some(self.func.ty(v)),
                                    out,
                                );
                            }
                            _ if !is_pair_ret => {
                                self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out);
                            }
                            _ => {}
                        }
                    }
                }
            }
            Opcode::MakeAggregate => {
                let slice = self.func.extra_slice(rec.a, rec.b).to_vec();
                let non_zst: Vec<ValueId> = slice
                    .iter()
                    .copied()
                    .map(ValueId)
                    .filter(|&fv| {
                        self.func
                            .types
                            .size_align(self.func.ty(fv))
                            .is_none_or(|sa| sa.size > 0)
                    })
                    .collect();
                if non_zst.len() == 1 {
                    let f0 = non_zst[0];
                    if let Some(&rx) = self.val_to_xmm.get(&f0) {
                        self.alias_xmm(v, rx);
                    }
                    let lo = self.vreg_of(f0);
                    self.val_to_vreg[v.index()] = Some(lo);
                    if let Some(hi) = self.val_to_vreg_hi[f0.index()] {
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                    }
                } else {
                    if let Some(&f0) = non_zst.first() {
                        let lo = self.vreg_of(f0);
                        self.val_to_vreg[v.index()] = Some(lo);
                    }
                    if let Some(&f1) = non_zst.get(1) {
                        let hi = self.vreg_of(f1);
                        self.val_to_vreg_hi[v.index()] = Some(hi);
                    }
                }
            }
            Opcode::HeapAlloc => {
                self.has_calls = true;
                self.invalidate_xmm_cache();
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
                self.invalidate_xmm_cache();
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

    fn lower_copy_bytes(&mut self, v: ValueId, out: &mut Vec<MInst>) {
        let rec = self.func.inst(v);
        let slice = self.func.extra_slice(rec.a, rec.b);
        if slice.len() < 3 {
            return;
        }
        let dst_id = ValueId(slice[0]);
        let src_id = ValueId(slice[1]);
        let cnt_id = ValueId(slice[2]);
        let elem_sz = rec.aux as u64;
        if elem_sz == 0 {
            return;
        }
        let dst = self.vreg_of(dst_id);
        let src = self.vreg_of(src_id);
        if let Some(cnt_c) = self.const_i32(cnt_id)
            && cnt_c >= 0
            && let Some(total) = (cnt_c as u64).checked_mul(elem_sz)
        {
            if total == 0 {
                return;
            }
            let inline_limit = if !self.cur_block_is_cold { 64 } else { 32 };
            if total <= inline_limit {
                // Fast native YMM/ZMM vector copy (with zero-memory slot cache hit!) in functions
                // that already enable AVX2/AVX-512!
                if (total == 64 && self.uses_avx512)
                    || (total == 32 && (self.uses_avx2 || self.uses_avx512))
                {
                    self.lower_vec_wide_copy(dst_id, src_id, total == 64, out);
                    return;
                }
                if !self.vec_slots.is_empty() {
                    self.flush_all_vec_slots(out);
                }
                // Inline constant copies up to 64B in hot/normal blocks (covers `Vec`, `String`,
                // `&[T]`, `Result`, `__m256i`, `__m512i` without `call memcpy@plt` overhead and
                // caller-saved register clobbering!). Use 16B XMM `movdqu` for 64B vector copies
                // and non-slot `>= 32B` copies, and 8B GPR for `<= 32B` slot copies (zero STLF).
                let mut off = 0u64;
                let mut rem = total;
                let is_slot_copy = matches!(
                    self.func.inst(src_id).op,
                    Opcode::SlotAddr | Opcode::FieldAddr
                ) || matches!(
                    self.func.inst(dst_id).op,
                    Opcode::SlotAddr | Opcode::FieldAddr
                );
                if (total >= 32 && !is_slot_copy) || total == 64 {
                    while rem >= 16 {
                        out.push(MInst::LoadXmm128 {
                            xmm: 2,
                            mem: self.select_mem_op(src_id, off as i32),
                        });
                        out.push(MInst::StoreXmm128 {
                            mem: self.select_mem_op(dst_id, off as i32),
                            xmm: 2,
                        });
                        off += 16;
                        rem -= 16;
                    }
                }
                while rem > 0 {
                    let chunk = if rem >= 8 {
                        8
                    } else if rem >= 4 {
                        4
                    } else if rem >= 2 {
                        2
                    } else {
                        1
                    };
                    let tmp = self.alloc_vreg();
                    out.push(MInst::Load {
                        dst: Reg::Virt(tmp),
                        mem: self.select_mem_op(src_id, off as i32),
                        bytes: chunk,
                    });
                    out.push(MInst::Store {
                        mem: self.select_mem_op(dst_id, off as i32),
                        src: Reg::Virt(tmp),
                        bytes: chunk,
                    });
                    off += u64::from(chunk);
                    rem -= u64::from(chunk);
                }
                return;
            }
        }
        self.flush_all_vec_slots(out);
        self.invalidate_xmm_cache();
        let cnt = self.vreg_of(cnt_id);
        let total_v = if elem_sz == 1 {
            cnt
        } else {
            let tv = self.alloc_vreg();
            out.push(MInst::AluRI {
                op: AluOp::Imul,
                dst: Reg::Virt(tv),
                lhs: Reg::Virt(cnt),
                imm: elem_sz as i32,
                is_32: false,
            });
            tv
        };
        self.has_calls = true;
        out.push(MInst::CallDirect {
            symbol: "memcpy".to_owned(),
            args: vec![Reg::Virt(dst), Reg::Virt(src), Reg::Virt(total_v)],
            ret: None,
            ret2: None,
        });
    }

    fn lower_binop_128(
        &mut self,
        v: ValueId,
        op: BinaryOp,
        signed: bool,
        lhs_id: ValueId,
        rhs_id: ValueId,
        out: &mut Vec<MInst>,
    ) {
        let dst = self.vreg_of(v);
        let a_lo = self.vreg_of(lhs_id);
        let a_hi = self.vreg_hi_or_zero(lhs_id, out);
        let b_lo = self.vreg_of(rhs_id);

        if matches!(
            op,
            BinaryOp::Eq
                | BinaryOp::Ne
                | BinaryOp::Lt
                | BinaryOp::Le
                | BinaryOp::Gt
                | BinaryOp::Ge
                | BinaryOp::Cmp
        ) {
            let b_hi = self.vreg_hi_or_zero(rhs_id, out);
            match op {
                BinaryOp::Eq | BinaryOp::Ne => {
                    let x0 = self.alloc_vreg();
                    let x1 = self.alloc_vreg();
                    let orv = self.alloc_vreg();
                    out.push(MInst::AluRR {
                        op: AluOp::Xor,
                        dst: Reg::Virt(x0),
                        lhs: Reg::Virt(a_lo),
                        rhs: Reg::Virt(b_lo),
                        is_32: false,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::Xor,
                        dst: Reg::Virt(x1),
                        lhs: Reg::Virt(a_hi),
                        rhs: Reg::Virt(b_hi),
                        is_32: false,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::Or,
                        dst: Reg::Virt(orv),
                        lhs: Reg::Virt(x0),
                        rhs: Reg::Virt(x1),
                        is_32: false,
                    });
                    out.push(MInst::CmpRI {
                        lhs: Reg::Virt(orv),
                        imm: 0,
                        is_32: false,
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(dst),
                        cc: if op == BinaryOp::Eq {
                            CondCode::E
                        } else {
                            CondCode::Ne
                        },
                    });
                }
                BinaryOp::Cmp => {
                    let hi_gt = self.alloc_vreg();
                    let hi_lt = self.alloc_vreg();
                    let lo_gt = self.alloc_vreg();
                    let lo_lt = self.alloc_vreg();
                    out.push(MInst::CmpRR {
                        lhs: Reg::Virt(a_hi),
                        rhs: Reg::Virt(b_hi),
                        is_32: false,
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(hi_gt),
                        cc: if signed { CondCode::G } else { CondCode::A },
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(hi_lt),
                        cc: if signed { CondCode::L } else { CondCode::B },
                    });
                    let hi_ord = self.alloc_vreg();
                    out.push(MInst::AluRR {
                        op: AluOp::Sub,
                        dst: Reg::Virt(hi_ord),
                        lhs: Reg::Virt(hi_gt),
                        rhs: Reg::Virt(hi_lt),
                        is_32: true,
                    });
                    out.push(MInst::CmpRR {
                        lhs: Reg::Virt(a_lo),
                        rhs: Reg::Virt(b_lo),
                        is_32: false,
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(lo_gt),
                        cc: CondCode::A,
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(lo_lt),
                        cc: CondCode::B,
                    });
                    let lo_ord = self.alloc_vreg();
                    out.push(MInst::AluRR {
                        op: AluOp::Sub,
                        dst: Reg::Virt(lo_ord),
                        lhs: Reg::Virt(lo_gt),
                        rhs: Reg::Virt(lo_lt),
                        is_32: true,
                    });
                    out.push(MInst::CmpRR {
                        lhs: Reg::Virt(a_hi),
                        rhs: Reg::Virt(b_hi),
                        is_32: false,
                    });
                    let sel = self.alloc_vreg();
                    out.push(MInst::CMov {
                        dst: Reg::Virt(sel),
                        cc: CondCode::E,
                        src: Reg::Virt(lo_ord),
                        fallback: Reg::Virt(hi_ord),
                        is_32: true,
                    });
                    out.push(MInst::AluRI {
                        op: AluOp::And,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(sel),
                        imm: 0xff,
                        is_32: true,
                    });
                }
                _ => {
                    let hi_cc = match (op, signed) {
                        (BinaryOp::Lt | BinaryOp::Le, true) => CondCode::L,
                        (BinaryOp::Lt | BinaryOp::Le, false) => CondCode::B,
                        (BinaryOp::Gt | BinaryOp::Ge, true) => CondCode::G,
                        _ => CondCode::A,
                    };
                    let lo_cc = match op {
                        BinaryOp::Lt => CondCode::B,
                        BinaryOp::Le => CondCode::Be,
                        BinaryOp::Gt => CondCode::A,
                        _ => CondCode::Ae,
                    };
                    let hi_res = self.alloc_vreg();
                    out.push(MInst::CmpRR {
                        lhs: Reg::Virt(a_hi),
                        rhs: Reg::Virt(b_hi),
                        is_32: false,
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(hi_res),
                        cc: hi_cc,
                    });
                    let lo_res = self.alloc_vreg();
                    out.push(MInst::CmpRR {
                        lhs: Reg::Virt(a_lo),
                        rhs: Reg::Virt(b_lo),
                        is_32: false,
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(lo_res),
                        cc: lo_cc,
                    });
                    out.push(MInst::CmpRR {
                        lhs: Reg::Virt(a_hi),
                        rhs: Reg::Virt(b_hi),
                        is_32: false,
                    });
                    out.push(MInst::CMov {
                        dst: Reg::Virt(dst),
                        cc: CondCode::E,
                        src: Reg::Virt(lo_res),
                        fallback: Reg::Virt(hi_res),
                        is_32: true,
                    });
                }
            }
            return;
        }

        let dst_hi = self.val_to_vreg_hi[v.index()].unwrap_or_else(|| {
            let h = self.alloc_vreg();
            self.val_to_vreg_hi[v.index()] = Some(h);
            h
        });

        match op {
            BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitOrDisjoint | BinaryOp::BitXor => {
                let b_hi = self.vreg_hi_or_zero(rhs_id, out);
                let alu = match op {
                    BinaryOp::BitAnd => AluOp::And,
                    BinaryOp::BitXor => AluOp::Xor,
                    _ => AluOp::Or,
                };
                out.push(MInst::AluRR {
                    op: alu,
                    dst: Reg::Virt(dst),
                    lhs: Reg::Virt(a_lo),
                    rhs: Reg::Virt(b_lo),
                    is_32: false,
                });
                out.push(MInst::AluRR {
                    op: alu,
                    dst: Reg::Virt(dst_hi),
                    lhs: Reg::Virt(a_hi),
                    rhs: Reg::Virt(b_hi),
                    is_32: false,
                });
            }
            BinaryOp::Add | BinaryOp::AddUnchecked => {
                let a_hi_zero = self.remat_consts.get(&a_hi) == Some(&0);
                let b_hi_opt = self.val_to_vreg_hi[rhs_id.index()];
                let b_hi_zero = b_hi_opt.is_none()
                    || b_hi_opt.is_some_and(|h| self.remat_consts.get(&h) == Some(&0));
                let carry = self.alloc_vreg();
                out.push(MInst::AddCarry {
                    dst_lo: Reg::Virt(dst),
                    carry: Some(Reg::Virt(carry)),
                    lhs: Reg::Virt(a_lo),
                    rhs: Reg::Virt(b_lo),
                });
                if a_hi_zero && b_hi_zero {
                    out.push(MInst::Mov {
                        dst: Reg::Virt(dst_hi),
                        src: Reg::Virt(carry),
                    });
                } else if b_hi_zero {
                    out.push(MInst::AluRR {
                        op: AluOp::Add,
                        dst: Reg::Virt(dst_hi),
                        lhs: Reg::Virt(a_hi),
                        rhs: Reg::Virt(carry),
                        is_32: false,
                    });
                } else if a_hi_zero {
                    let b_hi = b_hi_opt.unwrap();
                    out.push(MInst::AluRR {
                        op: AluOp::Add,
                        dst: Reg::Virt(dst_hi),
                        lhs: Reg::Virt(b_hi),
                        rhs: Reg::Virt(carry),
                        is_32: false,
                    });
                } else {
                    let b_hi = b_hi_opt.unwrap();
                    let sum_hi = self.alloc_vreg();
                    out.push(MInst::AluRR {
                        op: AluOp::Add,
                        dst: Reg::Virt(sum_hi),
                        lhs: Reg::Virt(a_hi),
                        rhs: Reg::Virt(b_hi),
                        is_32: false,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::Add,
                        dst: Reg::Virt(dst_hi),
                        lhs: Reg::Virt(sum_hi),
                        rhs: Reg::Virt(carry),
                        is_32: false,
                    });
                }
            }
            BinaryOp::Sub | BinaryOp::SubUnchecked => {
                let b_hi = self.vreg_hi_or_zero(rhs_id, out);
                let borrow = self.alloc_vreg();
                out.push(MInst::CmpRR {
                    lhs: Reg::Virt(a_lo),
                    rhs: Reg::Virt(b_lo),
                    is_32: false,
                });
                out.push(MInst::SetCc {
                    dst: Reg::Virt(borrow),
                    cc: CondCode::B,
                });
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(dst),
                    lhs: Reg::Virt(a_lo),
                    rhs: Reg::Virt(b_lo),
                    is_32: false,
                });
                let diff_hi = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(diff_hi),
                    lhs: Reg::Virt(a_hi),
                    rhs: Reg::Virt(b_hi),
                    is_32: false,
                });
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(dst_hi),
                    lhs: Reg::Virt(diff_hi),
                    rhs: Reg::Virt(borrow),
                    is_32: false,
                });
            }
            BinaryOp::Mul | BinaryOp::MulUnchecked => {
                let b_hi = self.vreg_hi_or_zero(rhs_id, out);
                let a_hi_zero = self.remat_consts.get(&a_hi) == Some(&0);
                let b_hi_zero = self.remat_consts.get(&b_hi) == Some(&0);
                if a_hi_zero && b_hi_zero {
                    // Exact 64×64→128 widening multiply in ONE hardware `mul` (`rax` + `rdx`)!
                    out.push(MInst::MulWide {
                        dst_lo: Reg::Virt(dst),
                        dst_hi: Reg::Virt(dst_hi),
                        lhs: Reg::Virt(a_lo),
                        rhs: Reg::Virt(b_lo),
                        signed: false,
                    });
                } else {
                    let mut acc = self.alloc_vreg();
                    out.push(MInst::MulWide {
                        dst_lo: Reg::Virt(dst),
                        dst_hi: Reg::Virt(acc),
                        lhs: Reg::Virt(a_lo),
                        rhs: Reg::Virt(b_lo),
                        signed: false,
                    });
                    if !b_hi_zero {
                        let p1 = self.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::Imul,
                            dst: Reg::Virt(p1),
                            lhs: Reg::Virt(a_lo),
                            rhs: Reg::Virt(b_hi),
                            is_32: false,
                        });
                        let next = if a_hi_zero { dst_hi } else { self.alloc_vreg() };
                        out.push(MInst::AluRR {
                            op: AluOp::Add,
                            dst: Reg::Virt(next),
                            lhs: Reg::Virt(acc),
                            rhs: Reg::Virt(p1),
                            is_32: false,
                        });
                        acc = next;
                    }
                    if !a_hi_zero {
                        let p2 = self.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::Imul,
                            dst: Reg::Virt(p2),
                            lhs: Reg::Virt(a_hi),
                            rhs: Reg::Virt(b_lo),
                            is_32: false,
                        });
                        out.push(MInst::AluRR {
                            op: AluOp::Add,
                            dst: Reg::Virt(dst_hi),
                            lhs: Reg::Virt(acc),
                            rhs: Reg::Virt(p2),
                            is_32: false,
                        });
                    }
                }
            }
            BinaryOp::Div | BinaryOp::DivExact | BinaryOp::Rem => {
                let b_hi = self.vreg_hi_or_zero(rhs_id, out);
                self.has_calls = true;
                let sym = match (signed, op == BinaryOp::Rem) {
                    (false, false) => "__udivti3",
                    (false, true) => "__umodti3",
                    (true, false) => "__divti3",
                    (true, true) => "__modti3",
                };
                self.reg_hints.insert(dst, PReg::Rax);
                self.reg_hints.insert(dst_hi, PReg::Rdx);
                out.push(MInst::CallDirect {
                    symbol: sym.to_owned(),
                    args: vec![
                        Reg::Virt(a_lo),
                        Reg::Virt(a_hi),
                        Reg::Virt(b_lo),
                        Reg::Virt(b_hi),
                    ],
                    ret: Some(Reg::Virt(dst)),
                    ret2: Some(Reg::Virt(dst_hi)),
                });
            }
            BinaryOp::Shl | BinaryOp::ShlUnchecked => {
                if let Some(imm) = self.const_i32(rhs_id) {
                    let k = imm & 127;
                    if k == 0 {
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(a_lo),
                        });
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst_hi),
                            src: Reg::Virt(a_hi),
                        });
                    } else if k == 64 {
                        self.remat_consts.insert(dst, 0);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(dst),
                            imm: 0,
                        });
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst_hi),
                            src: Reg::Virt(a_lo),
                        });
                    } else if k > 64 {
                        self.remat_consts.insert(dst, 0);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(dst),
                            imm: 0,
                        });
                        out.push(MInst::AluRI {
                            op: AluOp::Shl,
                            dst: Reg::Virt(dst_hi),
                            lhs: Reg::Virt(a_lo),
                            imm: k - 64,
                            is_32: false,
                        });
                    } else {
                        out.push(MInst::AluRI {
                            op: AluOp::Shl,
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(a_lo),
                            imm: k,
                            is_32: false,
                        });
                        // `(a_hi << k) | (a_lo >> (64 - k))` in ONE `shrdq $(64-k), a_hi, a_lo`!
                        out.push(MInst::ShrdImm {
                            dst: Reg::Virt(dst_hi),
                            lo: Reg::Virt(a_lo),
                            hi: Reg::Virt(a_hi),
                            imm: (64 - k) as u8,
                        });
                    }
                    return;
                }
                let amt = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::And,
                    dst: Reg::Virt(amt),
                    lhs: Reg::Virt(b_lo),
                    imm: 127,
                    is_32: true,
                });
                let s = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::And,
                    dst: Reg::Virt(s),
                    lhs: Reg::Virt(amt),
                    imm: 63,
                    is_32: true,
                });
                // Small shift (< 64): lo_sm = a_lo << s, hi_sm = (a_hi << s) | (s == 0 ? 0 : a_lo >> (64 - s))
                let lo_sm = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Shl,
                    dst: Reg::Virt(lo_sm),
                    lhs: Reg::Virt(a_lo),
                    rhs: Reg::Virt(s),
                    is_32: false,
                });
                let hi_part = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Shl,
                    dst: Reg::Virt(hi_part),
                    lhs: Reg::Virt(a_hi),
                    rhs: Reg::Virt(s),
                    is_32: false,
                });
                let c64 = self.alloc_vreg();
                self.remat_consts.insert(c64, 64);
                out.push(MInst::MovImm {
                    dst: Reg::Virt(c64),
                    imm: 64,
                });
                let rshift = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(rshift),
                    lhs: Reg::Virt(c64),
                    rhs: Reg::Virt(s),
                    is_32: true,
                });
                let carry_raw = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Shr,
                    dst: Reg::Virt(carry_raw),
                    lhs: Reg::Virt(a_lo),
                    rhs: Reg::Virt(rshift),
                    is_32: false,
                });
                let zero = self.alloc_vreg();
                self.remat_consts.insert(zero, 0);
                out.push(MInst::MovImm {
                    dst: Reg::Virt(zero),
                    imm: 0,
                });
                let carry = self.alloc_vreg();
                out.push(MInst::CmpRI {
                    lhs: Reg::Virt(s),
                    imm: 0,
                    is_32: true,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(carry),
                    cc: CondCode::E,
                    src: Reg::Virt(zero),
                    fallback: Reg::Virt(carry_raw),
                    is_32: false,
                });
                let hi_sm = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Or,
                    dst: Reg::Virt(hi_sm),
                    lhs: Reg::Virt(hi_part),
                    rhs: Reg::Virt(carry),
                    is_32: false,
                });
                // If amt >= 64: dst = 0, dst_hi = lo_sm; else dst = lo_sm, dst_hi = hi_sm
                out.push(MInst::TestRI {
                    lhs: Reg::Virt(amt),
                    imm: 64,
                    is_32: true,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(dst),
                    cc: CondCode::Ne,
                    src: Reg::Virt(zero),
                    fallback: Reg::Virt(lo_sm),
                    is_32: false,
                });
                out.push(MInst::TestRI {
                    lhs: Reg::Virt(amt),
                    imm: 64,
                    is_32: true,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(dst_hi),
                    cc: CondCode::Ne,
                    src: Reg::Virt(lo_sm),
                    fallback: Reg::Virt(hi_sm),
                    is_32: false,
                });
            }
            BinaryOp::Shr | BinaryOp::ShrUnchecked => {
                let r_op = if signed { AluOp::Sar } else { AluOp::Shr };
                if let Some(imm) = self.const_i32(rhs_id) {
                    let k = imm & 127;
                    if k == 0 {
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(a_lo),
                        });
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst_hi),
                            src: Reg::Virt(a_hi),
                        });
                    } else if k == 64 {
                        // Ultra-hot `u128 >> 64` (`fastrand`, `itoa`, `ryu`): 1 move!
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(a_hi),
                        });
                        if signed {
                            out.push(MInst::AluRI {
                                op: AluOp::Sar,
                                dst: Reg::Virt(dst_hi),
                                lhs: Reg::Virt(a_hi),
                                imm: 63,
                                is_32: false,
                            });
                        } else {
                            self.remat_consts.insert(dst_hi, 0);
                            out.push(MInst::MovImm {
                                dst: Reg::Virt(dst_hi),
                                imm: 0,
                            });
                        }
                    } else if k > 64 {
                        out.push(MInst::AluRI {
                            op: r_op,
                            dst: Reg::Virt(dst),
                            lhs: Reg::Virt(a_hi),
                            imm: k - 64,
                            is_32: false,
                        });
                        if signed {
                            out.push(MInst::AluRI {
                                op: AluOp::Sar,
                                dst: Reg::Virt(dst_hi),
                                lhs: Reg::Virt(a_hi),
                                imm: 63,
                                is_32: false,
                            });
                        } else {
                            self.remat_consts.insert(dst_hi, 0);
                            out.push(MInst::MovImm {
                                dst: Reg::Virt(dst_hi),
                                imm: 0,
                            });
                        }
                    } else {
                        // `(a_lo >> k) | (a_hi << (64 - k))` in ONE `shrdq $k, a_hi, a_lo`!
                        out.push(MInst::ShrdImm {
                            dst: Reg::Virt(dst),
                            lo: Reg::Virt(a_lo),
                            hi: Reg::Virt(a_hi),
                            imm: k as u8,
                        });
                        out.push(MInst::AluRI {
                            op: r_op,
                            dst: Reg::Virt(dst_hi),
                            lhs: Reg::Virt(a_hi),
                            imm: k,
                            is_32: false,
                        });
                    }
                    return;
                }
                let amt = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::And,
                    dst: Reg::Virt(amt),
                    lhs: Reg::Virt(b_lo),
                    imm: 127,
                    is_32: true,
                });
                let s = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::And,
                    dst: Reg::Virt(s),
                    lhs: Reg::Virt(amt),
                    imm: 63,
                    is_32: true,
                });
                let hi_sm = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: r_op,
                    dst: Reg::Virt(hi_sm),
                    lhs: Reg::Virt(a_hi),
                    rhs: Reg::Virt(s),
                    is_32: false,
                });
                let lo_part = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Shr,
                    dst: Reg::Virt(lo_part),
                    lhs: Reg::Virt(a_lo),
                    rhs: Reg::Virt(s),
                    is_32: false,
                });
                let c64 = self.alloc_vreg();
                self.remat_consts.insert(c64, 64);
                out.push(MInst::MovImm {
                    dst: Reg::Virt(c64),
                    imm: 64,
                });
                let lshift = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(lshift),
                    lhs: Reg::Virt(c64),
                    rhs: Reg::Virt(s),
                    is_32: true,
                });
                let carry_raw = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Shl,
                    dst: Reg::Virt(carry_raw),
                    lhs: Reg::Virt(a_hi),
                    rhs: Reg::Virt(lshift),
                    is_32: false,
                });
                let zero = self.alloc_vreg();
                self.remat_consts.insert(zero, 0);
                out.push(MInst::MovImm {
                    dst: Reg::Virt(zero),
                    imm: 0,
                });
                let carry = self.alloc_vreg();
                out.push(MInst::CmpRI {
                    lhs: Reg::Virt(s),
                    imm: 0,
                    is_32: true,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(carry),
                    cc: CondCode::E,
                    src: Reg::Virt(zero),
                    fallback: Reg::Virt(carry_raw),
                    is_32: false,
                });
                let lo_sm = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Or,
                    dst: Reg::Virt(lo_sm),
                    lhs: Reg::Virt(lo_part),
                    rhs: Reg::Virt(carry),
                    is_32: false,
                });
                let hi_lg = if signed {
                    let sg = self.alloc_vreg();
                    out.push(MInst::AluRI {
                        op: AluOp::Sar,
                        dst: Reg::Virt(sg),
                        lhs: Reg::Virt(a_hi),
                        imm: 63,
                        is_32: false,
                    });
                    sg
                } else {
                    zero
                };
                out.push(MInst::TestRI {
                    lhs: Reg::Virt(amt),
                    imm: 64,
                    is_32: true,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(dst),
                    cc: CondCode::Ne,
                    src: Reg::Virt(hi_sm),
                    fallback: Reg::Virt(lo_sm),
                    is_32: false,
                });
                out.push(MInst::TestRI {
                    lhs: Reg::Virt(amt),
                    imm: 64,
                    is_32: true,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(dst_hi),
                    cc: CondCode::Ne,
                    src: Reg::Virt(hi_lg),
                    fallback: Reg::Virt(hi_sm),
                    is_32: false,
                });
            }
            _ => {}
        }
    }

    fn lower_checked_binop(&mut self, v: ValueId, out: &mut Vec<MInst>) {
        let rec = self.func.inst(v);
        let op = decode_binop(rec.aux);
        let lhs_id = ValueId(rec.a);
        let rhs_id = ValueId(rec.b);
        let (bits, signed) = self
            .func
            .scalar_int_info(self.func.ty(lhs_id))
            .unwrap_or((64, rec.is_signed()));
        let lhs = self.vreg_of(lhs_id);
        let rhs = self.vreg_of(rhs_id);
        let dst = self.vreg_of(v);
        let ovf = self.val_to_vreg_hi[v.index()].unwrap_or_else(|| {
            let h = self.alloc_vreg();
            self.val_to_vreg_hi[v.index()] = Some(h);
            h
        });
        let a = if signed && bits < 64 {
            self.emit_sext_from_bits(lhs, bits, out)
        } else if !signed && bits < 64 {
            self.emit_mask_bits(lhs, bits, out)
        } else {
            lhs
        };
        let b = if signed && bits < 64 {
            self.emit_sext_from_bits(rhs, bits, out)
        } else if !signed && bits < 64 {
            self.emit_mask_bits(rhs, bits, out)
        } else {
            rhs
        };
        match op {
            BinaryOp::AddWithOverflow | BinaryOp::Add => {
                // Idiom #12: Hardware `CF`/`OF` flag fusion (`add + setc/seto`) for 32/64-bit!
                if !signed && matches!(bits, 32 | 64) {
                    out.push(MInst::AluOverflow {
                        is_sub: false,
                        signed: false,
                        is_32: bits == 32,
                        dst: Reg::Virt(dst),
                        ovf: Reg::Virt(ovf),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                    });
                } else if signed && bits == 64 {
                    out.push(MInst::AluOverflow {
                        is_sub: false,
                        signed: true,
                        is_32: false,
                        dst: Reg::Virt(dst),
                        ovf: Reg::Virt(ovf),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                    });
                } else if signed && bits == 32 {
                    let raw = self.alloc_vreg();
                    out.push(MInst::AluOverflow {
                        is_sub: false,
                        signed: true,
                        is_32: true,
                        dst: Reg::Virt(raw),
                        ovf: Reg::Virt(ovf),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                    });
                    let res = self.emit_sext_from_bits(raw, 32, out);
                    out.push(MInst::Mov {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(res),
                    });
                } else {
                    let raw = self.alloc_vreg();
                    out.push(MInst::AluRR {
                        op: AluOp::Add,
                        dst: Reg::Virt(raw),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                        is_32: false,
                    });
                    if !signed {
                        let res = self.emit_mask_bits(raw, bits, out);
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(res),
                        });
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(res),
                            rhs: Reg::Virt(a),
                            is_32: false,
                        });
                        out.push(MInst::SetCc {
                            dst: Reg::Virt(ovf),
                            cc: CondCode::B,
                        });
                    } else {
                        let res = self.emit_sext_from_bits(raw, bits, out);
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(res),
                        });
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(res),
                            rhs: Reg::Virt(raw),
                            is_32: false,
                        });
                        out.push(MInst::SetCc {
                            dst: Reg::Virt(ovf),
                            cc: CondCode::Ne,
                        });
                    }
                }
            }
            BinaryOp::SubWithOverflow | BinaryOp::Sub => {
                // Idiom #12: Hardware `CF`/`OF` flag fusion (`sub + setc/seto`) for 32/64-bit!
                if !signed && matches!(bits, 32 | 64) {
                    out.push(MInst::AluOverflow {
                        is_sub: true,
                        signed: false,
                        is_32: bits == 32,
                        dst: Reg::Virt(dst),
                        ovf: Reg::Virt(ovf),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                    });
                } else if signed && bits == 64 {
                    out.push(MInst::AluOverflow {
                        is_sub: true,
                        signed: true,
                        is_32: false,
                        dst: Reg::Virt(dst),
                        ovf: Reg::Virt(ovf),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                    });
                } else if signed && bits == 32 {
                    let raw = self.alloc_vreg();
                    out.push(MInst::AluOverflow {
                        is_sub: true,
                        signed: true,
                        is_32: true,
                        dst: Reg::Virt(raw),
                        ovf: Reg::Virt(ovf),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                    });
                    let res = self.emit_sext_from_bits(raw, 32, out);
                    out.push(MInst::Mov {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(res),
                    });
                } else {
                    let raw = self.alloc_vreg();
                    out.push(MInst::AluRR {
                        op: AluOp::Sub,
                        dst: Reg::Virt(raw),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                        is_32: false,
                    });
                    if !signed {
                        let res = self.emit_mask_bits(raw, bits, out);
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(res),
                        });
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(a),
                            rhs: Reg::Virt(b),
                            is_32: false,
                        });
                        out.push(MInst::SetCc {
                            dst: Reg::Virt(ovf),
                            cc: CondCode::B,
                        });
                    } else {
                        let res = self.emit_sext_from_bits(raw, bits, out);
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(res),
                        });
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(res),
                            rhs: Reg::Virt(raw),
                            is_32: false,
                        });
                        out.push(MInst::SetCc {
                            dst: Reg::Virt(ovf),
                            cc: CondCode::Ne,
                        });
                    }
                }
            }
            _ => {
                // MulWithOverflow
                let raw = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Imul,
                    dst: Reg::Virt(raw),
                    lhs: Reg::Virt(a),
                    rhs: Reg::Virt(b),
                    is_32: false,
                });
                if bits < 64 {
                    let res = if signed {
                        self.emit_sext_from_bits(raw, bits, out)
                    } else {
                        self.emit_mask_bits(raw, bits, out)
                    };
                    out.push(MInst::Mov {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(res),
                    });
                    out.push(MInst::CmpRR {
                        lhs: Reg::Virt(res),
                        rhs: Reg::Virt(raw),
                        is_32: false,
                    });
                    out.push(MInst::SetCc {
                        dst: Reg::Virt(ovf),
                        cc: CondCode::Ne,
                    });
                } else {
                    out.push(MInst::Mov {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(raw),
                    });
                    let hi = self.alloc_vreg();
                    out.push(MInst::MulHi {
                        dst: Reg::Virt(hi),
                        lhs: Reg::Virt(a),
                        rhs: Reg::Virt(b),
                        signed,
                    });
                    if signed {
                        let sign_ext = self.alloc_vreg();
                        out.push(MInst::AluRI {
                            op: AluOp::Sar,
                            dst: Reg::Virt(sign_ext),
                            lhs: Reg::Virt(raw),
                            imm: 63,
                            is_32: false,
                        });
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(hi),
                            rhs: Reg::Virt(sign_ext),
                            is_32: false,
                        });
                        out.push(MInst::SetCc {
                            dst: Reg::Virt(ovf),
                            cc: CondCode::Ne,
                        });
                    } else {
                        out.push(MInst::CmpRI {
                            lhs: Reg::Virt(hi),
                            imm: 0,
                            is_32: false,
                        });
                        out.push(MInst::SetCc {
                            dst: Reg::Virt(ovf),
                            cc: CondCode::Ne,
                        });
                    }
                }
            }
        }
    }

    fn lower_int_intrinsic(&mut self, v: ValueId, out: &mut Vec<MInst>) {
        let rec = self.func.inst(v);
        let intr = self.func.intrinsics[rec.aux as usize].clone();
        let ops = self.func.extra_slice(rec.a, rec.b).to_vec();
        let dst = self.vreg_of(v);
        let op0 = ValueId(ops[0]);
        let op0_ty = self.func.ty(op0);
        let is_128 = self.is_128_int(op0_ty).is_some();
        let (bits, signed) = self
            .func
            .scalar_int_info(op0_ty)
            .unwrap_or((if is_128 { 128 } else { 64 }, false));

        match intr {
            IntegerIntrinsic::BitCount { kind, zero_poison } => {
                if is_128 {
                    let lo = self.vreg_of(op0);
                    let hi = self.vreg_hi_or_zero(op0, out);
                    match kind {
                        BitCountKind::Ones => {
                            let c0 = self.alloc_vreg();
                            let c1 = self.alloc_vreg();
                            out.push(MInst::BitOp {
                                kind: BitCountKind::Ones,
                                bits: 64,
                                dst: Reg::Virt(c0),
                                src: Reg::Virt(lo),
                                nonzero: false,
                            });
                            out.push(MInst::BitOp {
                                kind: BitCountKind::Ones,
                                bits: 64,
                                dst: Reg::Virt(c1),
                                src: Reg::Virt(hi),
                                nonzero: false,
                            });
                            out.push(MInst::AluRR {
                                op: AluOp::Add,
                                dst: Reg::Virt(dst),
                                lhs: Reg::Virt(c0),
                                rhs: Reg::Virt(c1),
                                is_32: true,
                            });
                        }
                        BitCountKind::LeadingZeros => {
                            let lz_hi = self.alloc_vreg();
                            let lz_lo = self.alloc_vreg();
                            let lz_lo_plus = self.alloc_vreg();
                            out.push(MInst::BitOp {
                                kind: BitCountKind::LeadingZeros,
                                bits: 64,
                                dst: Reg::Virt(lz_hi),
                                src: Reg::Virt(hi),
                                nonzero: false,
                            });
                            out.push(MInst::BitOp {
                                kind: BitCountKind::LeadingZeros,
                                bits: 64,
                                dst: Reg::Virt(lz_lo),
                                src: Reg::Virt(lo),
                                nonzero: false,
                            });
                            out.push(MInst::AluRI {
                                op: AluOp::Add,
                                dst: Reg::Virt(lz_lo_plus),
                                lhs: Reg::Virt(lz_lo),
                                imm: 64,
                                is_32: true,
                            });
                            out.push(MInst::CmpRI {
                                lhs: Reg::Virt(hi),
                                imm: 0,
                                is_32: false,
                            });
                            out.push(MInst::CMov {
                                dst: Reg::Virt(dst),
                                cc: CondCode::E,
                                src: Reg::Virt(lz_lo_plus),
                                fallback: Reg::Virt(lz_hi),
                                is_32: true,
                            });
                        }
                        BitCountKind::TrailingZeros => {
                            let tz_lo = self.alloc_vreg();
                            let tz_hi = self.alloc_vreg();
                            let tz_hi_plus = self.alloc_vreg();
                            out.push(MInst::BitOp {
                                kind: BitCountKind::TrailingZeros,
                                bits: 64,
                                dst: Reg::Virt(tz_lo),
                                src: Reg::Virt(lo),
                                nonzero: false,
                            });
                            out.push(MInst::BitOp {
                                kind: BitCountKind::TrailingZeros,
                                bits: 64,
                                dst: Reg::Virt(tz_hi),
                                src: Reg::Virt(hi),
                                nonzero: false,
                            });
                            out.push(MInst::AluRI {
                                op: AluOp::Add,
                                dst: Reg::Virt(tz_hi_plus),
                                lhs: Reg::Virt(tz_hi),
                                imm: 64,
                                is_32: true,
                            });
                            out.push(MInst::CmpRI {
                                lhs: Reg::Virt(lo),
                                imm: 0,
                                is_32: false,
                            });
                            out.push(MInst::CMov {
                                dst: Reg::Virt(dst),
                                cc: CondCode::E,
                                src: Reg::Virt(tz_hi_plus),
                                fallback: Reg::Virt(tz_lo),
                                is_32: true,
                            });
                        }
                    }
                } else {
                    let s = self.vreg_of(op0);
                    let is_nz = zero_poison
                        || match self.func.fact(op0) {
                            ValueFact::NonNull => true,
                            ValueFact::Const(c) => c != 0,
                            ValueFact::UnsignedRange { min, .. } => min >= 1,
                            ValueFact::SignedRange { min, max } => min >= 1 || max <= -1,
                            _ => false,
                        };
                    out.push(MInst::BitOp {
                        kind,
                        bits,
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(s),
                        nonzero: is_nz,
                    });
                }
            }
            IntegerIntrinsic::ByteSwap => {
                if is_128 {
                    let lo = self.vreg_of(op0);
                    let hi = self.vreg_hi_or_zero(op0, out);
                    let d_hi = self.val_to_vreg_hi[v.index()].unwrap_or_else(|| {
                        let h = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(h);
                        h
                    });
                    out.push(MInst::Bswap {
                        bits: 64,
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(hi),
                    });
                    out.push(MInst::Bswap {
                        bits: 64,
                        dst: Reg::Virt(d_hi),
                        src: Reg::Virt(lo),
                    });
                } else {
                    let s = self.vreg_of(op0);
                    out.push(MInst::Bswap {
                        bits,
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(s),
                    });
                }
            }
            IntegerIntrinsic::BitReverse => {
                // Reverse bits via bswap + 3 SWAR nibble/2-bit/1-bit swaps.
                let rev64 = |this: &mut Self, x: VReg, w: u8, out: &mut Vec<MInst>| -> VReg {
                    let bsw = this.alloc_vreg();
                    out.push(MInst::Bswap {
                        bits: w,
                        dst: Reg::Virt(bsw),
                        src: Reg::Virt(x),
                    });
                    let mut cur = bsw;
                    for (shift, mask) in [
                        (4i32, 0x0F0F_0F0F_0F0F_0F0Fu64 as i64),
                        (2, 0x3333_3333_3333_3333u64 as i64),
                        (1, 0x5555_5555_5555_5555u64 as i64),
                    ] {
                        let m = this.alloc_vreg();
                        this.remat_consts.insert(m, mask);
                        out.push(MInst::MovImm {
                            dst: Reg::Virt(m),
                            imm: mask,
                        });
                        let p1 = this.alloc_vreg();
                        let p1s = this.alloc_vreg();
                        let p2 = this.alloc_vreg();
                        let p2s = this.alloc_vreg();
                        let nxt = this.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::And,
                            dst: Reg::Virt(p1),
                            lhs: Reg::Virt(cur),
                            rhs: Reg::Virt(m),
                            is_32: false,
                        });
                        out.push(MInst::AluRI {
                            op: AluOp::Shl,
                            dst: Reg::Virt(p1s),
                            lhs: Reg::Virt(p1),
                            imm: shift,
                            is_32: false,
                        });
                        out.push(MInst::AluRI {
                            op: AluOp::Shr,
                            dst: Reg::Virt(p2s),
                            lhs: Reg::Virt(cur),
                            imm: shift,
                            is_32: false,
                        });
                        out.push(MInst::AluRR {
                            op: AluOp::And,
                            dst: Reg::Virt(p2),
                            lhs: Reg::Virt(p2s),
                            rhs: Reg::Virt(m),
                            is_32: false,
                        });
                        out.push(MInst::AluRR {
                            op: AluOp::Or,
                            dst: Reg::Virt(nxt),
                            lhs: Reg::Virt(p1s),
                            rhs: Reg::Virt(p2),
                            is_32: false,
                        });
                        cur = nxt;
                    }
                    this.emit_mask_bits(cur, w, out)
                };
                if is_128 {
                    let lo = self.vreg_of(op0);
                    let hi = self.vreg_hi_or_zero(op0, out);
                    let d_hi = self.val_to_vreg_hi[v.index()].unwrap_or_else(|| {
                        let h = self.alloc_vreg();
                        self.val_to_vreg_hi[v.index()] = Some(h);
                        h
                    });
                    let r_hi = rev64(self, hi, 64, out);
                    let r_lo = rev64(self, lo, 64, out);
                    out.push(MInst::Mov {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(r_hi),
                    });
                    out.push(MInst::Mov {
                        dst: Reg::Virt(d_hi),
                        src: Reg::Virt(r_lo),
                    });
                } else {
                    let s = self.vreg_of(op0);
                    let r = rev64(self, s, bits, out);
                    out.push(MInst::Mov {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(r),
                    });
                }
            }
            IntegerIntrinsic::FunnelShift { direction, .. } => {
                // Idiom #17: Single-instruction hardware `rol`/`ror` for 8/16/32/64-bit rotations
                // (`FunnelShift(x, x, amt)` — 10x smaller & faster than 11-inst fallback!).
                let op1 = ValueId(ops[1]);
                let a_raw = self.vreg_of(op0);
                let b_raw = self.vreg_of(op1);
                if op0 == op1 && matches!(bits, 8 | 16 | 32 | 64) {
                    let left = matches!(direction, FunnelDirection::Left);
                    if let Some(amt_c) = self.const_i32(ValueId(ops[2])) {
                        let s = ((amt_c as u32) & (u32::from(bits) - 1)) as u8;
                        if s == 0 {
                            let res = self.emit_mask_bits(a_raw, bits, out);
                            out.push(MInst::Mov {
                                dst: Reg::Virt(dst),
                                src: Reg::Virt(res),
                            });
                        } else {
                            out.push(MInst::RotateImm {
                                dst: Reg::Virt(dst),
                                src: Reg::Virt(a_raw),
                                imm: s,
                                left,
                                bits,
                            });
                        }
                    } else {
                        let cnt = self.vreg_of(ValueId(ops[2]));
                        out.push(MInst::RotateCl {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(a_raw),
                            cnt: Reg::Virt(cnt),
                            left,
                            bits,
                        });
                    }
                    return;
                }
                // FunnelShift(hi_a, lo_b, amt): Left => (a << s) | (b >> (w - s)); Right => (b >> s) | (a << (w - s))
                if bits == 64
                    && let Some(amt_c) = self.const_i32(ValueId(ops[2]))
                {
                    let s = (amt_c & 63) as u8;
                    if s == 0 {
                        let src = match direction {
                            FunnelDirection::Left => a_raw,
                            FunnelDirection::Right => b_raw,
                        };
                        out.push(MInst::Mov {
                            dst: Reg::Virt(dst),
                            src: Reg::Virt(src),
                        });
                    } else {
                        let imm = match direction {
                            FunnelDirection::Right => s,
                            FunnelDirection::Left => 64 - s,
                        };
                        out.push(MInst::ShrdImm {
                            dst: Reg::Virt(dst),
                            lo: Reg::Virt(b_raw),
                            hi: Reg::Virt(a_raw),
                            imm,
                        });
                    }
                    return;
                }
                let a = self.emit_mask_bits(a_raw, bits, out);
                let b = self.emit_mask_bits(b_raw, bits, out);
                let raw_amt = self.vreg_of(ValueId(ops[2]));
                let s = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::And,
                    dst: Reg::Virt(s),
                    lhs: Reg::Virt(raw_amt),
                    imm: (bits as i32) - 1,
                    is_32: true,
                });
                let cw = self.alloc_vreg();
                self.remat_consts.insert(cw, bits as i64);
                out.push(MInst::MovImm {
                    dst: Reg::Virt(cw),
                    imm: bits as i64,
                });
                let inv_s = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(inv_s),
                    lhs: Reg::Virt(cw),
                    rhs: Reg::Virt(s),
                    is_32: true,
                });
                let (p1, p2, zero_case) = match direction {
                    FunnelDirection::Left => {
                        let l = self.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::Shl,
                            dst: Reg::Virt(l),
                            lhs: Reg::Virt(a),
                            rhs: Reg::Virt(s),
                            is_32: false,
                        });
                        let r = self.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::Shr,
                            dst: Reg::Virt(r),
                            lhs: Reg::Virt(b),
                            rhs: Reg::Virt(inv_s),
                            is_32: false,
                        });
                        (l, r, a)
                    }
                    FunnelDirection::Right => {
                        let r = self.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::Shr,
                            dst: Reg::Virt(r),
                            lhs: Reg::Virt(b),
                            rhs: Reg::Virt(s),
                            is_32: false,
                        });
                        let l = self.alloc_vreg();
                        out.push(MInst::AluRR {
                            op: AluOp::Shl,
                            dst: Reg::Virt(l),
                            lhs: Reg::Virt(a),
                            rhs: Reg::Virt(inv_s),
                            is_32: false,
                        });
                        (l, r, b)
                    }
                };
                let combined = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Or,
                    dst: Reg::Virt(combined),
                    lhs: Reg::Virt(p1),
                    rhs: Reg::Virt(p2),
                    is_32: false,
                });
                let masked = self.emit_mask_bits(combined, bits, out);
                out.push(MInst::CmpRI {
                    lhs: Reg::Virt(s),
                    imm: 0,
                    is_32: true,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(dst),
                    cc: CondCode::E,
                    src: Reg::Virt(zero_case),
                    fallback: Reg::Virt(masked),
                    is_32: false,
                });
            }
            IntegerIntrinsic::SaturatingAdd | IntegerIntrinsic::SaturatingSub => {
                let is_add = matches!(intr, IntegerIntrinsic::SaturatingAdd);
                let a_raw = self.vreg_of(op0);
                let b_raw = self.vreg_of(ValueId(ops[1]));
                let a = if signed && bits < 64 {
                    self.emit_sext_from_bits(a_raw, bits, out)
                } else {
                    self.emit_mask_bits(a_raw, bits, out)
                };
                let b = if signed && bits < 64 {
                    self.emit_sext_from_bits(b_raw, bits, out)
                } else {
                    self.emit_mask_bits(b_raw, bits, out)
                };
                let raw = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: if is_add { AluOp::Add } else { AluOp::Sub },
                    dst: Reg::Virt(raw),
                    lhs: Reg::Virt(a),
                    rhs: Reg::Virt(b),
                    is_32: false,
                });
                if !signed {
                    let res = self.emit_mask_bits(raw, bits, out);
                    let sat_val = self.alloc_vreg();
                    let sat_imm: i64 = if is_add {
                        if bits >= 64 {
                            -1i64
                        } else {
                            ((1u64 << bits) - 1) as i64
                        }
                    } else {
                        0
                    };
                    self.remat_consts.insert(sat_val, sat_imm);
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(sat_val),
                        imm: sat_imm,
                    });
                    if is_add {
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(res),
                            rhs: Reg::Virt(a),
                            is_32: false,
                        });
                    } else {
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(a),
                            rhs: Reg::Virt(b),
                            is_32: false,
                        });
                    }
                    out.push(MInst::CMov {
                        dst: Reg::Virt(dst),
                        cc: CondCode::B,
                        src: Reg::Virt(sat_val),
                        fallback: Reg::Virt(res),
                        is_32: false,
                    });
                } else {
                    let smin: i64 = -1i64 << (bits - 1);
                    let smax: i64 = ((1u64 << (bits - 1)) - 1) as i64;
                    let vmin = self.alloc_vreg();
                    let vmax = self.alloc_vreg();
                    self.remat_consts.insert(vmin, smin);
                    self.remat_consts.insert(vmax, smax);
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(vmin),
                        imm: smin,
                    });
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(vmax),
                        imm: smax,
                    });
                    let sat_target = self.alloc_vreg();
                    out.push(MInst::CmpRI {
                        lhs: Reg::Virt(a),
                        imm: 0,
                        is_32: false,
                    });
                    out.push(MInst::CMov {
                        dst: Reg::Virt(sat_target),
                        cc: CondCode::L,
                        src: Reg::Virt(vmin),
                        fallback: Reg::Virt(vmax),
                        is_32: false,
                    });
                    if bits < 64 {
                        let res = self.emit_sext_from_bits(raw, bits, out);
                        out.push(MInst::CmpRR {
                            lhs: Reg::Virt(res),
                            rhs: Reg::Virt(raw),
                            is_32: false,
                        });
                        out.push(MInst::CMov {
                            dst: Reg::Virt(dst),
                            cc: CondCode::Ne,
                            src: Reg::Virt(sat_target),
                            fallback: Reg::Virt(res),
                            is_32: false,
                        });
                    } else {
                        let x1 = self.alloc_vreg();
                        let x2 = self.alloc_vreg();
                        let ov = self.alloc_vreg();
                        if is_add {
                            out.push(MInst::AluRR {
                                op: AluOp::Xor,
                                dst: Reg::Virt(x1),
                                lhs: Reg::Virt(a),
                                rhs: Reg::Virt(raw),
                                is_32: false,
                            });
                            out.push(MInst::AluRR {
                                op: AluOp::Xor,
                                dst: Reg::Virt(x2),
                                lhs: Reg::Virt(b),
                                rhs: Reg::Virt(raw),
                                is_32: false,
                            });
                        } else {
                            out.push(MInst::AluRR {
                                op: AluOp::Xor,
                                dst: Reg::Virt(x1),
                                lhs: Reg::Virt(a),
                                rhs: Reg::Virt(b),
                                is_32: false,
                            });
                            out.push(MInst::AluRR {
                                op: AluOp::Xor,
                                dst: Reg::Virt(x2),
                                lhs: Reg::Virt(a),
                                rhs: Reg::Virt(raw),
                                is_32: false,
                            });
                        }
                        out.push(MInst::AluRR {
                            op: AluOp::And,
                            dst: Reg::Virt(ov),
                            lhs: Reg::Virt(x1),
                            rhs: Reg::Virt(x2),
                            is_32: false,
                        });
                        out.push(MInst::CmpRI {
                            lhs: Reg::Virt(ov),
                            imm: 0,
                            is_32: false,
                        });
                        out.push(MInst::CMov {
                            dst: Reg::Virt(dst),
                            cc: CondCode::L,
                            src: Reg::Virt(sat_target),
                            fallback: Reg::Virt(raw),
                            is_32: false,
                        });
                    }
                }
            }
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

    /// Addressing-mode folding: recursively fuses `SlotAddr`, `FieldAddr`, `Copy`, `PtrToPtr`/`Transmute`,
    /// and `IndexAddr` directly into native x86-64 `[base + idx*scale + disp]` memory operands!
    fn select_mem_op(&mut self, mut addr: ValueId, mut extra_disp: i32) -> MemOp {
        for _ in 0..8 {
            let arec = self.func.inst(addr);
            match arec.op {
                Opcode::Copy => {
                    addr = ValueId(arec.a);
                }
                Opcode::Cast
                    if matches!(
                        decode_cast(arec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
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

    fn slot_info_of(&self, addr: ValueId) -> Option<(usize, i32)> {
        let mut cur = addr;
        let mut off = 0i32;
        for _ in 0..4 {
            let rec = self.func.inst(cur);
            match rec.op {
                Opcode::Copy => cur = ValueId(rec.a),
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => cur = ValueId(rec.a),
                Opcode::FieldAddr => {
                    off = off.checked_add(rec.aux as i32)?;
                    cur = ValueId(rec.a);
                }
                Opcode::SlotAddr => {
                    let si = rec.aux as usize;
                    let base = *self.slot_offsets.get(si)?;
                    return Some((si, base.checked_add(off)?));
                }
                _ => return None,
            }
        }
        None
    }

    fn flush_all_vec_slots(&mut self, out: &mut Vec<MInst>) {
        if self.vec_slots.is_empty() {
            return;
        }
        for e in self.vec_slots.drain(..) {
            let dead = self
                .slot_dead_at_block_exit
                .get(e.slot_id)
                .copied()
                .unwrap_or(false)
                && self
                    .vec_slot_last_use
                    .get(&e.slot_id)
                    .is_none_or(|&last| self.xmm_cur_pos > last);
            if e.dirty && !dead {
                out.push(MInst::StoreVecWide {
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), e.slot_offset),
                    reg: e.reg,
                    is_512: e.is_512,
                });
            }
        }
    }

    fn flush_vec_slots_at_exit(&mut self, out: &mut Vec<MInst>) {
        if self.vec_slots.is_empty() {
            return;
        }
        for e in self.vec_slots.drain(..) {
            if e.dirty && !self.slot_dead_at_block_exit.get(e.slot_id).copied().unwrap_or(false) {
                out.push(MInst::StoreVecWide {
                    mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), e.slot_offset),
                    reg: e.reg,
                    is_512: e.is_512,
                });
            }
        }
    }

    fn flush_escaped_vec_slots(&mut self, out: &mut Vec<MInst>, invalidate: bool) {
        if self.vec_slots.is_empty() {
            return;
        }
        let mut i = 0;
        while i < self.vec_slots.len() {
            let e = self.vec_slots[i];
            if e.is_escaped {
                if e.dirty {
                    out.push(MInst::StoreVecWide {
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), e.slot_offset),
                        reg: e.reg,
                        is_512: e.is_512,
                    });
                    self.vec_slots[i].dirty = false;
                }
                if invalidate {
                    self.vec_slots.swap_remove(i);
                    continue;
                }
            }
            i += 1;
        }
    }

    fn flush_overlapping_vec_slots(&mut self, slot_off: i32, bytes: i32, out: &mut Vec<MInst>) {
        let end = slot_off + bytes;
        let mut i = 0;
        while i < self.vec_slots.len() {
            let e = self.vec_slots[i];
            let e_bytes = if e.is_512 { 64 } else { 32 };
            let e_end = e.slot_offset + e_bytes;
            if slot_off < e_end && e.slot_offset < end {
                let removed = self.vec_slots.swap_remove(i);
                let dead = self
                    .slot_dead_at_block_exit
                    .get(removed.slot_id)
                    .copied()
                    .unwrap_or(false)
                    && self
                        .vec_slot_last_use
                        .get(&removed.slot_id)
                        .is_none_or(|&last| self.xmm_cur_pos > last);
                if removed.dirty && !dead {
                    out.push(MInst::StoreVecWide {
                        mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), removed.slot_offset),
                        reg: removed.reg,
                        is_512: removed.is_512,
                    });
                }
            } else {
                i += 1;
            }
        }
    }

    fn pinned_vec_reg(&self, slot_id: usize, slot_offset: i32, is_512: bool) -> Option<u8> {
        let pi = self.cur_loop_vec_plan?;
        self.loop_vec_plans[pi]
            .slots
            .iter()
            .find(|s| s.slot_id == slot_id && s.slot_offset == slot_offset && s.is_512 == is_512)
            .map(|s| s.reg)
    }

    fn cur_pinned_reg_mask(&self) -> u16 {
        self.cur_loop_vec_plan
            .map_or(0, |pi| self.loop_vec_plans[pi].reg_mask)
    }

    fn alloc_vec_reg(&mut self, avoid_a: u8, avoid_b: u8, out: &mut Vec<MInst>) -> u8 {
        let pinned_mask = self.cur_pinned_reg_mask();
        // Allocatable pool: `ymm/zmm2..=15` (`0` and `1` reserved for scratch operands,
        // and any regs in `pinned_mask` reserved for cross-block loop-resident vector slots!).
        for r in 2..16u8 {
            if (pinned_mask & (1u16 << r)) == 0
                && r != avoid_a
                && r != avoid_b
                && !self.vec_slots.iter().any(|e| e.reg == r)
            {
                return r;
            }
        }
        // Prefer evicting a dead single-block temporary slot (0 spill!) before LRU live eviction.
        let is_dead_entry = |e: &VecCacheEntry| -> bool {
            self.slot_dead_at_block_exit
                .get(e.slot_id)
                .copied()
                .unwrap_or(false)
                && self
                    .vec_slot_last_use
                    .get(&e.slot_id)
                    .is_none_or(|&last| self.xmm_cur_pos > last)
        };
        let victim_idx = self
            .vec_slots
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                (pinned_mask & (1u16 << e.reg)) == 0
                    && e.reg != avoid_a
                    && e.reg != avoid_b
                    && is_dead_entry(e)
            })
            .min_by_key(|(_, e)| e.lru)
            .map(|(i, _)| i)
            .or_else(|| {
                self.vec_slots
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| {
                        (pinned_mask & (1u16 << e.reg)) == 0
                            && e.reg != avoid_a
                            && e.reg != avoid_b
                    })
                    .min_by_key(|(_, e)| e.lru)
                    .map(|(i, _)| i)
            })
            .unwrap_or(0);
        let victim = self.vec_slots.swap_remove(victim_idx);
        if victim.dirty && !is_dead_entry(&victim) {
            out.push(MInst::StoreVecWide {
                mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), victim.slot_offset),
                reg: victim.reg,
                is_512: victim.is_512,
            });
        }
        victim.reg
    }

    fn load_vec_operand(
        &mut self,
        addr: ValueId,
        is_512: bool,
        avoid: u8,
        fallback_reg: u8,
        out: &mut Vec<MInst>,
    ) -> u8 {
        self.vec_lru = self.vec_lru.wrapping_add(1);
        let bytes = if is_512 { 64 } else { 32 };
        if let Some((si, so)) = self.slot_info_of(addr) {
            if let Some(pr) = self.pinned_vec_reg(si, so, is_512) {
                return pr;
            }
            if let Some(e) = self
                .vec_slots
                .iter_mut()
                .find(|e| e.slot_offset == so && e.is_512 == is_512)
            {
                e.lru = self.vec_lru;
                return e.reg;
            }
            self.flush_overlapping_vec_slots(so, bytes, out);
            let r = self.alloc_vec_reg(avoid, 255, out);
            out.push(MInst::LoadVecWide {
                reg: r,
                mem: MemOp::base_disp(Reg::Phys(PReg::Rbp), so),
                is_512,
            });
            self.vec_slots.push(VecCacheEntry {
                slot_id: si,
                slot_offset: so,
                reg: r,
                is_512,
                is_escaped: self.slot_escaped.get(si).copied().unwrap_or(true),
                dirty: false,
                lru: self.vec_lru,
            });
            return r;
        }
        // External / non-slot pointer: check for immutable all-zero `.rodata` vector constant
        // (e.g. `_mm256_setzero_si256()`) and emit zero-latency `vpxor reg, reg, reg` instead
        // of `lea rodata(%rip), %r11; vmovdqu (%r11), %ymm`!
        if self.is_zero_rodata_vec(addr, bytes as usize) {
            out.push(MInst::SimdWideXmm {
                op: Simd128Op::BitXor,
                dst: fallback_reg,
                lhs: fallback_reg,
                rhs: fallback_reg,
                rhs_mem: None,
                is_512,
                bitmask_dst: None,
            });
            return fallback_reg;
        }
        // External / non-slot pointer: flush ONLY dirty escaped cached slots!
        self.flush_escaped_vec_slots(out, false);
        let mem = self.select_mem_op(addr, 0);
        out.push(MInst::LoadVecWide {
            reg: fallback_reg,
            mem,
            is_512,
        });
        fallback_reg
    }

    fn is_zero_rodata_vec(&self, mut addr: ValueId, req_bytes: usize) -> bool {
        if self.func.data_objects.is_empty() {
            return false;
        }
        let mut total_off = 0i64;
        for _ in 0..8 {
            if !addr.is_valid() || addr.index() >= self.func.insts.len() {
                return false;
            }
            let rec = self.func.inst(addr);
            match rec.op {
                Opcode::Copy => addr = ValueId(rec.a),
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    addr = ValueId(rec.a);
                }
                Opcode::FieldAddr => {
                    let Some(no) = total_off.checked_add(i64::from(rec.aux)) else {
                        return false;
                    };
                    total_off = no;
                    addr = ValueId(rec.a);
                }
                Opcode::SymbolAddr => {
                    let Some(sym) = self.func.symbols.get(rec.aux as usize) else {
                        return false;
                    };
                    return self.check_zero_rodata_sym(sym, total_off, req_bytes);
                }
                Opcode::Const => {
                    if let Some(ConstData::SymbolAddress { symbol, addend }) =
                        self.func.consts.get(rec.aux as usize)
                        && let Some(sym) = self.func.symbols.get(symbol.index())
                        && let Some(off) = total_off.checked_add(*addend)
                    {
                        return self.check_zero_rodata_sym(sym, off, req_bytes);
                    }
                    return false;
                }
                _ => return false,
            }
        }
        false
    }

    fn check_zero_rodata_sym(&self, sym: &str, byte_off: i64, req_bytes: usize) -> bool {
        if byte_off < 0 {
            return false;
        }
        let off = byte_off as usize;
        let Some(obj) = self
            .func
            .data_objects
            .iter()
            .find(|o| o.symbol == sym && !o.writable && !o.thread_local)
        else {
            return false;
        };
        let Some(end) = off.checked_add(req_bytes) else {
            return false;
        };
        if end > obj.bytes.len() || !obj.relocations.is_empty() {
            return false;
        }
        obj.bytes[off..end].iter().all(|&b| b == 0)
    }

    fn lower_vec_wide_copy(
        &mut self,
        dst_id: ValueId,
        src_id: ValueId,
        is_512: bool,
        out: &mut Vec<MInst>,
    ) {
        self.invalidate_xmm_cache();
        let bytes = if is_512 { 64 } else { 32 };
        // Direct external-load-into-slot-reg fast path (eliminates redundant `vmovdqa64`!):
        if self.slot_info_of(src_id).is_none()
            && let Some((dsi, dso)) = self.slot_info_of(dst_id)
        {
            let is_zero_const = self.is_zero_rodata_vec(src_id, bytes as usize);
            let emit_load_or_zero = |isel: &mut Self, reg: u8, out: &mut Vec<MInst>| {
                if is_zero_const {
                    out.push(MInst::SimdWideXmm {
                        op: Simd128Op::BitXor,
                        dst: reg,
                        lhs: reg,
                        rhs: reg,
                        rhs_mem: None,
                        is_512,
                        bitmask_dst: None,
                    });
                } else {
                    isel.flush_escaped_vec_slots(out, false);
                    let mem = isel.select_mem_op(src_id, 0);
                    // If the immediately preceding inst was a dead zero-init (`vpxor reg, reg, reg`)
                    // into the exact same register (e.g. `_mm256_setzero_si256()` right before
                    // `_mm256_loadu_si256()`), drop that dead zero-init!
                    if let Some(&MInst::SimdWideXmm {
                        op: Simd128Op::BitXor,
                        dst: pd,
                        lhs: pl,
                        rhs: pr,
                        rhs_mem: None,
                        ..
                    }) = out.last()
                        && pd == reg
                        && pl == reg
                        && pr == reg
                    {
                        out.pop();
                    }
                    out.push(MInst::LoadVecWide { reg, mem, is_512 });
                }
            };
            if let Some(pr) = self.pinned_vec_reg(dsi, dso, is_512) {
                emit_load_or_zero(self, pr, out);
                return;
            }
            if let Some(idx) = self
                .vec_slots
                .iter()
                .position(|e| e.slot_offset == dso && e.is_512 == is_512)
            {
                let dr = self.vec_slots[idx].reg;
                emit_load_or_zero(self, dr, out);
                self.vec_lru = self.vec_lru.wrapping_add(1);
                self.vec_slots[idx].dirty = true;
                self.vec_slots[idx].lru = self.vec_lru;
                return;
            }
            self.flush_overlapping_vec_slots(dso, bytes, out);
            let dr = self.alloc_vec_reg(255, 255, out);
            emit_load_or_zero(self, dr, out);
            self.vec_lru = self.vec_lru.wrapping_add(1);
            self.vec_slots.push(VecCacheEntry {
                slot_id: dsi,
                slot_offset: dso,
                reg: dr,
                is_512,
                is_escaped: self.slot_escaped.get(dsi).copied().unwrap_or(true),
                dirty: true,
                lru: self.vec_lru,
            });
            return;
        }
        let src_r = self.load_vec_operand(src_id, is_512, 255, 0, out);
        if let Some((dsi, dso)) = self.slot_info_of(dst_id) {
            if let Some(pr) = self.pinned_vec_reg(dsi, dso, is_512) {
                if pr != src_r {
                    out.push(MInst::MovVecWide {
                        dst: pr,
                        src: src_r,
                        is_512,
                    });
                }
                return;
            }
            if let Some(idx) = self
                .vec_slots
                .iter()
                .position(|e| e.slot_offset == dso && e.is_512 == is_512)
            {
                let dr = self.vec_slots[idx].reg;
                if dr != src_r {
                    out.push(MInst::MovVecWide {
                        dst: dr,
                        src: src_r,
                        is_512,
                    });
                }
                self.vec_lru = self.vec_lru.wrapping_add(1);
                self.vec_slots[idx].dirty = true;
                self.vec_slots[idx].lru = self.vec_lru;
                return;
            }
            self.flush_overlapping_vec_slots(dso, bytes, out);
            let dr = self.alloc_vec_reg(src_r, 255, out);
            out.push(MInst::MovVecWide {
                dst: dr,
                src: src_r,
                is_512,
            });
            self.vec_lru = self.vec_lru.wrapping_add(1);
            self.vec_slots.push(VecCacheEntry {
                slot_id: dsi,
                slot_offset: dso,
                reg: dr,
                is_512,
                is_escaped: self.slot_escaped.get(dsi).copied().unwrap_or(true),
                dirty: true,
                lru: self.vec_lru,
            });
        } else {
            // Writing to external pointer (e.g. `sret` or slice): flush/invalidate ONLY escaped slots.
            let mem = self.select_mem_op(dst_id, 0);
            out.push(MInst::StoreVecWide {
                mem,
                reg: src_r,
                is_512,
            });
            let dst_alias = self.func.inst(dst_id).alias;
            if dst_alias.is_none() || dst_alias == AliasDomain::SHARED_UNKNOWN {
                self.flush_escaped_vec_slots(out, true);
            }
        }
    }

    fn lower_simd_wide(&mut self, v: ValueId, out: &mut Vec<MInst>) {
        self.invalidate_xmm_cache();
        let rec = self.func.inst(v);
        let (is_512, sop) = crate::ir::decode_simd_wide(rec.aux);
        let ops = self.func.extra_slice(rec.a, rec.b).to_vec();
        if sop.is_bitmask() {
            if let Some(&src_raw) = ops.first() {
                let src_r = self.load_vec_operand(ValueId(src_raw), is_512, 255, 0, out);
                let dst = self.vreg_of(v);
                out.push(MInst::SimdWideXmm {
                    op: sop,
                    dst: 0,
                    lhs: src_r,
                    rhs: 0,
                    rhs_mem: None,
                    is_512,
                    bitmask_dst: Some(Reg::Virt(dst)),
                });
            }
            return;
        }
        if sop == Simd128Op::Splat8 && !is_512 && ops.len() >= 2 {
            let dst_addr = ValueId(ops[0]);
            let val_v = ValueId(ops[1]);
            let mut cur_val = val_v;
            for _ in 0..4 {
                let r = self.func.inst(cur_val);
                match r.op {
                    Opcode::Copy => cur_val = ValueId(r.a),
                    Opcode::Cast
                        if matches!(
                            decode_cast(r.aux),
                            CastKind::IntToInt | CastKind::Transmute
                        ) =>
                    {
                        cur_val = ValueId(r.a);
                    }
                    _ => break,
                }
            }
            let is_zero_splat = match self.func.fact(cur_val) {
                ValueFact::Const(0) => true,
                _ => {
                    let r = self.func.inst(cur_val);
                    r.op == Opcode::Const
                        && matches!(self.func.consts.get(r.aux as usize), Some(ConstData::Scalar(0)))
                }
            };
            let src_reg = if is_zero_splat {
                Reg::Phys(PReg::Rax)
            } else {
                Reg::Virt(self.vreg_of(ValueId(ops[1])))
            };
            let emit_splat = |reg: u8, out: &mut Vec<MInst>| {
                if is_zero_splat {
                    out.push(MInst::SimdWideXmm {
                        op: Simd128Op::BitXor,
                        dst: reg,
                        lhs: reg,
                        rhs: reg,
                        rhs_mem: None,
                        is_512: false,
                        bitmask_dst: None,
                    });
                } else {
                    out.push(MInst::BroadcastVec256 { dst: reg, src: src_reg });
                }
            };
            if let Some((dsi, dso)) = self.slot_info_of(dst_addr) {
                if let Some(pr) = self.pinned_vec_reg(dsi, dso, false) {
                    emit_splat(pr, out);
                    return;
                }
                if let Some(idx) = self
                    .vec_slots
                    .iter()
                    .position(|e| e.slot_offset == dso && !e.is_512)
                {
                    let dr = self.vec_slots[idx].reg;
                    emit_splat(dr, out);
                    self.vec_lru = self.vec_lru.wrapping_add(1);
                    self.vec_slots[idx].dirty = true;
                    self.vec_slots[idx].lru = self.vec_lru;
                    return;
                }
                self.flush_overlapping_vec_slots(dso, 32, out);
                let dr = self.alloc_vec_reg(255, 255, out);
                emit_splat(dr, out);
                self.vec_lru = self.vec_lru.wrapping_add(1);
                self.vec_slots.push(VecCacheEntry {
                    slot_id: dsi,
                    slot_offset: dso,
                    reg: dr,
                    is_512: false,
                    is_escaped: self.slot_escaped.get(dsi).copied().unwrap_or(true),
                    dirty: true,
                    lru: self.vec_lru,
                });
            } else {
                emit_splat(0, out);
                let mem = self.select_mem_op(dst_addr, 0);
                out.push(MInst::StoreVecWide {
                    mem,
                    reg: 0,
                    is_512: false,
                });
                let dst_alias = self.func.inst(dst_addr).alias;
                if dst_alias.is_none() || dst_alias == AliasDomain::SHARED_UNKNOWN {
                    self.flush_escaped_vec_slots(out, true);
                }
            }
            return;
        }
        if ops.len() < 3 {
            return;
        }
        let dst_addr = ValueId(ops[0]);
        let mut lhs_addr = ValueId(ops[1]);
        let mut rhs_addr = ValueId(ops[2]);
        let is_comm = matches!(
            sop,
            Simd128Op::BitAnd
                | Simd128Op::BitOr
                | Simd128Op::BitXor
                | Simd128Op::Add8
                | Simd128Op::Add16
                | Simd128Op::Add32
                | Simd128Op::Add64
                | Simd128Op::CmpEq8
                | Simd128Op::CmpEq16
                | Simd128Op::CmpEq32
                | Simd128Op::CmpEq64
                | Simd128Op::MinU8
                | Simd128Op::MaxU8
                | Simd128Op::MinS8
                | Simd128Op::MaxS8
        );
        // Fold external (non-slot) memory operand directly into VEX/EVEX `rhs_mem`!
        let can_fold_mem = !sop.is_unary_imm_shift()
            && !matches!(
                sop,
                Simd128Op::CmpLtS8
                    | Simd128Op::CmpLtS16
                    | Simd128Op::CmpLtS32
                    | Simd128Op::CmpGtU8
                    | Simd128Op::CmpLtU8
            );
        if can_fold_mem
            && is_comm
            && self.slot_info_of(lhs_addr).is_none()
            && self.slot_info_of(rhs_addr).is_some()
        {
            std::mem::swap(&mut lhs_addr, &mut rhs_addr);
        }
        let lhs_r = self.load_vec_operand(lhs_addr, is_512, 255, 0, out);
        let (rhs_r, rhs_mem) = if sop.is_unary_imm_shift() {
            (lhs_r, None)
        } else if can_fold_mem && self.slot_info_of(rhs_addr).is_none() {
            self.flush_escaped_vec_slots(out, false);
            (0u8, Some(self.select_mem_op(rhs_addr, 0)))
        } else {
            (self.load_vec_operand(rhs_addr, is_512, lhs_r, 1, out), None)
        };
        let bytes = if is_512 { 64 } else { 32 };
        if let Some((dsi, dso)) = self.slot_info_of(dst_addr) {
            if let Some(pr) = self.pinned_vec_reg(dsi, dso, is_512) {
                out.push(MInst::SimdWideXmm {
                    op: sop,
                    dst: pr,
                    lhs: lhs_r,
                    rhs: rhs_r,
                    rhs_mem,
                    is_512,
                    bitmask_dst: None,
                });
                return;
            }
            if let Some(idx) = self
                .vec_slots
                .iter()
                .position(|e| e.slot_offset == dso && e.is_512 == is_512)
            {
                let dr = self.vec_slots[idx].reg;
                out.push(MInst::SimdWideXmm {
                    op: sop,
                    dst: dr,
                    lhs: lhs_r,
                    rhs: rhs_r,
                    rhs_mem,
                    is_512,
                    bitmask_dst: None,
                });
                self.vec_lru = self.vec_lru.wrapping_add(1);
                self.vec_slots[idx].dirty = true;
                self.vec_slots[idx].lru = self.vec_lru;
                return;
            }
            self.flush_overlapping_vec_slots(dso, bytes, out);
            let dr = self.alloc_vec_reg(lhs_r, if rhs_mem.is_some() { 255 } else { rhs_r }, out);
            out.push(MInst::SimdWideXmm {
                op: sop,
                dst: dr,
                lhs: lhs_r,
                rhs: rhs_r,
                rhs_mem,
                is_512,
                bitmask_dst: None,
            });
            self.vec_lru = self.vec_lru.wrapping_add(1);
            self.vec_slots.push(VecCacheEntry {
                slot_id: dsi,
                slot_offset: dso,
                reg: dr,
                is_512,
                is_escaped: self.slot_escaped.get(dsi).copied().unwrap_or(true),
                dirty: true,
                lru: self.vec_lru,
            });
        } else {
            let dr = if matches!(sop, Simd128Op::CmpGtU8 | Simd128Op::CmpLtU8) {
                self.alloc_vec_reg(lhs_r, rhs_r, out)
            } else {
                0
            };
            out.push(MInst::SimdWideXmm {
                op: sop,
                dst: dr,
                lhs: lhs_r,
                rhs: rhs_r,
                rhs_mem,
                is_512,
                bitmask_dst: None,
            });
            let mem = self.select_mem_op(dst_addr, 0);
            out.push(MInst::StoreVecWide {
                mem,
                reg: dr,
                is_512,
            });
            let dst_alias = self.func.inst(dst_addr).alias;
            if dst_alias.is_none() || dst_alias == AliasDomain::SHARED_UNKNOWN {
                self.flush_escaped_vec_slots(out, true);
            }
        }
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

    fn const_u64(&self, mut v: ValueId) -> Option<u64> {
        for _ in 0..4 {
            if let crate::ir::ValueFact::Const(c) = self.func.fact(v) {
                return Some(c);
            }
            let rec = self.func.inst(v);
            match rec.op {
                Opcode::Const => {
                    if let ConstData::Scalar(c) = self.func.consts[rec.aux as usize]
                        && self.is_128_int(self.func.ty(v)).is_none()
                    {
                        return Some(c as u64);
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

    /// Granlund-Montgomery exact constant unsigned division & remainder strength reduction
    /// for `u8`/`u16`/`u32`/`u64` (eliminates slow 30–90 cycle hardware `div` instructions,
    /// e.g., `adler2` `% 65521`, `itoa`/`ryu` `/ 10`, `fastrand`, `hashbrown`).
    #[allow(clippy::too_many_arguments)]
    fn try_lower_unsigned_const_div_rem(
        &mut self,
        dst: VReg,
        lhs: VReg,
        d: u64,
        bits: u8,
        is_rem: bool,
        _ty: kfrc_body::TyId,
        out: &mut Vec<MInst>,
    ) -> bool {
        if d == 0 || bits > 64 {
            return false;
        }
        let x = if bits < 64 {
            self.emit_mask_bits(lhs, bits, out)
        } else {
            lhs
        };
        if d == 1 {
            if is_rem {
                out.push(MInst::MovImm {
                    dst: Reg::Virt(dst),
                    imm: 0,
                });
            } else {
                out.push(MInst::Mov {
                    dst: Reg::Virt(dst),
                    src: Reg::Virt(x),
                });
            }
            return true;
        }
        // Wave E4: Reuse cached quotient `q = x / d` within the same basic block so adjacent
        // `x % d` and `x / d` (e.g. `itoa`/`ryu`) execute ONE magic multiply instead of two!
        if !d.is_power_of_two()
            && let Some(&cached_q) = self.const_div_cache.get(&(lhs, d, bits))
        {
            if is_rem {
                let prod = self.alloc_vreg();
                if let Ok(d32) = i32::try_from(d) {
                    out.push(MInst::AluRI {
                        op: AluOp::Imul,
                        dst: Reg::Virt(prod),
                        lhs: Reg::Virt(cached_q),
                        imm: d32,
                        is_32: bits <= 32,
                    });
                } else {
                    let dv = self.alloc_vreg();
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(dv),
                        imm: d as i64,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::Imul,
                        dst: Reg::Virt(prod),
                        lhs: Reg::Virt(cached_q),
                        rhs: Reg::Virt(dv),
                        is_32: false,
                    });
                }
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(dst),
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(prod),
                    is_32: bits <= 32,
                });
            } else {
                out.push(MInst::Mov {
                    dst: Reg::Virt(dst),
                    src: Reg::Virt(cached_q),
                });
            }
            return true;
        }
        if d.is_power_of_two() {
            if is_rem {
                let mask = d - 1;
                if let Ok(imm32) = i32::try_from(mask) {
                    out.push(MInst::AluRI {
                        op: AluOp::And,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(x),
                        imm: imm32,
                        is_32: bits <= 32,
                    });
                } else {
                    let mv = self.alloc_vreg();
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(mv),
                        imm: mask as i64,
                    });
                    out.push(MInst::AluRR {
                        op: AluOp::And,
                        dst: Reg::Virt(dst),
                        lhs: Reg::Virt(x),
                        rhs: Reg::Virt(mv),
                        is_32: false,
                    });
                }
            } else {
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(dst),
                    lhs: Reg::Virt(x),
                    imm: d.trailing_zeros() as i32,
                    is_32: bits <= 32,
                });
            }
            return true;
        }

        // Helper: emit `x - q * d` into `dst`.
        let emit_rem_from_q = |this: &mut Self, q: VReg, x_reg: VReg, d_val: u64, is_32: bool, out: &mut Vec<MInst>| {
            let prod = this.alloc_vreg();
            if let Ok(imm32) = i32::try_from(d_val) {
                out.push(MInst::AluRI {
                    op: AluOp::Imul,
                    dst: Reg::Virt(prod),
                    lhs: Reg::Virt(q),
                    imm: imm32,
                    is_32,
                });
            } else {
                let dv = this.alloc_vreg();
                out.push(MInst::MovImm {
                    dst: Reg::Virt(dv),
                    imm: d_val as i64,
                });
                out.push(MInst::AluRR {
                    op: AluOp::Imul,
                    dst: Reg::Virt(prod),
                    lhs: Reg::Virt(q),
                    rhs: Reg::Virt(dv),
                    is_32,
                });
            }
            out.push(MInst::AluRR {
                op: AluOp::Sub,
                dst: Reg::Virt(dst),
                lhs: Reg::Virt(x_reg),
                rhs: Reg::Virt(prod),
                is_32,
            });
        };

        if bits <= 32 {
            let max_x = if bits == 32 {
                u64::from(u32::MAX)
            } else {
                (1u64 << bits) - 1
            };
            if d > max_x {
                if is_rem {
                    out.push(MInst::Mov {
                        dst: Reg::Virt(dst),
                        src: Reg::Virt(x),
                    });
                } else {
                    out.push(MInst::MovImm {
                        dst: Reg::Virt(dst),
                        imm: 0,
                    });
                }
                return true;
            }
            let d32 = d as u32;
            let l = d32.ilog2();
            let q_max = u128::from(max_x / d);
            let shift1 = 32 + l;
            let m1 = ((1u128 << shift1) + u128::from(d32 - 1)) / u128::from(d32);
            let e1 = m1 * u128::from(d32) - (1u128 << shift1);
            let q_reg = if is_rem { self.alloc_vreg() } else { dst };
            if (q_max + 1) * e1 < m1 && m1 <= (1u128 << 32) {
                // Fast 2-instruction 64-bit multiply + shift (`q = (x * m1) >> shift1`).
                let mv = self.alloc_vreg();
                out.push(MInst::MovImm {
                    dst: Reg::Virt(mv),
                    imm: m1 as u64 as i64,
                });
                let prod = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Imul,
                    dst: Reg::Virt(prod),
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(mv),
                    is_32: false,
                });
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(q_reg),
                    lhs: Reg::Virt(prod),
                    imm: shift1 as i32,
                    is_32: false,
                });
            } else {
                // Universal exact 64-bit multiply-add-shift (zero overflow because `x + t < 2^33`):
                // `t = (x * m_lo) >> 32; q = (x + t) >> (l + 1)`.
                let shift2 = 33 + l;
                let m2 = ((1u128 << shift2) + u128::from(d32 - 1)) / u128::from(d32);
                let m_lo = (m2 - (1u128 << 32)) as u64;
                let mv = self.alloc_vreg();
                out.push(MInst::MovImm {
                    dst: Reg::Virt(mv),
                    imm: m_lo as i64,
                });
                let prod = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Imul,
                    dst: Reg::Virt(prod),
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(mv),
                    is_32: false,
                });
                let t = self.alloc_vreg();
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(t),
                    lhs: Reg::Virt(prod),
                    imm: 32,
                    is_32: false,
                });
                let sum = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Add,
                    dst: Reg::Virt(sum),
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(t),
                    is_32: false,
                });
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(q_reg),
                    lhs: Reg::Virt(sum),
                    imm: (l + 1) as i32,
                    is_32: false,
                });
            }
            self.const_div_cache.insert((lhs, d, bits), q_reg);
            if is_rem {
                emit_rem_from_q(self, q_reg, x, d, true, out);
            }
            return true;
        }

        // 64-bit unsigned constant division/remainder:
        let l = d.ilog2();
        if l >= 63 {
            // `d > 2^63` -> `q = (x >= d) as u64`, `rem = if x >= d { x - d } else { x }`.
            let dv = self.alloc_vreg();
            out.push(MInst::MovImm {
                dst: Reg::Virt(dv),
                imm: d as i64,
            });
            if !is_rem {
                out.push(MInst::CmpRR {
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(dv),
                    is_32: false,
                });
                out.push(MInst::SetCc {
                    dst: Reg::Virt(dst),
                    cc: CondCode::Ae,
                });
            } else {
                let sub_v = self.alloc_vreg();
                out.push(MInst::AluRR {
                    op: AluOp::Sub,
                    dst: Reg::Virt(sub_v),
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(dv),
                    is_32: false,
                });
                out.push(MInst::CmpRR {
                    lhs: Reg::Virt(x),
                    rhs: Reg::Virt(dv),
                    is_32: false,
                });
                out.push(MInst::CMov {
                    dst: Reg::Virt(dst),
                    cc: CondCode::Ae,
                    src: Reg::Virt(sub_v),
                    fallback: Reg::Virt(x),
                    is_32: false,
                });
            }
            return true;
        }

        let q_max = u128::from(u64::MAX / d);
        let shift1 = 64 + l;
        let m1 = ((1u128 << shift1) + u128::from(d - 1)) / u128::from(d);
        let e1 = m1 * u128::from(d) - (1u128 << shift1);
        let q_reg = if is_rem { self.alloc_vreg() } else { dst };
        if (q_max + 1) * e1 < m1 && m1 <= u128::from(u64::MAX) {
            let mv = self.alloc_vreg();
            out.push(MInst::MovImm {
                dst: Reg::Virt(mv),
                imm: m1 as u64 as i64,
            });
            let hi = if l == 0 { q_reg } else { self.alloc_vreg() };
            out.push(MInst::MulHi {
                dst: Reg::Virt(hi),
                lhs: Reg::Virt(x),
                rhs: Reg::Virt(mv),
                signed: false,
            });
            if l > 0 {
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(q_reg),
                    lhs: Reg::Virt(hi),
                    imm: l as i32,
                    is_32: false,
                });
            }
        } else {
            let shift2 = 65 + l;
            let m2 = ((1u128 << shift2) + u128::from(d - 1)) / u128::from(d);
            let m_lo = (m2 - (1u128 << 64)) as u64;
            let mv = self.alloc_vreg();
            out.push(MInst::MovImm {
                dst: Reg::Virt(mv),
                imm: m_lo as i64,
            });
            let t = self.alloc_vreg();
            out.push(MInst::MulHi {
                dst: Reg::Virt(t),
                lhs: Reg::Virt(x),
                rhs: Reg::Virt(mv),
                signed: false,
            });
            let diff = self.alloc_vreg();
            out.push(MInst::AluRR {
                op: AluOp::Sub,
                dst: Reg::Virt(diff),
                lhs: Reg::Virt(x),
                rhs: Reg::Virt(t),
                is_32: false,
            });
            let half = self.alloc_vreg();
            out.push(MInst::AluRI {
                op: AluOp::Shr,
                dst: Reg::Virt(half),
                lhs: Reg::Virt(diff),
                imm: 1,
                is_32: false,
            });
            let sum = if l == 0 { q_reg } else { self.alloc_vreg() };
            out.push(MInst::AluRR {
                op: AluOp::Add,
                dst: Reg::Virt(sum),
                lhs: Reg::Virt(t),
                rhs: Reg::Virt(half),
                is_32: false,
            });
            if l > 0 {
                out.push(MInst::AluRI {
                    op: AluOp::Shr,
                    dst: Reg::Virt(q_reg),
                    lhs: Reg::Virt(sum),
                    imm: l as i32,
                    is_32: false,
                });
            }
        }
        self.const_div_cache.insert((lhs, d, bits), q_reg);
        if is_rem {
            emit_rem_from_q(self, q_reg, x, d, false, out);
        }
        true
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
