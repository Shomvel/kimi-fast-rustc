use super::*;
use crate::reducers::plain_target;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign, TypeShape};
use kfrc_cfg_ir::{
    eval::{EvalValue, eval_function},
    ir::{JumpTarget, encode_cast, inst_flags},
    verify::verify_function,
};

fn sample(unchecked: bool) -> Function {
    let mut types = RecordedTypes::new();
    let w = types.intern_int(IntegerWidth::W64, false);
    let bit = types.intern_bool();
    let mut f = Function::new(
        "cursor",
        FunctionAbi::direct(4),
        w,
        types,
    );
    let [base, len, start, choice] = [(); 4].map(|_| f.add_param(w, ValueFact::Unknown, 0));
    let [entry, head, choose, left, right, join, exit] = [(); 7].map(|_| f.new_block());
    let index = f.add_block_param(head, w);
    let next = f.add_block_param(join, w);
    let args = f.push_edge_args(&[start]);
    f.set_term(entry, Terminator::Goto(JumpTarget::new(head, args)));
    let put = |f: &mut Function, b, op, aux, a: ValueId, d: ValueId| {
        f.emit(b, InstRec::new(op, AliasDomain::NONE, aux, a.0, d.0), w)
    };
    let end = put(&mut f, head, Opcode::IndexAddr, 1, base, len);
    let cond = f.emit_binop(head, BinaryOp::Eq, index, start, bit);
    f.set_term(head, Terminator::branch(cond, plain_target(choose), plain_target(exit)));

    f.set_term(choose, Terminator::branch(choice, plain_target(left), plain_target(right)));
    for (p, step) in [(left, 1), (right, 4)] {
        let v = put(&mut f, p, Opcode::FieldAddr, step, base, ValueId(0));
        let args = f.push_edge_args(&[v]);
        f.set_term(p, Terminator::Goto(JumpTarget::new(join, args)));
    }
    let val = put(
        &mut f,
        join,
        Opcode::Cast,
        encode_cast(CastKind::IntToInt),
        next,
        ValueId(0),
    );
    let op = |f: &mut Function, op, x: ValueId, y: ValueId| {
        f.emit_binop(join, op, x, y, w)
    };
    let rest = op(
        &mut f,
        if unchecked {
            BinaryOp::SubUnchecked
        } else {
            BinaryOp::Sub
        },
        end,
        val,
    );
    let delta = op(&mut f, BinaryOp::Sub, len, rest);
    let result = op(&mut f, BinaryOp::Add, index, delta);
    let args = f.push_edge_args(&[result]);
    f.set_term(join, Terminator::Goto(JumpTarget::new(head, args)));
    f.set_term(exit, Terminator::Return(Some(index)));
    f.analyze_cfg_and_uses();
    f
}

