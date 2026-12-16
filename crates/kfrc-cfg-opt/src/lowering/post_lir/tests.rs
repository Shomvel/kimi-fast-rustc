use super::*;
use kfrc_cfg_ir::ir::encode_unop;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes};
use kfrc_cfg_ir::eval::{EvalValue, eval_function};
use kfrc_cfg_ir::verify::verify_function;

#[test]
fn select_on_a_copied_boolean_keeps_both_polarities() {
    for [yes, no] in [[0, 1], [1, 0], [1, 1], [0, 0]] {
        let mut types = RecordedTypes::new();
        let word = types.intern_shape(TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        });
        let bit = types.intern_shape(TypeShape::Bool);
        let mut f = Function::new(
            "copied_bool",
            FunctionAbi {
                args: vec![PassMode::Direct; 2],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            word,
            types,
        );
        let [x, y] = [(); 2].map(|_| f.add_param(word, ValueFact::Unknown, 0));
        let bb = f.new_block();
        f.blocks[0].loop_depth = 1;
        let [a, b] = [yes, no].map(|n: u64| {
            let c = f.add_const(ConstData::Scalar(n.into()));
            f.append_inst(
                bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                bit,
                ValueFact::Const(n),
            )
        });
        let mut add = |r, ty| f.append_inst(bb, r, ty, ValueFact::Unknown);
        let cond = add(InstRec::binop(BinaryOp::Le, false, x.0, y.0), bit);
        let nested = add(
            InstRec::new(Opcode::Select, AliasDomain::NONE, cond.0, a.0, b.0),
            bit,
        );
        let copy = add(
            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, nested.0, 0),
            bit,
        );
        let value = add(
            InstRec::new(Opcode::Select, AliasDomain::NONE, copy.0, x.0, y.0),
            word,
        );
        f.set_term(bb, Terminator::Return(Some(value)));
        f.recompute_uses();
        let original = f.clone();
        assert!(distribute_loop_selects(&mut f));
        lir_cleanup(&mut f);
        verify_function(&f).unwrap();
        assert!(f.inst(nested).is_dead() && f.inst(copy).is_dead());
        if yes != no {
            assert_eq!(f.inst(value).aux, cond.0);
        }
        for [x, y] in [[0, 1], [0, 0], [1, 0], [u64::MAX, 1], [2, u64::MAX]] {
            let run = |func| {
                eval_function(
                    func,
                    &[EvalValue::Scalar(x.into()), EvalValue::Scalar(y.into())],
                    &Default::default(),
                )
                .unwrap()
                .value
            };
            assert_eq!(run(&f), run(&original));
        }
    }
}

#[test]
fn bounded_tag_tests_preserve_wrapping_bias_and_the_default_arm() {
    use crate::reducers::{emit_scalar_const, intern_u64};
    use kfrc_cfg_ir::ir::encode_cast;
    for (base, limit, key, fallback) in [
        (2u64, 4, 2, 5),
        (254, 4, 3, 5),
        (3, 4, 4, 5),
        (2, 4, 7, 5),
        (2, 4, 2, 2),
    ] {
        for flipped in [false, true] {
            let mut types = RecordedTypes::new();
            let byte = types.intern_shape(TypeShape::Int {
                width: IntegerWidth::W8,
                signed: false,
            });
            let bit = types.intern_shape(TypeShape::Bool);
            let mut f = Function::new(
                "decode",
                FunctionAbi {
                    args: vec![PassMode::Direct],
                    ret: PassMode::Direct,
                    c_variadic: false,
                },
                byte,
                types,
            );
            let wide = intern_u64(&mut f);
            let x = f.add_param(byte, ValueFact::Unknown, 0);
            let [entry, a, b] = [(); 3].map(|_| f.new_block());
            let bias = emit_scalar_const(&mut f, entry, base, byte);
            let hi = emit_scalar_const(&mut f, entry, limit, byte);
            let other = emit_scalar_const(&mut f, entry, fallback, wide);
            let expected = emit_scalar_const(&mut f, entry, key, wide);
            let mut add = |r, ty| f.append_inst(entry, r, ty, ValueFact::Unknown);
            let low = add(InstRec::binop(BinaryOp::Sub, false, x.0, bias.0), byte);
            let op = if flipped { BinaryOp::Gt } else { BinaryOp::Le };
            let in_range = add(InstRec::binop(op, false, low.0, hi.0), bit);
            let val = add(
                InstRec::new(
                    Opcode::Cast,
                    AliasDomain::NONE,
                    encode_cast(CastKind::IntToInt),
                    low.0,
                    0,
                ),
                wide,
            );
            let (left, right) = if flipped { (other, val) } else { (val, other) };
            let tag = add(
                InstRec::new(
                    Opcode::Select,
                    AliasDomain::NONE,
                    in_range.0,
                    left.0,
                    right.0,
                ),
                wide,
            );
            let ne = add(InstRec::binop(BinaryOp::Ne, false, tag.0, expected.0), wide);
            let truth = add(
                InstRec::new(
                    Opcode::Cast,
                    AliasDomain::NONE,
                    encode_cast(CastKind::IntToInt),
                    ne.0,
                    0,
                ),
                bit,
            );
            let cond = add(
                InstRec::new(
                    Opcode::UnaryOp,
                    AliasDomain::NONE,
                    encode_unop(UnaryOp::Not),
                    truth.0,
                    0,
                ),
                bit,
            );
            let edge = |block| JumpTarget {
                block,
                args: Default::default(),
            };
            f.set_term(
                entry,
                Terminator::Branch {
                    cond,
                    then_target: edge(a),
                    else_target: edge(b),
                },
            );
            f.set_term(a, Terminator::Return(Some(bias)));
            f.set_term(b, Terminator::Return(Some(hi)));
            let original = f.clone();
            lir_cleanup(&mut f);
            assert_eq!(f.inst(cond).op, Opcode::BinOp);
            assert_eq!(decode_binop(f.inst(cond).aux), BinaryOp::Eq);
            let folded = crate::lowering::select_guard::niche::fold(&mut f);
            assert_eq!(folded, key <= limit && key != fallback);
            if folded {
                assert_eq!(f.inst(cond).a, x.0);
            }
            lir_cleanup(&mut f);
            verify_function(&f).unwrap();
            for byte in 0u64..=255 {
                let d = byte.wrapping_sub(base) & 255;
                let wanted = if (if d <= limit { d } else { fallback }) == key {
                    base
                } else {
                    limit
                };
                for fun in [&f, &original] {
                    let got = eval_function(fun, &[EvalValue::Scalar(byte)], &Default::default())
                        .unwrap()
                        .value
                        .as_u64()
                        .unwrap();
                    assert_eq!(got, wanted, "base={base} key={key} byte={byte}");
                }
            }
        }
    }
}

