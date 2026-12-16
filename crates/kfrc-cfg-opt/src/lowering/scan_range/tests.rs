use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::{
    alias::AliasDomain,
    eval::{EvalValue, eval_function},
    ir::{ConstData, InstRec, Opcode, RangeU32, inst_flags},
    verify::verify_function,
};

fn to(block: BlockId) -> JumpTarget {
    JumpTarget {
        block,
        args: RangeU32::EMPTY,
    }
}

fn fixture(shape: TypeShape) -> Function {
    let mut types = RecordedTypes::new();
    let size = if shape == TypeShape::Char { 4 } else { 1 };
    let ty = types.intern(
        shape,
        Some(SizeAlign {
            size,
            align: size as _,
        }),
    );
    let bit = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let mut f = Function::new(
        "scan",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        ty,
        types,
    );
    let input = f.add_param(ty, ValueFact::Unknown, 0);
    let [entry, h, eq, other, high, extra, last, incr, a, b, c] = [(); 11].map(|_| f.new_block());
    let [one, two, base, width, second, lo, n, limit] = [1, 2, 10, 5, 60, 80, 17, 150].map(|k| {
        let id = f.add_const(ConstData::Scalar(k));
        f.append_inst(
            entry,
            InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0),
            ty,
            ValueFact::Const(k as u64),
        )
    });
    let key = f.add_block_param(h, ty);
    let args = f.push_edge_args(&[input]);
    f.set_term(entry, Terminator::Goto(JumpTarget { block: h, args }));
    let branch = |cond, y, z| Terminator::Branch {
        cond,
        then_target: to(y),
        else_target: to(z),
    };
    for (bb, k, w, yes, no) in [
        (h, base, width, a, eq),
        (other, second, width, b, high),
        (last, lo, n, incr, c),
    ] {
        let sub = f.append_inst(
            bb,
            InstRec::binop(BinaryOp::Sub, false, key.0, k.0),
            ty,
            ValueFact::Unknown,
        );
        let cmp = f.append_inst(
            bb,
            InstRec::binop(BinaryOp::Le, false, sub.0, w.0),
            bit,
            ValueFact::Unknown,
        );
        f.set_term(bb, branch(cmp, yes, no));
    }
    f.set_term(
        eq,
        Terminator::Switch {
            discriminant: key,
            cases: vec![(50, to(b))],
            otherwise: to(other),
        },
    );
    let gt = f.append_inst(
        high,
        InstRec::binop(BinaryOp::Gt, false, key.0, limit.0),
        bit,
        ValueFact::Unknown,
    );
    f.set_term(high, branch(gt, extra, last));
    f.set_term(extra, Terminator::Goto(to(last)));
    let succ = f.append_inst(
        incr,
        InstRec::binop(BinaryOp::Add, false, key.0, one.0),
        ty,
        ValueFact::Unknown,
    );
    let args = f.push_edge_args(&[succ]);
    f.set_term(incr, Terminator::Goto(JumpTarget { block: h, args }));
    for (block, ret) in [(a, one), (b, two), (c, key)] {
        f.set_term(block, Terminator::Return(Some(ret)));
    }
    f.analyze_cfg_and_uses();
    verify_function(&f).unwrap();
    f
}

const BYTE: TypeShape = TypeShape::Int {
    width: IntegerWidth::W8,
    signed: false,
};

#[test]
fn disjoint_scan_keeps_other_paths_and_all_endpoints() {
    for ty in [BYTE, TypeShape::Char] {
        let wide = ty == TypeShape::Char;
        let mut f = fixture(ty);
        let original = f.clone();
        assert!(fold(&mut f));
        f.analyze_cfg_and_uses();
        verify_function(&f).unwrap();
        assert_eq!(test(&f, BlockId(1)).unwrap().hit.block, BlockId(7));
        for k in (0..=255).chain([256, 0xd7ff, 0xe000, 0x10ffff].into_iter().filter(|_| wide)) {
            let expected = match k {
                10..=15 => 1,
                50 | 60..=65 => 2,
                80..=97 => 98,
                _ => k,
            };
            for g in [&original, &f] {
                assert_eq!(
                    eval_function(g, &[EvalValue::Scalar(k)], &Default::default())
                        .unwrap()
                        .value,
                    EvalValue::Scalar(expected),
                    "{k}"
                );
            }
        }
    }
}

#[test]
fn reject_unsafe_or_non_private_guards() {
    let original = fixture(BYTE);
    for case in 0..16 {
        let mut f = original.clone();
        let a = test(&f, BlockId(1)).unwrap();
        let g = test(&f, BlockId(3)).unwrap();
        let b = test(&f, BlockId(6)).unwrap();
        let replace = |f: &mut Function, index: usize, k| {
            let v = f.blocks[0].insts[index];
            let id = f.add_const(ConstData::Scalar(k));
            f.inst_mut(v).aux = id.0;
            f.set_fact(v, ValueFact::Const(k as u64));
        };
        match case {
            0 => replace(&mut f, 5, 15),  // inclusive overlap
            1 => replace(&mut f, 5, 246), // wrapped interval
            2 => replace(&mut f, 7, 96),  // threshold inside second range
            3 => replace(&mut f, 4, 79),  // intermediate range intersects second
            4 => replace(&mut f, 4, 13),  // intermediate range intersects first
            5 | 6 => {
                if let Terminator::Switch { cases, .. } = &mut f.blocks[2].term {
                    cases[0].0 = if case == 5 { 97 } else { 11 };
                }
            }
            7 => f.inst_mut(b.sub).flags |= inst_flags::PINNED,
            8 => f.inst_mut(g.cmp).flags |= inst_flags::PINNED,
            9 => f.blocks[4].is_feature_guard = true,
            10 => f.blocks[3].required_features = 1,
            11 => f.set_term(a.hit.block, Terminator::Return(Some(a.sub))),
            12 => f.set_term(b.miss.block, Terminator::Return(Some(b.sub))),
            13 => f.set_term(a.hit.block, Terminator::Goto(to(b.block))),
            14 => f.set_term(b.miss.block, Terminator::Goto(to(b.block))),
            15 => {
                f.append_inst(
                    BlockId(2),
                    InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, a.key.0, 0),
                    f.ty(a.key),
                    ValueFact::Unknown,
                );
            }
            _ => unreachable!(),
        }
        // Use counts deliberately still describe the old function.
        assert!(!fold(&mut f), "case {case}");
    }
}
