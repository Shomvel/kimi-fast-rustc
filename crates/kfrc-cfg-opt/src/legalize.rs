//! Standalone 128-bit Integer Legalization Pass (inspired by `forge-codegen/src/legalize.rs`).
//!
//! Splits 128-bit integer (`u128`/`i128`) SSA operations (`Const`, `Copy`, `Cast`, `BitAnd`,
//! `BitOr`, `BitXor`, `Eq`, `Ne`, constant `Shl`/`Shr`, `UnaryOp::Not`, `Select`, `Load`, `Store`)
//! into explicit `(lo, hi)` `u64` SSA values before ISel, allowing `forward.rs` GVN/DCE to
//! eliminate dead 64-bit halves (e.g. `((a as u128 * b as u128) >> 64) as u64` collapses to zero
//! shift instructions and directly uses the high word `hi`!).

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{BinaryOp, CastKind, IntegerWidth, SizeAlign, TypeShape, UnaryOp};

use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, DomTree, FuncFlags, Function, InstRec, Opcode, RangeU32, Terminator,
    ValueFact, ValueId, decode_binop, decode_cast, decode_unop, encode_binop, encode_cast,
    encode_unop, inst_flags,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LegalizeStats {
    pub ops_legalized: u32,
}

/// Legalize eligible 128-bit integer operations into explicit `(lo, hi)` `u64` SSA values.
pub fn legalize_i128(func: &mut Function) -> LegalizeStats {
    let mut stats = LegalizeStats::default();
    if !func.compute_flags().has(FuncFlags::HAS_I128) {
        return stats;
    }

    let u64_ty = func.types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let i64_ty = func.types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: true,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = func
        .types
        .intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let unit_ty = func
        .types
        .intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));

    let is_128 = |f: &Function, v: ValueId| -> bool {
        v.is_valid()
            && v.index() < f.tys.len()
            && matches!(f.scalar_int_info(f.ty(v)), Some((128, _)))
    };

    let dom = DomTree::build(func);

    // 1. Identify which 128-bit instructions we will legalize, which 128-bit values need
    //    `(lo, hi)` extracted, and which legalized 128-bit values still have non-legalized users
    //    (requiring a `PackWords(lo, hi)` at their definition site).
    let mut will_legalize: HashSet<ValueId> = HashSet::default();
    for &bb in &dom.rpo {
        for &v in &func.blocks[bb.index()].insts {
            if can_legalize_inst(func, v) {
                will_legalize.insert(v);
            }
        }
    }
    if will_legalize.is_empty() {
        return stats;
    }

    let mut needs_split: HashSet<ValueId> = HashSet::default();
    let mut needs_packed: HashSet<ValueId> = HashSet::default();
    for &bb in &dom.rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            let legalized_user = will_legalize.contains(&v);
            func.for_each_operand(v, |op| {
                if is_128(func, op) {
                    if legalized_user {
                        needs_split.insert(op);
                    } else if will_legalize.contains(&op) {
                        needs_packed.insert(op);
                    }
                }
            });
        }
        // Terminator operands (Return, Branch, Switch, edge args) must be accounted for!
        match &func.blocks[bb.index()].term {
            Terminator::Return(Some(rv)) => {
                if is_128(func, *rv) && will_legalize.contains(rv) {
                    needs_packed.insert(*rv);
                }
            }
            Terminator::Branch { cond, .. } => {
                if is_128(func, *cond) {
                    needs_split.insert(*cond);
                }
            }
            Terminator::Switch { discriminant, .. } => {
                if is_128(func, *discriminant) && will_legalize.contains(discriminant) {
                    needs_packed.insert(*discriminant);
                }
            }
            _ => {}
        }
        let mut edge_ops = Vec::new();
        func.blocks[bb.index()].term.for_each_target(|t| {
            for &a in func.edge_arg_slice(t.args) {
                edge_ops.push(a);
            }
        });
        for a in edge_ops {
            if is_128(func, a) && will_legalize.contains(&a) {
                needs_packed.insert(a);
            }
        }
    }

    // Map every 128-bit value that is legalized OR split -> `(lo_u64, hi_u64)`.
    let mut pair_map: HashMap<ValueId, (ValueId, ValueId)> = HashMap::default();
    // Map replaced non-128 values (e.g. `u128 as u64`, `Eq`/`Ne` -> bool) or re-packed 128 values.
    let mut val_remap: HashMap<ValueId, ValueId> = HashMap::default();

    let alloc_const_u64 = |f: &mut Function, c: u64, out_insts: &mut Vec<ValueId>| -> ValueId {
        let cid = f.add_const(ConstData::Scalar(u128::from(c)));
        let v = f.alloc_inst(
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            u64_ty,
            ValueFact::Const(c),
        );
        out_insts.push(v);
        v
    };

    let emit_extract_pair =
        |f: &mut Function, src: ValueId, out_insts: &mut Vec<ValueId>| -> (ValueId, ValueId) {
            let lo = f.alloc_inst(
                InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, src.0, 0),
                u64_ty,
                ValueFact::Unknown,
            );
            let hi = f.alloc_inst(
                InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, src.0, 0),
                u64_ty,
                ValueFact::Unknown,
            );
            out_insts.push(lo);
            out_insts.push(hi);
            (lo, hi)
        };

    // 2. Rewrite each reachable block in RPO order, preserving SSA dominance everywhere.
    let rpo = dom.rpo.clone();
    for (ri, &bb) in rpo.iter().enumerate() {
        let old_insts = func.blocks[bb.index()].insts.clone();
        let mut new_insts = Vec::with_capacity(old_insts.len() + 8);

        // At entry block start, split any 128-bit entry `Param` that feeds a legalized op.
        if ri == 0 {
            let params = func.param_values.clone();
            for p in params {
                if needs_split.contains(&p) && !pair_map.contains_key(&p) {
                    let pair = emit_extract_pair(func, p, &mut new_insts);
                    pair_map.insert(p, pair);
                }
            }
        }
        // At block start, split any 128-bit `BlockParam` that feeds a legalized op.
        let bparams = func.blocks[bb.index()].params.clone();
        for bp in bparams {
            if needs_split.contains(&bp) && !pair_map.contains_key(&bp) {
                let pair = emit_extract_pair(func, bp, &mut new_insts);
                pair_map.insert(bp, pair);
            }
        }

        for v in old_insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            if !will_legalize.contains(&v) {
                // Remap operands of non-legalized instructions using `val_remap`.
                remap_single_inst(func, v, &val_remap);
                new_insts.push(v);
                // If this non-legalized 128-bit def feeds a legalized op, extract `(lo, hi)` here.
                if needs_split.contains(&v) && !pair_map.contains_key(&v) {
                    let pair = emit_extract_pair(func, v, &mut new_insts);
                    pair_map.insert(v, pair);
                }
                continue;
            }

            let ty = func.ty(v);
            let sub = |id: ValueId| -> ValueId { val_remap.get(&id).copied().unwrap_or(id) };
            let produced_pair: Option<(ValueId, ValueId)> = match rec.op {
                Opcode::Const => {
                    if let ConstData::Scalar(c) = func.consts[rec.aux as usize] {
                        let lo = alloc_const_u64(func, c as u64, &mut new_insts);
                        let hi = alloc_const_u64(func, (c >> 64) as u64, &mut new_insts);
                        stats.ops_legalized += 1;
                        Some((lo, hi))
                    } else {
                        None
                    }
                }
                Opcode::Copy => {
                    let src = ValueId(rec.a);
                    pair_map.get(&src).copied().inspect(|_| {
                        stats.ops_legalized += 1;
                    })
                }
                Opcode::PackWords => {
                    let a = sub(ValueId(rec.a));
                    let b = sub(ValueId(rec.b));
                    stats.ops_legalized += 1;
                    Some((a, b))
                }
                Opcode::ExtractWord => {
                    let src = ValueId(rec.a);
                    if let Some(&(lo, hi)) = pair_map.get(&src) {
                        let picked = if rec.aux == 0 { lo } else { hi };
                        val_remap.insert(v, picked);
                        func.insts[v.index()].mark_dead();
                        stats.ops_legalized += 1;
                        continue;
                    }
                    None
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::IntToInt => {
                    let src = ValueId(rec.a);
                    let src_info = func.scalar_int_info(func.ty(src));
                    let dst_info = func.scalar_int_info(ty);
                    match (src_info, dst_info) {
                        // Narrowing `u128/i128 -> <=64-bit`: only depends on `lo`!
                        (Some((128, _)), Some((dbits, _))) if dbits <= 64 => {
                            if let Some(&(lo, _)) = pair_map.get(&src) {
                                let res = if dbits == 64 && matches!(func.types.table.shape(ty), TypeShape::Int { width, .. } if width.bits(64) == 64) {
                                    // Direct u64/i64 truncation: cast lo (or zero-cost Copy).
                                    let c = func.alloc_inst(
                                        InstRec::new(
                                            Opcode::Cast,
                                            AliasDomain::NONE,
                                            encode_cast(CastKind::IntToInt),
                                            lo.0,
                                            0,
                                        ),
                                        ty,
                                        ValueFact::Unknown,
                                    );
                                    new_insts.push(c);
                                    c
                                } else {
                                    let mut crec = InstRec::new(
                                        Opcode::Cast,
                                        AliasDomain::NONE,
                                        encode_cast(CastKind::IntToInt),
                                        lo.0,
                                        0,
                                    );
                                    if rec.is_signed() {
                                        crec.flags |= inst_flags::SIGNED;
                                    }
                                    let c = func.alloc_inst(crec, ty, ValueFact::Unknown);
                                    new_insts.push(c);
                                    c
                                };
                                val_remap.insert(v, res);
                                func.insts[v.index()].mark_dead();
                                stats.ops_legalized += 1;
                                continue;
                            }
                            None
                        }
                        // Widening `<=64-bit -> u128/i128`: `(lo, 0)` or `(sext64, sar 63)`.
                        (Some((sbits, s_signed)), Some((128, _))) if sbits <= 64 => {
                            let src_mapped = sub(src);
                            let signed_ext = s_signed;
                            let lo = if sbits == 64 {
                                src_mapped
                            } else {
                                let mut crec = InstRec::new(
                                    Opcode::Cast,
                                    AliasDomain::NONE,
                                    encode_cast(CastKind::IntToInt),
                                    src_mapped.0,
                                    0,
                                );
                                if signed_ext {
                                    crec.flags |= inst_flags::SIGNED;
                                }
                                let lo_v = func.alloc_inst(
                                    crec,
                                    if signed_ext { i64_ty } else { u64_ty },
                                    ValueFact::Unknown,
                                );
                                new_insts.push(lo_v);
                                lo_v
                            };
                            let hi = if signed_ext {
                                let c63 = alloc_const_u64(func, 63, &mut new_insts);
                                let mut srec = InstRec::new(
                                    Opcode::BinOp,
                                    AliasDomain::NONE,
                                    encode_binop(BinaryOp::Shr),
                                    lo.0,
                                    c63.0,
                                );
                                srec.flags |= inst_flags::SIGNED;
                                let hv = func.alloc_inst(srec, i64_ty, ValueFact::Unknown);
                                new_insts.push(hv);
                                hv
                            } else {
                                alloc_const_u64(func, 0, &mut new_insts)
                            };
                            stats.ops_legalized += 1;
                            Some((lo, hi))
                        }
                        // 128-bit signedness transmute (`u128 as i128` / `i128 as u128`).
                        (Some((128, _)), Some((128, _))) => {
                            pair_map.get(&src).copied().inspect(|_| {
                                stats.ops_legalized += 1;
                            })
                        }
                        _ => None,
                    }
                }
                Opcode::UnaryOp if decode_unop(rec.aux) == UnaryOp::Not => {
                    if let Some(&(lo, hi)) = pair_map.get(&ValueId(rec.a)) {
                        let nlo = func.alloc_inst(
                            InstRec::new(
                                Opcode::UnaryOp,
                                AliasDomain::NONE,
                                encode_unop(UnaryOp::Not),
                                lo.0,
                                0,
                            ),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        let nhi = func.alloc_inst(
                            InstRec::new(
                                Opcode::UnaryOp,
                                AliasDomain::NONE,
                                encode_unop(UnaryOp::Not),
                                hi.0,
                                0,
                            ),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        new_insts.push(nlo);
                        new_insts.push(nhi);
                        stats.ops_legalized += 1;
                        Some((nlo, nhi))
                    } else {
                        None
                    }
                }
                Opcode::Select => {
                    let cond = sub(ValueId(rec.aux));
                    if let (Some((tlo, thi)), Some((elo, ehi))) = (
                        pair_map.get(&ValueId(rec.a)).copied(),
                        pair_map.get(&ValueId(rec.b)).copied(),
                    ) {
                        let lo = func.alloc_inst(
                            InstRec::new(Opcode::Select, AliasDomain::NONE, cond.0, tlo.0, elo.0),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        let hi = func.alloc_inst(
                            InstRec::new(Opcode::Select, AliasDomain::NONE, cond.0, thi.0, ehi.0),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        new_insts.push(lo);
                        new_insts.push(hi);
                        stats.ops_legalized += 1;
                        Some((lo, hi))
                    } else {
                        None
                    }
                }
                Opcode::Load => {
                    let addr = sub(ValueId(rec.a));
                    if let Some(off_hi) = rec.aux.checked_add(8) {
                        let lo = func.alloc_inst(
                            InstRec::new(Opcode::Load, rec.alias, rec.aux, addr.0, 0),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        let hi = func.alloc_inst(
                            InstRec::new(Opcode::Load, rec.alias, off_hi, addr.0, 0),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        new_insts.push(lo);
                        new_insts.push(hi);
                        stats.ops_legalized += 1;
                        Some((lo, hi))
                    } else {
                        None
                    }
                }
                Opcode::Store => {
                    let addr = sub(ValueId(rec.a));
                    let val = ValueId(rec.b);
                    if let (Some((lo, hi)), Some(off_hi)) =
                        (pair_map.get(&val).copied(), rec.aux.checked_add(8))
                    {
                        let s0 = func.alloc_inst(
                            InstRec::new(Opcode::Store, rec.alias, rec.aux, addr.0, lo.0),
                            unit_ty,
                            ValueFact::Unknown,
                        );
                        let s1 = func.alloc_inst(
                            InstRec::new(Opcode::Store, rec.alias, off_hi, addr.0, hi.0),
                            unit_ty,
                            ValueFact::Unknown,
                        );
                        new_insts.push(s0);
                        new_insts.push(s1);
                        func.insts[v.index()].mark_dead();
                        stats.ops_legalized += 1;
                        continue;
                    }
                    None
                }
                Opcode::BinOp => {
                    let op = decode_binop(rec.aux);
                    let lhs = ValueId(rec.a);
                    let rhs = ValueId(rec.b);
                    match op {
                        BinaryOp::BitAnd
                        | BinaryOp::BitOr
                        | BinaryOp::BitOrDisjoint
                        | BinaryOp::BitXor => {
                            if let (Some((alo, ahi)), Some((blo, bhi))) =
                                (pair_map.get(&lhs).copied(), pair_map.get(&rhs).copied())
                            {
                                let enc = encode_binop(op);
                                let lo = func.alloc_inst(
                                    InstRec::new(Opcode::BinOp, AliasDomain::NONE, enc, alo.0, blo.0),
                                    u64_ty,
                                    ValueFact::Unknown,
                                );
                                let hi = func.alloc_inst(
                                    InstRec::new(Opcode::BinOp, AliasDomain::NONE, enc, ahi.0, bhi.0),
                                    u64_ty,
                                    ValueFact::Unknown,
                                );
                                new_insts.push(lo);
                                new_insts.push(hi);
                                stats.ops_legalized += 1;
                                Some((lo, hi))
                            } else {
                                None
                            }
                        }
                        BinaryOp::Eq | BinaryOp::Ne => {
                            if let (Some((alo, ahi)), Some((blo, bhi))) =
                                (pair_map.get(&lhs).copied(), pair_map.get(&rhs).copied())
                            {
                                let x0 = func.alloc_inst(
                                    InstRec::new(
                                        Opcode::BinOp,
                                        AliasDomain::NONE,
                                        encode_binop(BinaryOp::BitXor),
                                        alo.0,
                                        blo.0,
                                    ),
                                    u64_ty,
                                    ValueFact::Unknown,
                                );
                                let x1 = func.alloc_inst(
                                    InstRec::new(
                                        Opcode::BinOp,
                                        AliasDomain::NONE,
                                        encode_binop(BinaryOp::BitXor),
                                        ahi.0,
                                        bhi.0,
                                    ),
                                    u64_ty,
                                    ValueFact::Unknown,
                                );
                                let orv = func.alloc_inst(
                                    InstRec::new(
                                        Opcode::BinOp,
                                        AliasDomain::NONE,
                                        encode_binop(BinaryOp::BitOr),
                                        x0.0,
                                        x1.0,
                                    ),
                                    u64_ty,
                                    ValueFact::Unknown,
                                );
                                new_insts.push(x0);
                                new_insts.push(x1);
                                new_insts.push(orv);
                                let zero = alloc_const_u64(func, 0, &mut new_insts);
                                let cmp = func.alloc_inst(
                                    InstRec::new(
                                        Opcode::BinOp,
                                        AliasDomain::NONE,
                                        encode_binop(op),
                                        orv.0,
                                        zero.0,
                                    ),
                                    bool_ty,
                                    ValueFact::Unknown,
                                );
                                new_insts.push(cmp);
                                val_remap.insert(v, cmp);
                                func.insts[v.index()].mark_dead();
                                stats.ops_legalized += 1;
                                continue;
                            }
                            None
                        }
                        BinaryOp::Shr | BinaryOp::ShrUnchecked => {
                            if let (Some((alo, ahi)), Some(shift_raw)) =
                                (pair_map.get(&lhs).copied(), const_shift_amt(func, rhs))
                            {
                                let k = (shift_raw & 127) as u64;
                                let signed = rec.is_signed();
                                let hi_ty = if signed { i64_ty } else { u64_ty };
                                let pair = if k == 0 {
                                    (alo, ahi)
                                } else if k == 64 {
                                    let new_hi = if signed {
                                        let c63 = alloc_const_u64(func, 63, &mut new_insts);
                                        let mut r = InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::Shr),
                                            ahi.0,
                                            c63.0,
                                        );
                                        r.flags |= inst_flags::SIGNED;
                                        let hv = func.alloc_inst(r, i64_ty, ValueFact::Unknown);
                                        new_insts.push(hv);
                                        hv
                                    } else {
                                        alloc_const_u64(func, 0, &mut new_insts)
                                    };
                                    (ahi, new_hi)
                                } else if k < 64 {
                                    let ck = alloc_const_u64(func, k, &mut new_insts);
                                    let c64mk = alloc_const_u64(func, 64 - k, &mut new_insts);
                                    let lo_part = func.alloc_inst(
                                        InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::Shr),
                                            alo.0,
                                            ck.0,
                                        ),
                                        u64_ty,
                                        ValueFact::Unknown,
                                    );
                                    let hi_carry = func.alloc_inst(
                                        InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::Shl),
                                            ahi.0,
                                            c64mk.0,
                                        ),
                                        u64_ty,
                                        ValueFact::Unknown,
                                    );
                                    let new_lo = func.alloc_inst(
                                        InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::BitOr),
                                            lo_part.0,
                                            hi_carry.0,
                                        ),
                                        u64_ty,
                                        ValueFact::Unknown,
                                    );
                                    let mut hrec = InstRec::new(
                                        Opcode::BinOp,
                                        AliasDomain::NONE,
                                        encode_binop(BinaryOp::Shr),
                                        ahi.0,
                                        ck.0,
                                    );
                                    if signed {
                                        hrec.flags |= inst_flags::SIGNED;
                                    }
                                    let new_hi = func.alloc_inst(hrec, hi_ty, ValueFact::Unknown);
                                    new_insts.push(lo_part);
                                    new_insts.push(hi_carry);
                                    new_insts.push(new_lo);
                                    new_insts.push(new_hi);
                                    (new_lo, new_hi)
                                } else {
                                    let ck = alloc_const_u64(func, k - 64, &mut new_insts);
                                    let mut lrec = InstRec::new(
                                        Opcode::BinOp,
                                        AliasDomain::NONE,
                                        encode_binop(BinaryOp::Shr),
                                        ahi.0,
                                        ck.0,
                                    );
                                    if signed {
                                        lrec.flags |= inst_flags::SIGNED;
                                    }
                                    let new_lo = func.alloc_inst(lrec, hi_ty, ValueFact::Unknown);
                                    new_insts.push(new_lo);
                                    let new_hi = if signed {
                                        let c63 = alloc_const_u64(func, 63, &mut new_insts);
                                        let mut r = InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::Shr),
                                            ahi.0,
                                            c63.0,
                                        );
                                        r.flags |= inst_flags::SIGNED;
                                        let hv = func.alloc_inst(r, i64_ty, ValueFact::Unknown);
                                        new_insts.push(hv);
                                        hv
                                    } else {
                                        alloc_const_u64(func, 0, &mut new_insts)
                                    };
                                    (new_lo, new_hi)
                                };
                                stats.ops_legalized += 1;
                                Some(pair)
                            } else {
                                None
                            }
                        }
                        BinaryOp::Shl | BinaryOp::ShlUnchecked => {
                            if let (Some((alo, ahi)), Some(shift_raw)) =
                                (pair_map.get(&lhs).copied(), const_shift_amt(func, rhs))
                            {
                                let k = (shift_raw & 127) as u64;
                                let pair = if k == 0 {
                                    (alo, ahi)
                                } else if k == 64 {
                                    let z = alloc_const_u64(func, 0, &mut new_insts);
                                    (z, alo)
                                } else if k < 64 {
                                    let ck = alloc_const_u64(func, k, &mut new_insts);
                                    let c64mk = alloc_const_u64(func, 64 - k, &mut new_insts);
                                    let new_lo = func.alloc_inst(
                                        InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::Shl),
                                            alo.0,
                                            ck.0,
                                        ),
                                        u64_ty,
                                        ValueFact::Unknown,
                                    );
                                    let hi_part = func.alloc_inst(
                                        InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::Shl),
                                            ahi.0,
                                            ck.0,
                                        ),
                                        u64_ty,
                                        ValueFact::Unknown,
                                    );
                                    let lo_carry = func.alloc_inst(
                                        InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::Shr),
                                            alo.0,
                                            c64mk.0,
                                        ),
                                        u64_ty,
                                        ValueFact::Unknown,
                                    );
                                    let new_hi = func.alloc_inst(
                                        InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::BitOr),
                                            hi_part.0,
                                            lo_carry.0,
                                        ),
                                        u64_ty,
                                        ValueFact::Unknown,
                                    );
                                    new_insts.push(new_lo);
                                    new_insts.push(hi_part);
                                    new_insts.push(lo_carry);
                                    new_insts.push(new_hi);
                                    (new_lo, new_hi)
                                } else {
                                    let ck = alloc_const_u64(func, k - 64, &mut new_insts);
                                    let z = alloc_const_u64(func, 0, &mut new_insts);
                                    let new_hi = func.alloc_inst(
                                        InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::Shl),
                                            alo.0,
                                            ck.0,
                                        ),
                                        u64_ty,
                                        ValueFact::Unknown,
                                    );
                                    new_insts.push(new_hi);
                                    (z, new_hi)
                                };
                                stats.ops_legalized += 1;
                                Some(pair)
                            } else {
                                None
                            }
                        }
                        _ => None,
                    }
                }
                _ => None,
            };

            if let Some((lo, hi)) = produced_pair {
                pair_map.insert(v, (lo, hi));
                func.insts[v.index()].mark_dead();
                if needs_packed.contains(&v) {
                    let packed = func.alloc_inst(
                        InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, lo.0, hi.0),
                        ty,
                        ValueFact::Unknown,
                    );
                    new_insts.push(packed);
                    val_remap.insert(v, packed);
                }
            } else {
                // Fallback: keep original instruction (remapping operands).
                remap_single_inst(func, v, &val_remap);
                new_insts.push(v);
                if needs_split.contains(&v) && !pair_map.contains_key(&v) {
                    let pair = emit_extract_pair(func, v, &mut new_insts);
                    pair_map.insert(v, pair);
                }
            }
        }

        // If `Terminator::Branch` tests a 128-bit integer directly (`cond != 0`), lower its
        // condition to 64-bit `BitOr(lo, hi)` so all 128 bits are tested and `cond` is never dead!
        if let Terminator::Branch { cond, .. } = func.blocks[bb.index()].term
            && let Some(&(lo, hi)) = pair_map.get(&cond)
        {
            let orv = func.alloc_inst(
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::BitOr),
                    lo.0,
                    hi.0,
                ),
                u64_ty,
                ValueFact::Unknown,
            );
            new_insts.push(orv);
            if let Terminator::Branch { cond: c_mut, .. } = &mut func.blocks[bb.index()].term {
                *c_mut = orv;
            }
            stats.ops_legalized += 1;
        }
        func.blocks[bb.index()].insts = new_insts;
        remap_term(func, bb, &val_remap);
    }

    if stats.ops_legalized > 0 {
        func.recompute_uses();
    }
    stats
}