#[test]
fn reconstruct_the_end_of_a_packed_subslice() {
    use kfrc_body::SizeAlign;
    use kfrc_cfg_ir::ir::{encode_cast, inst_flags};
    for case in 0..7 {
        let mut types = RecordedTypes::new();
        let word = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let pair = types.intern(
            TypeShape::Tuple(vec![word, word]),
            Some(SizeAlign { size: 16, align: 8 }),
        );
        let mut f = Function::new(
            "slice_end",
            FunctionAbi {
                args: vec![PassMode::Direct; 3],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            word,
            types,
        );
        let [base, len, offset] = [(); 3].map(|_| f.add_param(word, ValueFact::Unknown, 0));
        let entry = f.new_block();
        let mut add = |r, ty| f.append_inst(entry, r, ty, ValueFact::Unknown);
        let sub = add(InstRec::binop(BinaryOp::Sub, false, len.0, offset.0), word);
        let index = if case == 1 { len } else { offset };
        let start = add(
            InstRec::new(
                Opcode::IndexAddr,
                AliasDomain::NONE,
                if case == 2 { 2 } else { 1 },
                base.0,
                index.0,
            ),
            word,
        );
        let pair_v = add(
            InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, start.0, sub.0),
            pair,
        );
        let cast = add(
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::Transmute),
                pair_v.0,
                0,
            ),
            pair,
        );
        let unpack = add(
            InstRec::new(
                Opcode::ExtractWord,
                AliasDomain::NONE,
                u32::from(case == 3),
                cast.0,
                0,
            ),
            word,
        );
        let end = add(
            InstRec::new(
                Opcode::IndexAddr,
                AliasDomain::NONE,
                if case == 4 { 2 } else { 1 },
                if case == 6 { start.0 } else { unpack.0 },
                sub.0,
            ),
            word,
        );
        if case == 5 {
            f.inst_mut(unpack).flags |= inst_flags::PINNED;
        }
        f.set_term(entry, Terminator::Return(Some(end)));
        f.analyze_cfg_and_uses();
        let before = f.clone();
        lir_cleanup(&mut f);
        assert_eq!(
            (f.inst(end).a, f.inst(end).b) == (base.0, len.0),
            case == 0 || case == 6,
            "case {case}"
        );
        for g in [&before, &f] {
            verify_function(g).unwrap();
            for p in [1u64, 1 << 63, u64::MAX] {
                for n in [0u64, 7, 1 << 32, u64::MAX] {
                    for i in [0, 1, 7, 1 << 63, u64::MAX] {
                        let args = [p, n, i].map(EvalValue::Scalar);
                        let delta = n.wrapping_sub(i);
                        let start = p.wrapping_add(if case == 1 {
                            n
                        } else if case == 2 {
                            i.wrapping_mul(2)
                        } else {
                            i
                        });
                        let begin = if case == 3 { delta } else { start };
                        let expect = begin.wrapping_add(if case == 4 {
                            delta.wrapping_mul(2)
                        } else {
                            delta
                        });
                        assert_eq!(
                            eval_function(g, &args, &Default::default()).unwrap().value,
                            EvalValue::Scalar(expect)
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn forward_word_through_neighbor_stores_but_not_partial_overwrites() {
    use kfrc_body::SizeAlign;
    use kfrc_cfg_ir::ir::{StackSlotDecl, inst_flags};
    let mut types = RecordedTypes::new();
    let [word, index] = [IntegerWidth::W64, IntegerWidth::Pointer].map(|width| {
        types.intern(
            TypeShape::Int {
                width,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        )
    });
    let unit = types.intern_shape(TypeShape::Unit);
    let mut f = Function::new(
        "cursor",
        FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        types,
    );
    let x = f.add_param(index, ValueFact::Unknown, 0);
    let y = f.add_param(word, ValueFact::Unknown, 1);
    let b = f.new_block();
    let local = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl {
        ty: word,
        size: 32,
        align: 8,
        alias: local,
        is_indirect_ret: false,
    });
    let addr = f.append_inst(
        b,
        InstRec::new(Opcode::SlotAddr, local, slot.0, 0, 0),
        word,
        ValueFact::Unknown,
    );
    let [_, middle, _] = [(8, x), (0, y), (16, y)].map(|(off, val)| {
        f.append_inst(
            b,
            InstRec::new(Opcode::Store, local, off, addr.0, val.0),
            unit,
            ValueFact::Unknown,
        )
    });
    let load = f.append_inst(
        b,
        InstRec::new(Opcode::Load, local, 8, addr.0, 0),
        word,
        ValueFact::Unknown,
    );
    f.set_term(b, Terminator::Return(Some(load)));
    f.analyze_cfg_and_uses();
    let mut single = f.clone();
    lir_cleanup(&mut single);
    assert!(!single.inst(load).is_dead());

    let twice = f.append_inst(
        b,
        InstRec::binop(BinaryOp::Add, false, load.0, load.0),
        word,
        ValueFact::Unknown,
    );
    f.set_term(b, Terminator::Return(Some(twice)));
    f.analyze_cfg_and_uses();

    for offset in 0..=24 {
        let mut g = f.clone();
        g.inst_mut(middle).aux = offset;
        let before = g.clone();
        lir_cleanup(&mut g);
        g.analyze_cfg_and_uses();
        verify_function(&g).unwrap();
        let overlap = offset.abs_diff(8) < 8 && offset != 8;
        assert_eq!(g.inst(load).is_dead(), !overlap, "offset {offset}");
        for (x, y) in [
            (0, 1),
            (u64::MAX, 0),
            (0x0123456789abcdef, 0xfedcba9876543210),
        ] {
            let run = |fun| {
                eval_function(
                    fun,
                    &[EvalValue::Scalar(x), EvalValue::Scalar(y)],
                    &Default::default(),
                )
                .unwrap()
                .value
            };
            assert_eq!(run(&g), run(&before), "offset {offset}");
        }
    }
    for case in 0..3 {
        let mut g = f.clone();
        match case {
            0 => g.inst_mut(load).flags |= inst_flags::PINNED,
            1 => g.inst_mut(middle).a = x.0,
            _ => g.inst_mut(middle).alias = AliasDomain::SHARED_UNKNOWN,
        }
        lir_cleanup(&mut g);
        assert!(!g.inst(load).is_dead(), "{case}");
    }
}

#[test]
fn uniform_switch_preserves_argument_values_and_observable_trampolines() {
    use crate::reducers::{emit_scalar_const, plain_target};
    for mode in 0..4 {
        let mut types = RecordedTypes::new();
        let w = types.intern_shape(TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        });
        let mut f = Function::new(
            "dispatch",
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            w,
            types,
        );
        let x = f.add_param(w, ValueFact::Unknown, 0);
        let [entry, mid, join] = std::array::from_fn(|_| f.new_block());
        let a = emit_scalar_const(&mut f, entry, 23, w);
        let b = emit_scalar_const(&mut f, entry, 44, w);
        let edge = |f: &mut Function, v| JumpTarget {
            block: join,
            args: f.push_edge_args(&[v]),
        };
        let direct = edge(&mut f, a);
        let fallback = edge(&mut f, a);
        let choice = edge(&mut f, if mode == 1 { b } else { a });
        f.set_term(
            entry,
            Terminator::Branch {
                cond: x,
                then_target: direct,
                else_target: plain_target(mid),
            },
        );
        if mode == 2 {
            f.append_inst(
                mid,
                InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, x.0, 0),
                w,
                ValueFact::Unknown,
            );
        }
        f.blocks[mid.index()].is_feature_guard = mode == 3;
        f.set_term(
            mid,
            Terminator::Switch {
                discriminant: x,
                cases: vec![(0, choice)],
                otherwise: fallback,
            },
        );
        let p = f.add_block_param(join, w);
        f.set_term(join, Terminator::Return(Some(p)));
        f.analyze_cfg_and_uses();
        lir_cleanup(&mut f);
        verify_function(&f).unwrap();
        assert_eq!(matches!(f.blocks[0].term, Terminator::Goto(_)), mode == 0);
        for n in [0, 1, 7] {
            let value = eval_function(&f, &[EvalValue::Scalar(n)], &Default::default())
                .unwrap()
                .value;
            assert_eq!(
                value,
                EvalValue::Scalar(if mode == 1 && n == 0 { 44 } else { 23 })
            );
        }
    }
}
