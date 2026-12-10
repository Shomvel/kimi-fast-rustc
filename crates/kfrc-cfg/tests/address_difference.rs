mod common;
use common::*;
use kfrc_body::CastKind;
use kfrc_cfg::ir::{ValueId, encode_cast};
use kfrc_cfg::opt::forward::fused_forward_reduce;

#[test]
fn indexed_byte_difference_preserves_stride_base_and_address_width() {
    for (stride, other_base, truncate) in [
        (1, false, false),
        (8, false, false),
        (1, true, false),
        (1, false, true),
    ] {
        let (mut types, word, _, _) = make_u64_types();
        let narrow = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W32,
                signed: false,
            },
            Some(SizeAlign { size: 4, align: 4 }),
        );
        let ptr = types.intern(
            TypeShape::RawPointer {
                mutability: Mutability::Not,
                pointee: word,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let abi = FunctionAbi {
            args: vec![PassMode::Direct; 3],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("address_difference", abi, word, types);
        let [x, y, index] = [ptr, ptr, word].map(|ty| {
            let v = f.alloc_inst(
                InstRec::new(
                    Opcode::Param,
                    AliasDomain::NONE,
                    f.param_values.len() as u32,
                    0,
                    0,
                ),
                ty,
                ValueFact::Unknown,
            );
            f.param_values.push(v);
            f.param_tys.push(ty);
            v
        });
        let bb = f.new_block();
        let addr = f.append_inst(
            bb,
            InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, stride, x.0, index.0),
            ptr,
            ValueFact::Unknown,
        );
        let mut integerize = |v: ValueId, ty| {
            f.append_inst(
                bb,
                InstRec::new(
                    Opcode::Cast,
                    AliasDomain::NONE,
                    encode_cast(CastKind::IntToInt),
                    v.0,
                    0,
                ),
                ty,
                ValueFact::Unknown,
            )
        };
        let lhs = integerize(addr, if truncate { narrow } else { word });
        let lhs = if truncate { integerize(lhs, word) } else { lhs };
        let rhs = integerize(if other_base { y } else { x }, word);
        let diff = f.append_inst(
            bb,
            InstRec::binop(BinaryOp::Sub, false, lhs.0, rhs.0),
            word,
            ValueFact::Unknown,
        );
        f.blocks[bb.index()].term = Terminator::Return(Some(diff));
        f.analyze_cfg_and_escapes();
        verify_function(&f).unwrap();
        let (opt, _) = fused_forward_reduce(f.clone(), None, &NoCallees, false);
        verify_function(&opt).unwrap();
        let plain = stride == 1 && !other_base && !truncate;
        assert_eq!(
            opt.blocks[bb.index()].term == Terminator::Return(Some(opt.param_values[2])),
            plain
        );
        for values in [
            [9, 13, 0],
            [19, 7, 3],
            [u64::MAX - 8, 1 << 40, 24],
            [100, 100, u64::MAX - 2],
        ] {
            let args = values.map(EvalValue::Scalar);
            assert_eq!(
                eval_function(&f, &args, &HashMap::default()).unwrap().value,
                eval_function(&opt, &args, &HashMap::default())
                    .unwrap()
                    .value
            );
        }
    }
}
