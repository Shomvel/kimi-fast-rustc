use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::ir::{InstRec, RangeU32, StackSlotDecl, ValueFact, inst_flags};
use kfrc_cfg_ir::verify::verify_function;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Case {
    Direct,
    Delayed,
    ClobberHit,
    ClobberJoin,
    Pinned,
    WrongOffset,
    MayStoreInvalid,
    SharedCheck,
    OtherEntry,
    Partial,
}

fn check(case: Case, op: BinaryOp) {
    let mut types = RecordedTypes::new();
    let byte = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let buf = types.intern(
        TypeShape::Array {
            element: byte,
            length: 2,
        },
        Some(SizeAlign { size: 2, align: 1 }),
    );
    let ptr = types.intern(
        TypeShape::PlaceAddress { pointee: buf },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bit = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let unit = types.intern_shape(TypeShape::Unit);
    let double = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W16,
            signed: false,
        },
        Some(SizeAlign { size: 2, align: 2 }),
    );
    let word = if case == Case::Partial { double } else { byte };
    let mut f = Function::new(
        "cache_entry",
        FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        types,
    );
    let old = f.add_param(word, ValueFact::Unknown, 0);
    let new = f.add_param(
        byte,
        ValueFact::UnsignedRange {
            min: 0,
            max: if case == Case::MayStoreInvalid {
                16
            } else {
                15
            },
        },
        0,
    );
    let [entry, from, init, join, hit, fail] = std::array::from_fn(|_| f.new_block());
    let local = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl {
        ty: buf,
        size: 2,
        align: 1,
        alias: local,
        is_indirect_ret: false,
    });
    let addr = f.append_inst(
        entry,
        InstRec::new(Opcode::SlotAddr, local, slot.0, 0, 0),
        ptr,
        ValueFact::Unknown,
    );
    let k = crate::reducers::emit_scalar_const(&mut f, entry, 16, word);
    let err = crate::reducers::emit_scalar_const(&mut f, entry, 99, word);
    let store = |f: &mut Function, bb, off, val: ValueId| {
        f.append_inst(
            bb,
            InstRec::new(Opcode::Store, local, off, addr.0, val.0),
            unit,
            ValueFact::Unknown,
        )
    };
    let edge = |block| JumpTarget {
        block,
        args: RangeU32::default(),
    };
    store(&mut f, entry, 0, old);
    let route = f.append_inst(
        entry,
        InstRec::binop(BinaryOp::Eq, false, old.0, k.0),
        bit,
        ValueFact::Unknown,
    );
    let delayed = matches!(case, Case::Delayed | Case::ClobberJoin | Case::SharedCheck);
    let check = if delayed { f.new_block() } else { join };
    let branch = |cond, yes, no| Terminator::Branch {
        cond,
        then_target: edge(yes),
        else_target: edge(no),
    };
    f.set_term(
        entry,
        match case {
            Case::OtherEntry => branch(route, from, join),
            Case::SharedCheck => branch(route, from, check),
            _ => Terminator::Goto(edge(from)),
        },
    );
    let load = |f: &mut Function, bb| {
        let mut r = InstRec::new(Opcode::Load, local, 0, addr.0, 0);
        if case == Case::Pinned && bb == check {
            r.flags |= inst_flags::PINNED;
        }
        f.append_inst(bb, r, word, ValueFact::Unknown)
    };
    let val = load(&mut f, from);
    if case == Case::ClobberHit {
        store(&mut f, from, 0, k);
    }
    let cond = f.append_inst(
        from,
        InstRec::binop(op, false, k.0, val.0),
        bit,
        ValueFact::Unknown,
    );
    f.set_term(
        from,
        if op == BinaryOp::Eq {
            branch(cond, init, join)
        } else {
            branch(cond, join, init)
        },
    );
    store(&mut f, init, u32::from(case == Case::WrongOffset), new);
    f.set_term(init, Terminator::Goto(edge(join)));
    if delayed {
        if case == Case::ClobberJoin {
            store(&mut f, join, 0, k);
        }
        f.set_term(join, branch(route, check, fail));
    }
    let reloaded = load(&mut f, check);
    let ok = f.append_inst(
        check,
        InstRec::binop(BinaryOp::Ne, false, reloaded.0, k.0),
        bit,
        ValueFact::Unknown,
    );
    f.set_term(check, branch(ok, hit, fail));
    f.set_term(hit, Terminator::Return(Some(reloaded)));
    f.set_term(fail, Terminator::Return(Some(err)));
    f.recompute_uses();
    verify_function(&f).unwrap();
    let original = f.clone();
    let positive = matches!(case, Case::Direct | Case::Delayed);
    assert_eq!(fold(&mut f), positive, "{case:?}");
    if !positive {
        return;
    }
    crate::lowering::post_lir::lir_cleanup(&mut f);
    verify_function(&f).unwrap();
    for x in 0..=255 {
        for y in 0..16 {
            let args = [x, y].map(EvalValue::Scalar);
            let expected = EvalValue::Scalar(if x == 16 {
                y
            } else if delayed {
                99
            } else {
                x
            });
            for func in [&original, &f] {
                assert_eq!(
                    eval_function(func, &args, &Default::default())
                        .unwrap()
                        .value,
                    expected,
                    "{case:?}, {x}, {y}"
                );
            }
        }
    }
}

#[test]
fn reuse_only_valid_cache_entries() {
    for op in [BinaryOp::Eq, BinaryOp::Ne] {
        for case in [
            Case::Direct,
            Case::Delayed,
            Case::ClobberHit,
            Case::ClobberJoin,
            Case::Pinned,
            Case::WrongOffset,
            Case::MayStoreInvalid,
            Case::SharedCheck,
            Case::OtherEntry,
            Case::Partial,
        ] {
            check(case, op);
        }
    }
}
