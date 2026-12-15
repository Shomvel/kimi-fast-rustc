//! Stage 6 regression suite (`middle-end-reducers.md` §4 + `migration-plan.md` Stage 6):
//! 1. Stage A #1: `TargetFeatureSet` subset strictly BEFORE `#[inline(always)]`
//! 2. Stage A #4 & #5: `c_variadic`/arity & `4096B` frame / `56` live-slot guardrail + tiny `always_inline` exemption
//! 3. Stage A #6: Exported callee with non-numeric `InlineAsm` label forbidden even ONCE; numeric `1:` allowed
//! 4. Stage A #7: `!unnamed_address` Local `DataObject` rejected cleanly before mutating caller
//! 5. Stage C: Smooth quadratic `l1i_penalty` + `projected_insts` prefix-blindness elimination

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{
    AsmOptions, AsmTemplatePiece, BinaryOp, DataBinding, DataObject, FunctionAbi, IntegerWidth,
    PassMode, RecordedTypes, SizeAlign, TypeShape,
};
use kfrc_cfg::alias::AliasDomain;
use kfrc_cfg::ir::{
    CalleeDecl, CallingConv, ConstData, Function, InlineAsmDecl, InstRec, Opcode, StackSlotDecl,
    Terminator, ValueFact, encode_binop,
};
use kfrc_cfg::opt::forward::MapCalleeProvider;
use kfrc_cfg::opt::policy::inline::{
    InlineDecision, InlinePolicy, InlineRejectReason, InlineSiteContext, l1i_penalty,
    projected_insts,
};
use kfrc_cfg::opt::{OptConfig, PassEnv, optimize_function};
use kfrc_cfg::summary::FunctionSummary;
use kfrc_cfg::TargetFeatureSet;

fn make_u64_types() -> (RecordedTypes, kfrc_body::TyId) {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    (types, u64_ty)
}

fn make_chain_fn(name: &str, inst_count: usize) -> Function {
    let (types, u64_ty) = make_u64_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new(name, abi, u64_ty, types);
    let mut cur = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let c1 = f.add_const(ConstData::Scalar(1));
    let v1 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    for _ in 0..inst_count {
        cur = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Add),
                cur.0,
                v1.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
    }
    f.blocks[bb0.index()].term = Terminator::Return(Some(cur));
    f.analyze_cfg_and_escapes();
    f
}