#[test]
fn same_distance_across_word_boundaries() {
    for unchecked in [true, false] {
        let before = sample(unchecked);
        let mut after = before.clone();
        assert!(fold(&mut after));
        assert!(after.blocks[5].insts.iter().all(|&v| {
            let r = after.inst(v);
            r.is_dead() || r.op == Opcode::Copy
        }));
        verify_function(&after).unwrap();
        super::super::post_lir::lir_cleanup(&mut after);
        after.analyze_cfg_and_uses();
        assert!(
            after.blocks[5]
                .insts
                .iter()
                .all(|&v| after.inst(v).is_dead())
        );
        for g in [&before, &after] {
            verify_function(g).unwrap();
            for base in [0u64, 1, 1 << 63, u64::MAX - 2, u64::MAX] {
                for len in [0, 1, 3, 4, 99, u64::MAX] {
                    for start in [0u64, 1, u64::MAX - 2, u64::MAX] {
                        for (choice, n) in [(0, 4), (1, 1)] {
                            if unchecked && base.wrapping_add(len) < base.wrapping_add(n) {
                                continue;
                            }
                            let args = [base, len, start, choice].map(EvalValue::Scalar);
                            assert_eq!(
                                eval_function(g, &args, &Default::default()).unwrap().value,
                                EvalValue::Scalar(start.wrapping_add(n))
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn keep_other_bases_live_cursors_and_feature_edges() {
    for mode in 0..9 {
        let mut f = sample(false);
        let end = f.blocks[1].insts[0];
        let field = f.blocks[3].insts[0];
        let param = f.blocks[5].params[0];
        let [cast, rest, delta, sum] = f.blocks[5].insts[..].try_into().unwrap();
        let other = f.param_values[2];
        match mode {
            0 => f.inst_mut(field).a = other.0,
            1 => f.inst_mut(end).aux = 2,
            2 => f.inst_mut(delta).a = other.0,
            3 => f.inst_mut(rest).flags |= inst_flags::PINNED,
            4 => f.inst_mut(cast).flags |= inst_flags::PINNED,
            5 => f.blocks[4].required_features = 1,
            6 => f.inst_mut(sum).flags |= inst_flags::SIGNED,
            7 => f.inst_mut(field).aux = u32::MAX,
            _ => {
                f.emit(
                    BlockId(5),
                    InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, param.0, 0),
                    f.ty(param),
                );
            }
        }
        f.analyze_cfg_and_uses();
        assert!(!fold(&mut f), "case {mode}");
    }
}

fn comparison() -> Function {
    let mut f = sample(false);
    let [entry, left, right, join] = [0, 3, 4, 5].map(BlockId);
    let code = f.types.intern_int(IntegerWidth::W32, false);
    let char_ty = f
        .types
        .intern(TypeShape::Char, Some(SizeAlign { size: 4, align: 4 }));
    let bit = f.types.intern_bool();
    f.abi.args.push(PassMode::Direct);
    let needle = f.add_param(char_ty, ValueFact::Unknown, 0);
    let key = f.add_block_param(join, code);
    let cast = |f: &mut Function, b, kind, x: ValueId, ty| {
        f.emit_cast(b, kind, x, ty)
    };
    let data = f.param_values[0];
    let direct = cast(&mut f, left, CastKind::IntToInt, data, code);
    let other = emit_scalar_const(&mut f, entry, 0x10000, code);
    for (p, value) in [(left, direct), (right, other)] {
        let Terminator::Goto(t) = f.blocks[p.index()].term else {
            unreachable!()
        };
        let args = f.append_edge_arg(t.args, value);
        f.set_term(p, Terminator::Goto(JumpTarget::new(join, args)));
    }
    let ch = cast(&mut f, join, CastKind::Transmute, key, char_ty);
    let cond = f.emit_binop(join, BinaryOp::Eq, needle, ch, bit);
    let Terminator::Goto(yes) = f.blocks[5].term else {
        unreachable!()
    };
    let miss = f.new_block();
    let index = f.blocks[1].params[0];
    let old = f.add_block_param(miss, f.ty(index));
    let args = f.push_edge_args(&[index]);
    f.set_term(join, Terminator::branch(cond, yes, JumpTarget::new(miss, args)));
    f.set_term(miss, Terminator::Return(Some(old)));
    f.analyze_cfg_and_uses();
    assert!(fold(&mut f));
    super::super::post_lir::lir_cleanup(&mut f);
    f
}

#[test]
fn direct_item_advances_only_on_match() {
    let before = comparison();
    let mut after = before.clone();
    assert!(compare::fold(&mut after));
    after.analyze_cfg_and_uses();
    for g in [&before, &after] {
        verify_function(g).unwrap();
        for start in [0u64, u64::MAX - 1, u64::MAX] {
            for direct in [0, 1] {
                for byte in [0, 1, 32, 127, 128, 255] {
                    for needle in [byte, 32, 0x10000, 0x10ffff] {
                        let args = [byte, 8, start, direct, needle].map(EvalValue::Scalar);
                        let (key, step) = if direct == 1 { (byte, 1) } else { (0x10000, 4) };
                        let result = if key == needle {
                            start.wrapping_add(step)
                        } else {
                            start
                        };
                        assert_eq!(
                            eval_function(g, &args, &Default::default()).unwrap().value,
                            EvalValue::Scalar(result)
                        );
                    }
                }
            }
        }
    }
    for case in 0..4 {
        let mut bad = before.clone();
        let Terminator::Goto(t) = bad.blocks[3].term else {
            unreachable!()
        };
        let advance = bad.edge_arg_slice(t.args)[0];
        let local = bad.blocks[5].params[0];
        match case {
            0 => bad.blocks[3].is_feature_guard = true,
            1 => bad.inst_mut(advance).flags |= inst_flags::PINNED,
            _ => {
                let (bb, v) = if case == 2 { (3, advance) } else { (5, local) };
                bad.emit(
                    BlockId(bb),
                    InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, v.0, 0),
                    bad.ty(v),
                );
            }
        }
        bad.analyze_cfg_and_uses();
        assert!(!compare::fold(&mut bad));
    }
}
