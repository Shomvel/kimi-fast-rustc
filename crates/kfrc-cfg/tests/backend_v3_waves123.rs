//! Backend v3 Waves 1–3 regression suite:
//! - Wave 1-A: `CheckedBinOp` constant / identity / unsigned-range folding + dead overflow downgrade
//! - Wave 1-B: Undef-safe Field SROA with `StorageLive` lifetime kills & small scalar loop promotion
//! - Wave 2-A: Stock rustc auto-promotion to `WideMultiRegReturn` (normalized `PlaceAddress` sret)
//!             and `ColdPreserveMost` (`Tier0Cold` + `is_nounwind`)
//! - Wave 2-B: Bounded micro-inline bypass (`<= 24` inst tiny reader helpers above 3600-inst cap)
//! - Wave 3-A: Cold-branch PEA sinking through `NonNull`/`Unique`/`Box` wrappers, `MakeVariant`,
//!             and same-loop-depth back-edges (`sink_bb.loop_depth <= alloc_bb.loop_depth`)
//! - Wave 3-B: `RawVecInner` inlining inheriting caller `T::needs_drop` (`Vec<u8>` vs `Vec<String>`)

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{
    BinaryOp, CastKind, FunctionAbi, HeapAllocDecl, HeapAllocKind, IntegerWidth, Mutability,
    PassMode, RecordedTypes, SizeAlign, TypeShape,
};
use kfrc_cfg::LirFunction;
use kfrc_cfg::abi::select_calling_conv_direct;
use kfrc_cfg::alias::AliasDomain;
use kfrc_cfg::ir::{
    CalleeDecl, CallingConv, CompileTier, ConstData, Function, InstRec, JumpTarget, Opcode,
    RangeU32, StackSlotDecl, Terminator, TrapKind, ValueFact, encode_binop, encode_cast,
};
use kfrc_cfg::opt::forward::{MapCalleeProvider, NoCallees};
use kfrc_cfg::opt::policy::inline::{
    InlineDecision, InlinePolicy, InlineRejectReason, InlineSiteContext,
};
use kfrc_cfg::opt::reducers::run_partial_escape_analysis;
use kfrc_cfg::opt::{OptConfig, PassEnv, optimize_function};
use kfrc_cfg::summary::FunctionSummary;
use kfrc_cfg::verify::verify_function;
use kfrc_cfg::codegen::isel::{MInst, select_instructions};
use kfrc_cfg::codegen::regalloc::allocate_registers;

