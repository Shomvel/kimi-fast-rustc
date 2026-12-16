//! Exercise arbitrary parameter order, distinct incoming lanes, unsigned widening,
//! overlapping reads/writes, and scalar uses that cannot move to the exit.
use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::eval::{EvalValue, Memory, eval_function_with_memory};
use kfrc_cfg_ir::ir::{RangeU32, ValueFact, encode_cast};
use kfrc_cfg_ir::verify::verify_function;

#[derive(Clone, Copy, PartialEq)]
enum Case {
    Valid,
    Hole,
    Store,
    SignedByte,
    ExtraUse,
    OtherRoot,
    ExitPhi,
    Countdown,
}

fn fixture(case: Case) -> Function {
    let mut t = RecordedTypes::new();
    let mut int = |width: IntegerWidth, signed: bool, size: u64| {
        t.intern(
            TypeShape::Int { width, signed },
            Some(SizeAlign { size, align: size }),
        )
    };
    let byte = int(IntegerWidth::W8, false, 1);
    let sbyte = int(IntegerWidth::W8, true, 1);
    let word = int(IntegerWidth::W32, false, 4);
    let flag = t.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let ptr = t.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: byte,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut f = Function::new(
        "loop_carries",
        FunctionAbi {
            args: vec![PassMode::Direct; 3],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        word,
        t,
    );
    let base = f.add_param(ptr, ValueFact::Unknown, 0);
    let other = f.add_param(ptr, ValueFact::Unknown, 0);
    let limit = f.add_param(word, ValueFact::Unknown, 0);
    let entry = f.new_block();
    let head = f.new_block();
    let exit = f.new_block();
    let c = |f: &mut Function, n: u32| {
        let k = f.add_const(ConstData::Scalar(n.into()));
        f.append_inst(
            entry,
            InstRec::new(Opcode::Const, AliasDomain::NONE, k.0, 0, 0),
            word,
            ValueFact::Const(n.into()),
        )
    };
    let zero = c(&mut f, 0);
    let one = c(&mut f, 1);
    let prime = c(&mut f, 37);
    let mut seeds = Vec::new();
    let mut feedback = Vec::new();
    let mut accum = [ValueId::NONE; 4];
    let mut sum = [ValueId::NONE; 4];
    let cursor = if case == Case::Countdown {
        let p = f.add_block_param(head, ptr);
        seeds.push(base);
        let inc = f.append_inst(
            head,
            InstRec::new(Opcode::FieldAddr, AliasDomain::NONE, 4, p.0, 0),
            ptr,
            ValueFact::Unknown,
        );
        feedback.push(inc);
        p
    } else {
        base
    };
    // Distinct near-overflow initial state, interleaved sum/accumulator params,
    // permuted address order, a scalar counter, and a false-polarity self-edge.
    for i in [3, 0, 2, 1] {
        let b = f.add_block_param(head, word);
        let a = f.add_block_param(head, word);
        seeds.push(c(&mut f, u32::MAX - 3 * i));
        seeds.push(c(&mut f, 10 + i));
        let ty = if i == 3 && case == Case::SignedByte {
            sbyte
        } else {
            byte
        };
        let off = if i == 2 && case == Case::Hole { 4 } else { i };
        let root = if i == 3 && case == Case::OtherRoot {
            other
        } else {
            cursor
        };
        let v = f.append_inst(
            head,
            InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, off, root.0, 0),
            ty,
            ValueFact::Unknown,
        );
        let x = f.append_inst(
            head,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                v.0,
                0,
            ),
            word,
            ValueFact::Unknown,
        );
        let x = f.append_inst(
            head,
            InstRec::binop(BinaryOp::Add, false, x.0, a.0),
            word,
            ValueFact::Unknown,
        );
        let y = f.append_inst(
            head,
            InstRec::binop(BinaryOp::Add, false, b.0, x.0),
            word,
            ValueFact::Unknown,
        );
        if i == 0 && case == Case::Store {
            f.append_inst(
                head,
                InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 1, base.0, v.0),
                byte,
                ValueFact::Unknown,
            );
        }
        if i == 0 && case == Case::ExtraUse {
            f.append_inst(
                head,
                InstRec::binop(BinaryOp::Add, false, x.0, y.0),
                word,
                ValueFact::Unknown,
            );
        }
        accum[i as usize] = x;
        sum[i as usize] = y;
        feedback.extend([y, x]);
    }
    let count = f.add_block_param(head, word);
    let (op, inc, test, bound) = if case == Case::Countdown {
        let four = c(&mut f, 4);
        (BinaryOp::Sub, four, BinaryOp::Lt, four)
    } else {
        (BinaryOp::Add, one, BinaryOp::Ge, limit)
    };
    let n = f.append_inst(
        head,
        InstRec::binop(op, false, count.0, inc.0),
        word,
        ValueFact::Unknown,
    );
    let cond = f.append_inst(
        head,
        InstRec::binop(test, false, n.0, bound.0),
        flag,
        ValueFact::Unknown,
    );
    feedback.push(n);
    seeds.push(if case == Case::Countdown { limit } else { zero });
    let args = f.push_edge_args(&seeds);
    f.set_term(entry, Terminator::Goto(JumpTarget { block: head, args }));
    let args = f.push_edge_args(&feedback);
    let exit_args = if case == Case::ExitPhi {
        f.add_block_param(exit, word);
        f.push_edge_args(&[sum[0]])
    } else {
        RangeU32::EMPTY
    };
    f.set_term(
        head,
        Terminator::Branch {
            cond,
            then_target: JumpTarget {
                block: exit,
                args: exit_args,
            },
            else_target: JumpTarget { block: head, args },
        },
    );
    let mut result = zero;
    for v in accum.into_iter().chain(sum) {
        result = f.append_inst(
            exit,
            InstRec::binop(BinaryOp::Mul, false, result.0, prime.0),
            word,
            ValueFact::Unknown,
        );
        result = f.append_inst(
            exit,
            InstRec::binop(BinaryOp::Add, false, result.0, v.0),
            word,
            ValueFact::Unknown,
        );
    }
    f.set_term(exit, Terminator::Return(Some(result)));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    f
}