fn make_caller_calling(caller_name: &str, callee_name: &str) -> Function {
    let (types, u64_ty) = make_u64_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new(caller_name, abi.clone(), u64_ty, types);
    let p0 = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let cid = f.callees.len() as u32;
    f.callees.push(CalleeDecl {
        symbol: callee_name.to_owned(),
        abi,
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (s, l) = f.push_extra(&[p0.0]);
    let r = f.append_inst(
        bb0,
        InstRec::new(Opcode::Call, AliasDomain::NONE, cid, s, l),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(r));
    f.analyze_cfg_and_escapes();
    f
}

#[test]
fn test_stage6_target_feature_strictly_before_always_inline() {
    let caller = make_caller_calling("caller_vpclmul", "callee_avx512");
    let callee = make_chain_fn("callee_avx512", 4);
    let sum = FunctionSummary::compute(&callee);

    let mut bodies = HashMap::default();
    let mut summaries = HashMap::default();
    bodies.insert("callee_avx512".into(), callee.clone());
    summaries.insert("callee_avx512".into(), sum.clone());

    let mut always_inline = HashSet::default();
    always_inline.insert("callee_avx512".into());

    let mut tfs = HashMap::default();
    let mut caller_tf = TargetFeatureSet::default();
    caller_tf.enable("vpclmulqdq");
    let mut callee_tf = TargetFeatureSet::default();
    callee_tf.enable("avx512f");
    tfs.insert("caller_vpclmul".into(), caller_tf);
    tfs.insert("callee_avx512".into(), callee_tf);

    let provider = MapCalleeProvider {
        bodies: &bodies,
        summaries: &summaries,
        sole_call_sites: None,
        no_inline: None,
        always_inline: Some(&always_inline),
        hint_inline: None,
        target_features: Some(&tfs),
        incoming: None,
    };

    let ctx = InlineSiteContext {
        caller: &caller,
        callee_sym: "callee_avx512",
        callee_fn: &callee,
        summary: &sum,
        args: &[caller.param_values[0]],
        arg_const_mask: 0,
        arg_slot_mask: 0,
        arg_fn_mask: 0,
        in_loop: true,
        in_cold: false,
        in_rare_arm: false,
        caller_has_wide_switch: false,
        inline_depth: 0,
        repeat_count: 0,
        projected_insts: 10,
        hot_growth_used: 0,
        ord_growth_used: 0,
        reserved_growth: 0,
        pruned_residual_preview: None,
    };
    assert_eq!(
        InlinePolicy::evaluate(&ctx, &provider, PassEnv::get()),
        InlineDecision::Reject(InlineRejectReason::IncompatibleTargetFeatures),
        "Stage A #1: TargetFeatureSet subset must reject BEFORE #[inline(always)] override"
    );
}

#[test]
fn test_stage6_exported_named_asm_label_forbidden_even_once_but_numeric_allowed() {
    // 1. Exported callee with non-numeric local label `.Lfast_exit:` -> FORBIDDEN even on first call!
    let mut callee_named = make_chain_fn("exported_asm_named", 2);
    callee_named.inline_asms.push(InlineAsmDecl {
        template: vec![AsmTemplatePiece::Str(
            "test rax, rax\njz .Lfast_exit\n.Lfast_exit:\nnop".to_owned(),
        )],
        operands: vec![],
        options: AsmOptions::default(),
    });
    let sum_named = FunctionSummary::compute(&callee_named);
    assert!(sum_named.has_non_numeric_asm_labels);

    let caller = make_caller_calling("caller_asm", "exported_asm_named");
    let mut bodies = HashMap::default();
    let mut summaries = HashMap::default();
    bodies.insert("exported_asm_named".into(), callee_named.clone());
    summaries.insert("exported_asm_named".into(), sum_named.clone());
    let mut always = HashSet::default();
    always.insert("exported_asm_named".into());

    let provider_exported = MapCalleeProvider {
        bodies: &bodies,
        summaries: &summaries,
        sole_call_sites: None, // exported => NOT sole/internal!
        no_inline: None,
        always_inline: Some(&always),
        hint_inline: None,
        target_features: None,
        incoming: None,
    };
    let (opt_f, stats) = optimize_function(caller.clone(), &provider_exported, OptConfig::default());
    assert_eq!(
        stats.forward.calls_inlined, 0,
        "Stage A #6: exported callee with non-numeric InlineAsm label must NOT be inlined even once"
    );
    assert!(
        opt_f
            .insts()
            .iter()
            .any(|r| !r.is_dead() && r.op == Opcode::Call),
        "Call to exported_asm_named must remain out-of-line"
    );

    // 2. Internal sole-call-site callee with non-numeric label -> allowed once at depth 0, rejected on repeat!
    let mut sole = HashSet::default();
    sole.insert("exported_asm_named".into());
    let provider_internal_sole = MapCalleeProvider {
        bodies: &bodies,
        summaries: &summaries,
        sole_call_sites: Some(&sole),
        no_inline: None,
        always_inline: Some(&always),
        hint_inline: None,
        target_features: None,
        incoming: None,
    };
    let mut ctx_sole = InlineSiteContext {
        caller: &caller,
        callee_sym: "exported_asm_named",
        callee_fn: &callee_named,
        summary: &sum_named,
        args: &[caller.param_values[0]],
        arg_const_mask: 0,
        arg_slot_mask: 0,
        arg_fn_mask: 0,
        in_loop: false,
        in_cold: false,
        in_rare_arm: false,
        caller_has_wide_switch: false,
        inline_depth: 0,
        repeat_count: 0,
        projected_insts: 10,
        hot_growth_used: 0,
        ord_growth_used: 0,
        reserved_growth: 0,
        pruned_residual_preview: None,
    };
    assert!(
        InlinePolicy::evaluate(&ctx_sole, &provider_internal_sole, PassEnv::get()).should_inline(),
        "Internal sole-call-site with named asm label may inline once at depth 0"
    );
    ctx_sole.repeat_count = 1;
    assert_eq!(
        InlinePolicy::evaluate(&ctx_sole, &provider_internal_sole, PassEnv::get()),
        InlineDecision::Reject(InlineRejectReason::DuplicateNamedAsmLabel),
        "Second inline of named asm label must be rejected"
    );

    // 3. Exported callee with PURE NUMERIC GAS local label (`1:`) -> ALLOWED!
    let mut callee_num = make_chain_fn("exported_asm_numeric", 2);
    callee_num.inline_asms.push(InlineAsmDecl {
        template: vec![AsmTemplatePiece::Str(
            "test rax, rax\njz 1f\n1:\nnop".to_owned(),
        )],
        operands: vec![],
        options: AsmOptions::default(),
    });
    let sum_num = FunctionSummary::compute(&callee_num);
    assert!(
        !sum_num.has_non_numeric_asm_labels,
        "Pure numeric GAS local label `1:` must NOT trigger non-numeric label block"
    );
}

#[test]
fn test_stage6_frame_slot_guardrail_and_tiny_always_inline_exemption() {
    let (_, u64_ty) = make_u64_types();
    let mut caller = make_caller_calling("big_slot_caller", "tiny_helper");
    // Give caller `MAX_INLINED_LIVE_SLOTS - 1` live slots (8B each).
    let base_slots = kfrc_cfg_opt::policy::inline::MAX_INLINED_LIVE_SLOTS - 1;
    for i in 0..base_slots as u32 {
        caller.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 8,
            align: 8,
            alias: AliasDomain::local(i),
            is_indirect_ret: false,
        });
    }

    // Callee has 2 live slots (16B total) -> combined exceeds `MAX_INLINED_LIVE_SLOTS`!
    let mut callee = make_chain_fn("tiny_helper", 3);
    for i in 0..2u32 {
        callee.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 8,
            align: 8,
            alias: AliasDomain::local(i),
            is_indirect_ret: false,
        });
    }
    let sum = FunctionSummary::compute(&callee);
    assert_eq!(sum.slot_count, 2);
    assert_eq!(sum.slot_bytes, 16);

    let mut bodies = HashMap::default();
    let mut summaries = HashMap::default();
    bodies.insert("tiny_helper".into(), callee.clone());
    summaries.insert("tiny_helper".into(), sum.clone());

    let provider_normal = MapCalleeProvider {
        bodies: &bodies,
        summaries: &summaries,
        sole_call_sites: None,
        no_inline: None,
        always_inline: None,
        hint_inline: None,
        target_features: None,
        incoming: None,
    };
    let ctx = InlineSiteContext {
        caller: &caller,
        callee_sym: "tiny_helper",
        callee_fn: &callee,
        summary: &sum,
        args: &[caller.param_values[0]],
        arg_const_mask: 0,
        arg_slot_mask: 0,
        arg_fn_mask: 0,
        in_loop: false,
        in_cold: false,
        in_rare_arm: false,
        caller_has_wide_switch: false,
        inline_depth: 0,
        repeat_count: 0,
        projected_insts: 20,
        hot_growth_used: 0,
        ord_growth_used: 0,
        reserved_growth: 0,
        pruned_residual_preview: None,
    };
    assert_eq!(
        InlinePolicy::evaluate(&ctx, &provider_normal, PassEnv::get()),
        InlineDecision::Reject(InlineRejectReason::FrameOrSlotBudgetExceeded),
        "Stage A #5: combined live slots exceeding MAX_INLINED_LIVE_SLOTS must reject normal callee"
    );

    // With `#[inline(always)]` and <= 2 slots / <= 64B, tiny exemption allows it!
    let mut always = HashSet::default();
    always.insert("tiny_helper".into());
    let provider_always = MapCalleeProvider {
        bodies: &bodies,
        summaries: &summaries,
        sole_call_sites: None,
        no_inline: None,
        always_inline: Some(&always),
        hint_inline: None,
        target_features: None,
        incoming: None,
    };
    assert!(
        InlinePolicy::evaluate(&ctx, &provider_always, PassEnv::get()).should_inline(),
        "Stage A #5: tiny always_inline (<= 2 slots, <= 64B) must be exempted from <= 56 slot cap"
    );
}

