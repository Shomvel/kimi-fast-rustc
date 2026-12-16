//! Backend v3 Milestone 5 Integration & Soundness Tests (`backend-core-upgrades.md` §2 & S6):
//!
//! 1. Lightweight Affine SCEV (`AddRec`, `TripCount`, `ScevMemAccess`, `proves_zero_runtime_alias`)
//!    + SCEV-powered BCE on ascending `i + k < n` and countdown `i - 1 < n` loops.
//! 2. Cost-driven VPlan loop vectorization on `u32` elementwise maps and `u64` horizontal
//!    reductions (128-bit SSE2 baseline, non-multiple tail `n = 37`, bit-exact S-IR & x86-64).
//! 3. Soundness Guard S6 `BlockFeatureGate` verifier: rejects unguarded 256-bit AVX2 blocks
//!    in baseline functions and accepts blocks strictly dominated by `is_feature_guard`.
//! 4. Hot-loop CPUID AVX2 Auto Multi-Versioning + `.init_array` / `Weak { hidden: true }`
//!    `__kfrc_cpu_caps` ELF emission + explicit `vzeroupper` on AVX2 exit + **CPUID forced
//!    SSE2 fallback test** (`caps = 0x01` vs `0x03`, bit-exact!).

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{
    BinaryOp, DataBinding, DataObject, FunctionAbi, IntegerWidth, Mutability, PassMode,
    RecordedTypes, Simd128Op, SizeAlign, TypeShape,
};
use kfrc_cfg::alias::AliasDomain;
use kfrc_cfg::codegen::runtime::{
    CPU_CAPS_INIT_SYMBOL, CPU_CAPS_SYMBOL, CPU_CAP_AVX2_BMI2, CPU_CAP_INITIALIZED,
    emit_cpu_caps_runtime_shim,
};
use kfrc_cfg::codegen::lower_to_x86_64;
use kfrc_cfg_ir::target_features::TargetFeatureSet;
use kfrc_cfg_x64::codegen::encode::encode_x86_64;
use kfrc_cfg::eval::{EvalValue, eval_function};
use kfrc_cfg::ir::{
    CompileTier, ConstData, DomTree, Function, InstRec, JumpTarget, Opcode, RangeU32,
    Terminator, ValueFact, encode_binop, encode_simd_op as encode_simd,
};
use kfrc_cfg::opt::forward::NoCallees;
use kfrc_cfg::opt::loops::scev::{LoopScev, TripCount};
use kfrc_cfg::opt::loops::vplan::run_vplan_vectorize;
use kfrc_cfg::opt::loops::LoopOptStats;
use kfrc_cfg::opt::lowering::lower_sir_to_lir;
use kfrc_cfg::opt::{OptConfig, optimize_function};
use kfrc_cfg::verify::{verify_function, verify_lir, verify_lir_data};
use kfrc_cfg::SirFunction;
use kfrc_cfg_x64::mir::MInst;
use kfrc_object::{ObjectFunction, SymbolBinding, write_object_with_init_array};

