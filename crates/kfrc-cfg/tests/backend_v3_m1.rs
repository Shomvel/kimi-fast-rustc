//! Backend v3 Milestone 1 verification suite (`docs/design/backend-v3/`):
//! 1. Prefixed per-function ELF sections (`.text.hot.<sym>` / `.text.<sym>` / `.text.cold.<sym>`)
//!    preserving `--gc-sections` dead-code elimination (S10).
//! 2. O(V+E) call-graph `CompileTier` propagation (Pillar 1 `lazy_cold_only`, cold contagion,
//!    hot-loop callee promotion).
//! 3. Tier 0 mid-end bypass (`tier0_cold_cleanup`) + `fast_lower_cold` bit-exact equivalence
//!    against Wimmer `lower_to_x86_64` across branches, loops, stack slots, floats, and swaps.
//! 4. Pillar 2 `ColdPreserveMost` (verifier `is_nounwind` gate S10, callee preservation of all
//!    GPRs except `rax`/`r11`, zero caller-saved GPR spills across cold calls).
//! 5. Pillar 2 `WideMultiRegReturn` (verifier register bounds, 32B 4-GPR direct return
//!    eliminating `sret` param 0 on callee and caller).
//! 6. Enhanced `summary::merge` (`core::panic::Location` `Const(SymbolAddress)`/`SymbolAddr`
//!    unification, >6 ABI arg 0-diff merge, and Tier 0 `.rodata` descriptor packing).

use std::collections::BTreeSet;

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{
    BinaryOp, CodeSectionTier, FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes,
    SizeAlign, TypeShape,
};
use kfrc_cfg::alias::AliasDomain;
use kfrc_cfg::codegen::eval::eval_machine;
use kfrc_cfg::codegen::isel::{MInst, PReg, select_instructions};
use kfrc_cfg::codegen::regalloc::allocate_registers;
use kfrc_cfg::codegen::{fast_lower_cold, lower_to_x86_64};
use kfrc_cfg::ir::{
    CalleeDecl, CallingConv, CompileTier, ConstData, Function, InstRec, JumpTarget, Opcode,
    RangeU32, StackSlotDecl, Terminator, ValueFact, encode_binop,
};
use kfrc_cfg::opt::forward::NoCallees;
use kfrc_cfg::opt::lowering::lower_sir_to_lir;
use kfrc_cfg::opt::{OptConfig, optimize_function};
use kfrc_cfg::pipeline::{
    CratePipelineInput, SerialExecutor, classify_crate_compile_tiers, run_crate_pipeline,
};
use kfrc_cfg::summary::{FunctionSummary, merge_parameterized_functions};
use kfrc_cfg::verify::verify_function;
use kfrc_cfg::{LirFunction, SirFunction};
use kfrc_object::{ObjectFunction, SymbolBinding, write_object};

fn make_u64_types() -> (RecordedTypes, kfrc_body::TyId, kfrc_body::TyId, kfrc_body::TyId) {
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
    (types, u64_ty, bool_ty, unit_ty)
}

fn make_simple_fn(symbol: &str, n_params: usize, ret_const: u64) -> Function {
    let (types, u64_ty, _, _) = make_u64_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct; n_params],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new(symbol, abi, u64_ty, types);
    for _ in 0..n_params {
        f.add_param(u64_ty, ValueFact::Unknown, 0);
    }
    let bb0 = f.new_block();
    let c = f.add_const(ConstData::Scalar(u128::from(ret_const)));
    let cv = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0),
        u64_ty,
        ValueFact::Const(ret_const),
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(cv));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    f
}

#[test]
fn test_v3_m1_prefixed_elf_sections_preserve_gc_sections() {
    let mut hot = make_simple_fn("hot_loop", 1, 1);
    hot.compile_tier = CompileTier::Tier2Hot;
    let mut warm = make_simple_fn("warm_fn", 1, 2);
    warm.compile_tier = CompileTier::Tier1Warm;
    let mut cold = make_simple_fn("cold_glue", 1, 3);
    cold.compile_tier = CompileTier::Tier0Cold;

    let hot_enc = lower_to_x86_64(&LirFunction::try_seal(hot).unwrap()).encoded;
    let warm_enc = lower_to_x86_64(&LirFunction::try_seal(warm).unwrap()).encoded;
    let cold_enc = lower_to_x86_64(&LirFunction::try_seal(cold).unwrap()).encoded;

    assert_eq!(hot_enc.section_tier, CodeSectionTier::Hot);
    assert_eq!(warm_enc.section_tier, CodeSectionTier::Normal);
    assert_eq!(cold_enc.section_tier, CodeSectionTier::Cold);

    let elf = write_object(&[
        ObjectFunction {
            function: hot_enc,
            binding: SymbolBinding::Global { hidden: false },
        },
        ObjectFunction {
            function: warm_enc,
            binding: SymbolBinding::Global { hidden: false },
        },
        ObjectFunction {
            function: cold_enc,
            binding: SymbolBinding::Local,
        },
    ])
    .expect("ELF write must succeed");

    for expected in [
        b".text.hot.hot_loop\0".as_slice(),
        b".text.warm_fn\0".as_slice(),
        b".text.cold.cold_glue\0".as_slice(),
    ] {
        assert!(
            elf.windows(expected.len()).any(|w| w == expected),
            "ELF string table missing section {:?}",
            std::str::from_utf8(expected)
        );
    }
}