#[test]
fn test_stage6_local_named_data_object_rejected_before_mutating_caller() {
    let caller = make_caller_calling("caller_data", "callee_named_static");
    let mut callee = make_chain_fn("callee_named_static", 2);
    callee.data_objects.push(DataObject {
        symbol: "named_static_obj".into(),
        bytes: vec![1, 2, 3, 4].into(),
        align: 4,
        writable: false,
        unnamed_address: false,
        binding: DataBinding::Local,
        ..Default::default()
    });
    let sum = FunctionSummary::compute(&callee);

    let mut bodies = HashMap::default();
    let mut summaries = HashMap::default();
    bodies.insert("callee_named_static".into(), callee.clone());
    summaries.insert("callee_named_static".into(), sum.clone());
    let provider = MapCalleeProvider {
        bodies: &bodies,
        summaries: &summaries,
        sole_call_sites: None,
        no_inline: None,
        always_inline: None,
        hint_inline: None,
        target_features: None,
        incoming: None,
    };
    let ctx = InlineSiteContext {
        caller: &caller,
        callee_sym: "callee_named_static",
        callee_fn: &callee,
        summary: &sum,
        args: &[caller.param_values[0]],
        arg_const_mask: 0,
        arg_slot_mask: 0,
        arg_fn_mask: 0,
        in_loop: false,
        in_cold: false,
        in_rare_arm: false,
        caller_has_wide_switch: false,
        inline_depth: 0,
        repeat_count: 0,
        projected_insts: 10,
        hot_growth_used: 0,
        ord_growth_used: 0,
        reserved_growth: 0,
        pruned_residual_preview: None,
    };
    assert_eq!(
        InlinePolicy::evaluate(&ctx, &provider, PassEnv::get()),
        InlineDecision::Reject(InlineRejectReason::AddressSensitiveLocalData)
    );
}

