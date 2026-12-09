mod common;
#[allow(unused_imports)]
use common::*;

#[test]
fn test_structured_differential_fuzzer_100_random_programs() {
    // Issue #24 P0.5: Structured CFG-SSA differential fuzzing asserting exact 3-way
    // agreement: `unopt S-IR eval == opt S-IR eval == physical x86-64 machine eval` + ELF emit!
    let mut rng: u64 = 0x5EED_CAFE_BABE_2026;
    let mut next_u64 = || -> u64 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };

    let (types, u64_ty, bool_ty, unit_ty) = make_u64_types();
    let ops = [
        BinaryOp::Add,
        BinaryOp::Sub,
        BinaryOp::Mul,
        BinaryOp::BitXor,
        BinaryOp::BitAnd,
        BinaryOp::BitOr,
    ];

    for seed_idx in 0..100usize {
        let mut f = Function::new(
            format!("fuzz_{seed_idx}"),
            FunctionAbi {
                args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            u64_ty,
            types.clone(),
        );
        let p0 = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::Unknown);
        let p1 = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u64_ty, ValueFact::Unknown);
        let p2 = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 2, 0, 0), u64_ty, ValueFact::Unknown);
        f.param_values = vec![p0, p1, p2];
        f.param_tys = vec![u64_ty, u64_ty, u64_ty];

        let bb0 = f.new_block();
        let bb_then = f.new_block();
        let bb_else = f.new_block();
        let bb_join = f.new_block();

        // Optional local stack slot to exercise alias-domain store/load forwarding.
        let slot = f.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 8,
            align: 8,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let saddr = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0), u64_ty, ValueFact::NonNull);

        let mut pool = vec![p0, p1, p2];
        // Emit 4-10 random arithmetic + constant + local slot ops in bb0.
        let n0 = 4 + (next_u64() as usize % 7);
        for _ in 0..n0 {
            if next_u64() % 4 == 0 {
                let c = next_u64() % 64;
                let cid = f.add_const(ConstData::Scalar(u128::from(c)));
                let v = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0), u64_ty, ValueFact::Const(c));
                pool.push(v);
            } else {
                let op = ops[next_u64() as usize % ops.len()];
                let a = pool[next_u64() as usize % pool.len()];
                let b = pool[next_u64() as usize % pool.len()];
                let v = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(op), a.0, b.0), u64_ty, ValueFact::Unknown);
                pool.push(v);
            }
        }
        let stored = *pool.last().unwrap();
        f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(0), 0, saddr.0, stored.0), unit_ty, ValueFact::Unknown);

        // Diamond branch on random comparison!
        let cmp_a = pool[next_u64() as usize % pool.len()];
        let cmp_b = pool[next_u64() as usize % pool.len()];
        let cond = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), cmp_a.0, cmp_b.0), bool_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Branch {
            cond,
            then_target: JumpTarget { block: bb_then, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_else, args: RangeU32::EMPTY },
        };

        // bb_then: load from slot + random ops -> goto bb_join(res_then)
        let mut tpool = pool.clone();
        let ld = f.append_inst(bb_then, InstRec::new(Opcode::Load, AliasDomain::local(0), 0, saddr.0, 0), u64_ty, ValueFact::Unknown);
        tpool.push(ld);
        for _ in 0..3 {
            let op = ops[next_u64() as usize % ops.len()];
            let a = tpool[next_u64() as usize % tpool.len()];
            let b = tpool[next_u64() as usize % tpool.len()];
            let v = f.append_inst(bb_then, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(op), a.0, b.0), u64_ty, ValueFact::Unknown);
            tpool.push(v);
        }
        let then_res = *tpool.last().unwrap();
        let then_edge = f.push_edge_args(&[then_res]);
        f.blocks[bb_then.index()].term = Terminator::Goto(JumpTarget { block: bb_join, args: then_edge });

        // bb_else: random ops -> goto bb_join(res_else)
        let mut epool = pool.clone();
        for _ in 0..3 {
            let op = ops[next_u64() as usize % ops.len()];
            let a = epool[next_u64() as usize % epool.len()];
            let b = epool[next_u64() as usize % epool.len()];
            let v = f.append_inst(bb_else, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(op), a.0, b.0), u64_ty, ValueFact::Unknown);
            epool.push(v);
        }
        let else_res = *epool.last().unwrap();
        let else_edge = f.push_edge_args(&[else_res]);
        f.blocks[bb_else.index()].term = Terminator::Goto(JumpTarget { block: bb_join, args: else_edge });

        let joined = f.add_block_param(bb_join, u64_ty);
        f.blocks[bb_join.index()].term = Terminator::Return(Some(joined));

        f.analyze_cfg_and_escapes();
        verify_function(&f).unwrap();

        let (mut opt_f, _) = optimize_function(f.clone(), &NoCallees, OptConfig::default());
        verify_function(&opt_f).unwrap();
        let _ = kfrc_cfg::abi::lower_layout(&mut opt_f, &HashMap::default());
        verify_function(&opt_f).unwrap();
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());

        // Verify valid ELF encoding for every single fuzzed program!
        let elf = write_object(&[ObjectFunction {
            function: lowered.encoded.clone(),
            binding: SymbolBinding::Global { hidden: false },
        }])
        .unwrap();
        assert_eq!(&elf[..4], b"\x7fELF");

        // Test 3 input triples on every single generated program: 300 3-way differential checks!
        let empty = HashMap::default();
        for trial in 0..3u64 {
            let a = next_u64() % 1000 + trial;
            let b = next_u64() % 1000 + trial * 3;
            let c = next_u64() % 1000 + trial * 7;
            let r_unopt = eval_function(
                &f,
                &[EvalValue::Scalar(a), EvalValue::Scalar(b), EvalValue::Scalar(c)],
                &empty,
            )
            .unwrap()
            .value
            .as_u64()
            .unwrap();
            let r_opt = eval_function(
                &opt_f,
                &[EvalValue::Scalar(a), EvalValue::Scalar(b), EvalValue::Scalar(c)],
                &empty,
            )
            .unwrap()
            .value
            .as_u64()
            .unwrap();
            let (r_mach, _) = eval_machine(&lowered.mfunc, &[a, b, c]).unwrap();
            assert_eq!(
                r_unopt, r_opt,
                "seed {seed_idx} trial {trial}: unopt != opt"
            );
            assert_eq!(
                r_unopt, r_mach,
                "seed {seed_idx} trial {trial}: unopt != x86 machine"
            );
        }
    }
}


