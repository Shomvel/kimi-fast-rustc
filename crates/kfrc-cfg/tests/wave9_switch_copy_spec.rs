//! Wave 9 regression & soundness test suite:
//! - 9B (`alloc_inplace_subcopy`): Box::new alloc-through multi-subcopy in-place merge & clobber guard.
//! - 9C (`x64_switch_cluster`): Dense JumpTable / `bt` bitset cluster splitting in `lower_switch` / `switch_tree`.
//! - 9D (`deref_speculative_load`): `deref_args` speculative `Load` if-conversion + `!Freeze`/OOB guards.

use kfrc_body::{
    FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, SizeAlign, TypeShape,
};
use kfrc_cfg_ir::LirFunction;
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    CalleeDecl, CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32,
    StackSlotDecl, Terminator, ValueFact, ValueId,
};
use kfrc_cfg_opt::forward::NoCallees;
use kfrc_cfg_opt::{OptConfig, optimize_function};
use kfrc_cfg_x64::eval::eval_machine;
use kfrc_cfg_x64::isel::{MInst, select_instructions};
use kfrc_cfg_x64::regalloc::allocate_registers_with_ipra;

#[test]
fn wave9b_alloc_inplace_subcopy_merges_two_subcopies_across_rust_alloc() {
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
    let ptr_u8 = types.intern(
        TypeShape::RawPointer {
            pointee: u8_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let arr64 = types.intern(
        TypeShape::Array {
            element: u8_ty,
            length: 64,
        },
        Some(SizeAlign { size: 64, align: 8 }),
    );

    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    let mut func = Function::new("wave9b_box_two_subcopies", abi, ptr_u8, types);
    let bb0 = func.new_block();
    let p_a = func.add_param(ptr_u8, ValueFact::NonNull, 0);
    let p_b = func.add_param(ptr_u8, ValueFact::NonNull, 0);
    func.insts_mut()[p_a.index()].alias = AliasDomain::SHARED_UNKNOWN;
    func.insts_mut()[p_b.index()].alias = AliasDomain::SHARED_UNKNOWN;
    let tmp_slot = func.add_slot(StackSlotDecl {
        ty: arr64,
        size: 64,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let alloc_callee = func.add_callee(CalleeDecl {
        symbol: "__rust_alloc".to_string(),
        abi: FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });

    let tmp_addr = func.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), tmp_slot.0, 0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let c_tag = func.add_const(ConstData::Scalar(3));
    let tag_v = func.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c_tag.0, 0, 0),
        u64_ty,
        ValueFact::Const(3),
    );
    let c24 = func.add_const(ConstData::Scalar(24));
    let len24 = func.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c24.0, 0, 0),
        u64_ty,
        ValueFact::Const(24),
    );
    let c64 = func.add_const(ConstData::Scalar(64));
    let len64 = func.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c64.0, 0, 0),
        u64_ty,
        ValueFact::Const(64),
    );
    let c8 = func.add_const(ConstData::Scalar(8));
    let align8 = func.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c8.0, 0, 0),
        u64_ty,
        ValueFact::Const(8),
    );

    // Initialize `tmp`: tag at +0, subcopy 1 at +8 (24B), subcopy 2 at +32 (24B)
    func.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, tmp_addr.0, tag_v.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let tmp_8 = func.append_inst(
        bb0,
        InstRec::new(Opcode::FieldAddr, AliasDomain::local(0), 8, tmp_addr.0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let (ea1, eb1) = func.push_extra(&[tmp_8.0, p_a.0, len24.0]);
    func.append_inst(
        bb0,
        InstRec::new(Opcode::CopyBytes, AliasDomain::local(0), 1, ea1, eb1),
        unit_ty,
        ValueFact::Unknown,
    );
    let tmp_32 = func.append_inst(
        bb0,
        InstRec::new(Opcode::FieldAddr, AliasDomain::local(0), 32, tmp_addr.0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let (ea2, eb2) = func.push_extra(&[tmp_32.0, p_b.0, len24.0]);
    func.append_inst(
        bb0,
        InstRec::new(Opcode::CopyBytes, AliasDomain::local(0), 1, ea2, eb2),
        unit_ty,
        ValueFact::Unknown,
    );

    // Allocate fresh heap memory AFTER both sub-copies!
    let (ca, cb) = func.push_extra(&[len64.0, align8.0]);
    let heap_ptr = func.append_inst(
        bb0,
        InstRec::new(
            Opcode::Call,
            AliasDomain::SHARED_UNKNOWN,
            alloc_callee.0,
            ca,
            cb,
        ),
        ptr_u8,
        ValueFact::NonNull,
    );
    // Copy entire 64B `tmp` into `heap_ptr`
    let (ea3, eb3) = func.push_extra(&[heap_ptr.0, tmp_addr.0, len64.0]);
    func.append_inst(
        bb0,
        InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, ea3, eb3),
        unit_ty,
        ValueFact::Unknown,
    );
    func.set_term(bb0, Terminator::Return(Some(heap_ptr)));

    let (opt, _stats) = optimize_function(func, &NoCallees, OptConfig::default());

    let mut copy_bytes_sizes = Vec::new();
    for b in &opt.blocks {
        for &v in &b.insts {
            let r = opt.inst(v);
            if !r.is_dead() && r.op == Opcode::CopyBytes {
                let args = opt.extra_slice(r.a, r.b);
                let len_v = ValueId(args[2]);
                if let ValueFact::Const(n) = opt.fact(len_v) {
                    copy_bytes_sizes.push(n);
                }
            }
        }
    }
    assert!(
        !copy_bytes_sizes.contains(&64),
        "outer 64B CopyBytes from tmp should be eliminated across __rust_alloc; got {copy_bytes_sizes:?}"
    );
    assert_eq!(
        copy_bytes_sizes.iter().filter(|&&n| n == 24).count(),
        2,
        "both 24B sub-copies should be forwarded directly into heap_ptr; got {copy_bytes_sizes:?}"
    );
}

#[test]
fn wave9b_non_alloc_clobber_blocks_inplace_subcopy() {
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
    let ptr_u8 = types.intern(
        TypeShape::RawPointer {
            pointee: u8_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let arr64 = types.intern(
        TypeShape::Array {
            element: u8_ty,
            length: 64,
        },
        Some(SizeAlign { size: 64, align: 8 }),
    );

    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Ignore,
        c_variadic: false,
    };

    let mut func = Function::new("wave9b_clobber_guard", abi, unit_ty, types);
    let bb0 = func.new_block();
    let dst = func.add_param(ptr_u8, ValueFact::NonNull, 64);
    let src = func.add_param(ptr_u8, ValueFact::NonNull, 0);
    func.insts_mut()[dst.index()].alias = AliasDomain::unique(0);
    func.insts_mut()[src.index()].alias = AliasDomain::SHARED_UNKNOWN;
    let tmp_slot = func.add_slot(StackSlotDecl {
        ty: arr64,
        size: 64,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let clobber_fn = func.add_callee(CalleeDecl {
        symbol: "external_mutate_src".to_string(),
        abi: FunctionAbi {
            args: vec![],
            ret: PassMode::Ignore,
            c_variadic: false,
        },
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });

    let tmp_addr = func.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), tmp_slot.0, 0, 0),
        ptr_u8,
        ValueFact::NonNull,
    );
    let c24 = func.add_const(ConstData::Scalar(24));
    let len24 = func.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c24.0, 0, 0),
        u64_ty,
        ValueFact::Const(24),
    );
    let c64 = func.add_const(ConstData::Scalar(64));
    let len64 = func.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c64.0, 0, 0),
        u64_ty,
        ValueFact::Const(64),
    );
    let (ea1, eb1) = func.push_extra(&[tmp_addr.0, src.0, len24.0]);
    func.append_inst(
        bb0,
        InstRec::new(Opcode::CopyBytes, AliasDomain::local(0), 1, ea1, eb1),
        unit_ty,
        ValueFact::Unknown,
    );
    let (ca, cb) = func.push_extra(&[]);
    func.append_inst(
        bb0,
        InstRec::new(
            Opcode::Call,
            AliasDomain::SHARED_UNKNOWN,
            clobber_fn.0,
            ca,
            cb,
        ),
        unit_ty,
        ValueFact::Unknown,
    );
    let (ea2, eb2) = func.push_extra(&[dst.0, tmp_addr.0, len64.0]);
    func.append_inst(
        bb0,
        InstRec::new(Opcode::CopyBytes, AliasDomain::unique(0), 1, ea2, eb2),
        unit_ty,
        ValueFact::Unknown,
    );
    func.set_term(bb0, Terminator::Return(None));

    let (opt, _stats) = optimize_function(func, &NoCallees, OptConfig::default());
    let has_64 = opt.blocks.iter().any(|b| {
        b.insts.iter().any(|&v| {
            let r = opt.inst(v);
            if !r.is_dead() && r.op == Opcode::CopyBytes {
                let args = opt.extra_slice(r.a, r.b);
                opt.fact(ValueId(args[2])) == ValueFact::Const(64)
            } else {
                false
            }
        })
    });
    assert!(
        has_64,
        "clobbering call between subcopy and outer copy MUST preserve the 64B copy"
    );
}

