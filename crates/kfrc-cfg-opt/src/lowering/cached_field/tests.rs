use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, RecordedTypes, SizeAlign};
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
    let byte = types.intern_int(IntegerWidth::W8, false);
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
    let bit = types.intern_bool();
    let unit = types.intern_shape(TypeShape::Unit);
    let double = types.intern_int(IntegerWidth::W16, false);
    let word = if case == Case::Partial { double } else { byte };
    let mut f = Function::new(
        "cache_entry",
        FunctionAbi::direct(2),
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
    let addr = f.emit(entry, InstRec::new(Opcode::SlotAddr, local, slot.0, 0, 0), ptr);
    let k = crate::reducers::emit_scalar_const(&mut f, entry, 16, word);
    let err = crate::reducers::emit_scalar_const(&mut f, entry, 99, word);
    let store = |f: &mut Function, bb, off, val: ValueId| {
        f.emit_store(bb, local, addr, off, val, unit)
    };
    let edge = |block| JumpTarget::new(block, RangeU32::default());
    store(&mut f, entry, 0, old);
    let route = f.emit_binop(entry, BinaryOp::Eq, old, k, bit);
    let delayed = matches!(case, Case::Delayed | Case::SharedCheck);
    let check = if delayed { f.new_block() } else { join };
    let branch = |cond, yes, no| Terminator::branch(cond, edge(yes), edge(no));
    f.set_term(
        entry,
        match case {
            Case::OtherEntry => branch(route, from, join),
            Case::SharedCheck => branch(route, from, check),
            _ => Terminator::Goto(edge(from)),
        },
    );
    let load = |f: &mut Function, bb| {
        let mut r = InstRec::load(local, addr, 0);
        if case == Case::Pinned && bb == check {
            r.flags |= inst_flags::PINNED;
        }
        f.emit(bb, r, word)
    };
    let val = load(&mut f, from);
    if case == Case::ClobberHit {
        store(&mut f, from, 0, k);
    }
    let cond = f.emit_binop(from, op, k, val, bit);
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
    if case == Case::ClobberJoin {
        store(&mut f, join, 0, k);
    }
    if delayed {
        f.set_term(join, branch(route, check, fail));
    }
    let reloaded = load(&mut f, check);
    let ok = f.emit_binop(check, BinaryOp::Ne, reloaded, k, bit);
    f.set_term(check, branch(ok, hit, fail));
    f.set_term(hit, Terminator::Return(Some(reloaded)));
    f.set_term(fail, Terminator::Return(Some(err)));
    f.recompute_uses();
    verify_function(&f).unwrap();
    let original = f.clone();
    let positive = case == Case::Direct;
    assert_eq!(fold(&mut f), positive, "{case:?}");
    if !positive {
        return;
    }
    crate::lowering::post_lir::lir_cleanup(&mut f);
    verify_function(&f).unwrap();
    for x in 0..=255 {
        for y in 0..16 {
            let args = [x, y].map(EvalValue::Scalar);
            let expected = EvalValue::Scalar(if x == 16 { y } else { x });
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