fn can_legalize_inst(func: &Function, v: ValueId) -> bool {
    let rec = func.inst(v);
    if rec.is_dead() {
        return false;
    }
    let dst_128 = matches!(func.scalar_int_info(func.ty(v)), Some((128, _)));
    match rec.op {
        Opcode::Const => dst_128 && matches!(func.consts[rec.aux as usize], ConstData::Scalar(_)),
        Opcode::Copy | Opcode::PackWords | Opcode::Select => dst_128,
        Opcode::ExtractWord => {
            matches!(func.scalar_int_info(func.ty(ValueId(rec.a))), Some((128, _)))
        }
        Opcode::Cast if decode_cast(rec.aux) == CastKind::IntToInt => {
            let src_info = func.scalar_int_info(func.ty(ValueId(rec.a)));
            let dst_info = func.scalar_int_info(func.ty(v));
            matches!(
                (src_info, dst_info),
                (Some((128, _)), Some((1..=128, _))) | (Some((1..=64, _)), Some((128, _)))
            )
        }
        Opcode::UnaryOp => dst_128 && decode_unop(rec.aux) == UnaryOp::Not,
        Opcode::Load => dst_128 && rec.aux.checked_add(8).is_some(),
        Opcode::Store => {
            matches!(func.scalar_int_info(func.ty(ValueId(rec.b))), Some((128, _)))
                && rec.aux.checked_add(8).is_some()
        }
        Opcode::BinOp => {
            let lhs_128 = matches!(func.scalar_int_info(func.ty(ValueId(rec.a))), Some((128, _)));
            if !lhs_128 {
                return false;
            }
            match decode_binop(rec.aux) {
                BinaryOp::BitAnd
                | BinaryOp::BitOr
                | BinaryOp::BitOrDisjoint
                | BinaryOp::BitXor
                | BinaryOp::Eq
                | BinaryOp::Ne => true,
                BinaryOp::Shl
                | BinaryOp::ShlUnchecked
                | BinaryOp::Shr
                | BinaryOp::ShrUnchecked => const_shift_amt(func, ValueId(rec.b)).is_some(),
                _ => false,
            }
        }
        _ => false,
    }
}

