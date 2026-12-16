use super::*;
use super::single_block::{SingleBlock, as_word};

/// Guardless Auto-Vectorization Eligibility Proof (Issue #24 P1.4):
/// Identifies counted loops whose memory writes target an unescaped `Unique` domain and
/// whose reads target disjoint `Frozen`/`Unique` domains, proving zero runtime alias checks
/// are required to emit SIMD vector loops.
/// Diagnostic helper (not invoked by the production loop pipeline): counts remaining
/// natural loops eligible for guardless SIMD auto-vectorization.
pub fn count_guardless_vectorizable_loops(func: &Function) -> u32 {
    let (dom, preds) = DomTree::build_with_predecessors(func);
    let mut stats = LoopOptStats::default();
    analyze_guardless_vectorizable_loops(func, &dom, &preds, &mut stats);
    stats.guardless_vectorizable_loops
}

fn analyze_guardless_vectorizable_loops(
    func: &Function,
    dom: &DomTree,
    preds: &[Vec<BlockId>],
    stats: &mut LoopOptStats,
) {
    for &header in &dom.rpo {
        let h_pos = dom.rpo_pos[header.index()];
        let has_back = preds[header.index()]
            .iter()
            .any(|p| dom.rpo_pos[p.index()] != u32::MAX && dom.rpo_pos[p.index()] >= h_pos);
        if !has_back {
            continue;
        }
        let mut loads = Vec::new();
        let mut stores = Vec::new();
        let mut has_call_or_trap = false;
        let mut loop_escape = func.blocks[header.index()].escape_in;

        for (bi, b) in func.blocks.iter().enumerate() {
            if b.loop_depth == 0 || !dom.dominates(header, BlockId(bi as u32)) {
                continue;
            }
            loop_escape = loop_escape.merge(b.escape_out);
            for &v in &b.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Load => loads.push(func.memory_access_alias(rec)),
                    Opcode::Store => stores.push(func.memory_access_alias(rec)),
                    Opcode::Call | Opcode::CallIndirect | Opcode::InlineAsm | Opcode::BoundsCheck => {
                        has_call_or_trap = true;
                    }
                    _ => {}
                }
            }
        }

        if has_call_or_trap || stores.is_empty() {
            continue;
        }
        // Check that every store domain is strictly disjoint from every load domain (guardless!).
        let all_disjoint = stores.iter().all(|&w| {
            loads
                .iter()
                .all(|&r| !write_may_clobber_read(w, r, loop_escape))
        });
        if all_disjoint {
            stats.guardless_vectorizable_loops += 1;
        }
    }
}

