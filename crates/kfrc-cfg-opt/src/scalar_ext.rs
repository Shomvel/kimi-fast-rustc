// Optimization algorithms adapted from 0xtlt/forge (https://github.com/0xtlt/forge),
// crates/forge-opt/src/{smallcopy,slicecmp,switch_lut,heapfwd,tagsplit}.rs.
// Licensed under MIT OR Apache-2.0.

//! Forge-inspired scalar, memory, and enum micro-passes for `kfrc-cfg-opt` (Issue #29 Part 2):
//! - [`run_smallcopy`]: inline short unknown-length byte copies (`n <= 16`) via load-before-store
//!   overlapping 1/4/8B ops (memmove-safe).
//! - [`run_slice_cmp`]: inline first-byte fast path before `memcmp`/`bcmp`.
//! - [`run_switch_lut`]: lower dense constant-producing `Switch` terminators to `.rodata` LUTs.
//! - [`run_heapfwd`]: eliminate read-only heap clones (`HeapAlloc` + `CopyBytes` + read-only uses + `HeapFree`).
//! - [`run_tagsplit`]: specialize merge blocks on constant incoming tag/discriminant block params.

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{
    BinaryOp, CastKind, DataBinding, DataObject, IntegerWidth, Mutability, SizeAlign, TypeShape,
};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, DomTree, Function, InstRec, JumpTarget, Opcode, RangeU32, Terminator,
    ValueFact, ValueId, decode_binop, encode_binop, encode_cast, inst_flags,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScalarExtStats {
    pub smallcopies_inlined: u32,
    pub slice_cmps_inlined: u32,
    pub switches_lut_lowered: u32,
    pub heap_copies_forwarded: u32,
    pub tag_regions_split: u32,
}

fn scalar_const_u64(func: &Function, v: ValueId) -> Option<u64> {
    if let ValueFact::Const(c) = func.fact(v) {
        return Some(c as u64);
    }
    let rec = func.inst(v);
    if rec.op == Opcode::Const
        && let ConstData::Scalar(c) = func.consts[rec.aux as usize]
    {
        return Some(c as u64);
    }
    None
}

fn rewrite_val_everywhere(func: &mut Function, old_v: ValueId, new_v: ValueId) {
    if old_v == new_v {
        return;
    }
    for v_idx in 0..func.insts.len() {
        let mut rec = func.insts[v_idx];
        if rec.is_dead() {
            continue;
        }
        match rec.op {
            Opcode::Param
            | Opcode::BlockParam
            | Opcode::Const
            | Opcode::SymbolAddr
            | Opcode::TlsAddr
            | Opcode::SlotAddr
            | Opcode::Fence => {}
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
            | Opcode::ExtractWord => {
                if rec.a == old_v.0 {
                    rec.a = new_v.0;
                    func.insts[v_idx] = rec;
                }
            }
            Opcode::BinOp
            | Opcode::CheckedBinOp
            | Opcode::UpdateField
            | Opcode::MakeSlice
            | Opcode::IndexAddr
            | Opcode::Store
            | Opcode::BoundsCheck
            | Opcode::HeapAlloc
            | Opcode::HeapFree
            | Opcode::PackWords => {
                let mut ch = false;
                if rec.a == old_v.0 {
                    rec.a = new_v.0;
                    ch = true;
                }
                if rec.b == old_v.0 {
                    rec.b = new_v.0;
                    ch = true;
                }
                if ch {
                    func.insts[v_idx] = rec;
                }
            }
            Opcode::Select => {
                let mut ch = false;
                if rec.aux == old_v.0 {
                    rec.aux = new_v.0;
                    ch = true;
                }
                if rec.a == old_v.0 {
                    rec.a = new_v.0;
                    ch = true;
                }
                if rec.b == old_v.0 {
                    rec.b = new_v.0;
                    ch = true;
                }
                if ch {
                    func.insts[v_idx] = rec;
                }
            }
            Opcode::IntIntrinsic
            | Opcode::FloatIntrinsic
            | Opcode::Simd128
            | Opcode::SimdWide
            | Opcode::MakeAggregate
            | Opcode::MakeVariant
            | Opcode::CopyBytes
            | Opcode::Call
            | Opcode::CallIndirect => {
                let start = rec.a as usize;
                let end = start + rec.b as usize;
                for slot in &mut func.extra[start..end] {
                    if *slot == old_v.0 {
                        *slot = new_v.0;
                    }
                }
            }
        }
    }
    for blk in &mut func.blocks {
        match &mut blk.term {
            Terminator::Branch { cond, .. } => {
                if *cond == old_v {
                    *cond = new_v;
                }
            }
            Terminator::Switch { discriminant, .. } => {
                if *discriminant == old_v {
                    *discriminant = new_v;
                }
            }
            Terminator::Return(Some(rv)) => {
                if *rv == old_v {
                    *rv = new_v;
                }
            }
            _ => {}
        }
        let mut ranges = Vec::new();
        blk.term.for_each_target(|t| {
            if t.args.len > 0 {
                ranges.push(t.args);
            }
        });
        for r in ranges {
            let s = r.start as usize;
            let e = s + r.len as usize;
            for arg in &mut func.edge_args[s..e] {
                if *arg == old_v {
                    *arg = new_v;
                }
            }
        }
    }
}

fn plain_target(block: BlockId) -> JumpTarget {
    JumpTarget {
        block,
        args: RangeU32::EMPTY,
    }
}

fn emit_scalar_const(func: &mut Function, bb: BlockId, val: u64, ty: kfrc_body::TyId) -> ValueId {
    let cid = func.add_const(ConstData::Scalar(val as u128));
    func.append_inst(
        bb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
        ty,
        ValueFact::Const(val),
    )
}

