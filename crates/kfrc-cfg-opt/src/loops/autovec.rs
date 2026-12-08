use super::*;

/// Guardless Auto-Vectorization Eligibility Proof (Issue #24 P1.4):
/// Identifies counted loops whose memory writes target an unescaped `Unique` domain and
/// whose reads target disjoint `Frozen`/`Unique` domains, proving zero runtime alias checks
/// are required to emit SIMD vector loops.
pub(super) fn analyze_guardless_vectorizable_loops(
    func: &Function,
    dom: &DomTree,
    stats: &mut LoopOptStats,
) {
    let preds = func.predecessors();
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
                    Opcode::Load => loads.push(rec.alias),
                    Opcode::Store => stores.push(rec.alias),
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
/// Transforms hot single-block `do-while` loops into a 16-byte/iter `Opcode::Simd128` vector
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
    let u8_ty = func.types.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W8,
            signed: false,
        },
        Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
    );
    let u64_ty = func.types.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W64,
            signed: false,
        },
        Some(kfrc_body::SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = func.types.intern(
        TypeShape::Bool,
        Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
    );
    // 16-byte SIMD vector type (non-`u128` so `legalize_i128` never splits `LoadXmm128`/`StoreXmm128`!).
    let vec16_ty = func.types.intern(
        TypeShape::Array {
            element: u8_ty,
            length: 16,
        },
        Some(kfrc_body::SizeAlign { size: 16, align: 1 }),
    );

    for _pass in 0..4 {
        let dom = DomTree::build(func);
        let preds = func.predecessors();
        let mut vec_any = false;
        let candidates: Vec<BlockId> = dom.rpo.clone();

        for bb in candidates {
            if bb == BlockId(0)
                || vectorized_headers.contains(&bb)
                || func.blocks[bb.index()].is_cold
            {
                continue;
            }
            let (cond, then_t, else_t) = match func.blocks[bb.index()].term {
                Terminator::Branch {
                    cond,
                    then_target,
                    else_target,
                } => (cond, then_target, else_target),
                _ => continue,
            };
            let (back_t, exit_t, back_is_then) = if then_t.block == bb && else_t.block != bb {
                (then_t, else_t, true)
            } else if else_t.block == bb && then_t.block != bb {
                (else_t, then_t, false)
            } else {
                continue;
            };

            let outside_preds: Vec<BlockId> = preds[bb.index()]
                .iter()
                .copied()
                .filter(|&p| p != bb && dom.rpo_pos[p.index()] != u32::MAX)
                .collect();
            if outside_preds.len() != 1 {
                continue;
            }
            let preheader = outside_preds[0];
            let pre_init_args = match func.blocks[preheader.index()].term {
                Terminator::Goto(t) if t.block == bb => func.edge_arg_slice(t.args).to_vec(),
                Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } if then_target.block == bb && else_target.block != bb => {
                    func.edge_arg_slice(then_target.args).to_vec()
                }
                Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } if else_target.block == bb && then_target.block != bb => {
                    func.edge_arg_slice(else_target.args).to_vec()
                }
                _ => continue,
            };

            let live_insts: Vec<ValueId> = func.blocks[bb.index()]
                .insts
                .iter()
                .copied()
                .filter(|&v| !func.inst(v).is_dead())
                .collect();
            if live_insts.is_empty() || live_insts.len() > 20 {
                continue;
            }
            let has_forbidden = live_insts.iter().any(|&v| {
                matches!(
                    func.inst(v).op,
                    Opcode::Call
                        | Opcode::CallIndirect
                        | Opcode::InlineAsm
                        | Opcode::HeapAlloc
                        | Opcode::HeapFree
                       
                        | Opcode::SlotAddr
                        | Opcode::CopyBytes
                        | Opcode::Simd128
                        | Opcode::SimdWide
                        | Opcode::BoundsCheck
                )
            });
            if has_forbidden {
                continue;
            }

            let params = func.blocks[bb.index()].params.clone();
            let back_args = func.edge_arg_slice(back_t.args).to_vec();
            if back_args.len() != params.len()
                || pre_init_args.len() != params.len()
                || params.is_empty()
                || params.len() > 2
            {
                continue;
            }

            let mut bb_defs: HashSet<ValueId> = HashSet::default();
            for &p in &params {
                bb_defs.insert(p);
            }
            for &iv in &live_insts {
                bb_defs.insert(iv);
            }

            // Collect LCSSA live-outs (must all be dominated by single-pred `exit_t.block`).
            let mut live_out_order: Vec<ValueId> = Vec::new();
            let mut live_out_seen: HashSet<ValueId> = HashSet::default();
            let mut escapes_non_exit = false;
            let exit_sole_pred_is_bb = preds[exit_t.block.index()]
                .iter()
                .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
                .all(|&p| p == bb);
            for (bi, blk) in func.blocks.iter().enumerate() {
                let ob = BlockId(bi as u32);
                if ob == bb || bi >= dom.rpo_pos.len() || dom.rpo_pos[bi] == u32::MAX {
                    continue;
                }
                let ob_dom_by_exit = exit_sole_pred_is_bb && dom.dominates(exit_t.block, ob);
                let mut record_use = |op: ValueId| {
                    if bb_defs.contains(&op) {
                        if !ob_dom_by_exit {
                            escapes_non_exit = true;
                        } else if live_out_seen.insert(op) {
                            live_out_order.push(op);
                        }
                    }
                };
                for &iv in &blk.insts {
                    if func.inst(iv).is_dead() {
                        continue;
                    }
                    func.for_each_operand(iv, &mut record_use);
                }
                check_term_operands(func, ob, &mut record_use);
                if escapes_non_exit {
                    break;
                }
            }
            if escapes_non_exit {
                continue;
            }

            // Match counted/pointer induction (`iv_next = iv + 1`, `iv_next < limit` / `!= limit` / `== limit`).
            let crec = func.inst(cond);
            if crec.op != Opcode::BinOp || crec.is_signed() {
                continue;
            }
            let cmp_op = decode_binop(crec.aux);
            let valid_cmp = (back_is_then && matches!(cmp_op, BinaryOp::Lt | BinaryOp::Ne))
                || (!back_is_then && cmp_op == BinaryOp::Eq);
            if !valid_cmp {
                continue;
            }
            let is_8b_addr_or_u64 = |ty: kfrc_body::TyId| -> bool {
                func.scalar_int_info(ty) == Some((64, false))
                    || (func.types.size_align(ty).is_some_and(|sa| sa.size == 8)
                        && !matches!(func.types.shape(ty), TypeShape::Float { .. }))
            };
            let try_pair = |cand_next: ValueId, cand_lim: ValueId| -> Option<(usize, ValueId, u64)> {
                if bb_defs.contains(&cand_lim) {
                    return None;
                }
                if !is_8b_addr_or_u64(func.ty(cand_next)) || !is_8b_addr_or_u64(func.ty(cand_lim)) {
                    return None;
                }
                let p_next = peel_ptr_copy(func, cand_next);
                let iv_idx = back_args
                    .iter()
                    .position(|&a| peel_ptr_copy(func, a) == p_next)?;
                let step = match_iv_step(func, cand_next, params[iv_idx])?;
                if step != 1 {
                    return None;
                }
                Some((iv_idx, cand_lim, step))
            };
            let matched = try_pair(ValueId(crec.a), ValueId(crec.b)).or_else(|| {
                if matches!(cmp_op, BinaryOp::Eq | BinaryOp::Ne) {
                    try_pair(ValueId(crec.b), ValueId(crec.a))
                } else {
                    None
                }
            });
            let Some((iv_idx, limit, _step)) = matched else {
                continue;
            };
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

            // Helper to emit `(u64)v` cast only when `v` isn't already `u64`.
            let as_u64 = |func: &mut Function, dst_bb: BlockId, v: ValueId| -> ValueId {
                if func.scalar_int_info(func.ty(v)) == Some((64, false)) {
                    v
                } else {
                    func.append_inst(
                        dst_bb,
                        InstRec::new(
                            Opcode::Cast,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::Transmute),
                            v.0,
                            0,
                        ),
                        u64_ty,
                        ValueFact::Unknown,
                    )
                }
            };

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
                let exit_args_orig = func.edge_arg_slice(exit_t.args).to_vec();
                let exit_ok = exit_args_orig
                    .iter()
                    .chain(live_out_order.iter())
                    .all(|&v| !bb_defs.contains(&v) || v == acc_next || v == iv_next_v);

                if is_byte_sum && exit_ok {
                    let addr_form = addr_form.unwrap();
                    let load_alias = ld_rec.alias;
                    let iv_ty = func.ty(iv_param);
                    let acc_ty = func.ty(acc_param);

                    // Lift LCSSA live-outs onto `exit_t.block` if needed.
                    let mut exit_t = exit_t;
                    if !live_out_order.is_empty() {
                        let mut lcssa_map: HashMap<ValueId, ValueId> = HashMap::default();
                        let mut new_exit_args = func.edge_arg_slice(exit_t.args).to_vec();
                        for &lv in &live_out_order {
                            let ep = func.add_block_param(exit_t.block, func.ty(lv));
                            lcssa_map.insert(lv, ep);
                            new_exit_args.push(lv);
                        }
                        exit_t.args = func.push_edge_args(&new_exit_args);
                        func.blocks[bb.index()].term = if back_is_then {
                            Terminator::Branch {
                                cond,
                                then_target: back_t,
                                else_target: exit_t,
                            }
                        } else {
                            Terminator::Branch {
                                cond,
                                then_target: exit_t,
                                else_target: back_t,
                            }
                        };
                        for bi in 0..func.blocks.len() {
                            let ob = BlockId(bi as u32);
                            if ob != bb {
                                remap_block_operands(func, ob, &lcssa_map);
                            }
                        }
                    }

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

                    // `vec_pre_bb`: build `zero_v = Simd128(Splat64, 0)` and jump to `vec_bb(iv0, zero_v)`.
                    let zcid = func.add_const(ConstData::Scalar(0));
                    let zero_s = func.append_inst(
                        vec_pre_bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, zcid.0, 0, 0),
                        u64_ty,
                        ValueFact::Const(0),
                    );
                    let (zs, zl) = func.push_extra(&[zero_s.0]);
                    let zero_v = func.append_inst(
                        vec_pre_bb,
                        InstRec::new(
                            Opcode::Simd128,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_simd128(kfrc_body::Simd128Op::Splat64),
                            zs,
                            zl,
                        ),
                        vec16_ty,
                        ValueFact::Unknown,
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
                        AddrForm::Indexed { base } => func.append_inst(
                            vec_bb,
                            InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, 1, base.0, v_iv.0),
                            func.ty(ValueId(ld_rec.a)),
                            ValueFact::Unknown,
                        ),
                    };
                    let chunk = func.append_inst(
                        vec_bb,
                        InstRec::new(Opcode::Load, load_alias, 0, load_ptr.0, 0),
                        vec16_ty,
                        ValueFact::Unknown,
                    );
                    let (ps, pl) = func.push_extra(&[chunk.0, zero_v.0]);
                    let psad = func.append_inst(
                        vec_bb,
                        InstRec::new(
                            Opcode::Simd128,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_simd128(kfrc_body::Simd128Op::PsadBw),
                            ps,
                            pl,
                        ),
                        vec16_ty,
                        ValueFact::Unknown,
                    );
                    let (as_, al) = func.push_extra(&[v_acc.0, psad.0]);
                    let v_acc_next = func.append_inst(
                        vec_bb,
                        InstRec::new(
                            Opcode::Simd128,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_simd128(kfrc_body::Simd128Op::Add64),
                            as_,
                            al,
                        ),
                        vec16_ty,
                        ValueFact::Unknown,
                    );
                    let v_iv_next = match addr_form {
                        AddrForm::PtrStepping => func.append_inst(
                            vec_bb,
                            InstRec::new(Opcode::FieldAddr, AliasDomain::NONE, 16, v_iv.0, 0),
                            iv_ty,
                            ValueFact::Unknown,
                        ),
                        AddrForm::Indexed { .. } => {
                            let c16 = func.add_const(ConstData::Scalar(16));
                            let c16v = func.append_inst(
                                vec_bb,
                                InstRec::new(Opcode::Const, AliasDomain::NONE, c16.0, 0, 0),
                                iv_ty,
                                ValueFact::Const(16),
                            );
                            func.append_inst(
                                vec_bb,
                                InstRec::new(
                                    Opcode::BinOp,
                                    AliasDomain::NONE,
                                    kfrc_cfg_ir::ir::encode_binop(BinaryOp::Add),
                                    v_iv.0,
                                    c16v.0,
                                ),
                                iv_ty,
                                ValueFact::Unknown,
                            )
                        }
                    };
                    let lim_u64_v = as_u64(func, vec_bb, limit);
                    let iv_next_u64_v = as_u64(func, vec_bb, v_iv_next);
                    let rem_v = func.append_inst(
                        vec_bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_binop(BinaryOp::Sub),
                            lim_u64_v.0,
                            iv_next_u64_v.0,
                        ),
                        u64_ty,
                        ValueFact::Unknown,
                    );
                    let c16_id = func.add_const(ConstData::Scalar(16));
                    let c16_cmp = func.append_inst(
                        vec_bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, c16_id.0, 0, 0),
                        u64_ty,
                        ValueFact::Const(16),
                    );
                    let again16 = func.append_inst(
                        vec_bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_binop(BinaryOp::Ge),
                            rem_v.0,
                            c16_cmp.0,
                        ),
                        bool_ty,
                        ValueFact::Unknown,
                    );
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
                    let lo64 = func.append_inst(
                        vec_exit_bb,
                        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, fin_vacc.0, 0),
                        acc_ty,
                        ValueFact::Unknown,
                    );
                    let hi64 = func.append_inst(
                        vec_exit_bb,
                        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, fin_vacc.0, 0),
                        acc_ty,
                        ValueFact::Unknown,
                    );
                    let hsum = func.append_inst(
                        vec_exit_bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_binop(BinaryOp::Add),
                            lo64.0,
                            hi64.0,
                        ),
                        acc_ty,
                        ValueFact::Unknown,
                    );
                    let acc_after = func.append_inst(
                        vec_exit_bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_binop(BinaryOp::Add),
                            acc0.0,
                            hsum.0,
                        ),
                        acc_ty,
                        ValueFact::Unknown,
                    );
                    let fin_iv_u64 = as_u64(func, vec_exit_bb, fin_iv);
                    let lim_u64_ex = as_u64(func, vec_exit_bb, limit);
                    let need_tail = func.append_inst(
                        vec_exit_bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_binop(BinaryOp::Lt),
                            fin_iv_u64.0,
                            lim_u64_ex.0,
                        ),
                        bool_ty,
                        ValueFact::Unknown,
                    );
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

                    // Patch `preheader` -> `guard_bb`: `if iv0 < limit && (limit - iv0) >= 16 { goto vec_pre_bb } else { goto bb(init) }`.
                    let guard_bb = match func.blocks[preheader.index()].term {
                        Terminator::Goto(_) => preheader,
                        Terminator::Branch {
                            cond: pcond,
                            then_target,
                            else_target,
                        } => {
                            let g = func.new_block();
                            func.blocks[g.index()].loop_depth =
                                func.blocks[preheader.index()].loop_depth;
                            let gt = JumpTarget {
                                block: g,
                                args: RangeU32::EMPTY,
                            };
                            func.blocks[preheader.index()].term = if then_target.block == bb {
                                Terminator::Branch {
                                    cond: pcond,
                                    then_target: gt,
                                    else_target,
                                }
                            } else {
                                Terminator::Branch {
                                    cond: pcond,
                                    then_target,
                                    else_target: gt,
                                }
                            };
                            g
                        }
                        _ => unreachable!(),
                    };
                    let iv0_u64 = as_u64(func, guard_bb, iv0);
                    let lim_u64_g = as_u64(func, guard_bb, limit);
                    let c16_g = func.append_inst(
                        guard_bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, c16_id.0, 0, 0),
                        u64_ty,
                        ValueFact::Const(16),
                    );
                    let lt0 = func.append_inst(
                        guard_bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_binop(BinaryOp::Lt),
                            iv0_u64.0,
                            lim_u64_g.0,
                        ),
                        bool_ty,
                        ValueFact::Unknown,
                    );
                    let diff0 = func.append_inst(
                        guard_bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_binop(BinaryOp::Sub),
                            lim_u64_g.0,
                            iv0_u64.0,
                        ),
                        u64_ty,
                        ValueFact::Unknown,
                    );
                    let ge16 = func.append_inst(
                        guard_bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_binop(BinaryOp::Ge),
                            diff0.0,
                            c16_g.0,
                        ),
                        bool_ty,
                        ValueFact::Unknown,
                    );
                    let enter_vec = func.append_inst(
                        guard_bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_binop(BinaryOp::BitAnd),
                            lt0.0,
                            ge16.0,
                        ),
                        bool_ty,
                        ValueFact::Unknown,
                    );
                    let scalar_init_args = func.push_edge_args(&pre_init_args);
                    func.blocks[guard_bb.index()].term = Terminator::Branch {
                        cond: enter_vec,
                        then_target: JumpTarget {
                            block: vec_pre_bb,
                            args: RangeU32::EMPTY,
                        },
                        else_target: JumpTarget {
                            block: bb,
                            args: scalar_init_args,
                        },
                    };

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
                let dst_alias = st_rec.alias;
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
                    !write_may_clobber_read(dst_alias, lr.alias, loop_escape)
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
                                alias: lr.alias,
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
                    MapOperand::InvScalar(sv) => {
                        let (s, l) = func.push_extra(&[sv.0]);
                        Some(func.append_inst(
                            vec_pre_bb,
                            InstRec::new(
                                Opcode::Simd128,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_simd128(splat_op),
                                s,
                                l,
                            ),
                            vec16_ty,
                            ValueFact::Unknown,
                        ))
                    }
                    _ => None,
                };
                let splat_b = match op_b {
                    MapOperand::InvScalar(sv) => {
                        let (s, l) = func.push_extra(&[sv.0]);
                        Some(func.append_inst(
                            vec_pre_bb,
                            InstRec::new(
                                Opcode::Simd128,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_simd128(splat_op),
                                s,
                                l,
                            ),
                            vec16_ty,
                            ValueFact::Unknown,
                        ))
                    }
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
                        let p = func.append_inst(
                            vec_bb,
                            InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, elem_bytes, base.0, v_iv.0),
                            ptr_ty,
                            ValueFact::Unknown,
                        );
                        func.append_inst(
                            vec_bb,
                            InstRec::new(Opcode::Load, alias, 0, p.0, 0),
                            vec16_ty,
                            ValueFact::Unknown,
                        )
                    }
                    MapOperand::InvScalar(_) => splat_a.unwrap(),
                };
                let vb = match op_b {
                    MapOperand::Load { base, alias, ptr_ty } => {
                        let p = func.append_inst(
                            vec_bb,
                            InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, elem_bytes, base.0, v_iv.0),
                            ptr_ty,
                            ValueFact::Unknown,
                        );
                        func.append_inst(
                            vec_bb,
                            InstRec::new(Opcode::Load, alias, 0, p.0, 0),
                            vec16_ty,
                            ValueFact::Unknown,
                        )
                    }
                    MapOperand::InvScalar(_) => splat_b.unwrap(),
                };
                let (vs, vl) = func.push_extra(&[va.0, vb.0]);
                let vres = func.append_inst(
                    vec_bb,
                    InstRec::new(
                        Opcode::Simd128,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_simd128(simd_op),
                        vs,
                        vl,
                    ),
                    vec16_ty,
                    ValueFact::Unknown,
                );
                let dst_p = func.append_inst(
                    vec_bb,
                    InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, elem_bytes, dst_base.0, v_iv.0),
                    dst_ptr_ty,
                    ValueFact::Unknown,
                );
                let unit_ty = func.types.intern(
                    TypeShape::Unit,
                    Some(kfrc_body::SizeAlign { size: 0, align: 1 }),
                );
                func.append_inst(
                    vec_bb,
                    InstRec::new(Opcode::Store, dst_alias, 0, dst_p.0, vres.0),
                    unit_ty,
                    ValueFact::Unknown,
                );
                let cl_id = func.add_const(ConstData::Scalar(u128::from(lanes)));
                let cl_iv = func.append_inst(
                    vec_bb,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cl_id.0, 0, 0),
                    iv_ty,
                    ValueFact::Const(lanes),
                );
                let v_iv_next = func.append_inst(
                    vec_bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_binop(BinaryOp::Add),
                        v_iv.0,
                        cl_iv.0,
                    ),
                    iv_ty,
                    ValueFact::Unknown,
                );
                let lim_u64_v = as_u64(func, vec_bb, limit);
                let iv_next_u64_v = as_u64(func, vec_bb, v_iv_next);
                let rem_v = func.append_inst(
                    vec_bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_binop(BinaryOp::Sub),
                        lim_u64_v.0,
                        iv_next_u64_v.0,
                    ),
                    u64_ty,
                    ValueFact::Unknown,
                );
                let cl_cmp = func.append_inst(
                    vec_bb,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cl_id.0, 0, 0),
                    u64_ty,
                    ValueFact::Const(lanes),
                );
                let again_v = func.append_inst(
                    vec_bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_binop(BinaryOp::Ge),
                        rem_v.0,
                        cl_cmp.0,
                    ),
                    bool_ty,
                    ValueFact::Unknown,
                );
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
                let fin_iv_u64 = as_u64(func, vec_exit_bb, fin_iv);
                let lim_u64_ex = as_u64(func, vec_exit_bb, limit);
                let need_tail = func.append_inst(
                    vec_exit_bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_binop(BinaryOp::Lt),
                        fin_iv_u64.0,
                        lim_u64_ex.0,
                    ),
                    bool_ty,
                    ValueFact::Unknown,
                );
                let tail_args = func.push_edge_args(&[fin_iv]);
                func.blocks[vec_exit_bb.index()].term = Terminator::Branch {
                    cond: need_tail,
                    then_target: JumpTarget {
                        block: bb,
                        args: tail_args,
                    },
                    else_target: exit_t,
                };

                let guard_bb = match func.blocks[preheader.index()].term {
                    Terminator::Goto(_) => preheader,
                    Terminator::Branch {
                        cond: pcond,
                        then_target,
                        else_target,
                    } => {
                        let g = func.new_block();
                        func.blocks[g.index()].loop_depth =
                            func.blocks[preheader.index()].loop_depth;
                        let gt = JumpTarget {
                            block: g,
                            args: RangeU32::EMPTY,
                        };
                        func.blocks[preheader.index()].term = if then_target.block == bb {
                            Terminator::Branch {
                                cond: pcond,
                                then_target: gt,
                                else_target,
                            }
                        } else {
                            Terminator::Branch {
                                cond: pcond,
                                then_target,
                                else_target: gt,
                            }
                        };
                        g
                    }
                    _ => unreachable!(),
                };
                let iv0_u64 = as_u64(func, guard_bb, iv0);
                let lim_u64_g = as_u64(func, guard_bb, limit);
                let cl_g = func.append_inst(
                    guard_bb,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cl_id.0, 0, 0),
                    u64_ty,
                    ValueFact::Const(lanes),
                );
                let lt0 = func.append_inst(
                    guard_bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_binop(BinaryOp::Lt),
                        iv0_u64.0,
                        lim_u64_g.0,
                    ),
                    bool_ty,
                    ValueFact::Unknown,
                );
                let diff0 = func.append_inst(
                    guard_bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_binop(BinaryOp::Sub),
                        lim_u64_g.0,
                        iv0_u64.0,
                    ),
                    u64_ty,
                    ValueFact::Unknown,
                );
                let ge_l = func.append_inst(
                    guard_bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_binop(BinaryOp::Ge),
                        diff0.0,
                        cl_g.0,
                    ),
                    bool_ty,
                    ValueFact::Unknown,
                );
                let enter_vec = func.append_inst(
                    guard_bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_binop(BinaryOp::BitAnd),
                        lt0.0,
                        ge_l.0,
                    ),
                    bool_ty,
                    ValueFact::Unknown,
                );
                let scalar_init_args = func.push_edge_args(&pre_init_args);
                func.blocks[guard_bb.index()].term = Terminator::Branch {
                    cond: enter_vec,
                    then_target: JumpTarget {
                        block: vec_pre_bb,
                        args: RangeU32::EMPTY,
                    },
                    else_target: JumpTarget {
                        block: bb,
                        args: scalar_init_args,
                    },
                };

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

