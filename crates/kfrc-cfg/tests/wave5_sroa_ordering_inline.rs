//! Wave 5 regression tests:
//! - 5A: Naturally-aligned `CopyBytes` gap splitting retires 24B `Result`-like slots
//!   without straddling `+8`/`+16` payload fields.
//! - 5B: Semantic `Ordering` / `Option<Ordering>` `Discriminant`, `Switch`, and `Branch`
//!   folding eliminates `BinaryOp::Cmp` and impossible niche `None == 2` branches.
//! - 5D: `inherited_hot` callers do not starve small loop-free helpers in `in_rare_arm`.

use kfrc_body::{
    BinaryOp, CastKind, EnumLayout, FieldLayout, FunctionAbi, IntegerWidth, Mutability, PassMode,
    RecordedTypes, SizeAlign, TagEncoding, TypeShape,
};
use kfrc_cfg_ir::SirFunction;
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32, StackSlotDecl, Terminator,
    ValueFact, decode_binop, encode_binop, encode_cast,
};
use kfrc_cfg_ir::summary::FunctionSummary;
use kfrc_cfg_opt::forward::{CalleeProvider, IncomingCalls, NoCallees};
use kfrc_cfg_opt::lowering::lower_sir_to_lir;
use kfrc_cfg_opt::policy::inline::{InlinePolicy, InlineSiteContext};
use kfrc_cfg_opt::{OptConfig, PassEnv, optimize_function};
use kfrc_cfg_x64::eval::eval_machine;
use kfrc_cfg_x64::lower_to_x86_64;

fn jt(block: BlockId) -> JumpTarget {
    JumpTarget {
        block,
        args: RangeU32::default(),
    }
}

