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
        caller_counts: None,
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
        inline_depth: 0,
        repeat_count: 0,
        projected_insts: 10,
        hot_growth_used: 0,
        ord_growth_used: 0,
        priority_approved: None,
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
        caller_counts: None,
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
        caller_counts: None,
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
        inline_depth: 0,
        repeat_count: 0,
        projected_insts: 10,
        hot_growth_used: 0,
        ord_growth_used: 0,
        priority_approved: None,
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
    // Give caller 55 live slots (8B each = 440B).
    for i in 0..55u32 {
        caller.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 8,
            align: 8,
            alias: AliasDomain::local(i),
            is_indirect_ret: false,
        });
    }

    // Callee has 2 live slots (16B total) -> combined 57 > 56!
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
        caller_counts: None,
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
        inline_depth: 0,
        repeat_count: 0,
        projected_insts: 20,
        hot_growth_used: 0,
        ord_growth_used: 0,
        priority_approved: None,
        pruned_residual_preview: None,
    };
    assert_eq!(
        InlinePolicy::evaluate(&ctx, &provider_normal, PassEnv::get()),
        InlineDecision::Reject(InlineRejectReason::FrameOrSlotBudgetExceeded),
        "Stage A #5: 55 + 2 = 57 > 56 live slots must reject normal callee"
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
        caller_counts: None,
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
        caller_counts: None,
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
        inline_depth: 0,
        repeat_count: 0,
        projected_insts: 10,
        hot_growth_used: 0,
        ord_growth_used: 0,
        priority_approved: None,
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
        caller_counts: None,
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
        inline_depth: 0,
        repeat_count: 0,
        projected_insts: 80,
        hot_growth_used: 0,
        ord_growth_used: 0,
        priority_approved: None,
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
    let counts = HashMap::from_iter([("wrapper".to_string(), 5usize)]);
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
        inline_depth: 0,
        repeat_count: 0,
        projected_insts: 700,
        hot_growth_used: 0,
        ord_growth_used: 0,
        priority_approved: None,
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
            caller_counts: Some(&counts),
        };
        assert_eq!(
            InlinePolicy::evaluate(&ctx, &provider, PassEnv::get()).should_inline(),
            expected
        );
    }
}
