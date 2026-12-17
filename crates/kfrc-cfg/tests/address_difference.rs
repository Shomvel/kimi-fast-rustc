mod common;
use common::*;
use kfrc_body::CastKind;
use kfrc_cfg::ir::ValueId;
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
        let narrow = types.intern_int(IntegerWidth::W32, false);
        let ptr = types.intern_thin_ptr(word, Mutability::Not);
        let abi = FunctionAbi::direct(3);
        let mut f = Function::new("address_difference", abi, word, types);
        let [x, y, index] = [ptr, ptr, word].map(|ty| {
            let v = f.alloc_value(
                InstRec::new(Opcode::Param, AliasDomain::NONE, f.param_values.len() as u32, 0, 0),
                ty,
            );
            f.param_values.push(v);
            f.param_tys.push(ty);
            v
        });
        let bb = f.new_block();
        let addr =
            f.emit(bb, InstRec::index_addr(AliasDomain::NONE, x, index, stride), ptr);
        let mut integerize = |v: ValueId, ty| {
            f.emit_cast(bb, CastKind::IntToInt, v, ty)
        };
        let lhs = integerize(addr, if truncate { narrow } else { word });
        let lhs = if truncate { integerize(lhs, word) } else { lhs };
        let rhs = integerize(if other_base { y } else { x }, word);
        let diff = f.emit_binop(bb, BinaryOp::Sub, lhs, rhs, word);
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
