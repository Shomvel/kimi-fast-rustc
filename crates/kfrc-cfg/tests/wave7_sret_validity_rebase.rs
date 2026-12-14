//! Wave 7 regression tests:
//! - 7A (`sret_nrvo_fix`, `sret_call_slot_elision`, `inplace_subcopy_merge`): Normalized `sret`
//!   NRVO, call-slot copy elision (`Call(sret=slotA) -> CopyBytes(dst, slotA)`), and 1-subcopy
//!   wrapper slot merging (`Ok(payload)`).
//! - 7B (`rust_validity_facts`): `ScalarValidity::Pair` consumption in `ExtractWord`/`Field` and
//!   wrap-around `ScalarValidRange` (`Ordering` `255..=1`) comparison & 1B niche `Discriminant`.
//! - 7C (`x64_rebase`): Folding constant-offset base pointers (`FieldAddr`/`Add`) directly into
//!   SIB `[base + idx*scale + disp]` addressing modes.
//! - 7D (`ipa_fnattr`): Preserving local `Load` forwarding across external calls taking `&T: Freeze`
//!   while staying conservative for `!Freeze` (`UnsafeCell`).

use kfrc_body::{
    BinaryOp, CastKind, EnumLayout, FieldLayout, FunctionAbi, IntegerWidth, Mutability, PassMode,
    RecordedTypes, ScalarValidRange, ScalarValidity, SizeAlign, TagEncoding, TypeShape,
};
use kfrc_cfg_ir::SirFunction;
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    CalleeDecl, CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32,
    StackSlotDecl, Terminator, ValueFact, encode_binop, encode_cast,
};
use kfrc_cfg_opt::forward::NoCallees;
use kfrc_cfg_opt::lowering::lower_sir_to_lir;
use kfrc_cfg_opt::{OptConfig, optimize_function};
use kfrc_cfg_x64::eval::eval_machine;
use kfrc_cfg_x64::lower_to_x86_64;
use kfrc_cfg_x64::mir::MInst;