fn const_shift_amt(func: &Function, v: ValueId) -> Option<u128> {
    if let ValueFact::Const(c) = func.fact(v) {
        return Some(u128::from(c));
    }
    let rec = func.inst(v);
    if rec.op == Opcode::Const
        && let ConstData::Scalar(c) = func.consts[rec.aux as usize]
    {
        return Some(c);
    }
    None
}

fn remap_single_inst(func: &mut Function, v: ValueId, map: &HashMap<ValueId, ValueId>) {
    if map.is_empty() {
        return;
    }
    let sub = |raw: u32| -> u32 {
        let mut cur = ValueId(raw);
        while let Some(&nv) = map.get(&cur) {
            if nv == cur {
                break;
            }
            cur = nv;
        }
        cur.0
    };
    let rec = func.insts[v.index()];
    if rec.op.uses_extra_slice() {
        let start = rec.a as usize;
        let end = start + rec.b as usize;
        for slot in &mut func.extra[start..end] {
            *slot = sub(*slot);
        }
    } else {
        let r = &mut func.insts[v.index()];
        match r.op {
            Opcode::Select => {
                r.aux = sub(r.aux);
                r.a = sub(r.a);
                r.b = sub(r.b);
            }
            Opcode::BinOp
            | Opcode::CheckedBinOp
            | Opcode::UpdateField
            | Opcode::MakeSlice
            | Opcode::PackWords
            | Opcode::IndexAddr
            | Opcode::Store
            | Opcode::BoundsCheck
            | Opcode::HeapAlloc
            | Opcode::HeapFree => {
                r.a = sub(r.a);
                r.b = sub(r.b);
            }
            Opcode::Copy
            | Opcode::Opaque
            | Opcode::Cast
            | Opcode::UnaryOp
            | Opcode::Field
            | Opcode::Discriminant
            | Opcode::VariantPayload
            | Opcode::SlicePtr
            | Opcode::SliceLen
            | Opcode::FieldAddr
            | Opcode::Load
            | Opcode::ExtractWord
            | Opcode::Assume
            | Opcode::Escape => {
                r.a = sub(r.a);
            }
            _ => {}
        }
    }
}

