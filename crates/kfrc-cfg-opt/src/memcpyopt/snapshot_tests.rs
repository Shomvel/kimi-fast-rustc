use super::*;
use kfrc_body::{FunctionAbi, PassMode, RecordedTypes};
use kfrc_cfg_ir::{
    eval::{EvalValue, eval_function},
    ir::inst_flags,
    verify::verify_function,
};

// Snapshot src[i], overwrite src[0], then consume the snapshot. Even if
// the byte offset isn't statically known, the allocation is still local.
fn snapshot(write: Opcode, depth: usize, restart: bool, read_only: bool) -> Function {
    let mut types = RecordedTypes::new();
    let word = types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W64,
        signed: false,
    });
    let ptr = types.intern_shape(TypeShape::PlaceAddress { pointee: word });
    let unit = types.intern_shape(TypeShape::Unit);
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("snapshot", abi, word, types);
    let bb = f.new_block();
    let idx = f.add_param(word, ValueFact::Unknown, 0);
    let local = AliasDomain::local;
    let [src, tmp, dst, other] = [0, 1, 2, 3].map(|i| {
        let slot = f.add_slot(kfrc_cfg_ir::ir::StackSlotDecl {
            ty: word,
            size: 8,
            align: 8,
            alias: local(i),
            is_indirect_ret: false,
        });
        f.append_inst(
            bb,
            InstRec::new(Opcode::SlotAddr, local(i), slot.0, 0, 0),
            ptr,
            ValueFact::NonNull,
        )
    });
    let [len, old, new] =
        [8, 11, 99].map(|x| crate::reducers::emit_scalar_const(&mut f, bb, x, word));
    let copy = |f: &mut Function, to: ValueId, from: ValueId| {
        let (a, b) = f.push_extra(&[to.0, from.0, len.0]);
        let r = InstRec::new(Opcode::CopyBytes, f.ptr_access_alias(to), 1, a, b);
        f.append_inst(bb, r, unit, ValueFact::Unknown);
    };
    let store = |f: &mut Function, to: ValueId, value: ValueId| {
        let r = InstRec::new(Opcode::Store, f.ptr_access_alias(to), 0, to.0, value.0);
        f.append_inst(bb, r, unit, ValueFact::Unknown);
    };
    store(&mut f, src, old);
    store(&mut f, other, new);
    let mut p = src;
    if depth == 0 {
        let r = InstRec::new(Opcode::IndexAddr, local(0), 8, src.0, idx.0);
        p = f.append_inst(bb, r, ptr, ValueFact::NonNull);
    }
    for _ in 0..depth {
        let r = InstRec::new(Opcode::Copy, local(0), 0, p.0, 0);
        p = f.append_inst(bb, r, ptr, ValueFact::NonNull);
    }
    copy(&mut f, tmp, p);
    if restart {
        for op in [Opcode::StorageDead, Opcode::StorageLive] {
            f.append_inst(
                bb,
                InstRec::new(op, local(0), 0, 0, 0),
                unit,
                ValueFact::Unknown,
            );
        }
    }
    match write {
        Opcode::Store => store(&mut f, src, new),
        Opcode::CopyBytes => copy(&mut f, src, other),
        _ => unreachable!(),
    }
    let from = if read_only {
        tmp
    } else {
        copy(&mut f, dst, tmp);
        dst
    };
    let mut load = InstRec::new(Opcode::Load, f.ptr_access_alias(from), 0, from.0, 0);
    if !read_only {
        load.flags |= inst_flags::PINNED;
    }
    let answer = f.append_inst(bb, load, word, ValueFact::Unknown);
    f.set_term(bb, Terminator::Return(Some(answer)));
    f.analyze_cfg_and_uses();
    f
}

#[test]
fn offset_uncertainty_cannot_hide_a_write_to_the_source_slot() {
    for write in [Opcode::Store, Opcode::CopyBytes] {
        for depth in [0, 1, 9, 32] {
            for restart in [false, true] {
                for read_only in [false, true] {
                    let original = snapshot(write, depth, restart, read_only);
                    for pass in ["original", "forward", "inplace", "pipeline"] {
                        let mut f = original.clone();
                        let mut stats = MemcpyOptStats::default();
                        match pass {
                            "forward" => run_copy_forwarding(&mut f, &mut stats),
                            "inplace" => {
                                let rpo = f.compute_rpo();
                                run_narrow_and_inplace_copies(&mut f, &mut stats, &rpo);
                            }
                            "pipeline" => {
                                run_memcpyopt(&mut f);
                            }
                            _ => {}
                        }
                        verify_function(&f).unwrap();
                        let got = eval_function(&f, &[EvalValue::Scalar(0)], &Default::default())
                            .unwrap();
                        assert_eq!(
                            got.value,
                            EvalValue::Scalar(11),
                            "{pass}, {write:?}, {depth}, restart={restart}, load={read_only}"
                        );
                    }
                }
            }
        }
    }
}
