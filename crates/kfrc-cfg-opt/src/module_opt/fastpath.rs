//! `fastpath`: Frameless Leaf Fastpath + Sibling Tail-Call `.slow` Split.

use kfrc_body::fx_hash::{HashMap, HashMap as FxHashMap, HashSet};
use kfrc_body::{FunctionAbi, PassMode, TypeOracle, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, CalleeDecl, CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32,
    Terminator, ValueFact, ValueId,
};

use super::{FastpathStats, for_each_inst_operand, for_each_term_operand, term_targets};

// ============================================================================
// 3. `fastpath`: Frameless Leaf Fastpath + Sibling Tail-Call `.slow` Split
// ============================================================================

fn needs_frame_inst(func: &Function, v: ValueId, r: InstRec) -> bool {
    if func.vec_width_bits(func.ty(v)).is_some_and(|b| b >= 256) {
        return true;
    }
    match r.op {
        Opcode::Call => func
            .callees
            .get(r.aux as usize)
            .is_none_or(|c| c.atomic_kind.is_none()),
        Opcode::CallIndirect
        | Opcode::CopyBytes
        | Opcode::HeapAlloc
        | Opcode::HeapFree
        | Opcode::TlsAddr
        | Opcode::SlotAddr => true,
        _ => false,
    }
}

fn is_real_call_inst(func: &Function, r: InstRec) -> bool {
    match r.op {
        Opcode::Call => func
            .callees
            .get(r.aux as usize)
            .is_none_or(|c| c.atomic_kind.is_none()),
        Opcode::CallIndirect => true,
        _ => false,
    }
}

fn is_remat_op(op: Opcode) -> bool {
    matches!(op, Opcode::Const | Opcode::SymbolAddr)
}

/// Classify a live-in / block-param type into SysV GPR PassMode + GPR register count.
fn classify_sysv_gpr_arg(func: &Function, ty: kfrc_body::TyId) -> Option<(PassMode, usize)> {
    let sa = func.types.size_align(ty)?;
    if matches!(func.types.shape(ty), TypeShape::Float { .. })
        || func.vec_width_bits(ty).is_some()
        || func.types.semantic().is_vector(ty)
    {
        return None;
    }
    if (1..=8).contains(&sa.size) {
        Some((PassMode::Direct, 1))
    } else if sa.size == 16 {
        // 16B scalar pair (`&str`, `&[T]`, `Option<u64>`, `(usize, bool)`): 2 GPRs in SysV.
        Some((PassMode::Pair, 2))
    } else {
        None
    }
}

// Outlining a pair of straight-line, diverging calls needs a selector,
// a second entry, argument moves and an extra call or jump. When only
// one arm needs locals, the encoder can set up its frame on that arm.
fn compact_exits(f: &Function, targets: &[BlockId]) -> bool {
    if targets.len() != 2 || f.has_loops || f.blocks.len() > 48 || f.slots.is_empty() {
        return false;
    }
    let mut frames = 0;
    for &t in targets {
        let b = &f.blocks[t.index()];
        if !matches!(b.term, Terminator::Unreachable) || !b.infrequent() {
            return false;
        }
        let mut frame = false;
        let mut call = false;
        let mut n = 0;
        for &v in &b.insts {
            let r = f.inst(v);
            if r.is_dead() {
                continue;
            }
            n += 1;
            if call || n > 20 {
                return false;
            }
            match r.op {
                Opcode::SlotAddr => frame = true,
                Opcode::Call if is_real_call_inst(f, r) => call = true,
                _ if needs_frame_inst(f, v, r) => return false,
                _ => {}
            }
        }
        if !call {
            return false;
        }
        frames += usize::from(frame);
    }
    frames == 1
}