#[test]
fn test_stage6_continuous_l1i_penalty_and_projected_insts_prefix_blindness() {
    assert_eq!(l1i_penalty(0), 1.0);
    assert_eq!(l1i_penalty(300), 1.0);
    assert!(l1i_penalty(450) > 1.0);
    assert!(l1i_penalty(600) > l1i_penalty(450));
    assert!(l1i_penalty(900) > l1i_penalty(600));
    // Underflow-safe projected_insts when heavy dead-branch pruning subtracts more than expected
    assert_eq!(projected_insts(100, -150), 0);
    assert_eq!(projected_insts(500, -300), 200);

    // Prefix-blindness regression:
    // At block 0 of a large 650-inst caller (`caller.num_insts()` is tiny), `projected_insts == 650`
    // MUST penalize an ordinary non-loop 20-inst helper, whereas a small 80-inst caller accepts it!
    let caller = make_caller_calling("caller_proj", "ord_helper");
    let callee = make_chain_fn("ord_helper", 11);
    let sum = FunctionSummary::compute(&callee);
    let mut bodies = HashMap::default();
    let mut summaries = HashMap::default();
    bodies.insert("ord_helper".into(), callee.clone());
    summaries.insert("ord_helper".into(), sum.clone());
    let provider = MapCalleeProvider {
        bodies: &bodies,
        summaries: &summaries,
        sole_call_sites: None,
        no_inline: None,
        always_inline: None,
        hint_inline: None,
        target_features: None,
        incoming: None,
    };

    let ctx_small = InlineSiteContext {
        caller: &caller,
        callee_sym: "ord_helper",
        callee_fn: &callee,
        summary: &sum,
        args: &[caller.param_values[0]],
        arg_const_mask: 0,
        arg_slot_mask: 0,
        arg_fn_mask: 0,
        in_loop: false,
        in_cold: false,
        in_rare_arm: false,
        caller_has_wide_switch: false,
        inline_depth: 0,
        repeat_count: 0,
        projected_insts: 80,
        hot_growth_used: 0,
        ord_growth_used: 0,
        reserved_growth: 0,
        pruned_residual_preview: None,
    };
    let ctx_large_at_block0 = InlineSiteContext {
        projected_insts: 650,
        ..ctx_small
    };
    assert!(
        InlinePolicy::evaluate(&ctx_small, &provider, PassEnv::get()).should_inline(),
        "Small caller (projected=80, penalty=1.0) should inline 20-inst ordinary helper"
    );
    assert_eq!(
        InlinePolicy::evaluate(&ctx_large_at_block0, &provider, PassEnv::get()),
        InlineDecision::Reject(InlineRejectReason::CostExceedsBenefit),
        "Large caller at block 0 (projected=650, penalty>2.5) must NOT suffer prefix blindness"
    );
}

