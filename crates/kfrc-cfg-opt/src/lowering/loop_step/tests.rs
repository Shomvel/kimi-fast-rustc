use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::{
    alias::AliasDomain,
    eval::{EvalValue, eval_function},
    ir::{ConstData, InstRec, ValueFact, inst_flags},
    verify::verify_function,
};

fn sample(k: u64, twice: u64, shared: bool) -> (Function, ValueId, ValueId) {
    let mut types = RecordedTypes::new();
    let ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bit = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let mut f = Function::new(
        "unrolled",
        FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        ty,
        types,
    );
    let [seed, count] = [(); 2].map(|_| f.add_param(ty, ValueFact::Unknown, 0));
    let [entry, head, latch, exit] = [(); 4].map(|_| f.new_block());
    let [one, two, step, double] = [1, 2, k, twice].map(|x| {
        let c = f.add_const(ConstData::Scalar(x.into()));
        f.append_inst(
            entry,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
            ty,
            ValueFact::Const(x),
        )
    });
    let [base, left] = [(); 2].map(|_| f.add_block_param(head, ty));
    let out = f.add_block_param(exit, ty);
    let target = |f: &mut Function, block, args: &[ValueId]| JumpTarget {
        block,
        args: f.push_edge_args(args),
    };
    let start = target(&mut f, head, &[seed, count]);
    f.set_term(entry, Terminator::Goto(start));
    let op = |f: &mut Function, bb, code, a: ValueId, b: ValueId, ty| {
        f.append_inst(
            bb,
            InstRec::binop(code, false, a.0, b.0),
            ty,
            ValueFact::Unknown,
        )
    };
    let first = op(&mut f, head, BinaryOp::Add, step, base, ty);
    let done = op(&mut f, head, BinaryOp::Eq, left, one, bit);
    let early = target(&mut f, exit, &[first]);
    let more = target(&mut f, latch, &[]);
    f.set_term(
        head,
        Terminator::Branch {
            cond: done,
            then_target: early,
            else_target: more,
        },
    );
    let second = op(&mut f, latch, BinaryOp::Add, base, double, ty);
    let rest = op(&mut f, latch, BinaryOp::Sub, left, two, ty);
    let last = op(&mut f, latch, BinaryOp::Eq, left, two, bit);
    let late = target(&mut f, exit, &[second]);
    let back = target(&mut f, head, &[second, rest]);
    f.set_term(
        latch,
        Terminator::Branch {
            cond: last,
            then_target: late,
            else_target: back,
        },
    );
    if shared {
        let ret = f.new_block();
        let end = target(&mut f, ret, &[]);
        f.set_term(
            exit,
            Terminator::Branch {
                cond: done,
                then_target: end,
                else_target: more,
            },
        );
        f.set_term(ret, Terminator::Return(Some(out)));
    } else {
        f.set_term(exit, Terminator::Return(Some(out)));
    }
    f.analyze_cfg_and_uses();
    (f, first, second)
}

#[test]
fn reuse_after_odd_and_even_exits_including_wraparound() {
    for k in [1u64 << 37, (1 << 63) + (1 << 37), u64::MAX - (1 << 40)] {
        let (before, first, second) = sample(k, k.wrapping_mul(2), false);
        let mut after = before.clone();
        assert!(fold(&mut after));
        assert_eq!(after.inst(second).a, first.0);
        super::super::post_lir::lir_cleanup(&mut after);
        for f in [&before, &after] {
            verify_function(f).unwrap();
            for seed in [0u64, 1, 1 << 63, u64::MAX - k, u64::MAX] {
                for n in [1, 2, 3, 4, 17, 32] {
                    let args = [seed, n].map(EvalValue::Scalar);
                    assert_eq!(
                        eval_function(f, &args, &Default::default()).unwrap().value,
                        EvalValue::Scalar(seed.wrapping_add(n.wrapping_mul(k)))
                    );
                }
            }
        }
    }
}

#[test]
fn skip_shared_latches_nonmatching_steps_and_pinned_updates() {
    let k = 1u64 << 42;
    for (a, b, shared) in [(k, 2 * k, true), (k, 2 * k + 1, false), (1, 2, false)] {
        let (mut f, _, _) = sample(a, b, shared);
        verify_function(&f).unwrap();
        assert!(!fold(&mut f));
    }
    for first_leg in [true, false] {
        let (mut f, first, second) = sample(k, 2 * k, false);
        f.inst_mut(if first_leg { first } else { second }).flags |= inst_flags::PINNED;
        assert!(!fold(&mut f));
    }
}