fn intern_u8(func: &mut Function) -> kfrc_body::TyId {
    func.types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    )
}

fn intern_u32(func: &mut Function) -> kfrc_body::TyId {
    func.types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: false,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    )
}

fn intern_i32(func: &mut Function) -> kfrc_body::TyId {
    func.types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: true,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    )
}

fn intern_u64(func: &mut Function) -> kfrc_body::TyId {
    func.types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    )
}

fn intern_bool(func: &mut Function) -> kfrc_body::TyId {
    func.types
        .intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }))
}

fn intern_ptr_u8(func: &mut Function) -> kfrc_body::TyId {
    let u8_ty = intern_u8(func);
    func.types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Not,
            pointee: u8_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    )
}

/// 1. `smallcopy`: Expand unknown-length byte `CopyBytes` (`elem_size == 1`) with an inline
///    fast path for `len <= 16` using load-before-store overlapping 8/4/1B moves (memmove-safe).
pub fn run_smallcopy(func: &mut Function) -> u32 {
    const MAX_SITES: usize = 16;
    let mut sites: Vec<(BlockId, usize, ValueId, ValueId, ValueId, ValueId)> = Vec::new();
    for bi in 0..func.blocks.len() {
        if func.blocks[bi].is_cold {
            continue;
        }
        let bb = BlockId(bi as u32);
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
            sites.push((bb, ii, v, dst, src, len));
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
        let e_diff = func.push_edge_args(&[diff]);
        func.blocks[bb_first.index()].term = Terminator::Branch {
            cond: is_ne,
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

/// 3. `switch_lut`: Lower dense constant-producing `Switch` terminators into immutable `.rodata`
///    lookup tables (1/2/4/8-byte scalar elements).
pub fn run_switch_lut(func: &mut Function) -> u32 {
    const MIN_CASES: usize = 4;
    const MAX_SPAN: usize = 256;

    enum TargetOutcome {
        ReturnConst(u64),
        GotoMergeConst(BlockId, u64),
    }

    let resolve_outcome = |f: &Function, tgt: JumpTarget| -> Option<TargetOutcome> {
        let args = f.edge_arg_slice(tgt.args);
        if args.len() == 1 {
            let c = scalar_const_u64(f, args[0])?;
            return Some(TargetOutcome::GotoMergeConst(tgt.block, c));
        }
        if !args.is_empty() {
            return None;
        }
        let blk = &f.blocks[tgt.block.index()];
        // Block may only contain pure constants/copies.
        for &v in &blk.insts {
            let r = f.inst(v);
            if r.is_dead() {
                continue;
            }
            if !matches!(r.op, Opcode::Const | Opcode::Copy) {
                return None;
            }
        }
        match &blk.term {
            Terminator::Return(Some(rv)) => {
                Some(TargetOutcome::ReturnConst(scalar_const_u64(f, *rv)?))
            }
            Terminator::Goto(next) if f.edge_arg_slice(next.args).len() == 1 => {
                let a0 = f.edge_arg_slice(next.args)[0];
                Some(TargetOutcome::GotoMergeConst(
                    next.block,
                    scalar_const_u64(f, a0)?,
                ))
            }
            _ => None,
        }
    };

    let mut lowered = 0u32;
    let n_blocks = func.blocks.len();
    for bi in 0..n_blocks {
        let Terminator::Switch {
            discriminant,
            ref cases,
            otherwise,
        } = func.blocks[bi].term
        else {
            continue;
        };
        if cases.len() < MIN_CASES {
            continue;
        }
        let mut min_k = u64::MAX;
        let mut max_k = 0u64;
        let mut pairs: Vec<(u64, u64)> = Vec::with_capacity(cases.len());
        let mut common_merge: Option<Option<BlockId>> = None; // Some(None) = Return, Some(Some(M)) = Goto(M)
        let mut all_ok = true;
        for &(k, tgt) in cases {
            let Some(outcome) = resolve_outcome(func, tgt) else {
                all_ok = false;
                break;
            };
            let (kind, val) = match outcome {
                TargetOutcome::ReturnConst(c) => (None, c),
                TargetOutcome::GotoMergeConst(m, c) => (Some(m), c),
            };
            if let Some(prev) = common_merge {
                if prev != kind {
                    all_ok = false;
                    break;
                }
            } else {
                common_merge = Some(kind);
            }
            min_k = min_k.min(k);
            max_k = max_k.max(k);
            pairs.push((k, val));
        }
        if !all_ok {
            continue;
        }
        let Some(merge_kind) = common_merge else {
            continue;
        };
        let span_u64 = (max_k as u128).saturating_sub(min_k as u128).saturating_add(1);
        if span_u64 > MAX_SPAN as u128 || span_u64 as usize > pairs.len() * 2 {
            continue;
        }
        let span = span_u64 as usize;
        let min_k64 = min_k;
        // If there are holes in `min_k..=max_k`, we need `otherwise` to also be a matching constant
        // so hole entries can hold `otherwise`'s constant!
        let mut table_vals: Vec<Option<u64>> = vec![None; span];
        for &(k, val) in &pairs {
            table_vals[(k - min_k) as usize] = Some(val);
        }
        let has_holes = table_vals.iter().any(|x| x.is_none());
        let default_const = if has_holes {
            match resolve_outcome(func, otherwise) {
                Some(TargetOutcome::ReturnConst(c)) if merge_kind.is_none() => Some(c),
                Some(TargetOutcome::GotoMergeConst(m, c)) if merge_kind == Some(m) => Some(c),
                _ => None,
            }
        } else {
            None
        };
        if has_holes && default_const.is_none() {
            continue;
        }

        let res_ty = match merge_kind {
            None => func.return_ty,
            Some(m) => {
                if func.blocks[m.index()].params.len() != 1 {
                    continue;
                }
                func.ty(func.blocks[m.index()].params[0])
            }
        };
        let Some((res_bits, _)) = func.scalar_int_info(res_ty) else {
            continue;
        };
        let elem_bytes: u32 = match res_bits {
            1..=8 => 1,
            9..=16 => 2,
            17..=32 => 4,
            33..=64 => 8,
            _ => continue,
        };
        let disc_ty = func.ty(discriminant);
        let Some((disc_bits, _)) = func.scalar_int_info(disc_ty) else {
            continue;
        };
        if disc_bits > 64 {
            continue;
        }

        // Build immutable `.rodata` table bytes.
        let mut bytes = Vec::with_capacity(span * elem_bytes as usize);
        for slot in &table_vals {
            let v = slot.or(default_const).unwrap_or(0);
            bytes.extend_from_slice(&v.to_le_bytes()[..elem_bytes as usize]);
        }
        let lut_sym = format!(".Lkfrc_lut_{}_{bi}_{lowered}", func.symbol);
        func.data_objects.push(DataObject {
            symbol: lut_sym.clone(),
            bytes,
            align: elem_bytes as u64,
            writable: false,
            thread_local: false,
            unnamed_address: true,
            binding: DataBinding::Local,
            relocations: Vec::new(),
        });

        let bb = BlockId(bi as u32);
        let bb_lut = func.new_block();
        func.blocks[bb_lut.index()].loop_depth = func.blocks[bi].loop_depth;

        let u64_ty = intern_u64(func);
        let bool_ty = intern_bool(func);
        let ptr_ty = intern_ptr_u8(func);

        let disc64 = if disc_bits == 64 {
            discriminant
        } else {
            func.append_inst(
                bb,
                InstRec::new(
                    Opcode::Cast,
                    AliasDomain::NONE,
                    encode_cast(CastKind::IntToInt),
                    discriminant.0,
                    0,
                ),
                u64_ty,
                ValueFact::Unknown,
            )
        };
        let idx = if min_k64 == 0 {
            disc64
        } else {
            let c_min = emit_scalar_const(func, bb, min_k64, u64_ty);
            func.append_inst(
                bb,
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::Sub),
                    disc64.0,
                    c_min.0,
                ),
                u64_ty,
                ValueFact::Unknown,
            )
        };
        let c_span = emit_scalar_const(func, bb, span as u64, u64_ty);
        let in_range = func.append_inst(
            bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Lt),
                idx.0,
                c_span.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        func.blocks[bi].term = Terminator::Branch {
            cond: in_range,
            then_target: plain_target(bb_lut),
            else_target: otherwise,
        };

        // `bb_lut`: load `lut[idx]` and jump/return.
        let sym_id = func.intern_symbol(&lut_sym);
        let base = func.append_inst(
            bb_lut,
            InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, sym_id.0, 0, 0),
            ptr_ty,
            ValueFact::NonNull,
        );
        let elem_ptr = func.append_inst(
            bb_lut,
            InstRec::new(
                Opcode::IndexAddr,
                AliasDomain::READONLY_CONST,
                elem_bytes,
                base.0,
                idx.0,
            ),
            ptr_ty,
            ValueFact::NonNull,
        );
        let loaded = func.append_inst(
            bb_lut,
            InstRec::new(Opcode::Load, AliasDomain::READONLY_CONST, 0, elem_ptr.0, 0),
            res_ty,
            ValueFact::Unknown,
        );
        func.blocks[bb_lut.index()].term = match merge_kind {
            None => Terminator::Return(Some(loaded)),
            Some(m) => {
                let ea = func.push_edge_args(&[loaded]);
                Terminator::Goto(JumpTarget { block: m, args: ea })
            }
        };

        lowered += 1;
    }

    if lowered > 0 {
        func.analyze_cfg_and_escapes();
        func.recompute_uses();
    }
    lowered
}

