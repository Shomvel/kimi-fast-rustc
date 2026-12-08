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

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{
    AggregateKind, AssertKind, BinaryOp, BlockId as BodyBlockId, Body, Callee, CastKind,
    ConstantKind, FunctionAbi, LocalId, Mutability, Operand, PassMode, Place, ProjectionElem,
    RecordedTypes, Rvalue, StatementKind, TagEncoding, Terminator as BodyTerm, TyId, TypeOracle,
    TypeShape, UnaryOp,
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
    let orig_abi = body.abi.clone();
    let norm_abi = normalize_abi(&orig_abi);
    let has_sret = orig_abi.ret == PassMode::Indirect;
    let mut func = Function::new(
        body.symbol.clone(),
        norm_abi,
        return_ty,
        body.types.clone(),
    );
    func.data_objects = body.data_objects.clone();

    let usize_ty = func.types.intern_shape(TypeShape::Int {
        width: kfrc_body::IntegerWidth::Pointer,
        signed: false,
    });
    let unit_ty = func.types.intern_shape(TypeShape::Unit);

    // 1. Classify locals: only locals whose address is taken, dynamically indexed,
    //    indirect ABI, or compound aggregates that don't fit 1-2 word SSA need a StackSlot.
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
                is_indirect_ret: li == 0 && has_sret,
            });
            local_slots[li] = Some(slot);
        }
    }

    // 2. Create entry parameters with Rust static alias domains.
    //    When `orig_abi.ret == PassMode::Indirect`, prepend hidden `sret_ptr` as param 0 (`%rdi`).
    let mut unique_counter = 0u32;
    let mut frozen_counter = 0u32;
    let mut initial_ssa_env: Vec<Option<ValueId>> = vec![None; body.locals.len()];

    let sret_param = if has_sret {
        let sret_ty = func.types.intern_shape(TypeShape::PlaceAddress {
            pointee: return_ty,
        });
        let alias = AliasDomain::unique(unique_counter);
        unique_counter += 1;
        let rec = InstRec::new(Opcode::Param, alias, 0, 0, 0);
        let val = func.alloc_inst(rec, sret_ty, ValueFact::NonNull);
        func.param_values.push(val);
        func.param_tys.push(sret_ty);
        let deref_bytes = func
            .types
            .size_align(return_ty)
            .map_or(0, |sa| sa.size.min(u64::from(u32::MAX)) as u32);
        func.deref_args.push(deref_bytes);
        Some(val)
    } else {
        None
    };

    for arg_i in 0..body.arg_count {
        let local_idx = arg_i + 1;
        let ty = body.locals[local_idx].ty;
        let orig_mode = orig_abi.args.get(arg_i).copied().unwrap_or(PassMode::Direct);
        let param_idx = arg_i + usize::from(has_sret);
        let (param_ty, alias, fact, deref_bytes) = if orig_mode == PassMode::Indirect {
            let pty = func.types.intern_shape(TypeShape::PlaceAddress { pointee: ty });
            let al = AliasDomain::unique(unique_counter);
            unique_counter += 1;
            let db = func
                .types
                .size_align(ty)
                .map_or(0, |sa| sa.size.min(u64::from(u32::MAX)) as u32);
            (pty, al, ValueFact::NonNull, db)
        } else {
            let al = assign_param_alias(&func, ty, &mut unique_counter, &mut frozen_counter);
            let db = match func.types.shape(ty) {
                TypeShape::Reference { pointee, .. } => func
                    .types
                    .size_align(*pointee)
                    .map_or(0, |sa| sa.size.min(u64::from(u32::MAX)) as u32),
                _ => 0,
            };
            (ty, al, param_fact(&func, ty), db)
        };
        let rec = InstRec::new(Opcode::Param, alias, param_idx as u32, 0, 0);
        let val = func.alloc_inst(rec, param_ty, fact);
        func.param_values.push(val);
        func.param_tys.push(param_ty);
        func.deref_args.push(deref_bytes);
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
    let (live_in, live_words) = compute_ssa_live_in(body, &needs_slot, &mir_rpo);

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
            let base = mbb.index() * live_words;
            for w in 0..live_words {
                let mut bits = live_in[base + w];
                while bits != 0 {
                    let tz = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let local = LocalId((w * 64 + tz) as u32);
                    let ty = body.locals[local.index()].ty;
                    let pval = func.add_block_param(cbb, ty);
                    block_param_locals[cbb.index()].push(local);
                    block_param_values[cbb.index()].insert(local, pval);
                }
            }
        }
    }

    // Store initial slot arguments in entry block (bb0).
    let entry_bb = mir_to_cfg[0].unwrap();
    for arg_i in 0..body.arg_count {
        let local_idx = arg_i + 1;
        if let Some(slot) = local_slots[local_idx] {
            let orig_mode = orig_abi.args.get(arg_i).copied().unwrap_or(PassMode::Direct);
            if orig_mode == PassMode::Ignore {
                continue;
            }
            let arg_ty = body.locals[local_idx].ty;
            let addr_ty = func.types.intern_shape(TypeShape::PlaceAddress {
                pointee: arg_ty,
            });
            let alias = func.slots[slot.index()].alias;
            let addr = func.append_inst(
                entry_bb,
                InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
                addr_ty,
                ValueFact::NonNull,
            );
            let pval = func.param_values[arg_i + usize::from(has_sret)];
            if orig_mode == PassMode::Indirect {
                let sz = func.types.size_align(arg_ty).map_or(0, |sa| sa.size);
                if sz > 0 {
                    let cid = func.add_const(ConstData::Scalar(u128::from(sz)));
                    let cnt = func.append_inst(
                        entry_bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                        usize_ty,
                        ValueFact::Const(sz),
                    );
                    let (start, len) = func.push_extra(&[addr.0, pval.0, cnt.0]);
                    func.append_inst(
                        entry_bb,
                        InstRec::new(Opcode::CopyBytes, alias, 1, start, len),
                        unit_ty,
                        ValueFact::Unknown,
                    );
                }
            } else if matches!(orig_mode, PassMode::ScalarPair(_) | PassMode::Pair)
                && let Some([f0, f1]) = func.types.abi_pair(arg_ty)
            {
                let w0 = func.append_inst(
                    entry_bb,
                    InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, pval.0, 0),
                    f0.ty,
                    ValueFact::Unknown,
                );
                let a0 = if f0.offset == 0 {
                    addr
                } else {
                    let pty = func.types.intern_shape(TypeShape::PlaceAddress { pointee: f0.ty });
                    func.append_inst(
                        entry_bb,
                        InstRec::new(Opcode::FieldAddr, alias, f0.offset as u32, addr.0, 0),
                        pty,
                        ValueFact::NonNull,
                    )
                };
                func.append_inst(
                    entry_bb,
                    InstRec::new(Opcode::Store, alias, 0, a0.0, w0.0),
                    unit_ty,
                    ValueFact::Unknown,
                );
                let w1 = func.append_inst(
                    entry_bb,
                    InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, pval.0, 0),
                    f1.ty,
                    ValueFact::Unknown,
                );
                let a1 = if f1.offset == 0 {
                    addr
                } else {
                    let pty = func.types.intern_shape(TypeShape::PlaceAddress { pointee: f1.ty });
                    func.append_inst(
                        entry_bb,
                        InstRec::new(Opcode::FieldAddr, alias, f1.offset as u32, addr.0, 0),
                        pty,
                        ValueFact::NonNull,
                    )
                };
                func.append_inst(
                    entry_bb,
                    InstRec::new(Opcode::Store, alias, 0, a1.0, w1.0),
                    unit_ty,
                    ValueFact::Unknown,
                );
            } else {
                func.append_inst(
                    entry_bb,
                    InstRec::new(Opcode::Store, alias, 0, addr.0, pval.0),
                    unit_ty,
                    ValueFact::Unknown,
                );
            }
        }
    }

    // 4. Lower every reachable MIR block in RPO.
    let mut exit_envs: Vec<Option<Vec<Option<ValueId>>>> = vec![None; func.blocks.len()];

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
            unique_counter: &mut unique_counter,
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
                    || orig_abi.ret == PassMode::Ignore
                {
                    None
                } else if let Some(sret_ptr) = sret_param {
                    if let Some(slot) = local_slots[0] {
                        let sz = func.types.size_align(return_ty).map_or(0, |sa| sa.size);
                        if sz > 0 {
                            let alias = func.slots[slot.index()].alias;
                            let addr_ty = func.types.intern_shape(TypeShape::PlaceAddress {
                                pointee: return_ty,
                            });
                            let src_addr = func.append_inst(
                                pt.src_cfg,
                                InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
                                addr_ty,
                                ValueFact::NonNull,
                            );
                            let cid = func.add_const(ConstData::Scalar(u128::from(sz)));
                            let cnt = func.append_inst(
                                pt.src_cfg,
                                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                                usize_ty,
                                ValueFact::Const(sz),
                            );
                            let (start, len) = func.push_extra(&[sret_ptr.0, src_addr.0, cnt.0]);
                            let dst_alias = func.inst(sret_ptr).alias;
                            func.append_inst(
                                pt.src_cfg,
                                InstRec::new(Opcode::CopyBytes, dst_alias, 1, start, len),
                                unit_ty,
                                ValueFact::Unknown,
                            );
                        }
                    }
                    Some(sret_ptr)
                } else if let Some(slot) = local_slots[0] {
                    let alias = func.slots[slot.index()].alias;
                    let addr_ty = func.types.intern_shape(TypeShape::PlaceAddress {
                        pointee: return_ty,
                    });
                    let addr = func.append_inst(
                        pt.src_cfg,
                        InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
                        addr_ty,
                        ValueFact::NonNull,
                    );
                    if matches!(orig_abi.ret, PassMode::ScalarPair(_) | PassMode::Pair)
                        && let Some([f0, f1]) = func.types.abi_pair(return_ty)
                    {
                        let a0 = if f0.offset == 0 {
                            addr
                        } else {
                            let pty = func.types.intern_shape(TypeShape::PlaceAddress { pointee: f0.ty });
                            func.append_inst(
                                pt.src_cfg,
                                InstRec::new(Opcode::FieldAddr, alias, f0.offset as u32, addr.0, 0),
                                pty,
                                ValueFact::NonNull,
                            )
                        };
                        let w0 = func.append_inst(
                            pt.src_cfg,
                            InstRec::new(Opcode::Load, alias, 0, a0.0, 0),
                            f0.ty,
                            ValueFact::Unknown,
                        );
                        let a1 = if f1.offset == 0 {
                            addr
                        } else {
                            let pty = func.types.intern_shape(TypeShape::PlaceAddress { pointee: f1.ty });
                            func.append_inst(
                                pt.src_cfg,
                                InstRec::new(Opcode::FieldAddr, alias, f1.offset as u32, addr.0, 0),
                                pty,
                                ValueFact::NonNull,
                            )
                        };
                        let w1 = func.append_inst(
                            pt.src_cfg,
                            InstRec::new(Opcode::Load, alias, 0, a1.0, 0),
                            f1.ty,
                            ValueFact::Unknown,
                        );
                        let packed = func.append_inst(
                            pt.src_cfg,
                            InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, w0.0, w1.0),
                            return_ty,
                            ValueFact::Unknown,
                        );
                        Some(packed)
                    } else {
                        let load = func.append_inst(
                            pt.src_cfg,
                            InstRec::new(Opcode::Load, alias, 0, addr.0, 0),
                            return_ty,
                            ValueFact::Unknown,
                        );
                        Some(load)
                    }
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
                        unique_counter: &mut unique_counter,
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
                let disc_int = func.scalar_int_info(func.ty(disc_val));
                let disc_is_bool =
                    matches!(func.types.shape(func.ty(disc_val)), TypeShape::Bool);
                let norm_case_key = |val: u128| -> u64 {
                    match disc_int {
                        Some((bits, signed)) if bits < 64 => {
                            crate::eval::mask_or_sext(val as u64, bits, signed)
                        }
                        _ => val as u64,
                    }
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
                                (
                                    norm_case_key(val),
                                    make_target(&mut func, &mut env, pt.src_cfg, dst),
                                )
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
                } else if disc_is_bool && targets.cases.len() == 1 && targets.cases[0].0 == 1 {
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
                            (
                                norm_case_key(val),
                                make_target(&mut func, &mut env, pt.src_cfg, dst),
                            )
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
                        unique_counter: &mut unique_counter,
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
            BodyTerm::InlineAsm(asm) => {
                if let Some(dst) = asm.target {
                    Terminator::Goto(make_target(&mut func, &mut env, pt.src_cfg, dst))
                } else {
                    Terminator::Trap {
                        reason: TrapKind::AssertFailed,
                    }
                }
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
        TypeShape::Adt { name } => {
            if name.starts_with("core::ptr::non_null::NonNull<")
                || name.starts_with("alloc::boxed::Box<")
                || name.starts_with("core::num::nonzero::NonZero<")
                || name.starts_with("core::num::NonZero")
            {
                ValueFact::NonNull
            } else {
                ValueFact::Unknown
            }
        }
        _ => ValueFact::Unknown,
    }
}

