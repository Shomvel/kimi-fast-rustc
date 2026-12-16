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
    Rvalue, StatementKind, TagEncoding, Terminator as BodyTerm, TyId, TypeOracle,
    TypeShape, UnaryOp,
};

use crate::alias::AliasDomain;
use crate::ir::{
    BlockId, CalleeDecl, CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32,
    SlotId, StackSlotDecl, Terminator, TrapKind, ValueFact, ValueId, encode_binop, encode_cast,
    encode_unop, inst_flags,
};


mod place;
mod rvalue;
mod slots;
mod stmt;

use slots::{can_be_pure_ssa, classify_slot_locals, compute_body_idom, compute_body_rpo, compute_ssa_live_in};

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
    let orig_abi = &body.abi;
    let norm_abi = normalize_abi(orig_abi);
    let has_sret = orig_abi.ret == PassMode::Indirect;
    let mut func = Function::new(
        body.symbol.clone(),
        norm_abi,
        return_ty,
        body.types.clone(),
    );
    func.data_objects = body.data_objects.clone();
    func.weak_extern_symbols
        .clone_from(&body.weak_extern_symbols);
    func.container_elem_info = body.container_elem_info;

    let usize_ty = func.types.intern_shape(TypeShape::Int {
        width: kfrc_body::IntegerWidth::Pointer,
        signed: false,
    });
    let unit_ty = func.types.intern_shape(TypeShape::Unit);

    // 1. Classify locals: only locals whose address is taken, dynamically indexed,
    //    indirect ABI, or compound aggregates that don't fit 1-2 word SSA need a StackSlot.
    let statements = slots::enum_constructors(body);
    let needs_slot = classify_slot_locals(body, &statements);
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
    let mut field_unique_domains: HashMap<(u32, u32), AliasDomain> = HashMap::default();
    let mut field_frozen_domains: HashMap<(u32, u32, u32), AliasDomain> = HashMap::default();
    let enable_protectors = !crate::PassEnv::get().is_disabled("entry_protector_domains");
    let mut initial_ssa_env: Vec<Option<ValueId>> = vec![None; body.locals.len()];

    let sret_param = if has_sret {
        let sret_ty = func.types.intern_shape(TypeShape::PlaceAddress {
            pointee: return_ty,
        });
        func.return_ty = sret_ty;
        let alias = AliasDomain::unique(unique_counter);
        if enable_protectors && unique_counter < 64 {
            func.protected_unique_mask |= 1u64 << unique_counter;
        }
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
        let (param_ty, alias, fact, deref_bytes) =
            if matches!(orig_mode, PassMode::Indirect | PassMode::IndirectOnStack) {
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
        if enable_protectors {
            if let Some(uid) = alias.unique_index() {
                func.protected_unique_mask |= 1u64 << uid;
            } else if alias.is_frozen_or_const() && alias != AliasDomain::READONLY_CONST {
                let fid = alias.0 - 128;
                if fid < 64 {
                    func.protected_frozen_mask |= 1u64 << fid;
                }
            }
        }
        let val = func.alloc_inst(rec, param_ty, fact);
        func.param_values.push(val);
        func.param_tys.push(param_ty);
        func.deref_args.push(deref_bytes);
        if local_slots[local_idx].is_none()
            && !matches!(orig_mode, PassMode::Indirect | PassMode::IndirectOnStack)
        {
            initial_ssa_env[local_idx] = Some(val);
        }
    }

    // 3. Compute MIR block RPO, dominator tree, and live-in sets for SSA locals.
    let mir_rpo = compute_body_rpo(body);
    func.blocks.reserve(mir_rpo.len());
    func.inst_table.reserve(body.statements.len() + mir_rpo.len());
    let mut mir_to_cfg: Vec<Option<BlockId>> = vec![None; body.blocks.len()];
    for &mbb in &mir_rpo {
        let cbb = func.new_block();
        func.blocks[cbb.index()].cold_path_hint = body.block(mbb).cold_path_hint;
        mir_to_cfg[mbb.index()] = Some(cbb);
    }

    let mir_preds = body.predecessors();
    let mir_idom = compute_body_idom(body, &mir_rpo, &mir_preds);
    let (live_in, live_words) = compute_ssa_live_in(body, &statements, &needs_slot, &mir_rpo);

    // Join blocks (in-degree >= 2) get block params for each live-in SSA local.
    let mut block_param_locals: Vec<Vec<LocalId>> = vec![Vec::new(); func.blocks.len()];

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
                    func.add_block_param(cbb, ty);
                    block_param_locals[cbb.index()].push(local);
                }
            }
        }
    }

    // Store initial slot arguments (and load Indirect/IndirectOnStack pure-SSA vector args) in entry block (bb0).
    let entry_bb = mir_to_cfg[0].unwrap();
    for arg_i in 0..body.arg_count {
        let local_idx = arg_i + 1;
        let orig_mode = orig_abi.args.get(arg_i).copied().unwrap_or(PassMode::Direct);
        if orig_mode == PassMode::Ignore {
            continue;
        }
        let pval = func.param_values[arg_i + usize::from(has_sret)];
        if let Some(slot) = local_slots[local_idx] {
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
            if matches!(orig_mode, PassMode::Indirect | PassMode::IndirectOnStack) {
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
        } else if matches!(orig_mode, PassMode::Indirect | PassMode::IndirectOnStack) {
            // Pure-SSA `TypeShape::Simd` passed by hidden pointer (`Indirect` / `IndirectOnStack`):
            // load directly into a Bank-1 SSA value without an intermediate stack slot!
            let arg_ty = body.locals[local_idx].ty;
            let src_alias = func.ptr_access_alias(pval);
            let loaded = func.append_inst(
                entry_bb,
                InstRec::new(Opcode::Load, src_alias, 0, pval.0, 0),
                arg_ty,
                ValueFact::Unknown,
            );
            initial_ssa_env[local_idx] = Some(loaded);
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
    let mut expectations = HashMap::default();
    let mut pending_terms: Vec<PendingTerm> = Vec::with_capacity(mir_rpo.len());

    for &mbb in &mir_rpo {
        let cbb = mir_to_cfg[mbb.index()].unwrap();
        // Always inherit SSA environment strictly from the immediate dominator (`mir_idom`),
        // guaranteeing every inherited value dominates `cbb`!
        let mut env = if mbb.index() == 0 {
            std::mem::take(&mut initial_ssa_env)
        } else if let Some(idom_mbb) = mir_idom[mbb.index()]
            && let Some(idom_cbb) = mir_to_cfg[idom_mbb.index()]
            && let Some(dom_env) = &exit_envs[idom_cbb.index()]
        {
            dom_env.clone()
        } else {
            vec![None; body.locals.len()]
        };
        // Override with this block's own BlockParams (for join blocks / loop headers).
        for (&local, &pval) in block_param_locals[cbb.index()]
            .iter()
            .zip(&func.blocks[cbb.index()].params)
        {
            env[local.index()] = Some(pval);
        }

        let mut ctx = BlockLowerCtx {
            body,
            func: &mut func,
            bb: cbb,
            src_bb: mbb,
            local_slots: &local_slots,
            env: &mut env,
            unique_counter: &mut unique_counter,
            frozen_counter: &mut frozen_counter,
            expectations: &mut expectations,
            field_unique_domains: &mut field_unique_domains,
            field_frozen_domains: &mut field_frozen_domains,
            usize_ty,
            unit_ty,
        };

        let range = &body.block(mbb).statements;
        for stmt in &statements[range.start as usize..range.end as usize] {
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
        // All dominator lookups are complete. Each pending terminator
        // now has exclusive ownership of its source block's environment.
        let mut env = exit_envs[pt.src_cfg.index()].take().expect("lowered source block");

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
                            let dst_alias = func.ptr_access_alias(sret_ptr);
                            func.append_inst(
                                pt.src_cfg,
                                InstRec::new(Opcode::CopyBytes, dst_alias, 1, start, len),
                                unit_ty,
                                ValueFact::Unknown,
                            );
                        }
                    } else {
                        // Pure-SSA `TypeShape::Simd` returned via `sret`: direct vector `Store`!
                        let val = env[0]
                            .unwrap_or_else(|| emit_undef_or_zero(&mut func, pt.src_cfg, return_ty));
                        let dst_alias = func.ptr_access_alias(sret_ptr);
                        func.append_inst(
                            pt.src_cfg,
                            InstRec::new(Opcode::Store, dst_alias, 0, sret_ptr.0, val.0),
                            unit_ty,
                            ValueFact::Unknown,
                        );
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
                        src_bb: pt.mir_block,
                        local_slots: &local_slots,
                        env: &mut env,
                        unique_counter: &mut unique_counter,
                        frozen_counter: &mut frozen_counter,
                        expectations: &mut expectations,
                        field_unique_domains: &mut field_unique_domains,
            field_frozen_domains: &mut field_frozen_domains,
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
                if matches!(disc_int, Some((128, _))) {
                    wide_switch(&mut func, pt.src_cfg, disc_val, usize_ty, targets, |f, dst| {
                        make_target(f, &mut env, pt.src_cfg, dst)
                    })
                } else if targets.cases.len() == 2 && otherwise_is_unreachable {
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
                        src_bb: pt.mir_block,
                        local_slots: &local_slots,
                        env: &mut env,
                        unique_counter: &mut unique_counter,
                        frozen_counter: &mut frozen_counter,
                        expectations: &mut expectations,
                        field_unique_domains: &mut field_unique_domains,
            field_frozen_domains: &mut field_frozen_domains,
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

    apply_branch_expectations(&mut func, &expectations);
    if body.callee_hints.values().any(|hint| hint.cold) {
        let cold: Vec<_> = func
            .callees
            .iter()
            .map(|c| {
                body.callee_hints
                    .get(&c.symbol)
                    .is_some_and(|hint| hint.cold)
            })
            .collect();
        for block in &mut func.blocks {
            block.cold_path_hint |= block.insts.iter().any(|&v| {
                let inst = func.inst_table.get(v);
                !inst.is_dead() && inst.op == Opcode::Call && cold[inst.aux as usize]
            });
        }
    }
    if body.callee_hints.values().any(|hint| hint.noreturn)
        && !crate::PassEnv::get().is_disabled("callee_noreturn")
    {
        let noreturn: Vec<_> = func
            .callees
            .iter()
            .map(|c| {
                body.callee_hints
                    .get(&c.symbol)
                    .is_some_and(|hint| hint.noreturn)
            })
            .collect();
        for bi in 0..func.blocks.len() {
            let cut_pos = func.blocks[bi].insts.iter().position(|&v| {
                let inst = func.inst_table.get(v);
                !inst.is_dead() && inst.op == Opcode::Call && noreturn[inst.aux as usize]
            });
            if let Some(pos) = cut_pos {
                let tail = func.blocks[bi].insts.split_off(pos + 1);
                for dead_v in tail {
                    func.mark_dead(dead_v);
                }
                func.blocks[bi].cold_path_hint = true;
                func.blocks[bi].term = Terminator::Unreachable;
            }
        }
    }
    func.analyze_cfg_and_uses();

    // L20: Reject unsupported scalar float widths (`f16`/`f128`) on live emitted IR values,
    // params, return type, and slots (without rejecting unused MIR temporaries folded away
    // by hardware F16C intrinsics such as `_mm_cvtph_ps`).
    let check_live_float = |ty: TyId| -> Result<(), BuildError> {
        if let TypeShape::Float { bits } = func.types.shape(ty)
            && *bits != 32
            && *bits != 64
        {
            return Err(BuildError::new(format!(
                "unsupported float width f{bits} in `{}`",
                func.symbol
            )));
        }
        Ok(())
    };
    check_live_float(func.return_ty)?;
    for &pv in &func.param_values {
        check_live_float(func.ty(pv))?;
    }
    for slot in &func.slots {
        check_live_float(slot.ty)?;
    }
    for block in &func.blocks {
        for &v in &block.insts {
            if !func.inst(v).is_dead() {
                check_live_float(func.ty(v))?;
            }
        }
    }
    Ok(func)
}

/// CFG switch keys are words. Test the high word first, then only the
/// low keys belonging to that group. Each edge owns its argument range.
fn wide_switch(
    f: &mut Function,
    src: BlockId,
    disc: ValueId,
    word: TyId,
    targets: &kfrc_body::SwitchTargets,
    mut edge: impl FnMut(&mut Function, BodyBlockId) -> JumpTarget,
) -> Terminator {
    if targets.cases.is_empty() {
        return Terminator::Goto(edge(f, targets.otherwise));
    }
    let [lo, hi] = [0, 1].map(|lane| {
        f.append_inst(
            src,
            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, lane, disc.0, 0),
            word,
            ValueFact::Unknown,
        )
    });
    let mut groups = std::collections::BTreeMap::new();
    for &(key, dst) in &targets.cases {
        groups.entry((key >> 64) as u64).or_insert_with(Vec::new)
            .push((key as u64, edge(f, dst)));
    }
    let mut cases = Vec::with_capacity(groups.len());
    for (high, lows) in groups {
        let block = f.new_block();
        f.blocks[block.index()].cold_path_hint = f.blocks[src.index()].cold_path_hint;
        let otherwise = edge(f, targets.otherwise);
        f.set_term(block, Terminator::Switch {
            discriminant: lo,
            cases: lows,
            otherwise,
        });
        cases.push((high, JumpTarget { block, args: RangeU32::EMPTY }));
    }
    Terminator::Switch {
        discriminant: hi,
        cases,
        otherwise: edge(f, targets.otherwise),
    }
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
            pointee,
        } => {
            // Only assign Unique if the pointee is proven Unpin (mirrors rustc's `noalias`
            // rule: `&mut T` where `T: !Unpin` may alias self-referential pointers).
            if func.is_type_guaranteed_unpin(*pointee) {
                let id = *unique_counter;
                *unique_counter += 1;
                AliasDomain::unique(id)
            } else {
                AliasDomain::SHARED_UNKNOWN
            }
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
    func.is_type_guaranteed_freeze(ty)
}

fn is_unsigned_scalar_ty(func: &Function, ty: TyId, depth: u8) -> bool {
    match func.types.shape(ty) {
        TypeShape::Int { signed: false, .. }
        | TypeShape::Bool
        | TypeShape::Char
        | TypeShape::Reference { .. }
        | TypeShape::RawPointer { .. } => true,
        TypeShape::Int { signed: true, .. } | TypeShape::Float { .. } => false,
        _ if depth > 0 => {
            if let Some(layout) = func.types.aggregate(ty)
                && let Some(sa) = func.types.size_align(ty)
            {
                let mut non_zst = layout.fields.iter().filter(|f| {
                    func.types
                        .size_align(f.ty)
                        .is_some_and(|fsa| fsa.size > 0)
                });
                if let (Some(f0), None) = (non_zst.next(), non_zst.next())
                    && f0.offset == 0
                    && func.types.size_align(f0.ty).map(|s| s.size) == Some(sa.size)
                {
                    return is_unsigned_scalar_ty(func, f0.ty, depth - 1);
                }
            }
            false
        }
        _ => false,
    }
}

/// Derive parameter `ValueFact` from producer-certified `RecordedTypes::scalar_valid_range`
/// (`rust-semantics.md` §A2 + L19: signed narrow NonZero/enums emit ONLY `NonNull`, NEVER
/// `UnsignedRange`; `MaybeUninit`/`union` returns `Unknown`).
fn param_fact(func: &Function, ty: TyId) -> ValueFact {
    if matches!(func.types.shape(ty), TypeShape::Float { .. }) || func.types.is_union(ty) {
        return ValueFact::Unknown;
    }
    if let Some(vr) = func.types.scalar_valid_range(ty)
        && vr.bits() <= 64
        && vr.start() <= vr.end()
    {
        if is_unsigned_scalar_ty(func, ty, 4) {
            return ValueFact::UnsignedRange {
                min: vr.start() as u64,
                max: vr.end() as u64,
            };
        }
        // L19: Signed narrow types (e.g. NonZeroI32) sign-extend in 64-bit regs:
        // emit NonNull ONLY when 0 is strictly excluded, NEVER UnsignedRange!
        if vr.start() >= 1 {
            return ValueFact::NonNull;
        }
    }
    match func.types.shape(ty) {
        TypeShape::Reference { .. } => ValueFact::NonNull,
        TypeShape::Bool => ValueFact::UnsignedRange { min: 0, max: 1 },
        TypeShape::Char => ValueFact::UnsignedRange {
            min: 0,
            max: 0x10_FFFF,
        },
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



fn emit_undef_or_zero(func: &mut Function, bb: BlockId, ty: TyId) -> ValueId {
    if func.vec_width_bits(ty).is_some() {
        let c = func.add_const(ConstData::VecZero);
        return func.append_inst(
            bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
            ty,
            ValueFact::Unknown,
        );
    }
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
    expectations: &'a mut HashMap<ValueId, bool>,
    pub(super) body: &'a Body,
    pub(super) func: &'a mut Function,
    pub(super) bb: BlockId,
    pub(super) src_bb: BodyBlockId,
    pub(super) local_slots: &'a [Option<SlotId>],
    pub(super) env: &'a mut [Option<ValueId>],
    pub(super) unique_counter: &'a mut u32,
    pub(super) frozen_counter: &'a mut u32,
    pub(super) field_unique_domains: &'a mut HashMap<(u32, u32), AliasDomain>,
    pub(super) field_frozen_domains: &'a mut HashMap<(u32, u32, u32), AliasDomain>,
    pub(super) usize_ty: TyId,
    pub(super) unit_ty: TyId,
}



impl BlockLowerCtx<'_> {
    fn expect_bool(&mut self, input: ValueId, expected: bool) -> ValueId {
        // Give the hint its own SSA use: two hints on the same input may disagree.
        let value = self.func.append_inst(self.bb,
            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, input.0, 0),
            self.func.ty(input), self.func.fact(input));
        self.expectations.insert(value, expected);
        value
    }
}

fn apply_branch_expectations(func: &mut Function, expectations: &HashMap<ValueId, bool>) {
    if expectations.is_empty() { return; }
    let preds = func.predecessors();
    for bi in 0..func.blocks.len() {
        let Terminator::Branch { cond: mut value, then_target, else_target } = func.blocks[bi].term
            else { continue };
        let mut inverted = false;
        for _ in 0..16 {
            if let Some(&expected) = expectations.get(&value) {
                let rare = if expected ^ inverted { else_target } else { then_target }.block;
                if rare != BlockId(0) && preds[rare.index()].len() == 1 {
                    func.blocks[rare.index()].cold_path_hint = true;
                }
                break;
            }
            let rec = func.inst(value);
            match rec.op {
                Opcode::Copy => value = ValueId(rec.a),
                Opcode::UnaryOp if rec.aux == encode_unop(UnaryOp::Not) => {
                    inverted = !inverted;
                    value = ValueId(rec.a);
                }
                Opcode::BlockParam if preds[rec.a as usize].len() == 1 => {
                    let mut arg = None;
                    let parent = preds[rec.a as usize][0];
                    func.blocks[parent.index()].term.for_each_target(|edge| {
                        if edge.block.0 == rec.a {
                            arg = func.edge_arg_slice(edge.args).get(rec.aux as usize).copied();
                        }
                    });
                    let Some(next) = arg else { break };
                    value = next;
                }
                _ => break,
            }
        }
    }
}
