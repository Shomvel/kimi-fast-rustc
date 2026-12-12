use super::*;
use kfrc_body::{IntegerWidth, RecordedTypes, SizeAlign};
use kfrc_cfg_ir::{
    alias::AliasDomain,
    ir::{CalleeDecl, InstRec, RangeU32, StackSlotDecl},
};

#[test]
fn wide_return_writes_only_on_the_observing_edge() {
    let mut types = RecordedTypes::new();
    let word = types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W64,
        signed: false,
    });
    let body = types.intern(
        TypeShape::Adt {
            name: "wide".into(),
        },
        Some(SizeAlign { size: 32, align: 8 }),
    );
    let ptr = types.intern_shape(TypeShape::PlaceAddress { pointee: body });
    let unit = types.intern_shape(TypeShape::Unit);
    let abi = FunctionAbi {
        args: vec![],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("project", abi.clone(), word, types);
    let [entry, yes, no] = [(); 3].map(|_| f.new_block());
    let callee = f.add_callee(CalleeDecl {
        symbol: "produce".into(),
        abi: FunctionAbi {
            args: vec![PassMode::Direct],
            ..abi
        },
        calling_conv: CallingConv::WideMultiRegReturn { gprs: 4, xmms: 0 },
        atomic_kind: None,
    });
    let slot = |f: &mut Function, b, i| {
        let dom = AliasDomain::local(i);
        let slot = f.add_slot(StackSlotDecl {
            ty: body,
            size: 32,
            align: 8,
            alias: dom,
            is_indirect_ret: false,
        });
        f.append_inst(
            b,
            InstRec::new(Opcode::SlotAddr, dom, slot.0, 0, 0),
            ptr,
            ValueFact::NonNull,
        )
    };
    let src = slot(&mut f, entry, 0);
    let (a, b) = f.push_extra(&[src.0]);
    f.append_inst(
        entry,
        InstRec::new(Opcode::Call, AliasDomain::NONE, callee.0, a, b),
        ptr,
        ValueFact::Unknown,
    );
    let tag = f.append_inst(
        entry,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 16, src.0, 0),
        word,
        ValueFact::Unknown,
    );
    let n = f.add_const(ConstData::Scalar(32));
    let k = f.append_inst(
        entry,
        InstRec::new(Opcode::Const, AliasDomain::NONE, n.0, 0, 0),
        word,
        ValueFact::Const(32),
    );
    let cond = f.append_inst(
        entry,
        InstRec::binop(BinaryOp::Eq, false, tag.0, k.0),
        word,
        ValueFact::Unknown,
    );
    let edge = |block| JumpTarget {
        block,
        args: RangeU32::EMPTY,
    };
    f.set_term(
        entry,
        Terminator::Branch {
            cond,
            then_target: edge(yes),
            else_target: edge(no),
        },
    );
    for output in [false, true] {
        let mut f = f.clone();
        let dest = if output {
            f.abi.args.push(PassMode::Direct);
            f.return_ty = ptr;
            f.add_param(ptr, ValueFact::NonNull, 32)
        } else {
            slot(&mut f, yes, 1)
        };
        let alias = f.ptr_access_alias(dest);
        let (a, b) = f.push_extra(&[dest.0, src.0, k.0]);
        f.append_inst(
            yes,
            InstRec::new(Opcode::CopyBytes, alias, 1, a, b),
            unit,
            ValueFact::Unknown,
        );
        if output {
            for b in [yes, no] {
                f.set_term(b, Terminator::Return(Some(dest)));
            }
        } else {
            let observed = f.append_inst(
                yes,
                InstRec::new(Opcode::Load, AliasDomain::local(1), 24, dest.0, 0),
                word,
                ValueFact::Unknown,
            );
            f.set_term(yes, Terminator::Return(Some(observed)));
            f.set_term(no, Terminator::Return(Some(k)));
        }
        for extra in [false, true] {
            let mut f = f.clone();
            if extra {
                let x = f.append_inst(
                    no,
                    InstRec::new(Opcode::Load, AliasDomain::local(0), 0, src.0, 0),
                    word,
                    ValueFact::Unknown,
                );
                if !output {
                    f.set_term(no, Terminator::Return(Some(x)));
                }
            }
            f.analyze_cfg_and_escapes();
            f.recompute_uses();
            let mf = select_instructions(&LirFunction::try_seal(f).unwrap());
            let stores = |b: usize| {
                mf.blocks
                    .iter()
                    .find(|block| block.label as usize == b)
                    .unwrap()
                    .insts
                    .iter()
                    .filter(|i| matches!(i, MInst::Store { .. }))
                    .count()
            };
            assert_eq!(stores(0), if extra { 4 } else { 0 });
            if !extra {
                assert_eq!(stores(1), 4);
            }
        }
    }
}