#[test]
fn wave5a_aligned_copy_bytes_gaps_promote_24byte_result_to_registers() {
    // Models `Result<(u64, u64), u8>` (24B: 1B tag @ 0, 7B pad @ 1..8, u64 @ 8, u64 @ 16)
    // copied via `CopyBytes(dst, src, 24)` where `src` is populated field-by-field and
    // `dst` is read at tag @ 0, payload0 @ 8, payload1 @ 16.
    // Previously `fill_gaps` emitted misaligned 8B@1, 8B@9, 4B@17, straddling +8/+16 and
    // keeping BOTH 24B slots on the stack!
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
    let res24_ty = types.intern(
        TypeShape::Adt {
            name: "ResultPairU64".into(),
        },
        Some(SizeAlign { size: 24, align: 8 }),
    );
    let ptr_res = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: res24_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_u8 = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: u8_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_u64 = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: u64_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    let mut f = Function::new(
        "wave5a_result24_copy",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let p_flag = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let p_a = f.add_param(u64_ty, ValueFact::Unknown, 1);
    let p_b = f.add_param(u64_ty, ValueFact::Unknown, 2);
    let bb0 = f.new_block();
    let bb_ok = f.new_block();
    let bb_err = f.new_block();
    let bb_join = f.new_block();

    let s_src = f.add_slot(StackSlotDecl {
        size: 24,
        align: 8,
        ty: res24_ty,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let s_dst = f.add_slot(StackSlotDecl {
        size: 24,
        align: 8,
        ty: res24_ty,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });

    f.append_inst(
        bb0,
        InstRec::new(Opcode::StorageLive, AliasDomain::NONE, s_src.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::StorageLive, AliasDomain::NONE, s_dst.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    let src_addr = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_src.0, 0, 0),
        ptr_res,
        ValueFact::Unknown,
    );
    let dst_addr = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s_dst.0, 0, 0),
        ptr_res,
        ValueFact::Unknown,
    );
    let c0_64_id = f.add_const(ConstData::Scalar(0));
    let c0_64 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0_64_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let is_ok = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Ne),
            p_flag.0,
            c0_64.0,
        ),
        u8_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Branch {
        cond: is_ok,
        then_target: jt(bb_ok),
        else_target: jt(bb_err),
    };

    // bb_ok: tag = 0, payload0 @ 8 = p_a, payload1 @ 16 = p_b
    let c0_8_id = f.add_const(ConstData::Scalar(0));
    let c0_8 = f.append_inst(
        bb_ok,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0_8_id.0, 0, 0),
        u8_ty,
        ValueFact::Const(0),
    );
    let src_tag_ok = f.append_inst(
        bb_ok,
        InstRec::new(Opcode::FieldAddr, AliasDomain::local(0), 0, src_addr.0, 0),
        ptr_u8,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb_ok,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, src_tag_ok.0, c0_8.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let src_f1 = f.append_inst(
        bb_ok,
        InstRec::new(Opcode::FieldAddr, AliasDomain::local(0), 8, src_addr.0, 0),
        ptr_u64,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb_ok,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, src_f1.0, p_a.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let src_f2 = f.append_inst(
        bb_ok,
        InstRec::new(Opcode::FieldAddr, AliasDomain::local(0), 16, src_addr.0, 0),
        ptr_u64,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb_ok,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, src_f2.0, p_b.0),
        unit_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb_ok.index()].term = Terminator::Goto(jt(bb_join));

    // bb_err: tag = 1, err byte @ 1 = 42
    let c1_8_id = f.add_const(ConstData::Scalar(1));
    let c1_8 = f.append_inst(
        bb_err,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1_8_id.0, 0, 0),
        u8_ty,
        ValueFact::Const(1),
    );
    let c42_8_id = f.add_const(ConstData::Scalar(42));
    let c42_8 = f.append_inst(
        bb_err,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c42_8_id.0, 0, 0),
        u8_ty,
        ValueFact::Const(42),
    );
    let src_tag_err = f.append_inst(
        bb_err,
        InstRec::new(Opcode::FieldAddr, AliasDomain::local(0), 0, src_addr.0, 0),
        ptr_u8,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb_err,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, src_tag_err.0, c1_8.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let src_err_b = f.append_inst(
        bb_err,
        InstRec::new(Opcode::FieldAddr, AliasDomain::local(0), 1, src_addr.0, 0),
        ptr_u8,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb_err,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, src_err_b.0, c42_8.0),
        unit_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb_err.index()].term = Terminator::Goto(jt(bb_join));

    // bb_join: CopyBytes(dst, src, 24), then branch on dst.tag:
    // if tag == 0 return dst@8 + dst@16 else return dst@1 as u64
    let c24_id = f.add_const(ConstData::Scalar(24));
    let c24 = f.append_inst(
        bb_join,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c24_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(24),
    );
    let cb_range = f.push_extra(&[dst_addr.0, src_addr.0, c24.0]);
    f.append_inst(
        bb_join,
        InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, cb_range.0, cb_range.1),
        unit_ty,
        ValueFact::Unknown,
    );

    let dst_tag_p = f.append_inst(
        bb_join,
        InstRec::new(Opcode::FieldAddr, AliasDomain::local(1), 0, dst_addr.0, 0),
        ptr_u8,
        ValueFact::Unknown,
    );
    let dst_tag = f.append_inst(
        bb_join,
        InstRec::new(Opcode::Load, AliasDomain::local(1), 0, dst_tag_p.0, 0),
        u8_ty,
        ValueFact::Unknown,
    );
    let bb_ret_ok = f.new_block();
    let bb_ret_err = f.new_block();
    f.blocks[bb_join.index()].term = Terminator::Switch {
        discriminant: dst_tag,
        cases: vec![(0, jt(bb_ret_ok))],
        otherwise: jt(bb_ret_err),
    };

    let d1_p = f.append_inst(
        bb_ret_ok,
        InstRec::new(Opcode::FieldAddr, AliasDomain::local(1), 8, dst_addr.0, 0),
        ptr_u64,
        ValueFact::Unknown,
    );
    let d1 = f.append_inst(
        bb_ret_ok,
        InstRec::new(Opcode::Load, AliasDomain::local(1), 0, d1_p.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let d2_p = f.append_inst(
        bb_ret_ok,
        InstRec::new(Opcode::FieldAddr, AliasDomain::local(1), 16, dst_addr.0, 0),
        ptr_u64,
        ValueFact::Unknown,
    );
    let d2 = f.append_inst(
        bb_ret_ok,
        InstRec::new(Opcode::Load, AliasDomain::local(1), 0, d2_p.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let sum = f.append_inst(
        bb_ret_ok,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            d1.0,
            d2.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb_ret_ok.index()].term = Terminator::Return(Some(sum));

    let de_p = f.append_inst(
        bb_ret_err,
        InstRec::new(Opcode::FieldAddr, AliasDomain::local(1), 1, dst_addr.0, 0),
        ptr_u8,
        ValueFact::Unknown,
    );
    let de = f.append_inst(
        bb_ret_err,
        InstRec::new(Opcode::Load, AliasDomain::local(1), 0, de_p.0, 0),
        u8_ty,
        ValueFact::Unknown,
    );
    let de64 = f.append_inst(
        bb_ret_err,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::IntToInt),
            de.0,
            0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb_ret_err.index()].term = Terminator::Return(Some(de64));

    let (opt, _stats) = optimize_function(f, &NoCallees, OptConfig::default());
    kfrc_cfg::verify::verify_function_strict(&opt).unwrap();
    let lir = lower_sir_to_lir(SirFunction::new(opt)).unwrap();
    let lowered = lower_to_x86_64(&lir);
    assert_eq!(
        lowered.mfunc.local_frame_bytes, 0,
        "24B Result CopyBytes with aligned gaps must retire BOTH stack slots completely"
    );
    assert_eq!(eval_machine(&lowered.mfunc, &[1, 100, 234]).unwrap().0, 334);
    assert_eq!(eval_machine(&lowered.mfunc, &[0, 100, 234]).unwrap().0, 42);
}

#[test]
fn wave5b_option_ordering_niche_and_switch_collapse_to_direct_cmp() {
    // Models `match a.partial_cmp(&b)` (Option<Ordering> with Niche None=2, then Ordering Equal=0):
    // `ord = Cmp(a, b)` -> `opt = Transmute(ord)` -> `Discriminant(opt)` (must fold to Some=1!)
    // -> `VariantPayload(opt, 1)` -> `Discriminant(inner)` -> `Switch(0 => eq, otherwise => ne)`.
    // Result: ZERO `BinaryOp::Cmp` left in optimized IR, bit-exact on <, ==, >.
    let mut types = RecordedTypes::new();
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
    let i64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: true,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let u32_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: false,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ord_ty = types.intern(
        TypeShape::Adt {
            name: "core::cmp::Ordering".into(),
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    types.enums.insert(
        ord_ty,
        EnumLayout {
            tag: Some(FieldLayout {
                ty: i8_ty,
                offset: 0,
            }),
            encoding: TagEncoding::Direct {
                discriminants: vec![u128::from(0xffu8), 0, 1],
            },
        },
    );
    types.record_semantic_enum(ord_ty, vec![u128::from(0xffu8), 0, 1]);

    let opt_ord_ty = types.intern(
        TypeShape::Adt {
            name: "Option<Ordering>".into(),
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    types.enums.insert(
        opt_ord_ty,
        EnumLayout {
            tag: Some(FieldLayout {
                ty: u8_ty,
                offset: 0,
            }),
            encoding: TagEncoding::Niche {
                untagged_variant: 1,
                niche_variants: 0..=0,
                niche_start: 2,
            },
        },
    );
    types.record_semantic_enum(opt_ord_ty, vec![0, 1]);

    let mut f = Function::new(
        "wave5b_option_ordering",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let p_a = f.add_param(u32_ty, ValueFact::Unknown, 0);
    let p_b = f.add_param(u32_ty, ValueFact::Unknown, 1);
    let bb0 = f.new_block();
    let bb_some = f.new_block();
    let bb_none = f.new_block();
    let bb_le = f.new_block();
    let bb_gt = f.new_block();

    let ord = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Cmp),
            p_a.0,
            p_b.0,
        ),
        ord_ty,
        ValueFact::Unknown,
    );
    let opt = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            encode_cast(CastKind::Transmute),
            ord.0,
            0,
        ),
        opt_ord_ty,
        ValueFact::Unknown,
    );
    let opt_disc = f.append_inst(
        bb0,
        InstRec::new(Opcode::Discriminant, AliasDomain::NONE, 0, opt.0, 0),
        i64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Switch {
        discriminant: opt_disc,
        cases: vec![(0, jt(bb_none)), (1, jt(bb_some))],
        otherwise: jt(bb_none),
    };

    let c999_id = f.add_const(ConstData::Scalar(999));
    let c999 = f.append_inst(
        bb_none,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c999_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(999),
    );
    f.blocks[bb_none.index()].term = Terminator::Return(Some(c999));

    let inner = f.append_inst(
        bb_some,
        InstRec::new(Opcode::VariantPayload, AliasDomain::NONE, 1, opt.0, 0),
        ord_ty,
        ValueFact::Unknown,
    );
    let ord_disc = f.append_inst(
        bb_some,
        InstRec::new(Opcode::Discriminant, AliasDomain::NONE, 0, inner.0, 0),
        i64_ty,
        ValueFact::Unknown,
    );
    // Match `Less | Equal => bb_le, Greater => bb_gt` (two cases sharing the same target!)
    f.blocks[bb_some.index()].term = Terminator::Switch {
        discriminant: ord_disc,
        cases: vec![(u64::MAX, jt(bb_le)), (0, jt(bb_le))],
        otherwise: jt(bb_gt),
    };

    let c10_id = f.add_const(ConstData::Scalar(10));
    let c10 = f.append_inst(
        bb_le,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c10_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(10),
    );
    f.blocks[bb_le.index()].term = Terminator::Return(Some(c10));

    let c20_id = f.add_const(ConstData::Scalar(20));
    let c20 = f.append_inst(
        bb_gt,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c20_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(20),
    );
    f.blocks[bb_gt.index()].term = Terminator::Return(Some(c20));

    let (opt_f, _stats) = optimize_function(f, &NoCallees, OptConfig::default());
    kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
    let has_three_way_cmp = opt_f.blocks.iter().any(|b| {
        b.insts.iter().any(|&v| {
            let r = opt_f.inst(v);
            !r.is_dead() && r.op == Opcode::BinOp && decode_binop(r.aux) == BinaryOp::Cmp
        })
    });
    assert!(
        !has_three_way_cmp,
        "Option<Ordering> niche + Switch(Less|Equal) must eliminate BinaryOp::Cmp completely"
    );

    let lir = lower_sir_to_lir(SirFunction::new(opt_f)).unwrap();
    let lowered = lower_to_x86_64(&lir);
    assert_eq!(eval_machine(&lowered.mfunc, &[3, 5]).unwrap().0, 10);
    assert_eq!(eval_machine(&lowered.mfunc, &[5, 5]).unwrap().0, 10);
    assert_eq!(eval_machine(&lowered.mfunc, &[7, 5]).unwrap().0, 20);
}

#[test]
fn wave5d_inherited_hot_rare_arm_allows_small_helper_and_expanded_budget() {
    struct HotCallerProvider;
    impl CalleeProvider for HotCallerProvider {
        fn get_body(&self, _sym: &str) -> Option<&Function> {
            None
        }
        fn get_summary(&self, _sym: &str) -> Option<&FunctionSummary> {
            None
        }
        fn incoming_calls(&self, sym: &str) -> Option<IncomingCalls> {
            if sym == "hot_dispatcher" {
                Some(IncomingCalls {
                    sites: 1,
                    distinct_callers: 1,
                    in_hot_loop: true,
                    private: true,
                })
            } else {
                Some(IncomingCalls {
                    sites: 2,
                    distinct_callers: 1,
                    in_hot_loop: false,
                    private: true,
                })
            }
        }
    }

    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut caller = Function::new(
        "hot_dispatcher",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types.clone(),
    );
    let cp0 = caller.add_param(u64_ty, ValueFact::Unknown, 0);
    let cbb = caller.new_block();
    caller.blocks[cbb.index()].term = Terminator::Return(Some(cp0));

    // Small 20-inst loop-free leaf helper
    let mut callee = Function::new(
        "matches_exact_helper",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let hp0 = callee.add_param(u64_ty, ValueFact::Unknown, 0);
    let hbb = callee.new_block();
    let c1_id = callee.add_const(ConstData::Scalar(1));
    let c1 = callee.append_inst(
        hbb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    let mut acc = hp0;
    for _ in 0..18 {
        acc = callee.append_inst(
            hbb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Add),
                acc.0,
                c1.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
    }
    callee.blocks[hbb.index()].term = Terminator::Return(Some(acc));
    let summary = FunctionSummary::compute(&callee);

    let ctx = InlineSiteContext {
        caller: &caller,
        callee_sym: "matches_exact_helper",
        callee_fn: &callee,
        summary: &summary,
        args: &[cp0],
        arg_const_mask: 0,
        arg_slot_mask: 0,
        arg_fn_mask: 0,
        in_loop: false,
        in_cold: false,
        in_rare_arm: true,
        caller_has_wide_switch: true,
        inline_depth: 0,
        repeat_count: 0,
        projected_insts: 80,
        hot_growth_used: 0,
        ord_growth_used: 0,
        reserved_growth: 0,
        pruned_residual_preview: None,
    };
    let decision = InlinePolicy::evaluate(&ctx, &HotCallerProvider, PassEnv::get());
    assert!(
        decision.should_inline(),
        "hot-loop-called dispatcher must inline small leaf helper inside match arm; got {decision:?}"
    );
}

#[test]
fn three_way_ordering_preserves_signedness_and_each_edges_arguments() {
    for signed in [false, true] {
        let mut types = RecordedTypes::new();
        let word = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let ord = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W8,
                signed: true,
            },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        let abi = FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("match_ordering", abi, word, types);
        let [x, y] = [(); 2].map(|_| f.add_param(word, ValueFact::Unknown, 0));
        let entry = f.new_block();
        let join = f.new_block();
        let result = f.add_block_param(join, word);
        let cmp = f.append_inst(
            entry,
            InstRec::binop(BinaryOp::Cmp, signed, x.0, y.0),
            ord,
            ValueFact::Unknown,
        );
        // All three edges have the same block but carry different values.
        let [less, equal, greater] = [31, 17, 53].map(|n| {
            let id = f.add_const(ConstData::Scalar(u128::from(n)));
            let arg = f.append_inst(
                entry,
                InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0),
                word,
                ValueFact::Const(n),
            );
            JumpTarget {
                block: join,
                args: f.push_edge_args(&[arg]),
            }
        });
        f.set_term(join, Terminator::Return(Some(result)));
        // Before inlining, a constant-vs-parameter match should keep a
        // single Ordering rather than materializing two live predicates.
        let mut callee = f.clone();
        let k = callee.add_const(ConstData::Scalar(1));
        let one = callee.append_inst(
            entry,
            InstRec::new(Opcode::Const, AliasDomain::NONE, k.0, 0, 0),
            word,
            ValueFact::Const(1),
        );
        let against_one = callee.append_inst(
            entry,
            InstRec::binop(BinaryOp::Cmp, signed, x.0, one.0),
            ord,
            ValueFact::Unknown,
        );
        callee.set_term(entry, Terminator::Switch {
            discriminant: against_one,
            cases: vec![(0, equal), (255, less)],
            otherwise: greater,
        });
        let (before_inline, _) =
            kfrc_cfg_opt::forward::fused_forward_reduce(callee, None, &NoCallees, false);
        assert!(before_inline.insts().iter().any(|r| {
            !r.is_dead() && r.op == Opcode::BinOp && decode_binop(r.aux) == BinaryOp::Cmp
        }));
        for (cases, otherwise) in [
            ([(0, equal), (255, less)], greater),
            ([(1, greater), (0, equal)], less),
            ([(255, less), (1, greater)], equal),
        ] {
            let mut f = f.clone();
            f.set_term(
                entry,
                Terminator::Switch {
                    discriminant: cmp,
                    cases: cases.to_vec(),
                    otherwise,
                },
            );
            let (opt, _) = optimize_function(f, &NoCallees, OptConfig::default());
            kfrc_cfg::verify::verify_function_strict(&opt).unwrap();
            assert!(!opt.insts().iter().any(|r| {
                !r.is_dead() && r.op == Opcode::BinOp && decode_binop(r.aux) == BinaryOp::Cmp
            }));
            let lir = lower_sir_to_lir(SirFunction::new(opt)).unwrap();
            let m = lower_to_x86_64(&lir).mfunc;
            for x in [0, 1, i64::MIN as u64, i64::MAX as u64, u64::MAX] {
                for y in [0, 1, i64::MIN as u64, i64::MAX as u64, u64::MAX] {
                    let lt = if signed {
                        (x as i64) < (y as i64)
                    } else {
                        x < y
                    };
                    let want = if lt {
                        31
                    } else if x == y {
                        17
                    } else {
                        53
                    };
                    assert_eq!(
                        eval_machine(&m, &[x, y]).unwrap().0,
                        want,
                        "{x} {y} {signed}"
                    );
                }
            }
        }
    }
}

#[test]
fn transmuted_integer_discriminants_respect_the_enum_encoding() {
    use kfrc_cfg_ir::eval::{EvalValue, eval_function};

    // Model the direct alignment tag in an inlined allocator, the signed
    // byte in Ordering::Less, and a niche whose payload is not a tag.
    for (width, signed, raw, niche, expected) in [
        (IntegerWidth::W64, false, 8u64, false, 8u64),
        (IntegerWidth::W8, true, 255, false, u64::MAX),
        (IntegerWidth::W8, false, 255, false, 255),
        (IntegerWidth::W16, true, 0x8000, false, i16::MIN as u64),
        (IntegerWidth::W32, true, 0x8000_0000, false, i32::MIN as u64),
        (IntegerWidth::W8, false, 8, true, 1),
    ] {
        let mut types = RecordedTypes::new();
        let size = u64::from(width.bits(64) / 8);
        let layout = Some(SizeAlign { size, align: size });
        let src_ty = types.intern(
            TypeShape::Int {
                width,
                signed: false,
            },
            layout,
        );
        let tag = types.intern(TypeShape::Int { width, signed }, layout);
        let dst = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let enumeration = types.intern(TypeShape::Adt { name: "Tag".into() }, layout);
        let discs = vec![0, if niche { 1 } else { u128::from(raw) }];
        let encoding = if niche {
            TagEncoding::Niche {
                untagged_variant: 1,
                niche_variants: 0..=0,
                niche_start: 0,
            }
        } else {
            TagEncoding::Direct {
                discriminants: discs.clone(),
            }
        };
        types.enums.insert(
            enumeration,
            EnumLayout {
                tag: Some(FieldLayout { ty: tag, offset: 0 }),
                encoding,
            },
        );
        types.record_semantic_enum(enumeration, discs);
        let abi = FunctionAbi {
            args: vec![],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("constant_tag", abi, dst, types);
        let bb = f.new_block();
        let c = f.add_const(ConstData::Scalar(u128::from(raw)));
        let value = f.append_inst(
            bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
            src_ty,
            ValueFact::Const(raw),
        );
        let cast = f.append_inst(
            bb,
            InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::Transmute),
                value.0,
                0,
            ),
            enumeration,
            ValueFact::Unknown,
        );
        let disc = f.append_inst(
            bb,
            InstRec::new(Opcode::Discriminant, AliasDomain::NONE, 0, cast.0, 0),
            dst,
            ValueFact::Unknown,
        );
        f.set_term(bb, Terminator::Return(Some(disc)));
        let check = |func: &Function| {
            let actual = eval_function(func, &[], &Default::default()).unwrap().value;
            assert_eq!(
                actual,
                EvalValue::Scalar(expected),
                "{width:?} {signed} {niche}"
            );
        };
        check(&f);
        let (forward, _) =
            kfrc_cfg_opt::forward::fused_forward_reduce(f.clone(), None, &NoCallees, false);
        check(&forward);
        // No lattice or propagated facts: folding the comparison must
        // depend on the physical tag layout, not a lucky constant fact.
        let mut comparison = f.clone();
        let ord = comparison.types.intern(
            TypeShape::Int {
                width: IntegerWidth::W8,
                signed: true,
            },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        comparison.return_ty = ord;
        let id = comparison.add_const(ConstData::Scalar(1));
        let one = comparison.append_inst(
            bb,
            InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0),
            dst,
            ValueFact::Const(1),
        );
        let cmp = comparison.append_inst(
            bb,
            InstRec::binop(BinaryOp::Cmp, signed, disc.0, one.0),
            ord,
            ValueFact::Unknown,
        );
        comparison.set_term(bb, Terminator::Return(Some(cmp)));
        let (folded, _) =
            kfrc_cfg_opt::forward::fused_forward_reduce(comparison, None, &NoCallees, false);
        if !niche {
            assert!(!folded.insts().iter().any(|r| !r.is_dead()
                && r.op == Opcode::BinOp
                && decode_binop(r.aux) == BinaryOp::Cmp));
        }
        let got = eval_function(&folded, &[], &Default::default())
            .unwrap()
            .value;
        let want = if niche {
            0
        } else if signed {
            u64::MAX
        } else {
            1
        };
        assert_eq!(got, EvalValue::Scalar(want), "{width:?} {signed} {niche}");
        let (opt, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt).unwrap();
        check(&opt);
        let lir = lower_sir_to_lir(SirFunction::new(opt)).unwrap();
        let m = lower_to_x86_64(&lir).mfunc;
        assert_eq!(
            eval_machine(&m, &[]).unwrap().0,
            expected,
            "{width:?} {signed} {niche}"
        );
    }
}