#[test]
fn wrapper_exposes_leaf_only_in_a_compatible_feature_context() {
    let caller = make_caller_calling("outer", "wrapper");
    let mut wrapper = make_caller_calling("wrapper", "leaf");
    // Ordinary calls plus arithmetic are expensive enough to keep this
    // multi-site wrapper out of a large non-loop caller without a discount.
    let bb = kfrc_cfg::ir::BlockId(0);
    let Terminator::Return(Some(mut result)) = wrapper.blocks[0].term else {
        unreachable!()
    };
    let param = wrapper.param_values[0];
    for _ in 0..24 {
        result = wrapper.append_inst(
            bb,
            InstRec::binop(BinaryOp::Add, false, result.0, param.0),
            wrapper.ty(param),
            ValueFact::Unknown,
        );
    }
    wrapper.set_term(bb, Terminator::Return(Some(result)));
    let leaf = make_chain_fn("leaf", 4);
    let bodies = HashMap::from_iter([("wrapper".into(), wrapper.clone()), ("leaf".into(), leaf)]);
    let summaries: HashMap<_, _> = bodies
        .iter()
        .map(|(name, body): (&String, &Function)| (name.clone(), FunctionSummary::compute(body)))
        .collect();
    let hints = HashSet::from_iter(["wrapper".to_string()]);
    let counts = HashMap::from_iter([(
        "wrapper".to_string(),
        kfrc_cfg::opt::forward::IncomingCalls {
            sites: 5,
            distinct_callers: 5,
            ..Default::default()
        },
    )]);
    let ctx = InlineSiteContext {
        caller: &caller,
        callee_sym: "wrapper",
        callee_fn: &wrapper,
        summary: &summaries["wrapper"],
        args: &caller.param_values,
        arg_const_mask: 0,
        arg_slot_mask: 0,
        arg_fn_mask: 0,
        in_loop: false,
        in_cold: false,
        in_rare_arm: false,
        caller_has_wide_switch: false,
        inline_depth: 0,
        repeat_count: 0,
        projected_insts: 700,
        hot_growth_used: 0,
        ord_growth_used: 0,
        reserved_growth: 0,
        pruned_residual_preview: None,
    };
    for (feature, expected) in [("pclmulqdq", true), ("avx2", false)] {
        let mut leaf_features = TargetFeatureSet::default();
        leaf_features.enable("pclmulqdq");
        let mut outer_features = TargetFeatureSet::default();
        outer_features.enable(feature);
        let features = HashMap::from_iter([
            ("leaf".into(), leaf_features),
            ("outer".into(), outer_features),
        ]);
        let provider = MapCalleeProvider {
            bodies: &bodies,
            summaries: &summaries,
            sole_call_sites: None,
            no_inline: None,
            always_inline: None,
            hint_inline: Some(&hints),
            target_features: Some(&features),
            incoming: Some(&counts),
        };
        assert_eq!(
            InlinePolicy::evaluate(&ctx, &provider, PassEnv::get()).should_inline(),
            expected
        );
    }
}

