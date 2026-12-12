use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::ir::{ConstData, JumpTarget, RangeU32, StackSlotDecl, encode_binop};

#[test]
fn producer_requires_distinct_tags_exact_payload_and_no_effects() {
    let mut t = RecordedTypes::new();
    let word = t.intern_shape(TypeShape::Int {
        width: IntegerWidth::W64,
        signed: false,
    });
    let flag = t.intern_shape(TypeShape::Bool);
    let pair = t.intern_shape(TypeShape::Tuple(vec![word, flag]));
    let result = t.intern(
        TypeShape::Adt {
            name: "checked".into(),
        },
        Some(SizeAlign { size: 32, align: 8 }),
    );
    t.record_result_err(result, 1);
    let addr = t.intern_shape(TypeShape::PlaceAddress { pointee: result });
    let unit = t.intern_shape(TypeShape::Unit);
    let mut f = Function::new(
        "produce",
        FunctionAbi {
            args: vec![PassMode::Direct; 3],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        addr,
        t,
    );
    let out = f.add_param(addr, ValueFact::Unknown, 32);
    let x = f.add_param(word, ValueFact::Unknown, 0);
    let y = f.add_param(word, ValueFact::Unknown, 0);
    let [entry, ok, err, join] = [(); 4].map(|_| f.new_block());
    let to = |block| JumpTarget {
        block,
        args: RangeU32::EMPTY,
    };
    let emit = |f: &mut Function, b, ty, op, aux, a, c| {
        f.append_inst(
            b,
            InstRec::new(op, AliasDomain::NONE, aux, a, c),
            ty,
            ValueFact::Unknown,
        )
    };
    let op = encode_binop(BinaryOp::MulWithOverflow);
    let v = emit(&mut f, entry, pair, Opcode::CheckedBinOp, op, x.0, y.0);
    let value = emit(&mut f, entry, word, Opcode::Field, 0, v.0, 0);
    let cond = emit(&mut f, entry, flag, Opcode::Field, 1, v.0, 0);
    let [size, yes, no] = [32, 7, 11].map(|n| {
        let c = f.add_const(ConstData::Scalar(n));
        emit(&mut f, entry, word, Opcode::Const, c.0, 0, 0)
    });
    let slot = f.add_slot(StackSlotDecl {
        ty: result,
        size: 32,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let tmp = emit(&mut f, entry, addr, Opcode::SlotAddr, slot.0, 0, 0);
    f.set_term(
        entry,
        Terminator::Branch {
            cond,
            then_target: to(err),
            else_target: to(ok),
        },
    );
    let write = emit(&mut f, ok, unit, Opcode::Store, 8, out.0, value.0);
    emit(&mut f, ok, unit, Opcode::Store, 0, out.0, yes.0);
    let tag = emit(&mut f, err, unit, Opcode::Store, 0, tmp.0, no.0);
    let (a, b) = f.push_extra(&[out.0, tmp.0, size.0]);
    emit(&mut f, err, unit, Opcode::CopyBytes, 1, a, b);
    for arm in [ok, err] {
        f.set_term(arm, Terminator::Goto(to(join)));
    }
    f.set_term(join, Terminator::Return(Some(out)));
    let mut caller = f.clone();
    let checked = prove(&mut caller, &f).unwrap();
    assert_eq!(checked.ok, 7);
    assert_eq!(checked.tag_only, Some(11));
    // A real error payload must still be produced on the slow edge.
    let mut payload = f.clone();
    let store = emit(&mut payload, err, unit, Opcode::Store, 8, tmp.0, x.0);
    payload.blocks[err.index()].insts.swap(1, 2);
    assert!(prove(&mut caller, &payload).unwrap().tag_only.is_none());
    // The same store is redundant only when it copies an unwritten word
    // from a different, private slot.
    let fresh = payload.add_slot(StackSlotDecl {
        ty: result,
        size: 32,
        align: 8,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });
    let src = emit(&mut payload, entry, addr, Opcode::SlotAddr, fresh.0, 0, 0);
    let load = emit(&mut payload, err, word, Opcode::Load, 8, src.0, 0);
    payload.blocks[err.index()].insts[1..].rotate_right(1);
    payload.inst_mut(store).b = load.0;
    assert_eq!(prove(&mut caller, &payload).unwrap().tag_only, Some(11));
    payload.inst_mut(load).a = tmp.0;
    payload.inst_mut(load).aux = 0;
    assert!(prove(&mut caller, &payload).unwrap().tag_only.is_none());
    let mut collision = f.clone();
    collision.inst_mut(tag).b = yes.0;
    assert!(prove(&mut caller, &collision).is_none());
    let mut other = f.clone();
    other.inst_mut(write).b = x.0;
    assert!(prove(&mut caller, &other).is_none());
    emit(&mut f, ok, unit, Opcode::Opaque, 0, x.0, 0);
    assert!(prove(&mut caller, &f).is_none());
}