/// Attempt to split a single L-IR function into a frameless leaf fastpath (mutated in place)
/// and an internal hidden `<sym>.slow` helper (returned as `Some(slow_fn)`).
///
/// Supports:
/// - Slow-only stack slots (`func.slots` moved into `f.slow` and cleared from `f` when `kept`
///   uses zero `SlotAddr`s, turning `f` into a 100% frameless leaf function!)
/// - Compiler-synthesized inline atomic ops (`atomic_kind.is_some()`) on the fast path
/// - Up to 3 slow-path entry targets (with a compact `u8` selector dispatched in `f.slow`)
/// - 1..8B scalars/pointers and 16B `PassMode::Pair` live-ins (`<= 6` SysV GPRs total)
/// - `sret`/`Indirect` returns (where `sret` is already a regular pointer param in L-IR)
/// - Cold diverging `Trap` slow paths (lowered to bare `jmp f.slow` with zero `push`/`ud2`)
pub fn try_split_fastpath(func: &mut Function) -> Option<Function> {
    if !matches!(func.calling_conv, CallingConv::SysV)
        || func.abi.c_variadic
        || func.blocks.len() < 3
    {
        return None;
    }

    let rpo = func.compute_rpo();
    let n = func.blocks.len();
    let mut reachable = vec![false; n];
    for &b in &rpo {
        reachable[b.index()] = true;
    }

    // 1. Identify `no_frame` reachable blocks (no real calls, slots, copies, heap, TLS, SimdWide).
    let mut no_frame = vec![false; n];
    let mut any_frame_op = false;
    for &b in &rpo {
        let mut block_needs_frame = false;
        for &v in &func.blocks[b.index()].insts {
            let r = func.inst(v);
            if r.is_dead() {
                continue;
            }
            if needs_frame_inst(func, v, r) {
                block_needs_frame = true;
                any_frame_op = true;
            }
        }
        no_frame[b.index()] = !block_needs_frame;
    }
    // If the function already needs no frame anywhere or entry itself needs a frame, nothing to split.
    if !any_frame_op || !no_frame[0] {
        return None;
    }

    // 2. Compute `kept`: blocks in `no_frame` that can reach a `Return` through `no_frame` blocks.
    let mut preds_in_nf: Vec<Vec<BlockId>> = vec![Vec::new(); n];
    let mut kept = vec![false; n];
    let mut stack: Vec<BlockId> = Vec::new();
    for &b in &rpo {
        if !no_frame[b.index()] {
            continue;
        }
        if matches!(func.blocks[b.index()].term, Terminator::Return(_)) {
            kept[b.index()] = true;
            stack.push(b);
        }
        for t in term_targets(&func.blocks[b.index()].term) {
            if no_frame[t.block.index()] {
                preds_in_nf[t.block.index()].push(b);
            }
        }
    }
    while let Some(b) = stack.pop() {
        for &p in &preds_in_nf[b.index()] {
            if !kept[p.index()] {
                kept[p.index()] = true;
                stack.push(p);
            }
        }
    }
    if !kept[0] {
        return None;
    }

    // 3. Find `targets`: blocks outside `kept` entered directly from `kept`.
    let mut targets: Vec<BlockId> = Vec::new();
    for &b in &rpo {
        if !kept[b.index()] {
            continue;
        }
        for t in term_targets(&func.blocks[b.index()].term) {
            if !kept[t.block.index()] && !targets.contains(&t.block) {
                targets.push(t.block);
            }
        }
    }
    // Allow 1..=3 slow-path entries (`MAX_SHARED == 0`, zero code bloat!).
    if targets.is_empty() || targets.len() > 3 {
        return None;
    }
    // Multi-target split requires parameterless targets (clean selector dispatch).
    if targets.len() > 1 && targets.iter().any(|&t| !func.blocks[t.index()].params.is_empty()) {
        return None;
    }

    if compact_exits(func, &targets) && !kfrc_cfg_ir::PassEnv::get().is_disabled("compact_exits") {
        return None;
    }

    // 4. Compute `rest`: all blocks reachable from `targets`. Ensure `rest` never re-enters `kept`
    //    except possibly a trivial 0-inst `Return` merge block (duplicating a bare `ret` into
    //    `f.slow` costs 0 instructions!) and contains at least one real call or stack slot use.
    let is_trivial_ret = |b: BlockId| -> bool {
        let blk = &func.blocks[b.index()];
        blk.insts.iter().all(|&v| func.inst(v).is_dead())
            && matches!(blk.term, Terminator::Return(_))
    };
    let mut rest = vec![false; n];
    let mut rest_order: Vec<BlockId> = Vec::new();
    let mut rstack: Vec<BlockId> = targets.iter().rev().copied().collect();
    for &t in &targets {
        rest[t.index()] = true;
    }
    while let Some(b) = rstack.pop() {
        rest_order.push(b);
        for t in term_targets(&func.blocks[b.index()].term) {
            if kept[t.block.index()] && !is_trivial_ret(t.block) {
                // Slow path loops back into non-trivial fast path -> skip (`MAX_SHARED == 0`).
                return None;
            }
            if !rest[t.block.index()] {
                rest[t.block.index()] = true;
                rstack.push(t.block);
            }
        }
    }
    let rest_has_frame_work = rest_order.iter().any(|&b| {
        func.blocks[b.index()].insts.iter().any(|&v| {
            let r = func.inst(v);
            !r.is_dead() && (is_real_call_inst(func, r) || r.op == Opcode::SlotAddr)
        })
    });
    if !rest_has_frame_work {
        return None;
    }

    // Ensure no `rest` target is jumped to from another block inside `rest` when `targets.len() == 1`
    // with block params (since single-target entry params become `slow.param_values`).
    if targets.len() == 1 && !func.blocks[targets[0].index()].params.is_empty() {
        let t0 = targets[0];
        let back_to_t0 = rest_order
            .iter()
            .any(|&b| term_targets(&func.blocks[b.index()].term).iter().any(|jt| jt.block == t0));
        if back_to_t0 {
            return None;
        }
    }

    // Order `targets[0]` first when single-target so it becomes `bb0` of `f.slow`.
    if targets.len() == 1 {
        let t0 = targets[0];
        rest_order.retain(|&b| b != t0);
        rest_order.insert(0, t0);
    }

    // 5. Find values defined outside `rest` that are used inside `rest`.
    let mut def_in_rest: HashSet<ValueId> = HashSet::default();
    for &b in &rest_order {
        for &p in &func.blocks[b.index()].params {
            def_in_rest.insert(p);
        }
        for &v in &func.blocks[b.index()].insts {
            def_in_rest.insert(v);
        }
    }

    // Map every value defined in `kept` to its defining block so we can verify dominance for multi-target.
    let mut def_bb: HashMap<ValueId, BlockId> = HashMap::default();
    for &b in &rpo {
        for &p in &func.blocks[b.index()].params {
            def_bb.insert(p, b);
        }
        for &v in &func.blocks[b.index()].insts {
            def_bb.insert(v, b);
        }
    }

    let mut live_in: Vec<ValueId> = Vec::new();
    let mut remat_vals: Vec<ValueId> = Vec::new();
    for &b in &rest_order {
        for &v in &func.blocks[b.index()].insts {
            for_each_inst_operand(func, v, |op| {
                if !def_in_rest.contains(&op) {
                    if is_remat_op(func.inst(op).op) {
                        if !remat_vals.contains(&op) {
                            remat_vals.push(op);
                        }
                    } else if !live_in.contains(&op) {
                        live_in.push(op);
                    }
                }
            });
        }
        for_each_term_operand(func, &func.blocks[b.index()].term, |op| {
            if !def_in_rest.contains(&op) {
                if is_remat_op(func.inst(op).op) {
                    if !remat_vals.contains(&op) {
                        remat_vals.push(op);
                    }
                } else if !live_in.contains(&op) {
                    live_in.push(op);
                }
            }
        });
    }

    // Verify dominance of every `live_in` over ALL slow targets (trivially true for `Opcode::Param`,
    // checked via DomTree for instructions/block params defined in `kept`).
    let dom = kfrc_cfg_ir::ir::DomTree::build(func);

    // Wave 20 (`fastpath_remat_field_addr`): Rematerialize `FieldAddr(base, off)` inside `f.slow`
    // whenever `base` is already in `live_in`/`remat_vals`, or when 2+ `FieldAddr`s in `live_in`
    // share the same dominating `base` (eliminates redundant derived-pointer parameters!).
    if !kfrc_cfg_ir::PassEnv::get().is_disabled("fastpath_remat_field_addr") {
        let base_doms_all = |bval: ValueId| -> bool {
            if func.inst(bval).op == Opcode::Param {
                return true;
            }
            def_bb
                .get(&bval)
                .is_some_and(|&db| targets.iter().all(|&t| dom.dominates(db, t)))
        };
        // First promote shared bases with >= 2 FieldAddr live-ins into `live_in`.
        let mut base_counts: HashMap<ValueId, usize> = HashMap::default();
        for &lv in &live_in {
            let r = func.inst(lv);
            if r.op == Opcode::FieldAddr {
                let bval = ValueId(r.a);
                if !def_in_rest.contains(&bval)
                    && !live_in.contains(&bval)
                    && base_doms_all(bval)
                    && classify_sysv_gpr_arg(func, func.ty(bval)).is_some_and(|(_, regs)| regs == 1)
                {
                    *base_counts.entry(bval).or_default() += 1;
                }
            }
        }
        let mut shared_bases: Vec<ValueId> = base_counts
            .into_iter()
            .filter_map(|(b, c)| (c >= 2).then_some(b))
            .collect();
        shared_bases.sort_by_key(|v| v.0);
        for bval in shared_bases {
            if !live_in.contains(&bval) {
                live_in.push(bval);
            }
        }
        // Iteratively peel `FieldAddr` values whose base is already in `live_in` or `remat_vals`.
        loop {
            let mut moved = false;
            let mut i = 0;
            while i < live_in.len() {
                let lv = live_in[i];
                let r = func.inst(lv);
                if r.op == Opcode::FieldAddr {
                    let bval = ValueId(r.a);
                    if live_in.contains(&bval) || remat_vals.contains(&bval) {
                        live_in.remove(i);
                        if !remat_vals.contains(&lv) {
                            remat_vals.push(lv);
                        }
                        moved = true;
                        continue;
                    }
                }
                i += 1;
            }
            if !moved {
                break;
            }
        }
    }

    for &lv in &live_in {
        if func.inst(lv).op == Opcode::Param {
            continue;
        }
        let Some(&db) = def_bb.get(&lv) else {
            return None;
        };
        if !targets.iter().all(|&t| dom.dominates(db, t)) {
            return None;
        }
    }

    // Compute SysV GPR argument modes and verify total GPR count <= 6 (guaranteed sibling TCO!).
    let needs_selector = targets.len() > 1;
    let target_params: Vec<ValueId> = if needs_selector {
        Vec::new()
    } else {
        func.blocks[targets[0].index()].params.clone()
    };
    let mut slow_arg_modes: Vec<PassMode> = Vec::new();
    let mut total_gprs = 0usize;
    if needs_selector {
        slow_arg_modes.push(PassMode::Direct);
        total_gprs += 1;
    }
    for &lv in &live_in {
        let (mode, regs) = classify_sysv_gpr_arg(func, func.ty(lv))?;
        slow_arg_modes.push(mode);
        total_gprs += regs;
    }
    for &tp in &target_params {
        let (mode, regs) = classify_sysv_gpr_arg(func, func.ty(tp))?;
        slow_arg_modes.push(mode);
        total_gprs += regs;
    }
    if total_gprs > 6 {
        return None;
    }

    // Check whether `rest` ever returns a value (`Return(Some)`), returns unit (`Return(None)`),
    // or only diverges (`Trap`/`Unreachable`).
    let rest_returns_some = rest_order
        .iter()
        .any(|&b| matches!(func.blocks[b.index()].term, Terminator::Return(Some(_))));
    let rest_returns_any = rest_order
        .iter()
        .any(|&b| matches!(func.blocks[b.index()].term, Terminator::Return(_)));
    // Wave 20 (`fastpath_no_hot_call`): Do NOT outline hot, non-cold returning call paths into
    // `Tier0Cold` `.slow` helpers (e.g. `Shlex::next -> parse_word`) unless `rest` diverges,
    // every returning block in `rest` is cold/diverging/returns_err, or `kept` has a hot loop!
    if !kfrc_cfg_ir::PassEnv::get().is_disabled("fastpath_no_hot_call") && rest_returns_any {
        let kept_has_loop = rpo
            .iter()
            .any(|&b| kept[b.index()] && func.blocks[b.index()].loop_depth > 0);
        let all_rest_returns_cold_or_err = rest_order
            .iter()
            .filter(|&&b| matches!(func.blocks[b.index()].term, Terminator::Return(_)))
            .all(|&b| func.blocks[b.index()].infrequent() || func.blocks[b.index()].returns_err);
        if !kept_has_loop && !all_rest_returns_cold_or_err {
            return None;
        }
    }
    let slow_ret_mode = if rest_returns_some {
        func.abi.ret.clone()
    } else {
        PassMode::Ignore
    };
    if matches!(slow_ret_mode, PassMode::Indirect { .. }) {
        return None;
    }

    let slow_sym = format!("{}.slow", func.symbol);
    let slow_abi = FunctionAbi {
        args: slow_arg_modes,
        ret: slow_ret_mode.clone(),
        c_variadic: false,
    };

    // 6. Construct `f.slow`!
    let mut slow = Function::new(
        slow_sym.clone(),
        slow_abi.clone(),
        func.return_ty,
        func.types.clone(),
    );
    slow.calling_conv = CallingConv::SysV;
    slow.is_nounwind = func.is_nounwind;
    slow.consts = func.consts.clone();
    slow.slots = func.slots.clone();
    slow.callees = func.callees.clone();
    slow.indirect_abis = func.indirect_abis.clone();
    slow.intrinsics = func.intrinsics.clone();
    slow.symbols = func.symbols.clone();
    slow.data_objects = func.data_objects.clone();
    slow.target_features = func.target_features.clone();

    slow.inline_asms = func.inline_asms.clone();
    slow.heap_allocs = func.heap_allocs.clone();
    slow.owned_move_params = func.owned_move_params;
    slow.weak_extern_symbols
        .clone_from(&func.weak_extern_symbols);
    slow.frozen_ref_params = func.frozen_ref_params;
    let u8_ty = slow.types.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W8,
            signed: false,
        },
        Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
    );
    let mut vmap: HashMap<ValueId, ValueId> = HashMap::default();
    let sel_param = if needs_selector {
        let p = slow.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0),
            u8_ty,
            ValueFact::UnsignedRange {
                min: 0,
                max: (targets.len() - 1) as u64,
            },
        );
        slow.param_values.push(p);
        slow.param_tys.push(u8_ty);
        Some(p)
    } else {
        None
    };
    for &lv in &live_in {
        let idx = slow.param_values.len() as u32;
        let p = slow.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0),
            func.ty(lv),
            func.fact(lv),
        );
        slow.param_values.push(p);
        slow.param_tys.push(func.ty(lv));
        vmap.insert(lv, p);
    }
    for &tp in &target_params {
        let idx = slow.param_values.len() as u32;
        let p = slow.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0),
            func.ty(tp),
            func.fact(tp),
        );
        slow.param_values.push(p);
        slow.param_tys.push(func.ty(tp));
        vmap.insert(tp, p);
    }

    // If multi-target, `slow` gets a dispatch `bb0` before the cloned `rest_order` blocks.
    let dispatch_bb = if needs_selector {
        Some(slow.new_block())
    } else {
        None
    };

    let mut bmap: HashMap<BlockId, BlockId> = HashMap::default();
    for (idx, &old_b) in rest_order.iter().enumerate() {
        let nb = slow.new_block();
        slow.blocks[nb.index()].loop_depth = func.blocks[old_b.index()].loop_depth;
        slow.blocks[nb.index()].is_cold = func.blocks[old_b.index()].is_cold;
        slow.blocks[nb.index()].returns_err = func.blocks[old_b.index()].returns_err;
        bmap.insert(old_b, nb);
        // Single-target `idx == 0` gets its params from `slow.param_values`, not block params.
        if needs_selector || idx > 0 {
            for &op in &func.blocks[old_b.index()].params {
                let np = slow.add_block_param(nb, func.ty(op));
                vmap.insert(op, np);
            }
        }
    }

    // Rematerialize `Const` / `SymbolAddr` / `FieldAddr` at top of `slow` entry block 0.
    for &rv in &remat_vals {
        let mut rec = func.inst(rv);
        if rec.op == Opcode::FieldAddr {
            rec.a = vmap.get(&ValueId(rec.a)).copied().unwrap_or(ValueId(rec.a)).0;
        }
        let nv = slow.append_inst(BlockId(0), rec, func.ty(rv), func.fact(rv));
        vmap.insert(rv, nv);
    }

    if let (Some(dbb), Some(sel_p)) = (dispatch_bb, sel_param) {
        let mut cases = Vec::with_capacity(targets.len() - 1);
        for (k, &t) in targets.iter().take(targets.len() - 1).enumerate() {
            cases.push((
                k as u64,
                JumpTarget {
                    block: bmap[&t],
                    args: RangeU32::EMPTY,
                },
            ));
        }
        let last_t = *targets.last().unwrap();
        slow.blocks[dbb.index()].term = Terminator::Switch {
            discriminant: sel_p,
            cases,
            otherwise: JumpTarget {
                block: bmap[&last_t],
                args: RangeU32::EMPTY,
            },
        };
    }

    let mv = |v: ValueId, vmap: &HashMap<ValueId, ValueId>| vmap.get(&v).copied().unwrap_or(v);
    for &old_b in &rest_order {
        let nb = bmap[&old_b];
        for &v in &func.blocks[old_b.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() || matches!(rec.op, Opcode::StorageLive | Opcode::StorageDead) {
                // C5: Do not clone raw StorageLive/StorageDead across the fast/slow split boundary.
                continue;
            }
            let nrec = match rec.op {
                Opcode::Param
                | Opcode::BlockParam
                | Opcode::Const
                | Opcode::SlotAddr
                | Opcode::StorageLive
                | Opcode::StorageDead
                | Opcode::SymbolAddr
                | Opcode::TlsAddr => rec,
                Opcode::Copy
                | Opcode::Opaque
                | Opcode::UnaryOp
                | Opcode::Cast
                | Opcode::Field
                | Opcode::Discriminant
                | Opcode::VariantPayload
                | Opcode::SlicePtr
                | Opcode::SliceLen
                | Opcode::FieldAddr
                | Opcode::Load
                | Opcode::Escape
                | Opcode::Assume
                | Opcode::ExtractWord
                | Opcode::VecUnary => InstRec {
                    a: mv(ValueId(rec.a), &vmap).0,
                    ..rec
                },
                Opcode::BinOp
                | Opcode::CheckedBinOp
                | Opcode::UpdateField
                | Opcode::MakeSlice
                | Opcode::IndexAddr
                | Opcode::Store
                | Opcode::BoundsCheck
                | Opcode::HeapAlloc
                | Opcode::PackWords
                | Opcode::VecBinOp => InstRec {
                    a: mv(ValueId(rec.a), &vmap).0,
                    b: mv(ValueId(rec.b), &vmap).0,
                    ..rec
                },
                Opcode::Select => InstRec {
                    aux: mv(ValueId(rec.aux), &vmap).0,
                    a: mv(ValueId(rec.a), &vmap).0,
                    b: mv(ValueId(rec.b), &vmap).0,
                    ..rec
                },
                Opcode::MakeAggregate
                | Opcode::MakeVariant
                | Opcode::Call
                | Opcode::CallIndirect
                | Opcode::InlineAsm
                | Opcode::CopyBytes
                | Opcode::HeapFree
                | Opcode::IntIntrinsic
                | Opcode::FloatIntrinsic
                | Opcode::VecOp3 => {
                    let mapped: Vec<u32> = func
                        .extra_slice(rec.a, rec.b)
                        .iter()
                        .map(|&raw| mv(ValueId(raw), &vmap).0)
                        .collect();
                    let (es, el) = slow.push_extra(&mapped);
                    InstRec { a: es, b: el, ..rec }
                }
            };
            let nv = slow.append_inst(nb, nrec, func.ty(v), func.fact(v));
            vmap.insert(v, nv);
        }
    }

    for &old_b in &rest_order {
        let nb = bmap[&old_b];
        let remap_t = |t: JumpTarget, slow: &mut Function| -> JumpTarget {
            let mapped_args: Vec<ValueId> = func
                .edge_arg_slice(t.args)
                .iter()
                .map(|&a| mv(a, &vmap))
                .collect();
            let args = if mapped_args.is_empty() {
                RangeU32::EMPTY
            } else {
                slow.push_edge_args(&mapped_args)
            };
            JumpTarget {
                block: bmap[&t.block],
                args,
            }
        };
        let nterm = match func.blocks[old_b.index()].term.clone() {
            Terminator::Goto(t) => Terminator::Goto(remap_t(t, &mut slow)),
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => Terminator::Branch {
                cond: mv(cond, &vmap),
                then_target: remap_t(then_target, &mut slow),
                else_target: remap_t(else_target, &mut slow),
            },
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                let ncases = cases
                    .into_iter()
                    .map(|(k, t)| (k, remap_t(t, &mut slow)))
                    .collect();
                Terminator::Switch {
                    discriminant: mv(discriminant, &vmap),
                    cases: ncases,
                    otherwise: remap_t(otherwise, &mut slow),
                }
            }
            Terminator::Return(v) => Terminator::Return(v.map(|x| mv(x, &vmap))),
            Terminator::Trap { reason } => Terminator::Trap { reason },
            Terminator::Unreachable => Terminator::Unreachable,
        };
        slow.blocks[nb.index()].term = nterm;
    }

    slow.analyze_cfg_and_escapes();
    slow.compile_tier = if slow.has_loops {
        kfrc_cfg_ir::ir::CompileTier::Tier2Hot
    } else if slow.blocks.first().is_some_and(|b| b.is_cold) {
        kfrc_cfg_ir::ir::CompileTier::Tier0Cold
    } else {
        kfrc_cfg_ir::ir::CompileTier::Tier1Warm
    };
    slow.recompute_uses();
    if kfrc_cfg_ir::verify::verify_function(&slow).is_err() {
        return None;
    }

    // 7. Rewrite `func` in place: clear all slow-only stack slots (zero frame on fast path!),
    //    replace each `target` with a sibling tail-call stub to `slow_sym`, and clear all other
    //    non-shared `rest` blocks!
    let backup_fast = func.clone();
    func.slots.clear();
    func.retired_slots.clear();
    func.clear_slot_lifetimes();
    for blk in &func.blocks {
        for &v in &blk.insts {
            let rec = func.inst_table.get_mut(v);
            if !rec.is_dead() && matches!(rec.op, Opcode::StorageLive | Opcode::StorageDead) {
                rec.mark_dead();
            }
        }
    }
    let func_u8_ty = func.types.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W8,
            signed: false,
        },
        Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
    );
    let cid = func.add_callee(CalleeDecl {
        symbol: slow_sym,
        calling_conv: CallingConv::SysV,
        abi: slow_abi,
        atomic_kind: None,
    });
    let ret_ty = func.return_ty;

    for (tidx, &target) in targets.iter().enumerate() {
        for &old_v in &func.blocks[target.index()].insts {
            func.inst_table.get_mut(old_v).mark_dead();
        }
        func.blocks[target.index()].insts.clear();
        let mut call_args: Vec<u32> = Vec::with_capacity(live_in.len() + target_params.len() + 1);
        if needs_selector {
            let k_cid = func.add_const(ConstData::Scalar(tidx as u128));
            let k_val = func.append_inst(
                target,
                InstRec::new(Opcode::Const, AliasDomain::NONE, k_cid.0, 0, 0),
                func_u8_ty,
                ValueFact::Const(tidx as u64),
            );
            call_args.push(k_val.0);
        }
        for &lv in &live_in {
            call_args.push(lv.0);
        }
        if !needs_selector {
            for &tp in &target_params {
                call_args.push(tp.0);
            }
        }
        let (es, el) = if call_args.is_empty() {
            (0, 0)
        } else {
            func.push_extra(&call_args)
        };
        let call_v = func.append_inst(
            target,
            InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el),
            ret_ty,
            ValueFact::Unknown,
        );
        func.blocks[target.index()].term = if !rest_returns_any {
            Terminator::Trap {
                reason: kfrc_cfg_ir::ir::TrapKind::AssertFailed,
            }
        } else if rest_returns_some {
            Terminator::Return(Some(call_v))
        } else {
            Terminator::Return(None)
        };
    }

    // Clear all non-target, non-shared `rest` blocks (they are now unreachable in `func`).
    for &old_b in &rest_order {
        if targets.contains(&old_b) || kept[old_b.index()] {
            continue;
        }
        for &old_v in &func.blocks[old_b.index()].insts {
            func.inst_table.get_mut(old_v).mark_dead();
        }
        func.blocks[old_b.index()].insts.clear();
        func.blocks[old_b.index()].params.clear();
        func.blocks[old_b.index()].term = Terminator::Unreachable;
    }

    func.analyze_cfg_and_uses();
    if kfrc_cfg_ir::verify::verify_function(func).is_err() {
        *func = backup_fast;
        return None;
    }

    Some(slow)
}