#[test]
fn test_benchmark_cfg_sum_loop() {
    let body = build_sum_loop_body("bench_sum_loop");

    // 1. Correctness check for n = 0, 1, 10, 50, 100.
    let cfg_out = compile_body(&body, OptConfig::default()).unwrap();
    for n in [0u64, 1, 10, 50, 100] {
        let expected = n * n; // sum_{i=0}^{n-1} (2*i + 1) == n^2
        let (cfg_res, _) = eval_machine(&cfg_out.machine.mfunc, &[n]).unwrap();
        assert_eq!(cfg_res, expected);
    }

    // 2. Measure 200 cold compiles.
    const ITERS: usize = 200;
    let t_cfg = Instant::now();
    for _ in 0..ITERS {
        let _ = compile_body(&body, OptConfig::default()).unwrap();
    }
    let cfg_us = t_cfg.elapsed().as_micros() as f64 / ITERS as f64;

    eprintln!(
        "=== Benchmark (`bench_sum_loop`, {ITERS} cold compiles) ===\n\
         kfrc-cfg: {:.1} us/compile | .text = {} B | insts = {}",
        cfg_us,
        cfg_out.machine.encoded.bytes.len(),
        cfg_out.ir.live_inst_count(),
    );

    // Ensure valid non-empty x86-64 code and sensible text size.
    assert!(!cfg_out.machine.encoded.bytes.is_empty());
    assert!(cfg_out.machine.encoded.bytes.len() <= 256);
}


