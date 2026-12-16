use super::*;
use kfrc_body::{BinaryOp, FunctionAbi, IntegerWidth, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::ir::{ConstData, InstRec, RangeU32, StackSlotDecl, ValueFact, inst_flags};
use kfrc_cfg_ir::verify::verify_function;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Case {
    Plain,
    SuccessReadsLane,
    BranchLane,
    BranchReload,
    SharedTest,
    ForwardArgument,
    ForwardLane,
    Overwrite,
    PinnedLane,
    SharedArm,
    FeatureGuard,
    Reload,
    WriteBeforeReload,
    WriteAfterTest,
    WrongPolarity,
}

// Simulate two constructors feeding the same reload block. The error producer
// supplies caller data; the success producer supplies only the tag.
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
    let mut f = Function::new(
        "stored_guard",
        FunctionAbi::direct(2),
        byte,
        types,
    );
    let route = f.add_param(bit, ValueFact::Unknown, 0);
    let payload = f.add_param(byte, ValueFact::Unknown, 0);
    let [entry, success, failure, join, hit, miss] = std::array::from_fn(|_| f.new_block());
    let local = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl {
        ty: buf,
        size: 2,
        align: 1,
        alias: local,
        is_indirect_ret: false,
    });
    let none = AliasDomain::NONE;
    let addr = f.emit(entry, InstRec::new(Opcode::SlotAddr, local, slot.0, 0, 0), ptr);
    let [k, z] = [4, 0].map(|x| {
        let id = f.add_const(ConstData::Scalar(x));
        f.append_inst(
            entry,
            InstRec::new(Opcode::Const, none, id.0, 0, 0),
            byte,
            ValueFact::Const(x as u64),
        )
    });
    let store = |f: &mut Function, bb, off, val: ValueId| {
        f.emit_store(bb, local, addr, off, val, unit)
    };
    store(&mut f, entry, 1, z);
    let edge = |block| JumpTarget::new(block, RangeU32::default());
    f.set_term(entry, Terminator::branch(route, edge(success), edge(failure)));
    store(&mut f, success, 0, k);
    if case == Case::Overwrite {
        store(&mut f, success, 0, z);
    }
    store(&mut f, failure, 0, z);
    store(&mut f, failure, 1, payload);
    for bb in [success, failure] {
        f.set_term(bb, Terminator::Goto(edge(join)));
    }
    let [tag, lane] = [0, 1].map(|off| {
        let mut r = InstRec::load(local, addr, off);
        if case == Case::PinnedLane && off == 1 {
            r.flags |= inst_flags::PINNED;
        }
        f.emit(join, r, byte)
    });
    let tag = f.emit(join, InstRec::new(Opcode::Copy, none, 0, tag.0, 0), byte);
    let cond = f.emit_binop(join, op, k, tag, bit);
    let carried = matches!(case, Case::ForwardArgument | Case::ForwardLane)
        .then(|| f.add_block_param(hit, byte));
    let mut equal = edge(hit);
    if carried.is_some() {
        equal.args = f.push_edge_args(&[if case == Case::ForwardLane {
            lane
        } else {
            payload
        }]);
    }
    let unequal = edge(miss);
    let (then_target, else_target) = if op == BinaryOp::Eq {
        (equal, unequal)
    } else {
        (unequal, equal)
    };
    f.set_term(join, Terminator::branch(cond, then_target, else_target));
    f.set_term(
        hit,
        if case == Case::SharedArm {
            Terminator::Goto(edge(miss))
        } else {
            Terminator::Return(Some(carried.unwrap_or(if case == Case::SuccessReadsLane {
                lane
            } else {
                k
            })))
        },
    );
    let result = f.emit_binop(miss, BinaryOp::Add, lane, k, byte);
    f.set_term(miss, Terminator::Return(Some(result)));
    verify_function(&f).unwrap();
    let original = f.clone();
    assert_eq!(
        thread(&mut f),
        matches!(case, Case::Plain | Case::ForwardArgument),
        "{case:?}"
    );
    if case == Case::ForwardArgument {
        let Terminator::Goto(target) = f.blocks[success.index()].term else {
            panic!()
        };
        assert_eq!(target.block, hit);
        assert_ne!(target.args, equal.args);
        assert_eq!(f.edge_arg_slice(target.args), &[payload]);
    }
    assert!(matches!(f.blocks[failure.index()].term, Terminator::Goto(t) if t.block == join));
    verify_function(&f).unwrap();
    for route in [0, 1] {
        for data in [0, 1, 37, 251] {
            let args = [route, data].map(EvalValue::Scalar);
            let run = |f| eval_function(f, &args, &Default::default()).unwrap().value;
            assert_eq!(run(&original), run(&f), "{case:?}, {route}, {data}");
        }
    }
}

