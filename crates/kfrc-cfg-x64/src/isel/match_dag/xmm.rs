use super::{BlockEffectMap, ConstData, Function, Opcode, ValueId};
use crate::mir::XmmIntLoad;

/// Match only the zero-interleaved unpack chain: unpacking with arbitrary high
/// bytes has different semantics. Every consumed producer must belong to this block.
pub(super) fn match_load(
    func: &Function,
    root: ValueId,
    effects: &BlockEffectMap,
) -> Option<(XmmIntLoad, ValueId, Option<[ValueId; 2]>)> {
    use kfrc_body::Simd128Op as S;
    use kfrc_cfg_ir::ir::decode_simd128;
    if func.vec_width_bits(func.ty(root)) != Some(128) {
        return None;
    }
    let single_local = |v: ValueId| {
        let rec = func.inst(v);
        effects.inst_pos.contains_key(&v) && rec.uses == 1 && !rec.is_dead() && !rec.is_pinned()
    };
    let unpack_zero = |v: ValueId, op| {
        let rec = func.inst(v);
        if rec.op != Opcode::VecBinOp || decode_simd128(rec.aux) != op {
            return None;
        }
        let z = func.inst(ValueId(rec.b));
        (z.op == Opcode::Const && matches!(func.consts[z.aux as usize], ConstData::VecZero))
            .then_some(ValueId(rec.a))
    };
    let (insert, middle) = if func.inst(root).op == Opcode::VecUnary {
        (root, None)
    } else {
        if !func.target_features.has_sse4_1() {
            return None;
        }
        let mid = unpack_zero(root, S::UnpackLo16)?;
        let insert = unpack_zero(mid, S::UnpackLo8)?;
        if !single_local(mid) || !single_local(insert) {
            return None;
        }
        (insert, Some(mid))
    };
    let ir = func.inst(insert);
    if ir.op != Opcode::VecUnary || decode_simd128(ir.aux) != S::ScalarToVecZero {
        return None;
    }
    let load = ValueId(ir.a);
    let lr = func.inst(load);
    if lr.op != Opcode::Load || !single_local(load) {
        return None;
    }
    let kind = match (func.scalar_int_info(func.ty(load))?.0, middle.is_some()) {
        (32, true) => XmmIntLoad::BytesToDwords,
        (32, false) => XmmIntLoad::Dword,
        (64, false) => XmmIntLoad::Qword,
        _ => return None,
    };
    let pos = effects.inst_pos[&load];
    let end = effects.inst_pos[&root];
    (pos < end && effects.mem_safe_between(func, pos, end, lr)).then_some((
        kind,
        load,
        middle.map(|mid| [mid, insert]),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kfrc_body::{
        FunctionAbi, IntegerWidth, PassMode, RecordedTypes, Simd128Op as S, SizeAlign, TypeShape,
    };
    use kfrc_cfg_ir::{
        TargetFeatureSet,
        alias::AliasDomain,
        ir::{InstRec, Terminator, ValueFact, encode_simd_op},
    };

    #[test]
    fn widening_load_requires_sse41_and_no_intervening_write() {
        let mut types = RecordedTypes::new();
        let word = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W32,
                signed: false,
            },
            Some(SizeAlign { size: 4, align: 4 }),
        );
        let unit = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
        let ptr = types.intern(
            TypeShape::RawPointer {
                pointee: word,
                mutability: kfrc_body::Mutability::Mut,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            "widen",
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            word,
            types,
        );
        let vec_ty = f.intern_simd_ty(word, 4);
        let arg = f.add_param(ptr, ValueFact::Unknown, 0);
        let b = f.new_block();
        let z = f.add_const(ConstData::VecZero);
        let v = |f: &mut Function, op, aux, a, rhs, ty| {
            f.append_inst(
                b,
                InstRec::new(op, AliasDomain::NONE, aux, a, rhs),
                ty,
                ValueFact::Unknown,
            )
        };
        let zero = v(&mut f, Opcode::Const, z.0, 0, 0, vec_ty);
        let load = f.append_inst(
            b,
            InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, arg.0, 0),
            word,
            ValueFact::Unknown,
        );
        let insert = v(
            &mut f,
            Opcode::VecUnary,
            encode_simd_op(S::ScalarToVecZero),
            load.0,
            0,
            vec_ty,
        );
        let half = v(
            &mut f,
            Opcode::VecBinOp,
            encode_simd_op(S::UnpackLo8),
            insert.0,
            zero.0,
            vec_ty,
        );
        let lanes = v(
            &mut f,
            Opcode::VecBinOp,
            encode_simd_op(S::UnpackLo16),
            half.0,
            zero.0,
            vec_ty,
        );
        let result = v(
            &mut f,
            Opcode::VecUnary,
            encode_simd_op(S::ExtractLane0),
            lanes.0,
            0,
            word,
        );
        f.blocks[b.index()].term = Terminator::Return(Some(result));
        f.recompute_uses();
        let matched = |f: &Function, root| {
            match_load(f, root, &BlockEffectMap::build(f, &f.blocks[b.index()], &[])).map(|m| m.0)
        };
        f.target_features = TargetFeatureSet::baseline();
        assert_eq!(matched(&f, lanes), None);
        assert_eq!(matched(&f, insert), Some(XmmIntLoad::Dword));
        f.target_features.enable("sse4.1");
        assert_eq!(matched(&f, lanes), Some(XmmIntLoad::BytesToDwords));
        for op in [
            Opcode::Opaque,
            Opcode::BoundsCheck,
            Opcode::StorageDead,
            Opcode::Load,
        ] {
            let mut g = f.clone();
            let mut r = InstRec::new(op, AliasDomain::NONE, 0, arg.0, arg.0);
            r.flags |= kfrc_cfg_ir::ir::inst_flags::PINNED;
            let v = g.alloc_inst(r, word, ValueFact::Unknown);
            g.blocks[b.index()].insts.insert(2, v);
            assert_eq!(matched(&g, lanes), None, "{op:?}");
        }
        let mut g = f.clone();
        g.inst_mut(load).flags |= kfrc_cfg_ir::ir::inst_flags::PINNED;
        let effects = BlockEffectMap::build(&g, &g.blocks[b.index()], &[]);
        assert!(!effects.mem_safe_between(&g, 1, 2, g.inst(load)));
        let mut covered = Default::default();
        super::super::cover_absorbed_chain(&g, &effects, &[load], &mut covered);
        assert!(covered.is_empty());
        let c = f.add_const(ConstData::Scalar(7));
        let val = v(&mut f, Opcode::Const, c.0, 0, 0, word);
        let st = f.append_inst(
            b,
            InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, arg.0, val.0),
            unit,
            ValueFact::Unknown,
        );
        let insts = &mut f.blocks[b.index()].insts;
        insts.truncate(insts.len() - 2);
        insts.splice(2..2, [val, st]);
        assert_eq!(matched(&f, lanes), None);
        assert_eq!(matched(&f, insert), None);
    }
}