#[test]
fn wave7a_sret_call_slot_elision_and_inplace_subcopy_merge() {
    // Models a normalized `sret` Rust function:
    //   fn parse_group(sret: PlaceAddress<Result72>, ctx: u64) -> PlaceAddress<Result72> {
    //       let slot_a: Payload64;
    //       callee_sret(&mut slot_a, ctx);            // Call returning PlaceAddress<Payload64>
    //       let wrap: Result72;
    //       CopyBytes(wrap + 8, slot_a, 64);
    //       Store(wrap + 0, 1u64);                    // Ok tag
    //       CopyBytes(sret, wrap, 72);
    //       return sret;
    //   }
    // After 7A (`inplace_subcopy_merge` + `sret_call_slot_elision`), ALL CopyBytes vanish:
    // `callee_sret` writes directly into `sret + 8`, and `Store(sret + 0, 1)` writes the tag!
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
    let ptr_u8_ty = types.intern(
        TypeShape::RawPointer {
            pointee: u8_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let payload64_ty = types.intern(
        TypeShape::Array {
            element: u64_ty,
            length: 8,
        },
        Some(SizeAlign { size: 64, align: 8 }),
    );
    let result72_ty = types.intern(
        TypeShape::Array {
            element: u64_ty,
            length: 9,
        },
        Some(SizeAlign { size: 72, align: 8 }),
    );
    let sret_res_ty = types.intern(
        TypeShape::PlaceAddress {
            pointee: result72_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let sret_pay_ty = types.intern(
        TypeShape::PlaceAddress {
            pointee: payload64_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("parse_group_7a", abi, sret_res_ty, types);
    f.is_nounwind = true;
    let p_sret = f.add_param(sret_res_ty, ValueFact::NonNull, 72);
    f.insts_mut()[p_sret.index()].alias = AliasDomain::unique(0);
    let p_ctx = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();

    let a_slot = AliasDomain::local(0);
    let slot_a = f.add_slot(StackSlotDecl {
        ty: payload64_ty,
        size: 64,
        align: 8,
        alias: a_slot,
        is_indirect_ret: false,
    });
    let w_slot = AliasDomain::local(1);
    let slot_wrap = f.add_slot(StackSlotDecl {
        ty: result72_ty,
        size: 72,
        align: 8,
        alias: w_slot,
        is_indirect_ret: false,
    });

    let c64 = f.add_const(ConstData::Scalar(64));
    let c72 = f.add_const(ConstData::Scalar(72));
    let c1 = f.add_const(ConstData::Scalar(1));

    let v_sa = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, a_slot, slot_a.0, 0, 0),
        sret_pay_ty,
        ValueFact::NonNull,
    );
    let callee_id = f.add_callee(CalleeDecl {
        symbol: "ext_parse_payload64".into(),
        abi: FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (ca, cb) = f.push_extra(&[v_sa.0, p_ctx.0]);
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, callee_id.0, ca, cb),
        sret_pay_ty,
        ValueFact::Unknown,
    );

    let v_wrap = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, w_slot, slot_wrap.0, 0, 0),
        ptr_u8_ty,
        ValueFact::NonNull,
    );
    let v_wrap8 = f.append_inst(
        bb0,
        InstRec::new(Opcode::FieldAddr, w_slot, 8, v_wrap.0, 0),
        ptr_u8_ty,
        ValueFact::NonNull,
    );
    let v_64 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c64.0, 0, 0),
        u64_ty,
        ValueFact::Const(64),
    );
    let (ea1, eb1) = f.push_extra(&[v_wrap8.0, v_sa.0, v_64.0]);
    f.append_inst(
        bb0,
        InstRec::new(Opcode::CopyBytes, w_slot, 1, ea1, eb1),
        unit_ty,
        ValueFact::Unknown,
    );
    let v_tag = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, w_slot, 0, v_wrap.0, v_tag.0),
        unit_ty,
        ValueFact::Unknown,
    );

    let v_72 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c72.0, 0, 0),
        u64_ty,
        ValueFact::Const(72),
    );
    let (ea2, eb2) = f.push_extra(&[p_sret.0, v_wrap.0, v_72.0]);
    f.append_inst(
        bb0,
        InstRec::new(Opcode::CopyBytes, AliasDomain::unique(0), 1, ea2, eb2),
        unit_ty,
        ValueFact::Unknown,
    );
    f.set_term(bb0, Terminator::Return(Some(p_sret)));

    let (opt, _) = optimize_function(f, &NoCallees, OptConfig::default());
    kfrc_cfg_ir::verify::verify_function(&opt).expect("optimized IR must verify");

    let live_copies: usize = opt
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|&&v| !opt.inst(v).is_dead() && opt.inst(v).op == Opcode::CopyBytes)
        .count();
    if live_copies != 0 {
        eprintln!("sret_return_size={:?}, slots={:?}", kfrc_cfg_ir::abi::sret_return_size(&opt), opt.slots);
        for (bi, b) in opt.blocks.iter().enumerate() {
            eprintln!("bb{bi}:");
            for &v in &b.insts {
                let r = opt.inst(v);
                if !r.is_dead() {
                    eprintln!("  v{} = {:?} ty={:?} aux={} a={} b={} alias={:?}", v.0, r.op, opt.types.shape(opt.ty(v)), r.aux, r.a, r.b, r.alias);
                }
            }
            eprintln!("  term: {:?}", b.term);
        }
    }
    assert_eq!(
        live_copies, 0,
        "expected 0 CopyBytes after 7A inplace_subcopy_merge + sret_call_slot_elision, got {live_copies}"
    );
}