/// 4. `heapfwd`: Forward read-only heap clones (`HeapAlloc` + `CopyBytes` + read-only uses + `HeapFree`)
///    directly to the source pointer and eliminate the temporary allocation + copy + free.
pub fn run_heapfwd(func: &mut Function) -> u32 {
    let mut forwarded = 0u32;
    let dom = DomTree::build(func);

    // Map each ValueId to its owning block and position.
    let mut val_loc: Vec<(BlockId, usize)> = vec![(BlockId::NONE, 0); func.insts.len()];
    for (bi, blk) in func.blocks.iter().enumerate() {
        for &p in &blk.params {
            val_loc[p.index()] = (BlockId(bi as u32), 0);
        }
        for (ii, &v) in blk.insts.iter().enumerate() {
            val_loc[v.index()] = (BlockId(bi as u32), ii);
        }
    }

    // Collect candidate `HeapAlloc` instructions.
    let mut allocs: Vec<(BlockId, usize, ValueId)> = Vec::new();
    for (bi, blk) in func.blocks.iter().enumerate() {
        for (ii, &v) in blk.insts.iter().enumerate() {
            let r = func.inst(v);
            if !r.is_dead() && r.op == Opcode::HeapAlloc {
                allocs.push((BlockId(bi as u32), ii, v));
            }
        }
    }

    for (alloc_bb, alloc_pos, alloc_v) in allocs {
        // Restrict to intra-block patterns (covers the dominant short-lived `String`/`Box<str>` clone
        // compared and dropped in the same block, with exact zero-aliasing proof).
        let blk_insts = &func.blocks[alloc_bb.index()].insts;
        let mut derived: HashSet<ValueId> = HashSet::default();
        derived.insert(alloc_v);

        let mut copy_idx: Option<(usize, ValueId, ValueId)> = None; // (idx, copy_v, src_v)
        let mut free_idx: Option<(usize, ValueId)> = None;
        let mut read_users: Vec<(usize, ValueId)> = Vec::new();
        let mut safe = true;

        // Ensure `alloc_v` is not used outside `alloc_bb`.
        for (bi, blk) in func.blocks.iter().enumerate() {
            if bi == alloc_bb.index() {
                continue;
            }
            for &v in &blk.insts {
                if func.inst(v).is_dead() {
                    continue;
                }
                func.for_each_operand(v, |op| {
                    if op == alloc_v {
                        safe = false;
                    }
                });
            }
            blk.term.for_each_target(|t| {
                if func.edge_arg_slice(t.args).contains(&alloc_v) {
                    safe = false;
                }
            });
            match blk.term {
                Terminator::Return(Some(rv)) if rv == alloc_v => safe = false,
                Terminator::Branch { cond, .. } if cond == alloc_v => safe = false,
                Terminator::Switch { discriminant, .. } if discriminant == alloc_v => safe = false,
                _ => {}
            }
        }
        if !safe {
            continue;
        }
        // Also check `alloc_bb`'s terminator does not escape `derived`.
        let mut term_uses_derived = false;
        func.blocks[alloc_bb.index()].term.for_each_target(|t| {
            for &a in func.edge_arg_slice(t.args) {
                if derived.contains(&a) {
                    term_uses_derived = true;
                }
            }
        });
        if term_uses_derived {
            continue;
        }

        let mut src_modified_after_copy = false;
        for (ii, &v) in blk_insts.iter().enumerate().skip(alloc_pos + 1) {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            let mut uses_derived = false;
            func.for_each_operand(v, |op| {
                if derived.contains(&op) {
                    uses_derived = true;
                }
            });

            if uses_derived {
                match rec.op {
                    Opcode::Copy | Opcode::Cast => {
                        if derived.contains(&ValueId(rec.a)) {
                            derived.insert(v);
                        } else {
                            safe = false;
                            break;
                        }
                    }
                    Opcode::CopyBytes if rec.b >= 3 => {
                        let args = func.extra_slice(rec.a, rec.b);
                        let (dst, src) = (ValueId(args[0]), ValueId(args[1]));
                        if derived.contains(&dst) && !derived.contains(&src) && copy_idx.is_none() {
                            // Verify `src` dominates `alloc_bb` (or is earlier in `alloc_bb`).
                            let (src_bb, src_pos) = val_loc[src.index()];
                            if src_bb.is_valid()
                                && (src_bb == alloc_bb && src_pos < ii
                                    || (src_bb != alloc_bb && dom.dominates(src_bb, alloc_bb)))
                            {
                                copy_idx = Some((ii, v, src));
                            } else {
                                safe = false;
                                break;
                            }
                        } else {
                            safe = false;
                            break;
                        }
                    }
                    Opcode::Load => {
                        if copy_idx.is_some() && !src_modified_after_copy && derived.contains(&ValueId(rec.a)) {
                            read_users.push((ii, v));
                        } else {
                            safe = false;
                            break;
                        }
                    }
                    Opcode::Call => {
                        let sym = &func.callees[rec.aux as usize].symbol;
                        if (sym == "memcmp" || sym == "bcmp")
                            && copy_idx.is_some()
                            && !src_modified_after_copy
                        {
                            read_users.push((ii, v));
                        } else {
                            safe = false;
                            break;
                        }
                    }
                    Opcode::HeapFree => {
                        if derived.contains(&ValueId(rec.a)) && free_idx.is_none() {
                            free_idx = Some((ii, v));
                        } else {
                            safe = false;
                            break;
                        }
                    }
                    _ => {
                        safe = false;
                        break;
                    }
                }
            } else if copy_idx.is_some()
                && free_idx.is_none()
                && matches!(
                    rec.op,
                    Opcode::Store
                        | Opcode::CopyBytes
                        | Opcode::Call
                        | Opcode::CallIndirect
                        | Opcode::Fence
                        | Opcode::HeapFree
                )
            {
                // Any intervening side-effecting memory write could mutate `src`.
                src_modified_after_copy = true;
            }
        }

        // Re-check terminator against final `derived` set.
        if !safe || copy_idx.is_none() || free_idx.is_none() {
            continue;
        }
        let mut escapes_term = false;
        func.blocks[alloc_bb.index()].term.for_each_target(|t| {
            for &a in func.edge_arg_slice(t.args) {
                if derived.contains(&a) {
                    escapes_term = true;
                }
            }
        });
        match func.blocks[alloc_bb.index()].term {
            Terminator::Return(Some(rv)) if derived.contains(&rv) => escapes_term = true,
            Terminator::Branch { cond, .. } if derived.contains(&cond) => escapes_term = true,
            Terminator::Switch { discriminant, .. } if derived.contains(&discriminant) => {
                escapes_term = true;
            }
            _ => {}
        }
        if escapes_term {
            continue;
        }

        let (_, copy_v, src_v) = copy_idx.unwrap();
        let (_, free_v) = free_idx.unwrap();
        // Rewrite all read users of `derived` to `src_v`, then kill `copy_v`, `free_v`, `alloc_v`.
        for (_, rv) in read_users {
            let mut rec = func.insts[rv.index()];
            match rec.op {
                Opcode::Load => {
                    if derived.contains(&ValueId(rec.a)) {
                        rec.a = src_v.0;
                        func.insts[rv.index()] = rec;
                    }
                }
                Opcode::Call => {
                    let s = rec.a as usize;
                    let e = s + rec.b as usize;
                    for slot in &mut func.extra[s..e] {
                        if derived.contains(&ValueId(*slot)) {
                            *slot = src_v.0;
                        }
                    }
                }
                _ => {}
            }
        }
        func.insts[copy_v.index()].mark_dead();
        func.insts[free_v.index()].mark_dead();
        func.insts[alloc_v.index()].mark_dead();
        for &dv in &derived {
            if dv != alloc_v {
                func.insts[dv.index()].mark_dead();
            }
        }
        forwarded += 1;
    }

    if forwarded > 0 {
        func.recompute_uses();
    }
    forwarded
}

