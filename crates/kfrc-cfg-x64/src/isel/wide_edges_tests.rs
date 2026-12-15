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
            // Generalized `wide_edges_general` forwards multiple dominated 8B word loads
            // without spilling all 4 words to stack at block 0.
            assert_eq!(stores(0), 0);
            assert_eq!(stores(1), 4);
        }
        // Negative soundness check: an aliasing `Store` to `src` must inhibit forwarding.
        {
            let mut f = f.clone();
            f.append_inst(
                no,
                InstRec::new(Opcode::Store, AliasDomain::local(0), 0, src.0, k.0),
                word,
                ValueFact::Unknown,
            );
            f.analyze_cfg_and_escapes();
            f.recompute_uses();
            let mf = select_instructions(&LirFunction::try_seal(f).unwrap());
            let entry_stores = mf
                .blocks
                .iter()
                .find(|block| block.label == 0)
                .unwrap()
                .insts
                .iter()
                .filter(|i| matches!(i, MInst::Store { .. }))
                .count();
            assert_eq!(entry_stores, 4);
        }
    }
}

#[test]
fn wide_callee_ret_forwards_stores_and_skips_uninit_words() {
    let mut types = RecordedTypes::new();
    let u8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let body = types.intern(
        TypeShape::Adt {
            name: "wide32".into(),
        },
        Some(SizeAlign { size: 32, align: 8 }),
    );
    let ptr = types.intern_shape(TypeShape::PlaceAddress { pointee: body });
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("wide_callee", abi, ptr, types);
    f.calling_conv = CallingConv::WideMultiRegReturn { gprs: 4, xmms: 0 };
    let sret = f.add_param(ptr, ValueFact::NonNull, 32);
    let flag = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let [entry, ok_bb, err_bb] = [(); 3].map(|_| f.new_block());
    let zero_c = f.add_const(ConstData::Scalar(0));
    let zero8 = f.append_inst(
        entry,
        InstRec::new(Opcode::Const, AliasDomain::NONE, zero_c.0, 0, 0),
        u8_ty,
        ValueFact::Const(0),
    );
    let zero64 = f.append_inst(
        entry,
        InstRec::new(Opcode::Const, AliasDomain::NONE, zero_c.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let cond = f.append_inst(
        entry,
        InstRec::binop(BinaryOp::Eq, false, flag.0, zero64.0),
        u64_ty,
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
            then_target: edge(ok_bb),
            else_target: edge(err_bb),
        },
    );
    // `ok_bb`: tag-only 1B store of 0 at offset 0 -> upper 3 words uninit, 0 stack stores/loads!
    f.append_inst(
        ok_bb,
        InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, sret.0, zero8.0),
        u8_ty,
        ValueFact::Unknown,
    );
    f.set_term(ok_bb, Terminator::Return(Some(sret)));

    // `err_bb`: writes all 4 8B words -> forwarded via ParallelCopy, 0 stack stores/loads!
    for w in 0..4u32 {
        let cid = f.add_const(ConstData::Scalar(u128::from(w + 10)));
        let cv = f.append_inst(
            err_bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            u64_ty,
            ValueFact::Const(u64::from(w + 10)),
        );
        f.append_inst(
            err_bb,
            InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, w * 8, sret.0, cv.0),
            u64_ty,
            ValueFact::Unknown,
        );
    }
    f.set_term(err_bb, Terminator::Return(Some(sret)));

    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    let mut mixed = f.clone();
    // A value initialized before the branch is still needed in memory
    // on the tag-only exit. Do not shrink the frame for this function.
    mixed.append_inst(
        entry,
        InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 16, sret.0, flag.0),
        u64_ty,
        ValueFact::Unknown,
    );
    mixed.analyze_cfg_and_escapes();
    mixed.recompute_uses();
    let fallback = select_instructions(&LirFunction::try_seal(mixed).unwrap());
    assert_eq!(fallback.local_frame_bytes, 32);
    assert!(fallback.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, MInst::Load { .. })));

    let mf = select_instructions(&LirFunction::try_seal(f).unwrap());
    assert_eq!(mf.local_frame_bytes, 0);
    assert!(!mf.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i, MInst::SlotAddr { .. })));

    let ok_m = mf.blocks.iter().find(|b| b.label == 1).unwrap();
    assert!(
        !ok_m.insts.iter().any(|i| matches!(i, MInst::Store { .. } | MInst::Load { .. })),
        "tag-only Ok return should emit zero stack stores/loads: {:?}",
        ok_m.insts
    );
    let ok_ret_regs = match ok_m.insts.last().unwrap() {
        MInst::Ret { ret_regs, .. } => ret_regs.len(),
        other => panic!("expected Ret, got {other:?}"),
    };
    assert_eq!(ok_ret_regs, 1, "tag-only Ok return should only populate 1 return reg");

    let err_m = mf.blocks.iter().find(|b| b.label == 2).unwrap();
    assert!(
        !err_m.insts.iter().any(|i| matches!(i, MInst::Store { .. } | MInst::Load { .. })),
        "direct 4-word Err return should forward directly via ParallelCopy: {:?}",
        err_m.insts
    );
    let err_ret_regs = match err_m.insts.last().unwrap() {
        MInst::Ret { ret_regs, .. } => ret_regs.len(),
        other => panic!("expected Ret, got {other:?}"),
    };
    assert_eq!(err_ret_regs, 4);
}