#[test]
fn test_w1a_checked_binop_folding_const_identity_range() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let u8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let pair_u64 = types.intern(
        TypeShape::Tuple(vec![u64_ty, bool_ty]),
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let pair_u8 = types.intern(
        TypeShape::Tuple(vec![u8_ty, bool_ty]),
        Some(SizeAlign { size: 2, align: 1 }),
    );

    // 1. Const * Const (`32 * 1`) + Identity (`x + 0`) + Range-proven (`(x_u8 as u64) * 4`)
    //    must fold ALL overflow checks to Const(0), prune panic traps, and leave 0 CheckedBinOp!
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("w1a_checked_fold", abi, u64_ty, types.clone());
    let x8 = f.add_param(u8_ty, ValueFact::UnsignedRange { min: 0, max: 255 }, 0);
    let bb0 = f.new_block();
    let bb_ok1 = f.new_block();
    let bb_ok2 = f.new_block();
    let bb_ok3 = f.new_block();
    let bb_trap = f.new_block();
    f.blocks[bb_trap.index()].is_cold = true;

    let c32_id = f.add_const(ConstData::Scalar(32));
    let c32 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c32_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(32),
    );
    let c1_id = f.add_const(ConstData::Scalar(1));
    let c1 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    let cb_const = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::CheckedBinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::MulWithOverflow),
            c32.0,
            c1.0,
        ),
        pair_u64,
        ValueFact::Unknown,
    );
    let v_const = f.append_inst(
        bb0,
        InstRec::new(Opcode::Field, AliasDomain::NONE, 0, cb_const.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let ovf_const = f.append_inst(
        bb0,
        InstRec::new(Opcode::Field, AliasDomain::NONE, 1, cb_const.0, 0),
        bool_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Branch {
        cond: ovf_const,
        then_target: JumpTarget {
            block: bb_trap,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: bb_ok1,
            args: RangeU32::EMPTY,
        },
    };

    // bb_ok1: identity `(x8 as u64) + 0`
    let x64 = f.append_inst(
        bb_ok1,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::IntToInt),
            x8.0,
            0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let c0_id = f.add_const(ConstData::Scalar(0));
    let c0 = f.append_inst(
        bb_ok1,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let cb_id = f.append_inst(
        bb_ok1,
        InstRec::new(
            Opcode::CheckedBinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::AddWithOverflow),
            x64.0,
            c0.0,
        ),
        pair_u64,
        ValueFact::Unknown,
    );
    let v_id = f.append_inst(
        bb_ok1,
        InstRec::new(Opcode::Field, AliasDomain::NONE, 0, cb_id.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let ovf_id = f.append_inst(
        bb_ok1,
        InstRec::new(Opcode::Field, AliasDomain::NONE, 1, cb_id.0, 0),
        bool_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb_ok1.index()].term = Terminator::Branch {
        cond: ovf_id,
        then_target: JumpTarget {
            block: bb_trap,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: bb_ok2,
            args: RangeU32::EMPTY,
        },
    };

    // bb_ok2: range-proven `v_id * 4` (`max = 255 * 4 = 1020 <= u64::MAX`)
    let c4_id = f.add_const(ConstData::Scalar(4));
    let c4 = f.append_inst(
        bb_ok2,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c4_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(4),
    );
    let cb_rng = f.append_inst(
        bb_ok2,
        InstRec::new(
            Opcode::CheckedBinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::MulWithOverflow),
            v_id.0,
            c4.0,
        ),
        pair_u64,
        ValueFact::Unknown,
    );
    let v_rng = f.append_inst(
        bb_ok2,
        InstRec::new(Opcode::Field, AliasDomain::NONE, 0, cb_rng.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let ovf_rng = f.append_inst(
        bb_ok2,
        InstRec::new(Opcode::Field, AliasDomain::NONE, 1, cb_rng.0, 0),
        bool_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb_ok2.index()].term = Terminator::Branch {
        cond: ovf_rng,
        then_target: JumpTarget {
            block: bb_trap,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: bb_ok3,
            args: RangeU32::EMPTY,
        },
    };

    let sum = f.append_inst(
        bb_ok3,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            v_const.0,
            v_rng.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb_ok3.index()].term = Terminator::Return(Some(sum));
    f.blocks[bb_trap.index()].term = Terminator::Trap {
        reason: TrapKind::Overflow,
    };
    f.analyze_cfg_and_escapes();

    let (opt, _) = optimize_function(f, &NoCallees, OptConfig::default());
    verify_function(&opt).expect("optimized CheckedBinOp fn must verify");
    let checked_cnt = opt
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|&&v| !opt.inst(v).is_dead() && opt.inst(v).op == Opcode::CheckedBinOp)
        .count();
    assert_eq!(
        checked_cnt, 0,
        "all const/identity/range-proven CheckedBinOps must fold/downgrade"
    );
    let trap_cnt = opt
        .blocks
        .iter()
        .filter(|b| matches!(b.term, Terminator::Trap { .. }))
        .count();
    assert_eq!(trap_cnt, 0, "all dead overflow trap branches must be pruned");

    // 2. Negative overflow case: `250u8 + 10u8` MUST fold overflow flag to `1` (`true`)!
    let abi2 = FunctionAbi {
        args: vec![],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f2 = Function::new("w1a_u8_ovf", abi2, bool_ty, types);
    let b0 = f2.new_block();
    let c250_id = f2.add_const(ConstData::Scalar(250));
    let c250 = f2.append_inst(
        b0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c250_id.0, 0, 0),
        u8_ty,
        ValueFact::Const(250),
    );
    let c10_id = f2.add_const(ConstData::Scalar(10));
    let c10 = f2.append_inst(
        b0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c10_id.0, 0, 0),
        u8_ty,
        ValueFact::Const(10),
    );
    let cb = f2.append_inst(
        b0,
        InstRec::new(
            Opcode::CheckedBinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::AddWithOverflow),
            c250.0,
            c10.0,
        ),
        pair_u8,
        ValueFact::Unknown,
    );
    let ovf = f2.append_inst(
        b0,
        InstRec::new(Opcode::Field, AliasDomain::NONE, 1, cb.0, 0),
        bool_ty,
        ValueFact::Unknown,
    );
    f2.blocks[b0.index()].term = Terminator::Return(Some(ovf));
    f2.analyze_cfg_and_escapes();
    let (opt2, _) = optimize_function(f2, &NoCallees, OptConfig::default());
    verify_function(&opt2).expect("u8 overflow fn must verify");
    let Terminator::Return(Some(rv)) = opt2.blocks[0].term else {
        panic!("expected constant bool return");
    };
    assert_eq!(opt2.fact(rv), ValueFact::Const(1), "250u8 + 10u8 must overflow");
}

#[test]
fn test_w1b_undef_safe_field_sroa_option_u8_loop() {
    for with_storage_live in [true, false] {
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
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
        let opt_u8_ty = types.intern(
            TypeShape::Tuple(vec![u8_ty, u8_ty]),
            Some(SizeAlign { size: 2, align: 1 }),
        );
        let ptr_opt = types.intern(
            TypeShape::PlaceAddress { pointee: opt_u8_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );

        let abi = FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new(
            if with_storage_live {
                "w1b_opt_u8_sl"
            } else {
                "w1b_opt_u8_hoisted"
            },
            abi,
            u64_ty,
            types,
        );
        let n_end = f.add_param(u8_ty, ValueFact::UnsignedRange { min: 0, max: 32 }, 0);
        let slot = f.add_slot(StackSlotDecl {
            ty: opt_u8_ty,
            size: 2,
            align: 1,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });

        let bb0 = f.new_block();
        let bb_hdr = f.new_block();
        let bb_some = f.new_block();
        let bb_none = f.new_block();
        let bb_merge = f.new_block();
        let bb_body = f.new_block();
        let bb_exit = f.new_block();
        for b in [bb_hdr, bb_some, bb_none, bb_merge, bb_body] {
            f.blocks[b.index()].loop_depth = 1;
        }

        let c0_u8_id = f.add_const(ConstData::Scalar(0));
        let c0_u8 = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c0_u8_id.0, 0, 0),
            u8_ty,
            ValueFact::Const(0),
        );
        let c1_u8_id = f.add_const(ConstData::Scalar(1));
        let c1_u8 = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c1_u8_id.0, 0, 0),
            u8_ty,
            ValueFact::Const(1),
        );
        let c0_u64_id = f.add_const(ConstData::Scalar(0));
        let c0_u64 = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c0_u64_id.0, 0, 0),
            u64_ty,
            ValueFact::Const(0),
        );
        let entry_args = f.push_edge_args(&[c0_u8, c0_u64]);
        f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget {
            block: bb_hdr,
            args: entry_args,
        });

        // bb_hdr(j_cur: u8, acc: u64)
        let j_cur = f.add_block_param(bb_hdr, u8_ty);
        let acc = f.add_block_param(bb_hdr, u64_ty);
        if with_storage_live {
            f.append_inst(
                bb_hdr,
                InstRec::new(Opcode::StorageLive, AliasDomain::local(0), slot.0, 0, 0),
                unit_ty,
                ValueFact::Unknown,
            );
        }
        let cond = f.append_inst(
            bb_hdr,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Lt),
                j_cur.0,
                n_end.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb_hdr.index()].term = Terminator::Branch {
            cond,
            then_target: JumpTarget {
                block: bb_some,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: bb_none,
                args: RangeU32::EMPTY,
            },
        };

        // bb_some: store tag=1 at off=0, payload=j_cur at off=1
        let sa_s = f.append_inst(
            bb_some,
            InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0),
            ptr_opt,
            ValueFact::NonNull,
        );
        f.append_inst(
            bb_some,
            InstRec::new(Opcode::Store, AliasDomain::local(0), 0, sa_s.0, c1_u8.0),
            unit_ty,
            ValueFact::Unknown,
        );
        f.append_inst(
            bb_some,
            InstRec::new(Opcode::Store, AliasDomain::local(0), 1, sa_s.0, j_cur.0),
            unit_ty,
            ValueFact::Unknown,
        );
        let j_next_some = f.append_inst(
            bb_some,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Add),
                j_cur.0,
                c1_u8.0,
            ),
            u8_ty,
            ValueFact::Unknown,
        );
        let some_args = f.push_edge_args(&[j_next_some]);
        f.blocks[bb_some.index()].term = Terminator::Goto(JumpTarget {
            block: bb_merge,
            args: some_args,
        });

        // bb_none: store ONLY tag=0 at off=0 (off=1 left UNDEF!)
        let sa_n = f.append_inst(
            bb_none,
            InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0),
            ptr_opt,
            ValueFact::NonNull,
        );
        f.append_inst(
            bb_none,
            InstRec::new(Opcode::Store, AliasDomain::local(0), 0, sa_n.0, c0_u8.0),
            unit_ty,
            ValueFact::Unknown,
        );
        let none_args = f.push_edge_args(&[j_cur]);
        f.blocks[bb_none.index()].term = Terminator::Goto(JumpTarget {
            block: bb_merge,
            args: none_args,
        });

        // bb_merge(j_after: u8): load tag at off=0, branch to bb_body / bb_exit
        let j_after = f.add_block_param(bb_merge, u8_ty);
        let sa_m = f.append_inst(
            bb_merge,
            InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0),
            ptr_opt,
            ValueFact::NonNull,
        );
        let tag = f.append_inst(
            bb_merge,
            InstRec::new(Opcode::Load, AliasDomain::local(0), 0, sa_m.0, 0),
            u8_ty,
            ValueFact::Unknown,
        );
        let is_some = f.append_inst(
            bb_merge,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Ne),
                tag.0,
                c0_u8.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb_merge.index()].term = Terminator::Branch {
            cond: is_some,
            then_target: JumpTarget {
                block: bb_body,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: bb_exit,
                args: RangeU32::EMPTY,
            },
        };

        // bb_body: load payload at off=1, accumulate into `acc`, loop back to bb_hdr!
        let sa_b = f.append_inst(
            bb_body,
            InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0),
            ptr_opt,
            ValueFact::NonNull,
        );
        let payload = f.append_inst(
            bb_body,
            InstRec::new(Opcode::Load, AliasDomain::local(0), 1, sa_b.0, 0),
            u8_ty,
            ValueFact::Unknown,
        );
        let payload64 = f.append_inst(
            bb_body,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                payload.0,
                0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        let acc_next = f.append_inst(
            bb_body,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Add),
                acc.0,
                payload64.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        if with_storage_live {
            f.append_inst(
                bb_body,
                InstRec::new(Opcode::StorageDead, AliasDomain::local(0), slot.0, 0, 0),
                unit_ty,
                ValueFact::Unknown,
            );
        }
        let back_args = f.push_edge_args(&[j_after, acc_next]);
        f.blocks[bb_body.index()].term = Terminator::Goto(JumpTarget {
            block: bb_hdr,
            args: back_args,
        });

        f.blocks[bb_exit.index()].term = Terminator::Return(Some(acc));
        f.analyze_cfg_and_escapes();

        let (opt, _) = optimize_function(f, &NoCallees, OptConfig::default());
        verify_function(&opt).expect("undef-safe SROA loop must verify");
        let mem_ops = opt
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|&&v| {
                !opt.inst(v).is_dead() && matches!(opt.inst(v).op, Opcode::Load | Opcode::Store)
            })
            .count();
        assert_eq!(
            mem_ops, 0,
            "Option<u8> loop (with_storage_live={with_storage_live}) must promote BOTH tag & payload to SSA with 0 Load/Store"
        );
    }
}