fn ordinary_site<'a>(
    caller: &'a Function,
    callee: &'a Function,
    summary: &'a FunctionSummary,
    projected_insts: usize,
) -> InlineSiteContext<'a> {
    InlineSiteContext {
        caller,
        callee_sym: &callee.symbol,
        callee_fn: callee,
        summary,
        args: &caller.param_values,
        arg_const_mask: 0,
        arg_slot_mask: 0,
        arg_fn_mask: 0,
        in_loop: false,
        in_cold: false,
        in_rare_arm: false,
        caller_has_wide_switch: false,
        inline_depth: 0,
        repeat_count: 0,
        projected_insts,
        hot_growth_used: 0,
        ord_growth_used: 0,
        reserved_growth: 0,
        pruned_residual_preview: None,
    }
}

#[test]
fn price_a_shared_loop_in_a_warm_caller_but_bound_the_merged_body() {
    use kfrc_cfg::opt::forward::IncomingCalls;
    let caller = make_caller_calling("warm", "scan");
    let mut scan = make_chain_fn("scan", 19);
    let exit = scan.new_block();
    let ret = scan.blocks[0].term.clone();
    let edge = |block| kfrc_cfg::ir::JumpTarget { block, args: kfrc_cfg::ir::RangeU32::EMPTY };
    scan.blocks[0].term = Terminator::Branch {
        cond: scan.param_values[0], then_target: edge(kfrc_cfg::ir::BlockId(0)), else_target: edge(exit),
    };
    scan.set_term(exit, ret);
    scan.analyze_cfg_and_escapes();
    let sum = FunctionSummary::compute(&scan);
    let incoming = HashMap::from_iter([
        (
            "warm".into(),
            IncomingCalls {
                sites: 1,
                distinct_callers: 1,
                in_hot_loop: true,
                private: false,
            },
        ),
        (
            "scan".into(),
            IncomingCalls {
                sites: 3,
                distinct_callers: 2,
                in_hot_loop: false,
                private: true,
            },
        ),
        (
            "drop_in_place::<[Item]>".into(),
            IncomingCalls {
                sites: 2,
                distinct_callers: 2,
                in_hot_loop: false,
                private: true,
            },
        ),
    ]);
    let provider = MapCalleeProvider {
        bodies: &HashMap::default(),
        summaries: &HashMap::default(),
        incoming: Some(&incoming),
        sole_call_sites: None,
        no_inline: None,
        always_inline: None,
        hint_inline: None,
        target_features: None,
    };
    let mut site = ordinary_site(&caller, &scan, &sum, 80);
    let evaluate = |s: &InlineSiteContext| InlinePolicy::evaluate(s, &provider, PassEnv::get());
    assert!(matches!(
        evaluate(&site),
        InlineDecision::Inline { is_free: false, .. }
    ));
    // Low net growth can hide a loop traversing an arbitrarily large input.
    // Even when body cost almost cancels the call savings, a newly admitted
    // loop cannot bypass the ordinary budget as a free inline.
    let mut cheap_sum = sum.clone();
    cheap_sum.residual_hot_cost = 7;
    let cheap = InlineSiteContext {
        summary: &cheap_sum,
        ..site
    };
    assert!(matches!(
        evaluate(&cheap),
        InlineDecision::Inline { is_free: false, .. }
    ));
    let destructor = InlineSiteContext {
        callee_sym: "drop_in_place::<[Item]>",
        ..cheap
    };
    assert_eq!(
        evaluate(&destructor),
        InlineDecision::Reject(InlineRejectReason::LoopProfileDisallowed)
    );
    site.ord_growth_used = PassEnv::get().inline_ord_total;
    assert_eq!(
        evaluate(&site),
        InlineDecision::Reject(InlineRejectReason::CallerBudgetExhausted)
    );
    site.ord_growth_used = 0;
    site.projected_insts = 401 - (sum.live_insts - 1) as usize;
    assert_eq!(
        evaluate(&site),
        InlineDecision::Reject(InlineRejectReason::LoopProfileDisallowed)
    );
    site.projected_insts = 80;
    site.in_cold = true;
    assert_eq!(
        evaluate(&site),
        InlineDecision::Reject(InlineRejectReason::LoopProfileDisallowed)
    );
}

