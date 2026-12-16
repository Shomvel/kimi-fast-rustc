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
//! 4. **Unified Bank-0 (GPR) + Bank-1 (`Float`/`Vec128`) Virtualization**: Scalar floats and
//!    128-bit SIMD values live natively in Bank-1 SSA `VReg`s allocated by Wimmer.

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{
    BinaryOp, BitCountKind, CastKind, FloatIntrinsic, FunctionAbi, FunnelDirection,
    IntegerIntrinsic, PassMode, ScalarAbi, Simd128Op, TypeOracle, TypeShape, UnaryOp,
};
use kfrc_cfg_ir::LirFunction;
use kfrc_cfg_ir::ir::{
    BlockId, CallingConv, ConstData, Function, JumpTarget, Opcode, Terminator, ValueFact, ValueId,
    decode_binop, decode_cast, decode_float_intrinsic, decode_simd128, decode_unop,
};
use kfrc_cfg_regalloc::RegClass;

pub use crate::mir::{
    AluOp, CallStackArg, CondCode, MBlock, MFunc, MInst, MemOp, PReg, Reg, VReg, XmmOperand, XmmReg,
};

/// Physical x86-64 System V GPR ABI register sequences.
pub const SYSV_ARG_REGS: [u8; 6] = [7, 6, 2, 1, 8, 9]; // rdi, rsi, rdx, rcx, r8, r9
pub const SYSV_RET_REGS: [u8; 2] = [0, 2]; // rax, rdx
/// Pillar 2 `WideMultiRegReturn` GPR return sequence (up to 6 GPRs = 48B direct return).
pub const WIDE_RET_REGS: [u8; 6] = [0, 2, 1, 6, 7, 8]; // rax, rdx, rcx, rsi, rdi, r8