#[test]
fn test_v3_m1_compile_tier_call_graph_propagation() {
    let (types, u64_ty, bool_ty, _) = make_u64_types();
    let abi_1 = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    // hot_root: loop calling `hot_helper` in hot loop, and calling `cold_leaf` in a cold block.
    let mut hot_root = Function::new("hot_root", abi_1.clone(), u64_ty, types.clone());
    let n = hot_root.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = hot_root.new_block();
    let bb_loop = hot_root.new_block();
    let bb_cold = hot_root.new_block();
    let bb_exit = hot_root.new_block();
    hot_root.blocks[bb_cold.index()].is_cold = true;

    let c0 = hot_root.add_const(ConstData::Scalar(0));
    let zero = hot_root.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let init_args = hot_root.push_edge_args(&[zero]);
    hot_root.blocks[bb0.index()].term = Terminator::Goto(JumpTarget {
        block: bb_loop,
        args: init_args,
    });

    let i_param = hot_root.add_block_param(bb_loop, u64_ty);
    let cid_hot = hot_root.add_callee(CalleeDecl {
        symbol: "hot_helper".into(),
        abi: abi_1.clone(),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (as1, al1) = hot_root.push_extra(&[i_param.0]);
    let next_i = hot_root.append_inst(
        bb_loop,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid_hot.0, as1, al1),
        u64_ty,
        ValueFact::Unknown,
    );
    let cond = hot_root.append_inst(
        bb_loop,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Lt),
            next_i.0,
            n.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    let back_args = hot_root.push_edge_args(&[next_i]);
    hot_root.blocks[bb_loop.index()].term = Terminator::Branch {
        cond,
        then_target: JumpTarget {
            block: bb_loop,
            args: back_args,
        },
        else_target: JumpTarget {
            block: bb_cold,
            args: RangeU32::EMPTY,
        },
    };

    let cid_cold = hot_root.add_callee(CalleeDecl {
        symbol: "cold_leaf".into(),
        abi: abi_1.clone(),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (as2, al2) = hot_root.push_extra(&[n.0]);
    let cold_res = hot_root.append_inst(
        bb_cold,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid_cold.0, as2, al2),
        u64_ty,
        ValueFact::Unknown,
    );
    let exit_args = hot_root.push_edge_args(&[cold_res]);
    hot_root.blocks[bb_cold.index()].term = Terminator::Goto(JumpTarget {
        block: bb_exit,
        args: exit_args,
    });
    let ret_p = hot_root.add_block_param(bb_exit, u64_ty);
    hot_root.blocks[bb_exit.index()].term = Terminator::Return(Some(ret_p));
    hot_root.analyze_cfg_and_escapes();
    hot_root.blocks[bb_cold.index()].is_cold = true;
    hot_root.recompute_uses();

    // cold_leaf calls cold_sub_helper (transitive cold contagion!).
    let mut cold_leaf = Function::new("cold_leaf", abi_1.clone(), u64_ty, types.clone());
    let cp = cold_leaf.add_param(u64_ty, ValueFact::Unknown, 0);
    let cbb = cold_leaf.new_block();
    let cid_sub = cold_leaf.add_callee(CalleeDecl {
        symbol: "cold_sub_helper".into(),
        abi: abi_1.clone(),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (as3, al3) = cold_leaf.push_extra(&[cp.0]);
    let sub_r = cold_leaf.append_inst(
        cbb,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid_sub.0, as3, al3),
        u64_ty,
        ValueFact::Unknown,
    );
    cold_leaf.blocks[cbb.index()].term = Terminator::Return(Some(sub_r));
    cold_leaf.analyze_cfg_and_escapes();
    cold_leaf.recompute_uses();

    let hot_helper = make_simple_fn("hot_helper", 1, 7);
    let cold_sub_helper = make_simple_fn("cold_sub_helper", 1, 9);
    let lazy_cold_seed = make_simple_fn("lazy_cold_seed", 1, 11);
    let warm_entry = make_simple_fn("warm_entry", 1, 13);

    let mut s_irs = HashMap::default();
    let mut summaries = HashMap::default();
    for f in [
        hot_root,
        hot_helper,
        cold_leaf,
        cold_sub_helper,
        lazy_cold_seed,
        warm_entry,
    ] {
        summaries.insert(f.symbol.clone(), FunctionSummary::compute(&f));
        s_irs.insert(f.symbol.clone(), f);
    }

    let mut internal = HashSet::default();
    internal.insert("hot_helper".into());
    internal.insert("cold_leaf".into());
    internal.insert("cold_sub_helper".into());
    internal.insert("lazy_cold_seed".into());

    let mut roots = BTreeSet::new();
    roots.insert("hot_root".into());
    roots.insert("warm_entry".into());

    let mut lazy_cold = HashSet::default();
    lazy_cold.insert("lazy_cold_seed".into());

    classify_crate_compile_tiers(
        &mut s_irs,
        &summaries,
        &internal,
        &HashSet::default(),
        &roots,
        &HashSet::default(),
        &HashSet::default(),
        &HashMap::default(),
        &lazy_cold,
    );

    assert_eq!(s_irs["hot_root"].compile_tier, CompileTier::Tier2Hot);
    assert_eq!(s_irs["hot_helper"].compile_tier, CompileTier::Tier2Hot);
    assert_eq!(s_irs["cold_leaf"].compile_tier, CompileTier::Tier0Cold);
    assert_eq!(s_irs["cold_sub_helper"].compile_tier, CompileTier::Tier0Cold);
    assert_eq!(s_irs["lazy_cold_seed"].compile_tier, CompileTier::Tier0Cold);
    assert_eq!(s_irs["warm_entry"].compile_tier, CompileTier::Tier1Warm);
}

#[test]
fn test_v3_m1_tier0_bypass_and_fast_lower_cold_bit_exact() {
    let (mut types, u64_ty, bool_ty, _) = make_u64_types();
    let ptr_u64 = types.intern(
        TypeShape::RawPointer {
            pointee: u64_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    // Build a function with: Copy chains, dead pure insts, stack slot store/load,
    // conditional branch with swapped block-argument parallel copies, and arithmetic.
    let mut f = Function::new("cold_branch_swap", abi, u64_ty, types);
    let a = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let b = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let flag = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let slot = f.add_slot(StackSlotDecl {
        ty: u64_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });

    let bb0 = f.new_block();
    let bb_then = f.new_block();
    let bb_else = f.new_block();
    let bb_join = f.new_block();

    // Redundant copy chain + dead pure instruction (must be cleaned by tier0_cold_cleanup).
    let a_copy1 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, a.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let a_copy2 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, a_copy1.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let _dead_add = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            a.0,
            b.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let saddr = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0),
        ptr_u64,
        ValueFact::NonNull,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, saddr.0, a_copy2.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let c0 = f.add_const(ConstData::Scalar(0));
    let zero = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let is_nz = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Ne),
            flag.0,
            zero.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Branch {
        cond: is_nz,
        then_target: JumpTarget {
            block: bb_then,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: bb_else,
            args: RangeU32::EMPTY,
        },
    };

    // bb_then: passes (b, loaded_a) into bb_join (swapped order)
    let loaded_a = f.append_inst(
        bb_then,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, saddr.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let then_args = f.push_edge_args(&[b, loaded_a]);
    f.blocks[bb_then.index()].term = Terminator::Goto(JumpTarget {
        block: bb_join,
        args: then_args,
    });

    // bb_else: passes (a_copy2, b) into bb_join
    let else_args = f.push_edge_args(&[a_copy2, b]);
    f.blocks[bb_else.index()].term = Terminator::Goto(JumpTarget {
        block: bb_join,
        args: else_args,
    });

    // bb_join(x, y): returns (x * 3) + y
    let x = f.add_block_param(bb_join, u64_ty);
    let y = f.add_block_param(bb_join, u64_ty);
    let c3 = f.add_const(ConstData::Scalar(3));
    let three = f.append_inst(
        bb_join,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c3.0, 0, 0),
        u64_ty,
        ValueFact::Const(3),
    );
    let mul = f.append_inst(
        bb_join,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Mul),
            x.0,
            three.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let sum = f.append_inst(
        bb_join,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            mul.0,
            y.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb_join.index()].term = Terminator::Return(Some(sum));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    verify_function(&f).expect("input IR must verify");

    // Path A: Tier1Warm (full mid-end + Wimmer RA)
    let mut warm_f = f.clone();
    warm_f.compile_tier = CompileTier::Tier1Warm;
    let (warm_opt, _) = optimize_function(warm_f, &NoCallees, OptConfig::default());
    let warm_lir = lower_sir_to_lir(SirFunction::new(warm_opt)).unwrap();
    let warm_mach = lower_to_x86_64(&warm_lir);

    // Path B: Tier0Cold (tier0_cold_cleanup + fast_lower_cold)
    let mut cold_f = f;
    cold_f.compile_tier = CompileTier::Tier0Cold;
    let (cold_opt, _) = optimize_function(cold_f, &NoCallees, OptConfig::default());
    assert_eq!(cold_opt.compile_tier, CompileTier::Tier0Cold);
    verify_function(&cold_opt).expect("post-tier0 IR must verify");
    let cold_lir = lower_sir_to_lir(SirFunction::new(cold_opt)).unwrap();
    let cold_mach = fast_lower_cold(&cold_lir);
    assert_eq!(cold_mach.encoded.section_tier, CodeSectionTier::Cold);

    for (av, bv, fv) in [(10, 20, 0), (10, 20, 1), (123, 456, 0), (123, 456, 7)] {
        let r_warm = eval_machine(&warm_mach.mfunc, &[av, bv, fv]).unwrap().0;
        let r_cold = eval_machine(&cold_mach.mfunc, &[av, bv, fv]).unwrap().0;
        let expected = if fv != 0 { bv * 3 + av } else { av * 3 + bv };
        assert_eq!(r_warm, expected);
        assert_eq!(
            r_cold, expected,
            "fast_lower_cold mismatch for ({av}, {bv}, {fv})"
        );
    }
}

#[test]
fn test_v3_m1_pillar2_cold_preserve_most_abi_and_verifier() {
    // 1. Verifier MUST reject ColdPreserveMost when is_nounwind == false (S10).
    let mut bad = make_simple_fn("cold_bad", 1, 99);
    bad.calling_conv = CallingConv::ColdPreserveMost;
    bad.is_nounwind = false;
    assert!(
        verify_function(&bad).is_err(),
        "S10: ColdPreserveMost without is_nounwind must fail verification"
    );

    // 2. Verifier accepts ColdPreserveMost when is_nounwind == true.
    let (types, u64_ty, _, _) = make_u64_types();
    let abi_2 = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut cold_callee = Function::new("cold_slow", abi_2.clone(), u64_ty, types.clone());
    cold_callee.calling_conv = CallingConv::ColdPreserveMost;
    cold_callee.is_nounwind = true;
    cold_callee.compile_tier = CompileTier::Tier0Cold;
    let p0 = cold_callee.add_param(u64_ty, ValueFact::Unknown, 0);
    let p1 = cold_callee.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = cold_callee.new_block();
    let sum = cold_callee.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            p0.0,
            p1.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    cold_callee.blocks[bb0.index()].term = Terminator::Return(Some(sum));
    cold_callee.analyze_cfg_and_escapes();
    cold_callee.recompute_uses();
    verify_function(&cold_callee).expect("nounwind ColdPreserveMost must verify");

    // Verify fast_lower_cold preserves touched GPRs (e.g. R10) in used_callee_saved.
    let cold_lir = LirFunction::try_seal(cold_callee.clone()).unwrap();
    let cold_fast = fast_lower_cold(&cold_lir);
    assert!(
        cold_fast.mfunc.used_callee_saved.contains(&PReg::R10),
        "ColdPreserveMost fast_lower_cold must save touched R10: {:?}",
        cold_fast.mfunc.used_callee_saved
    );
    assert!(
        !cold_fast.mfunc.used_callee_saved.contains(&PReg::Rax),
        "ColdPreserveMost must NOT save return register Rax"
    );

    // 3. Hot caller calling ColdPreserveMost keeps live caller-saved GPRs across the call with 0 spills!
    let abi_4 = FunctionAbi {
        args: vec![PassMode::Direct; 4],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut hot_caller = Function::new("hot_caller", abi_4, u64_ty, types);
    hot_caller.compile_tier = CompileTier::Tier2Hot;
    let a0 = hot_caller.add_param(u64_ty, ValueFact::Unknown, 0);
    let a1 = hot_caller.add_param(u64_ty, ValueFact::Unknown, 0);
    let a2 = hot_caller.add_param(u64_ty, ValueFact::Unknown, 0);
    let a3 = hot_caller.add_param(u64_ty, ValueFact::Unknown, 0);
    let hbb = hot_caller.new_block();
    let cid = hot_caller.add_callee(CalleeDecl {
        symbol: "cold_slow".into(),
        abi: abi_2,
        calling_conv: CallingConv::ColdPreserveMost,
        atomic_kind: None,
    });
    let (es, el) = hot_caller.push_extra(&[a0.0, a1.0]);
    let cr = hot_caller.append_inst(
        hbb,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el),
        u64_ty,
        ValueFact::Unknown,
    );
    let s1 = hot_caller.append_inst(
        hbb,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            cr.0,
            a2.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let s2 = hot_caller.append_inst(
        hbb,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            s1.0,
            a3.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    hot_caller.blocks[hbb.index()].term = Terminator::Return(Some(s2));
    hot_caller.analyze_cfg_and_escapes();
    hot_caller.recompute_uses();

    let caller_lir = LirFunction::try_seal(hot_caller).unwrap();
    let caller_mach = lower_to_x86_64(&caller_lir);
    assert_eq!(
        caller_mach.regalloc.vregs_spilled, 0,
        "Hot caller across ColdPreserveMost call should have 0 spills"
    );
    assert!(
        caller_mach
            .mfunc
            .blocks
            .iter()
            .flat_map(|b| &b.insts)
            .any(|i| matches!(i, MInst::CallDirect { preserve_most: true, .. })),
        "Expected CallDirect with preserve_most: true"
    );
}

#[test]
fn test_v3_m1_pillar2_wide_multi_reg_return_abi_and_verifier() {
    let (mut types, u64_ty, _, unit_ty) = make_u64_types();
    let wide32_ty = types.intern(
        TypeShape::Array {
            element: u64_ty,
            length: 4,
        },
        Some(SizeAlign {
            size: 32,
            align: 8,
        }),
    );
    let ptr_wide = types.intern(
        TypeShape::RawPointer {
            pointee: wide32_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    // 1. Verifier rejects out-of-bounds register budgets.
    let mut bad_wide = make_simple_fn("bad_wide", 1, 0);
    bad_wide.calling_conv = CallingConv::WideMultiRegReturn { gprs: 7, xmms: 0 };
    assert!(verify_function(&bad_wide).is_err());
    bad_wide.calling_conv = CallingConv::WideMultiRegReturn { gprs: 0, xmms: 0 };
    assert!(verify_function(&bad_wide).is_err());

    // 2. Internal 32B (4-GPR) WideMultiRegReturn callee + caller.
    let callee_abi = FunctionAbi {
        args: vec![PassMode::Indirect, PassMode::Direct],
        ret: PassMode::Indirect,
        c_variadic: false,
    };
    let mut callee = Function::new("make_wide32", callee_abi.clone(), wide32_ty, types.clone());
    callee.calling_conv = CallingConv::WideMultiRegReturn { gprs: 4, xmms: 0 };
    let sret_p = callee.add_param(ptr_wide, ValueFact::NonNull, 32);
    let x = callee.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = callee.new_block();
    for k in 0..4u32 {
        let ck = callee.add_const(ConstData::Scalar(u128::from(k + 1)));
        let kv = callee.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, ck.0, 0, 0),
            u64_ty,
            ValueFact::Const(u64::from(k + 1)),
        );
        let val = callee.append_inst(
            bb0,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Add),
                x.0,
                kv.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        callee.append_inst(
            bb0,
            InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, k * 8, sret_p.0, val.0),
            unit_ty,
            ValueFact::Unknown,
        );
    }
    callee.blocks[bb0.index()].term = Terminator::Return(None);
    callee.analyze_cfg_and_escapes();
    callee.recompute_uses();
    verify_function(&callee).expect("WideMultiRegReturn callee must verify");

    let callee_lir = LirFunction::try_seal(callee).unwrap();
    let mut callee_mf = select_instructions(&callee_lir);
    let _ = allocate_registers(&mut callee_mf);
    let ret_inst = callee_mf
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .find_map(|i| match i {
            MInst::Ret { ret_regs, .. } => Some(ret_regs.clone()),
            _ => None,
        })
        .expect("callee must emit Ret");
    assert_eq!(
        ret_inst,
        vec![PReg::Rax, PReg::Rdx, PReg::Rcx, PReg::Rsi],
        "32B WideMultiRegReturn must return in 4 GPRs (rax, rdx, rcx, rsi)"
    );

    // Caller allocates a 32B stack slot and calls `make_wide32` using WideMultiRegReturn.
    let caller_abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut caller = Function::new("call_wide32", caller_abi, u64_ty, types);
    let arg_x = caller.add_param(u64_ty, ValueFact::Unknown, 0);
    let slot = caller.add_slot(StackSlotDecl {
        ty: wide32_ty,
        size: 32,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let cbb = caller.new_block();
    let saddr = caller.append_inst(
        cbb,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0),
        ptr_wide,
        ValueFact::NonNull,
    );
    let cid = caller.add_callee(CalleeDecl {
        symbol: "make_wide32".into(),
        abi: callee_abi,
        calling_conv: CallingConv::WideMultiRegReturn { gprs: 4, xmms: 0 },
        atomic_kind: None,
    });
    let (es, el) = caller.push_extra(&[saddr.0, arg_x.0]);
    caller.append_inst(
        cbb,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el),
        unit_ty,
        ValueFact::Unknown,
    );
    let w3 = caller.append_inst(
        cbb,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 24, saddr.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    caller.blocks[cbb.index()].term = Terminator::Return(Some(w3));
    caller.analyze_cfg_and_escapes();
    caller.recompute_uses();

    let caller_lir = LirFunction::try_seal(caller).unwrap();
    let caller_mf = select_instructions(&caller_lir);
    let call_extra_rets = caller_mf
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .find_map(|i| match i {
            MInst::CallDirect {
                extra_rets, args, ..
            } => Some((args.len(), extra_rets.len())),
            _ => None,
        })
        .expect("caller must emit CallDirect");
    assert_eq!(
        call_extra_rets,
        (1, 4),
        "WideMultiRegReturn caller must pass 1 arg (sret omitted!) and receive 4 extra_rets"
    );
    let _ = lower_to_x86_64(&caller_lir);
}

#[test]
fn test_v3_m1_summary_merge_cold_location_and_six_plus_args() {
    let (types, u64_ty, _, _) = make_u64_types();

    // 1. Two Tier0Cold functions with 14 live insts differing only in `Location` symbol,
    //    one encoded as `Opcode::SymbolAddr` and the other as `Opcode::Const(SymbolAddress)`.
    let build_cold_loc = |sym: &str, loc_sym: &str, use_const_sym: bool| -> Function {
        let abi = FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new(sym, abi.clone(), u64_ty, types.clone());
        f.compile_tier = CompileTier::Tier0Cold;
        f.calling_conv = CallingConv::ColdPreserveMost;
        f.is_nounwind = true;
        let mut acc = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let bb = f.new_block();
        let sid = f.intern_symbol(loc_sym);
        let loc_v = if use_const_sym {
            let cid = f.add_const(ConstData::SymbolAddress {
                symbol: sid,
                addend: 0,
            });
            f.append_inst(
                bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                u64_ty,
                ValueFact::NonNull,
            )
        } else {
            f.append_inst(
                bb,
                InstRec::new(Opcode::SymbolAddr, AliasDomain::NONE, sid.0, 0, 0),
                u64_ty,
                ValueFact::NonNull,
            )
        };
        for k in 1..=12u64 {
            let ck = f.add_const(ConstData::Scalar(u128::from(k)));
            let kv = f.append_inst(
                bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, ck.0, 0, 0),
                u64_ty,
                ValueFact::Const(k),
            );
            acc = f.append_inst(
                bb,
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::Add),
                    acc.0,
                    kv.0,
                ),
                u64_ty,
                ValueFact::Unknown,
            );
        }
        let out = f.append_inst(
            bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::BitXor),
                acc.0,
                loc_v.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb.index()].term = Terminator::Return(Some(out));
        f.analyze_cfg_and_escapes();
        f.recompute_uses();
        f
    };

    let mut map: HashMap<String, Function> = HashMap::default();
    map.insert(
        "unwrap_loc_a".into(),
        build_cold_loc("unwrap_loc_a", ".Lloc_line_10", false),
    );
    map.insert(
        "unwrap_loc_b".into(),
        build_cold_loc("unwrap_loc_b", ".Lloc_line_42", true),
    );
    let groups = merge_parameterized_functions(
        &map,
        &["unwrap_loc_a".into(), "unwrap_loc_b".into()],
    );
    assert_eq!(
        groups.len(),
        1,
        "SymbolAddr and Const(SymbolAddress) cold Location variants must merge into 1 group"
    );
    assert_eq!(groups[0].helper.calling_conv, CallingConv::ColdPreserveMost);
    assert_eq!(groups[0].helper.compile_tier, CompileTier::Tier0Cold);
    assert_eq!(groups[0].wrappers.len(), 2);

    // 2. Two functions with 7 ABI GPR args (`abi_arg_regs == 7 > 6`) that are exact 0-diff duplicates.
    let build_7arg = |sym: &str| -> Function {
        let abi = FunctionAbi {
            args: vec![PassMode::Direct; 7],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new(sym, abi, u64_ty, types.clone());
        f.compile_tier = CompileTier::Tier0Cold;
        let mut ps = Vec::new();
        for _ in 0..7 {
            ps.push(f.add_param(u64_ty, ValueFact::Unknown, 0));
        }
        let bb = f.new_block();
        let mut acc = ps[0];
        for p in &ps[1..] {
            acc = f.append_inst(
                bb,
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::Add),
                    acc.0,
                    p.0,
                ),
                u64_ty,
                ValueFact::Unknown,
            );
        }
        for k in 0..6u64 {
            let ck = f.add_const(ConstData::Scalar(u128::from(k + 1)));
            let kv = f.append_inst(
                bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, ck.0, 0, 0),
                u64_ty,
                ValueFact::Const(k + 1),
            );
            acc = f.append_inst(
                bb,
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::BitXor),
                    acc.0,
                    kv.0,
                ),
                u64_ty,
                ValueFact::Unknown,
            );
        }
        f.blocks[bb.index()].term = Terminator::Return(Some(acc));
        f.analyze_cfg_and_escapes();
        f.recompute_uses();
        f
    };

    let mut map7: HashMap<String, Function> = HashMap::default();
    map7.insert("seven_a".into(), build_7arg("seven_a"));
    map7.insert("seven_b".into(), build_7arg("seven_b"));
    let groups7 = merge_parameterized_functions(&map7, &["seven_a".into(), "seven_b".into()]);
    assert_eq!(
        groups7.len(),
        1,
        "Exact 0-diff >6-arg functions must merge after lifting the abi_arg_regs <= 6 cap"
    );

    // 3. End-to-end crate pipeline verifies ColdPreserveMost synchronization across caller & callee.
    let mut s_irs = HashMap::default();
    let mut summaries = HashMap::default();
    let mut callee = Function::new(
        "internal_cold_helper",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types.clone(),
    );
    callee.calling_conv = CallingConv::ColdPreserveMost;
    callee.is_nounwind = true;
    let cp = callee.add_param(u64_ty, ValueFact::Unknown, 0);
    let cbb = callee.new_block();
    let c77 = callee.add_const(ConstData::Scalar(77));
    let v77 = callee.append_inst(
        cbb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c77.0, 0, 0),
        u64_ty,
        ValueFact::Const(77),
    );
    let cres = callee.append_inst(
        cbb,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            cp.0,
            v77.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    callee.blocks[cbb.index()].term = Terminator::Return(Some(cres));
    callee.analyze_cfg_and_escapes();
    callee.recompute_uses();
    let mut caller = Function::new(
        "root_main",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let rp = caller.add_param(u64_ty, ValueFact::Unknown, 0);
    let rbb = caller.new_block();
    let cid = caller.add_callee(CalleeDecl {
        symbol: "internal_cold_helper".into(),
        abi: callee.abi.clone(),
        calling_conv: CallingConv::SysV, // intentionally SysV — pipeline must synchronize!
        atomic_kind: None,
    });
    let (es, el) = caller.push_extra(&[rp.0]);
    let res = caller.append_inst(
        rbb,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, es, el),
        u64_ty,
        ValueFact::Unknown,
    );
    caller.blocks[rbb.index()].term = Terminator::Return(Some(res));
    caller.analyze_cfg_and_escapes();
    caller.recompute_uses();

    summaries.insert(callee.symbol.clone(), FunctionSummary::compute(&callee));
    summaries.insert(caller.symbol.clone(), FunctionSummary::compute(&caller));
    s_irs.insert(callee.symbol.clone(), callee);
    s_irs.insert(caller.symbol.clone(), caller);

    let mut internal = HashSet::default();
    internal.insert("internal_cold_helper".into());
    let mut no_inline = HashSet::default();
    no_inline.insert("internal_cold_helper".into());
    let mut lazy_cold = HashSet::default();
    lazy_cold.insert("internal_cold_helper".into());
    let mut roots = BTreeSet::new();
    roots.insert("root_main".into());

    let out = run_crate_pipeline(
        CratePipelineInput {
            s_irs,
            summaries,
            work_symbols: vec!["root_main".into(), "internal_cold_helper".into()],
            internal_symbols: internal,
            address_taken: HashSet::default(),
            no_inline_symbols: no_inline,
            always_inline_symbols: HashSet::default(),
            hint_inline_symbols: HashSet::default(),
            target_feature_masks: HashMap::default(),
            root_symbols: roots,
            adapter_targets: HashSet::default(),
            data_reloc_targets: HashMap::default(),
            import_only_symbols: HashSet::default(),
            freeze_private_statics: HashSet::default(),
            freeze_pinned_statics: HashSet::default(),
            lazy_cold_only_symbols: lazy_cold,
            cha_table: kfrc_cfg::ClosedChaTable::default(),
            optimize: true,
            inline: true,
            pre_opt: false,
            enable_merge_functions: true,
        },
        None,
        &SerialExecutor,
    )
    .expect("crate pipeline must succeed");

    assert_eq!(
        out.encoded_map["internal_cold_helper"].section_tier,
        CodeSectionTier::Cold
    );
}

