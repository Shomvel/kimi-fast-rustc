use super::*;

/// 1. `smallcopy`: Expand unknown-length byte `CopyBytes` (`elem_size == 1`) with an inline
///    fast path for `len <= 16` using load-before-store overlapping 8/4/1B moves (memmove-safe).
pub fn run_smallcopy(func: &mut Function) -> u32 {
    const MAX_SITES: usize = 4;
    if func.live_inst_count() > 800 {
        return 0;
    }
    let leads_to_cold = |bi: usize| -> bool {
        match &func.blocks[bi].term {
            Terminator::Trap { .. } | Terminator::Unreachable => true,
            Terminator::Goto(t) => func.blocks[t.block.index()].is_cold,
            _ => false,
        }
    };
    let mut sites: Vec<(u16, BlockId, usize, ValueId, ValueId, ValueId, ValueId)> = Vec::new();
    for bi in 0..func.blocks.len() {
        if func.blocks[bi].is_cold || leads_to_cold(bi) {
            continue;
        }
        let bb = BlockId(bi as u32);
        let depth = func.blocks[bi].loop_depth;
        for (ii, &v) in func.blocks[bi].insts.iter().enumerate() {
            let rec = func.inst(v);
            if rec.is_dead() || rec.op != Opcode::CopyBytes || rec.aux != 1 || rec.b < 3 {
                continue;
            }
            let args = func.extra_slice(rec.a, rec.b);
            let dst = ValueId(args[0]);
            let src = ValueId(args[1]);
            let len = ValueId(args[2]);
            // Constant lengths are handled by `memcpyopt` / `isel`.
            if scalar_const_u64(func, len).is_some() {
                continue;
            }
            // Skip if `len` is already statically bounded to 0.
            if let ValueFact::UnsignedRange { max: 0, .. } = func.fact(len) {
                continue;
            }
            sites.push((depth, bb, ii, v, dst, src, len));
        }
    }
    if sites.is_empty() {
        return 0;
    }
    // Prioritize hotter loop sites first, cap at `MAX_SITES`, then restore block/pos order.
    if sites.len() > MAX_SITES {
        sites.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.0.cmp(&b.1.0)).then_with(|| a.2.cmp(&b.2)));
        sites.truncate(MAX_SITES);
        sites.sort_by(|a, b| a.1.0.cmp(&b.1.0).then_with(|| a.2.cmp(&b.2)));
    }
    let sites: Vec<(BlockId, usize, ValueId, ValueId, ValueId, ValueId)> = sites
        .into_iter()
        .map(|(_, bb, ii, v, dst, src, len)| (bb, ii, v, dst, src, len))
        .collect();

    let u8_ty = intern_u8(func);
    let u32_ty = intern_u32(func);
    let u64_ty = intern_u64(func);
    let bool_ty = intern_bool(func);

    let mut expanded = 0u32;
    // Process in reverse order per block so earlier indices remain valid when splitting.
    for (bb, pos, copy_v, dst, src, len) in sites.into_iter().rev() {
        let len_ty = func.ty(len);
        let ptr_ty = func.ty(dst);
        let tail = func.blocks[bb.index()].insts.split_off(pos + 1);
        // Remove `copy_v` from `bb` (it will move into `bb_call`).
        func.blocks[bb.index()].insts.pop();
        let orig_term = std::mem::replace(&mut func.blocks[bb.index()].term, Terminator::Unreachable);

        let bb_le16 = func.new_block();
        let bb_8_16 = func.new_block();
        let bb_lt8 = func.new_block();
        let bb_4_7 = func.new_block();
        let bb_lt4 = func.new_block();
        let bb_1_3 = func.new_block();
        let bb_call = func.new_block();
        let bb_cont = func.new_block();

        func.blocks[bb_cont.index()].insts = tail;
        func.blocks[bb_cont.index()].term = orig_term;
        let ld = func.blocks[bb.index()].loop_depth;
        for b in [bb_le16, bb_8_16, bb_lt8, bb_4_7, bb_lt4, bb_1_3, bb_call, bb_cont] {
            func.blocks[b.index()].loop_depth = ld;
        }

        // Convert `len` to u64 if narrower.
        let len64 = if func.scalar_int_info(len_ty).is_some_and(|(b, _)| b == 64) {
            len
        } else {
            func.append_inst(
                bb,
                InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), len.0, 0),
                u64_ty,
                ValueFact::Unknown,
            )
        };

        // `bb`: if len > 16 -> bb_call else bb_le16
        let c16 = emit_scalar_const(func, bb, 16, u64_ty);
        let gt16 = func.append_inst(
            bb,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Gt), len64.0, c16.0),
            bool_ty,
            ValueFact::Unknown,
        );
        func.blocks[bb.index()].term = Terminator::Branch {
            cond: gt16,
            then_target: plain_target(bb_call),
            else_target: plain_target(bb_le16),
        };

        // `bb_call`: original CopyBytes -> bb_cont
        func.blocks[bb_call.index()].insts.push(copy_v);
        func.blocks[bb_call.index()].term = Terminator::Goto(plain_target(bb_cont));

        // `bb_le16`: if len >= 8 -> bb_8_16 else bb_lt8
        let c8 = emit_scalar_const(func, bb_le16, 8, u64_ty);
        let ge8 = func.append_inst(
            bb_le16,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Ge), len64.0, c8.0),
            bool_ty,
            ValueFact::Unknown,
        );
        func.blocks[bb_le16.index()].term = Terminator::Branch {
            cond: ge8,
            then_target: plain_target(bb_8_16),
            else_target: plain_target(bb_lt8),
        };

        // `bb_8_16`: overlapping 2×8B (load both first -> memmove safe!)
        {
            let c8_b = emit_scalar_const(func, bb_8_16, 8, u64_ty);
            let off_hi = func.append_inst(
                bb_8_16,
                InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Sub), len64.0, c8_b.0),
                u64_ty,
                ValueFact::Unknown,
            );
            let s_hi_ptr = func.append_inst(
                bb_8_16,
                InstRec::new(Opcode::IndexAddr, AliasDomain::SHARED_UNKNOWN, 1, src.0, off_hi.0),
                ptr_ty,
                ValueFact::Unknown,
            );
            let d_hi_ptr = func.append_inst(
                bb_8_16,
                InstRec::new(Opcode::IndexAddr, AliasDomain::SHARED_UNKNOWN, 1, dst.0, off_hi.0),
                ptr_ty,
                ValueFact::Unknown,
            );
            let v_lo = func.append_inst(
                bb_8_16,
                InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, src.0, 0),
                u64_ty,
                ValueFact::Unknown,
            );
            let v_hi = func.append_inst(
                bb_8_16,
                InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, s_hi_ptr.0, 0),
                u64_ty,
                ValueFact::Unknown,
            );
            func.append_inst(
                bb_8_16,
                InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, dst.0, v_lo.0),
                u64_ty,
                ValueFact::Unknown,
            );
            func.append_inst(
                bb_8_16,
                InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, d_hi_ptr.0, v_hi.0),
                u64_ty,
                ValueFact::Unknown,
            );
            func.blocks[bb_8_16.index()].term = Terminator::Goto(plain_target(bb_cont));
        }

        // `bb_lt8`: if len >= 4 -> bb_4_7 else bb_lt4
        let c4 = emit_scalar_const(func, bb_lt8, 4, u64_ty);
        let ge4 = func.append_inst(
            bb_lt8,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Ge), len64.0, c4.0),
            bool_ty,
            ValueFact::Unknown,
        );
        func.blocks[bb_lt8.index()].term = Terminator::Branch {
            cond: ge4,
            then_target: plain_target(bb_4_7),
            else_target: plain_target(bb_lt4),
        };

        // `bb_4_7`: overlapping 2×4B (load both first)
        {
            let c4_b = emit_scalar_const(func, bb_4_7, 4, u64_ty);
            let off_hi = func.append_inst(
                bb_4_7,
                InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Sub), len64.0, c4_b.0),
                u64_ty,
                ValueFact::Unknown,
            );
            let s_hi_ptr = func.append_inst(
                bb_4_7,
                InstRec::new(Opcode::IndexAddr, AliasDomain::SHARED_UNKNOWN, 1, src.0, off_hi.0),
                ptr_ty,
                ValueFact::Unknown,
            );
            let d_hi_ptr = func.append_inst(
                bb_4_7,
                InstRec::new(Opcode::IndexAddr, AliasDomain::SHARED_UNKNOWN, 1, dst.0, off_hi.0),
                ptr_ty,
                ValueFact::Unknown,
            );
            let v_lo = func.append_inst(
                bb_4_7,
                InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, src.0, 0),
                u32_ty,
                ValueFact::Unknown,
            );
            let v_hi = func.append_inst(
                bb_4_7,
                InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, s_hi_ptr.0, 0),
                u32_ty,
                ValueFact::Unknown,
            );
            func.append_inst(
                bb_4_7,
                InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, dst.0, v_lo.0),
                u32_ty,
                ValueFact::Unknown,
            );
            func.append_inst(
                bb_4_7,
                InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, d_hi_ptr.0, v_hi.0),
                u32_ty,
                ValueFact::Unknown,
            );
            func.blocks[bb_4_7.index()].term = Terminator::Goto(plain_target(bb_cont));
        }

        // `bb_lt4`: if len != 0 -> bb_1_3 else bb_cont
        let c0 = emit_scalar_const(func, bb_lt4, 0, u64_ty);
        let ne0 = func.append_inst(
            bb_lt4,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Ne), len64.0, c0.0),
            bool_ty,
            ValueFact::Unknown,
        );
        func.blocks[bb_lt4.index()].term = Terminator::Branch {
            cond: ne0,
            then_target: plain_target(bb_1_3),
            else_target: plain_target(bb_cont),
        };

        // `bb_1_3`: bytes 0, len >> 1, and len - 1 (load all three before storing!)
        {
            let c1 = emit_scalar_const(func, bb_1_3, 1, u64_ty);
            let mid = func.append_inst(
                bb_1_3,
                InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Shr), len64.0, c1.0),
                u64_ty,
                ValueFact::Unknown,
            );
            let last = func.append_inst(
                bb_1_3,
                InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Sub), len64.0, c1.0),
                u64_ty,
                ValueFact::Unknown,
            );
            let s_mid = func.append_inst(
                bb_1_3,
                InstRec::new(Opcode::IndexAddr, AliasDomain::SHARED_UNKNOWN, 1, src.0, mid.0),
                ptr_ty,
                ValueFact::Unknown,
            );
            let s_last = func.append_inst(
                bb_1_3,
                InstRec::new(Opcode::IndexAddr, AliasDomain::SHARED_UNKNOWN, 1, src.0, last.0),
                ptr_ty,
                ValueFact::Unknown,
            );
            let d_mid = func.append_inst(
                bb_1_3,
                InstRec::new(Opcode::IndexAddr, AliasDomain::SHARED_UNKNOWN, 1, dst.0, mid.0),
                ptr_ty,
                ValueFact::Unknown,
            );
            let d_last = func.append_inst(
                bb_1_3,
                InstRec::new(Opcode::IndexAddr, AliasDomain::SHARED_UNKNOWN, 1, dst.0, last.0),
                ptr_ty,
                ValueFact::Unknown,
            );
            let b0 = func.append_inst(
                bb_1_3,
                InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, src.0, 0),
                u8_ty,
                ValueFact::Unknown,
            );
            let bm = func.append_inst(
                bb_1_3,
                InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, s_mid.0, 0),
                u8_ty,
                ValueFact::Unknown,
            );
            let bl = func.append_inst(
                bb_1_3,
                InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, s_last.0, 0),
                u8_ty,
                ValueFact::Unknown,
            );
            func.append_inst(
                bb_1_3,
                InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, dst.0, b0.0),
                u8_ty,
                ValueFact::Unknown,
            );
            func.append_inst(
                bb_1_3,
                InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, d_mid.0, bm.0),
                u8_ty,
                ValueFact::Unknown,
            );
            func.append_inst(
                bb_1_3,
                InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, d_last.0, bl.0),
                u8_ty,
                ValueFact::Unknown,
            );
            func.blocks[bb_1_3.index()].term = Terminator::Goto(plain_target(bb_cont));
        }

        expanded += 1;
    }

    if expanded > 0 {
        func.analyze_cfg_and_escapes();
        func.recompute_uses();
    }
    expanded
}