#[test]
fn wave7b_scalar_validity_pair_and_wraparound_ordering_lattice() {
    let mut types = RecordedTypes::new();
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let u8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let i8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: true,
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
    // 16B ScalarValidity::Pair whose lane 0 is NonNull (1..=u64::MAX).
    let pair_ty = types.intern(
        TypeShape::Tuple(vec![u64_ty, u64_ty]),
        Some(SizeAlign { size: 16, align: 8 }),
    );
    types.record_scalar_validity(
        pair_ty,
        ScalarValidity::Pair {
            first: Some(ScalarValidRange::new(64, 1, u128::from(u64::MAX)).unwrap()),
            second: None,
            second_offset: 8,
        },
    );
    // Ordering with wrap-around ScalarValidRange 255..=1 (excludes 2..=254).
    let ord_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: true,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let opt_ord_ty = types.intern(
        TypeShape::Adt {
            name: "core::option::Option<Ordering>".into(),
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let ord_adt_ty = types.intern(
        TypeShape::Adt {
            name: "core::cmp::Ordering".into(),
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    types.record_scalar_validity(
        ord_adt_ty,
        ScalarValidity::Scalar(ScalarValidRange::new(8, 255, 1).unwrap()),
    );
    types.enums.insert(
        opt_ord_ty,
        EnumLayout {
            tag: Some(FieldLayout {
                offset: 0,
                ty: u8_ty,
            }),
            encoding: TagEncoding::Niche {
                untagged_variant: 1,
                niche_variants: 0..=0,
                niche_start: 2,
            },
        },
    );
    types.record_semantic_enum(opt_ord_ty, vec![0, 1]);

    let _ = (ord_ty, i8_ty);
    let abi = FunctionAbi {
        args: vec![PassMode::Pair, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("validity_7b", abi, u64_ty, types);
    let p_pair = f.add_param(pair_ty, ValueFact::Unknown, 0);
    let p_ord = f.add_param(ord_adt_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();

    // 1. ExtractWord(p_pair, 0) == 0 must fold to false via ScalarValidity::Pair!
    let w0 = f.append_inst(
        bb0,
        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, p_pair.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let c0_64 = f.add_const(ConstData::Scalar(0));
    let v_zero = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0_64.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let is_null = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Eq),
            w0.0,
            v_zero.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );

    // 2. Transmute(p_ord) -> Option<Ordering>; Discriminant must fold to Some (1) via wrap-around range 255..=1!
    let opt_v = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::Transmute),
            p_ord.0,
            0,
        ),
        opt_ord_ty,
        ValueFact::Unknown,
    );
    let disc = f.append_inst(
        bb0,
        InstRec::new(Opcode::Discriminant, AliasDomain::NONE, 0, opt_v.0, 0),
        u8_ty,
        ValueFact::Unknown,
    );
    let disc64 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::IntToInt),
            disc.0,
            0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let null64 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::IntToInt),
            is_null.0,
            0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let sum = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            disc64.0,
            null64.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.set_term(bb0, Terminator::Return(Some(sum)));

    let (opt, _) = optimize_function(f, &NoCallees, OptConfig::default());
    kfrc_cfg_ir::verify::verify_function(&opt).expect("optimized IR must verify");

    // Entire function must constant-fold to `return 1` (disc=1 + is_null=0)!
    let Terminator::Return(Some(rv)) = opt.blocks[0].term else {
        panic!("expected Return");
    };
    assert_eq!(
        opt.fact(rv),
        ValueFact::Const(1),
        "expected ScalarValidity::Pair + wrap-around Ordering discriminant to fold return value to 1"
    );
}

#[test]
fn wave7c_x64_rebase_folds_constant_offset_into_sib_memop() {
    // Models LICM-hoisted `t = FieldAddr(p, 16)` used inside a loop/block via `IndexAddr(t, idx)` (stride 8).
    // `x64_rebase` folds `t` directly into `mov rax, [rdi + rsi*8 + 16]` with zero `Lea`!
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_u64_ty = types.intern(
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
    let mut f = Function::new("rebase_7c", abi, u64_ty, types);
    let p_base = f.add_param(ptr_u64_ty, ValueFact::NonNull, 40);
    let p_idx = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let bb1 = f.new_block();

    // Put `t = FieldAddr(p_base, 16)` in bb0 (like a loop preheader), use in bb1!
    let t = f.append_inst(
        bb0,
        InstRec::new(Opcode::FieldAddr, AliasDomain::SHARED_UNKNOWN, 16, p_base.0, 0),
        ptr_u64_ty,
        ValueFact::NonNull,
    );
    f.set_term(
        bb0,
        Terminator::Goto(JumpTarget {
            block: bb1,
            args: RangeU32::EMPTY,
        }),
    );

    let elem_ptr = f.append_inst(
        bb1,
        InstRec::new(Opcode::IndexAddr, AliasDomain::SHARED_UNKNOWN, 8, t.0, p_idx.0),
        ptr_u64_ty,
        ValueFact::NonNull,
    );
    let val = f.append_inst(
        bb1,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, elem_ptr.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.set_term(bb1, Terminator::Return(Some(val)));

    let lir = lower_sir_to_lir(SirFunction::new(f)).expect("lower_sir_to_lir");
    let lowered = lower_to_x86_64(&lir);

    let mut saw_rebased_load = false;
    let mut saw_lea = false;
    for blk in &lowered.mfunc.blocks {
        for inst in &blk.insts {
            if let MInst::Load { mem, bytes: 8, .. } = inst
                && mem.index.is_some_and(|(_, sc)| sc == 8)
                && mem.disp == 16
            {
                saw_rebased_load = true;
            }
            if matches!(inst, MInst::Lea { .. }) {
                saw_lea = true;
            }
        }
    }
    assert!(
        saw_rebased_load,
        "expected Load with rebased SIB [base + idx*8 + 16]"
    );
    assert!(
        !saw_lea,
        "expected dead preheader Lea(base, 16) to be eliminated once rebased"
    );

    // Also verify `eval_machine` on a self-contained stack-slot buffer `[u64; 5]` with
    // `FieldAddr(SlotAddr(buf), 16)` in bb0 rebased into `Load([rbp + idx*8 + slot_off + 16])` in bb1!
    let mut types2 = RecordedTypes::new();
    let unit_ty2 = types2.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let u64_ty2 = types2.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let arr5_ty = types2.intern(
        TypeShape::Array {
            element: u64_ty2,
            length: 5,
        },
        Some(SizeAlign { size: 40, align: 8 }),
    );
    let ptr_u64_ty2 = types2.intern(
        TypeShape::RawPointer {
            pointee: u64_ty2,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let abi2 = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f2 = Function::new("rebase_slot_7c", abi2, u64_ty2, types2);
    let p_idx2 = f2.add_param(u64_ty2, ValueFact::Unknown, 0);
    let b0 = f2.new_block();
    let b1 = f2.new_block();
    let sdom = AliasDomain::local(0);
    let sbuf = f2.add_slot(StackSlotDecl {
        ty: arr5_ty,
        size: 40,
        align: 8,
        alias: sdom,
        is_indirect_ret: false,
    });
    let sa = f2.append_inst(
        b0,
        InstRec::new(Opcode::SlotAddr, sdom, sbuf.0, 0, 0),
        ptr_u64_ty2,
        ValueFact::NonNull,
    );
    for (i, w) in [10u64, 20, 30, 40, 50].iter().enumerate() {
        let cid = f2.add_const(ConstData::Scalar(*w as u128));
        let cv = f2.append_inst(
            b0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            u64_ty2,
            ValueFact::Const(*w),
        );
        f2.append_inst(
            b0,
            InstRec::new(Opcode::Store, sdom, (i as u32) * 8, sa.0, cv.0),
            unit_ty2,
            ValueFact::Unknown,
        );
    }
    let t2 = f2.append_inst(
        b0,
        InstRec::new(Opcode::FieldAddr, sdom, 16, sa.0, 0),
        ptr_u64_ty2,
        ValueFact::NonNull,
    );
    f2.set_term(
        b0,
        Terminator::Goto(JumpTarget {
            block: b1,
            args: RangeU32::EMPTY,
        }),
    );
    let ep2 = f2.append_inst(
        b1,
        InstRec::new(Opcode::IndexAddr, sdom, 8, t2.0, p_idx2.0),
        ptr_u64_ty2,
        ValueFact::NonNull,
    );
    let v2 = f2.append_inst(
        b1,
        InstRec::new(Opcode::Load, sdom, 0, ep2.0, 0),
        u64_ty2,
        ValueFact::Unknown,
    );
    f2.set_term(b1, Terminator::Return(Some(v2)));
    let lir2 = lower_sir_to_lir(SirFunction::new(f2)).expect("lower_sir_to_lir");
    let lowered2 = lower_to_x86_64(&lir2);
    for (idx, want) in [(0u64, 30u64), (1, 40), (2, 50)] {
        let got = eval_machine(&lowered2.mfunc, &[idx]).expect("eval_machine").0;
        assert_eq!(got, want, "slot rebase mismatch at idx={idx}");
    }
}

#[test]
fn wave7d_freeze_shared_ref_preserves_local_load_across_call() {
    let run_case = |mark_freeze: bool| -> usize {
        let mut types = RecordedTypes::new();
        let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
        let u64_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let st_ty = types.intern(
            TypeShape::Adt {
                name: if mark_freeze { "FreezeBox" } else { "CellBox" }.into(),
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        if mark_freeze {
            types.record_freeze(st_ty);
        }
        let ref_ty = types.intern(
            TypeShape::Reference {
                pointee: st_ty,
                mutability: Mutability::Not,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let abi = FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("freeze_call_7d", abi, u64_ty, types);
        let p_x = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let bb0 = f.new_block();

        let dom = AliasDomain::local(0);
        let slot = f.add_slot(StackSlotDecl {
            ty: st_ty,
            size: 8,
            align: 8,
            alias: dom,
            is_indirect_ret: false,
        });
        let sa = f.append_inst(
            bb0,
            InstRec::new(Opcode::SlotAddr, dom, slot.0, 0, 0),
            ref_ty,
            ValueFact::NonNull,
        );
        f.append_inst(
            bb0,
            InstRec::new(Opcode::Store, dom, 0, sa.0, p_x.0),
            unit_ty,
            ValueFact::Unknown,
        );
        let cid = f.add_callee(CalleeDecl {
            symbol: "ext_inspect_ref".into(),
            abi: FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Ignore,
                c_variadic: false,
            },
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        });
        let (ca, cb) = f.push_extra(&[sa.0]);
        f.append_inst(
            bb0,
            InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, ca, cb),
            unit_ty,
            ValueFact::Unknown,
        );
        let reload = f.append_inst(
            bb0,
            InstRec::new(Opcode::Load, dom, 0, sa.0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        f.set_term(bb0, Terminator::Return(Some(reload)));

        let (opt, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg_ir::verify::verify_function(&opt).expect("optimized IR must verify");
        opt.blocks
            .iter()
            .flat_map(|b| &b.insts)
            .filter(|&&v| !opt.inst(v).is_dead() && opt.inst(v).op == Opcode::Load)
            .count()
    };

    assert_eq!(
        run_case(true),
        0,
        "expected &FreezeBox shared ref call to preserve Store->Load forwarding (0 loads)"
    );
    assert_eq!(
        run_case(false),
        1,
        "expected !Freeze CellBox shared ref call to conservatively keep reload (1 load)"
    );
}

#[test]
fn wave7a_inplace_subcopy_preserves_mem_replace_snapshot_with_none_alias() {
    // Regression test for `Option::take` (`mem::replace(&mut self.obj, None)`):
    //   CopyBytes(tmp, obj_ptr, 24)    // snapshot old Some(val)
    //   Store(obj_ptr + 0, 0)          // overwrite obj_ptr with None (alias = NONE!)
    //   CopyBytes(sret, tmp, 24)       // return old snapshot
    // `inplace_subcopy_merge` MUST NOT reorder `CopyBytes(sret, obj_ptr, 24)` past `Store(obj_ptr, 0)`!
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
    let ptr_u8_ty = types.intern(
        TypeShape::RawPointer {
            pointee: u8_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let obj24_ty = types.intern(
        TypeShape::Array {
            element: u64_ty,
            length: 3,
        },
        Some(SizeAlign { size: 24, align: 8 }),
    );
    let sret_ty = types.intern(
        TypeShape::PlaceAddress { pointee: obj24_ty },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("mem_replace_snapshot_7a", abi, sret_ty, types);
    let p_sret = f.add_param(sret_ty, ValueFact::NonNull, 24);
    f.insts_mut()[p_sret.index()].alias = AliasDomain::unique(0);
    // Intentionally leave `p_obj` with `AliasDomain::NONE`!
    let p_obj = f.add_param(ptr_u8_ty, ValueFact::NonNull, 24);
    let bb0 = f.new_block();

    let tmp_dom = AliasDomain::local(0);
    let tmp_slot = f.add_slot(StackSlotDecl {
        ty: obj24_ty,
        size: 24,
        align: 8,
        alias: tmp_dom,
        is_indirect_ret: false,
    });
    let c24 = f.add_const(ConstData::Scalar(24));
    let c0 = f.add_const(ConstData::Scalar(0));

    let v_tmp = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, tmp_dom, tmp_slot.0, 0, 0),
        ptr_u8_ty,
        ValueFact::NonNull,
    );
    let v_24 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c24.0, 0, 0),
        u64_ty,
        ValueFact::Const(24),
    );
    let (ea1, eb1) = f.push_extra(&[v_tmp.0, p_obj.0, v_24.0]);
    f.append_inst(
        bb0,
        InstRec::new(Opcode::CopyBytes, tmp_dom, 1, ea1, eb1),
        unit_ty,
        ValueFact::Unknown,
    );
    let v_zero = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::NONE, 0, p_obj.0, v_zero.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let (ea2, eb2) = f.push_extra(&[p_sret.0, v_tmp.0, v_24.0]);
    f.append_inst(
        bb0,
        InstRec::new(Opcode::CopyBytes, AliasDomain::unique(0), 1, ea2, eb2),
        unit_ty,
        ValueFact::Unknown,
    );
    f.set_term(bb0, Terminator::Return(Some(p_sret)));

    let (opt, _) = optimize_function(f, &NoCallees, OptConfig::default());
    kfrc_cfg_ir::verify::verify_function(&opt).expect("optimized IR must verify");

    let mut mem = kfrc_cfg_ir::eval::Memory::new();
    let sret_addr = mem.alloc(24, 8);
    let obj_addr = mem.alloc(24, 8);
    mem.write_u64(obj_addr, 0xCAFE_BABE).unwrap();
    mem.write_u64(obj_addr + 8, 42).unwrap();
    mem.write_u64(obj_addr + 16, 99).unwrap();
    kfrc_cfg_ir::eval::eval_function_with_memory(
        &opt,
        &[
            kfrc_cfg_ir::eval::EvalValue::Scalar(sret_addr),
            kfrc_cfg_ir::eval::EvalValue::Scalar(obj_addr),
        ],
        &kfrc_body::fx_hash::HashMap::default(),
        &mut mem,
    )
    .expect("eval_function_with_memory");

    // `sret` must preserve the pre-Store snapshot `0xCAFE_BABE`, while `obj` is overwritten with 0!
    assert_eq!(mem.read_u64(sret_addr).unwrap(), 0xCAFE_BABE);
    assert_eq!(mem.read_u64(sret_addr + 8).unwrap(), 42);
    assert_eq!(mem.read_u64(sret_addr + 16).unwrap(), 99);
    assert_eq!(mem.read_u64(obj_addr).unwrap(), 0);
}

#[test]
fn wave7a_loop_rotate_lifts_pure_header_inst_used_in_body() {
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
    let ptr_u8_ty = types.intern(
        TypeShape::RawPointer {
            pointee: u8_ty,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let slice_u8_ty = types.intern(
        TypeShape::Slice { element: u8_ty },
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let ref_slice_ty = types.intern(
        TypeShape::Reference {
            pointee: slice_u8_ty,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 16, align: 8 }),
    );

    let abi = FunctionAbi {
        args: vec![PassMode::Pair],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("wave7_rotate_header_use", abi, u64_ty, types);

    let bb0 = f.new_block();
    let bb_hdr = f.new_block();
    let bb_body = f.new_block();
    let bb_exit = f.new_block();

    let p_slice = f.add_param(ref_slice_ty, ValueFact::Unknown, 0);
    let c0 = f.add_const(ConstData::Scalar(0));
    let c4 = f.add_const(ConstData::Scalar(4));
    let v_zero = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let v_four = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c4.0, 0, 0),
        u64_ty,
        ValueFact::Const(4),
    );
    let e_init = f.push_edge_args(&[p_slice, v_zero]);
    f.set_term(
        bb0,
        Terminator::Goto(JumpTarget {
            block: bb_hdr,
            args: e_init,
        }),
    );

    // Header: computes pure `v_len = SliceLen(h_slice)` which is ALSO used in `bb_body`.
    let h_slice = f.add_block_param(bb_hdr, ref_slice_ty);
    let h_acc = f.add_block_param(bb_hdr, u64_ty);
    let v_len = f.append_inst(
        bb_hdr,
        InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, h_slice.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let v_cond = f.append_inst(
        bb_hdr,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Ge),
            v_len.0,
            v_four.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    let e_exit = f.push_edge_args(&[h_acc]);
    f.set_term(
        bb_hdr,
        Terminator::Branch {
            cond: v_cond,
            then_target: JumpTarget {
                block: bb_body,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: bb_exit,
                args: e_exit,
            },
        },
    );

    // Body: reads first byte of chunk, advances slice by 4 using header's `v_len`!
    let v_ptr = f.append_inst(
        bb_body,
        InstRec::new(Opcode::Field, AliasDomain::NONE, 0, h_slice.0, 0),
        ptr_u8_ty,
        ValueFact::NonNull,
    );
    let v_byte = f.append_inst(
        bb_body,
        InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, v_ptr.0, 0),
        u8_ty,
        ValueFact::Unknown,
    );
    let v_b64 = f.append_inst(
        bb_body,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::IntToInt),
            v_byte.0,
            0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let v_acc2 = f.append_inst(
        bb_body,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            h_acc.0,
            v_b64.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let v_ptr2 = f.append_inst(
        bb_body,
        InstRec::new(Opcode::FieldAddr, AliasDomain::NONE, 4, v_ptr.0, 0),
        ptr_u8_ty,
        ValueFact::NonNull,
    );
    let v_len2 = f.append_inst(
        bb_body,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Sub),
            v_len.0,
            v_four.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let v_slice2 = f.append_inst(
        bb_body,
        InstRec::new(Opcode::MakeSlice, AliasDomain::NONE, 0, v_ptr2.0, v_len2.0),
        ref_slice_ty,
        ValueFact::Unknown,
    );
    let e_back = f.push_edge_args(&[v_slice2, v_acc2]);
    f.set_term(
        bb_body,
        Terminator::Goto(JumpTarget {
            block: bb_hdr,
            args: e_back,
        }),
    );

    let r_acc = f.add_block_param(bb_exit, u64_ty);
    f.set_term(bb_exit, Terminator::Return(Some(r_acc)));

    let (opt, stats) = optimize_function(f.clone(), &NoCallees, OptConfig::default());
    assert!(
        stats.loops.loops_rotated >= 1,
        "loop with pure header inst `SliceLen` used in body must rotate; stats={:?}",
        stats.loops
    );
    kfrc_cfg_ir::verify::verify_function(&opt).expect("rotated IR must verify");

    // Verify semantic equivalence across empty, partial, and multi-chunk slices.
    let data: Vec<u8> = (1..=20u8).collect();
    for &n in &[0usize, 3, 4, 12, 19] {
        let mut mem_orig = kfrc_cfg_ir::eval::Memory::new();
        let p_orig = mem_orig.alloc(data.len(), 8);
        mem_orig.write_bytes(p_orig, &data).unwrap();
        let mut mem_opt = mem_orig.clone();
        let arg = [kfrc_cfg_ir::eval::EvalValue::Aggregate(vec![
            kfrc_cfg_ir::eval::EvalValue::Scalar(p_orig),
            kfrc_cfg_ir::eval::EvalValue::Scalar(n as u64),
        ])];
        let orig_res = kfrc_cfg_ir::eval::eval_function_with_memory(
            &f,
            &arg,
            &kfrc_body::fx_hash::HashMap::default(),
            &mut mem_orig,
        )
        .unwrap();
        let opt_res = kfrc_cfg_ir::eval::eval_function_with_memory(
            &opt,
            &arg,
            &kfrc_body::fx_hash::HashMap::default(),
            &mut mem_opt,
        )
        .unwrap();
        assert_eq!(
            orig_res.value.as_u64().unwrap(),
            opt_res.value.as_u64().unwrap(),
            "mismatch for slice len {n}"
        );
    }
}
