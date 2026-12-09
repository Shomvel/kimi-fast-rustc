mod common;
#[allow(unused_imports)]
use common::*;

#[test]
fn test_hot_loop_quartet_bce_licm_perceus_heap_elision_and_guardless_simd() {
    let (types, u64_ty, bool_ty, unit_ty) = make_u64_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };

    // --- Part A: Loop with dominating `i < len`, semantic `BoundsCheck(i, len)`,
    //     and invariant `Frozen` load + `Unique` store (guardless SIMD eligible!).
    let mut f = Function::new("slice_kernel", abi.clone(), u64_ty, types.clone());
    let p_src = f.alloc_inst(
        InstRec::new(Opcode::Param, AliasDomain::frozen(0), 0, 0, 0),
        u64_ty,
        ValueFact::NonNull,
    );
    let p_dst = f.alloc_inst(
        InstRec::new(Opcode::Param, AliasDomain::unique(0), 1, 0, 0),
        u64_ty,
        ValueFact::NonNull,
    );
    let p_len = f.alloc_inst(
        InstRec::new(Opcode::Param, AliasDomain::NONE, 2, 0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.param_values = vec![p_src, p_dst, p_len];
    f.param_tys = vec![u64_ty, u64_ty, u64_ty];

    let bb0 = f.new_block(); // preheader
    let bb1 = f.new_block(); // loop header(i, acc)
    let bb2 = f.new_block(); // loop body
    let bb3 = f.new_block(); // exit

    let c0_id = f.add_const(ConstData::Scalar(0));
    let c1_id = f.add_const(ConstData::Scalar(1));
    let c0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0), u64_ty, ValueFact::Const(0));
    let c1 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0), u64_ty, ValueFact::Const(1));
    let init_args = f.push_edge_args(&[c0, c0]);
    f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget { block: bb1, args: init_args });

    let bp_i = f.add_block_param(bb1, u64_ty);
    let bp_acc = f.add_block_param(bb1, u64_ty);
    // Invariant Frozen load inside header (should be LICM-hoisted to bb0!).
    let inv_load = f.append_inst(
        bb1,
        InstRec::new(Opcode::Load, AliasDomain::frozen(0), 0, p_src.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let cond = f.append_inst(
        bb1,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), bp_i.0, p_len.0),
        bool_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb1.index()].term = Terminator::Branch {
        cond,
        then_target: JumpTarget { block: bb2, args: RangeU32::EMPTY },
        else_target: JumpTarget { block: bb3, args: RangeU32::EMPTY },
    };

    // bb2: dominated by `bp_i < p_len`! Semantic BoundsCheck(bp_i, p_len) MUST be eliminated!
    f.append_inst(
        bb2,
        InstRec::new(Opcode::BoundsCheck, AliasDomain::NONE, 0, bp_i.0, p_len.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let src_elem_addr = f.append_inst(
        bb2,
        InstRec::new(Opcode::IndexAddr, AliasDomain::frozen(0), 8, p_src.0, bp_i.0),
        u64_ty,
        ValueFact::NonNull,
    );
    let elem = f.append_inst(
        bb2,
        InstRec::new(Opcode::Load, AliasDomain::frozen(0), 0, src_elem_addr.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let val = f.append_inst(
        bb2,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), elem.0, inv_load.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let dst_elem_addr = f.append_inst(
        bb2,
        InstRec::new(Opcode::IndexAddr, AliasDomain::unique(0), 8, p_dst.0, bp_i.0),
        u64_ty,
        ValueFact::NonNull,
    );
    f.append_inst(
        bb2,
        InstRec::new(Opcode::Store, AliasDomain::unique(0), 0, dst_elem_addr.0, val.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let next_acc = f.append_inst(
        bb2,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), bp_acc.0, val.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let next_i = f.append_inst(
        bb2,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), bp_i.0, c1.0),
        u64_ty,
        ValueFact::Unknown,
    );
    let back_args = f.push_edge_args(&[next_i, next_acc]);
    f.blocks[bb2.index()].term = Terminator::Goto(JumpTarget { block: bb1, args: back_args });
    f.blocks[bb3.index()].term = Terminator::Return(Some(bp_acc));

    f.analyze_cfg_and_escapes();
    verify_function(&f).unwrap();

    // Eval unoptimized with real memory slice [10, 20, 30, 40].
    let mut mem_unopt = Memory::new();
    let src_ptr = mem_unopt.alloc(32, 8);
    let dst_ptr = mem_unopt.alloc(32, 8);
    for (i, v) in [10u64, 20, 30, 40].iter().enumerate() {
        mem_unopt.write_u64(src_ptr + (i as u64) * 8, *v).unwrap();
    }
    let out_unopt = eval_function_with_memory(
        &f,
        &[EvalValue::Scalar(src_ptr), EvalValue::Scalar(dst_ptr), EvalValue::Scalar(4)],
        &HashMap::default(),
        &mut mem_unopt,
    )
    .unwrap();
    assert_eq!(out_unopt.stats.bounds_checks_executed, 4);

    // Optimize!
    let (opt_f, stats) = optimize_function(f, &NoCallees, OptConfig::default());
    verify_function(&opt_f).unwrap();
    assert_eq!(stats.tier, Some(FuncTier::HotLoop));
    assert_eq!(stats.loops.bounds_checks_eliminated, 1);
    assert!(stats.loops.licm_hoisted >= 1);
    assert_eq!(
        stats.loops.guardless_vectorizable_loops
            + kfrc_cfg::opt::loops::count_guardless_vectorizable_loops(&opt_f),
        1
    );

    let mut mem_opt = Memory::new();
    let src_ptr2 = mem_opt.alloc(32, 8);
    let dst_ptr2 = mem_opt.alloc(32, 8);
    for (i, v) in [10u64, 20, 30, 40].iter().enumerate() {
        mem_opt.write_u64(src_ptr2 + (i as u64) * 8, *v).unwrap();
    }
    let out_opt = eval_function_with_memory(
        &opt_f,
        &[EvalValue::Scalar(src_ptr2), EvalValue::Scalar(dst_ptr2), EvalValue::Scalar(4)],
        &HashMap::default(),
        &mut mem_opt,
    )
    .unwrap();
    assert_eq!(out_opt.value, out_unopt.value);
    assert_eq!(out_opt.stats.bounds_checks_executed, 0);
    // Hoisted load executes once in preheader instead of 5 times in header!
    assert!(out_opt.stats.loads_executed < out_unopt.stats.loads_executed);

    // --- Part B: Ownership Heap-to-Stack Elision & Perceus In-Place Heap Reuse! ---
    let mut hf = Function::new(
        "heap_and_perceus",
        FunctionAbi { args: vec![PassMode::Direct], ret: PassMode::Direct, c_variadic: false },
        u64_ty,
        types,
    );
    let px = hf.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::Unknown);
    hf.param_values = vec![px];
    hf.param_tys = vec![u64_ty];
    let hb = hf.new_block();
    let c8_id = hf.add_const(ConstData::Scalar(8));
    let c8 = hf.append_inst(hb, InstRec::new(Opcode::Const, AliasDomain::NONE, c8_id.0, 0, 0), u64_ty, ValueFact::Const(8));
    // Allocate temp box -> store x -> free temp box -> allocate same-size box (Perceus reuses!) -> load!
    let p1 = hf.append_inst(hb, InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(10), 0, c8.0, c8.0), u64_ty, ValueFact::NonNull);
    hf.append_inst(hb, InstRec::new(Opcode::Store, AliasDomain::unique(10), 0, p1.0, px.0), unit_ty, ValueFact::Unknown);
    let v1 = hf.append_inst(hb, InstRec::new(Opcode::Load, AliasDomain::unique(10), 0, p1.0, 0), u64_ty, ValueFact::Unknown);
    let (fs1, fl1) = hf.push_extra(&[p1.0, c8.0, c8.0]);
    hf.append_inst(hb, InstRec::new(Opcode::HeapFree, AliasDomain::unique(10), 0, fs1, fl1), unit_ty, ValueFact::Unknown);
    let p2 = hf.append_inst(hb, InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(11), 0, c8.0, c8.0), u64_ty, ValueFact::Unknown);
    hf.append_inst(hb, InstRec::new(Opcode::Store, AliasDomain::unique(11), 0, p2.0, v1.0), unit_ty, ValueFact::Unknown);
    let v2 = hf.append_inst(hb, InstRec::new(Opcode::Load, AliasDomain::unique(11), 0, p2.0, 0), u64_ty, ValueFact::Unknown);
    let (fs2, fl2) = hf.push_extra(&[p2.0, c8.0, c8.0]);
    hf.append_inst(hb, InstRec::new(Opcode::HeapFree, AliasDomain::unique(11), 0, fs2, fl2), unit_ty, ValueFact::Unknown);
    hf.blocks[hb.index()].term = Terminator::Return(Some(v2));

    let unopt_h = eval_function(&hf, &[EvalValue::Scalar(12345)], &HashMap::default()).unwrap();
    assert_eq!(unopt_h.stats.heap_allocs_executed, 2);

    let (opt_h, hstats) = optimize_function(hf, &NoCallees, OptConfig::default());
    // Backend v3 M4 Phase 1 PEA scalarizes both non-escaping allocations directly into SSA
    // registers before Phase 2; fallback Phase 2 Perceus + heap2stack handles remaining cases.
    assert!(
        hstats.pea.scalarized + hstats.pea.stack_promoted >= 2
            || (hstats.loops.perceus_reuses == 1 && hstats.loops.heap_elided_to_stack == 1),
        "expected PEA or Perceus+heap2stack to eliminate both allocations, got pea={:?} loops={:?}",
        hstats.pea,
        hstats.loops
    );
    let opt_eval_h = eval_function(&opt_h, &[EvalValue::Scalar(12345)], &HashMap::default()).unwrap();
    assert_eq!(opt_eval_h.value, EvalValue::Scalar(12345));
    // ZERO heap allocations at runtime!
    assert_eq!(opt_eval_h.stats.heap_allocs_executed, 0);
}


