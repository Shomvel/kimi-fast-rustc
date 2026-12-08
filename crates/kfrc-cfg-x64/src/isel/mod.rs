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
use kfrc_cfg_ir::abi::{SYSV_ARG_REGS, SYSV_RET_REGS};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, CallingConv, ConstData, Function, JumpTarget, Opcode, Terminator, ValueFact, ValueId,
    decode_binop, decode_cast, decode_float_intrinsic, decode_simd128, decode_unop,
};
use kfrc_cfg_regalloc::RegClass;

pub use crate::mir::{
    AluOp, CondCode, MBlock, MFunc, MInst, MemOp, PReg, Reg, VReg, XmmOperand, XmmReg,
};

/// Lower a verified Layout-stage `Function` directly into x86-64 `MFunc` (no Cranelift!).
pub fn select_instructions(func: &Function) -> MFunc {
    let mut isel = IselCtx {
        func,
        val_to_vreg: vec![None; func.insts.len()],
        val_to_vreg_hi: vec![None; func.insts.len()],
        val_to_vec128_vreg: vec![None; func.insts.len()],
        vec128_vals: HashSet::default(),
        slot_offsets: Vec::with_capacity(func.slots.len()),
        slot_escaped: Vec::new(),
        slot_dead_at_block_exit: Vec::new(),
        next_vreg: 0,
        vreg_classes: Vec::new(),
        next_synth_label: func.blocks.len() as u32,
        extra_blocks: Vec::new(),
        remat_consts: HashMap::default(),
        reg_hints: HashMap::default(),
        entry_bindings: HashMap::default(),
        entry_bindings_xmm: HashMap::default(),
        local_frame_bytes: 0,
        has_calls: false,
        narrow_written_slots: HashSet::default(),
        cur_block_is_cold: false,
        cur_inst_pos: 0,
        uses_avx2: false,
        uses_avx512: false,
        vec_slots: Vec::new(),
        vec_slot_last_use: HashMap::default(),
        vec_lru: 0,
        loop_vec_plans: Vec::new(),
        block_to_vec_plan: HashMap::default(),
        preheader_to_vec_plan: HashMap::default(),
        cur_loop_vec_plan: None,
        loop_wb_tramps: HashMap::default(),
        loop_vec_reload_tramps: HashMap::default(),
        const_div_cache: HashMap::default(),
        tail_blocks: Vec::new(),
    };

    let mut has_simd128 = false;
    let mut has_float = false;
    for &pv in &func.param_values {
        if matches!(func.types.shape(func.ty(pv)), TypeShape::Float { .. }) {
            has_float = true;
        }
    }
    for block in &func.blocks {
        for &bp in &block.params {
            if matches!(func.types.shape(func.ty(bp)), TypeShape::Float { .. }) {
                has_float = true;
            }
        }
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            if matches!(func.types.shape(func.ty(v)), TypeShape::Float { .. }) {
                has_float = true;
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
    let has_vec128_abi = func
        .abi
        .args
        .iter()
        .any(|m| matches!(m, PassMode::Vector { bytes: 16 }))
        || matches!(func.abi.ret, PassMode::Vector { bytes: 16 })
        || func.callees.iter().any(|c| {
            c.abi
                .args
                .iter()
                .any(|m| matches!(m, PassMode::Vector { bytes: 16 }))
                || matches!(c.abi.ret, PassMode::Vector { bytes: 16 })
        })
        || func.indirect_abis.iter().any(|a| {
            a.args
                .iter()
                .any(|m| matches!(m, PassMode::Vector { bytes: 16 }))
                || matches!(a.ret, PassMode::Vector { bytes: 16 })
        });
    if has_simd128 || has_vec128_abi {
        isel.vec128_vals = compute_vec128_values(func);
        isel.narrow_written_slots = compute_narrow_written_slots(func);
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

    // Transitional Stage 2a guard: legacy `LoopVecPlan` (deleted in Stage 2b) pins physical
    // `ymm5..15` across loop iterations, so only enable it when the function has no Bank-1
    // (`Float` / `Vec128`) virtual live ranges that could conflict with fixed `ymm` pins.
    let has_bank1_work = has_float || has_simd128 || !isel.vec128_vals.is_empty();
    if (isel.uses_avx2 || isel.uses_avx512) && !has_bank1_work {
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

    // Pre-allocate VRegs for all entry parameters and block params so cross-block uses resolve.
    // Enforce SysV AMD64 psABI §3.2.3 all-or-nothing register allocation for 2-lane args (L17 #2).
    let mut abi_reg_idx = 0usize;
    let mut abi_xmm_idx = 0u8;
    for (i, &pv) in func.param_values.iter().enumerate() {
        let mode = func.abi.args.get(i).copied().unwrap_or(PassMode::Direct);
        match mode {
            PassMode::Ignore => {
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
            PassMode::Vector { bytes: 16 } => {
                let xv = isel.alloc_xmm_vreg(RegClass::Vec128);
                isel.val_to_vec128_vreg[pv.index()] = Some(xv);
                if abi_xmm_idx < 8 {
                    isel.entry_bindings_xmm.insert(xv, XmmReg(abi_xmm_idx));
                    abi_xmm_idx += 1;
                }
            }
            PassMode::ScalarPair(p) => {
                let vr = isel.alloc_vreg();
                let hi = isel.alloc_vreg();
                isel.val_to_vreg[pv.index()] = Some(vr);
                isel.val_to_vreg_hi[pv.index()] = Some(hi);
                let need_xmm = usize::from(p[0].is_float) + usize::from(p[1].is_float);
                let need_gpr = 2 - need_xmm;
                if abi_reg_idx + need_gpr <= SYSV_ARG_REGS.len()
                    && usize::from(abi_xmm_idx) + need_xmm <= 8
                {
                    if p[0].is_float {
                        abi_xmm_idx += 1;
                    } else {
                        let preg = PReg::from_u8(SYSV_ARG_REGS[abi_reg_idx]);
                        isel.reg_hints.insert(vr, preg);
                        isel.entry_bindings.insert(vr, preg);
                        abi_reg_idx += 1;
                    }
                    if p[1].is_float {
                        abi_xmm_idx += 1;
                    } else {
                        let preg = PReg::from_u8(SYSV_ARG_REGS[abi_reg_idx]);
                        isel.reg_hints.insert(hi, preg);
                        isel.entry_bindings.insert(hi, preg);
                        abi_reg_idx += 1;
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
            PassMode::Pair
            | PassMode::DirectScalar(ScalarAbi {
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
            } else if isel.is_vec128_val(bp) {
                let xv = isel.alloc_xmm_vreg(RegClass::Vec128);
                isel.val_to_vec128_vreg[bp.index()] = Some(xv);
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

    debug_assert_eq!(isel.vreg_classes.len(), isel.next_vreg as usize);
    let func_allows_avx = func.target_features.allows_avx();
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
        max_local_slot_align,
        dynamic_realign_outgoing_bytes: 0,
    };
    eliminate_dead_vreg_defs(&mut mfunc);
    merge_identical_tail_blocks(&mut mfunc);
    mfunc
}

/// Pre-scan 128-bit SIMD values (before Stage 2b introduces `TypeShape::Simd`) so every
/// `Simd128` result, `PassMode::Vector { bytes: 16 }` param/call-ret, 16-byte `Load` feeding
/// `Simd128`, and 16-byte `BlockParam` / `Copy` / `Transmute` / `Select` along a `Simd128`
/// def-use chain lives natively in a Bank-1 `RegClass::Vec128` SSA VReg.
fn compute_vec128_values(func: &Function) -> HashSet<ValueId> {
    let mut set: HashSet<ValueId> = HashSet::default();
    let is_size_16 = |v: ValueId| -> bool {
        v.is_valid()
            && v.index() < func.insts.len()
            && func
                .types
                .size_align(func.ty(v))
                .is_some_and(|sa| sa.size == 16)
    };
    let can_home_vec128_backward = |v: ValueId| -> bool {
        if !is_size_16(v) {
            return false;
        }
        let rec = func.inst(v);
        if rec.is_dead() {
            return false;
        }
        match rec.op {
            Opcode::Load | Opcode::BlockParam | Opcode::Copy | Opcode::Opaque | Opcode::Select => {
                true
            }
            Opcode::Cast => matches!(
                decode_cast(rec.aux),
                CastKind::Transmute | CastKind::PtrToPtr
            ),
            Opcode::MakeAggregate => {
                let slice = func.extra_slice(rec.a, rec.b);
                let non_zst = slice
                    .iter()
                    .filter(|&&raw| {
                        func.types
                            .size_align(func.ty(ValueId(raw)))
                            .is_none_or(|sa| sa.size > 0)
                    })
                    .count();
                non_zst == 1
            }
            Opcode::ExtractWord => rec.aux == 0,
            _ => false,
        }
    };

    // 1. Seed from `PassMode::Vector { bytes: 16 }` params.
    for (i, &pv) in func.param_values.iter().enumerate() {
        if func.abi.args.get(i) == Some(&PassMode::Vector { bytes: 16 }) {
            set.insert(pv);
        }
    }

    // 2. Seed from `Simd128` instructions, `Vector(16)` calls/returns, and their direct 16B inputs.
    for block in &func.blocks {
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Simd128 => {
                    let sop = decode_simd128(rec.aux);
                    if !sop.is_bitmask() {
                        set.insert(v);
                    }
                    let ops = func.extra_slice(rec.a, rec.b);
                    for (oi, &raw) in ops.iter().enumerate() {
                        if (oi == 0 && sop.splat_bits().is_some())
                            || (oi == 1 && sop.is_shift_i32())
                        {
                            continue;
                        }
                        let op_v = ValueId(raw);
                        if can_home_vec128_backward(op_v) {
                            set.insert(op_v);
                        }
                    }
                }
                Opcode::Call => {
                    let callee = &func.callees[rec.aux as usize];
                    if matches!(callee.abi.ret, PassMode::Vector { bytes: 16 }) {
                        set.insert(v);
                    }
                    let args = func.extra_slice(rec.a, rec.b);
                    for (ai, &raw) in args.iter().enumerate() {
                        if callee.abi.args.get(ai) == Some(&PassMode::Vector { bytes: 16 }) {
                            let av = ValueId(raw);
                            if can_home_vec128_backward(av) {
                                set.insert(av);
                            }
                        }
                    }
                }
                Opcode::CallIndirect => {
                    if let Some(abi) = func.indirect_abis.get(rec.aux as usize) {
                        if matches!(abi.ret, PassMode::Vector { bytes: 16 }) {
                            set.insert(v);
                        }
                        let slice = func.extra_slice(rec.a, rec.b);
                        for (ai, &raw) in slice.iter().skip(1).enumerate() {
                            if abi.args.get(ai) == Some(&PassMode::Vector { bytes: 16 }) {
                                let av = ValueId(raw);
                                if can_home_vec128_backward(av) {
                                    set.insert(av);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if let Terminator::Return(Some(rv)) = block.term
            && matches!(func.abi.ret, PassMode::Vector { bytes: 16 })
            && can_home_vec128_backward(rv)
        {
            set.insert(rv);
        }
    }

    if set.is_empty() {
        return set;
    }

    // 3. Fixpoint propagate forward & backward through 16-byte transparent ops and `BlockParam`s.
    for _ in 0..8 {
        let mut changed = false;
        for block in &func.blocks {
            for &v in &block.insts {
                let rec = func.inst(v);
                if rec.is_dead() || !is_size_16(v) {
                    continue;
                }
                match rec.op {
                    Opcode::Copy | Opcode::Opaque => {
                        let s = ValueId(rec.a);
                        if set.contains(&s) && set.insert(v) {
                            changed = true;
                        }
                        if set.contains(&v) && can_home_vec128_backward(s) && set.insert(s) {
                            changed = true;
                        }
                    }
                    Opcode::Cast
                        if matches!(
                            decode_cast(rec.aux),
                            CastKind::Transmute | CastKind::PtrToPtr
                        ) =>
                    {
                        let s = ValueId(rec.a);
                        if set.contains(&s) && set.insert(v) {
                            changed = true;
                        }
                        if set.contains(&v) && can_home_vec128_backward(s) && set.insert(s) {
                            changed = true;
                        }
                    }
                    Opcode::MakeAggregate => {
                        let slice = func.extra_slice(rec.a, rec.b);
                        let mut non_zst_iter = slice.iter().copied().map(ValueId).filter(|&fv| {
                            func.types
                                .size_align(func.ty(fv))
                                .is_none_or(|sa| sa.size > 0)
                        });
                        if let Some(f0) = non_zst_iter.next()
                            && non_zst_iter.next().is_none()
                        {
                            if set.contains(&f0) && set.insert(v) {
                                changed = true;
                            }
                            if set.contains(&v) && can_home_vec128_backward(f0) && set.insert(f0) {
                                changed = true;
                            }
                        }
                    }
                    Opcode::ExtractWord if rec.aux == 0 => {
                        let s = ValueId(rec.a);
                        if set.contains(&s) && set.insert(v) {
                            changed = true;
                        }
                        if set.contains(&v) && can_home_vec128_backward(s) && set.insert(s) {
                            changed = true;
                        }
                    }
                    Opcode::Select => {
                        let a = ValueId(rec.a);
                        let b = ValueId(rec.b);
                        if (set.contains(&a) || set.contains(&b)) && set.insert(v) {
                            changed = true;
                        }
                        if set.contains(&v) {
                            if can_home_vec128_backward(a) && set.insert(a) {
                                changed = true;
                            }
                            if can_home_vec128_backward(b) && set.insert(b) {
                                changed = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
            block.term.for_each_target(|t| {
                let args = func.edge_arg_slice(t.args);
                let dst_params = &func.blocks[t.block.index()].params;
                for (&bp, &arg) in dst_params.iter().zip(args.iter()) {
                    if !is_size_16(bp) {
                        continue;
                    }
                    if set.contains(&arg) && set.insert(bp) {
                        changed = true;
                    }
                    if set.contains(&bp) && can_home_vec128_backward(arg) && set.insert(arg) {
                        changed = true;
                    }
                }
            });
        }
        if !changed {
            break;
        }
    }
    set
}

mod abi;
mod block;
mod call;
mod inline_asm;
mod inst;
mod int128;
mod mem;
mod simd;
mod slots;
mod terminator;

use self::slots::*;

struct IselCtx<'a> {
    func: &'a Function,
    val_to_vreg: Vec<Option<VReg>>,
    /// Optional second word VReg for `PackWords` / `ScalarPair` / `DualChannelResult` values.
    val_to_vreg_hi: Vec<Option<VReg>>,
    /// Bank-1 `RegClass::Vec128` VReg for 128-bit SIMD values (until Stage 2b `TypeShape::Simd`).
    val_to_vec128_vreg: Vec<Option<VReg>>,
    vec128_vals: HashSet<ValueId>,
    slot_offsets: Vec<i32>,
    slot_escaped: Vec<bool>,
    slot_dead_at_block_exit: Vec<bool>,
    next_vreg: u32,
    vreg_classes: Vec<RegClass>,
    next_synth_label: u32,
    extra_blocks: Vec<MBlock>,
    remat_consts: HashMap<VReg, i64>,
    reg_hints: HashMap<VReg, PReg>,
    entry_bindings: HashMap<VReg, PReg>,
    entry_bindings_xmm: HashMap<VReg, XmmReg>,
    local_frame_bytes: u32,
    has_calls: bool,
    narrow_written_slots: HashSet<usize>,
    cur_block_is_cold: bool,
    cur_inst_pos: usize,
    uses_avx2: bool,
    uses_avx512: bool,
    vec_slots: Vec<VecCacheEntry>,
    vec_slot_last_use: HashMap<usize, usize>,
    vec_lru: u32,
    loop_vec_plans: Vec<LoopVecPlan>,
    block_to_vec_plan: HashMap<BlockId, usize>,
    preheader_to_vec_plan: HashMap<BlockId, usize>,
    cur_loop_vec_plan: Option<usize>,
    loop_wb_tramps: HashMap<(usize, u32), u32>,
    loop_vec_reload_tramps: HashMap<(usize, u32), u32>,
    /// Per-block SSA quotient cache `(lhs_vreg, divisor, bits) -> q_vreg` so adjacent `x % d`
    /// and `x / d` (e.g. `itoa`/`ryu` `10000` & `100` loops) share ONE magic multiply!
    const_div_cache: HashMap<(VReg, u64, u8), VReg>,
    tail_blocks: Vec<MBlock>,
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