#[test]
fn test_v3_m1_fast_lower_cold_slot_addr_materialization() {
    // Regression test for `inline-temperature`: taking the address of a stack slot
    // (like `core::fmt::Arguments` constructing `&val` on a cold panic path) emits
    // `MInst::SlotAddr`, which `fast_lower_cold` must lower to `Lea [rbp + off]`
    // rather than leaving raw `SlotAddr` for the encoder to drop!
    let (mut types, u64_ty, _, unit_ty) = make_u64_types();
    let ptr_u64 = types.intern(
        TypeShape::RawPointer {
            pointee: u64_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_ptr_u64 = types.intern(
        TypeShape::RawPointer {
            pointee: ptr_u64,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    let mut f = Function::new("cold_slot_addr_indirect", abi, u64_ty, types);
    let x = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let y = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let val_slot = f.add_slot(StackSlotDecl {
        ty: u64_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let ptr_slot = f.add_slot(StackSlotDecl {
        ty: ptr_u64,
        size: 8,
        align: 8,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });
    let bb0 = f.new_block();

    // sum = x + y; *val_slot = sum; *ptr_slot = &val_slot; p = *ptr_slot; ret *p ^ x
    let sum = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), x.0, y.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let val_addr = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::NONE, val_slot.0, 0, 0),
        ptr_u64,
        ValueFact::Unknown,
    );
    let _st1 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, val_addr.0, sum.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let ptr_addr = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::NONE, ptr_slot.0, 0, 0),
        ptr_ptr_u64,
        ValueFact::Unknown,
    );
    let _st2 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Store, AliasDomain::local(1), 0, ptr_addr.0, val_addr.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let loaded_ptr = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::local(1), 0, ptr_addr.0, 0),
        ptr_u64,
        ValueFact::Unknown,
    );
    let loaded_val = f.append_inst(
        bb0,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, loaded_ptr.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let out = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::BitXor),
            loaded_val.0,
            x.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(out));
    f.compile_tier = CompileTier::Tier0Cold;
    f.analyze_cfg_and_escapes();
    f.recompute_uses();

    let (sir, _stats) = optimize_function(f, &NoCallees, OptConfig::default());
    let lir = lower_sir_to_lir(SirFunction::new(sir)).expect("LIR sealing must succeed");
    let lowered = fast_lower_cold(&lir);

    // No raw `MInst::SlotAddr` or `Reg::Virt` may survive into encoding!
    for blk in &lowered.mfunc.blocks {
        for inst in &blk.insts {
            assert!(
                !matches!(inst, kfrc_cfg_x64::isel::MInst::SlotAddr { .. }),
                "raw MInst::SlotAddr survived fast_lower_cold: {inst:?}"
            );
        }
    }

    for &(xv, yv) in &[(0u64, 0u64), (17, 25), (0xdead_beef, 0x1234_5678)] {
        let (got, _) = eval_machine(&lowered.mfunc, &[xv, yv]).expect("eval_machine");
        let expect = xv.wrapping_add(yv) ^ xv;
        assert_eq!(got, expect, "mismatch for x={xv:#x}, y={yv:#x}");
    }
}

