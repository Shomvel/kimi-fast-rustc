use super::*;

/// 2. `slice_cmp`: Inline first-byte fast path before `memcmp`/`bcmp` calls on unknown lengths.
pub fn run_slice_cmp(func: &mut Function) -> u32 {
    const MAX_SITES: usize = 16;
    let mut sites: Vec<(BlockId, usize, ValueId, ValueId, ValueId, ValueId)> = Vec::new();
    for bi in 0..func.blocks.len() {
        if func.blocks[bi].is_cold {
            continue;
        }
        let bb = BlockId(bi as u32);
        for (ii, &v) in func.blocks[bi].insts.iter().enumerate() {
            let rec = func.inst(v);
            if rec.is_dead() || rec.op != Opcode::Call || rec.b != 3 {
                continue;
            }
            let sym = &func.callees[rec.aux as usize].symbol;
            if sym != "memcmp" && sym != "bcmp" {
                continue;
            }
            if func.scalar_int_info(func.ty(v)) != Some((32, true)) {
                continue;
            }
            let args = func.extra_slice(rec.a, rec.b);
            let (a, b, len) = (ValueId(args[0]), ValueId(args[1]), ValueId(args[2]));
            if scalar_const_u64(func, len).is_some() {
                continue;
            }
            sites.push((bb, ii, v, a, b, len));
            if sites.len() >= MAX_SITES {
                break;
            }
        }
        if sites.len() >= MAX_SITES {
            break;
        }
    }
    if sites.is_empty() {
        return 0;
    }

    let u8_ty = intern_u8(func);
    let i32_ty = intern_i32(func);
    let u64_ty = intern_u64(func);
    let bool_ty = intern_bool(func);

    let mut count = 0u32;
    for (bb, pos, call_v, a, b, len) in sites.into_iter().rev() {
        let len_ty = func.ty(len);
        let tail = func.blocks[bb.index()].insts.split_off(pos + 1);
        func.blocks[bb.index()].insts.pop();
        let orig_term = std::mem::replace(&mut func.blocks[bb.index()].term, Terminator::Unreachable);

        let bb_first = func.new_block();
        let bb_fallback = func.new_block();
        let bb_cont = func.new_block();
        let ld = func.blocks[bb.index()].loop_depth;
        for blk in [bb_first, bb_fallback, bb_cont] {
            func.blocks[blk.index()].loop_depth = ld;
        }

        let res_param = func.add_block_param(bb_cont, i32_ty);
        func.blocks[bb_cont.index()].insts = tail;
        func.blocks[bb_cont.index()].term = orig_term;
        // Rewrite all uses of `call_v` to `res_param` BEFORE putting `call_v` in `bb_fallback`!
        rewrite_val_everywhere(func, call_v, res_param);

        let len64 = if func.scalar_int_info(len_ty).is_some_and(|(bits, _)| bits == 64) {
            len
        } else {
            func.append_inst(
                bb,
                InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), len.0, 0),
                u64_ty,
                ValueFact::Unknown,
            )
        };
        let zero64 = emit_scalar_const(func, bb, 0, u64_ty);
        let zero32 = emit_scalar_const(func, bb, 0, i32_ty);
        let nonempty = func.append_inst(
            bb,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Ne), len64.0, zero64.0),
            bool_ty,
            ValueFact::Unknown,
        );
        let e_empty = func.push_edge_args(&[zero32]);
        func.blocks[bb.index()].term = Terminator::Branch {
            cond: nonempty,
            then_target: plain_target(bb_first),
            else_target: JumpTarget {
                block: bb_cont,
                args: e_empty,
            },
        };

        // `bb_first`: compare first unsigned byte
        let xa = func.append_inst(
            bb_first,
            InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, a.0, 0),
            u8_ty,
            ValueFact::Unknown,
        );
        let xb = func.append_inst(
            bb_first,
            InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, b.0, 0),
            u8_ty,
            ValueFact::Unknown,
        );
        let xa32 = func.append_inst(
            bb_first,
            InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), xa.0, 0),
            i32_ty,
            ValueFact::Unknown,
        );
        let xb32 = func.append_inst(
            bb_first,
            InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), xb.0, 0),
            i32_ty,
            ValueFact::Unknown,
        );
        let diff = func.append_inst(
            bb_first,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Sub), xa32.0, xb32.0),
            i32_ty,
            ValueFact::Unknown,
        );
        let zero32_f = emit_scalar_const(func, bb_first, 0, i32_ty);
        let is_ne = func.append_inst(
            bb_first,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Ne), diff.0, zero32_f.0),
            bool_ty,
            ValueFact::Unknown,
        );
        // P3: When `len == 1` and `a[0] == b[0]` (`diff == 0`), return `0` directly instead of
        // calling `memcmp(a, b, 1)`.
        let one64 = emit_scalar_const(func, bb_first, 1, u64_ty);
        let is_len1 = func.append_inst(
            bb_first,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), len64.0, one64.0),
            bool_ty,
            ValueFact::Unknown,
        );
        let done = func.append_inst(
            bb_first,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitOr), is_ne.0, is_len1.0),
            bool_ty,
            ValueFact::Unknown,
        );
        let e_diff = func.push_edge_args(&[diff]);
        func.blocks[bb_first.index()].term = Terminator::Branch {
            cond: done,
            then_target: JumpTarget {
                block: bb_cont,
                args: e_diff,
            },
            else_target: plain_target(bb_fallback),
        };

        // `bb_fallback`: run original `memcmp(a, b, len)` -> `bb_cont(call_v)`
        func.blocks[bb_fallback.index()].insts.push(call_v);
        let e_call = func.push_edge_args(&[call_v]);
        func.blocks[bb_fallback.index()].term = Terminator::Goto(JumpTarget {
            block: bb_cont,
            args: e_call,
        });

        count += 1;
    }

    if count > 0 {
        func.analyze_cfg_and_escapes();
        func.recompute_uses();
    }
    count
}