#[test]
fn test_w2a_stock_rustc_auto_wide_multireg_and_cold_preserve_most() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let res32_ty = types.intern(
        TypeShape::Array {
            element: u64_ty,
            length: 4,
        },
        Some(SizeAlign { size: 32, align: 8 }),
    );
    let sret_ty = types.intern(
        TypeShape::PlaceAddress { pointee: res32_ty },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    // 1. Real-rustc normalized sret (`abi.ret = Direct`, `return_ty = PlaceAddress { res32_ty }`,
    //    `Return(Some(sret_param))`): Stock rustc MUST auto-select `WideMultiRegReturn { gprs: 4, xmms: 0 }`!
    let norm_abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut callee = Function::new("parse_value_norm_sret", norm_abi.clone(), sret_ty, types.clone());
    let sret_p = callee.add_param(sret_ty, ValueFact::NonNull, 32);
    let x = callee.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = callee.new_block();
    for k in 0..4u32 {
        callee.append_inst(
            bb0,
            InstRec::new(Opcode::Store, AliasDomain::unique(0), k * 8, sret_p.0, x.0),
            unit_ty,
            ValueFact::Unknown,
        );
    }
    callee.blocks[bb0.index()].term = Terminator::Return(Some(sret_p));
    callee.analyze_cfg_and_escapes();
    callee.recompute_uses();

    assert_eq!(
        select_calling_conv_direct(&callee, true, false),
        CallingConv::WideMultiRegReturn { gprs: 4, xmms: 0 },
        "Stock rustc internal normalized 32B sret must auto-select WideMultiRegReturn(4)"
    );
    // Exported or address-taken MUST stay SysV.
    assert_eq!(select_calling_conv_direct(&callee, false, false), CallingConv::SysV);
    assert_eq!(select_calling_conv_direct(&callee, true, true), CallingConv::SysV);

    // Lower callee through x64 isel + Wimmer and verify 4 GPR return regs even with `Return(Some(sret_p))`!
    callee.calling_conv = CallingConv::WideMultiRegReturn { gprs: 4, xmms: 0 };
    verify_function(&callee).expect("normalized WideMultiRegReturn callee must verify");
    let lir = LirFunction::try_seal(callee).unwrap();
    let mut mf = select_instructions(&lir);
    let _ = allocate_registers(&mut mf);
    let ret_regs = mf
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .find_map(|i| match i {
            MInst::Ret { ret_regs, .. } => Some(ret_regs.clone()),
            _ => None,
        })
        .expect("expected Ret");
    assert_eq!(
        ret_regs.len(),
        4,
        "normalized sret WideMultiRegReturn must return in 4 GPRs, got {ret_regs:?}"
    );

    // 2. Caller calling normalized `WideMultiRegReturn` callee omits sret arg 0 and gets 4 `extra_rets`!
    let caller_abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut caller = Function::new("call_parse_value", caller_abi, u64_ty, types.clone());
    let cx = caller.add_param(u64_ty, ValueFact::Unknown, 0);
    let slot = caller.add_slot(StackSlotDecl {
        ty: res32_ty,
        size: 32,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let cid = caller.add_callee(CalleeDecl {
        symbol: "parse_value_norm_sret".into(),
        abi: norm_abi,
        calling_conv: CallingConv::WideMultiRegReturn { gprs: 4, xmms: 0 },
        atomic_kind: None,
    });
    let cb0 = caller.new_block();
    let sa = caller.append_inst(
        cb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0),
        sret_ty,
        ValueFact::NonNull,
    );
    let (s, l) = caller.push_extra(&[sa.0, cx.0]);
    let _call_ret = caller.append_inst(
        cb0,
        InstRec::new(Opcode::Call, AliasDomain::NONE, cid.0, s, l),
        sret_ty,
        ValueFact::NonNull,
    );
    let w3 = caller.append_inst(
        cb0,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 24, sa.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    caller.blocks[cb0.index()].term = Terminator::Return(Some(w3));
    caller.analyze_cfg_and_escapes();
    caller.recompute_uses();
    let caller_lir = LirFunction::try_seal(caller).unwrap();
    let caller_mf = select_instructions(&caller_lir);
    let call_check = caller_mf
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .find_map(|i| match i {
            MInst::CallDirect {
                args, extra_rets, ..
            } => Some((args.len(), extra_rets.len())),
            _ => None,
        })
        .expect("expected CallDirect");
    assert_eq!(
        call_check,
        (1, 4),
        "normalized WideMultiRegReturn caller must pass 1 arg (sret omitted) and receive 4 extra_rets"
    );

    // 3. Stock rustc `Tier0Cold` + `is_nounwind` auto-selects `ColdPreserveMost`!
    let cold_abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut cold_fn = Function::new("cold_err_ctor", cold_abi, u64_ty, types);
    let cp = cold_fn.add_param(u64_ty, ValueFact::Unknown, 0);
    let cbb = cold_fn.new_block();
    cold_fn.blocks[cbb.index()].term = Terminator::Return(Some(cp));
    cold_fn.compile_tier = CompileTier::Tier0Cold;
    cold_fn.is_nounwind = false;
    assert_eq!(
        select_calling_conv_direct(&cold_fn, true, false),
        CallingConv::SysV,
        "ColdPreserveMost MUST be rejected when is_nounwind == false (S10)"
    );
    cold_fn.is_nounwind = true;
    assert_eq!(
        select_calling_conv_direct(&cold_fn, true, false),
        CallingConv::ColdPreserveMost,
        "Stock rustc internal Tier0Cold nounwind fn must auto-select ColdPreserveMost"
    );
}

#[test]
fn test_w2b_micro_inline_bypass_above_3600_insts() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let make_chain = |name: &str, n: usize| -> Function {
        let mut f = Function::new(name, abi.clone(), u64_ty, types.clone());
        let mut cur = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let b0 = f.new_block();
        let c1_id = f.add_const(ConstData::Scalar(1));
        let c1 = f.append_inst(
            b0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0),
            u64_ty,
            ValueFact::Const(1),
        );
        for _ in 0..n {
            cur = f.append_inst(
                b0,
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::Add),
                    cur.0,
                    c1.0,
                ),
                u64_ty,
                ValueFact::Unknown,
            );
        }
        f.blocks[b0.index()].term = Terminator::Return(Some(cur));
        f.analyze_cfg_and_escapes();
        f
    };

    let caller = make_chain("huge_parser", 10);
    let tiny_reader = make_chain("peek_byte", 10);
    let big_helper = make_chain("parse_big", 50);
    let sum_tiny = FunctionSummary::compute(&tiny_reader);
    let sum_big = FunctionSummary::compute(&big_helper);

    let mut bodies = HashMap::default();
    let mut summaries = HashMap::default();
    bodies.insert("peek_byte".into(), tiny_reader.clone());
    bodies.insert("parse_big".into(), big_helper.clone());
    summaries.insert("peek_byte".into(), sum_tiny.clone());
    summaries.insert("parse_big".into(), sum_big.clone());
    let mut hint_inline = HashSet::default();
    hint_inline.insert("peek_byte".into());
    hint_inline.insert("parse_big".into());
    let provider = MapCalleeProvider {
        bodies: &bodies,
        summaries: &summaries,
        sole_call_sites: None,
        no_inline: None,
        always_inline: None,
        hint_inline: Some(&hint_inline),
        target_features: None,
        incoming: None,
    };
    let arg = caller.param_values[0];

    // At `projected_insts = 4200` (> 3600), tiny `#[inline]` reader (<= 24 insts) MUST inline!
    let dec_tiny = InlinePolicy::evaluate(
        &InlineSiteContext {
            caller: &caller,
            callee_sym: "peek_byte",
            callee_fn: &tiny_reader,
            summary: &sum_tiny,
            args: &[arg],
            arg_const_mask: 0,
            arg_slot_mask: 0,
            arg_fn_mask: 0,
            in_loop: true,
            in_cold: false,
            in_rare_arm: false,
            caller_has_wide_switch: false,
            inline_depth: 0,
            repeat_count: 2,
            projected_insts: 4200,
            hot_growth_used: 0,
            ord_growth_used: 0,
            priority_approved: None,
            pruned_residual_preview: None,
        },
        &provider,
        PassEnv::get(),
    );
    assert!(
        dec_tiny.should_inline(),
        "Wave 2-B micro-reader (<= 24 insts) must bypass 3600 cap, got {dec_tiny:?}"
    );

    // At `projected_insts = 4200`, larger 50-inst helper MUST STILL be rejected by CallerHardCapExceeded!
    let dec_big = InlinePolicy::evaluate(
        &InlineSiteContext {
            caller: &caller,
            callee_sym: "parse_big",
            callee_fn: &big_helper,
            summary: &sum_big,
            args: &[arg],
            arg_const_mask: 0,
            arg_slot_mask: 0,
            arg_fn_mask: 0,
            in_loop: true,
            in_cold: false,
            in_rare_arm: false,
            caller_has_wide_switch: false,
            inline_depth: 0,
            repeat_count: 0,
            projected_insts: 4200,
            hot_growth_used: 0,
            ord_growth_used: 0,
            priority_approved: None,
            pruned_residual_preview: None,
        },
        &provider,
        PassEnv::get(),
    );
    assert_eq!(
        dec_big,
        InlineDecision::Reject(InlineRejectReason::CallerHardCapExceeded),
        "50-inst callee above 3600 cap must still be rejected"
    );
}