#[test]
fn vector_and_scalar_agree_for_permuted_carries_and_unaligned_loads() {
    let scalar = fixture(Case::Valid);
    let mut packed = scalar.clone();
    assert!(run(&mut packed));
    crate::lowering::post_lir::lir_cleanup(&mut packed);
    verify_function(&packed).unwrap();
    let evaluate = |f: &Function, bytes: [u8; 4], offset: usize, iters: u32| {
        let mut mem = Memory::new();
        let base = mem.alloc(offset + bytes.len(), 1) + offset as u64;
        mem.write_bytes(base, &bytes).unwrap();
        eval_function_with_memory(
            f,
            &[
                EvalValue::Scalar(base),
                EvalValue::Scalar(base),
                EvalValue::Scalar(iters.into()),
            ],
            &Default::default(),
            &mut mem,
        )
        .unwrap()
        .value
    };
    for bytes in [[0, 0, 0, 0], [255, 128, 127, 254], [0, 1, 2, 3]] {
        for offset in 0..4 {
            for iters in [1, 2, 67] {
                assert_eq!(
                    evaluate(&packed, bytes, offset, iters),
                    evaluate(&scalar, bytes, offset, iters)
                );
            }
        }
    }
}

#[test]
fn unsupported_memory_and_liveout_shapes_remain_scalar() {
    for case in [
        Case::Hole,
        Case::Store,
        Case::SignedByte,
        Case::ExtraUse,
        Case::OtherRoot,
        Case::ExitPhi,
    ] {
        assert!(!run(&mut fixture(case)));
    }
}

#[test]
fn strip_mined_loop_preserves_all_lanes_and_does_not_read_past_last_chunk() {
    let scalar = fixture(Case::Countdown);
    let mut wide = scalar.clone();
    assert!(run(&mut wide));
    assert_eq!(wide.blocks.len(), scalar.blocks.len() + 1);
    crate::lowering::post_lir::lir_cleanup(&mut wide);
    verify_function(&wide).unwrap();
    compare_countdown(&scalar, &wide, (4..=80).chain([128, 259, 1231]));
}

#[test]
fn delayed_phase_sums_match_static_and_guarded_paths() {
    use crate::loops::vplan::{CPU_CAP_AVX2_BIT, CPU_CAPS_SYMBOL};
    use kfrc_body::{DataBinding, DataObject};
    use kfrc_cfg_ir::{ir::CompileTier, verify::verify_lir_data};
    let scalar = fixture(Case::Countdown);
    for caps in [None, Some(0), Some(1), Some(CPU_CAP_AVX2_BIT as u8 | 1)] {
        let mut wide = scalar.clone();
        wide.compile_tier = CompileTier::Tier2Hot;
        if let Some(byte) = caps {
            wide.data_objects.push(DataObject {
                symbol: CPU_CAPS_SYMBOL.into(),
                binding: DataBinding::Weak { hidden: true },
                bytes: vec![byte].into(),
                align: 1,
                writable: true,
                thread_local: false,
                unnamed_address: false,
                relocations: Vec::new(),
            });
        } else {
            wide.target_features.enable("avx2");
        }
        assert!(run(&mut wide));
        crate::lowering::post_lir::lir_cleanup(&mut wide);
        verify_lir_data(&wide).unwrap();
        assert_eq!(
            wide.blocks.iter().any(|b| b.is_feature_guard),
            caps.is_some()
        );
        // At 131 bytes we stay on SSE2 without consulting the capability
        // byte. At 132 we do four wide loads or eight narrow ones, plus
        // one final word and (only with dynamic dispatch) one feature test.
        let reads = |n| eval_countdown(&wide, n, 1).stats.loads_executed;
        assert_eq!(reads(131), 14);
        assert_eq!(
            reads(132),
            match caps {
                None => 5,
                Some(byte) if byte & CPU_CAP_AVX2_BIT as u8 != 0 => 6,
                Some(_) => 10,
            }
        );
        compare_countdown(
            &scalar,
            &wide,
            (125..=170).chain([195, 196, 255, 256, 259, 1231, 8191]),
        );
    }
}

fn compare_countdown(scalar: &Function, wide: &Function, lengths: impl Iterator<Item = usize>) {
    for len in lengths {
        for offset in [0, 1, 7, 15] {
            let eval = |f: &Function| eval_countdown(f, len, offset).value;
            assert_eq!(eval(wide), eval(scalar), "offset={offset}, len={len}");
        }
    }
}

fn eval_countdown(f: &Function, len: usize, offset: usize) -> kfrc_cfg_ir::eval::EvalOutcome {
    let mut mem = Memory::new();
    let base = mem.alloc(offset + len / 4 * 4, 1) + offset as u64;
    let bytes: Vec<_> = (0..len / 4 * 4).map(|n| (n * 199 + 153) as u8).collect();
    mem.write_bytes(base, &bytes).unwrap();
    eval_function_with_memory(
        f,
        &[
            EvalValue::Scalar(base),
            EvalValue::Scalar(base),
            EvalValue::Scalar(len as u64),
        ],
        &Default::default(),
        &mut mem,
    )
    .unwrap()
}
