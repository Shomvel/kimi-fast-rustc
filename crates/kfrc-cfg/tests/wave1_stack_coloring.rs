//! Wave 1 regression tests:
//! - Cross-block call-aware stack slot coloring (`StorageLive`/`StorageDead` dataflow).
//! - Fail-closed soundness when lifetimes overlap, escape into memory, or miss `StorageDead`.
//! - Compact sub-8B stack slot packing (respecting explicit alignment, including ZSTs).

use kfrc_body::{
    FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, SizeAlign, TyId, TypeShape,
};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, CalleeDecl, CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32,
    StackSlotDecl, Terminator, ValueFact,
};
use kfrc_cfg_ir::{LirFunction, SirFunction};
use kfrc_cfg_opt::forward::NoCallees;
use kfrc_cfg_opt::lowering::lower_sir_to_lir;
use kfrc_cfg_opt::{OptConfig, optimize_function};
use kfrc_cfg_x64::lower_to_x86_64;

fn jt(block: BlockId) -> JumpTarget {
    JumpTarget {
        block,
        args: RangeU32::default(),
    }
}

fn make_base_fn(name: &str) -> (Function, TyId, TyId, TyId, TyId, TyId) {
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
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
    let ptr_ty = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: u8_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let big_ty = types.intern(
        TypeShape::Adt {
            name: "BigResult128".into(),
        },
        Some(SizeAlign { size: 128, align: 8 }),
    );

    let func = Function::new(
        name,
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    (func, unit_ty, u8_ty, u64_ty, ptr_ty, big_ty)
}

fn add_extern_callee(func: &mut Function, name: &str, arity: usize) -> u32 {
    func.add_callee(CalleeDecl {
        symbol: name.to_string(),
        abi: FunctionAbi {
            args: vec![PassMode::Direct; arity],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    })
    .0
}

#[test]
fn cross_block_disjoint_call_slots_share_stack_offset() {
    let (mut func, unit_ty, _u8_ty, u64_ty, ptr_ty, big_ty) = make_base_fn("seq_try_calls");
    let flag = func.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = func.new_block();
    let bb1 = func.new_block();
    let bb2 = func.new_block();

    let s0 = func.add_slot(StackSlotDecl {
        ty: big_ty,
        size: 128,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let s1 = func.add_slot(StackSlotDecl {
        ty: big_ty,
        size: 128,
        align: 8,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });

    let c_step1 = add_extern_callee(&mut func, "step1", 1);
    let c_step2 = add_extern_callee(&mut func, "step2", 2);

    // bb0: StorageLive(s0); addr0 = SlotAddr(s0); Call(step1, addr0); branch flag -> bb1 else bb2
    func.append_inst(
        bb0,
        InstRec::new(Opcode::StorageLive, AliasDomain::NONE, s0.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    let a0 = func.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s0.0, 0, 0),
        ptr_ty,
        ValueFact::NonNull,
    );
    let (es1, el1) = func.push_extra(&[a0.0]);
    let call1 = func.append_inst(
        bb0,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, c_step1, es1, el1),
        u64_ty,
        ValueFact::Unknown,
    );
    func.blocks[bb0.index()].term = Terminator::Branch {
        cond: flag,
        then_target: jt(bb1),
        else_target: jt(bb2),
    };

    // bb1 (Ok path): read s0, StorageDead(s0), StorageLive(s1), Call(step2, &s1, v0), StorageDead(s1), ret
    let v0 = func.append_inst(
        bb1,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, a0.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    func.append_inst(
        bb1,
        InstRec::new(Opcode::StorageDead, AliasDomain::NONE, s0.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    func.append_inst(
        bb1,
        InstRec::new(Opcode::StorageLive, AliasDomain::NONE, s1.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    let a1 = func.append_inst(
        bb1,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s1.0, 0, 0),
        ptr_ty,
        ValueFact::NonNull,
    );
    let (es2, el2) = func.push_extra(&[a1.0, v0.0]);
    let call2 = func.append_inst(
        bb1,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, c_step2, es2, el2),
        u64_ty,
        ValueFact::Unknown,
    );
    func.append_inst(
        bb1,
        InstRec::new(Opcode::StorageDead, AliasDomain::NONE, s1.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    func.blocks[bb1.index()].term = Terminator::Return(Some(call2));

    // bb2 (Err path): StorageDead(s0), return call1
    func.append_inst(
        bb2,
        InstRec::new(Opcode::StorageDead, AliasDomain::NONE, s0.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    func.blocks[bb2.index()].term = Terminator::Return(Some(call1));

    let (opt, _stats) = optimize_function(func, &NoCallees, OptConfig::default());
    let lir = lower_sir_to_lir(SirFunction::new(opt)).unwrap();
    assert_eq!(
        lir.as_data().slots_have_verified_conflict(0, 1),
        Some(false),
        "disjoint cross-block call-address-taken slots must be verified non-conflicting"
    );

    let lowered = lower_to_x86_64(&lir);
    assert_eq!(
        lowered.mfunc.local_frame_bytes, 128,
        "two disjoint 128B slots must share one 128B stack region (got {})",
        lowered.mfunc.local_frame_bytes
    );
}

#[test]
fn overlapping_cross_block_slots_do_not_share_stack_offset() {
    let (mut func, unit_ty, _u8_ty, u64_ty, ptr_ty, big_ty) = make_base_fn("overlap_calls");
    let flag = func.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = func.new_block();
    let bb1 = func.new_block();
    let bb2 = func.new_block();

    let s0 = func.add_slot(StackSlotDecl {
        ty: big_ty,
        size: 128,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let s1 = func.add_slot(StackSlotDecl {
        ty: big_ty,
        size: 128,
        align: 8,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });

    let c_init0 = add_extern_callee(&mut func, "init0", 1);
    let c_combine = add_extern_callee(&mut func, "combine", 2);

    // Both s0 and s1 are live simultaneously in bb1!
    func.append_inst(
        bb0,
        InstRec::new(Opcode::StorageLive, AliasDomain::NONE, s0.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    let a0 = func.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s0.0, 0, 0),
        ptr_ty,
        ValueFact::NonNull,
    );
    let (es0, el0) = func.push_extra(&[a0.0]);
    let r0 = func.append_inst(
        bb0,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, c_init0, es0, el0),
        u64_ty,
        ValueFact::Unknown,
    );
    func.blocks[bb0.index()].term = Terminator::Branch {
        cond: flag,
        then_target: jt(bb1),
        else_target: jt(bb2),
    };

    func.append_inst(
        bb1,
        InstRec::new(Opcode::StorageLive, AliasDomain::NONE, s1.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    let a1 = func.append_inst(
        bb1,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s1.0, 0, 0),
        ptr_ty,
        ValueFact::NonNull,
    );
    let (es1, el1) = func.push_extra(&[a0.0, a1.0]);
    let r1 = func.append_inst(
        bb1,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, c_combine, es1, el1),
        u64_ty,
        ValueFact::Unknown,
    );
    func.append_inst(
        bb1,
        InstRec::new(Opcode::StorageDead, AliasDomain::NONE, s1.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    func.append_inst(
        bb1,
        InstRec::new(Opcode::StorageDead, AliasDomain::NONE, s0.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    func.blocks[bb1.index()].term = Terminator::Return(Some(r1));

    func.append_inst(
        bb2,
        InstRec::new(Opcode::StorageDead, AliasDomain::NONE, s0.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    func.blocks[bb2.index()].term = Terminator::Return(Some(r0));

    let (opt, _stats) = optimize_function(func, &NoCallees, OptConfig::default());
    let lir = lower_sir_to_lir(SirFunction::new(opt)).unwrap();
    assert_ne!(
        lir.as_data().slots_have_verified_conflict(0, 1),
        Some(false),
        "overlapping slots must report conflict"
    );

    let lowered = lower_to_x86_64(&lir);
    assert!(
        lowered.mfunc.local_frame_bytes >= 256,
        "overlapping 128B slots must allocate >= 256B (got {})",
        lowered.mfunc.local_frame_bytes
    );
}

#[test]
fn pointer_stored_to_memory_disqualifies_cross_block_coloring() {
    let (mut func, unit_ty, _u8_ty, u64_ty, ptr_ty, big_ty) = make_base_fn("escaped_slot_ptr");
    let out_ptr = func.add_param(ptr_ty, ValueFact::NonNull, 0);
    let bb0 = func.new_block();
    let bb1 = func.new_block();

    let s0 = func.add_slot(StackSlotDecl {
        ty: big_ty,
        size: 128,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let s1 = func.add_slot(StackSlotDecl {
        ty: big_ty,
        size: 128,
        align: 8,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });

    let c_use_s1 = add_extern_callee(&mut func, "use_s1", 1);

    // Store pointer to s0 into caller-provided out_ptr (escapes beyond call!)
    func.append_inst(
        bb0,
        InstRec::new(Opcode::StorageLive, AliasDomain::NONE, s0.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    let a0 = func.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s0.0, 0, 0),
        ptr_ty,
        ValueFact::NonNull,
    );
    func.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, out_ptr.0, a0.0),
        unit_ty,
        ValueFact::Unknown,
    );
    func.append_inst(
        bb0,
        InstRec::new(Opcode::StorageDead, AliasDomain::NONE, s0.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    func.blocks[bb0.index()].term = Terminator::Goto(jt(bb1));

    func.append_inst(
        bb1,
        InstRec::new(Opcode::StorageLive, AliasDomain::NONE, s1.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    let a1 = func.append_inst(
        bb1,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s1.0, 0, 0),
        ptr_ty,
        ValueFact::NonNull,
    );
    let (es, el) = func.push_extra(&[a1.0]);
    let r = func.append_inst(
        bb1,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, c_use_s1, es, el),
        u64_ty,
        ValueFact::Unknown,
    );
    func.append_inst(
        bb1,
        InstRec::new(Opcode::StorageDead, AliasDomain::NONE, s1.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    func.blocks[bb1.index()].term = Terminator::Return(Some(r));

    let (opt, _stats) = optimize_function(func, &NoCallees, OptConfig::default());
    let lir = lower_sir_to_lir(SirFunction::new(opt)).unwrap();
    assert_eq!(
        lir.as_data().slots_have_verified_conflict(0, 1),
        None,
        "slot whose address is stored to memory must fail closed (unverified)"
    );

    let lowered = lower_to_x86_64(&lir);
    assert!(
        lowered.mfunc.local_frame_bytes >= 256,
        "escaped slot must not be colored with s1 (got {})",
        lowered.mfunc.local_frame_bytes
    );
}

#[test]
fn compact_slot_packing_packs_four_u8_slots_and_preserves_zst_alignment() {
    let (mut func, unit_ty, u8_ty, u64_ty, ptr_ty, _big_ty) = make_base_fn("compact_u8_slots");
    let zst_ty = func.types.intern(
        TypeShape::Adt {
            name: "Align64Zst".into(),
        },
        Some(SizeAlign { size: 0, align: 64 }),
    );
    let _p0 = func.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = func.new_block();

    let mut addrs = Vec::new();
    for i in 0..4u32 {
        let s = func.add_slot(StackSlotDecl {
            ty: u8_ty,
            size: 1,
            align: 1,
            alias: AliasDomain::local(i),
            is_indirect_ret: false,
        });
        let a = func.append_inst(
            bb0,
            InstRec::new(Opcode::SlotAddr, AliasDomain::local(i), s.0, 0, 0),
            ptr_ty,
            ValueFact::NonNull,
        );
        let cid = func.add_const(ConstData::Scalar(i as u128));
        let c = func.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            u8_ty,
            ValueFact::Const(i as u64),
        );
        func.append_inst(
            bb0,
            InstRec::new(Opcode::Store, AliasDomain::local(i), 0, a.0, c.0),
            unit_ty,
            ValueFact::Unknown,
        );
        addrs.push(a.0);
    }
    let c_sink4 = add_extern_callee(&mut func, "sink4", 4);
    let (es, el) = func.push_extra(&addrs);
    let r = func.append_inst(
        bb0,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, c_sink4, es, el),
        u64_ty,
        ValueFact::Unknown,
    );
    func.blocks[bb0.index()].term = Terminator::Return(Some(r));

    func.analyze_cfg_and_escapes();
    func.recompute_uses();
    let lir = LirFunction::try_seal(func.clone()).unwrap();
    let lowered = lower_to_x86_64(&lir);
    assert!(
        lowered.mfunc.local_frame_bytes <= 4,
        "four live 1-byte slots should pack into <= 4B instead of 32B (got {})",
        lowered.mfunc.local_frame_bytes
    );

    // Adding a 64B-aligned ZST whose address is taken must still enforce 64B frame alignment.
    let zst = func.add_slot(StackSlotDecl {
        ty: zst_ty,
        size: 0,
        align: 64,
        alias: AliasDomain::local(4),
        is_indirect_ret: false,
    });
    let za = func.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(4), zst.0, 0, 0),
        ptr_ty,
        ValueFact::NonNull,
    );
    let c_sink_zst = add_extern_callee(&mut func, "sink_zst", 2);
    let (zs, zl) = func.push_extra(&[za.0, r.0]);
    let r2 = func.append_inst(
        bb0,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, c_sink_zst, zs, zl),
        u64_ty,
        ValueFact::Unknown,
    );
    func.blocks[bb0.index()].term = Terminator::Return(Some(r2));
    func.analyze_cfg_and_escapes();
    func.recompute_uses();
    let lir2 = LirFunction::try_seal(func).unwrap();
    let lowered2 = lower_to_x86_64(&lir2);
    assert!(
        lowered2.mfunc.max_local_slot_align >= 64,
        "64B-aligned ZST must preserve max_local_slot_align >= 64 (got {})",
        lowered2.mfunc.max_local_slot_align
    );
}