/// 5. `tagsplit`: Clone a small non-loop merge block `M` when an incoming edge passes a
///    constant for a block param `p` that controls `M`'s `Branch`/`Switch` (or `Discriminant(p)`),
///    so subsequent forward folding collapses enum `match` / `drop` checks along that path.
pub fn run_tagsplit(func: &mut Function) -> u32 {
    const MAX_CLONES: u32 = 8;
    const MAX_REGION_INSTS: usize = 12;

    let preds = func.predecessors();
    let n_orig = func.blocks.len();
    let mut clones = 0u32;

    // Identify back-edge targets (loop headers) to never split loop headers.
    let rpo = func.compute_rpo();
    let mut rpo_pos = vec![usize::MAX; n_orig];
    for (i, &b) in rpo.iter().enumerate() {
        rpo_pos[b.index()] = i;
    }
    let mut is_loop_header = vec![false; n_orig];
    for (bi, blk) in func.blocks.iter().enumerate() {
        if rpo_pos[bi] == usize::MAX {
            continue;
        }
        blk.term.for_each_target(|t| {
            if rpo_pos[t.block.index()] <= rpo_pos[bi] {
                is_loop_header[t.block.index()] = true;
            }
        });
    }

    for mi in 1..n_orig {
        if clones >= MAX_CLONES {
            break;
        }
        if is_loop_header[mi] || func.blocks[mi].is_cold || preds[mi].len() < 2 {
            continue;
        }
        if func.blocks[mi].params.is_empty() || func.blocks[mi].params.len() > 8 {
            continue;
        }
        let live_insts: Vec<ValueId> = func.blocks[mi]
            .insts
            .iter()
            .copied()
            .filter(|&v| !func.inst(v).is_dead())
            .collect();
        if live_insts.len() > MAX_REGION_INSTS {
            continue;
        }
        // Only split blocks ending in `Branch` or `Switch`.
        let ctrl_v = match func.blocks[mi].term {
            Terminator::Branch { cond, .. } => cond,
            Terminator::Switch { discriminant, .. } => discriminant,
            _ => continue,
        };
        // Check if `ctrl_v` depends on one of `M`'s block params `p_idx` through pure ops inside `M`.
        let params = func.blocks[mi].params.clone();
        let m_set: HashSet<ValueId> = live_insts.iter().copied().chain(params.iter().copied()).collect();

        // Ensure no value defined inside `M` (params or insts) is used OUTSIDE `M`!
        // (Otherwise cloning `M` would break SSA dominance of external uses.)
        let mut has_external_use = false;
        for (bi, blk) in func.blocks.iter().enumerate() {
            if bi == mi {
                continue;
            }
            for &v in &blk.insts {
                if func.inst(v).is_dead() {
                    continue;
                }
                func.for_each_operand(v, |op| {
                    if m_set.contains(&op) {
                        has_external_use = true;
                    }
                });
            }
            blk.term.for_each_target(|t| {
                for &a in func.edge_arg_slice(t.args) {
                    if m_set.contains(&a) {
                        has_external_use = true;
                    }
                }
            });
            match blk.term {
                Terminator::Return(Some(rv)) if m_set.contains(&rv) => has_external_use = true,
                Terminator::Branch { cond, .. } if m_set.contains(&cond) => has_external_use = true,
                Terminator::Switch { discriminant, .. } if m_set.contains(&discriminant) => {
                    has_external_use = true;
                }
                _ => {}
            }
            if has_external_use {
                break;
            }
        }
        if has_external_use {
            continue;
        }

        // Find a param `p_idx` that directly feeds `ctrl_v` (directly, via `Discriminant`,
        // or via a single `BinOp` comparison with a constant).
        let target_param_idx = params.iter().position(|&pv| {
            if ctrl_v == pv {
                return true;
            }
            let crec = func.inst(ctrl_v);
            match crec.op {
                Opcode::Discriminant | Opcode::Copy | Opcode::Cast => ValueId(crec.a) == pv,
                Opcode::BinOp => {
                    let op = decode_binop(crec.aux);
                    matches!(
                        op,
                        BinaryOp::Eq
                            | BinaryOp::Ne
                            | BinaryOp::Lt
                            | BinaryOp::Le
                            | BinaryOp::Gt
                            | BinaryOp::Ge
                    ) && ((ValueId(crec.a) == pv && scalar_const_u64(func, ValueId(crec.b)).is_some())
                        || (ValueId(crec.b) == pv && scalar_const_u64(func, ValueId(crec.a)).is_some()))
                }
                _ => false,
            }
        });
        let Some(p_idx) = target_param_idx else {
            continue;
        };

        // Find predecessors of `M` that pass a scalar constant for `params[p_idx]`.
        let mut const_edges: Vec<(usize, u64)> = Vec::new();
        for &pb in &preds[mi] {
            let mut found_c = None;
            func.blocks[pb.index()].term.for_each_target(|t| {
                if t.block == BlockId(mi as u32) {
                    let args = func.edge_arg_slice(t.args);
                    if let Some(&arg_v) = args.get(p_idx)
                        && let Some(c) = scalar_const_u64(func, arg_v)
                    {
                        found_c = Some(c);
                    }
                }
            });
            if let Some(c) = found_c {
                const_edges.push((pb.index(), c));
            }
        }
        if const_edges.is_empty() {
            continue;
        }

        // Group constant edges by constant value `c`, and clone `M` once per distinct `c`!
        let mut by_const: HashMap<u64, Vec<usize>> = HashMap::default();
        for (pbi, c) in const_edges {
            by_const.entry(c).or_default().push(pbi);
        }
        for (c_val, pbis) in by_const {
            if clones >= MAX_CLONES {
                break;
            }
            let clone_bb = func.new_block();
            func.blocks[clone_bb.index()].loop_depth = func.blocks[mi].loop_depth;
            func.blocks[clone_bb.index()].is_cold = func.blocks[mi].is_cold;

            let mut vmap: HashMap<ValueId, ValueId> = HashMap::default();
            for (k, &orig_p) in params.iter().enumerate() {
                let p_ty = func.ty(orig_p);
                if k == p_idx {
                    let cv = emit_scalar_const(func, clone_bb, c_val, p_ty);
                    vmap.insert(orig_p, cv);
                } else {
                    let np = func.add_block_param(clone_bb, p_ty);
                    vmap.insert(orig_p, np);
                }
            }
            let remap = |v: ValueId, vmap: &HashMap<ValueId, ValueId>| -> ValueId {
                vmap.get(&v).copied().unwrap_or(v)
            };
            for &ov in &live_insts {
                let mut rec = func.inst(ov);
                let ty = func.ty(ov);
                let fact = func.fact(ov);
                match rec.op {
                    Opcode::Param
                    | Opcode::BlockParam
                    | Opcode::Const
                    | Opcode::SymbolAddr
                    | Opcode::TlsAddr
                    | Opcode::SlotAddr
                    | Opcode::Fence => {}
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
                    | Opcode::ExtractWord => {
                        rec.a = remap(ValueId(rec.a), &vmap).0;
                    }
                    Opcode::BinOp
                    | Opcode::CheckedBinOp
                    | Opcode::UpdateField
                    | Opcode::MakeSlice
                    | Opcode::IndexAddr
                    | Opcode::Store
                    | Opcode::BoundsCheck
                    | Opcode::HeapAlloc
                    | Opcode::HeapFree
                    | Opcode::PackWords => {
                        rec.a = remap(ValueId(rec.a), &vmap).0;
                        rec.b = remap(ValueId(rec.b), &vmap).0;
                    }
                    Opcode::Select => {
                        rec.aux = remap(ValueId(rec.aux), &vmap).0;
                        rec.a = remap(ValueId(rec.a), &vmap).0;
                        rec.b = remap(ValueId(rec.b), &vmap).0;
                    }
                    Opcode::IntIntrinsic
                    | Opcode::FloatIntrinsic
                    | Opcode::Simd128
                    | Opcode::SimdWide
                    | Opcode::MakeAggregate
                    | Opcode::MakeVariant
                    | Opcode::CopyBytes
                    | Opcode::Call
                    | Opcode::CallIndirect => {
                        let ops: Vec<u32> = func
                            .extra_slice(rec.a, rec.b)
                            .iter()
                            .map(|&x| remap(ValueId(x), &vmap).0)
                            .collect();
                        let (ns, nl) = func.push_extra(&ops);
                        rec.a = ns;
                        rec.b = nl;
                    }
                }
                rec.flags &= !inst_flags::DEAD;
                let nv = func.append_inst(clone_bb, rec, ty, fact);
                vmap.insert(ov, nv);
            }

            // Clone and remap terminator of `M`.
            let orig_term = func.blocks[mi].term.clone();
            let remap_target = |t: JumpTarget, func: &mut Function| -> JumpTarget {
                if t.args.len == 0 {
                    return t;
                }
                let new_args: Vec<ValueId> = func
                    .edge_arg_slice(t.args)
                    .iter()
                    .map(|&a| remap(a, &vmap))
                    .collect();
                JumpTarget {
                    block: t.block,
                    args: func.push_edge_args(&new_args),
                }
            };
            let new_term = match orig_term {
                Terminator::Branch {
                    cond,
                    then_target,
                    else_target,
                } => Terminator::Branch {
                    cond: remap(cond, &vmap),
                    then_target: remap_target(then_target, func),
                    else_target: remap_target(else_target, func),
                },
                Terminator::Switch {
                    discriminant,
                    cases,
                    otherwise,
                } => {
                    let new_cases = cases
                        .into_iter()
                        .map(|(k, t)| (k, remap_target(t, func)))
                        .collect();
                    let new_otherwise = remap_target(otherwise, func);
                    Terminator::Switch {
                        discriminant: remap(discriminant, &vmap),
                        cases: new_cases,
                        otherwise: new_otherwise,
                    }
                }
                other => other,
            };
            func.blocks[clone_bb.index()].term = new_term;

            // Retarget matching edges from `pbis` to `clone_bb` (dropping `p_idx` from edge args).
            for pbi in pbis {
                let mut term = func.blocks[pbi].term.clone();
                term.for_each_target_mut(|t| {
                    if t.block == BlockId(mi as u32) {
                        let args = func.edge_arg_slice(t.args);
                        if args.get(p_idx).and_then(|&a| scalar_const_u64(func, a)) == Some(c_val) {
                            let kept: Vec<ValueId> = args
                                .iter()
                                .enumerate()
                                .filter(|&(k, _)| k != p_idx)
                                .map(|(_, &a)| a)
                                .collect();
                            t.block = clone_bb;
                            t.args = if kept.is_empty() {
                                RangeU32::EMPTY
                            } else {
                                func.push_edge_args(&kept)
                            };
                        }
                    }
                });
                func.blocks[pbi].term = term;
            }
            clones += 1;
        }
    }

    if clones > 0 {
        func.analyze_cfg_and_escapes();
        func.recompute_uses();
    }
    clones
}