#[test]
fn test_p1_multivariant_niche_enum_codec() {
    // Regression for Codex Review P1 #2:
    // `enum Choice { Data(bool), A, B }` (untagged=0, niche_variants=1..=2, niche_start=2).
    let mut types = RecordedTypes::new();
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let choice_ty = types.intern(
        TypeShape::Adt { name: "Choice".into() },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    types.enums.insert(
        choice_ty,
        EnumLayout {
            tag: Some(FieldLayout { ty: bool_ty, offset: 0 }),
            encoding: TagEncoding::Niche {
                untagged_variant: 0,
                niche_variants: 1..=2,
                niche_start: 2,
            },
        },
    );
    // Variant 1 (`A`) encodes to niche_start = 2; variant 2 (`B`) encodes to niche_start + 1 = 3.
    let tag_a = kfrc_cfg::abi::encode_niche_tag(&types, choice_ty, 1).unwrap();
    let tag_b = kfrc_cfg::abi::encode_niche_tag(&types, choice_ty, 2).unwrap();
    assert_eq!(tag_a, 2);
    assert_eq!(tag_b, 3);
    assert_eq!(kfrc_cfg::abi::decode_niche_variant(&types, choice_ty, 0), Some((0, 0))); // Data(false)
    assert_eq!(kfrc_cfg::abi::decode_niche_variant(&types, choice_ty, 1), Some((0, 0))); // Data(true)
    assert_eq!(kfrc_cfg::abi::decode_niche_variant(&types, choice_ty, 2), Some((1, 1))); // A
    assert_eq!(kfrc_cfg::abi::decode_niche_variant(&types, choice_ty, 3), Some((2, 2))); // B
}


#[test]
fn test_wave3_splat_coalesce_and_simd_wide_copy_dse_vex_evex() {
    let mut types = RecordedTypes::default();
    let u8_ty = types.intern(TypeShape::Int { width: IntegerWidth::W8, signed: false }, Some(SizeAlign { size: 1, align: 1 }));
    let u64_ty = types.intern(TypeShape::Int { width: IntegerWidth::W64, signed: false }, Some(SizeAlign { size: 8, align: 8 }));
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let ptr_u8 = types.intern(TypeShape::RawPointer { mutability: Mutability::Mut, pointee: u8_ty }, Some(SizeAlign { size: 8, align: 8 }));
    let empty = HashMap::default();

    // 1. 16 uniform 1-byte stores (exact `_mm_set1_epi8` pattern after `_mm_set_epi8` inline)
    //    must coalesce into 2x 8-byte broadcast-multiply stores and preserve bit-exact semantics!
    {
        let arr16 = types.intern(TypeShape::Array { element: u8_ty, length: 16 }, Some(SizeAlign { size: 16, align: 16 }));
        let abi = FunctionAbi { args: vec![PassMode::Direct], ret: PassMode::Direct, c_variadic: false };
        let mut f = Function::new("splat16_coalesce", abi, u64_ty, types.clone());
        let p_b = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u8_ty, ValueFact::Unknown);
        f.param_values.push(p_b);
        f.param_tys.push(u8_ty);
        let bb0 = f.new_block();
        let s_tmp = f.add_slot(kfrc_cfg::ir::StackSlotDecl {
            ty: arr16,
            size: 16,
            align: 16,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let a_tmp = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_tmp.0, 0, 0), ptr_u8, ValueFact::NonNull);
        for off in 0..16u32 {
            f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(0), off, a_tmp.0, p_b.0), unit_ty, ValueFact::Unknown);
        }
        let lo = f.append_inst(bb0, InstRec::new(Opcode::Load, AliasDomain::local(0), 0, a_tmp.0, 0), u64_ty, ValueFact::Unknown);
        let hi = f.append_inst(bb0, InstRec::new(Opcode::Load, AliasDomain::local(0), 8, a_tmp.0, 0), u64_ty, ValueFact::Unknown);
        let sum = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), lo.0, hi.0), u64_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(sum));

        let unopt = f.clone();
        let (opt_f, stats) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        assert!(stats.memcpyopt.dead_slot_writes_removed >= 16, "expected 16 byte stores coalesced & eliminated");
        for byte in [0u64, 1, 0x20, 0x7f, 0x80, 0xff] {
            let r_unopt = eval_function(&unopt, &[EvalValue::Scalar(byte)], &empty).unwrap().value.as_u64().unwrap();
            let r_opt = eval_function(&opt_f, &[EvalValue::Scalar(byte)], &empty).unwrap().value.as_u64().unwrap();
            assert_eq!(r_opt, r_unopt, "splat16 mismatch for byte={byte:#x}");
            let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
            assert_eq!(eval_machine(&lowered.mfunc, &[byte]).unwrap().0, r_unopt);
        }
    }

    // 2. 512-bit SSA `VecBinOp` + dead `CopyBytes` chain (exact `crc32fast::reduce512` shape):
    //    `CopyBytes(mid, src, 64)` -> `Load(mid)` -> `VecBinOp(Pclmul00, mid, key)` -> `Store(tmp)`
    //    -> `CopyBytes(dst, tmp, 64)` must forward `mid -> src`, eliminate dead `CopyBytes`,
    //    and encode valid EVEX (`0x62 ...`) + `vzeroupper` (`0xc5 0xf8 0x77`)!
    {
        let vec512_ty = types.intern(
            TypeShape::Simd {
                element: u8_ty,
                lanes: 64,
                nominal: None,
            },
            Some(SizeAlign { size: 64, align: 64 }),
        );
        let abi = FunctionAbi { args: vec![PassMode::Direct; 3], ret: PassMode::Ignore, c_variadic: false };
        let mut f = Function::new("simd_wide_512_dse", abi, unit_ty, types);
        f.target_features.enable("avx512f");
        f.target_features.enable("vpclmulqdq");
        let p_dst = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::unique(0), 0, 0, 0), ptr_u8, ValueFact::NonNull);
        let p_src = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::unique(1), 1, 0, 0), ptr_u8, ValueFact::NonNull);
        let p_key = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::unique(2), 2, 0, 0), ptr_u8, ValueFact::NonNull);
        f.param_values.extend([p_dst, p_src, p_key]);
        f.param_tys.extend([ptr_u8, ptr_u8, ptr_u8]);
        let bb0 = f.new_block();
        let s_mid = f.add_slot(kfrc_cfg::ir::StackSlotDecl {
            ty: vec512_ty,
            size: 64,
            align: 64,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let s_tmp = f.add_slot(kfrc_cfg::ir::StackSlotDecl {
            ty: vec512_ty,
            size: 64,
            align: 64,
            alias: AliasDomain::local(1),
            is_indirect_ret: false,
        });
        let a_mid = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_mid.0, 0, 0), ptr_u8, ValueFact::NonNull);
        let a_tmp = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s_tmp.0, 0, 0), ptr_u8, ValueFact::NonNull);
        let c64_id = f.add_const(ConstData::Scalar(64));
        let c64 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c64_id.0, 0, 0), u64_ty, ValueFact::Const(64));

        let (e1, l1) = f.push_extra(&[a_mid.0, p_src.0, c64.0]);
        f.append_inst(bb0, InstRec::new(Opcode::CopyBytes, AliasDomain::local(0), 1, e1, l1), unit_ty, ValueFact::Unknown);
        let v_mid = f.append_inst(bb0, InstRec::new(Opcode::Load, AliasDomain::local(0), 0, a_mid.0, 0), vec512_ty, ValueFact::Unknown);
        let v_key = f.append_inst(bb0, InstRec::new(Opcode::Load, AliasDomain::unique(2), 0, p_key.0, 0), vec512_ty, ValueFact::Unknown);
        let sw_aux = kfrc_cfg::ir::encode_simd_op(kfrc_body::Simd128Op::from_pclmul_imm(0));
        let v_prod = f.append_inst(bb0, InstRec::new(Opcode::VecBinOp, AliasDomain::NONE, sw_aux, v_mid.0, v_key.0), vec512_ty, ValueFact::Unknown);
        f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(1), 0, a_tmp.0, v_prod.0), unit_ty, ValueFact::Unknown);
        let (e3, l3) = f.push_extra(&[p_dst.0, a_tmp.0, c64.0]);
        f.append_inst(bb0, InstRec::new(Opcode::CopyBytes, AliasDomain::unique(0), 1, e3, l3), unit_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(None);

        let (opt_f, _stats) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let live_copies = opt_f.blocks.iter().flat_map(|b| b.insts.iter()).filter(|&&v| {
            let r = opt_f.inst(v);
            !r.is_dead() && r.op == Opcode::CopyBytes
        }).count();
        assert_eq!(live_copies, 0, "all intermediate 64B copies should be eliminated via SROA / copy forwarding");

        let enc = kfrc_cfg::encode_lowered_function(
            &kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone()))
                .unwrap(),
        );
        // Must contain EVEX prefix `0x62` (VPCLMULQDQ / VMOVDQU64) and `vzeroupper` (`c5 f8 77`)!
        assert!(enc.bytes.contains(&0x62), "expected EVEX 512-bit encoding in machine bytes");
        assert!(enc.bytes.windows(3).any(|w| w == [0xc5, 0xf8, 0x77]), "expected vzeroupper before ret");
    }
}


