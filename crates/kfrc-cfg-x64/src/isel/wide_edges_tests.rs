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
            assert_eq!(mf.local_frame_bytes, if output { 0 } else { 32 });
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
            assert!(mf.local_frame_bytes >= 32);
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

    // A chain of field projections ending only at forwarded stores
    // does not require a private return buffer or any address setup.
    let mut fields = f.clone();
    let first = fields.append_inst(
        entry,
        InstRec::new(Opcode::FieldAddr, AliasDomain::unique(0), 8, sret.0, 0),
        ptr,
        ValueFact::NonNull,
    );
    let second = fields.append_inst(
        entry,
        InstRec::new(Opcode::FieldAddr, AliasDomain::unique(0), 8, first.0, 0),
        ptr,
        ValueFact::NonNull,
    );
    for &v in &f.blocks[err_bb.index()].insts {
        let r = fields.inst_mut(v);
        if r.op == Opcode::Store && r.aux >= 16 {
            r.a = second.0;
            r.aux -= 16;
        }
    }
    let select = |mut func: Function| {
        func.analyze_cfg_and_uses();
        select_instructions(&LirFunction::try_seal(func).unwrap())
    };
    let direct = select(fields.clone());
    assert_eq!(direct.local_frame_bytes, 0);
    assert!(!direct.blocks.iter().flat_map(|b| &b.insts).any(|i| {
        matches!(
            i,
            MInst::SlotAddr { .. } | MInst::Lea { .. } | MInst::Load { .. }
                | MInst::Store { .. } | MInst::StoreImm { .. }
        )
    }));
    for mode in 0..3 {
        let mut observed = fields.clone();
        match mode {
            0 => {
                observed.append_inst(
                    err_bb,
                    InstRec::new(Opcode::Load, AliasDomain::unique(0), 0, second.0, 0),
                    u64_ty,
                    ValueFact::Unknown,
                );
            }
            1 => {
                let hidden = observed.append_inst(
                    err_bb,
                    InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, first.0, 0),
                    ptr,
                    ValueFact::Unknown,
                );
                observed.append_inst(
                    err_bb,
                    InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, hidden.0, 0),
                    u64_ty,
                    ValueFact::Unknown,
                );
            }
            _ => observed.inst_mut(first).flags |= kfrc_cfg_ir::ir::inst_flags::PINNED,
        }
        let kept = select(observed);
        assert_eq!(kept.local_frame_bytes, 32, "observer {mode}");
        // A pinned but unobserved projection still vetoes frame
        // removal. Machine DCE can discard the unused address itself.
        if mode != 2 {
            let insts = kept.blocks.iter().flat_map(|b| &b.insts);
            assert!(insts.clone().any(|i| matches!(i, MInst::Load { .. })), "load {mode}");
            // Cover both immediate and register stores. The entry
            // definition of the base can fold into a memory operand.
            let stores = insts.filter(|i| matches!(i,
                MInst::Store { bytes: 8, .. } | MInst::StoreImm { bytes: 8, .. }
            )).count();
            assert_eq!(stores, 4, "return words in memory {mode}");
        }
    }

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

#[test]
fn forwarded_call_words_feed_the_enclosing_wide_return() {
    let mut types = RecordedTypes::new();
    let word = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let body = types.intern(
        TypeShape::Array {
            element: word,
            length: 4,
        },
        Some(SizeAlign { size: 32, align: 8 }),
    );
    let ptr = types.intern(
        TypeShape::PlaceAddress { pointee: body },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let unit = types.intern_shape(TypeShape::Unit);
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("relay", abi.clone(), ptr, types);
    f.calling_conv = CallingConv::WideMultiRegReturn { gprs: 4, xmms: 0 };
    let dst = f.add_param(ptr, ValueFact::NonNull, 32);
    let callee = f.add_callee(CalleeDecl {
        symbol: "source".into(),
        abi,
        calling_conv: f.calling_conv,
        atomic_kind: None,
    });
    let b = f.new_block();
    let alias = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl {
        ty: body,
        size: 32,
        align: 8,
        alias,
        is_indirect_ret: false,
    });
    let src = f.append_inst(
        b,
        InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
        ptr,
        ValueFact::NonNull,
    );
    // Eliminating this oversized temporary must not impose stack
    // realignment. The fallback still needs both its size and alignment.
    f.slots[slot.0 as usize].size = 512;
    f.slots[slot.0 as usize].align = 64;
    let (a, n) = f.push_extra(&[src.0]);
    f.append_inst(
        b,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, callee.0, a, n),
        unit,
        ValueFact::Unknown,
    );

    for (start, words) in [(0, 4), (1, 3), (2, 2)] {
        let mut f = f.clone();
        let from = if start == 0 {
            src
        } else {
            f.append_inst(
                b,
                InstRec::new(Opcode::FieldAddr, alias, start * 8, src.0, 0),
                ptr,
                ValueFact::NonNull,
            )
        };
        let count = f.add_const(ConstData::Scalar(words * 8));
        let k = f.append_inst(
            b,
            InstRec::new(Opcode::Const, AliasDomain::NONE, count.0, 0, 0),
            word,
            ValueFact::Const((words * 8) as u64),
        );
        let (a, n) = f.push_extra(&[dst.0, from.0, k.0]);
        f.append_inst(
            b,
            InstRec::new(Opcode::CopyBytes, AliasDomain::unique(0), 1, a, n),
            unit,
            ValueFact::Unknown,
        );
        f.set_term(b, Terminator::Return(Some(dst)));
        // A real source load must not be deferred past an ordered operation.
        // Pin the address to disable caller-side forwarding.
        let mut ordered = f.clone();
        ordered.inst_mut(from).flags |= kfrc_cfg_ir::ir::inst_flags::PINNED;
        ordered.append_inst(
            b,
            InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, k.0, 0),
            word,
            ValueFact::Unknown,
        );
        ordered.analyze_cfg_and_uses();
        let mf = select_instructions(&LirFunction::try_seal(ordered).unwrap());
        assert!(mf.local_frame_bytes >= 512 + 32);
        for pin in [true, false] {
            let mut kept = f.clone();
            if pin {
                kept.inst_mut(from).flags |= kfrc_cfg_ir::ir::inst_flags::PINNED;
            } else {
                kept.append_inst(
                    b,
                    InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0),
                    ptr,
                    ValueFact::NonNull,
                );
            }
            kept.analyze_cfg_and_uses();
            let mf = select_instructions(&LirFunction::try_seal(kept).unwrap());
            assert_eq!((mf.local_frame_bytes, mf.max_local_slot_align), (512, 64));
        }
        f.analyze_cfg_and_uses();
        let mf = select_instructions(&LirFunction::try_seal(f).unwrap());
        assert_eq!((mf.local_frame_bytes, mf.max_local_slot_align), (0, 8));
        let insts = &mf.blocks[0].insts;
        let returned = insts
            .iter()
            .find_map(|i| match i {
                MInst::CallDirect { extra_rets, .. } => Some(extra_rets),
                _ => None,
            })
            .unwrap();
        let moved = insts
            .iter()
            .rev()
            .find_map(|i| match i {
                MInst::ParallelCopy(pairs) => Some(pairs),
                _ => None,
            })
            .unwrap();
        assert_eq!(moved.len(), words as usize);
        for (i, &(dest, actual)) in moved.iter().enumerate() {
            assert_eq!(dest, Reg::Phys(PReg::from_u8(WIDE_RET_REGS[i])));
            assert_eq!(actual, returned[start as usize + i].1);
        }
        assert!(!insts.iter().any(|i| matches!(
            i,
            MInst::Load { .. }
                | MInst::Store { .. }
                | MInst::StoreImm { .. }
                | MInst::SlotAddr { .. }
        )));
    }
}

