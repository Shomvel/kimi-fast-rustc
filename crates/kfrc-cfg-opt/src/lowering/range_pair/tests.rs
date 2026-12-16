use super::*;
use crate::lowering::post_lir::lir_cleanup;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, TyId};
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{ConstData, InstRec, ValueFact, inst_flags};
use kfrc_cfg_ir::verify::verify_function;

fn fixture() -> (Function, ValueId, TyId) {
    let mut types = RecordedTypes::new();
    let byte = types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W8,
        signed: false,
    });
    let f_abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("byte_predicate", f_abi, byte, types);
    let x = f.add_param(byte, ValueFact::Unknown, 0);
    (f, x, byte)
}

fn constant(f: &mut Function, bb: BlockId, ty: TyId, value: u64) -> ValueId {
    let c = f.add_const(ConstData::Scalar(value.into()));
    f.append_inst(
        bb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
        ty,
        ValueFact::Const(value),
    )
}

fn edge(bb: BlockId) -> JumpTarget {
    JumpTarget {
        block: bb,
        args: Default::default(),
    }
}

fn compare_all_bytes(before: &Function, after: &Function) {
    verify_function(before).unwrap();
    verify_function(after).unwrap();
    for x in 0..=255 {
        let run = |f| {
            eval_function(f, &[EvalValue::Scalar(x)], &Default::default())
                .unwrap()
                .value
        };
        assert_eq!(run(before), run(after), "input {x}");
    }
}

#[test]
fn bypass_only_the_weaker_bound_with_identical_rejections() {
    for (outer, inner, same, expected) in [
        (200, 90, true, true),
        (255, 255, true, true),
        (200, 0, true, true),
        (90, 200, true, false),
        (200, 90, false, false),
    ] {
        let (mut f, x, ty) = fixture();
        let [entry, mid, hit, miss] = std::array::from_fn(|_| f.new_block());
        let a = constant(&mut f, entry, ty, outer);
        let b = constant(&mut f, entry, ty, inner);
        let result = f.add_block_param(miss, ty);
        for (bb, bound, next, arg) in [(entry, a, mid, x), (mid, b, hit, if same { x } else { b })]
        {
            let cond = f.append_inst(
                bb,
                InstRec::binop(BinaryOp::Lt, false, x.0, bound.0),
                ty,
                ValueFact::Unknown,
            );
            let args = f.push_edge_args(&[arg]);
            f.set_term(
                bb,
                Terminator::Branch {
                    cond,
                    then_target: edge(next),
                    else_target: JumpTarget { block: miss, args },
                },
            );
        }
        f.set_term(hit, Terminator::Return(Some(a)));
        f.set_term(miss, Terminator::Return(Some(result)));
        let original = f.clone();
        assert_eq!(fold_nested_bounds(&mut f), expected);
        compare_all_bytes(&original, &f);
    }
}

#[test]
fn comparison_switch_preserves_polarity_and_edge_arguments() {
    for key in [0, 1, 2] {
        for is_comparison in [false, true] {
            let (mut f, x, ty) = fixture();
            let [entry, join] = std::array::from_fn(|_| f.new_block());
            let output = f.add_block_param(join, ty);
            let k = constant(&mut f, entry, ty, 32);
            let d = if is_comparison {
                f.append_inst(
                    entry,
                    InstRec::binop(BinaryOp::Lt, false, x.0, k.0),
                    ty,
                    ValueFact::Unknown,
                )
            } else {
                x
            };
            let if_key = JumpTarget {
                block: join,
                args: f.push_edge_args(&[k]),
            };
            let default = JumpTarget {
                block: join,
                args: f.push_edge_args(&[x]),
            };
            f.set_term(
                entry,
                Terminator::Switch {
                    discriminant: d,
                    cases: vec![(key, if_key)],
                    otherwise: default,
                },
            );
            f.set_term(join, Terminator::Return(Some(output)));
            let before = f.clone();
            lir_cleanup(&mut f);
            assert_eq!(
                matches!(f.blocks[entry.index()].term, Terminator::Branch { .. }),
                is_comparison && key < 2
            );
            compare_all_bytes(&before, &f);
        }
    }
}

#[test]
fn interval_union_preserves_all_bytes_and_skipped_work() {
    for (a, b, n, pinned, unequal_args, expect) in [
        (65, 97, 25, false, false, true),
        (97, 65, 25, false, false, true),
        (0, 128, 127, false, false, true),
        (248, 120, 7, false, false, true),
        (31, 63, 1, false, false, false),
        (64, 99, 8, false, false, false),
        (65, 97, 25, true, false, false),
        (65, 97, 25, false, true, false),
    ] {
        let (mut f, x, ty) = fixture();
        let bit = f.types.intern_shape(TypeShape::Bool);
        let [entry, middle, hit, miss] = std::array::from_fn(|_| f.new_block());
        let output = f.add_block_param(hit, ty);
        let k = constant(&mut f, entry, ty, 17);
        let z = constant(&mut f, entry, ty, 0);
        for (bb, lo, other) in [(entry, a, middle), (middle, b, miss)] {
            let low = constant(&mut f, bb, ty, lo);
            let width = constant(&mut f, bb, ty, n);
            let mut sub = InstRec::binop(BinaryOp::Sub, false, x.0, low.0);
            if pinned && bb == middle {
                sub.flags |= inst_flags::PINNED;
            }
            let off = f.append_inst(bb, sub, ty, ValueFact::Unknown);
            let cond = f.append_inst(
                bb,
                InstRec::binop(BinaryOp::Le, false, off.0, width.0),
                bit,
                ValueFact::Unknown,
            );
            let value = if unequal_args && bb == middle { x } else { k };
            let target = JumpTarget {
                block: hit,
                args: f.push_edge_args(&[value]),
            };
            f.set_term(
                bb,
                Terminator::Branch {
                    cond,
                    then_target: target,
                    else_target: edge(other),
                },
            );
        }
        f.set_term(hit, Terminator::Return(Some(output)));
        f.set_term(miss, Terminator::Return(Some(z)));
        let before = f.clone();
        fold(&mut f);
        assert_eq!(
            f.blocks[entry.index()].insts.len() > before.blocks[entry.index()].insts.len(),
            expect
        );
        compare_all_bytes(&before, &f);
    }
}
