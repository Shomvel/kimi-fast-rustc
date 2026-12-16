use super::{MemcpyOptStats, run_memcpyopt, run_slot_tag_threading};
use kfrc_body::{BinaryOp, FunctionAbi, IntegerWidth, PassMode, RecordedTypes, TypeShape};
use kfrc_cfg_ir::{
    alias::AliasDomain as D,
    eval::{EvalValue, eval_function},
    ir::*,
    verify::verify_function_strict,
};
#[test]
fn deep_tag_write_supersedes_the_earlier_constant() {
    for depth in [0, 7, 8, 9, 32, 128] {
        for projection in [Opcode::Copy, Opcode::FieldAddr] {
            for write in [Opcode::CopyBytes, Opcode::Store] {
                let mut t = RecordedTypes::new();
                let word = t.intern_shape(TypeShape::Int {
                    width: IntegerWidth::W64,
                    signed: false,
                });
                let boolean = t.intern_shape(TypeShape::Bool);
                let ptr = t.intern_shape(TypeShape::PlaceAddress { pointee: word });
                let unit = t.intern_shape(TypeShape::Unit);
                let mut f = Function::new(
                    "tag",
                    FunctionAbi {
                        args: vec![PassMode::Direct],
                        ret: PassMode::Direct,
                        c_variadic: false,
                    },
                    word,
                    t,
                );
                let flag = f.add_param(boolean, ValueFact::Unknown, 0);
                let [entry, left, right, join, yes, no] = [(); 6].map(|_| f.new_block());
                let [tag, src] = [0, 1].map(|i| {
                    let alias = D::local(i);
                    let sid = f.add_slot(StackSlotDecl {
                        ty: word,
                        size: 8,
                        align: 8,
                        alias,
                        is_indirect_ret: false,
                    });
                    f.append_inst(
                        entry,
                        InstRec::new(Opcode::SlotAddr, alias, sid.0, 0, 0),
                        ptr,
                        ValueFact::NonNull,
                    )
                });
                let [zero, one, len] = [0, 1, 8].map(|x| {
                    let id = f.add_const(ConstData::Scalar(x));
                    f.append_inst(
                        entry,
                        InstRec::new(Opcode::Const, D::NONE, id.0, 0, 0),
                        word,
                        ValueFact::Const(x as u64),
                    )
                });
                let jt = |block| JumpTarget {
                    block,
                    args: RangeU32::EMPTY,
                };
                let branch = |cond, a, b| Terminator::Branch {
                    cond,
                    then_target: jt(a),
                    else_target: jt(b),
                };
                let store = |f: &mut Function, bb, p: ValueId, val: ValueId| {
                    f.append_inst(
                        bb,
                        InstRec::new(Opcode::Store, f.ptr_access_alias(p), 0, p.0, val.0),
                        unit,
                        ValueFact::Unknown,
                    );
                };
                f.set_term(entry, branch(flag, left, right));
                store(&mut f, left, tag, zero);
                store(&mut f, left, src, one);
                let mut p = tag;
                for _ in 0..depth {
                    p = f.append_inst(
                        left,
                        InstRec::new(projection, D::local(0), 0, p.0, 0),
                        ptr,
                        ValueFact::NonNull,
                    );
                }
                if write == Opcode::Store {
                    store(&mut f, left, p, one);
                } else {
                    let (a, b) = f.push_extra(&[p.0, src.0, len.0]);
                    f.append_inst(
                        left,
                        InstRec::new(Opcode::CopyBytes, D::local(0), 1, a, b),
                        unit,
                        ValueFact::Unknown,
                    );
                }
                f.set_term(left, Terminator::Goto(jt(join)));
                store(&mut f, right, tag, zero);
                f.set_term(right, Terminator::Goto(jt(join)));
                let x = f.append_inst(
                    join,
                    InstRec::new(Opcode::Load, D::local(0), 0, tag.0, 0),
                    word,
                    ValueFact::Unknown,
                );
                let eq = f.append_inst(
                    join,
                    InstRec::new(
                        Opcode::BinOp,
                        D::NONE,
                        encode_binop(BinaryOp::Eq),
                        x.0,
                        one.0,
                    ),
                    boolean,
                    ValueFact::Unknown,
                );
                f.set_term(join, branch(eq, yes, no));
                f.set_term(yes, Terminator::Return(Some(one)));
                f.set_term(no, Terminator::Return(Some(zero)));
                f.analyze_cfg_and_uses();

                let before = f.clone();
                let mut direct = before.clone();
                let mut stats = MemcpyOptStats::default();
                assert!(run_slot_tag_threading(&mut direct, &mut stats));
                assert!(stats.tags_threaded > 0);
                direct.analyze_cfg_and_uses();
                run_memcpyopt(&mut f);
                for g in [&before, &direct, &f] {
                    verify_function_strict(g).unwrap();
                    for flag in [0, 1] {
                        let got = eval_function(g, &[EvalValue::Scalar(flag)], &Default::default())
                            .unwrap();
                        assert_eq!(
                            got.value,
                            EvalValue::Scalar(flag),
                            "{depth} {projection:?} {write:?} {flag}"
                        );
                    }
                }
            }
        }
    }
}