/// Wave E4.1: Guardless SSE2 128-bit Loop Auto-Vectorization (`psadbw` byte-sum reductions
/// and guardless `Unique`/`Frozen` contiguous elementwise maps).
///
/// Transforms hot single-block `do-while` loops into a 16-byte/iter `VecBinOp` vector
/// loop with a dedicated `Goto` preheader (so `LoopXmmPlan` automatically pins vector
/// accumulators & splats in `xmm8..=xmm15`!) and falls through to the original scalar tail
/// loop for the remaining `< lanes` elements. Zero runtime alias guards are emitted because
/// Rust's `AliasDomain` (`Unique` vs `Frozen`/`Unique`) proves strict disjointness statically.
pub(super) fn run_guardless_simd_autovec(
    func: &mut Function,
    vectorized_headers: &mut HashSet<BlockId>,
    stats: &mut LoopOptStats,
) {
    if func.blocks.len() > 100 {
        return;
    }
    let u8_ty = func.types.intern_int(kfrc_body::IntegerWidth::W8, false);
    let u64_ty = func.types.intern_int(kfrc_body::IntegerWidth::W64, false);
    let bool_ty = func.types.intern_bool();
    // 16-byte Bank-1 SIMD vector type (`TypeShape::Simd`, u8x16).
    let vec16_ty = func.intern_simd_ty(u8_ty, 16);
    let pair_u64_ty = func.types.intern(
        TypeShape::Tuple(vec![u64_ty, u64_ty]),
        Some(kfrc_body::SizeAlign { size: 16, align: 8 }),
    );

    for _pass in 0..4 {
        let (dom, preds) = DomTree::build_with_predecessors(func);
        let mut vec_any = false;
        for &bb in &dom.rpo {
            if bb == BlockId(0)
                || vectorized_headers.contains(&bb)
                || func.blocks[bb.index()].is_cold
            {
                continue;
            }
            let Some(shape) = SingleBlock::read(func, &dom, &preds, bb) else {
                continue;
            };
            let params = &shape.params;
            if shape.body.len() > 20 || params.len() > 2 || shape.has_simd(func) {
                continue;
            }
            let bb_defs = shape.defs();
            let Some((iv_idx, limit, _)) = shape.induction(func, &bb_defs, 1) else {
                continue;
            };
            let Some(live_out_order) = shape.latch.live_outs(func, &dom, &preds, &bb_defs) else {
                continue;
            };
            let exit_t = shape.latch.exit;
            let pre_init_args = &shape.initial;
            let live_insts = &shape.body;
            let back_args = &shape.carried;
            let iv_param = params[iv_idx];
            let iv_next_v = back_args[iv_idx];

            // Helper: classify address as either direct `iv_param` (pointer-stepping) or
            // `IndexAddr(inv_base, iv_param, stride)` with constant offset 0.
            enum AddrForm {
                PtrStepping,
                Indexed { base: ValueId },
            }
            let match_elem_addr = |addr_v: ValueId, off: u32, expected_stride: u32| -> Option<AddrForm> {
                if off != 0 {
                    return None;
                }
                let p = peel_ptr_copy(func, addr_v);
                if p == iv_param && expected_stride == 1 {
                    return Some(AddrForm::PtrStepping);
                }
                let r = func.inst(p);
                if r.op == Opcode::IndexAddr
                    && r.aux == expected_stride
                    && peel_ptr_copy(func, ValueId(r.b)) == iv_param
                    && !bb_defs.contains(&ValueId(r.a))
                {
                    return Some(AddrForm::Indexed {
                        base: ValueId(r.a),
                    });
                }
                None
            };

            let loads: Vec<ValueId> = live_insts
                .iter()
                .copied()
                .filter(|&v| func.inst(v).op == Opcode::Load)
                .collect();
            let stores: Vec<ValueId> = live_insts
                .iter()
                .copied()
                .filter(|&v| func.inst(v).op == Opcode::Store)
                .collect();

            // =================================================================
            // Pattern 1: Contiguous `u8` Byte-Sum Reduction (`psadbw` + `paddq`)
            // =================================================================
            if stores.is_empty() && loads.len() == 1 && params.len() == 2 {
                let acc_idx = 1 - iv_idx;
                let acc_param = params[acc_idx];
                let acc_next = back_args[acc_idx];
                let ld_v = loads[0];
                let ld_rec = func.inst(ld_v);
                let is_u8_load = func.scalar_int_info(func.ty(ld_v)) == Some((8, false));
                let is_64b_acc = func
                    .scalar_int_info(func.ty(acc_param))
                    .is_some_and(|(b, _)| b == 64);
                let addr_form = match_elem_addr(ValueId(ld_rec.a), ld_rec.aux, 1);

                // Verify `acc_next = Add(acc_param, zext_u8_to_64(ld_v))`!
                let acc_rec = func.inst(peel_ptr_copy(func, acc_next));
                let matches_u8_zext = |cand: ValueId| -> bool {
                    let c = peel_ptr_copy(func, cand);
                    let r = func.inst(c);
                    r.op == Opcode::Cast
                        && kfrc_cfg_ir::ir::decode_cast(r.aux) == kfrc_body::CastKind::IntToInt
                        && peel_ptr_copy(func, ValueId(r.a)) == ld_v
                };
                let is_byte_sum = is_u8_load
                    && is_64b_acc
                    && addr_form.is_some()
                    && acc_rec.op == Opcode::BinOp
                    && matches!(
                        decode_binop(acc_rec.aux),
                        BinaryOp::Add | BinaryOp::AddUnchecked
                    )
                    && ((peel_ptr_copy(func, ValueId(acc_rec.a)) == acc_param
                        && matches_u8_zext(ValueId(acc_rec.b)))
                        || (peel_ptr_copy(func, ValueId(acc_rec.b)) == acc_param
                            && matches_u8_zext(ValueId(acc_rec.a))));

                // Verify exit args / live-outs ONLY depend on `acc_next`, `iv_next`, or loop-invariants!
                let exit_args_orig = func.edge_arg_slice(exit_t.args);
                let exit_ok = exit_args_orig
                    .iter()
                    .chain(live_out_order.iter())
                    .all(|&v| !bb_defs.contains(&v) || v == acc_next || v == iv_next_v);

                if is_byte_sum && exit_ok {
                    let addr_form = addr_form.unwrap();
                    let load_alias = func.memory_access_alias(ld_rec);
                    let iv_ty = func.ty(iv_param);
                    let acc_ty = func.ty(acc_param);

                    let exit_t = shape.latch.lift(func, &live_out_order);

                    // Build `vec_pre_bb` (dedicated `Goto` preheader so `LoopXmmPlan` pins `v_acc` + `zero_v`!),
                    // `vec_bb` (16B `LoadXmm128` + `PsadBw` + `Add64`), and `vec_exit_bb`.
                    let vec_pre_bb = func.new_block();
                    let vec_bb = func.new_block();
                    let vec_exit_bb = func.new_block();
                    let outer_depth = func.blocks[bb.index()].loop_depth.saturating_sub(1);
                    func.blocks[vec_pre_bb.index()].loop_depth = outer_depth;
                    func.blocks[vec_bb.index()].loop_depth = func.blocks[bb.index()].loop_depth;
                    func.blocks[vec_exit_bb.index()].loop_depth = outer_depth;

                    let iv0 = pre_init_args[iv_idx];
                    let acc0 = pre_init_args[acc_idx];

                    // `vec_pre_bb`: build `zero_v = Const(VecZero)` and jump to `vec_bb(iv0, zero_v)`.
                    let zcid = func.add_const(ConstData::VecZero);
                    let zero_v = func.emit(
                        vec_pre_bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, zcid.0, 0, 0),
                        vec16_ty,
                    );
                    let vpre_args = func.push_edge_args(&[iv0, zero_v]);
                    func.blocks[vec_pre_bb.index()].term = Terminator::Goto(JumpTarget {
                        block: vec_bb,
                        args: vpre_args,
                    });

                    // `vec_bb(v_iv, v_acc)`:
                    let v_iv = func.add_block_param(vec_bb, iv_ty);
                    let v_acc = func.add_block_param(vec_bb, vec16_ty);
                    let load_ptr = match addr_form {
                        AddrForm::PtrStepping => v_iv,
                        AddrForm::Indexed { base } => func.emit(
                            vec_bb,
                            InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, 1, base.0, v_iv.0),
                            func.ty(ValueId(ld_rec.a)),
                        ),
                    };
                    let chunk = func.emit_load(vec_bb, load_alias, load_ptr, 0, vec16_ty);
                    let psad = func.emit(
                        vec_bb,
                        InstRec::new(Opcode::VecBinOp, AliasDomain::NONE, kfrc_cfg_ir::ir::encode_simd_op(kfrc_body::Simd128Op::PsadBw), chunk.0, zero_v.0),
                        vec16_ty,
                    );
                    let v_acc_next = func.emit(
                        vec_bb,
                        InstRec::new(Opcode::VecBinOp, AliasDomain::NONE, kfrc_cfg_ir::ir::encode_simd_op(kfrc_body::Simd128Op::Add64), v_acc.0, psad.0),
                        vec16_ty,
                    );
                    let v_iv_next = match addr_form {
                        AddrForm::PtrStepping => func.emit(
                            vec_bb,
                            InstRec::new(Opcode::FieldAddr, AliasDomain::NONE, 16, v_iv.0, 0),
                            iv_ty,
                        ),
                        AddrForm::Indexed { .. } => {
                            let c16v = func.emit_scalar(vec_bb, 16, iv_ty);
                            func.emit_binop(vec_bb, BinaryOp::Add, v_iv, c16v, iv_ty)
                        }
                    };
                    let lim_u64_v = as_word(func, vec_bb, limit, u64_ty);
                    let iv_next_u64_v = as_word(func, vec_bb, v_iv_next, u64_ty);
                    let rem_v = func.emit_binop(vec_bb, BinaryOp::Sub, lim_u64_v, iv_next_u64_v, u64_ty);
                    let c16_cmp = func.emit_scalar(vec_bb, 16, u64_ty);
                    let again16 = func.emit_binop(vec_bb, BinaryOp::Ge, rem_v, c16_cmp, bool_ty);
                    let vback_args = func.push_edge_args(&[v_iv_next, v_acc_next]);
                    let vexit_args = func.push_edge_args(&[v_iv_next, v_acc_next]);
                    func.blocks[vec_bb.index()].term = Terminator::Branch {
                        cond: again16,
                        then_target: JumpTarget {
                            block: vec_bb,
                            args: vback_args,
                        },
                        else_target: JumpTarget {
                            block: vec_exit_bb,
                            args: vexit_args,
                        },
                    };

                    // `vec_exit_bb(fin_iv, fin_vacc)`: horizontal sum + tail check.
                    let fin_iv = func.add_block_param(vec_exit_bb, iv_ty);
                    let fin_vacc = func.add_block_param(vec_exit_bb, vec16_ty);
                    let fin_pair = func.emit_cast(
                        vec_exit_bb,
                        kfrc_body::CastKind::Transmute,
                        fin_vacc,
                        pair_u64_ty,
                    );
                    let lo64 = func.emit(
                        vec_exit_bb,
                        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, fin_pair.0, 0),
                        acc_ty,
                    );
                    let hi64 = func.emit(
                        vec_exit_bb,
                        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, fin_pair.0, 0),
                        acc_ty,
                    );
                    let hsum = func.emit_binop(vec_exit_bb, BinaryOp::Add, lo64, hi64, acc_ty);
                    let acc_after = func.emit_binop(vec_exit_bb, BinaryOp::Add, acc0, hsum, acc_ty);
                    let fin_iv_u64 = as_word(func, vec_exit_bb, fin_iv, u64_ty);
                    let lim_u64_ex = as_word(func, vec_exit_bb, limit, u64_ty);
                    let need_tail =
                        func.emit_binop(vec_exit_bb, BinaryOp::Lt, fin_iv_u64, lim_u64_ex, bool_ty);
                    let mut tail_in = vec![ValueId::NONE; 2];
                    tail_in[iv_idx] = fin_iv;
                    tail_in[acc_idx] = acc_after;
                    let tail_args = func.push_edge_args(&tail_in);
                    let exit_args_now = func.edge_arg_slice(exit_t.args).to_vec();
                    let vec_exit_mapped = if exit_args_now.is_empty() {
                        RangeU32::EMPTY
                    } else {
                        let mapped: Vec<ValueId> = exit_args_now
                            .iter()
                            .map(|&a| {
                                if a == acc_next {
                                    acc_after
                                } else if a == iv_next_v {
                                    fin_iv
                                } else {
                                    a
                                }
                            })
                            .collect();
                        func.push_edge_args(&mapped)
                    };
                    func.blocks[vec_exit_bb.index()].term = Terminator::Branch {
                        cond: need_tail,
                        then_target: JumpTarget {
                            block: bb,
                            args: tail_args,
                        },
                        else_target: JumpTarget {
                            block: exit_t.block,
                            args: vec_exit_mapped,
                        },
                    };

                    let guard = shape.guard(func, iv_idx, limit, 16, u64_ty, bool_ty);
                    shape.connect(func, guard, vec_pre_bb);

                    vectorized_headers.insert(bb);
                    vectorized_headers.insert(vec_bb);
                    stats.loops_vectorized += 1;
                    stats.guardless_vectorizable_loops += 1;
                    vec_any = true;
                    break;
                }
            }

            // =================================================================
            // Pattern 2: Guardless Contiguous Elementwise Map
            // `dst[i] = src[i] op k` OR `dst[i] = a[i] op b[i]` (`u8`/`u32`/`u64`)
            // =================================================================
            if stores.len() == 1
                && (loads.len() == 1 || loads.len() == 2)
                && params.len() == 1
                && live_out_order.is_empty()
                && func.edge_arg_slice(exit_t.args).is_empty()
            {
                let st_v = stores[0];
                let st_rec = func.inst(st_v);
                let dst_alias = func.memory_access_alias(st_rec);
                let loop_escape = func.blocks[bb.index()].escape_in.merge(func.blocks[bb.index()].escape_out);
                let elem_ty = func.ty(ValueId(st_rec.b));
                let elem_bytes = kfrc_cfg_ir::summary::mem_access_bytes(func, elem_ty);
                // L1: Only integer elements may be autovectorized with integer SIMD ops (exclude Float!).
                if func.scalar_int_info(elem_ty).is_none() || !matches!(elem_bytes, 1 | 4 | 8) {
                    continue;
                }
                // Guardless Alias Proof: `dst_alias` must be strictly disjoint from EVERY load domain!
                let all_disjoint = loads.iter().all(|&lv| {
                    let lr = func.inst(lv);
                    !write_may_clobber_read(dst_alias, func.memory_access_alias(lr), loop_escape)
                        && func.scalar_int_info(func.ty(lv)).is_some()
                        && kfrc_cfg_ir::summary::mem_access_bytes(func, func.ty(lv)) == elem_bytes
                });
                if !all_disjoint {
                    continue;
                }
                let Some(AddrForm::Indexed { base: dst_base }) =
                    match_elem_addr(ValueId(st_rec.a), st_rec.aux, elem_bytes)
                else {
                    continue;
                };
                let val_v = peel_ptr_copy(func, ValueId(st_rec.b));
                let vrec = func.inst(val_v);
                if vrec.op != Opcode::BinOp {
                    continue;
                }
                let bop = decode_binop(vrec.aux);
                let simd_op = match (bop, elem_bytes) {
                    (BinaryOp::Add | BinaryOp::AddUnchecked, 1) => kfrc_body::Simd128Op::Add8,
                    (BinaryOp::Add | BinaryOp::AddUnchecked, 4) => kfrc_body::Simd128Op::Add32,
                    (BinaryOp::Add | BinaryOp::AddUnchecked, 8) => kfrc_body::Simd128Op::Add64,
                    (BinaryOp::Sub | BinaryOp::SubUnchecked, 1) => kfrc_body::Simd128Op::Sub8,
                    (BinaryOp::Sub | BinaryOp::SubUnchecked, 4) => kfrc_body::Simd128Op::Sub32,
                    (BinaryOp::Sub | BinaryOp::SubUnchecked, 8) => kfrc_body::Simd128Op::Sub64,
                    (BinaryOp::BitXor, _) => kfrc_body::Simd128Op::BitXor,
                    (BinaryOp::BitAnd, _) => kfrc_body::Simd128Op::BitAnd,
                    (BinaryOp::BitOr | BinaryOp::BitOrDisjoint, _) => kfrc_body::Simd128Op::BitOr,
                    _ => continue,
                };
                let splat_op = match elem_bytes {
                    1 => kfrc_body::Simd128Op::Splat8,
                    4 => kfrc_body::Simd128Op::Splat32,
                    _ => kfrc_body::Simd128Op::Splat64,
                };
                let lhs_op = peel_ptr_copy(func, ValueId(vrec.a));
                let rhs_op = peel_ptr_copy(func, ValueId(vrec.b));

                enum MapOperand {
                    Load { base: ValueId, alias: AliasDomain, ptr_ty: kfrc_body::TyId },
                    InvScalar(ValueId),
                }
                let classify_op = |op_v: ValueId| -> Option<MapOperand> {
                    if !bb_defs.contains(&op_v) {
                        return Some(MapOperand::InvScalar(op_v));
                    }
                    if loads.contains(&op_v) {
                        let lr = func.inst(op_v);
                        if let Some(AddrForm::Indexed { base }) =
                            match_elem_addr(ValueId(lr.a), lr.aux, elem_bytes)
                        {
                            return Some(MapOperand::Load {
                                base,
                                alias: func.memory_access_alias(lr),
                                ptr_ty: func.ty(ValueId(lr.a)),
                            });
                        }
                    }
                    None
                };
                let (Some(op_a), Some(op_b)) = (classify_op(lhs_op), classify_op(rhs_op)) else {
                    continue;
                };
                let lanes = (16 / elem_bytes) as u64;
                let iv_ty = func.ty(iv_param);
                let dst_ptr_ty = func.ty(ValueId(st_rec.a));
                let iv0 = pre_init_args[0];

                let vec_pre_bb = func.new_block();
                let vec_bb = func.new_block();
                let vec_exit_bb = func.new_block();
                let outer_depth = func.blocks[bb.index()].loop_depth.saturating_sub(1);
                func.blocks[vec_pre_bb.index()].loop_depth = outer_depth;
                func.blocks[vec_bb.index()].loop_depth = func.blocks[bb.index()].loop_depth;
                func.blocks[vec_exit_bb.index()].loop_depth = outer_depth;

                let splat_a = match op_a {
                    MapOperand::InvScalar(sv) => Some(func.emit(
                        vec_pre_bb,
                        InstRec::new(Opcode::VecUnary, AliasDomain::NONE, kfrc_cfg_ir::ir::encode_simd_op(splat_op), sv.0, 0),
                        vec16_ty,
                    )),
                    _ => None,
                };
                let splat_b = match op_b {
                    MapOperand::InvScalar(sv) => Some(func.emit(
                        vec_pre_bb,
                        InstRec::new(Opcode::VecUnary, AliasDomain::NONE, kfrc_cfg_ir::ir::encode_simd_op(splat_op), sv.0, 0),
                        vec16_ty,
                    )),
                    _ => None,
                };
                let vpre_args = func.push_edge_args(&[iv0]);
                func.blocks[vec_pre_bb.index()].term = Terminator::Goto(JumpTarget {
                    block: vec_bb,
                    args: vpre_args,
                });

                let v_iv = func.add_block_param(vec_bb, iv_ty);
                let va = match op_a {
                    MapOperand::Load { base, alias, ptr_ty } => {
                        let p = func.emit(
                            vec_bb,
                            InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, elem_bytes, base.0, v_iv.0),
                            ptr_ty,
                        );
                        func.emit_load(vec_bb, alias, p, 0, vec16_ty)
                    }
                    MapOperand::InvScalar(_) => splat_a.unwrap(),
                };
                let vb = match op_b {
                    MapOperand::Load { base, alias, ptr_ty } => {
                        let p = func.emit(
                            vec_bb,
                            InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, elem_bytes, base.0, v_iv.0),
                            ptr_ty,
                        );
                        func.emit_load(vec_bb, alias, p, 0, vec16_ty)
                    }
                    MapOperand::InvScalar(_) => splat_b.unwrap(),
                };
                let vres = func.emit(
                    vec_bb,
                    InstRec::new(Opcode::VecBinOp, AliasDomain::NONE, kfrc_cfg_ir::ir::encode_simd_op(simd_op), va.0, vb.0),
                    vec16_ty,
                );
                let dst_p = func.emit(
                    vec_bb,
                    InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, elem_bytes, dst_base.0, v_iv.0),
                    dst_ptr_ty,
                );
                let unit_ty = func.types.intern_unit();
                func.emit_store(vec_bb, dst_alias, dst_p, 0, vres, unit_ty);
                let cl_iv = func.emit_scalar(vec_bb, u128::from(lanes), iv_ty);
                let v_iv_next = func.emit_binop(vec_bb, BinaryOp::Add, v_iv, cl_iv, iv_ty);
                let lim_u64_v = as_word(func, vec_bb, limit, u64_ty);
                let iv_next_u64_v = as_word(func, vec_bb, v_iv_next, u64_ty);
                let rem_v = func.emit_binop(vec_bb, BinaryOp::Sub, lim_u64_v, iv_next_u64_v, u64_ty);
                let cl_cmp = func.emit_scalar(vec_bb, u128::from(lanes), u64_ty);
                let again_v = func.emit_binop(vec_bb, BinaryOp::Ge, rem_v, cl_cmp, bool_ty);
                let vback_args = func.push_edge_args(&[v_iv_next]);
                let vexit_args = func.push_edge_args(&[v_iv_next]);
                func.blocks[vec_bb.index()].term = Terminator::Branch {
                    cond: again_v,
                    then_target: JumpTarget {
                        block: vec_bb,
                        args: vback_args,
                    },
                    else_target: JumpTarget {
                        block: vec_exit_bb,
                        args: vexit_args,
                    },
                };

                let fin_iv = func.add_block_param(vec_exit_bb, iv_ty);
                let fin_iv_u64 = as_word(func, vec_exit_bb, fin_iv, u64_ty);
                let lim_u64_ex = as_word(func, vec_exit_bb, limit, u64_ty);
                let need_tail =
                    func.emit_binop(vec_exit_bb, BinaryOp::Lt, fin_iv_u64, lim_u64_ex, bool_ty);
                let tail_args = func.push_edge_args(&[fin_iv]);
                func.blocks[vec_exit_bb.index()].term = Terminator::Branch {
                    cond: need_tail,
                    then_target: JumpTarget {
                        block: bb,
                        args: tail_args,
                    },
                    else_target: exit_t,
                };

                let guard = shape.guard(func, iv_idx, limit, lanes, u64_ty, bool_ty);
                shape.connect(func, guard, vec_pre_bb);

                vectorized_headers.insert(bb);
                vectorized_headers.insert(vec_bb);
                stats.loops_vectorized += 1;
                stats.guardless_vectorizable_loops += 1;
                vec_any = true;
                break;
            }
        }
        if !vec_any {
            break;
        }
    }
}