#[test]
fn sole_helper_charges_only_live_frame_growth() {
    let mut caller = make_caller_calling("outer", "parse");
    let mut callee = make_chain_fn("parse", 58);
    let slot = StackSlotDecl {
        ty: caller.return_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::NONE,
        is_indirect_ret: false,
    };
    for _ in 0..12 {
        caller.add_slot(slot.clone());
    }
    for _ in 0..12 {
        callee.add_slot(slot.clone());
    }
    let sole = HashSet::from_iter(["parse".to_string()]);
    let provider = MapCalleeProvider {
        bodies: &HashMap::default(),
        summaries: &HashMap::default(),
        incoming: None,
        sole_call_sites: Some(&sole),
        no_inline: None,
        always_inline: None,
        hint_inline: None,
        target_features: None,
    };
    let evaluate = |callee: &Function| {
        InlinePolicy::evaluate(
            &ordinary_site(&caller, callee, &FunctionSummary::compute(callee), 240),
            &provider,
            PassEnv::get(),
        )
    };
    assert_eq!(
        evaluate(&callee),
        InlineDecision::Reject(InlineRejectReason::CostExceedsBenefit)
    );
    for i in 0..12 {
        callee.retire_slot(kfrc_cfg::ir::SlotId(i));
    }
    assert!(evaluate(&callee).should_inline());
}

#[test]
fn a_hot_aggregate_return_can_pay_for_the_call_boundary() {
    let caller = make_caller_calling("consume", "read");
    let callee = make_chain_fn("read", 98);
    let provider = MapCalleeProvider {
        bodies: &HashMap::default(), summaries: &HashMap::default(), incoming: None,
        sole_call_sites: None, no_inline: None, always_inline: None,
        hint_inline: None, target_features: None,
    };
    let evaluate = |sum: &FunctionSummary| {
        let mut site = ordinary_site(&caller, &callee, sum, 120);
        site.in_loop = true;
        InlinePolicy::evaluate(&site, &provider, PassEnv::get())
    };
    // Hold residual work and caller fixed; vary only the ABI boundary.
    let mut sum = FunctionSummary::compute(&callee);
    assert!(!evaluate(&sum).should_inline());
    sum.sret_bytes = 64;
    assert!(evaluate(&sum).should_inline());
}

#[test]
fn alternate_result_arms_pay_full_clone_budget_in_a_hot_caller() {
    use kfrc_cfg::ir::JumpTarget;
    use kfrc_cfg::opt::forward::IncomingCalls;
    let caller = make_caller_calling("visit", "update");
    let mut callee = make_chain_fn("update", 0);
    let x = callee.param_values[0];
    let one = callee.blocks[0].insts[0];
    let mut cases = Vec::new();
    for i in 0..6 {
        let block = callee.new_block();
        let mut y = x;
        for _ in 0..9 {
            y = callee.append_inst(
                block,
                InstRec::binop(BinaryOp::Add, false, y.0, one.0),
                callee.ty(x),
                ValueFact::Unknown,
            );
        }
        callee.set_term(block, Terminator::Return(Some(y)));
        cases.push((
            i,
            JumpTarget {
                block,
                args: Default::default(),
            },
        ));
    }
    let otherwise = cases.pop().unwrap().1;
    callee.blocks[0].term = Terminator::Switch {
        discriminant: x,
        cases,
        otherwise,
    };
    callee.analyze_cfg_and_uses();
    let mut sum = FunctionSummary::compute(&callee);
    // Keep the code cost fixed while modeling an aggregate scratch return.
    sum.sret_bytes = 48;
    sum.param_sroa_discount[0] = 16;
    let incoming = HashMap::from_iter([
        (
            "visit".into(),
            IncomingCalls {
                sites: 1,
                distinct_callers: 1,
                in_hot_loop: true,
                private: true,
            },
        ),
        (
            "update".into(),
            IncomingCalls {
                sites: 2,
                distinct_callers: 1,
                in_hot_loop: false,
                private: true,
            },
        ),
    ]);
    let provider = MapCalleeProvider {
        bodies: &HashMap::default(),
        summaries: &HashMap::default(),
        incoming: Some(&incoming),
        sole_call_sites: None,
        no_inline: None,
        always_inline: None,
        hint_inline: None,
        target_features: None,
    };

    let mut site = ordinary_site(&caller, &callee, &sum, 512);
    site.arg_slot_mask = 1;
    let eval = |s: &InlineSiteContext| InlinePolicy::evaluate(s, &provider, PassEnv::get());
    let InlineDecision::Inline {
        is_free: false,
        net_growth,
        ..
    } = eval(&site)
    else {
        panic!("bounded alternate paths should fit")
    };
    // Only the cost estimate can use the average path. Growth must still
    // cover the complete clone, even with no room left in the caller.
    assert!(net_growth >= sum.emitted_hot.saturating_sub(5));
    site.ord_growth_used = u32::MAX;
    assert_eq!(
        eval(&site),
        InlineDecision::Reject(InlineRejectReason::CallerBudgetExhausted)
    );
}