#[test]
fn test_phase_abcd_rodata_memmove_simd_jumptable_unroll_regalloc() {
    let empty = HashMap::default();

    // 1. Overlapping small `memmove(..., 8)` + `memset(..., 16)` inlining with 3-way soundness!
    {
        let (mut types, u64_ty, _bool_ty, unit_ty) = make_u64_types();
        let ptr_u8 = types.intern(
            TypeShape::RawPointer {
                mutability: kfrc_body::Mutability::Mut,
                pointee: u64_ty,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let arr24 = types.intern(
            TypeShape::Array {
                element: u64_ty,
                length: 3,
            },
            Some(SizeAlign { size: 24, align: 8 }),
        );
        let abi = FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("phase_a_memmove_overlap", abi, u64_ty, types);
        let p_x = f.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        f.param_values.push(p_x);
        f.param_tys.push(u64_ty);
        let bb0 = f.new_block();
        let slot = f.add_slot(StackSlotDecl {
            ty: arr24,
            size: 24,
            align: 8,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let base = f.append_inst(
            bb0,
            InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0),
            ptr_u8,
            ValueFact::NonNull,
        );
        // Zero first 16 bytes via `memset(base, 0, 16)`, store `p_x` at +0, then overlapping
        // `memmove(base + 4, base, 8)` (shifts low 32 bits into +4..+8, high 32 into +8..+12)!
        let c0_id = f.add_const(ConstData::Scalar(0));
        let c8_id = f.add_const(ConstData::Scalar(8));
        let c16_id = f.add_const(ConstData::Scalar(16));
        let c0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0), u64_ty, ValueFact::Const(0));
        let c8 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c8_id.0, 0, 0), u64_ty, ValueFact::Const(8));
        let c16 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c16_id.0, 0, 0), u64_ty, ValueFact::Const(16));
        let call_abi = FunctionAbi {
            args: vec![PassMode::Direct; 3],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let memset_id = f.add_callee(kfrc_cfg::ir::CalleeDecl {
            symbol: "memset".into(),
            abi: call_abi.clone(),
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        });
        let memmove_id = f.add_callee(kfrc_cfg::ir::CalleeDecl {
            symbol: "memmove".into(),
            abi: call_abi,
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        });
        let (e1, l1) = f.push_extra(&[base.0, c0.0, c16.0]);
        f.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::NONE, memset_id.0, e1, l1), u64_ty, ValueFact::Unknown);
        f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(0), 0, base.0, p_x.0), unit_ty, ValueFact::Unknown);
        let dst4 = f.append_inst(bb0, InstRec::new(Opcode::FieldAddr, AliasDomain::local(0), 4, base.0, 0), ptr_u8, ValueFact::NonNull);
        let (e2, l2) = f.push_extra(&[dst4.0, base.0, c8.0]);
        f.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::NONE, memmove_id.0, e2, l2), u64_ty, ValueFact::Unknown);
        let out_v = f.append_inst(bb0, InstRec::new(Opcode::Load, AliasDomain::local(0), 4, base.0, 0), u64_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(out_v));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let remaining_calls = opt_f.blocks.iter().flat_map(|b| b.insts.iter()).filter(|&&v| {
            let r = opt_f.inst(v);
            !r.is_dead() && r.op == Opcode::Call
        }).count();
        assert_eq!(remaining_calls, 0, "small constant memset & memmove must inline with 0 calls");
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        for test_x in [0x0123_4567_89ab_cdef_u64, 0xdead_beef_cafe_babe_u64, 42] {
            let ir_v = eval_function(&opt_f, &[EvalValue::Scalar(test_x)], &empty).unwrap().value.as_u64().unwrap();
            let mc_v = eval_machine(&lowered.mfunc, &[test_x]).unwrap().0;
            assert_eq!(ir_v, test_x);
            assert_eq!(mc_v, test_x);
        }
    }

    // 2. Dense `Switch` inline RIP-relative `JumpTable` (8 cases, 4 distinct targets) + `eval_machine`!
    {
        let (types, u64_ty, _bool_ty, _unit_ty) = make_u64_types();
        let abi = FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("phase_c_dense_jumptable", abi, u64_ty, types);
        let p_k = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::Unknown);
        f.param_values.push(p_k);
        f.param_tys.push(u64_ty);
        let bb0 = f.new_block();
        let mut ret_bbs = Vec::new();
        let ops = [
            (BinaryOp::Add, 10u64),
            (BinaryOp::BitXor, 20u64),
            (BinaryOp::Mul, 3u64),
            (BinaryOp::Sub, 5u64),
            (BinaryOp::Add, 99u64),
        ];
        for (op, val) in ops {
            let b = f.new_block();
            let cid = f.add_const(ConstData::Scalar(u128::from(val)));
            let cv = f.append_inst(b, InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0), u64_ty, ValueFact::Const(val));
            let res = f.append_inst(
                b,
                InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(op), p_k.0, cv.0),
                u64_ty,
                ValueFact::Unknown,
            );
            f.blocks[b.index()].term = Terminator::Return(Some(res));
            ret_bbs.push(b);
        }
        let jt = |b: kfrc_cfg::ir::BlockId| JumpTarget { block: b, args: RangeU32::EMPTY };
        f.blocks[bb0.index()].term = Terminator::Switch {
            discriminant: p_k,
            cases: vec![
                (10, jt(ret_bbs[0])),
                (11, jt(ret_bbs[1])),
                (12, jt(ret_bbs[2])),
                (13, jt(ret_bbs[3])),
                (14, jt(ret_bbs[0])),
                (15, jt(ret_bbs[1])),
                (16, jt(ret_bbs[2])),
                (17, jt(ret_bbs[3])),
            ],
            otherwise: jt(ret_bbs[4]),
        };
        let (opt_f, _) = optimize_function(f.clone(), &NoCallees, OptConfig::default());
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        let has_jt = lowered.mfunc.blocks.iter().any(|b| {
            b.insts.iter().any(|i| matches!(i, kfrc_cfg::codegen::isel::MInst::JumpTable { .. }))
        });
        assert!(has_jt, "dense 8-case 4-target switch must emit MInst::JumpTable");
        let enc = kfrc_cfg::encode_lowered_function(
            &kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone()))
                .unwrap(),
        );
        assert!(enc.bytes.len() > 32, "jump table binary must encode cleanly");
        for k in 8u64..=20 {
            let want = eval_function(&f, &[EvalValue::Scalar(k)], &empty).unwrap().value.as_u64().unwrap();
            let got = eval_machine(&lowered.mfunc, &[k]).unwrap().0;
            assert_eq!(got, want, "JumpTable mismatch at key={k}");
        }
    }

    // 3. `Simd128` `Bitmask8(CmpLtS8(x, Splat8(0)))` -> `Bitmask8(x)` algebraic fold!
    {
        let (mut types, u64_ty, _bool_ty, _unit_ty) = make_u64_types();
        let u8_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W8, signed: false },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        let v16_ty = types.intern(
            TypeShape::Simd { element: u8_ty, lanes: 16, nominal: None },
            Some(SizeAlign { size: 16, align: 16 }),
        );
        let abi = FunctionAbi {
            args: vec![PassMode::Vector { bytes: 16 }],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("phase_b_bitmask_fold", abi, u64_ty, types);
        let p_v = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), v16_ty, ValueFact::Unknown);
        f.param_values.push(p_v);
        f.param_tys.push(v16_ty);
        let bb0 = f.new_block();
        let c0_id = f.add_const(ConstData::Scalar(0));
        let c0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0), u64_ty, ValueFact::Const(0));
        let zvec = f.append_inst(bb0, InstRec::new(Opcode::VecUnary, AliasDomain::NONE, kfrc_body::Simd128Op::Splat8.to_payload(), c0.0, 0), v16_ty, ValueFact::Unknown);
        let cmp = f.append_inst(bb0, InstRec::new(Opcode::VecBinOp, AliasDomain::NONE, kfrc_body::Simd128Op::CmpLtS8.to_payload(), p_v.0, zvec.0), v16_ty, ValueFact::Unknown);
        let mask = f.append_inst(bb0, InstRec::new(Opcode::VecUnary, AliasDomain::NONE, kfrc_body::Simd128Op::Bitmask8.to_payload(), cmp.0, 0), u64_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(mask));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let simd_ops: Vec<kfrc_body::Simd128Op> = opt_f.blocks.iter().flat_map(|b| b.insts.iter()).filter_map(|&v| {
            let r = opt_f.inst(v);
            (!r.is_dead() && matches!(r.op, Opcode::VecUnary | Opcode::VecBinOp | Opcode::VecOp3))
                .then(|| kfrc_cfg::ir::decode_simd_op(r.aux))
        }).collect();
        assert_eq!(simd_ops, vec![kfrc_body::Simd128Op::Bitmask8], "Bitmask8(CmpLtS8(x, 0)) must fold to single Bitmask8(x)");
    }

    // 4. Constant-trip `0..8` loop full unroll -> 0 backedges + exact 3-way eval!
    {
        let (types, u64_ty, bool_ty, _unit_ty) = make_u64_types();
        let abi = FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("phase_d_const_full_unroll", abi, u64_ty, types);
        let p_base = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::Unknown);
        f.param_values.push(p_base);
        f.param_tys.push(u64_ty);
        let bb0 = f.new_block();
        let bb_loop = f.new_block();
        let bb_exit = f.new_block();
        let c0_id = f.add_const(ConstData::Scalar(0));
        let c1_id = f.add_const(ConstData::Scalar(1));
        let c8_id = f.add_const(ConstData::Scalar(8));
        let c0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0), u64_ty, ValueFact::Const(0));
        let c1 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0), u64_ty, ValueFact::Const(1));
        let c8 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c8_id.0, 0, 0), u64_ty, ValueFact::Const(8));
        let init_args = f.push_edge_args(&[c0, p_base]);
        f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget { block: bb_loop, args: init_args });

        let bp_i = f.add_block_param(bb_loop, u64_ty);
        let bp_acc = f.add_block_param(bb_loop, u64_ty);
        let acc1 = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), bp_acc.0, bp_i.0), u64_ty, ValueFact::Unknown);
        let acc2 = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), acc1.0, c1.0), u64_ty, ValueFact::Unknown);
        let i_next = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), bp_i.0, c1.0), u64_ty, ValueFact::Unknown);
        let cond = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), i_next.0, c8.0), bool_ty, ValueFact::Unknown);
        let back_args = f.push_edge_args(&[i_next, acc2]);
        let exit_args = f.push_edge_args(&[acc2]);
        f.blocks[bb_loop.index()].term = Terminator::Branch {
            cond,
            then_target: JumpTarget { block: bb_loop, args: back_args },
            else_target: JumpTarget { block: bb_exit, args: exit_args },
        };
        let bp_out = f.add_block_param(bb_exit, u64_ty);
        f.blocks[bb_exit.index()].term = Terminator::Return(Some(bp_out));

        let (opt_f, stats) = optimize_function(f.clone(), &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        assert!(stats.loops.loops_unrolled >= 1, "constant 0..8 loop must fully unroll");
        assert!(!opt_f.has_loops, "fully unrolled 0..8 loop must have 0 remaining loops");
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        for base in [0u64, 7, 1000] {
            let want = eval_function(&f, &[EvalValue::Scalar(base)], &empty).unwrap().value.as_u64().unwrap();
            let got_ir = eval_function(&opt_f, &[EvalValue::Scalar(base)], &empty).unwrap().value.as_u64().unwrap();
            let got_mc = eval_machine(&lowered.mfunc, &[base]).unwrap().0;
            assert_eq!(got_ir, want);
            assert_eq!(got_mc, want);
        }
    }
}