/// Split eligible L-IR functions in `funcs`, returning `(generated_slow_fns, stats)`.
pub fn run_module_fastpath(
    funcs: &mut FxHashMap<String, Function>,
    live_order: &[String],
) -> (Vec<Function>, FastpathStats) {
    let mut stats = FastpathStats::default();
    let mut slow_fns = Vec::new();
    for sym in live_order {
        if sym.ends_with(".slow") {
            continue;
        }
        if let Some(f) = funcs.get_mut(sym)
            && let Some(slow) = try_split_fastpath(f)
        {
            slow_fns.push(slow);
            stats.functions_split += 1;
        }
    }
    (slow_fns, stats)
}

/// L49-safe `LirFunction` fastpath splitter: inspects each sealed `LirFunction`, unseals
/// via `into_unsealed()` ONLY when actually splitting, and unconditionally re-seals BOTH
/// the modified fast path and the synthesized `.slow` helper via `LirFunction::try_seal`.
pub fn run_module_fastpath_lir(
    funcs: &mut FxHashMap<String, kfrc_cfg_ir::LirFunction>,
    live_order: &[String],
) -> Result<(Vec<kfrc_cfg_ir::LirFunction>, FastpathStats), kfrc_cfg_ir::verify::VerifyError> {
    let mut stats = FastpathStats::default();
    let mut slow_fns = Vec::new();
    for sym in live_order {
        if sym.ends_with(".slow") {
            continue;
        }
        let eligible = funcs.get(sym).is_some_and(|f| {
            matches!(f.calling_conv, CallingConv::SysV)
                && !f.abi.c_variadic
                && f.blocks.len() >= 3
        });
        if !eligible {
            continue;
        }
        if let Some(sealed) = funcs.remove(sym) {
            let mut unsealed = sealed.into_unsealed();
            let split_slow = try_split_fastpath(&mut unsealed);
            let resealed = kfrc_cfg_ir::LirFunction::try_seal(unsealed)?;
            funcs.insert(sym.clone(), resealed);
            if let Some(slow) = split_slow {
                slow_fns.push(kfrc_cfg_ir::LirFunction::try_seal(slow)?);
                stats.functions_split += 1;
            }
        }
    }
    Ok((slow_fns, stats))
}