#[test]
fn forwarding_wrapper_needs_an_owned_input_and_no_duplication() {
    use kfrc_cfg::summary::LoopProfile;
    let (mut types, word) = make_u64_types();
    let state = types.intern(
        TypeShape::Adt {
            name: "state".into(),
        },
        Some(SizeAlign { size: 32, align: 8 }),
    );
    let ptr = types.intern_shape(TypeShape::PlaceAddress { pointee: state });
    let make = |name: &str, n| {
        let mut f = Function::new(
            name,
            FunctionAbi {
                args: vec![PassMode::Direct; n],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            ptr,
            types.clone(),
        );
        for _ in 0..n {
            f.add_param(ptr, ValueFact::NonNull, 0);
        }
        let bb = f.new_block();
        let slot = f.add_slot(StackSlotDecl {
            ty: state,
            size: 32,
            align: 8,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let addr = f.append_inst(
            bb,
            InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0),
            ptr,
            ValueFact::NonNull,
        );
        f.set_term(bb, Terminator::Return(Some(f.param_values[0])));
        (f, bb, addr)
    };
    let (wrapper, _, src) = make("wrap", 1);
    let (mut helper, entry, dst) = make("walk", 2);
    let c = helper.add_const(ConstData::Scalar(32));
    let count = helper.append_inst(
        entry,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
        word,
        ValueFact::Const(32),
    );
    let (a, b) = helper.push_extra(&[dst.0, helper.param_values[1].0, count.0]);
    helper.append_inst(
        entry,
        InstRec::new(Opcode::CopyBytes, AliasDomain::local(0), 1, a, b),
        word,
        ValueFact::Unknown,
    );
    let sole = HashSet::from_iter(["walk".to_string()]);
    let mut provider = MapCalleeProvider {
        bodies: &HashMap::default(),
        summaries: &HashMap::default(),
        incoming: None,
        sole_call_sites: Some(&sole),
        no_inline: None,
        always_inline: None,
        hint_inline: None,
        target_features: None,
    };
    let mut summary = FunctionSummary::compute(&helper);
    summary.has_loops = true;
    summary.loop_profile = LoopProfile::MultiOrLargeLoop;
    summary.live_insts = 265;
    summary.block_count = 50;
    let args = [wrapper.param_values[0], src];
    let mut site = ordinary_site(&wrapper, &helper, &summary, 36);
    site.args = &args;
    site.arg_slot_mask = 2;
    let admit = |site: &InlineSiteContext<'_>, provider: &MapCalleeProvider<'_>| {
        InlinePolicy::evaluate(site, provider, PassEnv::get()).should_inline()
    };
    assert!(admit(&site, &provider));
    site.projected_insts = 100;
    assert!(!admit(&site, &provider));
    site.projected_insts = 36;
    site.in_rare_arm = true;
    assert!(!admit(&site, &provider));
    site.in_rare_arm = false;
    let mut partial = helper.clone();
    partial.set_fact(count, ValueFact::Const(16));
    partial.consts[c.0 as usize] = ConstData::Scalar(16);
    site.callee_fn = &partial;
    assert!(!admit(&site, &provider));
    site.callee_fn = &helper;
    provider.sole_call_sites = None;
    assert!(!admit(&site, &provider));
}