#[test]
fn test_wave_e_shrd_adc_nonzero_bitop_store_merge_and_guardless_autovec() {
    use kfrc_body::CastKind;
    use kfrc_cfg::ir::encode_cast;
    let empty: HashMap<String, &Function> = HashMap::default();

    // 1. Wave E3: `(lo >> 13) | (hi << 51)` -> single `ShrdImm { imm: 13 }` + exact 3-way eval.
    {
        let (types, u64_ty, _bool_ty, _unit_ty) = make_u64_types();
        let abi = FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("wave_e3_shrd", abi, u64_ty, types);
        let p_lo = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::Unknown);
        let p_hi = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u64_ty, ValueFact::Unknown);
        f.param_values.extend([p_lo, p_hi]);
        f.param_tys.extend([u64_ty, u64_ty]);
        let bb0 = f.new_block();
        let c13_id = f.add_const(ConstData::Scalar(13));
        let c51_id = f.add_const(ConstData::Scalar(51));
        let c13 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c13_id.0, 0, 0), u64_ty, ValueFact::Const(13));
        let c51 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c51_id.0, 0, 0), u64_ty, ValueFact::Const(51));
        let lo_s = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Shr), p_lo.0, c13.0), u64_ty, ValueFact::Unknown);
        let hi_s = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Shl), p_hi.0, c51.0), u64_ty, ValueFact::Unknown);
        let comb = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitOr), lo_s.0, hi_s.0), u64_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(comb));

        let (opt_f, _) = optimize_function(f.clone(), &NoCallees, OptConfig::default());
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        let has_shrd = lowered.mfunc.blocks.iter().any(|b| {
            b.insts.iter().any(|i| matches!(i, kfrc_cfg::codegen::isel::MInst::ShrdImm { imm: 13, .. }))
        });
        assert!(has_shrd, "64-bit `(lo >> 13) | (hi << 51)` must lower to MInst::ShrdImm");
        for (lo, hi) in [(0x1234_5678_9abc_def0u64, 0xfedc_ba98_7654_3210u64), (u64::MAX, 1)] {
            let want = (lo >> 13) | (hi << 51);
            let got_mc = eval_machine(&lowered.mfunc, &[lo, hi]).unwrap().0;
            assert_eq!(got_mc, want);
        }
    }

    // 2. Wave E3: `u128 + u128` -> `AddCarry(None) + AdcRR` (2 hardware instructions) + carry correctness.
    {
        let (mut types, u64_ty, _bool_ty, _unit_ty) = make_u64_types();
        let u128_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W128, signed: false },
            Some(SizeAlign { size: 16, align: 16 }),
        );
        let abi = FunctionAbi {
            args: vec![PassMode::Pair, PassMode::Pair],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("wave_e3_add128_adc", abi, u64_ty, types);
        let p_a = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u128_ty, ValueFact::Unknown);
        let p_b = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u128_ty, ValueFact::Unknown);
        f.param_values.extend([p_a, p_b]);
        f.param_tys.extend([u128_ty, u128_ty]);
        let bb0 = f.new_block();
        let sum = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), p_a.0, p_b.0), u128_ty, ValueFact::Unknown);
        let hi = f.append_inst(bb0, InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, sum.0, 0), u64_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(hi));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        let has_adc = lowered.mfunc.blocks.iter().any(|b| {
            b.insts.iter().any(|i| matches!(i, kfrc_cfg::codegen::isel::MInst::AdcRR { .. }))
        });
        assert!(has_adc, "u128 + u128 must fuse into AddCarry + AdcRR");
        // Carry case: (u64::MAX, 10) + (1, 20) => hi = 31
        assert_eq!(eval_machine(&lowered.mfunc, &[u64::MAX, 10, 1, 20]).unwrap().0, 31);
        // No-carry case: (5, 10) + (6, 20) => hi = 30
        assert_eq!(eval_machine(&lowered.mfunc, &[5, 10, 6, 20]).unwrap().0, 30);
    }

    // 3. Wave E4.2: Adjacent constant byte Store-Merging (`4 × 1B -> 1 × 4B`).
    {
        let (mut types, u64_ty, _bool_ty, unit_ty) = make_u64_types();
        let u8_ty = types.intern(TypeShape::Int { width: IntegerWidth::W8, signed: false }, Some(SizeAlign { size: 1, align: 1 }));
        let u32_ty = types.intern(TypeShape::Int { width: IntegerWidth::W32, signed: false }, Some(SizeAlign { size: 4, align: 4 }));
        let ptr_ty = types.intern(TypeShape::RawPointer { mutability: Mutability::Mut, pointee: u8_ty }, Some(SizeAlign { size: 8, align: 8 }));
        let abi = FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("wave_e4_const_store_merge", abi, u64_ty, types);
        let p_dst = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), ptr_ty, ValueFact::NonNull);
        f.param_values.push(p_dst);
        f.param_tys.push(ptr_ty);
        let bb0 = f.new_block();
        let dom = AliasDomain::unique(0);
        for (off, byte) in [(0u32, 0x11u128), (1, 0x22), (2, 0x33), (3, 0x44)] {
            let cid = f.add_const(ConstData::Scalar(byte));
            let cv = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0), u8_ty, ValueFact::Const(byte as u64));
            f.append_inst(bb0, InstRec::new(Opcode::Store, dom, off, p_dst.0, cv.0), unit_ty, ValueFact::Unknown);
        }
        let ld = f.append_inst(bb0, InstRec::new(Opcode::Load, dom, 0, p_dst.0, 0), u32_ty, ValueFact::Unknown);
        let res = f.append_inst(bb0, InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), ld.0, 0), u64_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(res));

        let merged = kfrc_cfg::opt::memcpyopt::run_store_merge(&mut f);
        kfrc_cfg::verify::verify_function_strict(&f).unwrap();
        assert_eq!(merged, 1, "4 adjacent 1-byte constant stores must merge into 1 4-byte store");
        let live_stores = f.blocks[bb0.index()].insts.iter().filter(|&&v| !f.inst(v).is_dead() && f.inst(v).op == Opcode::Store).count();
        assert_eq!(live_stores, 1);
    }

    // 4. Wave E4.1: Guardless SIMD Auto-Vectorization (`u8` byte-sum loop -> `psadbw` + `paddq`) + 3-way eval!
    {
        let (mut types, u64_ty, bool_ty, unit_ty) = make_u64_types();
        let u8_ty = types.intern(TypeShape::Int { width: IntegerWidth::W8, signed: false }, Some(SizeAlign { size: 1, align: 1 }));
        let ptr_ty = types.intern(TypeShape::RawPointer { mutability: Mutability::Mut, pointee: u8_ty }, Some(SizeAlign { size: 8, align: 8 }));
        let arr_ty = types.intern(TypeShape::Array { element: u8_ty, length: 40 }, Some(SizeAlign { size: 40, align: 1 }));
        let abi = FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new("wave_e4_autovec_bytesum", abi, u64_ty, types);
        let p_n = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::UnsignedRange { min: 0, max: 40 });
        f.param_values.push(p_n);
        f.param_tys.push(u64_ty);
        let slot = f.add_slot(StackSlotDecl { ty: arr_ty, size: 40, align: 1, alias: AliasDomain::local(0), is_indirect_ret: false });
        let bb0 = f.new_block();
        let bb_fill = f.new_block();
        let bb_sum_guard = f.new_block();
        let bb_sum = f.new_block();
        let bb_exit = f.new_block();
        let saddr = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0), ptr_ty, ValueFact::NonNull);
        let c0_id = f.add_const(ConstData::Scalar(0));
        let c1_id = f.add_const(ConstData::Scalar(1));
        let c40_id = f.add_const(ConstData::Scalar(40));
        let c0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0), u64_ty, ValueFact::Const(0));
        let c1 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0), u64_ty, ValueFact::Const(1));
        let c40 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c40_id.0, 0, 0), u64_ty, ValueFact::Const(40));
        let f_init = f.push_edge_args(&[c0]);
        f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget { block: bb_fill, args: f_init });

        // Fill `buf[i] = (i + 3) as u8` for `i in 0..40`
        let fi = f.add_block_param(bb_fill, u64_ty);
        let c3_id = f.add_const(ConstData::Scalar(3));
        let c3 = f.append_inst(bb_fill, InstRec::new(Opcode::Const, AliasDomain::NONE, c3_id.0, 0, 0), u64_ty, ValueFact::Const(3));
        let fval64 = f.append_inst(bb_fill, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), fi.0, c3.0), u64_ty, ValueFact::Unknown);
        let fval8 = f.append_inst(bb_fill, InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), fval64.0, 0), u8_ty, ValueFact::Unknown);
        let fptr = f.append_inst(bb_fill, InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, 1, saddr.0, fi.0), ptr_ty, ValueFact::NonNull);
        f.append_inst(bb_fill, InstRec::new(Opcode::Store, AliasDomain::local(0), 0, fptr.0, fval8.0), unit_ty, ValueFact::Unknown);
        let fi_next = f.append_inst(bb_fill, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), fi.0, c1.0), u64_ty, ValueFact::Unknown);
        let fcond = f.append_inst(bb_fill, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), fi_next.0, c40.0), bool_ty, ValueFact::Unknown);
        let fback = f.push_edge_args(&[fi_next]);
        f.blocks[bb_fill.index()].term = Terminator::Branch {
            cond: fcond,
            then_target: JumpTarget { block: bb_fill, args: fback },
            else_target: JumpTarget { block: bb_sum_guard, args: RangeU32::EMPTY },
        };

        // Guard `n > 0` -> `bb_sum(0, 0)` else `bb_exit(0)`
        let nz = f.append_inst(bb_sum_guard, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Gt), p_n.0, c0.0), bool_ty, ValueFact::Unknown);
        let s_init = f.push_edge_args(&[c0, c0]);
        let s_zero = f.push_edge_args(&[c0]);
        f.blocks[bb_sum_guard.index()].term = Terminator::Branch {
            cond: nz,
            then_target: JumpTarget { block: bb_sum, args: s_init },
            else_target: JumpTarget { block: bb_exit, args: s_zero },
        };

        // Counted byte-sum loop `for i in 0..n { acc += buf[i] as u64 }`
        let si = f.add_block_param(bb_sum, u64_ty);
        let sacc = f.add_block_param(bb_sum, u64_ty);
        let sptr = f.append_inst(bb_sum, InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, 1, saddr.0, si.0), ptr_ty, ValueFact::NonNull);
        let sb = f.append_inst(bb_sum, InstRec::new(Opcode::Load, AliasDomain::local(0), 0, sptr.0, 0), u8_ty, ValueFact::Unknown);
        let sb64 = f.append_inst(bb_sum, InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), sb.0, 0), u64_ty, ValueFact::Unknown);
        let sacc_next = f.append_inst(bb_sum, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), sacc.0, sb64.0), u64_ty, ValueFact::Unknown);
        let si_next = f.append_inst(bb_sum, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), si.0, c1.0), u64_ty, ValueFact::Unknown);
        let scond = f.append_inst(bb_sum, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), si_next.0, p_n.0), bool_ty, ValueFact::Unknown);
        let sback = f.push_edge_args(&[si_next, sacc_next]);
        let sexit = f.push_edge_args(&[sacc_next]);
        f.blocks[bb_sum.index()].term = Terminator::Branch {
            cond: scond,
            then_target: JumpTarget { block: bb_sum, args: sback },
            else_target: JumpTarget { block: bb_exit, args: sexit },
        };

        let out_acc = f.add_block_param(bb_exit, u64_ty);
        f.blocks[bb_exit.index()].term = Terminator::Return(Some(out_acc));

        let (opt_f, stats) = optimize_function(f.clone(), &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        assert!(stats.loops.loops_vectorized >= 1, "u8 byte-sum loop must auto-vectorize to SSE2 psadbw");
        let has_psadbw = opt_f.blocks.iter().flat_map(|b| b.insts.iter()).any(|&v| {
            let r = opt_f.inst(v);
            !r.is_dead()
                && r.op == Opcode::VecBinOp
                && kfrc_cfg::ir::decode_simd_op(r.aux) == kfrc_body::Simd128Op::PsadBw
        });
        assert!(has_psadbw, "auto-vectorized byte-sum must emit Simd128Op::PsadBw");
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        for n in [0u64, 1, 7, 15, 16, 17, 31, 32, 35, 40] {
            let want: u64 = (0..n).map(|i| (i + 3) & 0xff).sum();
            let got_ir = eval_function(&opt_f, &[EvalValue::Scalar(n)], &empty).unwrap().value.as_u64().unwrap();
            let got_mc = eval_machine(&lowered.mfunc, &[n]).unwrap().0;
            assert_eq!(got_ir, want, "IR mismatch at n={n}");
            assert_eq!(got_mc, want, "machine mismatch at n={n}");
        }
    }
}


