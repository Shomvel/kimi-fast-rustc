use super::*;
use kfrc_cfg_ir::eval::{EvalValue, Memory, eval_function_with_memory};

#[derive(Clone, Copy, Debug)]
enum Input {
    Full,
    Signed,
    Byte,
    Mask,
    MaskLeft,
    Bounded,
    Bytes,
}

fn fill(input: Input, lanes: u32, mixed: bool, reverse: bool) -> Function {
    let (mut types, byte, _, _, u64_ty, _, _, unit, ptr) = std_types();
    let signed = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: true,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let mut f = Function::new(
        "fill",
        FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Ignore,
            c_variadic: false,
        },
        unit,
        types,
    );
    f.target_features = TargetFeatureSet::from_cpu_and_features(None, "+avx2");
    let dst = f.add_param(ptr, ValueFact::NonNull, 32);
    f.inst_mut(dst).alias = AliasDomain::unique(0);
    let ty = match input {
        Input::Byte | Input::Bytes => byte,
        Input::Signed => signed,
        _ => u64_ty,
    };
    let fact = match input {
        Input::Bounded => ValueFact::UnsignedRange { min: 0, max: 255 },
        _ => ValueFact::Unknown,
    };
    let x = f.add_param(ty, fact, 0);
    let bb = f.new_block();
    let lit = |f: &mut Function, n: u64| {
        let c = f.add_const(ConstData::Scalar(n.into()));
        f.append_inst(
            bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
            u64_ty,
            ValueFact::Const(n),
        )
    };
    let source = match input {
        Input::Byte | Input::Signed => f.append_inst(
            bb,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                x.0,
                0,
            ),
            u64_ty,
            ValueFact::Unknown,
        ),
        Input::Mask | Input::MaskLeft => {
            let c = lit(&mut f, 255);
            let (a, b) = if matches!(input, Input::Mask) {
                (x, c)
            } else {
                (c, x)
            };
            f.append_inst(
                bb,
                InstRec::binop(BinaryOp::BitAnd, false, a.0, b.0),
                u64_ty,
                ValueFact::Unknown,
            )
        }
        _ => x,
    };
    let (value, stride) = if matches!(input, Input::Bytes) {
        (x, 1)
    } else {
        let c = lit(&mut f, 0x0101_0101_0101_0101);
        let (a, b) = if reverse { (source, c) } else { (c, source) };
        (
            f.append_inst(
                bb,
                InstRec::binop(BinaryOp::Mul, false, a.0, b.0),
                u64_ty,
                ValueFact::Unknown,
            ),
            8,
        )
    };
    // Duplicate one offset. Neither the order nor the original instruction
    // tag should matter when both addresses have the same effective domain.
    for i in (0..lanes).chain([0]) {
        let off = if reverse { lanes - i - 1 } else { i };
        let alias = if i % 2 == 0 {
            AliasDomain::NONE
        } else if mixed {
            AliasDomain::unique(1)
        } else {
            AliasDomain::SHARED_UNKNOWN
        };
        f.append_inst(
            bb,
            InstRec::new(Opcode::Store, alias, off * stride, dst.0, value.0),
            unit,
            ValueFact::Unknown,
        );
    }
    f.set_term(bb, Terminator::Return(None));
    f.analyze_cfg_and_escapes();
    f
}

fn execute(f: &Function, value: u64) -> Vec<u8> {
    let mut mem = Memory::new();
    let base = mem.alloc(48, 8);
    mem.write_bytes(base, &[0xa5; 48]).unwrap();
    eval_function_with_memory(
        f,
        &[EvalValue::Scalar(base + 8), EvalValue::Scalar(value)],
        &Default::default(),
        &mut mem,
    )
    .unwrap();
    mem.read_bytes(base, 48).unwrap().to_vec()
}

#[test]
fn only_proven_bytes_broadcast_and_mixed_domains_split_runs() {
    use Input::*;
    for input in [Full, Signed, Byte, Mask, MaskLeft, Bounded, Bytes] {
        for size in [16, 32] {
            let lanes = if matches!(input, Bytes) {
                size
            } else {
                size / 8
            };
            for (mixed, reverse) in [(false, false), (false, true), (true, false), (true, true)] {
                let f = fill(input, lanes, mixed, reverse);
                let mut opt = f.clone();
                run_memcpyopt(&mut opt);
                verify_function(&opt).unwrap();
                let stores: Vec<_> = opt
                    .insts()
                    .iter()
                    .filter(|r| !r.is_dead() && r.op == Opcode::Store)
                    .collect();
                let promote = !mixed && !matches!(input, Full | Signed);
                assert_eq!(
                    stores.len(),
                    if promote { 1 } else { lanes as usize + 1 },
                    "{input:?} size={size} mixed={mixed} reverse={reverse}"
                );
                if promote {
                    assert_eq!(stores[0].alias, AliasDomain::unique(0));
                }
                for n in [0, 1, 127, 128, 255, 256, 257, u64::MAX] {
                    if matches!(input, Bounded | Signed | Byte | Bytes) && n > 255 {
                        continue;
                    }
                    assert_eq!(
                        execute(&opt, n),
                        execute(&f, n),
                        "{input:?} n={n} size={size}"
                    );
                }
            }
        }
    }
}
