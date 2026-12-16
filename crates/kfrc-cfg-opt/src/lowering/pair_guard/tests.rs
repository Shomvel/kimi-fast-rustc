use super::*;
use kfrc_body::{
    BinaryOp, CastKind, FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign, TypeShape,
};
use kfrc_cfg_ir::{
    eval::{EvalValue, eval_function},
    ir::{StackSlotDecl, ValueFact, encode_cast, inst_flags},
    verify::verify_function,
};

fn fixture() -> Function {
    let mut types = RecordedTypes::new();
    let word = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let byte = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let pair = types.intern(
        TypeShape::Tuple(vec![word, byte]),
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let record = types.intern(
        TypeShape::Tuple(vec![word, pair]),
        Some(SizeAlign { size: 24, align: 8 }),
    );
    let ptr = types.intern(
        TypeShape::PlaceAddress { pointee: record },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let unit = types.intern_shape(TypeShape::Unit);
    let mut f = Function::new(
        "pair_guard",
        FunctionAbi {
            args: vec![PassMode::Direct; 3],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        types,
    );
    let test = f.add_param(word, ValueFact::Unknown, 0);
    let x = f.add_param(word, ValueFact::Unknown, 0);
    let y = f.add_param(byte, ValueFact::Unknown, 0);
    let [entry, full, empty, join, ok, fail] = [(); 6].map(|_| f.new_block());
    let alias = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl {
        ty: record,
        size: 24,
        align: 8,
        alias,
        is_indirect_ret: false,
    });
    let tag = f.append_inst(
        entry,
        InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
        ptr,
        ValueFact::Unknown,
    );
    let [first, second] = [8, 16].map(|off| {
        f.append_inst(
            entry,
            InstRec::new(Opcode::FieldAddr, alias, off, tag.0, 0),
            ptr,
            ValueFact::Unknown,
        )
    });
    let [zero, one] = [0, 1].map(|k| crate::reducers::emit_scalar_const(&mut f, entry, k, word));
    let edge = |block| JumpTarget {
        block,
        args: Default::default(),
    };
    let br = |cond, a, b| Terminator::Branch {
        cond,
        then_target: edge(a),
        else_target: edge(b),
    };
    f.set_term(entry, br(test, full, empty));
    let merged = f.add_block_param(join, word);
    let packed = f.append_inst(
        full,
        InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, x.0, y.0),
        pair,
        ValueFact::Unknown,
    );
    for (bb, addr, val) in [(full, first, packed), (full, tag, one), (empty, tag, zero)] {
        f.append_inst(
            bb,
            InstRec::new(Opcode::Store, alias, 0, addr.0, val.0),
            unit,
            ValueFact::Unknown,
        );
    }
    for (bb, n) in [(full, one), (empty, zero)] {
        let args = f.push_edge_args(&[n]);
        f.set_term(bb, Terminator::Goto(JumpTarget { block: join, args }));
    }
    let cond = f.append_inst(
        join,
        InstRec::new(Opcode::Load, alias, 0, tag.0, 0),
        word,
        ValueFact::Unknown,
    );
    f.set_term(join, br(cond, ok, fail));
    let [a, b] = [(first, word), (second, byte)].map(|(addr, ty)| {
        f.append_inst(
            ok,
            InstRec::new(Opcode::Load, alias, 0, addr.0, 0),
            ty,
            ValueFact::Unknown,
        )
    });
    let wide = f.append_inst(
        ok,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::IntToInt),
            b.0,
            0,
        ),
        word,
        ValueFact::Unknown,
    );
    let sum = [wide, merged].into_iter().fold(a, |v, w| {
        f.append_inst(
            ok,
            InstRec::binop(BinaryOp::Add, false, v.0, w.0),
            word,
            ValueFact::Unknown,
        )
    });
    f.set_term(ok, Terminator::Return(Some(sum)));
    f.set_term(fail, Terminator::Return(Some(zero)));
    f.analyze_cfg_and_uses();
    f
}

#[test]
fn preserve_both_fields_and_the_independent_exit() {
    let before = fixture();
    let mut after = before.clone();
    assert!(fold(&mut after));
    super::super::post_lir::lir_cleanup(&mut after);
    crate::forward::cleanup_layout_cfg(&mut after);
    after.analyze_cfg_and_uses();
    assert!(
        !after
            .compute_rpo()
            .into_iter()
            .flat_map(|b| &after.blocks[b.index()].insts)
            .any(|&v| {
                let r = after.inst(v);
                !r.is_dead() && matches!(r.op, Opcode::Load | Opcode::Store)
            })
    );
    for f in [&before, &after] {
        verify_function(f).unwrap();
        for t in [0, 1] {
            for x in [0u64, 37, 1 << 63, u64::MAX] {
                for y in 0..=255 {
                    let args = [t, x, y].map(EvalValue::Scalar);
                    let expected = if t == 0 { 0 } else { x.wrapping_add(y + 1) };
                    assert_eq!(
                        eval_function(f, &args, &Default::default()).unwrap().value,
                        EvalValue::Scalar(expected)
                    );
                }
            }
        }
    }
}

#[test]
fn reject_non_private_dispatch_or_modified_layout() {
    for case in 0..11 {
        let mut f = fixture();
        let cond = f.blocks[3].insts[0];
        let param = f.blocks[3].params[0];
        let hi = f.blocks[4].insts[1];
        let some = f.blocks[1].insts[2];
        let none = f.blocks[2].insts[0];
        let payload = f.blocks[1].insts[1];
        let field = ValueId(f.inst(hi).a);
        match case {
            0 => f.inst_mut(hi).flags |= inst_flags::PINNED,
            1 => f.inst_mut(cond).flags |= inst_flags::PINNED,
            2 => f.inst_mut(field).aux = 15,
            3 => f.inst_mut(none).b = f.inst(some).b,
            4 => f.inst_mut(payload).aux = 1,
            5 => f.inst_mut(none).aux = 1,
            6 => f.set_term(BlockId(5), Terminator::Return(Some(param))),
            7 => f.set_term(BlockId(5), Terminator::Return(Some(cond))),
            8 => f.blocks[2].required_features = 1,
            9 => f.blocks[3].is_feature_guard = true,
            10 => f.set_term(BlockId(4), Terminator::Return(Some(cond))),
            _ => unreachable!(),
        }
        assert!(!fold(&mut f), "case {case}");
    }
}