fn remap_term(func: &mut Function, bb: BlockId, map: &HashMap<ValueId, ValueId>) {
    if map.is_empty() {
        return;
    }
    let remap_range = |func: &mut Function, range: RangeU32| {
        let start = range.start as usize;
        let end = start + range.len as usize;
        for slot in &mut func.edge_args[start..end] {
            if let Some(&nv) = map.get(slot) {
                *slot = nv;
            }
        }
    };
    let term = func.blocks[bb.index()].term.clone();
    match term {
        Terminator::Goto(t) => remap_range(func, t.args),
        Terminator::Branch {
            cond,
            then_target,
            else_target,
        } => {
            if let Some(&nc) = map.get(&cond)
                && let Terminator::Branch { cond: c_mut, .. } =
                    &mut func.blocks[bb.index()].term
            {
                *c_mut = nc;
            }
            remap_range(func, then_target.args);
            remap_range(func, else_target.args);
        }
        Terminator::Switch {
            discriminant,
            cases,
            otherwise,
        } => {
            if let Some(&nd) = map.get(&discriminant)
                && let Terminator::Switch {
                    discriminant: d_mut,
                    ..
                } = &mut func.blocks[bb.index()].term
            {
                *d_mut = nd;
            }
            for &(_, t) in &cases {
                remap_range(func, t.args);
            }
            remap_range(func, otherwise.args);
        }
        Terminator::Return(Some(rv)) => {
            if let Some(&nrv) = map.get(&rv) {
                func.blocks[bb.index()].term = Terminator::Return(Some(nrv));
            }
        }
        _ => {}
    }
}
