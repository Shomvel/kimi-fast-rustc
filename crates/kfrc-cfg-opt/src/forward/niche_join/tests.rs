use super::*;
use crate::reducers::plain_target;
use kfrc_body::{
    EnumLayout, FieldLayout, FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign,
    TagEncoding,
};
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::verify::verify_function;

const NICHE: u64 = 0x110000;

fn diamond(op: BinaryOp, flipped: bool) -> (Function, ValueId, ValueId, ValueId) {
    let mut types = RecordedTypes::new();
    let layout = Some(SizeAlign { size: 4, align: 4 });
    let word = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: false,
        },
        layout,
    );
    let flag = types.intern_shape(TypeShape::Bool);
    let chr = types.intern(TypeShape::Char, layout);
    let opt = types.intern(
        TypeShape::Adt {
            name: "maybe".into(),
        },
        layout,
    );
    types.enums.insert(
        opt,
        EnumLayout {
            tag: Some(FieldLayout {
                ty: word,
                offset: 0,
            }),
            encoding: TagEncoding::Niche {
                untagged_variant: 1,
                niche_variants: 0..=0,
                niche_start: NICHE.into(),
            },
        },
    );
    let mut f = Function::new(
        "presence",
        FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        types,
    );
    let empty = f.add_param(flag, ValueFact::Unknown, 0);
    let input = f.add_param(chr, ValueFact::Unknown, 0);
    let [entry, none, decode, alt, some, join] = std::array::from_fn(|_| f.new_block());
    f.set_term(
        entry,
        Terminator::Branch {
            cond: empty,
            then_target: plain_target(none),
            else_target: plain_target(decode),
        },
    );
    let k = emit_scalar_const(&mut f, decode, 128, word);
    let test = f.append_inst(
        decode,
        InstRec::binop(BinaryOp::Lt, false, input.0, k.0),
        flag,
        ValueFact::Unknown,
    );
    let other = emit_scalar_const(&mut f, alt, 255, chr);
    let direct = JumpTarget {
        block: some,
        args: f.push_edge_args(&[input]),
    };
    f.set_term(
        decode,
        Terminator::Branch {
            cond: test,
            then_target: direct,
            else_target: plain_target(alt),
        },
    );
    let redirected = JumpTarget {
        block: some,
        args: f.push_edge_args(&[other]),
    };
    f.set_term(alt, Terminator::Goto(redirected));
    let payload = f.add_block_param(some, chr);
    let (a, b) = f.push_extra(&[payload.0]);
    let ctor = f.append_inst(
        some,
        InstRec::new(Opcode::MakeVariant, AliasDomain::NONE, 1, a, b),
        opt,
        ValueFact::KnownVariant(1),
    );
    let missing = emit_scalar_const(&mut f, none, NICHE, opt);
    for (bb, value) in [(none, missing), (some, ctor)] {
        let target = JumpTarget {
            block: join,
            args: f.push_edge_args(&[value]),
        };
        f.set_term(bb, Terminator::Goto(target));
    }
    let param = f.add_block_param(join, opt);
    let constant = emit_scalar_const(&mut f, join, NICHE, word);
    let [x, y] = if flipped {
        [constant, param]
    } else {
        [param, constant]
    };
    let cmp = f.append_inst(
        join,
        InstRec::binop(op, false, x.0, y.0),
        word,
        ValueFact::Unknown,
    );
    f.set_term(join, Terminator::Return(Some(cmp)));
    f.analyze_cfg_and_uses();
    verify_function(&f).unwrap();
    (f, ctor, test, constant)
}

fn apply(f: &mut Function) -> ForwardStats {
    let mut stats = ForwardStats::default();
    fold_const_block_param_cmps(f, &mut stats);
    f.analyze_cfg_and_uses();
    verify_function(f).unwrap();
    stats
}