#[test]
fn test_sha_aes_f16c_simd_encodings() {
    use kfrc_body::Simd128Op;
    use kfrc_cfg_x64::encode::encode_x86_64;
    use kfrc_cfg_x64::mir::{MBlock, MFunc, MInst};

    use kfrc_cfg_x64::mir::XmmOperand;
    let simd_op = |op: Simd128Op, dst: u8, rhs: u8| MInst::Simd128Xmm {
        op,
        dst: XmmOperand::phys(dst),
        lhs: XmmOperand::phys(dst),
        rhs: XmmOperand::phys(rhs),
        bitmask_dst: None,
        tmp1: None,
        tmp2: None,
        aux_xmm0: None,
    };
    let mf = MFunc {
        symbol: "sha_aes_f16c_enc".to_owned(),
        blocks: vec![MBlock {
            label: 0,
            insts: vec![
                // sha256msg1 xmm0, xmm1 => 0F 38 CC C1
                simd_op(Simd128Op::Sha256Msg1, 0, 1),
                // sha256msg2 xmm2, xmm3 => 0F 38 CD D3
                simd_op(Simd128Op::Sha256Msg2, 2, 3),
                // sha256rnds2 xmm2, xmm1, xmm0 => 0F 38 CB D1
                simd_op(Simd128Op::Sha256Rnds2, 2, 1),
                // sha1rnds4 xmm0, xmm1, 2 => 0F 3A CC C1 02
                simd_op(Simd128Op::Sha1Rnds4(2), 0, 1),
                // sha1nexte xmm0, xmm1 => 0F 38 C8 C1
                simd_op(Simd128Op::Sha1NextE, 0, 1),
                // aesenc xmm0, xmm1 => 66 0F 38 DC C1
                simd_op(Simd128Op::AesEnc, 0, 1),
                // aeskeygenassist xmm0, xmm0, 0x01 => 66 0F 3A DF C0 01
                simd_op(Simd128Op::AesKeygenAssist(1), 0, 0),
                // vcvtph2ps xmm0, xmm0 => C4 E2 79 13 C0
                simd_op(Simd128Op::VcvtPh2Ps, 0, 0),
                // vcvtps2ph xmm0, xmm0, 0 => C4 E3 79 1D C0 00
                simd_op(Simd128Op::VcvtPs2Ph(0), 0, 0),
                MInst::Ret {
                    ret_regs: Vec::new(),
                    ret_xmms: Vec::new(),
                },
            ],
            is_cold: false,
            loop_depth: 0,
            is_diverging: false,
        }],
        vreg_count: 0,
        vreg_classes: Vec::new(),
        remat_consts: HashMap::default(),
        reg_hints: HashMap::default(),
        entry_bindings: HashMap::default(),
        entry_bindings_xmm: HashMap::default(),
        local_frame_bytes: 0,
        used_callee_saved: Vec::new(),
        total_frame_bytes: 0,
        has_calls: false,
        rbp_as_gpr: false,
        target_features: kfrc_cfg_ir::target_features::TargetFeatureSet::default(),
        func_allows_avx: false,
        ret_is_wide_vec: false,
        max_local_slot_align: 8,
        dynamic_realign_outgoing_bytes: 0,
        calling_conv: kfrc_cfg::ir::CallingConv::SysV,
        is_nounwind: false,
        section_tier: kfrc_body::CodeSectionTier::Normal,
    };
    let enc = encode_x86_64(&mf);
    for (name, needle) in [
        ("sha256msg1", &[0x0F, 0x38, 0xCC, 0xC1][..]),
        ("sha256msg2", &[0x0F, 0x38, 0xCD, 0xD3][..]),
        ("sha256rnds2", &[0x0F, 0x38, 0xCB, 0xD1][..]),
        ("sha1rnds4", &[0x0F, 0x3A, 0xCC, 0xC1, 0x02][..]),
        ("sha1nexte", &[0x0F, 0x38, 0xC8, 0xC1][..]),
        ("aesenc", &[0x66, 0x0F, 0x38, 0xDC, 0xC1][..]),
        ("aeskeygenassist", &[0x66, 0x0F, 0x3A, 0xDF, 0xC0, 0x01][..]),
        ("vcvtph2ps", &[0xC4, 0xE2, 0x79, 0x13, 0xC0][..]),
        ("vcvtps2ph", &[0xC4, 0xE3, 0x79, 0x1D, 0xC0, 0x00][..]),
    ] {
        assert!(
            enc.bytes.windows(needle.len()).any(|w| w == needle),
            "missing exact Intel SDM bytes for {name}: expected {needle:02X?}, got {:02X?}",
            enc.bytes
        );
    }
}