#[cfg(test)]
mod tests {
    use super::*;
    use kfrc_body::{FunctionAbi, PassMode, RecordedTypes};
    use kfrc_cfg_ir::eval::{EvalValue, eval_function};
    use kfrc_cfg_ir::ir::{CalleeDecl, CallingConv, StackSlotDecl};
    use kfrc_cfg_ir::verify::verify_function;

    fn test_abi(n_args: usize, has_ret: bool) -> FunctionAbi {
        FunctionAbi {
            args: vec![PassMode::Direct; n_args],
            ret: if has_ret { PassMode::Direct } else { PassMode::Ignore },
            c_variadic: false,
        }
    }

    fn add_fn_param(f: &mut Function, ty: kfrc_body::TyId) -> ValueId {
        let idx = f.param_values.len() as u32;
        let v = f.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0),
            ty,
            ValueFact::Unknown,
        );
        f.param_values.push(v);
        f.param_tys.push(ty);
        v
    }

    #[test]
    fn switch_lut_lowers_dense_switch_and_matches_eval() {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let u8_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W8, signed: false },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        let mut f = Function::new("sw_lut", test_abi(1, true), u8_ty, types);
        let bb0 = f.new_block();
        let p = add_fn_param(&mut f, u64_ty);
        let mut cases = Vec::new();
        let vals = [10u64, 42, 7, 99, 13, 255];
        for (i, &val) in vals.iter().enumerate() {
            let b = f.new_block();
            let c = emit_scalar_const(&mut f, b, val, u8_ty);
            f.blocks[b.index()].term = Terminator::Return(Some(c));
            cases.push(((i as u64) + 100, plain_target(b)));
        }
        let b_def = f.new_block();
        let c_def = emit_scalar_const(&mut f, b_def, 3, u8_ty);
        f.blocks[b_def.index()].term = Terminator::Return(Some(c_def));
        f.blocks[bb0.index()].term = Terminator::Switch {
            discriminant: p,
            cases,
            otherwise: plain_target(b_def),
        };
        f.recompute_uses();
        verify_function(&f).unwrap();

        let orig = f.clone();
        let n = run_switch_lut(&mut f);
        assert_eq!(n, 1);
        assert_eq!(f.data_objects.len(), 1);
        verify_function(&f).unwrap();

        let empty = HashMap::default();
        for x in [0u64, 99, 100, 101, 102, 103, 104, 105, 106, 500] {
            let r1 = eval_function(&orig, &[EvalValue::Scalar(x)], &empty).unwrap();
            let r2 = eval_function(&f, &[EvalValue::Scalar(x)], &empty).unwrap();
            assert_eq!(r1.value, r2.value, "mismatch for x={x}");
        }
    }

    #[test]
    fn smallcopy_inlines_short_copy_and_preserves_semantics() {
        let mut types = RecordedTypes::new();
        let u8_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W8, signed: false },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let ptr_ty = types.intern(
            TypeShape::RawPointer { mutability: Mutability::Mut, pointee: u8_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new("sc", test_abi(1, true), u64_ty, types);
        let bb0 = f.new_block();
        let p_len = add_fn_param(&mut f, u64_ty);
        let s_src = f.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 32,
            align: 8,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
            name: None,
        });
        let s_dst = f.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 32,
            align: 8,
            alias: AliasDomain::local(1),
            is_indirect_ret: false,
            name: None,
        });
        let p_src = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_src.0, 0, 0), ptr_ty, ValueFact::NonNull);
        let p_dst = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s_dst.0, 0, 0), ptr_ty, ValueFact::NonNull);
        let magic = emit_scalar_const(&mut f, bb0, 0x0102_0304_0506_0708, u64_ty);
        f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(0), 0, p_src.0, magic.0), u64_ty, ValueFact::Unknown);
        let zero = emit_scalar_const(&mut f, bb0, 0, u64_ty);
        f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(1), 0, p_dst.0, zero.0), u64_ty, ValueFact::Unknown);
        let (es, el) = f.push_extra(&[p_dst.0, p_src.0, p_len.0]);
        f.append_inst(bb0, InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, es, el), u64_ty, ValueFact::Unknown);
        let out = f.append_inst(bb0, InstRec::new(Opcode::Load, AliasDomain::local(1), 0, p_dst.0, 0), u64_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(out));
        f.recompute_uses();
        verify_function(&f).unwrap();

        let orig = f.clone();
        assert_eq!(run_smallcopy(&mut f), 1);
        verify_function(&f).unwrap();

        let empty = HashMap::default();
        for len in [0u64, 1, 2, 3, 4, 5, 7, 8, 12, 16, 20] {
            let r1 = eval_function(&orig, &[EvalValue::Scalar(len)], &empty).unwrap();
            let r2 = eval_function(&f, &[EvalValue::Scalar(len)], &empty).unwrap();
            assert_eq!(r1.value, r2.value, "smallcopy mismatch for len={len}");
        }
    }

    #[test]
    fn heapfwd_eliminates_readonly_heap_clone() {
        let mut types = RecordedTypes::new();
        let u8_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W8, signed: false },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let ptr_ty = types.intern(
            TypeShape::RawPointer { mutability: Mutability::Mut, pointee: u8_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new("hf", test_abi(0, true), u64_ty, types);
        let bb0 = f.new_block();
        let s_src = f.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 8,
            align: 8,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
            name: None,
        });
        let p_src = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_src.0, 0, 0), ptr_ty, ValueFact::NonNull);
        let val = emit_scalar_const(&mut f, bb0, 0xCAFE_BABE, u64_ty);
        f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(0), 0, p_src.0, val.0), u64_ty, ValueFact::Unknown);
        let c8 = emit_scalar_const(&mut f, bb0, 8, u64_ty);
        let p_heap = f.append_inst(bb0, InstRec::new(Opcode::HeapAlloc, AliasDomain::SHARED_UNKNOWN, 0, c8.0, c8.0), ptr_ty, ValueFact::NonNull);
        let (es, el) = f.push_extra(&[p_heap.0, p_src.0, c8.0]);
        f.append_inst(bb0, InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, es, el), u64_ty, ValueFact::Unknown);
        let loaded = f.append_inst(bb0, InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, p_heap.0, 0), u64_ty, ValueFact::Unknown);
        f.append_inst(bb0, InstRec::new(Opcode::HeapFree, AliasDomain::SHARED_UNKNOWN, 0, p_heap.0, c8.0), u64_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(loaded));
        f.recompute_uses();
        verify_function(&f).unwrap();

        assert_eq!(run_heapfwd(&mut f), 1);
        verify_function(&f).unwrap();
        let empty = HashMap::default();
        let r = eval_function(&f, &[], &empty).unwrap();
        assert_eq!(r.value, EvalValue::Scalar(0xCAFE_BABE));
        assert!(f.insts.iter().all(|r| r.is_dead() || r.op != Opcode::HeapAlloc));
    }

    #[test]
    fn tagsplit_clones_const_tag_merge() {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let mut f = Function::new("ts", test_abi(1, true), u64_ty, types);
        let bb0 = f.new_block();
        let bb_a = f.new_block();
        let bb_b = f.new_block();
        let bb_m = f.new_block();
        let bb_yes = f.new_block();
        let bb_no = f.new_block();
        let cond_p = add_fn_param(&mut f, bool_ty);
        f.blocks[bb0.index()].term = Terminator::Branch {
            cond: cond_p,
            then_target: plain_target(bb_a),
            else_target: plain_target(bb_b),
        };
        let c1 = emit_scalar_const(&mut f, bb_a, 1, u64_ty);
        let ea = f.push_edge_args(&[c1]);
        f.blocks[bb_a.index()].term = Terminator::Goto(JumpTarget { block: bb_m, args: ea });
        let c0 = emit_scalar_const(&mut f, bb_b, 0, u64_ty);
        let eb = f.push_edge_args(&[c0]);
        f.blocks[bb_b.index()].term = Terminator::Goto(JumpTarget { block: bb_m, args: eb });

        let tag_p = f.add_block_param(bb_m, u64_ty);
        let k1 = emit_scalar_const(&mut f, bb_m, 1, u64_ty);
        let eq = f.append_inst(bb_m, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), tag_p.0, k1.0), bool_ty, ValueFact::Unknown);
        f.blocks[bb_m.index()].term = Terminator::Branch {
            cond: eq,
            then_target: plain_target(bb_yes),
            else_target: plain_target(bb_no),
        };
        let r1 = emit_scalar_const(&mut f, bb_yes, 111, u64_ty);
        f.blocks[bb_yes.index()].term = Terminator::Return(Some(r1));
        let r0 = emit_scalar_const(&mut f, bb_no, 222, u64_ty);
        f.blocks[bb_no.index()].term = Terminator::Return(Some(r0));
        f.recompute_uses();
        verify_function(&f).unwrap();

        let orig = f.clone();
        assert_eq!(run_tagsplit(&mut f), 2);
        verify_function(&f).unwrap();
        let empty = HashMap::default();
        for c in [0u64, 1] {
            let a = eval_function(&orig, &[EvalValue::Scalar(c)], &empty).unwrap();
            let b = eval_function(&f, &[EvalValue::Scalar(c)], &empty).unwrap();
            assert_eq!(a.value, b.value);
        }
    }

    #[test]
    fn slice_cmp_inlines_first_byte_check() {
        let mut types = RecordedTypes::new();
        let u8_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W8, signed: false },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let i32_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W32, signed: true },
            Some(SizeAlign { size: 4, align: 4 }),
        );
        let ptr_ty = types.intern(
            TypeShape::RawPointer { mutability: Mutability::Not, pointee: u8_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new("scmp", test_abi(3, true), i32_ty, types);
        let bb0 = f.new_block();
        let pa = add_fn_param(&mut f, ptr_ty);
        let pb = add_fn_param(&mut f, ptr_ty);
        let plen = add_fn_param(&mut f, u64_ty);
        let cid = f.add_callee(CalleeDecl {
            symbol: "memcmp".into(),
            calling_conv: CallingConv::SysV,
            abi: test_abi(3, true),
            atomic_kind: None,
        });
        let (es, el) = f.push_extra(&[pa.0, pb.0, plen.0]);
        let res = f.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el), i32_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(res));
        f.recompute_uses();
        verify_function(&f).unwrap();

        assert_eq!(run_slice_cmp(&mut f), 1);
        verify_function(&f).unwrap();
        assert_eq!(f.blocks.len(), 4);
    }
}