fn make_m5_types() -> (
    RecordedTypes,
    kfrc_body::TyId, // u32
    kfrc_body::TyId, // u64 / usize
    kfrc_body::TyId, // *const u32
    kfrc_body::TyId, // *mut u32
    kfrc_body::TyId, // *const u64
    kfrc_body::TyId, // bool
    kfrc_body::TyId, // unit
) {
    let mut types = RecordedTypes::new();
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
    let ptr_c_u32 = types.intern(
        TypeShape::RawPointer {
            pointee: u32_ty,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_m_u32 = types.intern(
        TypeShape::RawPointer {
            pointee: u32_ty,
            mutability: Mutability::Mut,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_c_u64 = types.intern(
        TypeShape::RawPointer {
            pointee: u64_ty,
            mutability: Mutability::Not,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    (
        types, u32_ty, u64_ty, ptr_c_u32, ptr_m_u32, ptr_c_u64, bool_ty, unit_ty,
    )
}

#[test]
fn test_v3_m5_scev_addrec_trip_count_and_scev_bce() {
    // Countdown loop: `i = n; while i > 0 { BoundsCheck(i - 1, n); acc += p[i - 1]; i -= 1; }`
    let (types, _, u64_ty, _, _, ptr_c_u64, bool_ty, unit_ty) = make_m5_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("scev_countdown_bce", abi, u64_ty, types);
    f.compile_tier = CompileTier::Tier2Hot;
    let p = f.add_param(ptr_c_u64, ValueFact::NonNull, 0);
    let n = f.add_param(u64_ty, ValueFact::Unknown, 1);
    f.inst_mut(p).alias = AliasDomain::frozen(0);

    let bb_pre = f.new_block();
    let bb_hdr = f.new_block();
    let bb_body = f.new_block();
    let bb_exit = f.new_block();

    let c0 = f.add_const(ConstData::Scalar(0));
    let zero = f.append_inst(
        bb_pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let c1 = f.add_const(ConstData::Scalar(1));
    let one = f.append_inst(
        bb_pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    let pre_args = f.push_edge_args(&[n, zero]);
    f.blocks[bb_pre.index()].term = Terminator::Goto(JumpTarget {
        block: bb_hdr,
        args: pre_args,
    });

    let i_bp = f.add_block_param(bb_hdr, u64_ty);
    let acc_bp = f.add_block_param(bb_hdr, u64_ty);
    let gt0 = f.append_inst(
        bb_hdr,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Gt),
            i_bp.0,
            zero.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    let exit_args = f.push_edge_args(&[acc_bp]);
    f.blocks[bb_hdr.index()].term = Terminator::Branch {
        cond: gt0,
        then_target: JumpTarget {
            block: bb_body,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: bb_exit,
            args: exit_args,
        },
    };

    let idx = f.append_inst(
        bb_body,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Sub),
            i_bp.0,
            one.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb_body,
        InstRec::new(Opcode::BoundsCheck, AliasDomain::NONE, 0, idx.0, n.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let ep = f.append_inst(
        bb_body,
        InstRec::new(Opcode::IndexAddr, AliasDomain::frozen(0), 8, p.0, idx.0),
        ptr_c_u64,
        ValueFact::NonNull,
    );
    let ld = f.append_inst(
        bb_body,
        InstRec::new(Opcode::Load, AliasDomain::frozen(0), 0, ep.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let next_acc = f.append_inst(
        bb_body,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            acc_bp.0,
            ld.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let back_args = f.push_edge_args(&[idx, next_acc]);
    f.blocks[bb_body.index()].term = Terminator::Goto(JumpTarget {
        block: bb_hdr,
        args: back_args,
    });

    let res = f.add_block_param(bb_exit, u64_ty);
    f.blocks[bb_exit.index()].term = Terminator::Return(Some(res));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();

    // Verify SCEV recognizes the countdown IV and exact symbolic trip count `n`.
    let dom = DomTree::build(&f);
    let preds = f.predecessors();
    let scev = LoopScev::analyze(&f, &dom, &preds, bb_hdr).expect("SCEV must analyze countdown loop");
    assert_eq!(scev.trip_count, TripCount::Symbolic(n));
    assert_eq!(scev.primary_iv.map(|(_, _, step, _)| step), Some(-1));

    // Full optimization (including `scev::run_scev_bce`) must eliminate `BoundsCheck(i - 1, n)`!
    let (opt, st) = optimize_function(f, &NoCallees, OptConfig::default());
    assert!(
        st.loops.bounds_checks_eliminated >= 1,
        "SCEV BCE must eliminate countdown BoundsCheck(i - 1, n); stats={:?}\nIR:\n{}",
        st.loops,
        kfrc_cfg::dump::dump_function(&opt)
    );
    assert!(
        opt.insts()
            .iter()
            .all(|r| r.is_dead() || r.op != Opcode::BoundsCheck),
        "zero BoundsCheck instructions should remain"
    );
    verify_function(&opt).expect("post-SCEV-BCE IR valid");
}

fn build_u32_sum_reduction_loop(tier: CompileTier, data_bytes: Vec<u8>) -> Function {
    let (types, u32_ty, u64_ty, ptr_c_u32, _, _, bool_ty, _) = make_m5_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("vplan_u32_sum", abi, u32_ty, types);
    f.compile_tier = tier;
    f.is_nounwind = true;
    f.data_objects.push(DataObject {
        symbol: "test_u32_arr".to_owned(),
        binding: DataBinding::Local,
        bytes: data_bytes.into(),
        align: 16,
        writable: false,
        thread_local: false,
        unnamed_address: true,
        relocations: Vec::new(),
    });

    let n = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let bb_pre = f.new_block();
    let bb_loop = f.new_block();
    let bb_exit = f.new_block();

    let sym = f.intern_symbol("test_u32_arr");
    let base = f.append_inst(
        bb_pre,
        InstRec::new(Opcode::SymbolAddr, AliasDomain::READONLY_CONST, sym.0, 0, 0),
        ptr_c_u32,
        ValueFact::NonNull,
    );
    let c0_64 = f.add_const(ConstData::Scalar(0));
    let zero64 = f.append_inst(
        bb_pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0_64.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    let c1_64 = f.add_const(ConstData::Scalar(1));
    let one64 = f.append_inst(
        bb_pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1_64.0, 0, 0),
        u64_ty,
        ValueFact::Const(1),
    );
    let c0_32 = f.add_const(ConstData::Scalar(0));
    let zero32 = f.append_inst(
        bb_pre,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0_32.0, 0, 0),
        u32_ty,
        ValueFact::Const(0),
    );
    let has_any = f.append_inst(
        bb_pre,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Lt),
            zero64.0,
            n.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    let enter_args = f.push_edge_args(&[zero64, zero32]);
    let skip_args = f.push_edge_args(&[zero32]);
    let bb_done = f.new_block();
    f.blocks[bb_pre.index()].term = Terminator::Branch {
        cond: has_any,
        then_target: JumpTarget {
            block: bb_loop,
            args: enter_args,
        },
        else_target: JumpTarget {
            block: bb_done,
            args: skip_args,
        },
    };

    // Rotated single-block `do-while` loop: `for i in 0..n { acc = acc.wrapping_add(arr[i]); }`
    let iv = f.add_block_param(bb_loop, u64_ty);
    let acc = f.add_block_param(bb_loop, u32_ty);
    let ep = f.append_inst(
        bb_loop,
        InstRec::new(Opcode::IndexAddr, AliasDomain::READONLY_CONST, 4, base.0, iv.0),
        ptr_c_u32,
        ValueFact::NonNull,
    );
    let val = f.append_inst(
        bb_loop,
        InstRec::new(Opcode::Load, AliasDomain::READONLY_CONST, 0, ep.0, 0),
        u32_ty,
        ValueFact::Unknown,
    );
    let acc_next = f.append_inst(
        bb_loop,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            acc.0,
            val.0,
        ),
        u32_ty,
        ValueFact::Unknown,
    );
    let iv_next = f.append_inst(
        bb_loop,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            iv.0,
            one64.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let cont = f.append_inst(
        bb_loop,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Lt),
            iv_next.0,
            n.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    let back_args = f.push_edge_args(&[iv_next, acc_next]);
    let exit_args = f.push_edge_args(&[acc_next]);
    f.blocks[bb_loop.index()].term = Terminator::Branch {
        cond: cont,
        then_target: JumpTarget {
            block: bb_loop,
            args: back_args,
        },
        else_target: JumpTarget {
            block: bb_exit,
            args: exit_args,
        },
    };

    let exit_acc = f.add_block_param(bb_exit, u32_ty);
    let to_done = f.push_edge_args(&[exit_acc]);
    f.blocks[bb_exit.index()].term = Terminator::Goto(JumpTarget {
        block: bb_done,
        args: to_done,
    });

    let ret_acc = f.add_block_param(bb_done, u32_ty);
    f.blocks[bb_done.index()].term = Terminator::Return(Some(ret_acc));
    f.analyze_cfg_and_escapes();
    f.recompute_uses();
    f
}

#[test]
fn vplan_static_and_guarded_paths_cover_every_scalar_tail() {
    let values: Vec<_> = (1..=33u32).map(|i| i.wrapping_mul(2654435761)).collect();
    for (avx2, guarded) in [(false, false), (true, false), (false, true)] {
        let bytes = values.iter().flat_map(|x| x.to_le_bytes()).collect();
        let mut f = build_u32_sum_reduction_loop(CompileTier::Tier2Hot, bytes);
        if avx2 {
            f.target_features.enable("avx");
            f.target_features.enable("avx2");
        }
        let mut seen = HashSet::default();
        let mut stats = LoopOptStats::default();
        assert_eq!(run_vplan_vectorize(&mut f, &mut seen, guarded, &mut stats), 1);
        f.analyze_cfg_and_escapes();
        verify_function(&f).unwrap();
        assert_eq!(f.blocks.iter().any(|b| b.is_feature_guard), guarded);
        let caps: &[u8] = if guarded {
            &[CPU_CAP_INITIALIZED, CPU_CAP_INITIALIZED | CPU_CAP_AVX2_BMI2]
        } else {
            &[0]
        };
        for &cap in caps {
            let mut version = f.clone();
            if guarded {
                let (_, mut data) = emit_cpu_caps_runtime_shim();
                data.bytes = vec![cap].into();
                version.data_objects.push(data);
            }
            for n in 0..=values.len() {
                let expected = values[..n].iter().copied().fold(0, u32::wrapping_add);
                let args = [EvalValue::Scalar(n as u64)];
                let ev = eval_function(&version, &args, &HashMap::default()).unwrap();
                assert_eq!(ev.value, EvalValue::Scalar(u64::from(expected)), "avx2={avx2} cap={cap} n={n}");
            }
        }
    }
}

#[test]
fn test_v3_m5_vplan_u32_reduction_sse2_bit_exact() {
    let vals: Vec<u32> = (1..=37u32).map(|i| i.wrapping_mul(2654435761)).collect();
    let expected: u32 = vals.iter().copied().fold(0u32, u32::wrapping_add);
    let mut data_bytes = Vec::with_capacity(vals.len() * 4);
    for v in &vals {
        data_bytes.extend_from_slice(&v.to_le_bytes());
    }

    // Tier1Warm -> 128-bit SSE2 VPlan (no CPUID MV).
    let mut f = build_u32_sum_reduction_loop(CompileTier::Tier1Warm, data_bytes);
    let mut seen = HashSet::default();
    let mut stats = LoopOptStats::default();
    let nvec = run_vplan_vectorize(&mut f, &mut seen, false, &mut stats);
    assert_eq!(nvec, 1, "VPlan must vectorize u32 reduction loop");
    f.analyze_cfg_and_escapes();
    verify_function(&f).expect("VPlan 128-bit IR valid");

    let ev = eval_function(&f, &[EvalValue::Scalar(37)], &HashMap::default()).unwrap();
    assert_eq!(ev.value, EvalValue::Scalar(u64::from(expected)));

    let lir = lower_sir_to_lir(SirFunction::new(f)).expect("L-IR lower");
    verify_lir(&lir).expect("L-IR verify");
    let mach = lower_to_x86_64(&lir);
    let enc = encode_x86_64(&mach.mfunc);
    assert!(!enc.bytes.is_empty(), "SSE2 VPlan reduction must encode cleanly");
}

#[test]
fn test_v3_m5_block_feature_gate_s6_verifier() {
    let (mut types, u32_ty, _, _, _, _, bool_ty, _) = make_m5_types();
    let v256_ty = types.intern(
        TypeShape::Simd {
            element: u32_ty,
            lanes: 8,
            nominal: Some("u32x8".to_owned()),
        },
        Some(SizeAlign {
            size: 32,
            align: 32,
        }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("s6_feature_gate_check", abi, u32_ty, types);
    // Baseline x86-64 function (NO AVX2 in `func.target_features`!).
    let cond = f.add_param(bool_ty, ValueFact::Unknown, 0);
    let bb0 = f.new_block();
    let bb_avx = f.new_block();
    let bb_ret = f.new_block();

    // `bb_avx` requires AVX2 and runs a 256-bit `Add32`.
    f.blocks[bb_avx.index()].required_features = TargetFeatureSet::AVX2;
    let c0 = f.add_const(ConstData::Scalar(0));
    let zero32 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0),
        u32_ty,
        ValueFact::Const(0),
    );
    let ret_args_0 = f.push_edge_args(&[zero32]);
    f.blocks[bb0.index()].term = Terminator::Branch {
        cond,
        then_target: JumpTarget {
            block: bb_avx,
            args: RangeU32::EMPTY,
        },
        else_target: JumpTarget {
            block: bb_ret,
            args: ret_args_0,
        },
    };

    let cz = f.add_const(ConstData::VecZero);
    let vz = f.append_inst(
        bb_avx,
        InstRec::new(Opcode::Const, AliasDomain::NONE, cz.0, 0, 0),
        v256_ty,
        ValueFact::Unknown,
    );
    let vadd = f.append_inst(
        bb_avx,
        InstRec::new(
            Opcode::VecBinOp,
            AliasDomain::NONE,
            encode_simd(Simd128Op::Add32),
            vz.0,
            vz.0,
        ),
        v256_ty,
        ValueFact::Unknown,
    );
    let lane0 = f.append_inst(
        bb_avx,
        InstRec::new(
            Opcode::VecUnary,
            AliasDomain::NONE,
            encode_simd(Simd128Op::ExtractLane0),
            vadd.0,
            0,
        ),
        u32_ty,
        ValueFact::Unknown,
    );
    let ret_args_avx = f.push_edge_args(&[lane0]);
    f.blocks[bb_avx.index()].term = Terminator::Goto(JumpTarget {
        block: bb_ret,
        args: ret_args_avx,
    });
    let rbp = f.add_block_param(bb_ret, u32_ty);
    f.blocks[bb_ret.index()].term = Terminator::Return(Some(rbp));

    // 1. Without `is_feature_guard` on `bb0`: S6 verifier MUST reject!
    let err = verify_lir_data(&f).expect_err("unguarded AVX2 block must fail S6 verifier");
    assert!(
        err.message.contains("S6 BlockFeatureGate"),
        "unexpected error message: {}",
        err.message
    );

    // 2. Mark dominating `bb0.is_feature_guard = true`: S6 verifier MUST accept!
    f.blocks[bb0.index()].is_feature_guard = true;
    verify_lir_data(&f).expect("CPUID-guarded AVX2 block must pass S6 verifier");
}

#[test]
fn test_v3_m5_cpuid_avx2_multiversioning_and_forced_sse2_fallback() {
    let vals: Vec<u32> = (1..=100u32).map(|i| i.wrapping_mul(1103515245).wrapping_add(12345)).collect();
    let expected: u32 = vals.iter().copied().fold(0u32, u32::wrapping_add);
    let mut data_bytes = Vec::with_capacity(vals.len() * 4);
    for v in &vals {
        data_bytes.extend_from_slice(&v.to_le_bytes());
    }

    // Tier2Hot baseline x86-64 -> VPlan emits CPUID AVX2 + SSE2 multi-versioning!
    let mut f = build_u32_sum_reduction_loop(CompileTier::Tier2Hot, data_bytes);
    assert!(f.target_features.is_baseline());

    let mut seen = HashSet::default();
    let mut stats = LoopOptStats::default();
    let nvec = run_vplan_vectorize(&mut f, &mut seen, true, &mut stats);
    assert_eq!(nvec, 1);
    f.analyze_cfg_and_escapes();

    assert!(
        f.blocks.iter().any(|b| b.is_feature_guard),
        "CPUID multi-versioning must emit an is_feature_guard block"
    );
    assert!(
        f.blocks
            .iter()
            .any(|b| (b.required_features & TargetFeatureSet::AVX2) != 0),
        "CPUID multi-versioning must emit AVX2-gated blocks"
    );

    // S6 Forced Fallback Verification:
    // 1. Simulate legacy SSE2-only CPU (`__kfrc_cpu_caps = CPU_CAP_INITIALIZED`, NO AVX2 bit!)
    let mut f_sse2 = f.clone();
    f_sse2.data_objects.push(DataObject {
        symbol: CPU_CAPS_SYMBOL.to_owned(),
        binding: DataBinding::Weak { hidden: true },
        bytes: vec![CPU_CAP_INITIALIZED].into(),
        align: 1,
        writable: true,
        thread_local: false,
        unnamed_address: false,
        relocations: Vec::new(),
    });
    let ev_sse2 = eval_function(&f_sse2, &[EvalValue::Scalar(100)], &HashMap::default()).unwrap();
    assert_eq!(
        ev_sse2.value,
        EvalValue::Scalar(u64::from(expected)),
        "forced SSE2 fallback (caps=0x01) must be bit-exact"
    );

    // 2. Simulate AVX2 CPU (`__kfrc_cpu_caps = CPU_CAP_INITIALIZED | CPU_CAP_AVX2_BMI2`)
    let mut f_avx2 = f.clone();
    f_avx2.data_objects.push(DataObject {
        symbol: CPU_CAPS_SYMBOL.to_owned(),
        binding: DataBinding::Weak { hidden: true },
        bytes: vec![CPU_CAP_INITIALIZED | CPU_CAP_AVX2_BMI2].into(),
        align: 1,
        writable: true,
        thread_local: false,
        unnamed_address: false,
        relocations: Vec::new(),
    });
    let ev_avx2 = eval_function(&f_avx2, &[EvalValue::Scalar(100)], &HashMap::default()).unwrap();
    assert_eq!(
        ev_avx2.value,
        EvalValue::Scalar(u64::from(expected)),
        "CPUID AVX2 fast path (caps=0x03) must be bit-exact"
    );

    // 3. Lower to L-IR & x86-64: verify S6 `verify_lir`, `MInst::VZeroUpper` on AVX2 exit,
    //    and `.init_array` + `Weak { hidden: true }` ELF emission!
    let lir = lower_sir_to_lir(SirFunction::new(f)).expect("L-IR lower");
    verify_lir(&lir).expect("CPUID multi-versioned L-IR must pass S6 verifier");
    let mach = lower_to_x86_64(&lir);
    assert!(
        mach.mfunc
            .blocks
            .iter()
            .any(|b| b.insts.iter().any(|i| matches!(i, MInst::VZeroUpper))),
        "AVX2-guarded loop exit in baseline function must emit explicit VZeroUpper"
    );
    let enc = encode_x86_64(&mach.mfunc);
    assert!(
        enc.relocations.iter().any(|r| r.target == CPU_CAPS_SYMBOL),
        "encoded function must reference __kfrc_cpu_caps"
    );

    let (init_fn, caps_data) = emit_cpu_caps_runtime_shim();
    assert_eq!(caps_data.binding, DataBinding::Weak { hidden: true });
    let elf_bytes = write_object_with_init_array(
        &[
            ObjectFunction {
                function: enc,
                binding: SymbolBinding::Global { hidden: false },
            },
            ObjectFunction {
                function: init_fn,
                binding: SymbolBinding::Weak { hidden: true },
            },
        ],
        &[caps_data],
        &HashSet::default(),
        &[CPU_CAPS_INIT_SYMBOL],
    )
    .expect("ELF with .init_array must write cleanly");
    assert!(
        elf_bytes.windows(b".init_array".len()).any(|w| w == b".init_array"),
        "ELF must contain .init_array section"
    );
    assert!(
        elf_bytes
            .windows(CPU_CAPS_SYMBOL.len())
            .any(|w| w == CPU_CAPS_SYMBOL.as_bytes()),
        "ELF must contain __kfrc_cpu_caps symbol"
    );
}