#[test]
fn test_single_variant_128bit_enum_abi_lowering() {
    use kfrc_body::{EnumLayout, TagEncoding};

    // Regression test for `ControlFlow<NeverShortCircuitResidual, __m128i>` (used by
    // `core::array::from_fn` in `sha2`'s hardware SHA-NI `load_block`):
    // A `TagEncoding::Single` 16-byte enum has NO discriminant tag word; lowering
    // `MakeVariant(0, payload_128)` must preserve all 128 bits (`Copy(payload_128)`)
    // instead of prepending a synthetic `tag = 0` word that shifts `lo64` into `hi64`!
    let mut types = RecordedTypes::new();
    let u128_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W128,
            signed: false,
        },
        Some(SizeAlign {
            size: 16,
            align: 16,
        }),
    );
    let enum_ty = types.intern(
        TypeShape::Adt {
            name: "ControlFlow<Never, u128>".into(),
        },
        Some(SizeAlign {
            size: 16,
            align: 16,
        }),
    );
    types.enums.insert(
        enum_ty,
        EnumLayout {
            tag: None,
            encoding: TagEncoding::Single {
                variant: 0,
                discriminant: 0,
            },
        },
    );
    types.record_aggregate(
        enum_ty,
        AggregateLayout {
            fields: vec![],
            variants: vec![vec![FieldLayout {
                ty: u128_ty,
                offset: 0,
            }]],
        },
    );

    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let mut f = Function::new(
        "single_variant_128",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let p_lo = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let p_hi = f.add_param(u64_ty, ValueFact::Unknown, 8);
    let bb0 = f.new_block();
    let p128 = f.append_inst(
        bb0,
        InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, p_lo.0, p_hi.0),
        u128_ty,
        ValueFact::Unknown,
    );
    let (s, l) = f.push_extra(&[p128.0]);
    let wrapped = f.append_inst(
        bb0,
        InstRec::new(Opcode::MakeVariant, AliasDomain::NONE, 0, s, l),
        enum_ty,
        ValueFact::KnownVariant(0),
    );
    let unwrapped = f.append_inst(
        bb0,
        InstRec::new(Opcode::VariantPayload, AliasDomain::NONE, 0, wrapped.0, 0),
        u128_ty,
        ValueFact::Unknown,
    );
    let out_lo = f.append_inst(
        bb0,
        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, unwrapped.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let out_hi = f.append_inst(
        bb0,
        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, unwrapped.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    // Combine lo and hi with an asymmetric mix (`lo ^ (hi.wrapping_mul(3))`) so swapping
    // or zeroing either half immediately fails!
    let c3_id = f.add_const(ConstData::Scalar(3));
    let c3 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c3_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(3),
    );
    let hi_x3 = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Mul),
            out_hi.0,
            c3.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let mixed = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::BitXor),
            out_lo.0,
            hi_x3.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(mixed));

    // Lower directly through `lower_sir_to_lir` without folding so both `MakeVariant`
    // and `VariantPayload` are exercised on a 16-byte `TagEncoding::Single` enum!
    let lir = kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(f))
        .expect("single-variant 16B enum must lower to valid LirFunction");
    kfrc_cfg::verify::verify_lir(&lir).unwrap();
    let lowered = lower_to_x86_64(&lir);
    let lo = 0x6162_6380_0000_0000u64;
    let hi = 0x1122_3344_5566_7788u64;
    let got = eval_machine(&lowered.mfunc, &[lo, hi]).unwrap().0;
    assert_eq!(got, lo ^ hi.wrapping_mul(3), "both lo64 and hi64 must be preserved");
}