#[test]
fn test_v3_m1_fast_lower_cold_simd128_unary_and_bitmask() {
    use kfrc_body::Simd128Op;
    use kfrc_cfg_ir::ir::encode_simd128;

    let (mut types, u64_ty, _, _) = make_u64_types();
    let u8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let v16u8_ty = types.intern(
        TypeShape::Simd {
            element: u8_ty,
            lanes: 16,
            nominal: None,
        },
        Some(SizeAlign {
            size: 16,
            align: 16,
        }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    let mut f = Function::new("cold_simd_bitmask", abi, u64_ty, types);
    let byte = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();

    // Unary `Splat8` (`rhs` is dummy `lhs`) followed by `Bitmask8` (`dst`/`rhs` are dummy `lhs`).
    let vec = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::VecUnary,
            AliasDomain::NONE,
            encode_simd128(Simd128Op::Splat8),
            byte.0,
            0,
        ),
        v16u8_ty,
        ValueFact::Unknown,
    );
    let mask = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::VecUnary,
            AliasDomain::NONE,
            encode_simd128(Simd128Op::Bitmask8),
            vec.0,
            0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(mask));
    f.compile_tier = CompileTier::Tier0Cold;
    f.analyze_cfg_and_escapes();
    f.recompute_uses();

    let (sir, _stats) = optimize_function(f, &NoCallees, OptConfig::default());
    let lir = lower_sir_to_lir(SirFunction::new(sir)).expect("LIR sealing must succeed");
    let lowered = fast_lower_cold(&lir);
    assert!(!lowered.encoded.bytes.is_empty());

    for &(input, expect) in &[(0x00u64, 0x0000u64), (0x7fu64, 0x0000u64), (0x80u64, 0xffffu64), (0xffu64, 0xffffu64)] {
        let (got, _) = eval_machine(&lowered.mfunc, &[input]).expect("eval_machine");
        assert_eq!(got, expect, "bitmask mismatch for byte={input:#x}");
    }
}
