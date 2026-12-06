//! Direct `kfrc_body::Body` → flat RPO CFG-SSA S-IR builder.
//!
//! Key first-principles properties:
//! - **Value-first SSA**: Locals that are never address-taken or dynamically indexed
//!   stay pure SSA values (including structs, tuples, enums, and fat slices). No
//!   `alloca` + `memcpy` soup is ever emitted for ordinary Rust locals.
//! - **Pruned Block Arguments**: Join blocks only receive block parameters for locals
//!   actually live across the block boundary.
//! - **Static Alias Domains**: Reference parameters (`&mut T`, `&T`) and stack slots
//!   receive their 1-byte `AliasDomain` immediately during construction, and raw-pointer
//!   casts or escaping calls emit explicit `Opcode::Escape` markers for flow-sensitive
//!   escape propagation.

use std::fmt;

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{
    AggregateKind, AssertKind, BinaryOp, BlockId as BodyBlockId, Body, BorrowKind, Callee,
    ConstantKind, LocalId, Mutability, Operand, PassMode, Place, ProjectionElem, Rvalue,
    StatementKind, Terminator as BodyTerm, TyId, TypeOracle, TypeShape, UnaryOp,
};

use crate::alias::AliasDomain;
use crate::ir::{
    BlockId, CalleeDecl, CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32,
    SlotId, StackSlotDecl, Terminator, TrapKind, ValueFact, ValueId, encode_binop, encode_cast,
    encode_unop, inst_flags,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildError {
    pub message: String,
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BuildError {}

impl BuildError {
    fn new(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
        }
    }
}

/// Build a verified-ready semantic CFG-SSA `Function` directly from a `kfrc_body::Body`.
pub fn build_function(body: &Body) -> Result<Function, BuildError> {
    if body.blocks.is_empty() {
        return Err(BuildError::new("body has no basic blocks"));
    }

    let return_ty = body.return_ty();
    let mut func = Function::new(
        body.symbol.clone(),
        body.abi.clone(),
        return_ty,
        body.types.clone(),
    );
    func.data_objects = body.data_objects.clone();

    let usize_ty = func.types.table.intern(TypeShape::Int {
        width: kfrc_body::IntegerWidth::Pointer,
        signed: false,
    });
    let unit_ty = func.types.table.intern(TypeShape::Unit);

    // 1. Classify locals: only locals whose address is taken, dynamically indexed,
    //    or union/MaybeUninit need a StackSlot. Everything else stays pure SSA!
    let needs_slot = classify_slot_locals(body);
    let mut local_slots: Vec<Option<SlotId>> = vec![None; body.locals.len()];
    for (li, decl) in body.locals.iter().enumerate() {
        if needs_slot[li] {
            let sa = body
                .types
                .size_align(decl.ty)
                .unwrap_or(kfrc_body::SizeAlign { size: 8, align: 8 });
            let slot_idx = func.slots.len() as u32;
            let alias = AliasDomain::local(slot_idx);
            let slot = func.add_slot(StackSlotDecl {
                ty: decl.ty,
                size: sa.size as u32,
                align: sa.align.max(1) as u32,
                alias,
                is_indirect_ret: li == 0 && body.abi.ret == PassMode::Indirect,
                name: decl.name.clone(),
            });
            local_slots[li] = Some(slot);
        }
    }

    // 2. Create entry parameters with Rust static alias domains.
    let mut unique_counter = 0u32;
    let mut frozen_counter = 0u32;
    let mut initial_ssa_env: Vec<Option<ValueId>> = vec![None; body.locals.len()];
    let mut param_domains: Vec<AliasDomain> = vec![AliasDomain::NONE; body.locals.len()];

    for arg_i in 0..body.arg_count {
        let local_idx = arg_i + 1;
        let ty = body.locals[local_idx].ty;
        let alias = assign_param_alias(&func, ty, &mut unique_counter, &mut frozen_counter);
        let rec = InstRec::new(Opcode::Param, alias, arg_i as u32, 0, 0);
        let fact = param_fact(&func, ty);
        let val = func.alloc_inst(rec, ty, fact);
        func.param_values.push(val);
        func.param_tys.push(ty);
        param_domains[local_idx] = alias;
        if local_slots[local_idx].is_none() {
            initial_ssa_env[local_idx] = Some(val);
        }
    }

    // 3. Compute MIR block RPO, dominator tree, and live-in sets for SSA locals.
    let mir_rpo = compute_body_rpo(body);
    let mut mir_to_cfg: Vec<Option<BlockId>> = vec![None; body.blocks.len()];
    for &mbb in &mir_rpo {
        let cbb = func.new_block();
        mir_to_cfg[mbb.index()] = Some(cbb);
    }

    let mir_preds = body.predecessors();
    let mir_idom = compute_body_idom(body, &mir_rpo, &mir_preds);
    let live_in = compute_ssa_live_in(body, &needs_slot, &mir_rpo);

    // Join blocks (in-degree >= 2) get block params for each live-in SSA local.
    let mut block_param_locals: Vec<Vec<LocalId>> = vec![Vec::new(); func.blocks.len()];
    let mut block_param_values: Vec<HashMap<LocalId, ValueId>> =
        vec![HashMap::default(); func.blocks.len()];

    for &mbb in &mir_rpo {
        let cbb = mir_to_cfg[mbb.index()].unwrap();
        let reachable_preds = mir_preds[mbb.index()]
            .iter()
            .filter(|p| mir_to_cfg[p.index()].is_some())
            .count();
        if reachable_preds >= 2 || (mbb.index() == 0 && reachable_preds >= 1) {
            let mut locals: Vec<LocalId> = live_in[mbb.index()].iter().copied().collect();
            locals.sort_by_key(|l| l.0);
            for local in locals {
                let ty = body.locals[local.index()].ty;
                let pval = func.add_block_param(cbb, ty);
                block_param_locals[cbb.index()].push(local);
                block_param_values[cbb.index()].insert(local, pval);
            }
        }
    }

    // Store initial slot arguments in entry block (bb0).
    let entry_bb = mir_to_cfg[0].unwrap();
    for arg_i in 0..body.arg_count {
        let local_idx = arg_i + 1;
        if let Some(slot) = local_slots[local_idx] {
            let addr_ty = func.types.table.intern(TypeShape::PlaceAddress {
                pointee: body.locals[local_idx].ty,
            });
            let alias = func.slots[slot.index()].alias;
            let addr = func.append_inst(
                entry_bb,
                InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
                addr_ty,
                ValueFact::NonNull,
            );
            let pval = func.param_values[arg_i];
            func.append_inst(
                entry_bb,
                InstRec::new(Opcode::Store, alias, 0, addr.0, pval.0),
                unit_ty,
                ValueFact::Unknown,
            );
        }
    }

    // 4. Lower every reachable MIR block in RPO.
    let mut exit_envs: Vec<Option<Vec<Option<ValueId>>>> = vec![None; func.blocks.len()];
    let mut pending_edges: Vec<(BlockId, Vec<(BlockId, bool)>)> = Vec::new();
    let _ = &mut pending_edges;

    // Track per-block exit environments so edges to join blocks can be filled once
    // all predecessors (including back-edges) are lowered.
    struct PendingTerm {
        src_cfg: BlockId,
        mir_block: BodyBlockId,
    }
    let mut pending_terms: Vec<PendingTerm> = Vec::new();

    for &mbb in &mir_rpo {
        let cbb = mir_to_cfg[mbb.index()].unwrap();
        // Always inherit SSA environment strictly from the immediate dominator (`mir_idom`),
        // guaranteeing every inherited value dominates `cbb`!
        let mut env = if mbb.index() == 0 {
            initial_ssa_env.clone()
        } else if let Some(idom_mbb) = mir_idom[mbb.index()]
            && let Some(idom_cbb) = mir_to_cfg[idom_mbb.index()]
            && let Some(dom_env) = &exit_envs[idom_cbb.index()]
        {
            dom_env.clone()
        } else {
            vec![None; body.locals.len()]
        };
        // Override with this block's own BlockParams (for join blocks / loop headers).
        for (&local, &pval) in &block_param_values[cbb.index()] {
            env[local.index()] = Some(pval);
        }

        let mut ctx = BlockLowerCtx {
            body,
            func: &mut func,
            bb: cbb,
            local_slots: &local_slots,
            env: &mut env,
            usize_ty,
            unit_ty,
        };

        for stmt in body.block_statements(mbb) {
            ctx.lower_statement(stmt)?;
        }

        // Pre-lower call/assert side effects that happen in the terminator before branching.
        ctx.lower_terminator_prefix(&body.block(mbb).terminator)?;

        exit_envs[cbb.index()] = Some(env);
        pending_terms.push(PendingTerm {
            src_cfg: cbb,
            mir_block: mbb,
        });
    }

    // 5. Wire all terminators and block-argument edges using final exit environments.
    for pt in pending_terms {
        let mterm = &body.block(pt.mir_block).terminator;
        let mut env = exit_envs[pt.src_cfg.index()]
            .clone()
            .unwrap_or_else(|| vec![None; body.locals.len()]);

        let make_target = |func: &mut Function,
                           env: &mut [Option<ValueId>],
                           src_bb: BlockId,
                           dst_mir: BodyBlockId|
         -> JumpTarget {
            let dst_cfg = mir_to_cfg[dst_mir.index()].expect("reachable successor");
            let needed = &block_param_locals[dst_cfg.index()];
            if needed.is_empty() {
                return JumpTarget {
                    block: dst_cfg,
                    args: RangeU32::EMPTY,
                };
            }
            let mut args = Vec::with_capacity(needed.len());
            for &local in needed {
                let val = env[local.index()].unwrap_or_else(|| {
                    let ty = body.locals[local.index()].ty;
                    emit_undef_or_zero(func, src_bb, ty)
                });
                args.push(val);
            }
            let range = func.push_edge_args(&args);
            JumpTarget {
                block: dst_cfg,
                args: range,
            }
        };

        let term = match mterm {
            BodyTerm::Goto(target) => {
                Terminator::Goto(make_target(&mut func, &mut env, pt.src_cfg, *target))
            }
            BodyTerm::Return => {
                let ret_val = if matches!(body.types.shape(return_ty), TypeShape::Unit | TypeShape::Never)
                    || body.abi.ret == PassMode::Ignore
                {
                    None
                } else if let Some(slot) = local_slots[0] {
                    let alias = func.slots[slot.index()].alias;
                    let addr_ty = func.types.table.intern(TypeShape::PlaceAddress {
                        pointee: return_ty,
                    });
                    let addr = func.append_inst(
                        pt.src_cfg,
                        InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
                        addr_ty,
                        ValueFact::NonNull,
                    );
                    let load = func.append_inst(
                        pt.src_cfg,
                        InstRec::new(Opcode::Load, alias, 0, addr.0, 0),
                        return_ty,
                        ValueFact::Unknown,
                    );
                    Some(load)
                } else {
                    Some(env[0].unwrap_or_else(|| emit_undef_or_zero(&mut func, pt.src_cfg, return_ty)))
                };
                Terminator::Return(ret_val)
            }
            BodyTerm::Unreachable => Terminator::Unreachable,
            BodyTerm::UnwindResume | BodyTerm::UnwindTerminate => Terminator::Trap {
                reason: TrapKind::UnwindAbort,
            },
            BodyTerm::SwitchInt {
                discriminant,
                targets,
            } => {
                let disc_val = {
                    let mut ctx = BlockLowerCtx {
                        body,
                        func: &mut func,
                        bb: pt.src_cfg,
                        local_slots: &local_slots,
                        env: &mut env,
                        usize_ty,
                        unit_ty,
                    };
                    ctx.lower_operand(discriminant)?
                };
                // Recognize 2-way boolean/enum `SwitchInt`:
                //   [0 => bb_a, 1 => bb_b, _ => Unreachable]  -> Branch(disc ? bb_b : bb_a)
                //   [1 => bb_b, 0 => bb_a, _ => Unreachable]  -> Branch(disc ? bb_b : bb_a)
                //   [0 => bb_else, _ => bb_then]              -> Branch(disc ? bb_then : bb_else)
                //   [1 => bb_then, _ => bb_else]              -> Branch(disc ? bb_then : bb_else)
                let otherwise_is_unreachable = {
                    let ob = body.block(targets.otherwise);
                    body.block_statements(targets.otherwise).is_empty()
                        && matches!(ob.terminator, BodyTerm::Unreachable)
                };
                if targets.cases.len() == 2 && otherwise_is_unreachable {
                    let (k0, d0) = targets.cases[0];
                    let (k1, d1) = targets.cases[1];
                    if (k0 == 0 && k1 == 1) || (k0 == 1 && k1 == 0) {
                        let (else_m, then_m) = if k0 == 0 { (d0, d1) } else { (d1, d0) };
                        let else_t = make_target(&mut func, &mut env, pt.src_cfg, else_m);
                        let then_t = make_target(&mut func, &mut env, pt.src_cfg, then_m);
                        Terminator::Branch {
                            cond: disc_val,
                            then_target: then_t,
                            else_target: else_t,
                        }
                    } else {
                        let cases = targets
                            .cases
                            .iter()
                            .map(|&(val, dst)| {
                                (val as u64, make_target(&mut func, &mut env, pt.src_cfg, dst))
                            })
                            .collect();
                        let otherwise =
                            make_target(&mut func, &mut env, pt.src_cfg, targets.otherwise);
                        Terminator::Switch {
                            discriminant: disc_val,
                            cases,
                            otherwise,
                        }
                    }
                } else if targets.cases.len() == 1 && targets.cases[0].0 == 0 {
                    // `switch cond { 0 => else_bb, _ => then_bb }` -> `br cond ? then_bb : else_bb`
                    let else_t = make_target(&mut func, &mut env, pt.src_cfg, targets.cases[0].1);
                    let then_t = make_target(&mut func, &mut env, pt.src_cfg, targets.otherwise);
                    Terminator::Branch {
                        cond: disc_val,
                        then_target: then_t,
                        else_target: else_t,
                    }
                } else if targets.cases.len() == 1 && targets.cases[0].0 == 1 {
                    let then_t = make_target(&mut func, &mut env, pt.src_cfg, targets.cases[0].1);
                    let else_t = make_target(&mut func, &mut env, pt.src_cfg, targets.otherwise);
                    Terminator::Branch {
                        cond: disc_val,
                        then_target: then_t,
                        else_target: else_t,
                    }
                } else {
                    let cases = targets
                        .cases
                        .iter()
                        .map(|&(val, dst)| {
                            (val as u64, make_target(&mut func, &mut env, pt.src_cfg, dst))
                        })
                        .collect();
                    let otherwise = make_target(&mut func, &mut env, pt.src_cfg, targets.otherwise);
                    Terminator::Switch {
                        discriminant: disc_val,
                        cases,
                        otherwise,
                    }
                }
            }
            BodyTerm::Call { target, .. } | BodyTerm::CallIndirect { target, .. } => {
                if let Some(dst) = target {
                    Terminator::Goto(make_target(&mut func, &mut env, pt.src_cfg, *dst))
                } else {
                    Terminator::Trap {
                        reason: TrapKind::AssertFailed,
                    }
                }
            }
            BodyTerm::Assert {
                condition,
                expected,
                message,
                target,
                ..
            } => {
                let cond_val = {
                    let mut ctx = BlockLowerCtx {
                        body,
                        func: &mut func,
                        bb: pt.src_cfg,
                        local_slots: &local_slots,
                        env: &mut env,
                        usize_ty,
                        unit_ty,
                    };
                    ctx.lower_operand(condition)?
                };
                // Recognize `Assert(BoundsCheck)` on `Lt(idx, len)` directly as a first-class
                // semantic `BoundsCheck(idx, len)` instruction (eliminable in Phase 2 BCE!).
                let lowered_as_semantic_bce = if matches!(message, AssertKind::BoundsCheck)
                    && *expected
                {
                    let crec = func.inst(cond_val);
                    if crec.op == Opcode::BinOp && crate::ir::decode_binop(crec.aux) == BinaryOp::Lt
                    {
                        func.append_inst(
                            pt.src_cfg,
                            InstRec::new(Opcode::BoundsCheck, AliasDomain::NONE, 0, crec.a, crec.b),
                            unit_ty,
                            ValueFact::Unknown,
                        );
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };

                let ok_target = make_target(&mut func, &mut env, pt.src_cfg, *target);
                if lowered_as_semantic_bce {
                    Terminator::Goto(ok_target)
                } else {
                    let trap_bb = func.new_block();
                    let reason = match message {
                        AssertKind::BoundsCheck => TrapKind::BoundsCheck,
                        AssertKind::Overflow(_) | AssertKind::OverflowNeg => TrapKind::Overflow,
                        AssertKind::DivisionByZero | AssertKind::RemainderByZero => {
                            TrapKind::DivByZero
                        }
                        AssertKind::Other(_) => TrapKind::AssertFailed,
                    };
                    func.blocks[trap_bb.index()].term = Terminator::Trap { reason };
                    func.blocks[trap_bb.index()].is_cold = true;
                    let trap_target = JumpTarget {
                        block: trap_bb,
                        args: RangeU32::EMPTY,
                    };
                    if *expected {
                        Terminator::Branch {
                            cond: cond_val,
                            then_target: ok_target,
                            else_target: trap_target,
                        }
                    } else {
                        Terminator::Branch {
                            cond: cond_val,
                            then_target: trap_target,
                            else_target: ok_target,
                        }
                    }
                }
            }
            BodyTerm::Drop { target, .. } => {
                // Drop glue is lowered explicitly when needed; trivial drops become Goto.
                Terminator::Goto(make_target(&mut func, &mut env, pt.src_cfg, *target))
            }
        };
        func.blocks[pt.src_cfg.index()].term = term;
    }

    func.analyze_cfg_and_escapes();
    func.recompute_uses();
    Ok(func)
}

fn assign_param_alias(
    func: &Function,
    ty: TyId,
    unique_counter: &mut u32,
    frozen_counter: &mut u32,
) -> AliasDomain {
    match func.types.shape(ty) {
        TypeShape::Reference {
            mutability: Mutability::Mut,
            ..
        } => {
            let id = *unique_counter;
            *unique_counter += 1;
            AliasDomain::unique(id)
        }
        TypeShape::Reference {
            mutability: Mutability::Not,
            pointee,
        } => {
            // Only assign Frozen if the pointee is a known Freeze primitive/slice/tuple.
            // Conservatively fall back to SharedUnknown for opaque ADTs that may wrap UnsafeCell.
            if is_guaranteed_freeze(func, *pointee) {
                let id = *frozen_counter;
                *frozen_counter += 1;
                AliasDomain::frozen(id)
            } else {
                AliasDomain::SHARED_UNKNOWN
            }
        }
        TypeShape::RawPointer { .. } => AliasDomain::SHARED_UNKNOWN,
        _ => AliasDomain::NONE,
    }
}

fn is_guaranteed_freeze(func: &Function, ty: TyId) -> bool {
    match func.types.shape(ty) {
        TypeShape::Bool
        | TypeShape::Char
        | TypeShape::Int { .. }
        | TypeShape::Float { .. }
        | TypeShape::Unit
        | TypeShape::Str
        | TypeShape::Reference { .. }
        | TypeShape::RawPointer { .. } => true,
        TypeShape::Array { element, .. } | TypeShape::Slice { element } => {
            is_guaranteed_freeze(func, *element)
        }
        TypeShape::Tuple(elems) => elems.iter().all(|&e| is_guaranteed_freeze(func, e)),
        _ => false,
    }
}

fn param_fact(func: &Function, ty: TyId) -> ValueFact {
    match func.types.shape(ty) {
        TypeShape::Reference { .. } => ValueFact::NonNull,
        TypeShape::Bool => ValueFact::UnsignedRange { min: 0, max: 1 },
        _ => ValueFact::Unknown,
    }
}

fn classify_slot_locals(body: &Body) -> Vec<bool> {
    let mut needs = vec![false; body.locals.len()];
    for (li, decl) in body.locals.iter().enumerate() {
        let sem = body.types.semantic();
        if sem.is_union(decl.ty) || sem.maybe_uninit_inner(decl.ty).is_some() {
            needs[li] = true;
        }
        if let TypeShape::Array { length, .. } = body.types.shape(decl.ty)
            && *length > 8
        {
            needs[li] = true;
        }
    }
    if body.abi.ret == PassMode::Indirect && !needs.is_empty() {
        needs[0] = true;
    }

    let check_place_index = |body: &Body, place: Place, needs: &mut [bool]| {
        let proj = body.projection(place.projection);
        for elem in proj {
            match elem {
                ProjectionElem::Deref => break,
                ProjectionElem::Index(_) | ProjectionElem::Subslice { .. } => {
                    needs[place.local.index()] = true;
                    break;
                }
                _ => {}
            }
        }
    };

    let check_operand = |body: &Body, op: &Operand, needs: &mut [bool]| {
        if let Operand::Copy(p) | Operand::Move(p) = op {
            check_place_index(body, *p, needs);
        }
    };

    for stmt in &body.statements {
        match stmt {
            StatementKind::Assign(dst, rv) => {
                check_place_index(body, *dst, &mut needs);
                match rv {
                    Rvalue::Ref(_, p) | Rvalue::RawPointer(_, p) => {
                        let proj = body.projection(p.projection);
                        if !matches!(proj.first(), Some(ProjectionElem::Deref)) {
                            needs[p.local.index()] = true;
                        }
                    }
                    Rvalue::Use(o) | Rvalue::Opaque(o) | Rvalue::UnaryOp(_, o) | Rvalue::Cast(_, o, _) | Rvalue::Repeat(o, _) => {
                        check_operand(body, o, &mut needs);
                    }
                    Rvalue::BinaryOp(_, l, r) => {
                        check_operand(body, l, &mut needs);
                        check_operand(body, r, &mut needs);
                    }
                    Rvalue::Aggregate(_, ops) | Rvalue::IntegerIntrinsic(_, ops) => {
                        for o in ops {
                            check_operand(body, o, &mut needs);
                        }
                    }
                    Rvalue::Discriminant(p) | Rvalue::Len(p) => {
                        check_place_index(body, *p, &mut needs);
                    }
                    Rvalue::ThreadLocalRef { .. } | Rvalue::Unsupported(_) => {}
                }
            }
            StatementKind::Assume(o) => check_operand(body, o, &mut needs),
            StatementKind::CopyNonOverlapping {
                src, dst, count, ..
            } => {
                check_operand(body, src, &mut needs);
                check_operand(body, dst, &mut needs);
                check_operand(body, count, &mut needs);
            }
            StatementKind::SetDiscriminant(p, _) => check_place_index(body, *p, &mut needs),
            StatementKind::StorageLive(_) | StatementKind::StorageDead(_) | StatementKind::Nop => {}
        }
    }

    for block in &body.blocks {
        match &block.terminator {
            BodyTerm::SwitchInt { discriminant, .. } => {
                check_operand(body, discriminant, &mut needs)
            }
            BodyTerm::Call {
                callee,
                args,
                destination,
                ..
            } => {
                check_operand(body, callee, &mut needs);
                for a in args {
                    check_operand(body, a, &mut needs);
                }
                check_place_index(body, *destination, &mut needs);
            }
            BodyTerm::CallIndirect {
                function,
                args,
                destination,
                ..
            } => {
                check_operand(body, function, &mut needs);
                for a in args {
                    check_operand(body, a, &mut needs);
                }
                check_place_index(body, *destination, &mut needs);
            }
            BodyTerm::Assert { condition, .. } => check_operand(body, condition, &mut needs),
            BodyTerm::Drop { place, .. } => check_place_index(body, *place, &mut needs),
            _ => {}
        }
    }

    needs
}

fn compute_body_rpo(body: &Body) -> Vec<BodyBlockId> {
    let n = body.blocks.len();
    let mut visited = vec![false; n];
    let mut postorder = Vec::with_capacity(n);
    let mut stack = vec![(BodyBlockId(0), 0usize)];
    visited[0] = true;
    let succs: Vec<Vec<BodyBlockId>> = body
        .blocks
        .iter()
        .map(|b| b.terminator.successors())
        .collect();
    while let Some((bb, idx)) = stack.last_mut() {
        let cur = *bb;
        if *idx < succs[cur.index()].len() {
            let next = succs[cur.index()][*idx];
            *idx += 1;
            if !visited[next.index()] {
                visited[next.index()] = true;
                stack.push((next, 0));
            }
        } else {
            postorder.push(cur);
            stack.pop();
        }
    }
    postorder.reverse();
    postorder
}

/// Cooper-Harvey-Kennedy immediate dominator tree over reachable MIR blocks.
fn compute_body_idom(
    body: &Body,
    rpo: &[BodyBlockId],
    preds: &[Vec<BodyBlockId>],
) -> Vec<Option<BodyBlockId>> {
    let n = body.blocks.len();
    let mut rpo_pos = vec![u32::MAX; n];
    for (i, &bb) in rpo.iter().enumerate() {
        rpo_pos[bb.index()] = i as u32;
    }
    let mut idom: Vec<Option<BodyBlockId>> = vec![None; n];
    if !rpo.is_empty() {
        idom[rpo[0].index()] = Some(rpo[0]);
    }
    let intersect = |mut b1: BodyBlockId,
                     mut b2: BodyBlockId,
                     idom: &[Option<BodyBlockId>]|
     -> BodyBlockId {
        while b1 != b2 {
            while rpo_pos[b1.index()] > rpo_pos[b2.index()] {
                b1 = idom[b1.index()].unwrap();
            }
            while rpo_pos[b2.index()] > rpo_pos[b1.index()] {
                b2 = idom[b2.index()].unwrap();
            }
        }
        b1
    };
    let mut changed = true;
    while changed {
        changed = false;
        for &bb in rpo.iter().skip(1) {
            let mut new_idom: Option<BodyBlockId> = None;
            for &p in &preds[bb.index()] {
                if rpo_pos[p.index()] == u32::MAX || idom[p.index()].is_none() {
                    continue;
                }
                new_idom = match new_idom {
                    None => Some(p),
                    Some(cur) => Some(intersect(p, cur, &idom)),
                };
            }
            if new_idom.is_some() && idom[bb.index()] != new_idom {
                idom[bb.index()] = new_idom;
                changed = true;
            }
        }
    }
    if !rpo.is_empty() {
        idom[rpo[0].index()] = None;
    }
    idom
}

fn compute_ssa_live_in(
    body: &Body,
    needs_slot: &[bool],
    rpo: &[BodyBlockId],
) -> Vec<HashSet<LocalId>> {
    let n = body.blocks.len();
    let mut use_before_def: Vec<HashSet<LocalId>> = vec![HashSet::default(); n];
    let mut def_set: Vec<HashSet<LocalId>> = vec![HashSet::default(); n];

    let record_use = |local: LocalId, def: &HashSet<LocalId>, ubd: &mut HashSet<LocalId>| {
        if !needs_slot[local.index()] && !def.contains(&local) {
            ubd.insert(local);
        }
    };
    let record_place_reads = |body: &Body, place: Place, def: &HashSet<LocalId>, ubd: &mut HashSet<LocalId>| {
        record_use(place.local, def, ubd);
        for elem in body.projection(place.projection) {
            if let ProjectionElem::Index(idx_local) = elem {
                record_use(*idx_local, def, ubd);
            }
        }
    };
    let record_op = |body: &Body, op: &Operand, def: &HashSet<LocalId>, ubd: &mut HashSet<LocalId>| {
        if let Operand::Copy(p) | Operand::Move(p) = op {
            record_place_reads(body, *p, def, ubd);
        }
    };

    for &bb in rpo {
        let def = &mut def_set[bb.index()];
        let ubd = &mut use_before_def[bb.index()];
        for stmt in body.block_statements(bb) {
            match stmt {
                StatementKind::Assign(dst, rv) => {
                    match rv {
                        Rvalue::Use(o)
                        | Rvalue::Opaque(o)
                        | Rvalue::UnaryOp(_, o)
                        | Rvalue::Cast(_, o, _)
                        | Rvalue::Repeat(o, _) => record_op(body, o, def, ubd),
                        Rvalue::BinaryOp(_, l, r) => {
                            record_op(body, l, def, ubd);
                            record_op(body, r, def, ubd);
                        }
                        Rvalue::Aggregate(_, ops) | Rvalue::IntegerIntrinsic(_, ops) => {
                            for o in ops {
                                record_op(body, o, def, ubd);
                            }
                        }
                        Rvalue::Ref(_, p)
                        | Rvalue::RawPointer(_, p)
                        | Rvalue::Discriminant(p)
                        | Rvalue::Len(p) => record_place_reads(body, *p, def, ubd),
                        Rvalue::ThreadLocalRef { .. } | Rvalue::Unsupported(_) => {}
                    }
                    if dst.is_local() {
                        if !needs_slot[dst.local.index()] {
                            def.insert(dst.local);
                        }
                    } else {
                        // Partial write / deref write still reads the base local!
                        record_place_reads(body, *dst, def, ubd);
                    }
                }
                StatementKind::Assume(o) => record_op(body, o, def, ubd),
                StatementKind::CopyNonOverlapping {
                    src, dst, count, ..
                } => {
                    record_op(body, src, def, ubd);
                    record_op(body, dst, def, ubd);
                    record_op(body, count, def, ubd);
                }
                StatementKind::SetDiscriminant(p, _) => record_place_reads(body, *p, def, ubd),
                StatementKind::StorageLive(_)
                | StatementKind::StorageDead(_)
                | StatementKind::Nop => {}
            }
        }
        match &body.block(bb).terminator {
            BodyTerm::Return => record_use(LocalId::RETURN, def, ubd),
            BodyTerm::SwitchInt { discriminant, .. } => record_op(body, discriminant, def, ubd),
            BodyTerm::Call {
                callee,
                args,
                destination,
                ..
            } => {
                record_op(body, callee, def, ubd);
                for a in args {
                    record_op(body, a, def, ubd);
                }
                if destination.is_local() && !needs_slot[destination.local.index()] {
                    def.insert(destination.local);
                } else {
                    record_place_reads(body, *destination, def, ubd);
                }
            }
            BodyTerm::CallIndirect {
                function,
                args,
                destination,
                ..
            } => {
                record_op(body, function, def, ubd);
                for a in args {
                    record_op(body, a, def, ubd);
                }
                if destination.is_local() && !needs_slot[destination.local.index()] {
                    def.insert(destination.local);
                } else {
                    record_place_reads(body, *destination, def, ubd);
                }
            }
            BodyTerm::Assert { condition, .. } => record_op(body, condition, def, ubd),
            BodyTerm::Drop { place, .. } => record_place_reads(body, *place, def, ubd),
            _ => {}
        }
    }

    let mut live_in = use_before_def.clone();
    let mut changed = true;
    while changed {
        changed = false;
        for &bb in rpo.iter().rev() {
            let mut out = HashSet::default();
            for succ in body.block(bb).terminator.successors() {
                for &l in &live_in[succ.index()] {
                    out.insert(l);
                }
            }
            let lin = &mut live_in[bb.index()];
            for l in out {
                if !def_set[bb.index()].contains(&l) && lin.insert(l) {
                    changed = true;
                }
            }
        }
    }
    live_in
}

fn emit_undef_or_zero(func: &mut Function, bb: BlockId, ty: TyId) -> ValueId {
    let c = match func.types.shape(ty) {
        TypeShape::Unit | TypeShape::Never => func.add_const(ConstData::ZeroSized),
        _ => func.add_const(ConstData::Scalar(0)),
    };
    func.append_inst(
        bb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
        ty,
        ValueFact::Const(0),
    )
}

struct BlockLowerCtx<'a> {
    body: &'a Body,
    func: &'a mut Function,
    bb: BlockId,
    local_slots: &'a [Option<SlotId>],
    env: &'a mut [Option<ValueId>],
    usize_ty: TyId,
    unit_ty: TyId,
}

impl<'a> BlockLowerCtx<'a> {
    fn lower_statement(&mut self, stmt: &StatementKind) -> Result<(), BuildError> {
        match stmt {
            StatementKind::Assign(place, rv) => {
                let val = self.lower_rvalue(rv, self.place_ty(*place))?;
                self.write_place(*place, val)?;
            }
            StatementKind::Assume(op) => {
                let cond = self.lower_operand(op)?;
                self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Assume, AliasDomain::NONE, 0, cond.0, 0),
                    self.unit_ty,
                    ValueFact::Unknown,
                );
            }
            StatementKind::CopyNonOverlapping {
                src,
                dst,
                count,
                element_size,
            } => {
                let s = self.lower_operand(src)?;
                let d = self.lower_operand(dst)?;
                let n = self.lower_operand(count)?;
                let (start, len) = self.func.push_extra(&[d.0, s.0, n.0]);
                let alias = self.func.inst(d).alias;
                let dom = if alias.is_none() {
                    AliasDomain::SHARED_UNKNOWN
                } else {
                    alias
                };
                self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::CopyBytes, dom, *element_size as u32, start, len),
                    self.unit_ty,
                    ValueFact::Unknown,
                );
            }
            StatementKind::SetDiscriminant(place, variant) => {
                if place.is_local() && self.local_slots[place.local.index()].is_none() {
                    let ty = self.body.locals[place.local.index()].ty;
                    let (start, len) = self.func.push_extra(&[]);
                    let v = self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::MakeVariant, AliasDomain::NONE, variant.0, start, len),
                        ty,
                        ValueFact::KnownVariant(variant.0),
                    );
                    self.env[place.local.index()] = Some(v);
                } else {
                    let ty = self.place_ty(*place);
                    let (start, len) = self.func.push_extra(&[]);
                    let v = self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::MakeVariant, AliasDomain::NONE, variant.0, start, len),
                        ty,
                        ValueFact::KnownVariant(variant.0),
                    );
                    self.write_place(*place, v)?;
                }
            }
            StatementKind::StorageLive(_) | StatementKind::StorageDead(_) | StatementKind::Nop => {}
        }
        Ok(())
    }

    fn lower_terminator_prefix(&mut self, term: &BodyTerm) -> Result<(), BuildError> {
        match term {
            BodyTerm::Call {
                callee,
                args,
                destination,
                ..
            } => {
                let dst_ty = self.place_ty(*destination);
                let mut arg_vals = Vec::with_capacity(args.len());
                for a in args {
                    arg_vals.push(self.lower_operand(a)?);
                }

                // Resolve static callee if constant.
                if let Operand::Constant(cid) = callee {
                    let c = self.body.constant(*cid);
                    match &c.kind {
                        ConstantKind::Function(Callee::Intrinsic { name }) => {
                            if let Some(res) =
                                self.try_lower_intrinsic(name, &arg_vals, dst_ty)?
                            {
                                self.write_place(*destination, res)?;
                                return Ok(());
                            }
                            let callee_id = self.func.add_callee(CalleeDecl {
                                symbol: name.clone(),
                                abi: kfrc_body::FunctionAbi {
                                    args: vec![PassMode::Direct; arg_vals.len()],
                                    ret: PassMode::Direct,
                                    c_variadic: false,
                                },
                                calling_conv: CallingConv::SysV,
                            });
                            let raw: Vec<u32> = arg_vals.iter().map(|v| v.0).collect();
                            let (start, len) = self.func.push_extra(&raw);
                            self.emit_call_escapes(&arg_vals);
                            let res = self.func.append_inst(
                                self.bb,
                                InstRec::new(
                                    Opcode::Call,
                                    AliasDomain::SHARED_UNKNOWN,
                                    callee_id.0,
                                    start,
                                    len,
                                ),
                                dst_ty,
                                ValueFact::Unknown,
                            );
                            self.write_place(*destination, res)?;
                            return Ok(());
                        }
                        ConstantKind::Function(Callee::Function { symbol, abi }) => {
                            let callee_id = self.func.add_callee(CalleeDecl {
                                symbol: symbol.clone(),
                                abi: abi.clone(),
                                calling_conv: CallingConv::SysV,
                            });
                            let raw: Vec<u32> = arg_vals.iter().map(|v| v.0).collect();
                            let (start, len) = self.func.push_extra(&raw);
                            self.emit_call_escapes(&arg_vals);
                            let res = self.func.append_inst(
                                self.bb,
                                InstRec::new(
                                    Opcode::Call,
                                    AliasDomain::SHARED_UNKNOWN,
                                    callee_id.0,
                                    start,
                                    len,
                                ),
                                dst_ty,
                                ValueFact::Unknown,
                            );
                            self.write_place(*destination, res)?;
                            return Ok(());
                        }
                        ConstantKind::Function(Callee::RuntimeComparison(cmp)) => {
                            let callee_id = self.func.add_callee(CalleeDecl {
                                symbol: cmp.symbol().to_owned(),
                                abi: cmp.abi(),
                                calling_conv: CallingConv::SysV,
                            });
                            let raw: Vec<u32> = arg_vals.iter().map(|v| v.0).collect();
                            let (start, len) = self.func.push_extra(&raw);
                            let res = self.func.append_inst(
                                self.bb,
                                InstRec::new(
                                    Opcode::Call,
                                    AliasDomain::READONLY_CONST,
                                    callee_id.0,
                                    start,
                                    len,
                                ),
                                dst_ty,
                                ValueFact::Unknown,
                            );
                            self.write_place(*destination, res)?;
                            return Ok(());
                        }
                        _ => {}
                    }
                }

                // Fallback: indirect call through operand.
                let fn_val = self.lower_operand(callee)?;
                let mut raw = Vec::with_capacity(arg_vals.len() + 1);
                raw.push(fn_val.0);
                raw.extend(arg_vals.iter().map(|v| v.0));
                let (start, len) = self.func.push_extra(&raw);
                let abi_idx = self.func.indirect_abis.len() as u32;
                self.func.indirect_abis.push(kfrc_body::FunctionAbi {
                    args: vec![PassMode::Direct; arg_vals.len()],
                    ret: PassMode::Direct,
                    c_variadic: false,
                });
                self.emit_call_escapes(&arg_vals);
                let res = self.func.append_inst(
                    self.bb,
                    InstRec::new(
                        Opcode::CallIndirect,
                        AliasDomain::SHARED_UNKNOWN,
                        abi_idx,
                        start,
                        len,
                    ),
                    dst_ty,
                    ValueFact::Unknown,
                );
                self.write_place(*destination, res)?;
            }
            BodyTerm::CallIndirect {
                function,
                abi,
                args,
                destination,
                ..
            } => {
                let dst_ty = self.place_ty(*destination);
                let fn_val = self.lower_operand(function)?;
                let mut arg_vals = Vec::with_capacity(args.len());
                for a in args {
                    arg_vals.push(self.lower_operand(a)?);
                }
                let mut raw = Vec::with_capacity(arg_vals.len() + 1);
                raw.push(fn_val.0);
                raw.extend(arg_vals.iter().map(|v| v.0));
                let (start, len) = self.func.push_extra(&raw);
                let abi_idx = self.func.indirect_abis.len() as u32;
                self.func.indirect_abis.push(abi.clone());
                self.emit_call_escapes(&arg_vals);
                let res = self.func.append_inst(
                    self.bb,
                    InstRec::new(
                        Opcode::CallIndirect,
                        AliasDomain::SHARED_UNKNOWN,
                        abi_idx,
                        start,
                        len,
                    ),
                    dst_ty,
                    ValueFact::Unknown,
                );
                self.write_place(*destination, res)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn emit_call_escapes(&mut self, args: &[ValueId]) {
        for &a in args {
            let dom = self.func.inst(a).alias;
            if dom.is_local() || dom.unique_index().is_some() {
                self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Escape, dom, 0, a.0, 0),
                    self.unit_ty,
                    ValueFact::Unknown,
                );
            }
        }
    }

    fn try_lower_intrinsic(
        &mut self,
        name: &str,
        args: &[ValueId],
        dst_ty: TyId,
    ) -> Result<Option<ValueId>, BuildError> {
        let short = name.rsplit("::").next().unwrap_or(name);
        match short {
            "wrapping_add" | "unchecked_add" if args.len() == 2 => {
                let op = if short == "wrapping_add" {
                    BinaryOp::Add
                } else {
                    BinaryOp::AddUnchecked
                };
                Ok(Some(self.emit_binop(op, args[0], args[1], dst_ty)))
            }
            "wrapping_sub" | "unchecked_sub" if args.len() == 2 => {
                let op = if short == "wrapping_sub" {
                    BinaryOp::Sub
                } else {
                    BinaryOp::SubUnchecked
                };
                Ok(Some(self.emit_binop(op, args[0], args[1], dst_ty)))
            }
            "wrapping_mul" | "unchecked_mul" if args.len() == 2 => {
                let op = if short == "wrapping_mul" {
                    BinaryOp::Mul
                } else {
                    BinaryOp::MulUnchecked
                };
                Ok(Some(self.emit_binop(op, args[0], args[1], dst_ty)))
            }
            "likely" | "unlikely" if args.len() == 1 => Ok(Some(args[0])),
            "assume" if args.len() == 1 => {
                self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Assume, AliasDomain::NONE, 0, args[0].0, 0),
                    self.unit_ty,
                    ValueFact::Unknown,
                );
                Ok(Some(emit_undef_or_zero(self.func, self.bb, self.unit_ty)))
            }
            "black_box" if args.len() == 1 => Ok(Some(self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, args[0].0, 0),
                dst_ty,
                ValueFact::Unknown,
            ))),
            "__rust_alloc" | "kfrc_heap_alloc" if args.len() == 2 => {
                // Semantic heap allocation: gets its own Unique alias domain and is eligible
                // for Phase 2 Heap-to-Stack Elision if non-escaping!
                let dom = AliasDomain::unique(60);
                Ok(Some(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::HeapAlloc, dom, 0, args[0].0, args[1].0),
                    dst_ty,
                    ValueFact::NonNull,
                )))
            }
            "__rust_dealloc" | "kfrc_heap_free" if args.len() >= 2 => {
                let dom = self.func.inst(args[0]).alias;
                self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::HeapFree, dom, 0, args[0].0, args[1].0),
                    self.unit_ty,
                    ValueFact::Unknown,
                );
                Ok(Some(emit_undef_or_zero(self.func, self.bb, self.unit_ty)))
            }
            _ => Ok(None),
        }
    }

    fn emit_binop(&mut self, op: BinaryOp, lhs: ValueId, rhs: ValueId, ty: TyId) -> ValueId {
        let mut rec = InstRec::new(
            if matches!(
                op,
                BinaryOp::AddWithOverflow | BinaryOp::SubWithOverflow | BinaryOp::MulWithOverflow
            ) {
                Opcode::CheckedBinOp
            } else {
                Opcode::BinOp
            },
            AliasDomain::NONE,
            encode_binop(op),
            lhs.0,
            rhs.0,
        );
        if let Some((_, true)) = self.func.scalar_int_info(self.func.ty(lhs)) {
            rec.flags |= inst_flags::SIGNED;
        }
        if matches!(op, BinaryOp::Div | BinaryOp::Rem) {
            rec.flags |= inst_flags::PINNED;
        }
        self.func.append_inst(self.bb, rec, ty, ValueFact::Unknown)
    }

    fn lower_rvalue(&mut self, rv: &Rvalue, dst_ty: TyId) -> Result<ValueId, BuildError> {
        match rv {
            Rvalue::Use(op) => self.lower_operand(op),
            Rvalue::Opaque(op) => {
                let v = self.lower_operand(op)?;
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, v.0, 0),
                    dst_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::ThreadLocalRef { symbol } => {
                let sid = self.func.intern_symbol(symbol);
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::TlsAddr, AliasDomain::SHARED_UNKNOWN, sid.0, 0, 0),
                    dst_ty,
                    ValueFact::NonNull,
                ))
            }
            Rvalue::Ref(kind, place) => {
                let projs = self.body.projection(place.projection);
                let is_fat_reborrow = projs.len() == 1
                    && matches!(projs[0], ProjectionElem::Deref)
                    && self
                        .func
                        .types
                        .size_align(dst_ty)
                        .is_some_and(|sa| sa.size > 8);
                if is_fat_reborrow {
                    let fat = self.read_local_value(place.local)?;
                    let dom = self.func.inst(fat).alias;
                    let mut rec = InstRec::new(Opcode::Copy, dom, 0, fat.0, 0);
                    rec.alias = dom;
                    return Ok(self.func.append_inst(self.bb, rec, dst_ty, ValueFact::NonNull));
                }
                let (addr, alias) = self.place_address(*place)?;
                let dom = match kind {
                    BorrowKind::Shared if is_guaranteed_freeze(self.func, self.place_ty(*place)) => {
                        alias
                    }
                    _ => alias,
                };
                let mut rec = InstRec::new(Opcode::Copy, dom, 0, addr.0, 0);
                rec.alias = dom;
                Ok(self.func.append_inst(self.bb, rec, dst_ty, ValueFact::NonNull))
            }
            Rvalue::RawPointer(_, place) => {
                let projs = self.body.projection(place.projection);
                let is_fat_reborrow = projs.len() == 1
                    && matches!(projs[0], ProjectionElem::Deref)
                    && self
                        .func
                        .types
                        .size_align(dst_ty)
                        .is_some_and(|sa| sa.size > 8);
                if is_fat_reborrow {
                    let fat = self.read_local_value(place.local)?;
                    let alias = self.func.inst(fat).alias;
                    if alias.is_local() || alias.unique_index().is_some() {
                        self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::Escape, alias, 0, fat.0, 0),
                            self.unit_ty,
                            ValueFact::Unknown,
                        );
                    }
                    return Ok(self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Copy, AliasDomain::SHARED_UNKNOWN, 0, fat.0, 0),
                        dst_ty,
                        ValueFact::Unknown,
                    ));
                }
                let (addr, alias) = self.place_address(*place)?;
                if alias.is_local() || alias.unique_index().is_some() {
                    self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Escape, alias, 0, addr.0, 0),
                        self.unit_ty,
                        ValueFact::Unknown,
                    );
                }
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Copy, AliasDomain::SHARED_UNKNOWN, 0, addr.0, 0),
                    dst_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::BinaryOp(op, lhs, rhs) => {
                let l = self.lower_operand(lhs)?;
                let r = self.lower_operand(rhs)?;
                Ok(self.emit_binop(*op, l, r, dst_ty))
            }
            Rvalue::UnaryOp(op, operand) => {
                let v = self.lower_operand(operand)?;
                if *op == UnaryOp::PtrMetadata {
                    return Ok(self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, v.0, 0),
                        dst_ty,
                        ValueFact::Unknown,
                    ));
                }
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::UnaryOp, AliasDomain::NONE, encode_unop(*op), v.0, 0),
                    dst_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::IntegerIntrinsic(intr, ops) => {
                let mut raw = Vec::with_capacity(ops.len());
                for o in ops {
                    raw.push(self.lower_operand(o)?.0);
                }
                let idx = self.func.intrinsics.len() as u32;
                self.func.intrinsics.push(intr.clone());
                let (start, len) = self.func.push_extra(&raw);
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::IntIntrinsic, AliasDomain::NONE, idx, start, len),
                    dst_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::Cast(kind, op, target_ty) => {
                let v = self.lower_operand(op)?;
                let mut rec = InstRec::new(
                    Opcode::Cast,
                    self.func.inst(v).alias,
                    encode_cast(*kind),
                    v.0,
                    0,
                );
                if let Some((_, true)) = self.func.scalar_int_info(self.func.ty(v)) {
                    rec.flags |= inst_flags::SIGNED;
                }
                Ok(self
                    .func
                    .append_inst(self.bb, rec, *target_ty, ValueFact::Unknown))
            }
            Rvalue::Aggregate(kind, ops) => {
                let mut vals = Vec::with_capacity(ops.len());
                for o in ops {
                    vals.push(self.lower_operand(o)?.0);
                }
                let (start, len) = self.func.push_extra(&vals);
                match kind {
                    AggregateKind::Adt { ty, variant } if self.func.types.semantic().is_enum(*ty) => {
                        Ok(self.func.append_inst(
                            self.bb,
                            InstRec::new(
                                Opcode::MakeVariant,
                                AliasDomain::NONE,
                                variant.0,
                                start,
                                len,
                            ),
                            *ty,
                            ValueFact::KnownVariant(variant.0),
                        ))
                    }
                    _ => Ok(self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, start, len),
                        dst_ty,
                        ValueFact::Unknown,
                    )),
                }
            }
            Rvalue::Repeat(op, count) => {
                let elem = self.lower_operand(op)?;
                let vals = vec![elem.0; *count as usize];
                let (start, len) = self.func.push_extra(&vals);
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, start, len),
                    dst_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::Discriminant(place) => {
                let v = self.read_place(*place)?;
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Discriminant, AliasDomain::NONE, 0, v.0, 0),
                    dst_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::Len(place) => {
                let pty = self.place_ty(*place);
                if let TypeShape::Array { length, .. } = self.func.types.shape(pty) {
                    let len_val = *length;
                    let cid = self.func.add_const(ConstData::Scalar(u128::from(len_val)));
                    return Ok(self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                        self.usize_ty,
                        ValueFact::Const(len_val),
                    ));
                }
                // Slice length: read the fat pointer base of the dereferenced place.
                let proj = self.body.projection(place.projection);
                if matches!(proj.first(), Some(ProjectionElem::Deref)) {
                    let ptr_val = self.read_local_value(place.local)?;
                    return Ok(self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, ptr_val.0, 0),
                        self.usize_ty,
                        ValueFact::Unknown,
                    ));
                }
                let v = self.read_place(*place)?;
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, v.0, 0),
                    self.usize_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::Unsupported(name) => Err(BuildError::new(format!("unsupported rvalue `{name}`"))),
        }
    }

    fn lower_operand(&mut self, op: &Operand) -> Result<ValueId, BuildError> {
        match op {
            Operand::Copy(p) | Operand::Move(p) => self.read_place(*p),
            Operand::Constant(cid) => {
                let c = self.body.constant(*cid);
                let (data, fact) = match &c.kind {
                    ConstantKind::Scalar(bits) => {
                        (ConstData::Scalar(*bits), ValueFact::Const(*bits as u64))
                    }
                    ConstantKind::ZeroSized | ConstantKind::Function(_) => {
                        (ConstData::ZeroSized, ValueFact::Const(0))
                    }
                    ConstantKind::Address { symbol, addend } => {
                        let sid = self.func.intern_symbol(symbol);
                        (
                            ConstData::SymbolAddress {
                                symbol: sid,
                                addend: *addend,
                            },
                            ValueFact::NonNull,
                        )
                    }
                };
                let const_id = self.func.add_const(data);
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Const, AliasDomain::READONLY_CONST, const_id.0, 0, 0),
                    c.ty,
                    fact,
                ))
            }
        }
    }

    fn read_local_value(&mut self, local: LocalId) -> Result<ValueId, BuildError> {
        let ty = self.body.locals[local.index()].ty;
        if let Some(slot) = self.local_slots[local.index()] {
            let alias = self.func.slots[slot.index()].alias;
            let addr_ty = self
                .func
                .types
                .table
                .intern(TypeShape::PlaceAddress { pointee: ty });
            let addr = self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
                addr_ty,
                ValueFact::NonNull,
            );
            Ok(self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::Load, alias, 0, addr.0, 0),
                ty,
                ValueFact::Unknown,
            ))
        } else {
            Ok(self.env[local.index()]
                .unwrap_or_else(|| emit_undef_or_zero(self.func, self.bb, ty)))
        }
    }

    fn read_place(&mut self, place: Place) -> Result<ValueId, BuildError> {
        let proj = self.body.projection(place.projection);
        if proj.is_empty() {
            return self.read_local_value(place.local);
        }

        // If local is in a StackSlot or projection contains Deref, compute address + Load
        // for the memory portion, and pure Field/VariantPayload for the value portion.
        let has_deref = proj.iter().any(|e| matches!(e, ProjectionElem::Deref));
        if self.local_slots[place.local.index()].is_none() && !has_deref {
            let mut val = self.read_local_value(place.local)?;
            let mut active_variant: Option<u32> = None;
            for elem in proj {
                match elem {
                    ProjectionElem::Downcast(v) => {
                        active_variant = Some(v.0);
                    }
                    ProjectionElem::Field(f, fty) => {
                        if let Some(var) = active_variant.take() {
                            val = self.func.append_inst(
                                self.bb,
                                InstRec::new(
                                    Opcode::VariantPayload,
                                    AliasDomain::NONE,
                                    var,
                                    val.0,
                                    f.0,
                                ),
                                *fty,
                                ValueFact::Unknown,
                            );
                        } else {
                            val = self.func.append_inst(
                                self.bb,
                                InstRec::new(Opcode::Field, AliasDomain::NONE, f.0, val.0, 0),
                                *fty,
                                ValueFact::Unknown,
                            );
                        }
                    }
                    ProjectionElem::ConstantIndex { offset, .. } => {
                        let elem_ty = match self.func.types.shape(self.func.ty(val)) {
                            TypeShape::Array { element, .. } => *element,
                            _ => self.usize_ty,
                        };
                        val = self.func.append_inst(
                            self.bb,
                            InstRec::new(
                                Opcode::Field,
                                AliasDomain::NONE,
                                *offset as u32,
                                val.0,
                                0,
                            ),
                            elem_ty,
                            ValueFact::Unknown,
                        );
                    }
                    _ => {
                        return Err(BuildError::new(format!(
                            "unexpected projection {elem:?} on pure SSA local"
                        )));
                    }
                }
            }
            return Ok(val);
        }

        let (addr, alias) = self.place_address(place)?;
        let ty = self.place_ty(place);
        Ok(self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::Load, alias, 0, addr.0, 0),
            ty,
            ValueFact::Unknown,
        ))
    }

    fn write_place(&mut self, place: Place, val: ValueId) -> Result<(), BuildError> {
        let proj = self.body.projection(place.projection);
        if proj.is_empty() && self.local_slots[place.local.index()].is_none() {
            self.env[place.local.index()] = Some(val);
            return Ok(());
        }

        // Single-level pure SSA field update: `_x.f = val` -> `_x = UpdateField(_x, f, val)`.
        if self.local_slots[place.local.index()].is_none()
            && proj.len() == 1
            && let ProjectionElem::Field(f, _) = proj[0]
        {
            let base = self.read_local_value(place.local)?;
            let ty = self.body.locals[place.local.index()].ty;
            let updated = self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::UpdateField, AliasDomain::NONE, f.0, base.0, val.0),
                ty,
                ValueFact::Unknown,
            );
            self.env[place.local.index()] = Some(updated);
            return Ok(());
        }

        let (addr, alias) = self.place_address(place)?;
        self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::Store, alias, 0, addr.0, val.0),
            self.unit_ty,
            ValueFact::Unknown,
        );
        Ok(())
    }

    fn place_address(&mut self, place: Place) -> Result<(ValueId, AliasDomain), BuildError> {
        let proj = self.body.projection(place.projection);
        let mut cur_ty = self.body.locals[place.local.index()].ty;
        let (mut addr, mut alias, start_idx) =
            if let Some(slot) = self.local_slots[place.local.index()] {
                let alias = self.func.slots[slot.index()].alias;
                let addr_ty = self
                    .func
                    .types
                    .table
                    .intern(TypeShape::PlaceAddress { pointee: cur_ty });
                let a = self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
                    addr_ty,
                    ValueFact::NonNull,
                );
                (a, alias, 0usize)
            } else if matches!(proj.first(), Some(ProjectionElem::Deref)) {
                let ptr = self.read_local_value(place.local)?;
                let alias = self.func.inst(ptr).alias;
                let dom = if alias.is_none() {
                    AliasDomain::SHARED_UNKNOWN
                } else {
                    alias
                };
                let pointee = match self.func.types.shape(cur_ty) {
                    TypeShape::Reference { pointee, .. }
                    | TypeShape::RawPointer { pointee, .. }
                    | TypeShape::PlaceAddress { pointee } => *pointee,
                    _ => cur_ty,
                };
                let thin_ptr = if matches!(
                    self.func.types.shape(pointee),
                    TypeShape::Slice { .. } | TypeShape::Str
                ) {
                    let p_ty = self
                        .func
                        .types
                        .table
                        .intern(TypeShape::PlaceAddress { pointee });
                    self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::SlicePtr, dom, 0, ptr.0, 0),
                        p_ty,
                        ValueFact::NonNull,
                    )
                } else {
                    ptr
                };
                cur_ty = pointee;
                (thin_ptr, dom, 1usize)
            } else {
                return Err(BuildError::new(format!(
                    "cannot take address of pure SSA local _{}",
                    place.local.0
                )));
            };

        let mut active_variant: Option<u32> = None;
        for elem in &proj[start_idx..] {
            match elem {
                ProjectionElem::Deref => {
                    let ptr_val = self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Load, alias, 0, addr.0, 0),
                        cur_ty,
                        ValueFact::Unknown,
                    );
                    cur_ty = match self.func.types.shape(cur_ty) {
                        TypeShape::Reference { pointee, .. }
                        | TypeShape::RawPointer { pointee, .. }
                        | TypeShape::PlaceAddress { pointee } => *pointee,
                        _ => cur_ty,
                    };
                    addr = ptr_val;
                    alias = AliasDomain::SHARED_UNKNOWN;
                }
                ProjectionElem::Downcast(v) => {
                    active_variant = Some(v.0);
                }
                ProjectionElem::Field(f, fty) => {
                    let offset = self.field_byte_offset(cur_ty, active_variant.take(), f.0);
                    let addr_ty = self
                        .func
                        .types
                        .table
                        .intern(TypeShape::PlaceAddress { pointee: *fty });
                    if offset != 0 {
                        addr = self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::FieldAddr, alias, offset as u32, addr.0, 0),
                            addr_ty,
                            ValueFact::NonNull,
                        );
                    }
                    cur_ty = *fty;
                }
                ProjectionElem::Index(idx_local) => {
                    let idx_val = self.read_local_value(*idx_local)?;
                    let elem_ty = match self.func.types.shape(cur_ty) {
                        TypeShape::Array { element, .. } | TypeShape::Slice { element } => *element,
                        _ => self.usize_ty,
                    };
                    let stride = self
                        .func
                        .types
                        .size_align(elem_ty)
                        .map_or(8, |sa| sa.size) as u32;
                    let addr_ty = self
                        .func
                        .types
                        .table
                        .intern(TypeShape::PlaceAddress { pointee: elem_ty });
                    addr = self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::IndexAddr, alias, stride, addr.0, idx_val.0),
                        addr_ty,
                        ValueFact::NonNull,
                    );
                    cur_ty = elem_ty;
                }
                ProjectionElem::ConstantIndex { offset, .. } => {
                    let elem_ty = match self.func.types.shape(cur_ty) {
                        TypeShape::Array { element, .. } | TypeShape::Slice { element } => *element,
                        _ => self.usize_ty,
                    };
                    let stride = self.func.types.size_align(elem_ty).map_or(8, |sa| sa.size);
                    let byte_off = (*offset * stride) as u32;
                    if byte_off != 0 {
                        let addr_ty = self
                            .func
                            .types
                            .table
                            .intern(TypeShape::PlaceAddress { pointee: elem_ty });
                        addr = self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::FieldAddr, alias, byte_off, addr.0, 0),
                            addr_ty,
                            ValueFact::NonNull,
                        );
                    }
                    cur_ty = elem_ty;
                }
                ProjectionElem::Subslice {
                    from, result_ty, ..
                } => {
                    let elem_ty = match self.func.types.shape(cur_ty) {
                        TypeShape::Array { element, .. } | TypeShape::Slice { element } => *element,
                        _ => self.usize_ty,
                    };
                    let stride = self.func.types.size_align(elem_ty).map_or(8, |sa| sa.size);
                    let byte_off = (*from * stride) as u32;
                    if byte_off != 0 {
                        let addr_ty = self.func.types.table.intern(TypeShape::PlaceAddress {
                            pointee: *result_ty,
                        });
                        addr = self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::FieldAddr, alias, byte_off, addr.0, 0),
                            addr_ty,
                            ValueFact::NonNull,
                        );
                    }
                    cur_ty = *result_ty;
                }
            }
        }
        Ok((addr, alias))
    }

    fn field_byte_offset(&self, ty: TyId, variant: Option<u32>, field: u32) -> u64 {
        if let Some(agg) = self.func.types.aggregates.get(&ty) {
            if let Some(v) = variant {
                if let Some(fields) = agg.variants.get(v as usize)
                    && let Some(fl) = fields.get(field as usize)
                {
                    return fl.offset;
                }
            } else if let Some(fl) = agg.fields.get(field as usize) {
                return fl.offset;
            }
        }
        u64::from(field) * 8
    }

    fn place_ty(&self, place: Place) -> TyId {
        let mut ty = self.body.locals[place.local.index()].ty;
        for elem in self.body.projection(place.projection) {
            ty = match elem {
                ProjectionElem::Deref => match self.func.types.shape(ty) {
                    TypeShape::Reference { pointee, .. }
                    | TypeShape::RawPointer { pointee, .. }
                    | TypeShape::PlaceAddress { pointee } => *pointee,
                    _ => ty,
                },
                ProjectionElem::Field(_, fty) => *fty,
                ProjectionElem::Index(_) | ProjectionElem::ConstantIndex { .. } => {
                    match self.func.types.shape(ty) {
                        TypeShape::Array { element, .. } | TypeShape::Slice { element } => *element,
                        _ => ty,
                    }
                }
                ProjectionElem::Subslice { result_ty, .. } => *result_ty,
                ProjectionElem::Downcast(_) => ty,
            };
        }
        ty
    }
}