#[test]
fn wide_return_preserves_pair_lanes_and_partial_overwrites() {
    let mut types = RecordedTypes::new();
    let [byte, word, pair] = [
        (IntegerWidth::W8, 1),
        (IntegerWidth::W64, 8),
        (IntegerWidth::W128, 16),
    ].map(|(width, size)| types.intern(
        TypeShape::Int { width, signed: false },
        Some(SizeAlign { size, align: size }),
    ));
    let body = types.intern(
        TypeShape::Array { element: word, length: 4 },
        Some(SizeAlign { size: 32, align: 8 }),
    );
    let ptr = types.intern_shape(TypeShape::PlaceAddress { pointee: body });
    let abi = FunctionAbi {
        args: vec![PassMode::Direct], ret: PassMode::Direct, c_variadic: false,
    };
    let mut base = Function::new("pair", abi, ptr, types);
    base.calling_conv = CallingConv::WideMultiRegReturn { gprs: 4, xmms: 0 };
    let dst = base.add_param(ptr, ValueFact::NonNull, 32);
    let b = base.new_block();
    let bits = 0xfedc_ba98_7654_3210_0123_4567_89ab_cdefu128;
    for off in [None, Some(0), Some(5), Some(8), Some(15), Some(19), Some(31)] {
        let mut f = base.clone();
        let mut store = |ty, offset, value| {
            let c = f.add_const(ConstData::Scalar(value));
            let v = f.append_inst(b, InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
                ty, ValueFact::Unknown);
            f.append_inst(b, InstRec::new(Opcode::Store, AliasDomain::unique(0), offset, dst.0, v.0),
                ty, ValueFact::Unknown);
        };
        store(pair, 0, bits);
        let mut expected = bits.to_le_bytes();
        if let Some(i) = off {
            store(byte, i, 0x5a);
            if i < 16 {
                expected[i as usize] = 0x5a;
            }
        }
        f.set_term(b, Terminator::Return(Some(dst)));
        f.analyze_cfg_and_uses();
        let mut m = select_instructions(&LirFunction::try_seal(f).unwrap());
        assert_eq!(m.local_frame_bytes != 0, off.is_some_and(|i| i < 16));
        crate::regalloc::allocate_registers(&mut m);
        // The interpreter reports RAX. Observe each other ABI lane in
        // turn only after all allocation and parallel moves have finished.
        let read = |lane: usize| {
            let mut probe = m.clone();
            let insts = &mut probe.blocks[0].insts;
            assert!(matches!(insts.last(), Some(MInst::Ret { .. })));
            insts.insert(insts.len()-1, MInst::Mov {
                dst: Reg::Phys(PReg::Rax),
                src: Reg::Phys(PReg::from_u8(WIDE_RET_REGS[lane])),
            });
            crate::eval::eval_machine(&probe, &[]).unwrap().0
        };
        for (k, bytes) in expected.chunks_exact(8).enumerate() {
            assert_eq!(read(k), u64::from_le_bytes(bytes.try_into().unwrap()), "lane={k}, offset={off:?}");
        }
        if let Some(i) = off.filter(|&i| i >= 16) {
            assert_eq!(read((i / 8) as usize).to_le_bytes()[(i % 8) as usize], 0x5a);
        }
    }
}
