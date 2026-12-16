use super::*;
use crate::alias::AliasDomain;
use crate::ir::{InstRec, encode_binop, encode_float_intrinsic};
use crate::summary::ShapeKey;
use kfrc_body::{
    BinaryOp, FloatIntrinsic, FunctionAbi, IntegerIntrinsic, IntegerWidth, RecordedTypes, SizeAlign,
};

#[derive(Debug, Clone, Copy)]
enum Operation {
    Saturate,
    Checked,
    Convert,
}

fn program(op: Operation, width: IntegerWidth, signed: bool) -> Function {
    let mut types = RecordedTypes::new();
    let size = u64::from(width.bits(64) / 8);
    let integer = types.intern(
        TypeShape::Int { width, signed },
        Some(SizeAlign { size, align: size }),
    );
    let (arg, result, mode) = match op {
        Operation::Saturate => (integer, integer, PassMode::Direct),
        Operation::Checked => {
            let flag = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
            let pair = types.intern(
                TypeShape::Tuple(vec![integer, flag]),
                Some(SizeAlign {
                    size: 2 * size,
                    align: size,
                }),
            );
            (integer, pair, PassMode::Pair)
        }
        Operation::Convert => {
            let fp = types.intern(
                TypeShape::Float { bits: 64 },
                Some(SizeAlign { size: 8, align: 8 }),
            );
            (fp, integer, PassMode::Direct)
        }
    };
    let abi = FunctionAbi {
        args: vec![PassMode::Direct; 2],
        ret: mode,
        c_variadic: false,
    };
    let mut f = Function::new("typed", abi, result, types);
    let mut a = f.add_param(arg, ValueFact::Unknown, 0);
    let b = f.add_param(arg, ValueFact::Unknown, 0);
    let bb = f.new_block();
    // Meet the merging threshold without introducing any arithmetic that
    // could itself distinguish the two input types.
    for _ in 0..9 {
        a = f.append_inst(
            bb,
            InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, a.0, 0),
            arg,
            ValueFact::Unknown,
        );
    }
    let rec = match op {
        Operation::Saturate => {
            let i = f.add_intrinsic(IntegerIntrinsic::SaturatingSub);
            let (s, n) = f.push_extra(&[a.0, b.0]);
            InstRec::new(Opcode::IntIntrinsic, AliasDomain::NONE, i, s, n)
        }
        Operation::Checked => {
            let mut r = InstRec::new(
                Opcode::CheckedBinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::AddWithOverflow),
                a.0,
                b.0,
            );
            if signed {
                r.flags |= crate::ir::inst_flags::SIGNED;
            }
            r
        }
        Operation::Convert => {
            let (s, n) = f.push_extra(&[a.0]);
            InstRec::new(
                Opcode::FloatIntrinsic,
                AliasDomain::NONE,
                encode_float_intrinsic(FloatIntrinsic::FloatToIntUnchecked),
                s,
                n,
            )
        }
    };
    let value = f.append_inst(bb, rec, result, ValueFact::Unknown);
    f.set_term(bb, Terminator::Return(Some(value)));
    f
}

#[test]
fn splitting_a_shared_constant_can_reject_the_whole_merge() {
    // At 26 instructions one extra argument pays off, but two do not.
    let make = |name: &str, constants: [u64; 2]| {
        let mut f = program(Operation::Saturate, IntegerWidth::W64, false);
        f.symbol = name.into();
        let bb = crate::ir::BlockId(0);
        let mut v = *f.blocks[0].insts.last().unwrap();
        for _ in 0..12 {
            let rec = InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, v.0, 0);
            v = f.append_inst(bb, rec, f.return_ty, ValueFact::Unknown);
        }
        for c in constants {
            let id = f.add_const(crate::ir::ConstData::Scalar(c.into()));
            let rec = InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0);
            let k = f.append_inst(bb, rec, f.return_ty, ValueFact::Const(c));
            let rec = InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Add),
                v.0,
                k.0,
            );
            v = f.append_inst(bb, rec, f.return_ty, ValueFact::Unknown);
        }
        f.set_term(bb, Terminator::Return(Some(v)));
        f
    };
    let order = ["a".to_owned(), "b".to_owned(), "c".to_owned()];
    let mut funcs = HashMap::default();
    funcs.insert(order[0].clone(), make("a", [1, 1]));
    funcs.insert(order[1].clone(), make("b", [2, 2]));
    funcs.insert(order[2].clone(), make("c", [3, 4]));
    let groups = merge_parameterized_functions(&funcs, &order[..2]);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].helper.abi.args.len(), 3);
    assert!(merge_parameterized_functions(&funcs, &order).is_empty());
}

#[test]
fn cache_tracks_parameter_type_even_without_typed_intermediates() {
    let make = |signed| {
        let mut types = RecordedTypes::new();
        let arg = types.intern_shape(TypeShape::Int {
            width: IntegerWidth::W32,
            signed,
        });
        let ret = types.intern_shape(TypeShape::Unit);
        let abi = FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Ignore,
            c_variadic: false,
        };
        let mut f = Function::new("ignore", abi, ret, types);
        f.add_param(arg, ValueFact::Unknown, 0);
        let bb = f.new_block();
        f.set_term(bb, Terminator::Return(None));
        ShapeKey::compute(&f)
    };
    assert_ne!(make(false), make(true));
}

#[test]
fn merging_distinguishes_machine_inputs_and_results() {
    use IntegerWidth::*;
    for op in [Operation::Saturate, Operation::Checked, Operation::Convert] {
        for width in [W8, W16, W32, W64, Pointer] {
            let f = program(op, width, false);
            let view = CanonView::build(&f).unwrap();
            for (other, signed, same) in [
                (width, true, false),
                (if width == W8 { W16 } else { W8 }, false, false),
                (if width == W64 { Pointer } else { width }, false, true),
            ] {
                let g = program(op, other, signed);
                let v = CanonView::build(&g).unwrap();
                assert_eq!(
                    view.skeleton_hash() == v.skeleton_hash(),
                    same,
                    "{op:?} {width:?}"
                );
                assert_eq!(
                    exact_skeleton_diffs(&view, &v).is_some(),
                    same,
                    "{op:?} {width:?}"
                );
                assert_eq!(
                    ShapeKey::compute(&f) == ShapeKey::compute(&g),
                    same,
                    "{op:?} {width:?}"
                );
            }
        }
    }
}
