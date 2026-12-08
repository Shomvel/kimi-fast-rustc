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

use kfrc_cfg_ir::abi::{SYSV_ARG_REGS, SYSV_RET_REGS};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, CallingConv, ConstData, Function, JumpTarget, Opcode, Terminator, ValueFact, ValueId,
    decode_binop, decode_cast, decode_float_intrinsic, decode_simd128, decode_unop,
};

pub use crate::mir::{AluOp, CondCode, MBlock, MFunc, MInst, MemOp, PReg, Reg, VReg};

/// Lower a verified Layout-stage `Function` directly into x86-64 `MFunc` (no Cranelift!).
pub fn select_instructions(func: &Function) -> MFunc {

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
        entry_bindings: HashMap::default(),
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
        loop_vec_reload_tramps: HashMap::default(),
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
                let (is_512, _) = kfrc_cfg_ir::ir::decode_simd_wide(rec.aux);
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
    let (slot_escaped, slot_dead_at_block_exit, max_local_slot_align) =
        assign_colored_slot_offsets(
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
                        let preg = PReg::from_u8(pr);
                        isel.reg_hints.insert(vr, preg);
                        isel.entry_bindings.insert(vr, preg);
                    }
                    abi_reg_idx += 1;
                }
                let hi = isel.alloc_vreg();
                isel.val_to_vreg_hi[pv.index()] = Some(hi);
                if !p[1].is_float {
                    if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                        let preg = PReg::from_u8(pr);
                        isel.reg_hints.insert(hi, preg);
                        isel.entry_bindings.insert(hi, preg);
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
                        let preg = PReg::from_u8(pr);
                        isel.reg_hints.insert(vr, preg);
                        isel.entry_bindings.insert(vr, preg);
                    }
                    abi_reg_idx += 1;
                }
                if let Some(l1) = cast.lanes[1] {
                    let hi = isel.alloc_vreg();
                    isel.val_to_vreg_hi[pv.index()] = Some(hi);
                    if !l1.is_float {
                        if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                            let preg = PReg::from_u8(pr);
                            isel.reg_hints.insert(hi, preg);
                            isel.entry_bindings.insert(hi, preg);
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
                    let preg = PReg::from_u8(pr);
                    isel.reg_hints.insert(vr, preg);
                    isel.entry_bindings.insert(vr, preg);
                }
                abi_reg_idx += 1;
                let hi = isel.alloc_vreg();
                isel.val_to_vreg_hi[pv.index()] = Some(hi);
                if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                    let preg = PReg::from_u8(pr);
                    isel.reg_hints.insert(hi, preg);
                    isel.entry_bindings.insert(hi, preg);
                }
                abi_reg_idx += 1;
            }
            PassMode::Direct if isel.is_128_int(func.ty(pv)).is_some() => {
                if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                    let preg = PReg::from_u8(pr);
                    isel.reg_hints.insert(vr, preg);
                    isel.entry_bindings.insert(vr, preg);
                }
                abi_reg_idx += 1;
                let hi = isel.alloc_vreg();
                isel.val_to_vreg_hi[pv.index()] = Some(hi);
                if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                    let preg = PReg::from_u8(pr);
                    isel.reg_hints.insert(hi, preg);
                    isel.entry_bindings.insert(hi, preg);
                }
                abi_reg_idx += 1;
            }
            _ => {
                if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                    let preg = PReg::from_u8(pr);
                    isel.reg_hints.insert(vr, preg);
                    isel.entry_bindings.insert(vr, preg);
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

    let func_allows_avx = func.target_features.allows_avx();
    let ret_is_wide_vec = matches!(func.abi.ret, PassMode::Vector { bytes } if bytes > 16);
    let mut mfunc = MFunc {
        symbol: func.symbol.clone(),
        blocks: mblocks,
        vreg_count: isel.next_vreg,
        vreg_classes: vec![kfrc_cfg_regalloc::RegClass::Int; isel.next_vreg as usize],
        remat_consts: isel.remat_consts,
        reg_hints: isel.reg_hints,
        entry_bindings: isel.entry_bindings,
        local_frame_bytes: isel.local_frame_bytes,
        used_callee_saved: Vec::new(),
        total_frame_bytes: align_up(isel.local_frame_bytes, 16),
        has_calls: isel.has_calls,
        rbp_as_gpr: false,
        target_features: func.target_features.clone(),
        func_allows_avx,
        ret_is_wide_vec,
        max_local_slot_align,
        dynamic_realign_outgoing_bytes: 0,
    };
    eliminate_dead_vreg_defs(&mut mfunc);
    merge_identical_tail_blocks(&mut mfunc);
    mfunc
}


mod block;
mod call;
mod inline_asm;
mod inst;
mod mem;
mod terminator;
mod int128;
mod simd;
mod slots;
mod xmm;

use self::slots::*;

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
    entry_bindings: HashMap<VReg, PReg>,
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
    loop_vec_reload_tramps: HashMap<(usize, u32), u32>,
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

#[derive(Clone, Copy, Debug)]
struct LoopVecRoLoad {
    base: ValueId,
    byte_off: i32,
    reg: u8,
    is_512: bool,
}

#[derive(Clone, Debug)]
struct LoopVecPlan {
    hot_blocks: HashSet<BlockId>,
    slots: Vec<LoopVecSlot>,
    ro_loads: Vec<LoopVecRoLoad>,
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