fn build_diamond_load_fn(
    name: &str,
    load_alias: AliasDomain,
    deref_bytes: u32,
    load_off: u32,
    protected_unique: bool,
) -> Function {
    let mut types = RecordedTypes::new();
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_u64 = types.intern(
        TypeShape::RawPointer {
            pointee: u64_ty,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut func = Function::new(name, abi, u64_ty, types);
    let bb0 = func.new_block();
    let cond = func.add_param(bool_ty, ValueFact::Unknown, 0);
    let ptr = func.add_param(ptr_u64, ValueFact::NonNull, deref_bytes);
    func.insts_mut()[ptr.index()].alias = load_alias;
    if protected_unique {
        func.protected_unique_mask |= 1u64 << 1;
    }

    let bb_then = func.new_block();
    let bb_else = func.new_block();
    let bb_join = func.new_block();
    let join_p = func.add_block_param(bb_join, u64_ty);

    func.set_term(
        bb0,
        Terminator::Branch {
            cond,
            then_target: JumpTarget {
                block: bb_then,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: bb_else,
                args: RangeU32::EMPTY,
            },
        },
    );
    let loaded = func.append_inst(
        bb_then,
        InstRec::new(Opcode::Load, load_alias, load_off, ptr.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let t_args = func.push_edge_args(&[loaded]);
    func.set_term(
        bb_then,
        Terminator::Goto(JumpTarget {
            block: bb_join,
            args: t_args,
        }),
    );
    let c0 = func.add_const(ConstData::Scalar(0));
    let zero = func.append_inst(
        bb_else,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let e_args = func.push_edge_args(&[zero]);
    func.set_term(
        bb_else,
        Terminator::Goto(JumpTarget {
            block: bb_join,
            args: e_args,
        }),
    );
    func.set_term(bb_join, Terminator::Return(Some(join_p)));
    func
}

#[test]
fn wave9d_deref_speculative_load_folds_frozen_and_unique_blocks_unsafe() {
    // 1. Frozen `&T` within `deref_args` -> MUST fold into branchless Select!
    let f_frozen = build_diamond_load_fn("spec_frozen", AliasDomain::frozen(0), 16, 8, false);
    let (opt_frozen, _) = optimize_function(f_frozen, &NoCallees, OptConfig::default());
    let has_select = opt_frozen.blocks.iter().any(|b| {
        b.insts
            .iter()
            .any(|&v| !opt_frozen.inst(v).is_dead() && opt_frozen.inst(v).op == Opcode::Select)
    });
    assert!(
        has_select && opt_frozen.blocks.len() == 1,
        "frozen in-bounds deref_args diamond should fold to branchless Select"
    );

    // 2. Exclusive `&mut T` (`protected_unique_mask`) within `deref_args` -> MUST fold!
    let f_uniq = build_diamond_load_fn("spec_unique", AliasDomain::unique(0), 8, 0, true);
    let (opt_uniq, _) = optimize_function(f_uniq, &NoCallees, OptConfig::default());
    assert_eq!(
        opt_uniq.blocks.len(),
        1,
        "protected_unique in-bounds deref_args diamond should fold to branchless Select"
    );

    // 3. `!Freeze` / `UnsafeCell` (`SHARED_UNKNOWN`, not protected) -> MUST NOT speculate!
    let f_shared =
        build_diamond_load_fn("spec_shared_unsafe", AliasDomain::SHARED_UNKNOWN, 16, 0, false);
    let (opt_shared, _) = optimize_function(f_shared, &NoCallees, OptConfig::default());
    assert!(
        opt_shared.blocks.len() > 1,
        "SHARED_UNKNOWN (!Freeze) load must NEVER be speculated across a branch"
    );

    // 4. Out-of-bounds offset (`off + 8 = 24 > deref_args = 16`) -> MUST NOT speculate!
    let f_oob = build_diamond_load_fn("spec_oob", AliasDomain::frozen(0), 16, 16, false);
    let (opt_oob, _) = optimize_function(f_oob, &NoCallees, OptConfig::default());
    assert!(
        opt_oob.blocks.len() > 1,
        "out-of-bounds load beyond deref_args must NEVER be speculated"
    );
}

#[test]
fn wave9c_x64_switch_cluster_emits_jump_table_and_bitset_despite_outliers() {
    let mut types = RecordedTypes::new();
    let u32_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: false,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    let make_ret = |f: &mut Function, val: u64| {
        let b = f.new_block();
        let cid = f.add_const(ConstData::Scalar(u128::from(val)));
        let cv = f.append_inst(
            b,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            u32_ty,
            ValueFact::Const(val),
        );
        f.set_term(b, Terminator::Return(Some(cv)));
        JumpTarget {
            block: b,
            args: RangeU32::EMPTY,
        }
    };

    // Case 1: Dense ASCII cluster [45, 48..=57, 65..=70, 95, 97..=102] + far outlier 0xFFFF!
    let mut func = Function::new("wave9c_dense_with_outlier", abi.clone(), u32_ty, types.clone());
    let bb0 = func.new_block();
    let x = func.add_param(u32_ty, ValueFact::Unknown, 0);
    let t_def = make_ret(&mut func, 0);
    let t1 = make_ret(&mut func, 1);
    let t2 = make_ret(&mut func, 2);
    let t3 = make_ret(&mut func, 3);
    let t4 = make_ret(&mut func, 4);
    let t5 = make_ret(&mut func, 5);
    let t_out = make_ret(&mut func, 99);

    let mut cases = Vec::new();
    for k in 48..=57 {
        cases.push((k, t1));
    }
    for k in 65..=70 {
        cases.push((k, t2));
    }
    for k in 97..=102 {
        cases.push((k, t3));
    }
    cases.push((45, t4));
    cases.push((95, t5));
    cases.push((0xFFFF, t_out));
    func.set_term(
        bb0,
        Terminator::Switch {
            discriminant: x,
            cases,
            otherwise: t_def,
        },
    );

    let lir = LirFunction::try_seal(func).expect("seal dense+outlier switch");
    let mfunc = select_instructions(&lir);
    let has_jt = mfunc
        .blocks
        .iter()
        .any(|b| b.insts.iter().any(|i| matches!(i, MInst::JumpTable { .. })));
    assert!(
        has_jt,
        "x64_switch_cluster should emit JumpTable for dense ASCII cluster despite 0xFFFF outlier"
    );
    let mut regalloc_mfunc = mfunc;
    allocate_registers_with_ipra(&mut regalloc_mfunc, None);
    for (k, expected) in [
        (0u64, 0u64),
        (44, 0),
        (45, 4),
        (46, 0),
        (47, 0),
        (48, 1),
        (53, 1),
        (57, 1),
        (58, 0),
        (65, 2),
        (70, 2),
        (71, 0),
        (94, 0),
        (95, 5),
        (96, 0),
        (97, 3),
        (102, 3),
        (103, 0),
        (0xFFFE, 0),
        (0xFFFF, 99),
        (0x10000, 0),
    ] {
        let (got, _) = eval_machine(&regalloc_mfunc, &[k]).expect("eval dense+outlier");
        assert_eq!(got, expected, "dense+outlier mismatch for key {k}");
    }

    // Case 2: Whitespace bitset cluster {9, 10, 13, 32} => ws + far outlier 0x2000 => other!
    let mut f_bt = Function::new("wave9c_bitset_with_outlier", abi, u32_ty, types);
    let bb0_b = f_bt.new_block();
    let xb = f_bt.add_param(u32_ty, ValueFact::Unknown, 0);
    let b_def = make_ret(&mut f_bt, 0);
    let b_ws = make_ret(&mut f_bt, 1);
    let b_out = make_ret(&mut f_bt, 2);
    f_bt.set_term(
        bb0_b,
        Terminator::Switch {
            discriminant: xb,
            cases: vec![(9, b_ws), (10, b_ws), (13, b_ws), (32, b_ws), (0x2000, b_out)],
            otherwise: b_def,
        },
    );
    let lir_bt = LirFunction::try_seal(f_bt).expect("seal bitset+outlier switch");
    let mfunc_bt = select_instructions(&lir_bt);
    let has_bt = mfunc_bt
        .blocks
        .iter()
        .any(|b| b.insts.iter().any(|i| matches!(i, MInst::Bt { .. })));
    assert!(
        has_bt,
        "x64_switch_cluster should emit `bt` bitset for whitespace cluster despite 0x2000 outlier"
    );
    let mut regalloc_bt = mfunc_bt;
    allocate_registers_with_ipra(&mut regalloc_bt, None);
    for (k, expected) in [
        (0u64, 0u64),
        (8, 0),
        (9, 1),
        (10, 1),
        (11, 0),
        (12, 0),
        (13, 1),
        (14, 0),
        (31, 0),
        (32, 1),
        (33, 0),
        (0x1FFF, 0),
        (0x2000, 2),
        (0x2001, 0),
    ] {
        let (got, _) = eval_machine(&regalloc_bt, &[k]).expect("eval bitset+outlier");
        assert_eq!(got, expected, "bitset+outlier mismatch for key {k}");
    }
}
