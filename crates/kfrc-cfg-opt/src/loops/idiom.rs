use super::*;

/// Stage 2 ④ (Blueprint §4.4 ③): Minimal `LoopIdiomRecognize` core (`memcpy`/`CopyBytes` & `memset`).
///
/// Recognizes single-block rotated counted loops `for i in 0..limit`:
/// 1. Disjoint element-copy (`dst[i] = src[i]` where `!write_may_clobber_read(dst, src)`)
///    -> lowered directly to `Opcode::CopyBytes(dst, src, limit, elem_sz)`.
/// 2. Dynamic byte-fill (`dst[i] = val_u8` where `val_u8` is loop-invariant and `limit` is not
///    a tiny constant `<= 32`) -> lowered to `Call("memset", [dst, zext(val_u8), limit])`.
pub(super) fn run_loop_idiom_recognize(func: &mut Function, stats: &mut LoopOptStats) {
    let n_blocks = func.blocks.len();
    let mut preds: Vec<Vec<BlockId>> = vec![Vec::new(); n_blocks];
    for (bi, b) in func.blocks.iter().enumerate() {
        let src = BlockId(bi as u32);
        b.term.for_each_target(|t| {
            let ti = t.block.index();
            if ti < n_blocks && !preds[ti].contains(&src) {
                preds[ti].push(src);
            }
        });
    }
    for bi in 0..n_blocks {
        let bb = BlockId(bi as u32);
        let blk = &func.blocks[bi];
        if blk.loop_depth == 0 || blk.is_cold || blk.params.len() != 1 || preds[bi].len() != 2 {
            continue;
        }
        let iv = blk.params[0];
        let Some(pre_bb) = preds[bi].iter().copied().find(|&p| p != bb) else {
            continue;
        };
        if !preds[bi].contains(&bb) {
            continue;
        }
        let Terminator::Branch {
            cond,
            then_target,
            else_target,
        } = blk.term
        else {
            continue;
        };
        let (back_target, exit_target, cont_on_true) = if then_target.block == bb
            && else_target.block != bb
        {
            (then_target, else_target, true)
        } else if else_target.block == bb && then_target.block != bb {
            (else_target, then_target, false)
        } else {
            continue;
        };
        if !exit_target.args.is_empty() {
            continue;
        }
        let back_args = func.edge_arg_slice(back_target.args);
        if back_args.len() != 1 {
            continue;
        }
        let iv_next = back_args[0];
        // Preheader must initialize `iv` to `0`.
        let mut init_zero = false;
        func.blocks[pre_bb.index()].term.for_each_target(|t| {
            if t.block == bb {
                let args = func.edge_arg_slice(t.args);
                if args.len() == 1 && const_u64(func, args[0]) == Some(0) {
                    init_zero = true;
                }
            }
        });
        if !init_zero {
            continue;
        }
        // Check `iv_next = iv + 1` (unsigned step +1).
        let iv_next_rec = func.inst(iv_next);
        if iv_next_rec.is_dead()
            || iv_next_rec.op != Opcode::BinOp
            || decode_binop(iv_next_rec.aux) != BinaryOp::Add
        {
            continue;
        }
        let step_ok = (ValueId(iv_next_rec.a) == iv && const_u64(func, ValueId(iv_next_rec.b)) == Some(1))
            || (ValueId(iv_next_rec.b) == iv && const_u64(func, ValueId(iv_next_rec.a)) == Some(1));
        if !step_ok {
            continue;
        }
        // Check exit condition: `iv_next < limit` or `iv_next != limit` (continuing on true),
        // or `iv_next >= limit` / `iv_next == limit` (continuing on false).
        let cond_rec = func.inst(cond);
        if cond_rec.is_dead() || cond_rec.op != Opcode::BinOp || cond_rec.is_signed() {
            continue;
        }
        let cond_op = decode_binop(cond_rec.aux);
        let limit = match (cont_on_true, cond_op) {
            (true, BinaryOp::Lt | BinaryOp::Ne) if ValueId(cond_rec.a) == iv_next => {
                ValueId(cond_rec.b)
            }
            (true, BinaryOp::Gt | BinaryOp::Ne) if ValueId(cond_rec.b) == iv_next => {
                ValueId(cond_rec.a)
            }
            (false, BinaryOp::Ge | BinaryOp::Eq) if ValueId(cond_rec.a) == iv_next => {
                ValueId(cond_rec.b)
            }
            (false, BinaryOp::Le | BinaryOp::Eq) if ValueId(cond_rec.b) == iv_next => {
                ValueId(cond_rec.a)
            }
            _ => continue,
        };
        let mut defined_in_loop: HashSet<ValueId> = HashSet::default();
        defined_in_loop.insert(iv);
        for &v in &func.blocks[bi].insts {
            if !func.inst(v).is_dead() {
                defined_in_loop.insert(v);
            }
        }
        if defined_in_loop.contains(&limit) {
            continue;
        }
        // Soundness check: rotated `do-while` executes `>= 1` iteration, so `limit >= 1` MUST be
        // guaranteed on entry (either via `ValueFact` or preheader `Branch` guard `limit > 0` / `!= 0`).
        let limit_positive = match func.fact(limit) {
            ValueFact::Const(c) => c >= 1,
            ValueFact::UnsignedRange { min, .. } => min >= 1,
            ValueFact::NonNull => true,
            _ => {
                if let Terminator::Branch {
                    cond: pcond,
                    then_target: pthen,
                    else_target: pelse,
                } = func.blocks[pre_bb.index()].term
                {
                    let prec = func.inst(pcond);
                    if !prec.is_dead() && prec.op == Opcode::BinOp && !prec.is_signed() {
                        let pop = decode_binop(prec.aux);
                        let enters_on_true = pthen.block == bb && pelse.block != bb;
                        let enters_on_false = pelse.block == bb && pthen.block != bb;
                        let pa = ValueId(prec.a);
                        let pb = ValueId(prec.b);
                        (enters_on_true
                            && ((matches!(pop, BinaryOp::Gt | BinaryOp::Ne)
                                && pa == limit
                                && const_u64(func, pb) == Some(0))
                                || (matches!(pop, BinaryOp::Lt | BinaryOp::Ne)
                                    && pb == limit
                                    && const_u64(func, pa) == Some(0))))
                            || (enters_on_false
                                && matches!(pop, BinaryOp::Eq)
                                && ((pa == limit && const_u64(func, pb) == Some(0))
                                    || (pb == limit && const_u64(func, pa) == Some(0))))
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
        };
        if !limit_positive {
            continue;
        }
        // Ensure NO value defined in `bb` is used outside `bb`.
        let mut live_out = false;
        for (obi, oblk) in func.blocks.iter().enumerate() {
            if obi == bi {
                continue;
            }
            for &ov in &oblk.insts {
                if func.inst(ov).is_dead() {
                    continue;
                }
                func.for_each_operand(ov, |op| {
                    if defined_in_loop.contains(&op) {
                        live_out = true;
                    }
                });
                if live_out {
                    break;
                }
            }
            if live_out {
                break;
            }
            match &oblk.term {
                Terminator::Return(Some(rv)) if defined_in_loop.contains(rv) => live_out = true,
                Terminator::Branch { cond: c, .. } if defined_in_loop.contains(c) => {
                    live_out = true;
                }
                Terminator::Switch { discriminant: d, .. } if defined_in_loop.contains(d) => {
                    live_out = true;
                }
                _ => {}
            }
            oblk.term.for_each_target(|t| {
                for &a in func.edge_arg_slice(t.args) {
                    if defined_in_loop.contains(&a) {
                        live_out = true;
                    }
                }
            });
            if live_out {
                break;
            }
        }
        if live_out {
            continue;
        }

        // Scan loop body: allow ONLY `{iv_next, cond, IndexAddr, Const, Copy, PtrToPtr}`
        // plus either `(1 Load + 1 Store)` (CopyBytes) or `(0 Load + 1 Store)` (memset)!
        let mut loads: Vec<ValueId> = Vec::new();
        let mut stores: Vec<ValueId> = Vec::new();
        let mut pure_ok = true;
        for &v in &func.blocks[bi].insts {
            let r = func.inst(v);
            if r.is_dead() {
                continue;
            }
            match r.op {
                Opcode::Load => loads.push(v),
                Opcode::Store => stores.push(v),
                Opcode::Const | Opcode::Copy | Opcode::IndexAddr | Opcode::Assume => {}
                Opcode::Cast
                    if matches!(
                        kfrc_cfg_ir::ir::decode_cast(r.aux),
                        kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
                    ) => {}
                Opcode::BinOp if v == iv_next || v == cond => {}
                _ => {
                    pure_ok = false;
                    break;
                }
            }
        }
        if !pure_ok || stores.len() != 1 || loads.len() > 1 {
            continue;
        }

        let trace_indexed_iv =
            |f: &Function, mut ptr: ValueId, expected_stride: u32| -> Option<ValueId> {
                for _ in 0..4 {
                    let r = f.inst(ptr);
                    match r.op {
                        Opcode::Copy => ptr = ValueId(r.a),
                        Opcode::Cast
                            if matches!(
                                kfrc_cfg_ir::ir::decode_cast(r.aux),
                                kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
                            ) =>
                        {
                            ptr = ValueId(r.a);
                        }
                        Opcode::IndexAddr if r.aux == expected_stride && ValueId(r.b) == iv => {
                            let base = ValueId(r.a);
                            if !defined_in_loop.contains(&base) {
                                return Some(base);
                            }
                            return None;
                        }
                        _ => return None,
                    }
                }
                None
            };

        let st_v = stores[0];
        let st_rec = func.inst(st_v);
        if st_rec.aux != 0 {
            continue;
        }
        let st_val = ValueId(st_rec.b);
        let elem_sz = kfrc_cfg_ir::summary::mem_access_bytes(func, func.ty(st_val));
        if !matches!(elem_sz, 1 | 2 | 4 | 8) {
            continue;
        }
        let Some(dst_base) = trace_indexed_iv(func, ValueId(st_rec.a), elem_sz as u32) else {
            continue;
        };

        let unit_ty = func.types.intern(
            TypeShape::Unit,
            Some(kfrc_body::SizeAlign { size: 0, align: 1 }),
        );

        // Pattern A: Element Copy (`dst[i] = src[i]`, disjoint AliasDomains -> `CopyBytes`).
        if loads.len() == 1 {
            let ld_v = loads[0];
            let ld_rec = func.inst(ld_v);
            if ld_rec.aux != 0 || st_val != ld_v {
                continue;
            }
            let Some(src_base) = trace_indexed_iv(func, ValueId(ld_rec.a), elem_sz as u32) else {
                continue;
            };
            if src_base == dst_base {
                continue;
            }
            let esc = func.blocks[bi].escape_out;
            if write_may_clobber_read(st_rec.alias, ld_rec.alias, esc) {
                continue;
            }
            for &v in &func.blocks[bi].insts {
                func.inst_table.get_mut(v).mark_dead();
            }
            func.inst_table.get_mut(iv).mark_dead();
            func.blocks[bi].params.clear();
            func.blocks[bi].insts.clear();
            let (es, el) = func.push_extra(&[dst_base.0, src_base.0, limit.0]);
            func.append_inst(
                bb,
                InstRec::new(Opcode::CopyBytes, st_rec.alias, elem_sz as u32, es, el),
                unit_ty,
                ValueFact::Unknown,
            );
            func.blocks[bi].term = Terminator::Goto(exit_target);
            func.blocks[pre_bb.index()].term.for_each_target_mut(|t| {
                if t.block == bb {
                    t.args = RangeU32::EMPTY;
                }
            });
            stats.loops_idiom_lowered += 1;
            continue;
        }

        // Pattern B: Dynamic Byte Fill (`dst[i] = val_u8` -> `Call("memset", [dst, zext(val), limit])`).
        // Leave small compile-time constants `<= 32` to `run_const_trip_full_unroll` + `Store-Merge`!
        if loads.is_empty()
            && elem_sz == 1
            && !defined_in_loop.contains(&st_val)
            && const_u64(func, limit).is_none_or(|c| c > 32)
        {
            let u32_ty = func.types.intern(
                TypeShape::Int {
                    width: kfrc_body::IntegerWidth::W32,
                    signed: false,
                },
                Some(kfrc_body::SizeAlign { size: 4, align: 4 }),
            );
            let dst_ty = func.ty(dst_base);
            for &v in &func.blocks[bi].insts {
                func.inst_table.get_mut(v).mark_dead();
            }
            func.inst_table.get_mut(iv).mark_dead();
            func.blocks[bi].params.clear();
            func.blocks[bi].insts.clear();
            let val_u32 = func.append_inst(
                bb,
                InstRec::new(
                    Opcode::Cast,
                    AliasDomain::NONE,
                    kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::IntToInt),
                    st_val.0,
                    0,
                ),
                u32_ty,
                ValueFact::UnsignedRange { min: 0, max: 255 },
            );
            let callee_id = func.add_callee(kfrc_cfg_ir::ir::CalleeDecl {
                symbol: "memset".to_owned(),
                abi: kfrc_body::FunctionAbi {
                    args: vec![
                        kfrc_body::PassMode::Direct,
                        kfrc_body::PassMode::Direct,
                        kfrc_body::PassMode::Direct,
                    ],
                    ret: kfrc_body::PassMode::Direct,
                    c_variadic: false,
                },
                calling_conv: kfrc_cfg_ir::ir::CallingConv::SysV,
                atomic_kind: None,
            });
            let (es, el) = func.push_extra(&[dst_base.0, val_u32.0, limit.0]);
            func.append_inst(
                bb,
                InstRec::new(Opcode::Call, st_rec.alias, callee_id.0, es, el),
                dst_ty,
                ValueFact::Unknown,
            );
            func.blocks[bi].term = Terminator::Goto(exit_target);
            func.blocks[pre_bb.index()].term.for_each_target_mut(|t| {
                if t.block == bb {
                    t.args = RangeU32::EMPTY;
                }
            });
            stats.loops_idiom_lowered += 1;
        }
    }
}