#[test]
fn only_bypass_the_proven_store_when_skipped_reads_are_unobserved() {
    for op in [BinaryOp::Eq, BinaryOp::Ne] {
        for case in [
            Case::Plain,
            Case::SuccessReadsLane,
            Case::ForwardArgument,
            Case::ForwardLane,
            Case::Overwrite,
            Case::PinnedLane,
            Case::SharedArm,
        ] {
            check(case, op);
        }
    }
}

#[test]
fn thread_only_the_edge_that_supplies_the_known_tag() {
    for op in [BinaryOp::Eq, BinaryOp::Ne] {
        for case in [
            Case::Plain,
            Case::ForwardArgument,
            Case::ForwardLane,
            Case::SuccessReadsLane,
            Case::BranchLane,
            Case::BranchReload,
            Case::SharedTest,
            Case::Overwrite,
            Case::SharedArm,
            Case::FeatureGuard,
            Case::Reload,
            Case::WriteBeforeReload,
            Case::WriteAfterTest,
            Case::WrongPolarity,
        ] {
            check_arguments(case, op);
        }
    }
}

fn check_arguments(case: Case, op: BinaryOp) {
    let mut types = RecordedTypes::new();
    let [word, size] = [IntegerWidth::W64, IntegerWidth::Pointer].map(|width| {
        types.intern(
            TypeShape::Int {
                width,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        )
    });
    let bit = types.intern_bool();
    let mut f = Function::new(
        "scalarized_guard",
        FunctionAbi::direct(2),
        word,
        types,
    );
    let route = f.add_param(bit, ValueFact::Unknown, 0);
    let data = f.add_param(word, ValueFact::Unknown, 0);
    let [entry, fail, join, ok, err] = std::array::from_fn(|_| f.new_block());
    let edge = |block| JumpTarget::empty(block);
    let key = (1u128 << 63) + 5;
    let [tag_in, literal, zero] = [(word, key), (size, key), (word, 0)].map(|(ty, n)| {
        let id = f.add_const(ConstData::Scalar(n));
        f.emit(entry, InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0), ty)
    });
    let tag = f.add_block_param(join, word);
    let payload = f.add_block_param(join, word);
    let branch = matches!(case, Case::BranchLane | Case::BranchReload | Case::SharedTest);
    let mut fast = edge(join);
    fast.args = f.push_edge_args(&[
        if case == Case::Overwrite {
            zero
        } else {
            tag_in
        },
        if branch { data } else { zero },
    ]);
    let mut slow = edge(join);
    let reload = matches!(
        case,
        Case::Reload | Case::BranchReload | Case::WriteBeforeReload | Case::WriteAfterTest | Case::WrongPolarity
    );
    let (route, actual) = if reload {
        let ty = f.types.intern(
            TypeShape::PlaceAddress { pointee: word },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let local = AliasDomain::local(0);
        let slot = f.add_slot(StackSlotDecl {
            ty: word,
            size: 8,
            align: 8,
            alias: local,
            is_indirect_ret: false,
        });
        let addr = f.emit_slot_addr(entry, slot, local, ty);
        let write = |f: &mut Function, bb, v: ValueId| {
            f.emit_store(bb, local, addr, 0, v, word)
        };
        write(&mut f, entry, data);
        let read = InstRec::load(local, addr, 0);
        let before = f.emit(entry, read, size);
        let branch = if case == Case::WrongPolarity {
            BinaryOp::Eq
        } else {
            BinaryOp::Ne
        };
        let tested = f.emit_binop(entry, branch, before, literal, bit);
        if case == Case::WriteBeforeReload {
            write(&mut f, fail, tag_in);
        }
        if case == Case::WriteAfterTest {
            write(&mut f, entry, tag_in);
        }
        let after = f.emit(fail, read, word);
        (tested, after)
    } else {
        (route, data)
    };
    slow.args = f.push_edge_args(&[actual, data]);
    f.set_term(entry, Terminator::branch(route, edge(fail), fast));
    f.blocks[entry.index()].is_feature_guard = case == Case::FeatureGuard;
    f.set_term(fail, Terminator::Goto(slow));
    let cond = f.emit_binop(join, op, tag, literal, bit);
    let mut yes = edge(ok);
    let result = match case {
        Case::ForwardLane | Case::ForwardArgument => {
            yes.args = f.push_edge_args(&[if case == Case::ForwardLane {
                payload
            } else {
                data
            }]);
            f.add_block_param(ok, word)
        }
        Case::SuccessReadsLane => payload,
        _ => tag_in,
    };
    let (then_target, else_target) = if op == BinaryOp::Eq {
        (yes, edge(err))
    } else {
        (edge(err), yes)
    };
    f.set_term(join, Terminator::branch(cond, then_target, else_target));
    f.set_term(
        ok,
        if case == Case::SharedArm {
            Terminator::Goto(edge(err))
        } else {
            Terminator::Return(Some(result))
        },
    );
    let sum = f.emit_binop(err, BinaryOp::Add, tag, payload, word);
    f.set_term(err, Terminator::Return(Some(sum)));
    if branch {
        let nonzero = f.new_block();
        let is_zero = f.new_block();
        f.set_term(ok, Terminator::branch(payload, edge(nonzero), edge(is_zero)));
        f.set_term(nonzero, Terminator::Return(Some(tag_in)));
        f.set_term(is_zero, Terminator::Return(Some(zero)));
        if case == Case::SharedTest {
            f.set_term(err, Terminator::Goto(edge(ok)));
        }
    }
    verify_function(&f).unwrap();
    let original = f.clone();
    let allowed = reload || matches!(case, Case::Plain | Case::ForwardArgument | Case::BranchLane);
    assert_eq!(thread(&mut f), allowed, "{case:?}");
    verify_function(&f).unwrap();
    if allowed {
        let Terminator::Branch {
            then_target,
            else_target,
            ..
        } = f.blocks[entry.index()].term
        else {
            panic!()
        };
        assert_eq!(
            matches!(f.blocks[join.index()].term, Terminator::Goto(t) if t.block==err),
            matches!(case, Case::Reload | Case::BranchReload)
        );
        assert_eq!(then_target, edge(fail));
        assert_eq!(else_target.block, ok);
        if branch {
            assert_eq!(f.edge_arg_slice(else_target.args), &[data]);
            assert_eq!(f.blocks[ok.index()].params.len(), 1);
        }
        if case == Case::ForwardArgument {
            assert_ne!(else_target.args, yes.args);
        }
    }
    for r in [0, 1] {
        for d in [0, 1, 37, key as u64, key as u64 - 1] {
            let args = [r, d].map(EvalValue::Scalar);
            let run = |fun| {
                eval_function(fun, &args, &Default::default())
                    .unwrap()
                    .value
            };
            assert_eq!(run(&original), run(&f), "{case:?}, {r}, {d}");
        }
    }
}