#[test]
fn test_p0_progen_differential_fuzzer_loops_slots_copies_u128_and_machine() {
    use kfrc_body::CastKind;
    use kfrc_cfg::ir::encode_cast;
    use kfrc_cfg::verify::verify_function_strict;

    // Structured random IR generator (`progen`, inspired by `forge-interp/src/progen.rs`):
    // Generates 80 UB-free functions combining loops, switches, stack slots, CopyBytes chains,
    // u8/u32/u64/u128 operations, and checks unopt IR eval == opt IR eval == x86-64 eval_machine!
    let mut types = RecordedTypes::new();
    let u8_ty = types.intern(TypeShape::Int { width: IntegerWidth::W8, signed: false }, Some(SizeAlign { size: 1, align: 1 }));
    let u32_ty = types.intern(TypeShape::Int { width: IntegerWidth::W32, signed: false }, Some(SizeAlign { size: 4, align: 4 }));
    let u64_ty = types.intern(TypeShape::Int { width: IntegerWidth::W64, signed: false }, Some(SizeAlign { size: 8, align: 8 }));
    let u128_ty = types.intern(TypeShape::Int { width: IntegerWidth::W128, signed: false }, Some(SizeAlign { size: 16, align: 16 }));
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let arr16_ty = types.intern(TypeShape::Array { element: u64_ty, length: 2 }, Some(SizeAlign { size: 16, align: 8 }));
    let ptr16_ty = types.intern(TypeShape::PlaceAddress { pointee: arr16_ty }, Some(SizeAlign { size: 8, align: 8 }));

    let empty = HashMap::default();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut next_rng = || -> u64 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        seed ^ (seed >> 33)
    };

    for case_id in 0..80u32 {
        let abi = FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        };
        let mut f = Function::new(format!("progen_{case_id}"), abi, u64_ty, types.clone());
        let p0 = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::Unknown);
        let p1 = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u64_ty, ValueFact::Unknown);
        let p2 = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 2, 0, 0), u64_ty, ValueFact::Unknown);
        f.param_values.extend([p0, p1, p2]);
        f.param_tys.extend([u64_ty, u64_ty, u64_ty]);

        let s0 = f.add_slot(StackSlotDecl { ty: arr16_ty, size: 16, align: 8, alias: AliasDomain::local(0), is_indirect_ret: false });
        let s1 = f.add_slot(StackSlotDecl { ty: arr16_ty, size: 16, align: 8, alias: AliasDomain::local(1), is_indirect_ret: false });
        let s2 = f.add_slot(StackSlotDecl { ty: arr16_ty, size: 16, align: 8, alias: AliasDomain::local(2), is_indirect_ret: false });

        let bb_entry = f.new_block();
        let bb_loop = f.new_block();
        let bb_exit = f.new_block();
        let bb_sw0 = f.new_block();
        let bb_sw1 = f.new_block();
        let bb_join = f.new_block();

        // Entry: initialize slots, do a CopyBytes chain s0 -> s1 -> s2, and cap trip count to 0..16.
        let a0 = f.append_inst(bb_entry, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s0.0, 0, 0), ptr16_ty, ValueFact::NonNull);
        let a1 = f.append_inst(bb_entry, InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s1.0, 0, 0), ptr16_ty, ValueFact::NonNull);
        let a2 = f.append_inst(bb_entry, InstRec::new(Opcode::SlotAddr, AliasDomain::local(2), s2.0, 0, 0), ptr16_ty, ValueFact::NonNull);
        f.append_inst(bb_entry, InstRec::new(Opcode::Store, AliasDomain::local(0), 0, a0.0, p0.0), unit_ty, ValueFact::Unknown);
        f.append_inst(bb_entry, InstRec::new(Opcode::Store, AliasDomain::local(0), 8, a0.0, p1.0), unit_ty, ValueFact::Unknown);
        let c16 = f.add_const(ConstData::Scalar(16));
        let v16 = f.append_inst(bb_entry, InstRec::new(Opcode::Const, AliasDomain::NONE, c16.0, 0, 0), u64_ty, ValueFact::Const(16));
        let (x1, l1) = f.push_extra(&[a1.0, a0.0, v16.0]);
        f.append_inst(bb_entry, InstRec::new(Opcode::CopyBytes, AliasDomain::local(1), 1, x1, l1), unit_ty, ValueFact::Unknown);
        let (x2, l2) = f.push_extra(&[a2.0, a1.0, v16.0]);
        f.append_inst(bb_entry, InstRec::new(Opcode::CopyBytes, AliasDomain::local(2), 1, x2, l2), unit_ty, ValueFact::Unknown);
        let init_lo = f.append_inst(bb_entry, InstRec::new(Opcode::Load, AliasDomain::local(2), 0, a2.0, 0), u64_ty, ValueFact::Unknown);
        let init_hi = f.append_inst(bb_entry, InstRec::new(Opcode::Load, AliasDomain::local(2), 8, a2.0, 0), u64_ty, ValueFact::Unknown);

        let cmask = f.add_const(ConstData::Scalar(15));
        let vmask = f.append_inst(bb_entry, InstRec::new(Opcode::Const, AliasDomain::NONE, cmask.0, 0, 0), u64_ty, ValueFact::Const(15));
        let n_trip = f.append_inst(bb_entry, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitAnd), p2.0, vmask.0), u64_ty, ValueFact::Unknown);
        let c0 = f.add_const(ConstData::Scalar(0));
        let v0 = f.append_inst(bb_entry, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), u64_ty, ValueFact::Const(0));

        let lp_i = f.add_block_param(bb_loop, u64_ty);
        let lp_acc = f.add_block_param(bb_loop, u64_ty);
        let entry_args = f.push_edge_args(&[v0, init_lo]);
        f.blocks[bb_entry.index()].term = Terminator::Goto(JumpTarget { block: bb_loop, args: entry_args });

        // Loop body: mix u8/u32/u64/u128 ops + const div/rem randomly!
        let mut cur = lp_acc;
        let ops_in_loop = 2 + (next_rng() % 4);
        for _ in 0..ops_in_loop {
            match next_rng() % 5 {
                0 => {
                    // u128 widening mul + constant shift (fastrand/hash flavor)
                    let w1 = f.append_inst(bb_loop, InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), cur.0, 0), u128_ty, ValueFact::Unknown);
                    let w2 = f.append_inst(bb_loop, InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), init_hi.0, 0), u128_ty, ValueFact::Unknown);
                    let mp = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Mul), w1.0, w2.0), u128_ty, ValueFact::Unknown);
                    let sh_amt = [1u64, 17, 64, 73][next_rng() as usize % 4];
                    let csh = f.add_const(ConstData::Scalar(u128::from(sh_amt)));
                    let vsh = f.append_inst(bb_loop, InstRec::new(Opcode::Const, AliasDomain::NONE, csh.0, 0, 0), u64_ty, ValueFact::Const(sh_amt));
                    let sh = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Shr), mp.0, vsh.0), u128_ty, ValueFact::Unknown);
                    let trunc = f.append_inst(bb_loop, InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), sh.0, 0), u64_ty, ValueFact::Unknown);
                    cur = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitXor), cur.0, trunc.0), u64_ty, ValueFact::Unknown);
                }
                1 => {
                    // Narrow u8 wrapping arithmetic
                    let b_val = f.append_inst(bb_loop, InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), cur.0, 0), u8_ty, ValueFact::Unknown);
                    let ck = f.add_const(ConstData::Scalar(u128::from((next_rng() & 0xff) | 1)));
                    let vk = f.append_inst(bb_loop, InstRec::new(Opcode::Const, AliasDomain::NONE, ck.0, 0, 0), u8_ty, ValueFact::Unknown);
                    let sum8 = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), b_val.0, vk.0), u8_ty, ValueFact::Unknown);
                    let ext = f.append_inst(bb_loop, InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), sum8.0, 0), u64_ty, ValueFact::Unknown);
                    cur = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), cur.0, ext.0), u64_ty, ValueFact::Unknown);
                }
                2 => {
                    // u32 constant unsigned rem/div (magic multiplier path!)
                    let x32 = f.append_inst(bb_loop, InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), cur.0, 0), u32_ty, ValueFact::Unknown);
                    let d = [3u64, 7, 10, 65521][next_rng() as usize % 4];
                    let cd = f.add_const(ConstData::Scalar(u128::from(d)));
                    let vd = f.append_inst(bb_loop, InstRec::new(Opcode::Const, AliasDomain::NONE, cd.0, 0, 0), u32_ty, ValueFact::Const(d));
                    let op = if next_rng() & 1 == 0 { BinaryOp::Rem } else { BinaryOp::Div };
                    let mut q32_rec = InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(op), x32.0, vd.0);
                    q32_rec.flags |= kfrc_cfg::ir::inst_flags::PINNED;
                    let q32 = f.append_inst(bb_loop, q32_rec, u32_ty, ValueFact::Unknown);
                    let q64 = f.append_inst(bb_loop, InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), q32.0, 0), u64_ty, ValueFact::Unknown);
                    cur = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitXor), cur.0, q64.0), u64_ty, ValueFact::Unknown);
                }
                3 => {
                    // Add/Sub/Xor with loop induction var
                    let bop = [BinaryOp::Add, BinaryOp::Sub, BinaryOp::BitXor][next_rng() as usize % 3];
                    cur = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(bop), cur.0, lp_i.0), u64_ty, ValueFact::Unknown);
                }
                _ => {
                    // Constant u64 div/rem
                    let d = [5u64, 7, 10, 65521][next_rng() as usize % 4];
                    let cd = f.add_const(ConstData::Scalar(u128::from(d)));
                    let vd = f.append_inst(bb_loop, InstRec::new(Opcode::Const, AliasDomain::NONE, cd.0, 0, 0), u64_ty, ValueFact::Const(d));
                    let op = if next_rng() & 1 == 0 { BinaryOp::Rem } else { BinaryOp::Div };
                    let mut q_rec = InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(op), cur.0, vd.0);
                    q_rec.flags |= kfrc_cfg::ir::inst_flags::PINNED;
                    let q = f.append_inst(bb_loop, q_rec, u64_ty, ValueFact::Unknown);
                    cur = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), cur.0, q.0), u64_ty, ValueFact::Unknown);
                }
            }
        }
        let c1 = f.add_const(ConstData::Scalar(1));
        let v1 = f.append_inst(bb_loop, InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0), u64_ty, ValueFact::Const(1));
        let next_i = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), lp_i.0, v1.0), u64_ty, ValueFact::Unknown);
        let cond = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), next_i.0, n_trip.0), bool_ty, ValueFact::Unknown);
        let back_args = f.push_edge_args(&[next_i, cur]);
        let exit_param = f.add_block_param(bb_exit, u64_ty);
        let exit_args = f.push_edge_args(&[cur]);
        f.blocks[bb_loop.index()].term = Terminator::Branch {
            cond,
            then_target: JumpTarget { block: bb_loop, args: back_args },
            else_target: JumpTarget { block: bb_exit, args: exit_args },
        };

        // Switch on (exit_param & 3) with block arguments into join!
        let c3 = f.add_const(ConstData::Scalar(3));
        let v3 = f.append_inst(bb_exit, InstRec::new(Opcode::Const, AliasDomain::NONE, c3.0, 0, 0), u64_ty, ValueFact::Const(3));
        let tag = f.append_inst(bb_exit, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitAnd), exit_param.0, v3.0), u64_ty, ValueFact::Unknown);
        let join_p = f.add_block_param(bb_join, u64_ty);
        let sw0_a = f.push_edge_args(&[exit_param]);
        f.blocks[bb_exit.index()].term = Terminator::Switch {
            discriminant: tag,
            cases: vec![
                (0, JumpTarget { block: bb_sw0, args: RangeU32::EMPTY }),
                (1, JumpTarget { block: bb_sw1, args: RangeU32::EMPTY }),
            ],
            otherwise: JumpTarget { block: bb_join, args: sw0_a },
        };
        let sw0_c = f.add_const(ConstData::Scalar(0x1111));
        let sw0_v = f.append_inst(bb_sw0, InstRec::new(Opcode::Const, AliasDomain::NONE, sw0_c.0, 0, 0), u64_ty, ValueFact::Const(0x1111));
        let sw0_r = f.append_inst(bb_sw0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitXor), exit_param.0, sw0_v.0), u64_ty, ValueFact::Unknown);
        let sw0_j = f.push_edge_args(&[sw0_r]);
        f.blocks[bb_sw0.index()].term = Terminator::Goto(JumpTarget { block: bb_join, args: sw0_j });

        let sw1_c = f.add_const(ConstData::Scalar(0x2222));
        let sw1_v = f.append_inst(bb_sw1, InstRec::new(Opcode::Const, AliasDomain::NONE, sw1_c.0, 0, 0), u64_ty, ValueFact::Const(0x2222));
        let sw1_r = f.append_inst(bb_sw1, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), exit_param.0, sw1_v.0), u64_ty, ValueFact::Unknown);
        let sw1_j = f.push_edge_args(&[sw1_r]);
        f.blocks[bb_sw1.index()].term = Terminator::Goto(JumpTarget { block: bb_join, args: sw1_j });

        f.blocks[bb_join.index()].term = Terminator::Return(Some(join_p));

        let unopt = f.clone();
        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        verify_function_strict(&opt_f).unwrap();
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());

        for &(a, b, c) in &[(0u64, 1u64, 0u64), (42, 0x9e37_79b9, 5), (u64::MAX, 1234567, 11)] {
            let r_unopt = eval_function(&unopt, &[EvalValue::Scalar(a), EvalValue::Scalar(b), EvalValue::Scalar(c)], &empty)
                .unwrap()
                .value
                .as_u64()
                .unwrap();
            let r_opt = eval_function(&opt_f, &[EvalValue::Scalar(a), EvalValue::Scalar(b), EvalValue::Scalar(c)], &empty)
                .unwrap()
                .value
                .as_u64()
                .unwrap();
            let (r_mach, _) = eval_machine(&lowered.mfunc, &[a, b, c]).unwrap();
            assert_eq!(r_opt, r_unopt, "progen_{case_id} opt IR mismatch for ({a},{b},{c})");
            assert_eq!(r_mach, r_unopt, "progen_{case_id} x86-64 machine mismatch for ({a},{b},{c})");
        }
    }
}