#[test]
fn test_w3a_pea_cold_sink_box_wrapper_make_variant_and_same_loop_depth() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let ptr_u8 = types.intern(
        TypeShape::RawPointer {
            pointee: u64_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let box_ty = types.intern(
        TypeShape::Tuple(vec![ptr_u8, unit_ty]),
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let res_ty = types.intern(
        TypeShape::Tuple(vec![u64_ty, box_ty]),
        Some(SizeAlign { size: 16, align: 8 }),
    );

    // Build a loop-local allocation (`loop_depth = 1`) where `Box::new` wraps `HeapAlloc` in
    // 2-field `MakeAggregate([ptr, ZST])` AND eagerly builds `MakeVariant(Err, [box])`, while
    // the hot branch frees `box` and loops back to `bb_hdr` and the cold branch returns `Err`!
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Pair,
        c_variadic: false,
    };
    let mut f = Function::new("pea_box_cold_sink_loop", abi, res_ty, types);
    let x = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let cond = f.add_param(bool_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let bb_hdr = f.new_block();
    let bb_ok = f.new_block();
    let bb_err = f.new_block();
    f.blocks[bb_hdr.index()].loop_depth = 1;
    f.blocks[bb_ok.index()].loop_depth = 1;
    f.blocks[bb_err.index()].loop_depth = 1;
    f.blocks[bb_err.index()].is_cold = true;

    let c0_id = f.add_const(ConstData::Scalar(0));
    let c0 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let c8_id = f.add_const(ConstData::Scalar(8));
    let c8 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c8_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(8),
    );
    let zst_id = f.add_const(ConstData::ZeroSized);
    let zst = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, zst_id.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    let e_args = f.push_edge_args(&[c0]);
    f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget {
        block: bb_hdr,
        args: e_args,
    });

    // bb_hdr(iter: u64): HeapAlloc(8, 8) -> Store(p, x) -> MakeAggregate([p, zst]) (`Box`)
    // -> eager MakeVariant(Err=1, [box]) -> Branch(cond, bb_ok, bb_err)
    let iter_v = f.add_block_param(bb_hdr, u64_ty);
    let hid = f.add_heap_alloc(HeapAllocDecl {
        kind: HeapAllocKind::BoxedObject,
        elem_ty: Some(u64_ty),
        zeroed: false,
        elem_needs_drop: false,
        elidable_std_alloc: true,
        alloc_sym: None,
    });
    let alloc_v = f.append_inst(
        bb_hdr,
        InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), hid, c8.0, c8.0),
        ptr_u8,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb_hdr,
        InstRec::new(Opcode::Store, AliasDomain::unique(0), 0, alloc_v.0, x.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let (bs, bl) = f.push_extra(&[alloc_v.0, zst.0]);
    let box_v = f.append_inst(
        bb_hdr,
        InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, bs, bl),
        box_ty,
        ValueFact::Unknown,
    );
    let (vs, vl) = f.push_extra(&[box_v.0]);
    let err_var = f.append_inst(
        bb_hdr,
        InstRec::new(Opcode::MakeVariant, AliasDomain::NONE, 1, vs, vl),
        res_ty,
        ValueFact::KnownVariant(1),
    );
    f.blocks[bb_hdr.index()].term = Terminator::Branch {
        cond,
        then_target: JumpTarget {
            block: bb_ok,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: bb_err,
            args: RangeU32::EMPTY,
        },
    };

    // bb_ok (hot path): free `box_v` and loop back to `bb_hdr`
    let (fs, fl) = f.push_extra(&[box_v.0, c8.0, c8.0]);
    f.append_inst(
        bb_ok,
        InstRec::new(Opcode::HeapFree, AliasDomain::unique(0), 0, fs, fl),
        unit_ty,
        ValueFact::Unknown,
    );
    let back_args = f.push_edge_args(&[iter_v]);
    f.blocks[bb_ok.index()].term = Terminator::Goto(JumpTarget {
        block: bb_hdr,
        args: back_args,
    });

    // bb_err (cold branch, same loop_depth = 1): return `err_var`!
    f.blocks[bb_err.index()].term = Terminator::Return(Some(err_var));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    verify_function(&f).expect("initial pea_box_cold_sink_loop must verify");

    let stats = run_partial_escape_analysis(&mut f, &NoCallees);
    verify_function(&f).expect("post-PEA pea_box_cold_sink_loop must verify");
    assert_eq!(
        stats.sunk_allocs, 1,
        "PEA must sink Box::new through 2-field Box MakeAggregate + MakeVariant at same loop depth"
    );
    let hot_allocs = f.blocks[bb_hdr.index()]
        .insts
        .iter()
        .filter(|&&v| !f.inst(v).is_dead() && f.inst(v).op == Opcode::HeapAlloc)
        .count();
    let cold_allocs = f.blocks[bb_err.index()]
        .insts
        .iter()
        .filter(|&&v| !f.inst(v).is_dead() && f.inst(v).op == Opcode::HeapAlloc)
        .count();
    assert_eq!(hot_allocs, 0, "hot loop header must have 0 HeapAlloc after sinking");
    assert_eq!(cold_allocs, 1, "cold error branch must hold the sunk HeapAlloc");
}

