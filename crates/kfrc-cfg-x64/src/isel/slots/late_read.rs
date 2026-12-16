use super::*;
use kfrc_body::{IntegerWidth, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::{
    alias::AliasDomain,
    ir::{InstRec, StackSlotDecl},
};

#[test]
fn late_loads_observe_the_original_frame_occupant() {
    for second_size in [8, 16, 24] {
        for lifetimes in [false, true] {
            for cross_block_info in [false, true] {
                let mut types = RecordedTypes::new();
                let word = types.intern(
                    TypeShape::Int {
                        width: IntegerWidth::W64,
                        signed: false,
                    },
                    Some(SizeAlign { size: 8, align: 8 }),
                );
                let unit = types.intern_shape(TypeShape::Unit);
                let ptr = types.intern_shape(TypeShape::PlaceAddress { pointee: word });
                let abi = FunctionAbi {
                    args: vec![PassMode::Direct; 2],
                    ret: PassMode::Direct,
                    c_variadic: false,
                };
                let mut f = Function::new("reuse", abi, word, types);
                let a = f.add_param(word, ValueFact::Unknown, 0);
                let b = f.add_param(word, ValueFact::Unknown, 0);
                let bb = f.new_block();
                let slot = |f: &mut Function, size: u32, i| {
                    let alias = AliasDomain::local(i);
                    let ty = f.types.intern(
                        TypeShape::Array {
                            element: word,
                            length: u64::from(size / 8),
                        },
                        Some(SizeAlign {
                            size: size.into(),
                            align: 8,
                        }),
                    );
                    let s = f.add_slot(StackSlotDecl {
                        ty,
                        size,
                        align: 8,
                        alias,
                        is_indirect_ret: false,
                    });
                    f.append_inst(
                        bb,
                        InstRec::new(Opcode::SlotAddr, alias, s.0, 0, 0),
                        ptr,
                        ValueFact::NonNull,
                    )
                };
                let p = slot(&mut f, 8, 0);
                let write = InstRec::new(Opcode::Store, AliasDomain::local(0), 0, p.0, a.0);
                f.append_inst(bb, write, unit, ValueFact::Unknown);
                let read = InstRec::new(Opcode::Load, AliasDomain::local(0), 0, p.0, 0);
                let saved = f.append_inst(bb, read, word, ValueFact::Unknown);
                let q = slot(&mut f, second_size, 1);
                let overwrite = InstRec::new(
                    Opcode::Store,
                    AliasDomain::local(1),
                    second_size - 8,
                    q.0,
                    b.0,
                );
                f.append_inst(bb, overwrite, unit, ValueFact::Unknown);
                let sum = f.append_inst(
                    bb,
                    InstRec::binop(BinaryOp::Add, false, b.0, saved.0),
                    word,
                    ValueFact::Unknown,
                );
                f.set_term(bb, Terminator::Return(Some(sum)));
                f.analyze_cfg_and_uses();
                if cross_block_info {
                    f.slot_liveness_verified = vec![true; 2];
                    f.slot_conflict_bits = if lifetimes {
                        vec![vec![1], vec![2]]
                    } else {
                        vec![vec![3]; 2]
                    };
                } else if lifetimes {
                    f.slot_single_block_lifetime = vec![Some((0, 0, 2)), Some((0, 3, 5))];
                }
                let lir = LirFunction::try_seal(f).unwrap();
                let selected = select_instructions(&lir);
                let folded = selected.blocks[0]
                    .insts
                    .iter()
                    .any(|op| matches!(op, MInst::AluRM { op: AluOp::Add, .. }));
                assert_eq!(
                    folded, !lifetimes,
                    "size={second_size}, dataflow={cross_block_info}"
                );
                let machine = crate::lower_to_x86_64(&lir);
                for (x, y) in [(10u64, 3u64), (0, 17), (u64::MAX, 9)] {
                    let result = crate::eval::eval_machine(&machine.mfunc, &[x, y]).unwrap();
                    assert_eq!(
                        result.0,
                        x.wrapping_add(y),
                        "size={second_size} reuse={lifetimes} dataflow={cross_block_info}"
                    );
                }
            }
        }
    }
}