fn normalize_abi(orig: &FunctionAbi) -> FunctionAbi {
    let mut args = Vec::with_capacity(orig.args.len() + usize::from(orig.ret == PassMode::Indirect));
    if orig.ret == PassMode::Indirect {
        args.push(PassMode::Direct);
    }
    for &m in &orig.args {
        args.push(if m == PassMode::Indirect {
            PassMode::Direct
        } else {
            m
        });
    }
    FunctionAbi {
        args,
        ret: if orig.ret == PassMode::Indirect {
            PassMode::Direct
        } else {
            orig.ret
        },
        c_variadic: orig.c_variadic,
    }
}

fn is_primitive_scalar(types: &RecordedTypes, ty: TyId) -> bool {
    let sem = types.semantic();
    if sem.is_union(ty) || sem.maybe_uninit_inner(ty).is_some() || sem.is_enum(ty) {
        return false;
    }
    if sem.is_vector(ty) {
        return true;
    }
    matches!(
        types.shape(ty),
        TypeShape::Int { .. }
            | TypeShape::Float { .. }
            | TypeShape::Bool
            | TypeShape::Char
            | TypeShape::Unit
            | TypeShape::Never
            | TypeShape::FunctionItem { .. }
            | TypeShape::Reference { .. }
            | TypeShape::RawPointer { .. }
            | TypeShape::PlaceAddress { .. }
    ) || (matches!(types.shape(ty), TypeShape::Other { .. })
        && !types.aggregate(ty).is_some()
        && types.size_align(ty).is_some_and(|sa| sa.size <= 8))
}

/// Returns `true` iff values of type `ty` can be represented bit-exactly in 1 or 2 SSA words
/// without a `StackSlot`. Any aggregate with sub-word packing, >2 fields, >16B size, arrays,
/// unions, or non-standard enum tag layouts uses a `StackSlot` with exact byte offsets (which
/// `opt/forward.rs`'s Field-Level SROA + Mem2Reg then promotes back into SSA registers).
fn can_be_pure_ssa(types: &RecordedTypes, ty: TyId) -> bool {
    let sem = types.semantic();
    if sem.is_union(ty) || sem.maybe_uninit_inner(ty).is_some() {
        return false;
    }
    if let Some(sa) = types.size_align(ty) {
        if sa.size == 0 {
            return true;
        }
        if sa.size > 16 {
            return false;
        }
    }
    if sem.is_vector(ty) {
        return true;
    }
    match types.shape(ty) {
        TypeShape::Int { .. }
        | TypeShape::Float { .. }
        | TypeShape::Bool
        | TypeShape::Char
        | TypeShape::Unit
        | TypeShape::Never
        | TypeShape::FunctionItem { .. }
        | TypeShape::Reference { .. }
        | TypeShape::RawPointer { .. }
        | TypeShape::PlaceAddress { .. } => true,
        TypeShape::Other { .. } => {
            !types.aggregate(ty).is_some()
                && !sem.is_enum(ty)
                && types.size_align(ty).is_some_and(|sa| sa.size <= 8)
        }
        TypeShape::Array { .. } => false,
        TypeShape::Tuple(elems) => {
            if elems.len() == 2
                && types.size_align(ty).is_some_and(|sa| sa.size == 16)
                && is_primitive_scalar(types, elems[0])
                && is_primitive_scalar(types, elems[1])
                && types.size_align(elems[0]).is_none_or(|s| s.size <= 8)
                && types.size_align(elems[1]).is_none_or(|s| s.size <= 8)
            {
                if let Some(agg) = types.aggregate(ty) {
                    agg.fields.len() == 2 && agg.fields[0].offset == 0 && agg.fields[1].offset == 8
                } else {
                    true
                }
            } else {
                false
            }
        }
        _ => {
            if sem.is_enum(ty) {
                let sa_ok = types.size_align(ty).is_some_and(|sa| sa.size == 16);
                if !sa_ok {
                    return false;
                }
                if let Some(el) = types.enum_layout(ty) {
                    let tag_ok = matches!(el.encoding, TagEncoding::Direct { .. })
                        && el.tag.is_none_or(|t| {
                            t.offset == 0 && types.size_align(t.ty).is_some_and(|s| s.size == 8)
                        });
                    if !tag_ok {
                        return false;
                    }
                }
                if let Some(agg) = types.aggregate(ty) {
                    return agg.variants.iter().all(|vfields| {
                        vfields.is_empty()
                            || (vfields.len() == 1
                                && vfields[0].offset == 8
                                && is_primitive_scalar(types, vfields[0].ty)
                                && types.size_align(vfields[0].ty).is_some_and(|s| s.size <= 8))
                    });
                }
                return true;
            }
            false
        }
    }
}