/// Lower a verified, sealed L2 [`LirFunction`] directly into x86-64 `MFunc` (no Cranelift!).
pub fn select_instructions(func: &LirFunction) -> MFunc {
    let func: &Function = func;
    let flags = func.compute_flags();
    let mut isel = IselCtx {
        func,
        val_to_vreg: vec![None; func.num_insts()],
        val_to_vreg_hi: vec![None; func.num_insts()],
        slot_offsets: Vec::with_capacity(func.slots.len()),
        shared_stack_bytes: false,
        next_vreg: 0,
        vreg_classes: Vec::new(),
        next_synth_label: func.blocks.len() as u32,
        extra_blocks: Vec::new(),
        remat_consts: HashMap::default(),
        reg_hints: HashMap::default(),
        entry_bindings: HashMap::default(),
        entry_bindings_xmm: HashMap::default(),
        local_frame_bytes: 0,
        max_local_slot_align: 8,
        has_calls: false,
        narrow_written_slots: HashSet::default(),
        cur_block: BlockId(0),
        loop_copy_budget: 3 * 128,
        const_div_cache: HashMap::default(),
        rodata_xmm_cache: HashMap::default(),
        u128_hi_dead: HashSet::default(),
        pair_loads: Vec::new(),
        wide_sret_slot: None,
        wide_edges: Default::default(),
    };

    // Order blocks: HOT blocks first in RPO, COLD blocks pushed to the tail!
    let rpo = func.compute_rpo();

    // Pillar 2 `WideMultiRegReturn`: for 24..=48B `sret` returns (both normalized
    // `PlaceAddress` MIR returns and raw `PassMode::Indirect`), allocate a callee-local stack
    // buffer instead of taking an `sret` pointer in `param 0` (`%rdi`), and load
    // `WIDE_RET_REGS[0..gprs]` at every `Terminator::Return`.
    if let CallingConv::WideMultiRegReturn { gprs, xmms: 0 } = func.calling_conv
        && (3..=6).contains(&gprs)
        && kfrc_cfg_ir::abi::sret_return_size(func) == Some(u64::from(gprs) * 8)
    {
        // The ABI is known now. The offset depends on which buffers survive.
        isel.wide_sret_slot = Some((0, gprs));
    }

    // Pre-allocate VRegs for all entry parameters and block params so cross-block uses resolve.
    // Enforce SysV AMD64 psABI §3.2.3 all-or-nothing register allocation for 2-lane args (L17 #2).
    let mut abi_reg_idx = 0usize;
    let mut abi_xmm_idx = 0u8;
    for (i, &pv) in func.param_values.iter().enumerate() {
        if i == 0 && isel.wide_sret_slot.is_some() {
            let vr = isel.alloc_vreg();
            isel.val_to_vreg[pv.index()] = Some(vr);
            continue;
        }
        let mode = func.abi.args.get(i).copied().unwrap_or(PassMode::Direct);
        match mode {
            PassMode::Ignore | PassMode::IndirectOnStack => {
                // `IndirectOnStack` does NOT consume a GPR register; it is materialized via
                // `Lea [rbp + 16 + off]` at entry.
                let vr = isel.alloc_vreg();
                isel.val_to_vreg[pv.index()] = Some(vr);
            }
            PassMode::DirectScalar(ScalarAbi { is_float: true, .. }) => {
                if isel.is_float_val(pv) {
                    let vr = isel.alloc_xmm_vreg(RegClass::Float);
                    isel.val_to_vreg[pv.index()] = Some(vr);
                    if abi_xmm_idx < 8 {
                        isel.entry_bindings_xmm.insert(vr, XmmReg(abi_xmm_idx));
                        abi_xmm_idx += 1;
                    }
                } else {
                    // Transparent GPR wrapper (e.g. `struct Meters(f64)`): homed in Bank-0 GPR.
                    let vr = isel.alloc_vreg();
                    isel.val_to_vreg[pv.index()] = Some(vr);
                    if abi_xmm_idx < 8 {
                        abi_xmm_idx += 1;
                    }
                }
            }
            PassMode::Vector { bytes } => {
                if let Some(cls) = isel.vec_class_of_ty(func.ty(pv)) {
                    let xv = isel.alloc_xmm_vreg(cls);
                    isel.val_to_vreg[pv.index()] = Some(xv);
                    if abi_xmm_idx < 8 {
                        isel.entry_bindings_xmm.insert(xv, XmmReg(abi_xmm_idx));
                        abi_xmm_idx += 1;
                    }
                } else if bytes == 16 {
                    // Legacy non-`TypeShape::Simd` 16B param passed as `Vector { bytes: 16 }`:
                    // receives into Bank-0 `(lo, hi)` unpacked from `xmm` at entry.
                    let vr = isel.alloc_vreg();
                    let hi = isel.alloc_vreg();
                    isel.val_to_vreg[pv.index()] = Some(vr);
                    isel.val_to_vreg_hi[pv.index()] = Some(hi);
                    if abi_xmm_idx < 8 {
                        abi_xmm_idx += 1;
                    }
                } else {
                    let cls = if bytes >= 64 {
                        RegClass::Vec512
                    } else if bytes >= 32 {
                        RegClass::Vec256
                    } else {
                        RegClass::Vec128
                    };
                    let xv = isel.alloc_xmm_vreg(cls);
                    isel.val_to_vreg[pv.index()] = Some(xv);
                    if abi_xmm_idx < 8 {
                        isel.entry_bindings_xmm.insert(xv, XmmReg(abi_xmm_idx));
                        abi_xmm_idx += 1;
                    }
                }
            }
            pair @ (PassMode::Pair | PassMode::ScalarPair(_)) => {
                let lo = isel.alloc_vreg();
                let hi = isel.alloc_vreg();
                isel.val_to_vreg[pv.index()] = Some(lo);
                isel.val_to_vreg_hi[pv.index()] = Some(hi);
                let locations = abi::pair_arg_locs(pair, &mut abi_reg_idx, &mut abi_xmm_idx);
                for (v, (_, loc)) in [lo, hi].into_iter().zip(locations) {
                    if let abi::PairArgLoc::Gpr(preg) = loc {
                        isel.reg_hints.insert(v, preg);
                        isel.entry_bindings.insert(v, preg);
                    }
                }
            }
            PassMode::Cast(cast) => {
                let vr = isel.alloc_vreg();
                isel.val_to_vreg[pv.index()] = Some(vr);
                let hi_opt = cast.lanes[1].map(|_| {
                    let hi = isel.alloc_vreg();
                    isel.val_to_vreg_hi[pv.index()] = Some(hi);
                    hi
                });
                let mut need_gpr = 0usize;
                let mut need_xmm = 0usize;
                for l in cast.lanes.into_iter().flatten() {
                    if l.is_float {
                        need_xmm += 1;
                    } else {
                        need_gpr += 1;
                    }
                }
                if abi_reg_idx + need_gpr <= SYSV_ARG_REGS.len()
                    && usize::from(abi_xmm_idx) + need_xmm <= 8
                {
                    if let Some(l0) = cast.lanes[0] {
                        if l0.is_float {
                            abi_xmm_idx += 1;
                        } else {
                            let preg = PReg::from_u8(SYSV_ARG_REGS[abi_reg_idx]);
                            isel.reg_hints.insert(vr, preg);
                            isel.entry_bindings.insert(vr, preg);
                            abi_reg_idx += 1;
                        }
                    }
                    if let Some(l1) = cast.lanes[1] {
                        if l1.is_float {
                            abi_xmm_idx += 1;
                        } else if let Some(hi) = hi_opt {
                            let preg = PReg::from_u8(SYSV_ARG_REGS[abi_reg_idx]);
                            isel.reg_hints.insert(hi, preg);
                            isel.entry_bindings.insert(hi, preg);
                            abi_reg_idx += 1;
                        }
                    }
                }
            }
            PassMode::DirectScalar(ScalarAbi {
                is_float: false,
                bits: 128,
                ..
            }) => {
                let vr = isel.alloc_vreg();
                let hi = isel.alloc_vreg();
                isel.val_to_vreg[pv.index()] = Some(vr);
                isel.val_to_vreg_hi[pv.index()] = Some(hi);
                if abi_reg_idx + 2 <= SYSV_ARG_REGS.len() {
                    let p0 = PReg::from_u8(SYSV_ARG_REGS[abi_reg_idx]);
                    let p1 = PReg::from_u8(SYSV_ARG_REGS[abi_reg_idx + 1]);
                    isel.reg_hints.insert(vr, p0);
                    isel.entry_bindings.insert(vr, p0);
                    isel.reg_hints.insert(hi, p1);
                    isel.entry_bindings.insert(hi, p1);
                    abi_reg_idx += 2;
                }
            }
            PassMode::Direct if isel.is_128_int(func.ty(pv)).is_some() => {
                let vr = isel.alloc_vreg();
                let hi = isel.alloc_vreg();
                isel.val_to_vreg[pv.index()] = Some(vr);
                isel.val_to_vreg_hi[pv.index()] = Some(hi);
                if abi_reg_idx + 2 <= SYSV_ARG_REGS.len() {
                    let p0 = PReg::from_u8(SYSV_ARG_REGS[abi_reg_idx]);
                    let p1 = PReg::from_u8(SYSV_ARG_REGS[abi_reg_idx + 1]);
                    isel.reg_hints.insert(vr, p0);
                    isel.entry_bindings.insert(vr, p0);
                    isel.reg_hints.insert(hi, p1);
                    isel.entry_bindings.insert(hi, p1);
                    abi_reg_idx += 2;
                }
            }
            _ => {
                let vr = isel.alloc_vreg();
                isel.val_to_vreg[pv.index()] = Some(vr);
                if let Some(&pr) = SYSV_ARG_REGS.get(abi_reg_idx) {
                    let preg = PReg::from_u8(pr);
                    isel.reg_hints.insert(vr, preg);
                    isel.entry_bindings.insert(vr, preg);
                    abi_reg_idx += 1;
                }
            }
        }
    }

    for block in &func.blocks {
        for &bp in &block.params {
            if isel.is_float_val(bp) {
                let vr = isel.alloc_xmm_vreg(RegClass::Float);
                isel.val_to_vreg[bp.index()] = Some(vr);
            } else if let Some(cls) = isel.vec_class_of_ty(func.ty(bp)) {
                let xv = isel.alloc_xmm_vreg(cls);
                isel.val_to_vreg[bp.index()] = Some(xv);
            } else {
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
    }

    isel.prepare_wide_edges(&rpo);

    // Assign frame offsets to live materialized StackSlots using interval coloring so
    // non-overlapping local temporaries share `[rbp - off]` slots (keeping offsets in disp8!).
    (isel.max_local_slot_align, isel.shared_stack_bytes) = assign_colored_slot_offsets(
        func,
        &rpo,
        &isel.wide_edges.dead_addrs,
        &mut isel.slot_offsets,
        &mut isel.local_frame_bytes,
        (flags.has(kfrc_cfg_ir::ir::FuncFlags::HAS_SIMD)
            || flags.has(kfrc_cfg_ir::ir::FuncFlags::HAS_COPY_BYTES))
            .then_some(&mut isel.narrow_written_slots),
    );

    if let Some((offset, gprs)) = &mut isel.wide_sret_slot
        && !isel.wide_edges.direct_sret
    {
        isel.local_frame_bytes = align_up(isel.local_frame_bytes, 8) + u32::from(*gprs) * 8;
        *offset = -(isel.local_frame_bytes as i32);
    }
    // Select in dominance order, lay out in hot/cold order. A cold hint
    // can mark a loop preheader without marking the loop. Selecting the
    // loop first would use unbound aliases (notably both PackWords lanes).
    // Each stream looks ahead to its actual fallthrough in the final layout.
    let rest = rpo.iter().copied().skip(1);
    let mut hot = rest.clone().filter(|bb| !func.blocks[bb.index()].infrequent());
    let mut cold = rest.filter(|bb| func.blocks[bb.index()].infrequent()).peekable();
    let first_cold = cold.peek().copied();
    let mut cold_blocks = Vec::new();
    let mut mblocks = Vec::with_capacity(rpo.len());
    let func_allows_avx = func.target_features.allows_avx();
    for (pos, &bb) in rpo.iter().enumerate() {
        // Keep the ABI entry first even if the entire function is cold.
        let (stream, fallthrough) = if pos != 0 && func.blocks[bb.index()].infrequent() {
            cold.next();
            (&mut cold_blocks, cold.peek().copied())
        } else {
            (&mut mblocks, hot.next().or(first_cold))
        };
        let mut mb = isel.lower_block(bb, pos == 0, fallthrough);
        // Backend v3 M5 (S6): when a baseline function (`!func_allows_avx`) exits a
        // CPUID-guarded AVX2 block (`required_features & AVX2 != 0`) back to baseline
        // blocks (`required_features == 0`), insert `vzeroupper` ONLY on that AVX2 exit
        // edge so AVX-SSE transition penalties are eliminated while non-AVX2 CPUs never
        // execute `vzeroupper` (`#UD`-free fallback!).
        let bb_req = func.blocks[bb.index()].required_features;
        if !func_allows_avx
            && (bb_req
                & (kfrc_cfg_ir::target_features::TargetFeatureSet::AVX
                    | kfrc_cfg_ir::target_features::TargetFeatureSet::AVX2
                    | kfrc_cfg_ir::target_features::TargetFeatureSet::AVX512F))
                != 0
        {
            let mut exits_to_baseline = false;
            let mut stays_in_avx = false;
            match &func.blocks[bb.index()].term {
                Terminator::Return(_) => exits_to_baseline = true,
                term => term.for_each_target(|t| {
                    if func.blocks[t.block.index()].required_features == 0 {
                        exits_to_baseline = true;
                    } else {
                        stays_in_avx = true;
                    }
                }),
            }
            if exits_to_baseline && !stays_in_avx {
                let insert_pos = mb
                    .insts
                    .iter()
                    .rposition(|i| {
                        !matches!(
                            i,
                            MInst::Jmp { .. }
                                | MInst::Jcc { .. }
                                | MInst::Ret { .. }
                                | MInst::TailCallDirect { .. }
                                | MInst::Trap
                        )
                    })
                    .map_or(0, |idx| idx + 1);
                mb.insts.insert(insert_pos, MInst::VZeroUpper);
            }
        }
        stream.push(mb);
        // Trampolines can fall through to the following real block.
        stream.append(&mut isel.extra_blocks);
    }
    mblocks.append(&mut cold_blocks);

    debug_assert_eq!(isel.vreg_classes.len(), isel.next_vreg as usize);
    let ret_is_wide_vec = matches!(func.abi.ret, PassMode::Vector { bytes } if bytes > 16);
    let mut mfunc = MFunc {
        symbol: func.symbol.clone(),
        blocks: mblocks,
        vreg_count: isel.next_vreg,
        vreg_classes: isel.vreg_classes,
        remat_consts: isel.remat_consts,
        reg_hints: isel.reg_hints,
        entry_bindings: isel.entry_bindings,
        entry_bindings_xmm: isel.entry_bindings_xmm,
        local_frame_bytes: isel.local_frame_bytes,
        used_callee_saved: Vec::new(),
        total_frame_bytes: align_up(isel.local_frame_bytes, 16),
        has_calls: isel.has_calls,
        rbp_as_gpr: false,
        target_features: func.target_features.clone(),
        func_allows_avx,
        ret_is_wide_vec,
        max_local_slot_align: isel.max_local_slot_align,
        outgoing_stack_bytes: 0,
        calling_conv: func.calling_conv,
        is_nounwind: func.is_nounwind,
        section_tier: func.compile_tier.section_tier(),
    };
    eliminate_dead_vreg_defs(&mut mfunc, &isel.pair_loads);
    merge_identical_tail_blocks(&mut mfunc);
    mfunc
}

mod abi;
mod block;
mod call;
mod inline_asm;
mod inst;
mod int128;
mod match_dag;
mod mem;
#[cfg(test)]
mod pair_load_tests;
mod simd;
mod slots;
mod terminator;
mod switch;
mod value_switch;
mod wide_edges;

use self::slots::*;

struct IselCtx<'a> {
    func: &'a Function,
    val_to_vreg: Vec<Option<VReg>>,
    /// Optional second word VReg for `PackWords` / `ScalarPair` / `DualChannelResult` values.
    val_to_vreg_hi: Vec<Option<VReg>>,
    slot_offsets: Vec<i32>,
    shared_stack_bytes: bool,
    next_vreg: u32,
    vreg_classes: Vec<RegClass>,
    next_synth_label: u32,
    extra_blocks: Vec<MBlock>,
    remat_consts: HashMap<VReg, i64>,
    reg_hints: HashMap<VReg, PReg>,
    entry_bindings: HashMap<VReg, PReg>,
    entry_bindings_xmm: HashMap<VReg, XmmReg>,
    local_frame_bytes: u32,
    max_local_slot_align: u32,
    has_calls: bool,
    narrow_written_slots: HashSet<usize>,
    cur_block: BlockId,
    /// Extra bytes of fixed-size stack copies to inline per function.
    loop_copy_budget: u64,
    /// Per-block SSA quotient cache `(lhs_vreg, divisor, bits, signed) -> q_vreg` so adjacent
    /// `x % d` and `x / d` (e.g. `itoa`/`ryu`/`humantime`) share ONE magic multiply!
    const_div_cache: HashMap<(VReg, u64, u8, bool), VReg>,
    /// Per-block read-only `.rodata` 16B XMM load cache `(symbol, byte_offset) -> xmm_vreg`
    /// (cleared at block entry and across calls) so repeated `.rodata` copies (e.g. `[CONST; N]`)
    /// load each 16B chunk once and store directly from XMM registers.
    rodata_xmm_cache: HashMap<(kfrc_cfg_ir::ir::SymbolId, i64), VReg>,
    /// Per-block 128-bit values whose sole uses truncate to `<= 64` bits (upper limb dead).
    u128_hi_dead: HashSet<ValueId>,
    // VRegs that come from an unpinned, fully split two-word load.
    pair_loads: Vec<bool>,
    /// Pillar 2 `WideMultiRegReturn`: callee-local `(rbp_neg_offset, gprs)` replacing `sret` param 0.
    wide_sret_slot: Option<(i32, u8)>,
    wide_edges: wide_edges::WideEdges,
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
