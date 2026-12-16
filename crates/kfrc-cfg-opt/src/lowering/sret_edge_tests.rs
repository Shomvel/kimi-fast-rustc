use super::*;
use kfrc_body::{
    EnumLayout, FieldLayout, FunctionAbi, IntegerWidth, RecordedTypes, SizeAlign,
    TagEncoding, TypeShape,
};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{CalleeDecl, CallingConv, ConstData, InstRec, StackSlotDecl};

#[test]
fn payload_read_is_delayed_only_while_the_return_slot_is_unchanged() {
    for overwrite in [false, true] {
        for error_on_true in [false, true] {
            let mut types = RecordedTypes::new();
            let byte = types.intern_int(IntegerWidth::W8, false);
            let result = types.intern_adt("SmallResult", 2, 1);
            let ptr = types.intern(
                TypeShape::PlaceAddress { pointee: result },
                Some(SizeAlign { size: 8, align: 8 }),
            );
            let cond_ty = types.intern_shape(TypeShape::Bool);
            let unit = types.intern_shape(TypeShape::Unit);
            types.enums.insert(
                result,
                EnumLayout {
                    tag: Some(FieldLayout {
                        offset: 0,
                        ty: byte,
                    }),
                    encoding: TagEncoding::Direct {
                        discriminants: vec![0, 1],
                    },
                },
            );
            let abi = FunctionAbi::direct(0);
            let mut f = Function::new("observe_returned_error", abi, byte, types);
            let entry = f.new_block();
            let join = f.new_block();
            let returned_tag = f.add_block_param(join, byte);
            let payload = f.add_block_param(join, byte);
            let local = AliasDomain::local(0);
            let none = AliasDomain::NONE;
            let slot = f.add_slot(StackSlotDecl {
                ty: result,
                size: 2,
                align: 1,
                alias: local,
                is_indirect_ret: false,
            });
            let inst = |f: &mut Function, r, t| f.emit(entry, r, t);
            let zero_id = f.add_const(ConstData::Scalar(0));
            let zero = inst(
                &mut f,
                InstRec::new(Opcode::Const, none, zero_id.0, 0, 0),
                byte,
            );
            let addr = inst(
                &mut f,
                InstRec::new(Opcode::SlotAddr, local, slot.0, 0, 0),
                ptr,
            );
            let callee = f.add_callee(CalleeDecl {
                symbol: "read_result".into(),
                calling_conv: CallingConv::SysV,
                abi: FunctionAbi::direct(1),
                atomic_kind: None,
            });
            let (args, len) = f.push_extra(&[addr.0]);
            inst(
                &mut f,
                InstRec::new(Opcode::Call, none, callee.0, args, len),
                ptr,
            );
            let tag = inst(
                &mut f,
                InstRec::load(local, addr, 0),
                byte,
            );
            let lane = inst(
                &mut f,
                InstRec::load(local, addr, 1),
                byte,
            );
            if overwrite {
                inst(
                    &mut f,
                    InstRec::store(local, addr, 1, zero),
                    unit,
                );
            }
            let op = if error_on_true {
                BinaryOp::Ne
            } else {
                BinaryOp::Eq
            };
            let cond = inst(&mut f, InstRec::binop(op, false, tag.0, zero.0), cond_ty);
            let err = f.edge(join, &[tag, lane]);
            let ok = f.edge(join, &[zero, zero]);
            let (then_target, else_target) = if error_on_true { (err, ok) } else { (ok, err) };
            f.set_term(entry, Terminator::branch(cond, then_target, else_target));
            let out = f.emit_binop(join, BinaryOp::BitOr, returned_tag, payload, byte);
            f.set_term(join, Terminator::Return(Some(out)));
            sink_result_lanes(&mut f);
            assert_eq!(f.blocks[entry.index()].insts.contains(&lane), overwrite);
            assert!(f.blocks[entry.index()].insts.contains(&tag));
            if !overwrite {
                let Terminator::Branch {
                    then_target,
                    else_target,
                    ..
                } = f.blocks[entry.index()].term
                else {
                    panic!()
                };
                let (e, ok_edge) = if error_on_true {
                    (then_target, else_target)
                } else {
                    (else_target, then_target)
                };
                assert_eq!(ok_edge, ok);
                assert_eq!(f.blocks[e.block.index()].insts, [lane]);
                assert!(matches!(f.blocks[e.block.index()].term, Terminator::Goto(t) if t == err));
            }
        }
    }
}