#[test]
fn test_w3b_raw_vec_inner_inlining_inherits_caller_elem_needs_drop() {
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
    let ptr_u8 = types.intern(
        TypeShape::RawPointer {
            pointee: u8_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let string_ty = types.intern(
        TypeShape::Tuple(vec![ptr_u8, u64_ty, u64_ty]),
        Some(SizeAlign { size: 24, align: 8 }),
    );

    // Type-erased `RawVecInner::with_capacity_in` has `elem_ty: None, elem_needs_drop: true`.
    let inner_abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut raw_inner = Function::new(
        "RawVecInner::with_capacity_in",
        inner_abi.clone(),
        ptr_u8,
        types.clone(),
    );
    let sz_p = raw_inner.add_param(u64_ty, ValueFact::Unknown, 0);
    let al_p = raw_inner.add_param(u64_ty, ValueFact::Unknown, 0);
    let ib0 = raw_inner.new_block();
    let hid = raw_inner.add_heap_alloc(HeapAllocDecl {
        kind: HeapAllocKind::GrowableBuf,
        elem_ty: None,
        zeroed: false,
        elem_needs_drop: true,
        elidable_std_alloc: true,
        alloc_sym: None,
    });
    let ha = raw_inner.append_inst(
        ib0,
        InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(0), hid, sz_p.0, al_p.0),
        ptr_u8,
        ValueFact::Unknown,
    );
    raw_inner.blocks[ib0.index()].term = Terminator::Return(Some(ha));
    raw_inner.analyze_cfg_and_escapes();
    let inner_sum = FunctionSummary::compute(&raw_inner);

    let run_caller = |name: &str, elem_info: Option<(kfrc_body::TyId, bool)>| -> HeapAllocDecl {
        let mut caller = Function::new(name, inner_abi.clone(), ptr_u8, types.clone());
        caller.container_elem_info = elem_info;
        let s = caller.add_param(u64_ty, ValueFact::Unknown, 0);
        let a = caller.add_param(u64_ty, ValueFact::Unknown, 0);
        let b0 = caller.new_block();
        let cid = caller.add_callee(CalleeDecl {
            symbol: "RawVecInner::with_capacity_in".into(),
            abi: inner_abi.clone(),
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        });
        let (es, el) = caller.push_extra(&[s.0, a.0]);
        let r = caller.append_inst(
            b0,
            InstRec::new(Opcode::Call, AliasDomain::NONE, cid.0, es, el),
            ptr_u8,
            ValueFact::Unknown,
        );
        caller.blocks[b0.index()].term = Terminator::Return(Some(r));
        caller.analyze_cfg_and_escapes();

        let mut bodies = HashMap::default();
        let mut summaries = HashMap::default();
        bodies.insert("RawVecInner::with_capacity_in".into(), raw_inner.clone());
        summaries.insert("RawVecInner::with_capacity_in".into(), inner_sum.clone());
        let mut always_inline = HashSet::default();
        always_inline.insert("RawVecInner::with_capacity_in".into());
        let provider = MapCalleeProvider {
            bodies: &bodies,
            summaries: &summaries,
            sole_call_sites: None,
            no_inline: None,
            always_inline: Some(&always_inline),
            hint_inline: None,
            target_features: None,
            incoming: None,
        };
        let (opt, _) = optimize_function(caller, &provider, OptConfig::default());
        verify_function(&opt).expect("inlined RawVec caller must verify");
        let ha_aux = opt
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .find_map(|&v| {
                let rec = opt.inst(v);
                (!rec.is_dead() && rec.op == Opcode::HeapAlloc).then_some(rec.aux)
            })
            .expect("expected inlined HeapAlloc");
        opt.heap_alloc_decl(ha_aux)
    };

    // 1. Vec<u8> / RawVec<u8>: refines `elem_ty = Some(u8), elem_needs_drop = false`!
    let decl_u8 = run_caller("RawVec::<u8>::with_capacity_in", Some((u8_ty, false)));
    assert_eq!(decl_u8.kind, HeapAllocKind::GrowableBuf);
    assert_eq!(decl_u8.elem_ty, Some(u8_ty));
    assert!(
        !decl_u8.elem_needs_drop,
        "RawVec<u8> must inherit elem_needs_drop = false"
    );

    // 2. Vec<String> / RawVec<String>: preserves `elem_needs_drop = true` (S3 soundness)!
    let decl_str = run_caller("RawVec::<String>::with_capacity_in", Some((string_ty, true)));
    assert_eq!(decl_str.kind, HeapAllocKind::GrowableBuf);
    assert_eq!(decl_str.elem_ty, Some(string_ty));
    assert!(
        decl_str.elem_needs_drop,
        "RawVec<String> MUST preserve elem_needs_drop = true"
    );

    // 3. Unknown caller (`container_elem_info = None`): stays conservatively `elem_needs_drop = true`!
    let decl_none = run_caller("unknown_caller", None);
    assert!(decl_none.elem_needs_drop);
}