fn classify_slot_locals(body: &Body) -> Vec<bool> {
    let mut needs = vec![false; body.locals.len()];
    for (li, decl) in body.locals.iter().enumerate() {
        if !can_be_pure_ssa(&body.types, decl.ty) {
            needs[li] = true;
        }
    }
    if body.abi.ret == PassMode::Indirect && !needs.is_empty() {
        needs[0] = true;
    }
    for (arg_i, mode) in body.abi.args.iter().enumerate() {
        if *mode == PassMode::Indirect && arg_i + 1 < needs.len() {
            needs[arg_i + 1] = true;
        }
    }

    let check_place_read = |body: &Body, place: Place, needs: &mut [bool]| {
        let proj = body.projection(place.projection);
        let starts_with_deref = matches!(proj.first(), Some(ProjectionElem::Deref));
        for (i, elem) in proj.iter().enumerate() {
            match elem {
                ProjectionElem::Deref => {
                    // `(*(_x.f))` takes address of `_x` before dereferencing!
                    if i > 0 && !starts_with_deref {
                        needs[place.local.index()] = true;
                    }
                    break;
                }
                ProjectionElem::Index(_) | ProjectionElem::Subslice { .. } => {
                    needs[place.local.index()] = true;
                    break;
                }
                _ => {}
            }
        }
    };

    let check_place_write = |body: &Body, place: Place, needs: &mut [bool]| {
        check_place_read(body, place, needs);
        let proj = body.projection(place.projection);
        // `write_place` only handles pure SSA writes for `proj.is_empty()` or a single `Field`.
        // Any other non-Deref-leading write projection (`_x.a.b`, `(_x as Variant).0`, etc.)
        // falls through to `place_address` and therefore requires a stack slot.
        if !proj.is_empty()
            && !matches!(proj.first(), Some(ProjectionElem::Deref))
            && !(proj.len() == 1 && matches!(proj[0], ProjectionElem::Field(..)))
        {
            needs[place.local.index()] = true;
        }
    };

    let check_operand = |body: &Body, op: &Operand, needs: &mut [bool]| {
        if let Operand::Copy(p) | Operand::Move(p) = op {
            check_place_read(body, *p, needs);
        }
    };

    for stmt in &body.statements {
        match stmt {
            StatementKind::Assign(dst, rv) => {
                check_place_write(body, *dst, &mut needs);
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
                    Rvalue::Aggregate(_, ops)
                    | Rvalue::IntegerIntrinsic(_, ops)
                    | Rvalue::FloatIntrinsic(_, ops)
                    | Rvalue::Simd128(_, ops)
                    | Rvalue::SimdWide { args: ops, .. } => {
                        for o in ops {
                            check_operand(body, o, &mut needs);
                        }
                    }
                    Rvalue::Discriminant(p) | Rvalue::Len(p) => {
                        check_place_read(body, *p, &mut needs);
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
            StatementKind::SetDiscriminant(p, _) => check_place_write(body, *p, &mut needs),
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
                check_place_write(body, *destination, &mut needs);
                if let Operand::Constant(cid) = callee
                    && let ConstantKind::Function(Callee::Function { abi, .. }) =
                        &body.constant(*cid).kind
                {
                    if abi.ret == PassMode::Indirect {
                        let dproj = body.projection(destination.projection);
                        if !matches!(dproj.first(), Some(ProjectionElem::Deref)) {
                            needs[destination.local.index()] = true;
                        }
                    }
                    for (i, a) in args.iter().enumerate() {
                        if abi.args.get(i) == Some(&PassMode::Indirect)
                            && let Operand::Copy(p) | Operand::Move(p) = a
                        {
                            let pproj = body.projection(p.projection);
                            if !matches!(pproj.first(), Some(ProjectionElem::Deref)) {
                                needs[p.local.index()] = true;
                            }
                        }
                    }
                }
            }
            BodyTerm::CallIndirect {
                function,
                abi,
                args,
                destination,
                ..
            } => {
                check_operand(body, function, &mut needs);
                for a in args {
                    check_operand(body, a, &mut needs);
                }
                check_place_write(body, *destination, &mut needs);
                if abi.ret == PassMode::Indirect {
                    let dproj = body.projection(destination.projection);
                    if !matches!(dproj.first(), Some(ProjectionElem::Deref)) {
                        needs[destination.local.index()] = true;
                    }
                }
                for (i, a) in args.iter().enumerate() {
                    if abi.args.get(i) == Some(&PassMode::Indirect)
                        && let Operand::Copy(p) | Operand::Move(p) = a
                    {
                        let pproj = body.projection(p.projection);
                        if !matches!(pproj.first(), Some(ProjectionElem::Deref)) {
                            needs[p.local.index()] = true;
                        }
                    }
                }
            }
            BodyTerm::Assert { condition, .. } => check_operand(body, condition, &mut needs),
            BodyTerm::Drop { place, .. } => check_place_read(body, *place, &mut needs),
            BodyTerm::InlineAsm(asm) => {
                for op in &asm.operands {
                    match op {
                        kfrc_body::AsmOperand::In { val, ty, .. } => {
                            check_operand(body, val, &mut needs);
                            if body.types.size_align(*ty).is_some_and(|l| l.size > 8)
                                && !matches!(
                                    body.types.shape(*ty),
                                    TypeShape::Int {
                                        width: kfrc_body::IntegerWidth::W128,
                                        ..
                                    }
                                )
                                && let Operand::Copy(p) | Operand::Move(p) = val
                            {
                                let pproj = body.projection(p.projection);
                                if !matches!(pproj.first(), Some(ProjectionElem::Deref)) {
                                    needs[p.local.index()] = true;
                                }
                            }
                        }
                        kfrc_body::AsmOperand::Out {
                            place: Some(p),
                            ty,
                            ..
                        } => {
                            check_place_write(body, *p, &mut needs);
                            if ty.is_some_and(|t| {
                                body.types.size_align(t).is_some_and(|l| l.size > 8)
                                    && !matches!(
                                        body.types.shape(t),
                                        TypeShape::Int {
                                            width: kfrc_body::IntegerWidth::W128,
                                            ..
                                        }
                                    )
                            }) {
                                let pproj = body.projection(p.projection);
                                if !matches!(pproj.first(), Some(ProjectionElem::Deref)) {
                                    needs[p.local.index()] = true;
                                }
                            }
                        }
                        kfrc_body::AsmOperand::InOut {
                            in_val,
                            out_place,
                            in_ty,
                            out_ty,
                            ..
                        } => {
                            check_operand(body, in_val, &mut needs);
                            if body.types.size_align(*in_ty).is_some_and(|l| l.size > 8)
                                && !matches!(
                                    body.types.shape(*in_ty),
                                    TypeShape::Int {
                                        width: kfrc_body::IntegerWidth::W128,
                                        ..
                                    }
                                )
                                && let Operand::Copy(p) | Operand::Move(p) = in_val
                            {
                                let pproj = body.projection(p.projection);
                                if !matches!(pproj.first(), Some(ProjectionElem::Deref)) {
                                    needs[p.local.index()] = true;
                                }
                            }
                            if let Some(p) = out_place {
                                check_place_write(body, *p, &mut needs);
                                if out_ty.is_some_and(|t| {
                                    body.types.size_align(t).is_some_and(|l| l.size > 8)
                                        && !matches!(
                                            body.types.shape(t),
                                            TypeShape::Int {
                                                width: kfrc_body::IntegerWidth::W128,
                                                ..
                                            }
                                        )
                                }) {
                                    let pproj = body.projection(p.projection);
                                    if !matches!(pproj.first(), Some(ProjectionElem::Deref)) {
                                        needs[p.local.index()] = true;
                                    }
                                }
                            }
                        }
                        kfrc_body::AsmOperand::Out { place: None, .. }
                        | kfrc_body::AsmOperand::Const(_)
                        | kfrc_body::AsmOperand::SymFn(_)
                        | kfrc_body::AsmOperand::SymStatic(_) => {}
                    }
                }
            }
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
) -> (Vec<u64>, usize) {
    let n = body.blocks.len();
    let words = body.locals.len().div_ceil(64);
    if words == 0 {
        return (Vec::new(), 0);
    }
    let mut use_before_def = vec![0u64; n * words];
    let mut def_set = vec![0u64; n * words];

    #[inline]
    fn bit_contains(slice: &[u64], local: LocalId) -> bool {
        let idx = local.index();
        (slice[idx / 64] & (1u64 << (idx % 64))) != 0
    }
    #[inline]
    fn bit_insert(slice: &mut [u64], local: LocalId) {
        let idx = local.index();
        slice[idx / 64] |= 1u64 << (idx % 64);
    }

    let record_use = |local: LocalId, def: &[u64], ubd: &mut [u64]| {
        if !needs_slot[local.index()] && !bit_contains(def, local) {
            bit_insert(ubd, local);
        }
    };
    let record_place_reads = |body: &Body, place: Place, def: &[u64], ubd: &mut [u64]| {
        record_use(place.local, def, ubd);
        for elem in body.projection(place.projection) {
            if let ProjectionElem::Index(idx_local) = elem {
                record_use(*idx_local, def, ubd);
            }
        }
    };
    let record_op = |body: &Body, op: &Operand, def: &[u64], ubd: &mut [u64]| {
        if let Operand::Copy(p) | Operand::Move(p) = op {
            record_place_reads(body, *p, def, ubd);
        }
    };

    for &bb in rpo {
        let base = bb.index() * words;
        let def = &mut def_set[base..base + words];
        let ubd = &mut use_before_def[base..base + words];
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
                        Rvalue::Aggregate(_, ops)
                        | Rvalue::IntegerIntrinsic(_, ops)
                        | Rvalue::FloatIntrinsic(_, ops)
                        | Rvalue::Simd128(_, ops)
                        | Rvalue::SimdWide { args: ops, .. } => {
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
                            bit_insert(def, dst.local);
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
                    bit_insert(def, destination.local);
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
                    bit_insert(def, destination.local);
                } else {
                    record_place_reads(body, *destination, def, ubd);
                }
            }
            BodyTerm::Assert { condition, .. } => record_op(body, condition, def, ubd),
            BodyTerm::Drop { place, .. } => record_place_reads(body, *place, def, ubd),
            BodyTerm::InlineAsm(asm) => {
                // Record all reads before writes so `inout` on the same local records a read first.
                for op in &asm.operands {
                    match op {
                        kfrc_body::AsmOperand::In { val, .. } => record_op(body, val, def, ubd),
                        kfrc_body::AsmOperand::InOut { in_val, .. } => {
                            record_op(body, in_val, def, ubd);
                        }
                        _ => {}
                    }
                }
                for op in &asm.operands {
                    let out_place = match op {
                        kfrc_body::AsmOperand::Out { place, .. } => *place,
                        kfrc_body::AsmOperand::InOut { out_place, .. } => *out_place,
                        _ => None,
                    };
                    if let Some(p) = out_place {
                        if p.is_local() && !needs_slot[p.local.index()] {
                            bit_insert(def, p.local);
                        } else {
                            record_place_reads(body, p, def, ubd);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut live_in = use_before_def;
    let mut changed = true;
    while changed {
        changed = false;
        for &bb in rpo.iter().rev() {
            let b_base = bb.index() * words;
            for succ in body.block(bb).terminator.successors() {
                let s_base = succ.index() * words;
                for w in 0..words {
                    let add = live_in[s_base + w] & !def_set[b_base + w];
                    let prev = live_in[b_base + w];
                    let next = prev | add;
                    if next != prev {
                        live_in[b_base + w] = next;
                        changed = true;
                    }
                }
            }
        }
    }
    (live_in, words)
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
    unique_counter: &'a mut u32,
    usize_ty: TyId,
    unit_ty: TyId,
}

impl<'a> BlockLowerCtx<'a> {
    fn operand_ty(&self, op: &Operand) -> TyId {
        match op {
            Operand::Copy(p) | Operand::Move(p) => self.place_ty(*p),
            Operand::Constant(cid) => self.body.constant(*cid).ty,
        }
    }

    fn can_place_address(&self, place: Place) -> bool {
        if self.local_slots[place.local.index()].is_some() {
            return true;
        }
        matches!(
            self.body.projection(place.projection).first(),
            Some(ProjectionElem::Deref)
        )
    }

    fn field_addr(&mut self, base: ValueId, alias: AliasDomain, offset: u64, pointee: TyId) -> ValueId {
        if offset == 0 {
            return base;
        }
        let addr_ty = self
            .func
            .types
            
            .intern_shape(TypeShape::PlaceAddress { pointee });
        self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::FieldAddr, alias, offset as u32, base.0, 0),
            addr_ty,
            ValueFact::NonNull,
        )
    }

    fn emit_copy_bytes(&mut self, dst: ValueId, src: ValueId, byte_len: u64, dst_alias: AliasDomain) {
        if byte_len == 0 {
            return;
        }
        let cid = self.func.add_const(ConstData::Scalar(u128::from(byte_len)));
        let cnt = self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            self.usize_ty,
            ValueFact::Const(byte_len),
        );
        let (start, len) = self.func.push_extra(&[dst.0, src.0, cnt.0]);
        let dom = if dst_alias.is_none() {
            AliasDomain::SHARED_UNKNOWN
        } else {
            dst_alias
        };
        self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::CopyBytes, dom, 1, start, len),
            self.unit_ty,
            ValueFact::Unknown,
        );
    }

    fn store_operand_to_addr(
        &mut self,
        op: &Operand,
        dst_addr: ValueId,
        dst_ty: TyId,
        dst_alias: AliasDomain,
    ) -> Result<(), BuildError> {
        let sz = self.func.types.size_align(dst_ty).map_or(8, |sa| sa.size);
        if sz == 0 {
            return Ok(());
        }
        if !can_be_pure_ssa(&self.func.types, dst_ty)
            && let Operand::Copy(p) | Operand::Move(p) = op
            && self.can_place_address(*p)
        {
            let (src_addr, _) = self.place_address(*p)?;
            self.emit_copy_bytes(dst_addr, src_addr, sz, dst_alias);
            return Ok(());
        }
        let val = self.lower_operand(op)?;
        self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::Store, dst_alias, 0, dst_addr.0, val.0),
            self.unit_ty,
            ValueFact::Unknown,
        );
        Ok(())
    }

    fn write_discriminant_to_addr(
        &mut self,
        addr: ValueId,
        enum_ty: TyId,
        variant: u32,
        alias: AliasDomain,
    ) {
        let Some(el) = self.func.types.enum_layout(enum_ty).cloned() else {
            return;
        };
        let Some(tag) = el.tag else {
            return;
        };
        let tag_bits = match &el.encoding {
            TagEncoding::Empty | TagEncoding::Single { .. } => return,
            TagEncoding::Direct { discriminants } => {
                discriminants.get(variant as usize).copied().unwrap_or(u128::from(variant))
            }
            TagEncoding::Niche {
                untagged_variant, ..
            } => {
                if variant == *untagged_variant {
                    return;
                }
                let Some(bits) = crate::abi::encode_niche_tag(&self.func.types, enum_ty, variant)
                else {
                    return;
                };
                bits
            }
        };
        let tag_addr = self.field_addr(addr, alias, tag.offset, tag.ty);
        let cid = self.func.add_const(ConstData::Scalar(tag_bits));
        let tag_val = self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            tag.ty,
            ValueFact::Const(tag_bits as u64),
        );
        self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::Store, alias, 0, tag_addr.0, tag_val.0),
            self.unit_ty,
            ValueFact::Unknown,
        );
    }

    fn read_discriminant_from_addr(
        &mut self,
        addr: ValueId,
        enum_ty: TyId,
        dst_ty: TyId,
        alias: AliasDomain,
    ) -> ValueId {
        let Some(el) = self.func.types.enum_layout(enum_ty).cloned() else {
            let cid = self.func.add_const(ConstData::Scalar(0));
            return self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                dst_ty,
                ValueFact::Const(0),
            );
        };
        match &el.encoding {
            TagEncoding::Empty => {
                let cid = self.func.add_const(ConstData::Scalar(0));
                self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                    dst_ty,
                    ValueFact::Const(0),
                )
            }
            TagEncoding::Single { discriminant, .. } => {
                let dval = crate::abi::normalize_disc_for_ty(self.func, dst_ty, *discriminant);
                let cid = self.func.add_const(ConstData::Scalar(u128::from(dval)));
                self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                    dst_ty,
                    ValueFact::Const(dval),
                )
            }
            TagEncoding::Direct { .. } => {
                let Some(tag) = el.tag else {
                    let cid = self.func.add_const(ConstData::Scalar(0));
                    return self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                        dst_ty,
                        ValueFact::Const(0),
                    );
                };
                let tag_addr = self.field_addr(addr, alias, tag.offset, tag.ty);
                let raw = self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Load, alias, 0, tag_addr.0, 0),
                    tag.ty,
                    ValueFact::Unknown,
                );
                if tag.ty == dst_ty {
                    raw
                } else {
                    let mut rec = InstRec::new(
                        Opcode::Cast,
                        AliasDomain::NONE,
                        encode_cast(kfrc_body::CastKind::IntToInt),
                        raw.0,
                        0,
                    );
                    if let Some((_, true)) = self.func.scalar_int_info(tag.ty) {
                        rec.flags |= inst_flags::SIGNED;
                    }
                    self.func
                        .append_inst(self.bb, rec, dst_ty, ValueFact::Unknown)
                }
            }
            TagEncoding::Niche {
                untagged_variant,
                niche_variants,
                niche_start,
            } => {
                let Some(tag) = el.tag else {
                    let disc = self
                        .func
                        .types
                        .semantic()
                        .discriminant(enum_ty, *untagged_variant)
                        .unwrap_or(u128::from(*untagged_variant));
                    let cid = self.func.add_const(ConstData::Scalar(disc));
                    return self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                        dst_ty,
                        ValueFact::Const(disc as u64),
                    );
                };
                let tag_sz = self.func.types.size_align(tag.ty).map_or(8, |sa| sa.size);
                let tag_unsigned_ty = match tag_sz {
                    1 => self.func.types.intern_shape(TypeShape::Int {
                        width: kfrc_body::IntegerWidth::W8,
                        signed: false,
                    }),
                    2 => self.func.types.intern_shape(TypeShape::Int {
                        width: kfrc_body::IntegerWidth::W16,
                        signed: false,
                    }),
                    4 => self.func.types.intern_shape(TypeShape::Int {
                        width: kfrc_body::IntegerWidth::W32,
                        signed: false,
                    }),
                    _ => self.usize_ty,
                };
                let tag_addr = self.field_addr(addr, alias, tag.offset, tag_unsigned_ty);
                let raw = self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Load, alias, 0, tag_addr.0, 0),
                    tag_unsigned_ty,
                    ValueFact::Unknown,
                );
                let tag_mask = crate::abi::niche_tag_mask(&self.func.types, enum_ty);
                let bool_ty = self.func.types.intern_shape(TypeShape::Bool);
                let types_snapshot = std::mem::take(&mut self.func.types);
                let mut emitted = Vec::new();
                let disc_v = crate::abi::emit_niche_discriminant(
                    self.func,
                    &types_snapshot,
                    enum_ty,
                    dst_ty,
                    raw,
                    tag_unsigned_ty,
                    bool_ty,
                    tag_mask,
                    *untagged_variant,
                    niche_variants,
                    *niche_start,
                    &mut emitted,
                );
                self.func.types = types_snapshot;
                self.func.blocks[self.bb.index()].insts.extend(emitted);
                disc_v
            }
        }
    }

    fn load_abi_arg(&mut self, op: &Operand, orig_mode: PassMode) -> Result<ValueId, BuildError> {
        let ty = self.operand_ty(op);
        match orig_mode {
            PassMode::Ignore => Ok(emit_undef_or_zero(self.func, self.bb, ty)),
            PassMode::Indirect => {
                // SysV/Rust `PassMode::Indirect` passes a pointer to a caller-owned temporary copy
                // so callees (including LLVM-compiled stdlib) may freely mutate the buffer in place.
                let sa = self
                    .func
                    .types
                    .size_align(ty)
                    .unwrap_or(kfrc_body::SizeAlign { size: 8, align: 8 });
                let slot_idx = self.func.slots.len() as u32;
                let alias = AliasDomain::local(slot_idx);
                let slot = self.func.add_slot(StackSlotDecl {
                    ty,
                    size: sa.size as u32,
                    align: sa.align.max(1) as u32,
                    alias,
                    is_indirect_ret: false,
                });
                let addr_ty = self
                    .func
                    .types
                    
                    .intern_shape(TypeShape::PlaceAddress { pointee: ty });
                let tmp_addr = self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
                    addr_ty,
                    ValueFact::NonNull,
                );
                self.store_operand_to_addr(op, tmp_addr, ty, alias)?;
                Ok(tmp_addr)
            }
            PassMode::ScalarPair(_) | PassMode::Pair
                if !can_be_pure_ssa(&self.func.types, ty) =>
            {
                if let Operand::Copy(p) | Operand::Move(p) = op
                    && self.can_place_address(*p)
                    && let Some([f0, f1]) = self.func.types.abi_pair(ty)
                {
                    let (addr, alias) = self.place_address(*p)?;
                    let a0 = self.field_addr(addr, alias, f0.offset, f0.ty);
                    let w0 = self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Load, alias, 0, a0.0, 0),
                        f0.ty,
                        ValueFact::Unknown,
                    );
                    let a1 = self.field_addr(addr, alias, f1.offset, f1.ty);
                    let w1 = self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Load, alias, 0, a1.0, 0),
                        f1.ty,
                        ValueFact::Unknown,
                    );
                    return Ok(self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, w0.0, w1.0),
                        ty,
                        ValueFact::Unknown,
                    ));
                }
                self.lower_operand(op)
            }
            _ => self.lower_operand(op),
        }
    }

    fn store_abi_call_result(
        &mut self,
        res: ValueId,
        destination: Place,
        orig_ret_mode: PassMode,
    ) -> Result<(), BuildError> {
        if orig_ret_mode == PassMode::Indirect || orig_ret_mode == PassMode::Ignore {
            return Ok(());
        }
        let dst_ty = self.place_ty(destination);
        if matches!(orig_ret_mode, PassMode::ScalarPair(_) | PassMode::Pair)
            && !can_be_pure_ssa(&self.func.types, dst_ty)
            && self.can_place_address(destination)
            && let Some([f0, f1]) = self.func.types.abi_pair(dst_ty)
        {
            let (addr, alias) = self.place_address(destination)?;
            let w0 = self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, res.0, 0),
                f0.ty,
                ValueFact::Unknown,
            );
            let a0 = self.field_addr(addr, alias, f0.offset, f0.ty);
            self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::Store, alias, 0, a0.0, w0.0),
                self.unit_ty,
                ValueFact::Unknown,
            );
            let w1 = self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, res.0, 0),
                f1.ty,
                ValueFact::Unknown,
            );
            let a1 = self.field_addr(addr, alias, f1.offset, f1.ty);
            self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::Store, alias, 0, a1.0, w1.0),
                self.unit_ty,
                ValueFact::Unknown,
            );
            return Ok(());
        }
        self.write_place(destination, res)
    }

    fn lower_statement(&mut self, stmt: &StatementKind) -> Result<(), BuildError> {
        match stmt {
            StatementKind::Assign(place, rv) => {
                let dst_ty = self.place_ty(*place);
                if !can_be_pure_ssa(&self.func.types, dst_ty) && self.can_place_address(*place) {
                    match rv {
                        Rvalue::Use(op)
                        | Rvalue::Opaque(op)
                        | Rvalue::Cast(kfrc_body::CastKind::Transmute, op, _) => {
                            let (dst_addr, dst_alias) = self.place_address(*place)?;
                            self.store_operand_to_addr(op, dst_addr, dst_ty, dst_alias)?;
                            return Ok(());
                        }
                        Rvalue::SimdWide { bits, op, args }
                            if *bits == 256 && *op == kfrc_body::Simd128Op::Splat8 && args.len() == 1 =>
                        {
                            let (dst_addr, dst_alias) = self.place_address(*place)?;
                            let scalar_val = self.lower_operand(&args[0])?;
                            let (start, len) =
                                self.func.push_extra(&[dst_addr.0, scalar_val.0]);
                            self.func.append_inst(
                                self.bb,
                                InstRec::new(
                                    Opcode::SimdWide,
                                    dst_alias,
                                    crate::ir::encode_simd_wide(false, *op),
                                    start,
                                    len,
                                ),
                                self.unit_ty,
                                ValueFact::Unknown,
                            );
                            return Ok(());
                        }
                        Rvalue::SimdWide { bits, op, args } if !op.is_bitmask() && args.len() == 2 => {
                            let (dst_addr, dst_alias) = self.place_address(*place)?;
                            let (lhs_addr, _) = self.operand_address(&args[0])?;
                            let (rhs_addr, _) = self.operand_address(&args[1])?;
                            let (start, len) = self
                                .func
                                .push_extra(&[dst_addr.0, lhs_addr.0, rhs_addr.0]);
                            self.func.append_inst(
                                self.bb,
                                InstRec::new(
                                    Opcode::SimdWide,
                                    dst_alias,
                                    crate::ir::encode_simd_wide(*bits == 512, *op),
                                    start,
                                    len,
                                ),
                                self.unit_ty,
                                ValueFact::Unknown,
                            );
                            return Ok(());
                        }
                        Rvalue::Aggregate(kind, ops) => {
                            let (dst_addr, dst_alias) = self.place_address(*place)?;
                            match kind {
                                AggregateKind::Union { ty, field } => {
                                    if let Some(op) = ops.first() {
                                        let off = self.field_byte_offset(*ty, None, field.0);
                                        let fty = self.operand_ty(op);
                                        let faddr = self.field_addr(dst_addr, dst_alias, off, fty);
                                        self.store_operand_to_addr(op, faddr, fty, dst_alias)?;
                                    }
                                }
                                AggregateKind::Array(elem_ty) => {
                                    let stride = self
                                        .func
                                        .types
                                        .size_align(*elem_ty)
                                        .map_or(8, |sa| sa.size);
                                    if !self.try_emit_uniform_splat_stores(
                                        ops, *elem_ty, stride, dst_addr, dst_alias,
                                    )? {
                                        for (i, op) in ops.iter().enumerate() {
                                            let faddr = self.field_addr(
                                                dst_addr,
                                                dst_alias,
                                                (i as u64) * stride,
                                                *elem_ty,
                                            );
                                            self.store_operand_to_addr(
                                                op, faddr, *elem_ty, dst_alias,
                                            )?;
                                        }
                                    }
                                }
                                AggregateKind::Adt { ty, variant }
                                    if self.func.types.semantic().is_enum(*ty) =>
                                {
                                    for (i, op) in ops.iter().enumerate() {
                                        let off = self.field_byte_offset(
                                            *ty,
                                            Some(variant.0),
                                            i as u32,
                                        );
                                        let fty = self.operand_ty(op);
                                        let faddr = self.field_addr(dst_addr, dst_alias, off, fty);
                                        self.store_operand_to_addr(op, faddr, fty, dst_alias)?;
                                    }
                                    self.write_discriminant_to_addr(
                                        dst_addr,
                                        *ty,
                                        variant.0,
                                        dst_alias,
                                    );
                                }
                                _ => {
                                    // Detect uniform SIMD / vector struct splats (`_mm_set1_epi8`,
                                    // `_mm256_set1_epi8`, `i8x16(a, a, ..., a)`, `i16x8`, `i32x4`)
                                    // where all fields share the exact same scalar operand at
                                    // contiguous `0, stride, 2*stride, ...` offsets!
                                    let mut handled_splat = false;
                                    if ops.len() >= 2 {
                                        let f0_ty = self.operand_ty(&ops[0]);
                                        let stride = self
                                            .func
                                            .types
                                            .size_align(f0_ty)
                                            .map_or(0, |sa| sa.size);
                                        let contiguous = matches!(stride, 1 | 2 | 4)
                                            && ops.iter().enumerate().all(|(i, op)| {
                                                self.operand_ty(op) == f0_ty
                                                    && self.field_byte_offset(dst_ty, None, i as u32)
                                                        == (i as u64) * stride
                                            });
                                        if contiguous {
                                            handled_splat = self.try_emit_uniform_splat_stores(
                                                ops, f0_ty, stride, dst_addr, dst_alias,
                                            )?;
                                        }
                                    }
                                    if !handled_splat {
                                        for (i, op) in ops.iter().enumerate() {
                                            let off = self.field_byte_offset(dst_ty, None, i as u32);
                                            let fty = self.operand_ty(op);
                                            let faddr =
                                                self.field_addr(dst_addr, dst_alias, off, fty);
                                            self.store_operand_to_addr(
                                                op, faddr, fty, dst_alias,
                                            )?;
                                        }
                                    }
                                }
                            }
                            return Ok(());
                        }
                        Rvalue::Repeat(op, count) => {
                            let (dst_addr, dst_alias) = self.place_address(*place)?;
                            let elem_ty = match self.func.types.shape(dst_ty) {
                                TypeShape::Array { element, .. } => *element,
                                _ => self.operand_ty(op),
                            };
                            let elem_sz = self
                                .func
                                .types
                                .size_align(elem_ty)
                                .map_or(8, |sa| sa.size);
                            if *count == 0 || elem_sz == 0 {
                                return Ok(());
                            }
                            let total_bytes = count.saturating_mul(elem_sz);
                            if matches!(elem_sz, 1 | 2 | 4)
                                && total_bytes >= 8
                                && total_bytes <= 64
                                && total_bytes.is_multiple_of(8)
                                && matches!(
                                    self.func.types.shape(elem_ty),
                                    TypeShape::Int { .. } | TypeShape::Bool
                                )
                            {
                                let elem_val = self.lower_operand(op)?;
                                self.emit_word_splat_stores(
                                    elem_val, elem_sz, total_bytes, dst_addr, dst_alias,
                                );
                                return Ok(());
                            }
                            if elem_sz == 1 && *count > 32 {
                                let byte_val = self.lower_operand(op)?;
                                let cid = self
                                    .func
                                    .add_const(ConstData::Scalar(u128::from(*count)));
                                let cnt = self.func.append_inst(
                                    self.bb,
                                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                                    self.usize_ty,
                                    ValueFact::Const(*count),
                                );
                                let callee_id = self.func.add_callee(CalleeDecl {
                                    symbol: "memset".to_owned(),
                                    abi: FunctionAbi {
                                        args: vec![PassMode::Direct; 3],
                                        ret: PassMode::Direct,
                                        c_variadic: false,
                                    },
                                    calling_conv: CallingConv::SysV,
                                    atomic_kind: None,
                                });
                                let (start, len) =
                                    self.func.push_extra(&[dst_addr.0, byte_val.0, cnt.0]);
                                self.func.append_inst(
                                    self.bb,
                                    InstRec::new(
                                        Opcode::Call,
                                        dst_alias,
                                        callee_id.0,
                                        start,
                                        len,
                                    ),
                                    self.usize_ty,
                                    ValueFact::Unknown,
                                );
                            } else if *count <= 64 {
                                for i in 0..*count {
                                    let faddr = self.field_addr(
                                        dst_addr,
                                        dst_alias,
                                        i * elem_sz,
                                        elem_ty,
                                    );
                                    self.store_operand_to_addr(op, faddr, elem_ty, dst_alias)?;
                                }
                            } else {
                                // Store element 0, then double with `CopyBytes` in O(log count) ops!
                                self.store_operand_to_addr(op, dst_addr, elem_ty, dst_alias)?;
                                let mut filled = 1u64;
                                while filled < *count {
                                    let chunk_elems = filled.min(*count - filled);
                                    let chunk_bytes = chunk_elems * elem_sz;
                                    let next_addr = self.field_addr(
                                        dst_addr,
                                        dst_alias,
                                        filled * elem_sz,
                                        elem_ty,
                                    );
                                    self.emit_copy_bytes(
                                        next_addr,
                                        dst_addr,
                                        chunk_bytes,
                                        dst_alias,
                                    );
                                    filled += chunk_elems;
                                }
                            }
                            return Ok(());
                        }
                        _ => {}
                    }
                }
                let val = self.lower_rvalue(rv, dst_ty)?;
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
                    let (addr, alias) = self.place_address(*place)?;
                    self.write_discriminant_to_addr(addr, ty, variant.0, alias);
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

                // Resolve static callee if constant.
                if let Operand::Constant(cid) = callee {
                    let c = self.body.constant(*cid);
                    match &c.kind {
                        ConstantKind::Function(Callee::Intrinsic { name }) => {
                            let mut arg_vals = Vec::with_capacity(args.len());
                            for a in args {
                                arg_vals.push(self.lower_operand(a)?);
                            }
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
                                atomic_kind: None,
                            });
                            let raw: Vec<u32> = arg_vals.iter().map(|v| v.0).collect();
                            let (start, len) = self.func.push_extra(&raw);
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
                            let orig_abi = abi.clone();
                            let norm_abi = normalize_abi(&orig_abi);
                            let mut call_args = Vec::with_capacity(
                                args.len() + usize::from(orig_abi.ret == PassMode::Indirect),
                            );
                            let call_ret_ty = if orig_abi.ret == PassMode::Indirect {
                                let (dst_addr, _) = self.place_address(*destination)?;
                                call_args.push(dst_addr);
                                self.func
                                    .types
                                    
                                    .intern_shape(TypeShape::PlaceAddress { pointee: dst_ty })
                            } else {
                                dst_ty
                            };
                            for (i, a) in args.iter().enumerate() {
                                let mode = orig_abi
                                    .args
                                    .get(i)
                                    .copied()
                                    .unwrap_or(PassMode::Direct);
                                call_args.push(self.load_abi_arg(a, mode)?);
                            }
                            let callee_id = self.func.add_callee(CalleeDecl {
                                symbol: symbol.clone(),
                                abi: norm_abi,
                                calling_conv: CallingConv::SysV,
                                atomic_kind: None,
                            });
                            let raw: Vec<u32> = call_args.iter().map(|v| v.0).collect();
                            let (start, len) = self.func.push_extra(&raw);
                            let res = self.func.append_inst(
                                self.bb,
                                InstRec::new(
                                    Opcode::Call,
                                    AliasDomain::SHARED_UNKNOWN,
                                    callee_id.0,
                                    start,
                                    len,
                                ),
                                call_ret_ty,
                                ValueFact::Unknown,
                            );
                            self.store_abi_call_result(res, *destination, orig_abi.ret)?;
                            return Ok(());
                        }
                        ConstantKind::Function(Callee::RuntimeComparison(cmp)) => {
                            let mut arg_vals = Vec::with_capacity(args.len());
                            for a in args {
                                arg_vals.push(self.lower_operand(a)?);
                            }
                            let callee_id = self.func.add_callee(CalleeDecl {
                                symbol: cmp.symbol().to_owned(),
                                abi: cmp.abi(),
                                calling_conv: CallingConv::SysV,
                                atomic_kind: None,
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
                let mut arg_vals = Vec::with_capacity(args.len());
                for a in args {
                    arg_vals.push(self.lower_operand(a)?);
                }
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
                let orig_abi = abi.clone();
                let norm_abi = normalize_abi(&orig_abi);
                let fn_val = self.lower_operand(function)?;
                let mut call_args = Vec::with_capacity(
                    args.len() + usize::from(orig_abi.ret == PassMode::Indirect),
                );
                let call_ret_ty = if orig_abi.ret == PassMode::Indirect {
                    let (dst_addr, _) = self.place_address(*destination)?;
                    call_args.push(dst_addr);
                    self.func
                        .types
                        
                        .intern_shape(TypeShape::PlaceAddress { pointee: dst_ty })
                } else {
                    dst_ty
                };
                for (i, a) in args.iter().enumerate() {
                    let mode = orig_abi.args.get(i).copied().unwrap_or(PassMode::Direct);
                    call_args.push(self.load_abi_arg(a, mode)?);
                }
                let mut raw = Vec::with_capacity(call_args.len() + 1);
                raw.push(fn_val.0);
                raw.extend(call_args.iter().map(|v| v.0));
                let (start, len) = self.func.push_extra(&raw);
                let abi_idx = self.func.indirect_abis.len() as u32;
                self.func.indirect_abis.push(norm_abi);
                let res = self.func.append_inst(
                    self.bb,
                    InstRec::new(
                        Opcode::CallIndirect,
                        AliasDomain::SHARED_UNKNOWN,
                        abi_idx,
                        start,
                        len,
                    ),
                    call_ret_ty,
                    ValueFact::Unknown,
                );
                self.store_abi_call_result(res, *destination, orig_abi.ret)?;
            }
            BodyTerm::InlineAsm(asm) => {
                self.lower_inline_asm(asm)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn lower_inline_asm(&mut self, asm: &kfrc_body::InlineAsmStmt) -> Result<(), BuildError> {
        let mut ir_operands = Vec::with_capacity(asm.operands.len());
        let mut extra_vals: Vec<u32> = Vec::new();
        let mut pending_outs: Vec<(Place, TyId, ValueId, AliasDomain, u8, bool)> = Vec::new();

        let ty_info = |func: &Function, ty: TyId| -> (u8, bool, bool) {
            let bytes = func
                .types
                .size_align(ty)
                .map_or(8, |l| l.size.clamp(1, 64) as u8);
            let is_float = matches!(func.types.shape(ty), TypeShape::Float { .. });
            let is_128_int = matches!(
                func.types.shape(ty),
                TypeShape::Int {
                    width: kfrc_body::IntegerWidth::W128,
                    ..
                }
            );
            (bytes, is_float, is_128_int)
        };

        let lower_asm_in = |this: &mut Self,
                            extra_vals: &mut Vec<u32>,
                            val: &Operand,
                            ty: TyId|
         -> Result<(u16, u8, bool, bool), BuildError> {
            let (bytes, is_float, is_128_int) = ty_info(this.func, ty);
            let idx = extra_vals.len() as u16;
            if bytes <= 8 {
                let v = this.lower_operand(val)?;
                extra_vals.push(v.0);
                Ok((idx, bytes, is_float, false))
            } else {
                let slot_id = this.func.slots.len() as u32;
                let alias = AliasDomain::local(slot_id);
                let align = u32::from(bytes).clamp(8, 32);
                this.func.add_slot(StackSlotDecl {
                    ty,
                    size: u32::from(bytes),
                    align,
                    alias,
                    is_indirect_ret: false,
                });
                let pty = this
                    .func
                    .types
                    .intern_shape(TypeShape::PlaceAddress { pointee: ty });
                let slot_addr = this.func.append_inst(
                    this.bb,
                    InstRec::new(Opcode::SlotAddr, alias, slot_id, 0, 0),
                    pty,
                    ValueFact::NonNull,
                );
                if is_128_int {
                    let v = this.lower_operand(val)?;
                    this.func.append_inst(
                        this.bb,
                        InstRec::new(Opcode::Store, alias, 0, slot_addr.0, v.0),
                        this.unit_ty,
                        ValueFact::Unknown,
                    );
                } else if let Operand::Copy(p) | Operand::Move(p) = val {
                    let (src_addr, _) = this.place_address(*p)?;
                    let c_sz = this.func.add_const(ConstData::Scalar(u128::from(bytes)));
                    let sz_v = this.func.append_inst(
                        this.bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, c_sz.0, 0, 0),
                        this.usize_ty,
                        ValueFact::Const(u64::from(bytes)),
                    );
                    let (es, el) = this.func.push_extra(&[slot_addr.0, src_addr.0, sz_v.0]);
                    this.func.append_inst(
                        this.bb,
                        InstRec::new(Opcode::CopyBytes, alias, 1, es, el),
                        this.unit_ty,
                        ValueFact::Unknown,
                    );
                } else {
                    let v = this.lower_operand(val)?;
                    this.func.append_inst(
                        this.bb,
                        InstRec::new(Opcode::Store, alias, 0, slot_addr.0, v.0),
                        this.unit_ty,
                        ValueFact::Unknown,
                    );
                }
                extra_vals.push(slot_addr.0);
                Ok((idx, bytes, is_float, true))
            }
        };

        let mut alloc_asm_out = |this: &mut Self,
                                 extra_vals: &mut Vec<u32>,
                                 place: Option<Place>,
                                 ty: Option<TyId>|
         -> (Option<u16>, u8, bool) {
            if let (Some(p), Some(out_ty)) = (place, ty) {
                let (bytes, is_float, is_128_int) = ty_info(this.func, out_ty);
                let slot_id = this.func.slots.len() as u32;
                let alias = AliasDomain::local(slot_id);
                let slot_size = u32::from(bytes).max(8);
                let align = u32::from(bytes).clamp(8, 32);
                this.func.add_slot(StackSlotDecl {
                    ty: out_ty,
                    size: slot_size,
                    align,
                    alias,
                    is_indirect_ret: false,
                });
                let pty = this
                    .func
                    .types
                    .intern_shape(TypeShape::PlaceAddress { pointee: out_ty });
                let slot_addr = this.func.append_inst(
                    this.bb,
                    InstRec::new(Opcode::SlotAddr, alias, slot_id, 0, 0),
                    pty,
                    ValueFact::NonNull,
                );
                let idx = extra_vals.len() as u16;
                extra_vals.push(slot_addr.0);
                pending_outs.push((p, out_ty, slot_addr, alias, bytes, is_128_int));
                (Some(idx), bytes, is_float)
            } else {
                (None, 8, false)
            }
        };

        for op in &asm.operands {
            match op {
                kfrc_body::AsmOperand::In { reg, val, ty } => {
                    let (extra_idx, bytes, is_float, is_slot) =
                        lower_asm_in(self, &mut extra_vals, val, *ty)?;
                    ir_operands.push(crate::ir::IrAsmOperand::In {
                        reg: *reg,
                        extra_idx,
                        bytes,
                        is_float,
                        is_slot,
                    });
                }
                kfrc_body::AsmOperand::Out {
                    reg,
                    late,
                    place,
                    ty,
                } => {
                    let (extra_idx, bytes, is_float) =
                        alloc_asm_out(self, &mut extra_vals, *place, *ty);
                    ir_operands.push(crate::ir::IrAsmOperand::Out {
                        reg: *reg,
                        late: *late,
                        extra_idx,
                        bytes,
                        is_float,
                    });
                }
                kfrc_body::AsmOperand::InOut {
                    reg,
                    late,
                    in_val,
                    out_place,
                    in_ty,
                    out_ty,
                } => {
                    let (in_extra_idx, in_bytes, in_is_float, in_is_slot) =
                        lower_asm_in(self, &mut extra_vals, in_val, *in_ty)?;
                    let (out_extra_idx, out_bytes, out_is_float) =
                        alloc_asm_out(self, &mut extra_vals, *out_place, *out_ty);
                    ir_operands.push(crate::ir::IrAsmOperand::InOut {
                        reg: *reg,
                        late: *late,
                        in_extra_idx,
                        in_bytes,
                        in_is_float,
                        in_is_slot,
                        out_extra_idx,
                        out_bytes,
                        out_is_float,
                    });
                }
                kfrc_body::AsmOperand::Const(s) => {
                    ir_operands.push(crate::ir::IrAsmOperand::Const(s.clone()));
                }
                kfrc_body::AsmOperand::SymFn(s) => {
                    ir_operands.push(crate::ir::IrAsmOperand::SymFn(s.clone()));
                }
                kfrc_body::AsmOperand::SymStatic(s) => {
                    ir_operands.push(crate::ir::IrAsmOperand::SymStatic(s.clone()));
                }
            }
        }

        let asm_idx = self.func.inline_asms.len() as u32;
        self.func.inline_asms.push(crate::ir::InlineAsmDecl {
            template: asm.template.clone(),
            operands: ir_operands,
            options: asm.options,
        });
        let (start, len) = self.func.push_extra(&extra_vals);
        let alias = if asm.options.nomem {
            AliasDomain::NONE
        } else {
            AliasDomain::SHARED_UNKNOWN
        };
        self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::InlineAsm, alias, asm_idx, start, len),
            self.unit_ty,
            ValueFact::Unknown,
        );

        for (out_place, out_ty, slot_addr, slot_alias, bytes, is_128_int) in pending_outs {
            if bytes <= 8 || is_128_int {
                let loaded = self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Load, slot_alias, 0, slot_addr.0, 0),
                    out_ty,
                    ValueFact::Unknown,
                );
                self.write_place(out_place, loaded)?;
            } else {
                let (dst_addr, dst_alias) = self.place_address(out_place)?;
                let c_sz = self.func.add_const(ConstData::Scalar(u128::from(bytes)));
                let sz_v = self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, c_sz.0, 0, 0),
                    self.usize_ty,
                    ValueFact::Const(u64::from(bytes)),
                );
                let (es, el) = self.func.push_extra(&[dst_addr.0, slot_addr.0, sz_v.0]);
                self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::CopyBytes, dst_alias, 1, es, el),
                    self.unit_ty,
                    ValueFact::Unknown,
                );
            }
        }
        Ok(())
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
                let dom = AliasDomain::unique(*self.unique_counter);
                *self.unique_counter = self.unique_counter.saturating_add(1);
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
        if op == BinaryOp::Offset {
            let pointee = match self.func.types.shape(self.func.ty(lhs)) {
                TypeShape::RawPointer { pointee, .. }
                | TypeShape::Reference { pointee, .. }
                | TypeShape::PlaceAddress { pointee } => Some(*pointee),
                _ => None,
            };
            let stride = pointee
                .and_then(|p| self.func.types.size_align(p))
                .map_or(1, |sa| sa.size) as u32;
            let alias = self.func.inst(lhs).alias;
            if stride == 0 {
                return self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Copy, alias, 0, lhs.0, 0),
                    ty,
                    self.func.fact(lhs),
                );
            }
            return self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::IndexAddr, alias, stride, lhs.0, rhs.0),
                ty,
                ValueFact::Unknown,
            );
        }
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
            Rvalue::Ref(_kind, place) => {
                let is_fat_dst = self
                    .func
                    .types
                    .size_align(dst_ty)
                    .is_some_and(|sa| sa.size > 8);
                let projs = self.body.projection(place.projection);
                if is_fat_dst
                    && projs.len() == 1
                    && matches!(projs[0], ProjectionElem::Deref)
                    && self.local_slots[place.local.index()].is_none()
                {
                    let fat = self.read_local_value(place.local)?;
                    let dom = self.func.inst(fat).alias;
                    let rec = InstRec::new(Opcode::Copy, dom, 0, fat.0, 0);
                    return Ok(self.func.append_inst(self.bb, rec, dst_ty, ValueFact::NonNull));
                }
                let (addr, meta, alias) = self.place_address_with_meta(*place)?;
                if is_fat_dst {
                    let meta_val = meta.unwrap_or_else(|| {
                        let cid = self.func.add_const(ConstData::Scalar(0));
                        self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                            self.usize_ty,
                            ValueFact::Const(0),
                        )
                    });
                    return Ok(self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::MakeSlice, alias, 0, addr.0, meta_val.0),
                        dst_ty,
                        ValueFact::NonNull,
                    ));
                }
                let rec = InstRec::new(Opcode::Copy, alias, 0, addr.0, 0);
                Ok(self.func.append_inst(self.bb, rec, dst_ty, ValueFact::NonNull))
            }
            Rvalue::RawPointer(_, place) => {
                let is_fat_dst = self
                    .func
                    .types
                    .size_align(dst_ty)
                    .is_some_and(|sa| sa.size > 8);
                let projs = self.body.projection(place.projection);
                if is_fat_dst
                    && projs.len() == 1
                    && matches!(projs[0], ProjectionElem::Deref)
                    && self.local_slots[place.local.index()].is_none()
                {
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
                let (addr, meta, alias) = self.place_address_with_meta(*place)?;
                if alias.is_local() || alias.unique_index().is_some() {
                    self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::Escape, alias, 0, addr.0, 0),
                        self.unit_ty,
                        ValueFact::Unknown,
                    );
                }
                if is_fat_dst {
                    let meta_val = meta.unwrap_or_else(|| {
                        let cid = self.func.add_const(ConstData::Scalar(0));
                        self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                            self.usize_ty,
                            ValueFact::Const(0),
                        )
                    });
                    return Ok(self.func.append_inst(
                        self.bb,
                        InstRec::new(
                            Opcode::MakeSlice,
                            AliasDomain::SHARED_UNKNOWN,
                            0,
                            addr.0,
                            meta_val.0,
                        ),
                        dst_ty,
                        ValueFact::Unknown,
                    ));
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
                let idx = self.func.add_intrinsic(intr.clone());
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
                    AggregateKind::Tuple
                        if vals.len() == 2
                            && matches!(
                                self.func.types.shape(dst_ty),
                                TypeShape::Reference { .. } | TypeShape::RawPointer { .. }
                            )
                            && self
                                .func
                                .types
                                .size_align(dst_ty)
                                .is_some_and(|sa| sa.size > 8) =>
                    {
                        let ptr_alias = self.func.inst(ValueId(vals[0])).alias;
                        Ok(self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::MakeSlice, ptr_alias, 0, vals[0], vals[1]),
                            dst_ty,
                            ValueFact::Unknown,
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
                let pty = self.place_ty(*place);
                if self.can_place_address(*place) {
                    let (addr, alias) = self.place_address(*place)?;
                    return Ok(self.read_discriminant_from_addr(addr, pty, dst_ty, alias));
                }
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
                // Slice length: walk the full projection chain to extract exact metadata
                // (handles `*slice`, `*(*self).slice`, `(*slice)[from..to]`, etc.)!
                if self.can_place_address(*place) {
                    let (_, meta, _) = self.place_address_with_meta(*place)?;
                    if let Some(m) = meta {
                        return Ok(m);
                    }
                }
                let v = self.read_place(*place)?;
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, v.0, 0),
                    self.usize_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::FloatIntrinsic(op, ops) => {
                let mut vals = Vec::with_capacity(ops.len());
                for o in ops {
                    vals.push(self.lower_operand(o)?.0);
                }
                let (start, len) = self.func.push_extra(&vals);
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(
                        Opcode::FloatIntrinsic,
                        AliasDomain::NONE,
                        crate::ir::encode_float_intrinsic(*op),
                        start,
                        len,
                    ),
                    dst_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::Simd128(op, ops) => {
                let mut vals = Vec::with_capacity(ops.len());
                for o in ops {
                    vals.push(self.lower_operand(o)?.0);
                }
                let (start, len) = self.func.push_extra(&vals);
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::Simd128, AliasDomain::NONE, op.to_payload(), start, len),
                    dst_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::SimdWide { bits, op, args } if op.is_bitmask() && args.len() == 1 => {
                let (src_addr, src_alias) = self.operand_address(&args[0])?;
                let (start, len) = self.func.push_extra(&[src_addr.0]);
                Ok(self.func.append_inst(
                    self.bb,
                    InstRec::new(
                        Opcode::SimdWide,
                        src_alias,
                        crate::ir::encode_simd_wide(*bits == 512, *op),
                        start,
                        len,
                    ),
                    dst_ty,
                    ValueFact::Unknown,
                ))
            }
            Rvalue::SimdWide { bits, .. } => Err(BuildError::new(format!(
                "non-bitmask SimdWide({bits}) requires addressable destination"
            ))),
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
                        if self
                            .func
                            .types
                            .size_align(c.ty)
                            .is_some_and(|sa| sa.size > 8)
                        {
                            // Never truncate 128-bit (`u128`/`i128`) scalars into 64-bit `ValueFact::Const`!
                            (ConstData::Scalar(*bits), ValueFact::Unknown)
                        } else if let Some((w, signed)) = self.func.scalar_int_info(c.ty)
                            && w < 64
                        {
                            let norm = crate::eval::mask_or_sext(*bits as u64, w, signed);
                            (ConstData::Scalar(u128::from(norm)), ValueFact::Const(norm))
                        } else {
                            (ConstData::Scalar(*bits), ValueFact::Const(*bits as u64))
                        }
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
                
                .intern_shape(TypeShape::PlaceAddress { pointee: ty });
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
        let (addr, _, alias) = self.place_address_with_meta(place)?;
        Ok((addr, alias))
    }

    fn place_address_with_meta(
        &mut self,
        place: Place,
    ) -> Result<(ValueId, Option<ValueId>, AliasDomain), BuildError> {
        let proj = self.body.projection(place.projection);
        let mut cur_ty = self.body.locals[place.local.index()].ty;
        let (mut addr, mut meta, mut alias, start_idx) =
            if let Some(slot) = self.local_slots[place.local.index()] {
                let alias = self.func.slots[slot.index()].alias;
                let addr_ty = self
                    .func
                    .types
                    
                    .intern_shape(TypeShape::PlaceAddress { pointee: cur_ty });
                let a = self.func.append_inst(
                    self.bb,
                    InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
                    addr_ty,
                    ValueFact::NonNull,
                );
                (a, None, alias, 0usize)
            } else if matches!(proj.first(), Some(ProjectionElem::Deref)) {
                let ptr = self.read_local_value(place.local)?;
                let alias = self.func.inst(ptr).alias;
                let dom = if alias.is_none() {
                    AliasDomain::SHARED_UNKNOWN
                } else {
                    alias
                };
                let is_wide = self
                    .func
                    .types
                    .size_align(cur_ty)
                    .is_some_and(|sa| sa.size > 8);
                let pointee = match self.func.types.shape(cur_ty) {
                    TypeShape::Reference { pointee, .. }
                    | TypeShape::RawPointer { pointee, .. }
                    | TypeShape::PlaceAddress { pointee } => *pointee,
                    _ => cur_ty,
                };
                let (thin_ptr, m) = if is_wide {
                    let p_ty = self
                        .func
                        .types
                        
                        .intern_shape(TypeShape::PlaceAddress { pointee });
                    let tp = self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::SlicePtr, dom, 0, ptr.0, 0),
                        p_ty,
                        ValueFact::NonNull,
                    );
                    let ml = self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, ptr.0, 0),
                        self.usize_ty,
                        ValueFact::Unknown,
                    );
                    (tp, Some(ml))
                } else {
                    (ptr, None)
                };
                cur_ty = pointee;
                (thin_ptr, m, dom, 1usize)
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
                    let is_wide = self
                        .func
                        .types
                        .size_align(cur_ty)
                        .is_some_and(|sa| sa.size > 8);
                    cur_ty = match self.func.types.shape(cur_ty) {
                        TypeShape::Reference { pointee, .. }
                        | TypeShape::RawPointer { pointee, .. }
                        | TypeShape::PlaceAddress { pointee } => *pointee,
                        _ => cur_ty,
                    };
                    if is_wide {
                        let p_ty = self
                            .func
                            .types
                            
                            .intern_shape(TypeShape::PlaceAddress { pointee: cur_ty });
                        addr = self.func.append_inst(
                            self.bb,
                            InstRec::new(
                                Opcode::SlicePtr,
                                AliasDomain::SHARED_UNKNOWN,
                                0,
                                ptr_val.0,
                                0,
                            ),
                            p_ty,
                            ValueFact::NonNull,
                        );
                        meta = Some(self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, ptr_val.0, 0),
                            self.usize_ty,
                            ValueFact::Unknown,
                        ));
                    } else {
                        addr = ptr_val;
                        meta = None;
                    }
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
                        
                        .intern_shape(TypeShape::PlaceAddress { pointee: *fty });
                    if offset != 0 {
                        addr = self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::FieldAddr, alias, offset as u32, addr.0, 0),
                            addr_ty,
                            ValueFact::NonNull,
                        );
                    }
                    if !self.func.types.semantic().requires_pointer_metadata(*fty) {
                        meta = None;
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
                        
                        .intern_shape(TypeShape::PlaceAddress { pointee: elem_ty });
                    addr = self.func.append_inst(
                        self.bb,
                        InstRec::new(Opcode::IndexAddr, alias, stride, addr.0, idx_val.0),
                        addr_ty,
                        ValueFact::NonNull,
                    );
                    meta = None;
                    cur_ty = elem_ty;
                }
                ProjectionElem::ConstantIndex {
                    offset, from_end, ..
                } => {
                    let elem_ty = match self.func.types.shape(cur_ty) {
                        TypeShape::Array { element, .. } | TypeShape::Slice { element } => *element,
                        _ => self.usize_ty,
                    };
                    let stride = self.func.types.size_align(elem_ty).map_or(8, |sa| sa.size);
                    if *from_end {
                        if let TypeShape::Array { length, .. } = self.func.types.shape(cur_ty) {
                            let idx = length.saturating_sub(*offset);
                            let byte_off = (idx * stride) as u32;
                            if byte_off != 0 {
                                let addr_ty = self
                                    .func
                                    .types
                                    
                                    .intern_shape(TypeShape::PlaceAddress { pointee: elem_ty });
                                addr = self.func.append_inst(
                                    self.bb,
                                    InstRec::new(Opcode::FieldAddr, alias, byte_off, addr.0, 0),
                                    addr_ty,
                                    ValueFact::NonNull,
                                );
                            }
                        } else {
                            let slen = meta.unwrap_or_else(|| {
                                let cid = self.func.add_const(ConstData::Scalar(0));
                                self.func.append_inst(
                                    self.bb,
                                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                                    self.usize_ty,
                                    ValueFact::Const(0),
                                )
                            });
                            let ocid = self.func.add_const(ConstData::Scalar(u128::from(*offset)));
                            let oc = self.func.append_inst(
                                self.bb,
                                InstRec::new(Opcode::Const, AliasDomain::NONE, ocid.0, 0, 0),
                                self.usize_ty,
                                ValueFact::Const(*offset),
                            );
                            let idx_val = self.emit_binop(BinaryOp::Sub, slen, oc, self.usize_ty);
                            let addr_ty = self
                                .func
                                .types
                                
                                .intern_shape(TypeShape::PlaceAddress { pointee: elem_ty });
                            addr = self.func.append_inst(
                                self.bb,
                                InstRec::new(
                                    Opcode::IndexAddr,
                                    alias,
                                    stride as u32,
                                    addr.0,
                                    idx_val.0,
                                ),
                                addr_ty,
                                ValueFact::NonNull,
                            );
                        }
                    } else {
                        let byte_off = (*offset * stride) as u32;
                        if byte_off != 0 {
                            let addr_ty = self
                                .func
                                .types
                                
                                .intern_shape(TypeShape::PlaceAddress { pointee: elem_ty });
                            addr = self.func.append_inst(
                                self.bb,
                                InstRec::new(Opcode::FieldAddr, alias, byte_off, addr.0, 0),
                                addr_ty,
                                ValueFact::NonNull,
                            );
                        }
                    }
                    meta = None;
                    cur_ty = elem_ty;
                }
                ProjectionElem::Subslice {
                    from,
                    to,
                    from_end,
                    result_ty,
                } => {
                    let elem_ty = match self.func.types.shape(cur_ty) {
                        TypeShape::Array { element, .. } | TypeShape::Slice { element } => *element,
                        _ => self.usize_ty,
                    };
                    let stride = self.func.types.size_align(elem_ty).map_or(8, |sa| sa.size);
                    let byte_off = (*from * stride) as u32;
                    if byte_off != 0 {
                        let addr_ty = self.func.types.intern_shape(TypeShape::PlaceAddress {
                            pointee: *result_ty,
                        });
                        addr = self.func.append_inst(
                            self.bb,
                            InstRec::new(Opcode::FieldAddr, alias, byte_off, addr.0, 0),
                            addr_ty,
                            ValueFact::NonNull,
                        );
                    }
                    if self.func.types.semantic().requires_pointer_metadata(*result_ty) {
                        let new_len = if *from_end {
                            let arr_len = if let TypeShape::Array { length, .. } =
                                self.func.types.shape(cur_ty)
                            {
                                Some(*length)
                            } else {
                                None
                            };
                            let orig_len = if let Some(length) = arr_len {
                                let cid = self.func.add_const(ConstData::Scalar(u128::from(length)));
                                self.func.append_inst(
                                    self.bb,
                                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                                    self.usize_ty,
                                    ValueFact::Const(length),
                                )
                            } else {
                                meta.unwrap_or_else(|| {
                                    let cid = self.func.add_const(ConstData::Scalar(0));
                                    self.func.append_inst(
                                        self.bb,
                                        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                                        self.usize_ty,
                                        ValueFact::Const(0),
                                    )
                                })
                            };
                            let trim = from.saturating_add(*to);
                            if trim == 0 {
                                orig_len
                            } else {
                                let tcid = self.func.add_const(ConstData::Scalar(u128::from(trim)));
                                let tc = self.func.append_inst(
                                    self.bb,
                                    InstRec::new(Opcode::Const, AliasDomain::NONE, tcid.0, 0, 0),
                                    self.usize_ty,
                                    ValueFact::Const(trim),
                                );
                                self.emit_binop(BinaryOp::Sub, orig_len, tc, self.usize_ty)
                            }
                        } else {
                            let fixed = to.saturating_sub(*from);
                            let cid = self.func.add_const(ConstData::Scalar(u128::from(fixed)));
                            self.func.append_inst(
                                self.bb,
                                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                                self.usize_ty,
                                ValueFact::Const(fixed),
                            )
                        };
                        meta = Some(new_len);
                    } else {
                        meta = None;
                    }
                    cur_ty = *result_ty;
                }
            }
        }
        Ok((addr, meta, alias))
    }

    fn try_emit_uniform_splat_stores(
        &mut self,
        ops: &[Operand],
        elem_ty: TyId,
        stride: u64,
        dst_addr: ValueId,
        dst_alias: AliasDomain,
    ) -> Result<bool, BuildError> {
        let total_bytes = (ops.len() as u64).saturating_mul(stride);
        if ops.len() < 2
            || !matches!(stride, 1 | 2 | 4)
            || total_bytes < 8
            || total_bytes > 64
            || !total_bytes.is_multiple_of(8)
            || !matches!(
                self.func.types.shape(elem_ty),
                TypeShape::Int { .. } | TypeShape::Bool
            )
        {
            return Ok(false);
        }
        let first = &ops[0];
        if !ops[1..].iter().all(|o| o == first) {
            return Ok(false);
        }
        let elem_val = self.lower_operand(first)?;
        self.emit_word_splat_stores(elem_val, stride, total_bytes, dst_addr, dst_alias);
        Ok(true)
    }

    /// Broadcast a 1/2/4-byte integer element into a 64-bit word via a single multiply
    /// (`(elem & mask) * 0x0101_0101_0101_0101`) and emit `total_bytes / 8` aligned 8-byte stores.
    /// Replaces 16/32-byte scalar store storms in `_mm_set1_epi8` / `_mm256_set1_epi8` and
    /// eliminates x86-64 Store-to-Load Forwarding stalls.
    fn emit_word_splat_stores(
        &mut self,
        elem_val: ValueId,
        stride: u64,
        total_bytes: u64,
        dst_addr: ValueId,
        dst_alias: AliasDomain,
    ) {
        let u64_ty = self.func.types.intern(
            TypeShape::Int {
                width: kfrc_body::IntegerWidth::W64,
                signed: false,
            },
            Some(kfrc_body::SizeAlign { size: 8, align: 8 }),
        );
        let widened = self.func.append_inst(
            self.bb,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                elem_val.0,
                0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let (mask_val, mult_val) = match stride {
            1 => (0xffu64, 0x0101_0101_0101_0101u64),
            2 => (0xffffu64, 0x0001_0001_0001_0001u64),
            _ => (0xffff_ffffu64, 0x0000_0001_0000_0001u64),
        };
        let mcid = self.func.add_const(ConstData::Scalar(u128::from(mask_val)));
        let mask_c = self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, mcid.0, 0, 0),
            u64_ty,
            ValueFact::Const(mask_val),
        );
        let masked = self.emit_binop(BinaryOp::BitAnd, widened, mask_c, u64_ty);
        let kcid = self.func.add_const(ConstData::Scalar(u128::from(mult_val)));
        let mult_c = self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, kcid.0, 0, 0),
            u64_ty,
            ValueFact::Const(mult_val),
        );
        let word = self.emit_binop(BinaryOp::Mul, masked, mult_c, u64_ty);
        let mut off = 0u64;
        while off < total_bytes {
            let faddr = self.field_addr(dst_addr, dst_alias, off, u64_ty);
            self.func.append_inst(
                self.bb,
                InstRec::new(Opcode::Store, dst_alias, 0, faddr.0, word.0),
                self.unit_ty,
                ValueFact::Unknown,
            );
            off += 8;
        }
    }

    fn operand_address(&mut self, op: &Operand) -> Result<(ValueId, AliasDomain), BuildError> {
        if let Operand::Copy(p) | Operand::Move(p) = op
            && self.can_place_address(*p)
        {
            return self.place_address(*p);
        }
        let ty = self.operand_ty(op);
        let sa = self
            .func
            .types
            .size_align(ty)
            .unwrap_or(kfrc_body::SizeAlign { size: 32, align: 32 });
        let slot_idx = self.func.slots.len() as u32;
        let alias = AliasDomain::local(slot_idx);
        let slot = self.func.add_slot(StackSlotDecl {
            ty,
            size: sa.size as u32,
            align: sa.align.max(16) as u32,
            alias,
            is_indirect_ret: false,
        });
        let pty = self
            .func
            .types
            
            .intern_shape(TypeShape::PlaceAddress { pointee: ty });
        let addr = self.func.append_inst(
            self.bb,
            InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
            pty,
            ValueFact::NonNull,
        );
        self.store_operand_to_addr(op, addr, ty, alias)?;
        Ok((addr, alias))
    }

    fn field_byte_offset(&self, ty: TyId, variant: Option<u32>, field: u32) -> u64 {
        if let Some(agg) = self.func.types.aggregate(ty) {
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