#[test]
fn suppresses_only_payload_computations_when_projecting_a_niche() {
    for op in [BinaryOp::Eq, BinaryOp::Ne] {
        for flipped in [false, true] {
            let (mut f, _, _, _) = diamond(op, flipped);
            let mut original = f.clone();
            assert_eq!(apply(&mut f).branches_folded, 1);
            assert_eq!(f.compute_rpo().len(), 2);
            crate::lowering::lower_data_to_lir_in_place(&mut original, false);
            crate::lowering::lower_data_to_lir_in_place(&mut f, false);
            for empty in [0, 1] {
                for c in [0, 127, 128, 255, 0xd7ff, 0xe000, 0x10ffff] {
                    let args = [EvalValue::Scalar(empty), EvalValue::Scalar(c)];
                    let expected =
                        EvalValue::Scalar(u64::from((empty == 1) ^ (op == BinaryOp::Ne)));
                    for func in [&f, &original] {
                        assert_eq!(
                            eval_function(func, &args, &Default::default())
                                .unwrap()
                                .value,
                            expected
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn keeps_effects_and_loops_when_the_variant_is_known() {
    for i in 0..5 {
        let (mut f, _, test, _) = diamond(BinaryOp::Ne, false);
        match i {
            0 => f.inst_mut(test).flags |= kfrc_cfg_ir::ir::inst_flags::PINNED,
            1 => f.set_term(BlockId(3), Terminator::Goto(plain_target(BlockId(2)))),
            2 => f.blocks[0].is_feature_guard = true,
            3 => f.blocks[2].is_feature_guard = true,
            _ => {
                let ty = f.ty(test);
                f.append_inst(
                    BlockId(2),
                    InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, test.0, 0),
                    ty,
                    ValueFact::Unknown,
                );
            }
        }
        let stats = apply(&mut f);
        assert_eq!(stats.variants_folded, 1);
        assert_eq!(stats.branches_folded, 0);
        assert!(f.compute_rpo().contains(&BlockId(2)));
    }
}

#[test]
fn requires_a_whole_word_tag_and_only_known_constructors() {
    for i in 0..7 {
        let (mut f, ctor, _, k) = diamond(BinaryOp::Ne, true);
        let ty = f.ty(ctor);
        match i {
            0 => {
                f.types
                    .enums
                    .get_mut(&ty)
                    .unwrap()
                    .tag
                    .as_mut()
                    .unwrap()
                    .offset = 1
            }
            1 => {
                let wide = crate::reducers::intern_u64(&mut f);
                f.set_ty(k, wide);
            }
            2 => {
                let id = f.add_const(ConstData::Scalar(127));
                f.inst_mut(k).aux = id.0;
                f.set_fact(k, ValueFact::Const(127));
            }
            3 => {
                let arg = f.param_values[1];
                *f.inst_mut(ctor) = InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, arg.0, 0);
                f.set_fact(ctor, ValueFact::Unknown);
            }
            4 => {
                // Refuse ambiguous, over-wide high bits on a narrow incoming literal.
                let v = f.blocks[1].insts[0];
                let bits = NICHE | (1 << 32);
                let id = f.add_const(ConstData::Scalar(bits.into()));
                f.inst_mut(v).aux = id.0;
                f.set_fact(v, ValueFact::Const(bits));
            }
            5 => {
                let wide = f.types.intern(
                    TypeShape::Int {
                        width: IntegerWidth::W128,
                        signed: false,
                    },
                    Some(SizeAlign {
                        size: 16,
                        align: 16,
                    }),
                );
                let cmp = *f.blocks[5].insts.last().unwrap();
                f.set_ty(cmp, wide);
                f.return_ty = wide;
            }
            _ => {
                let bp = f.blocks[5].params[0];
                f.append_inst(
                    BlockId(5),
                    InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, bp.0, 0),
                    ty,
                    ValueFact::Unknown,
                );
            }
        }
        assert_eq!(apply(&mut f).variants_folded, 0);
    }
}
