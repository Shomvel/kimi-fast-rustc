use super::*;
use kfrc_body::{FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::{
    alias::AliasDomain,
    eval::{EvalValue, eval_function},
    ir::{InstRec, JumpTarget, StackSlotDecl, ValueFact},
    verify::verify_function,
};

#[test]
fn private_initialization_is_only_needed_by_the_consumer() {
    let mut types = RecordedTypes::new();
    let ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let unit = types.intern_shape(TypeShape::Unit);
    let abi = FunctionAbi {
        args: vec![PassMode::Direct; 2],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("format", abi, ty, types);
    let x = f.add_param(ty, ValueFact::Unknown, 0);
    let y = f.add_param(ty, ValueFact::Unknown, 1);
    let [entry, ok, fail] = [(); 3].map(|_| f.new_block());
    let local = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl {
        ty,
        size: 8,
        align: 8,
        alias: local,
        is_indirect_ret: false,
    });
    let address = InstRec::new(Opcode::SlotAddr, local, slot.0, 0, 0);
    let addr = f.append_inst(entry, address, ty, ValueFact::Unknown);
    let store = f.append_inst(
        entry,
        InstRec::new(Opcode::Store, local, 0, addr.0, x.0),
        unit,
        ValueFact::Unknown,
    );
    let edge = |block| JumpTarget {
        block,
        args: Default::default(),
    };
    f.set_term(
        entry,
        Terminator::Branch {
            cond: y,
            then_target: edge(ok),
            else_target: edge(fail),
        },
    );
    f.set_term(ok, Terminator::Return(Some(y)));
    let load = InstRec::new(Opcode::Load, local, 0, addr.0, 0);
    let read = f.append_inst(fail, load, ty, ValueFact::Unknown);
    f.set_term(fail, Terminator::Unreachable);
    f.blocks[fail.index()].is_cold = true;
    f.analyze_cfg_and_uses();

    for case in 0..10 {
        let mut g = f.clone();
        match case {
            0 => {
                g.append_inst(ok, load, ty, ValueFact::Unknown);
            }
            1 => g.set_term(ok, Terminator::Return(Some(addr))),
            2 => {
                g.append_inst(ok, address, ty, ValueFact::Unknown);
            }
            3 => g.blocks[fail.index()].is_cold = false,
            4 => g.blocks[fail.index()].is_feature_guard = true,
            5 => g.set_term(fail, Terminator::Return(Some(read))),
            6 => g.inst_mut(store).aux = 4,
            7 => g.slots[0].is_indirect_ret = true,
            8 => {
                g.append_inst(
                    fail,
                    InstRec::new(Opcode::StorageDead, local, 0, 0, 0),
                    unit,
                    ValueFact::Unknown,
                );
            }
            _ => g.has_loops = true,
        }
        assert!(!sink(&mut g), "{case}");
    }
    let mut after = f.clone();
    assert!(sink(&mut after));
    assert!(after.blocks[0].insts.is_empty());
    assert_eq!(after.blocks[fail.index()].insts, [addr, store, read]);
    for g in [&mut f, &mut after] {
        // Observe the scalar normally consumed by the diverging formatter.
        g.set_term(fail, Terminator::Return(Some(read)));
        g.analyze_cfg_and_uses();
        verify_function(g).unwrap();
        for x in [0, 1, 7, 0x1234_5678_9988_7766, u64::MAX] {
            for y in [0, 1] {
                assert_eq!(
                    eval_function(
                        g,
                        &[EvalValue::Scalar(x), EvalValue::Scalar(y)],
                        &Default::default()
                    )
                    .unwrap()
                    .value,
                    EvalValue::Scalar(if y == 0 { x } else { y })
                );
            }
        }
    }
}
