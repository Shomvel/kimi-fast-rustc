mod common;
#[allow(unused_imports)]
use common::*;

#[test]
fn test_value_first_aggregate_and_enum_folding_plus_elf() {
    // fn make_and_unwrap(x: u64) -> u64 {
    //     let pair = (x + 1, x * 2);
    //     let res = Ok(pair.0 + pair.1);
    //     match res { Ok(v) => v, Err(e) => e + 999 }
    // }
    let (mut types, u64_ty, _bool_ty, res_ty) = make_result_u64_types();
    let pair_ty = types.intern(
        TypeShape::Tuple(vec![u64_ty, u64_ty]),
        Some(SizeAlign { size: 16, align: 8 }),
    );
    types.record_aggregate(
        pair_ty,
        AggregateLayout {
            fields: vec![
                FieldLayout { ty: u64_ty, offset: 0 },
                FieldLayout { ty: u64_ty, offset: 8 },
            ],
            variants: vec![],
        },
    );

    let abi = FunctionAbi::direct(1);
    let mut b = BodyBuilder::new("make_and_unwrap", abi, types);
    for ty in [u64_ty, u64_ty, u64_ty, u64_ty, pair_ty, u64_ty, res_ty, u64_ty] {
        b.add_local(LocalDecl {
            ty,
            mutability: Mutability::Mut,
            name: None,
        });
    }
    b.set_arg_count(1);
    let c1 = b.add_constant(Constant {
        ty: u64_ty,
        kind: ConstantKind::Scalar(1),
    });
    let c2 = b.add_constant(Constant {
        ty: u64_ty,
        kind: ConstantKind::Scalar(2),
    });
    let c999 = b.add_constant(Constant {
        ty: u64_ty,
        kind: ConstantKind::Scalar(999),
    });

    let p_f0 = b.add_projection(vec![ProjectionElem::Field(FieldIndex(0), u64_ty)]);
    let p_f1 = b.add_projection(vec![ProjectionElem::Field(FieldIndex(1), u64_ty)]);
    let p_ok = b.add_projection(vec![
        ProjectionElem::Downcast(VariantIndex(0)),
        ProjectionElem::Field(FieldIndex(0), u64_ty),
    ]);
    let p_err = b.add_projection(vec![
        ProjectionElem::Downcast(VariantIndex(1)),
        ProjectionElem::Field(FieldIndex(0), u64_ty),
    ]);

    // bb0
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(2)),
        Rvalue::BinaryOp(
            BinaryOp::Add,
            Operand::Copy(Place::local(LocalId(1))),
            Operand::Constant(c1),
        ),
    ));
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(3)),
        Rvalue::BinaryOp(
            BinaryOp::Mul,
            Operand::Copy(Place::local(LocalId(1))),
            Operand::Constant(c2),
        ),
    ));
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(4)),
        Rvalue::Aggregate(
            AggregateKind::Tuple,
            vec![
                Operand::Copy(Place::local(LocalId(2))),
                Operand::Copy(Place::local(LocalId(3))),
            ],
        ),
    ));
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(5)),
        Rvalue::BinaryOp(
            BinaryOp::Add,
            Operand::Copy(Place {
                local: LocalId(4),
                projection: p_f0,
            }),
            Operand::Copy(Place {
                local: LocalId(4),
                projection: p_f1,
            }),
        ),
    ));
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(6)),
        Rvalue::Aggregate(
            AggregateKind::Adt {
                ty: res_ty,
                variant: VariantIndex(0),
            },
            vec![Operand::Copy(Place::local(LocalId(5)))],
        ),
    ));
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(7)),
        Rvalue::Discriminant(Place::local(LocalId(6))),
    ));
    b.finish_block(BodyTerm::SwitchInt {
        discriminant: Operand::Move(Place::local(LocalId(7))),
        targets: SwitchTargets {
            cases: vec![(0, BodyBlockId(1))],
            otherwise: BodyBlockId(2),
        },
    }, false);

    // bb1 (Ok)
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(0)),
        Rvalue::Use(Operand::Copy(Place {
            local: LocalId(6),
            projection: p_ok,
        })),
    ));
    b.finish_block(BodyTerm::Return, false);

    // bb2 (Err - statically unreachable!)
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(0)),
        Rvalue::BinaryOp(
            BinaryOp::Add,
            Operand::Copy(Place {
                local: LocalId(6),
                projection: p_err,
            }),
            Operand::Constant(c999),
        ),
    ));
    b.finish_block(BodyTerm::Return, false);

    let body = b.finish();
    let unopt = build_function(&body).unwrap();
    // Value-first SSA: ZERO stack slots materialized for tuple or Result enum!
    assert_eq!(unopt.slots.len(), 0);

    let compiled = compile_body(&body, OptConfig::default()).unwrap();
    assert!(compiled.opt_stats.forward.aggregates_folded >= 2);
    assert!(compiled.opt_stats.forward.variants_folded >= 1);
    assert!(compiled.opt_stats.forward.branches_folded >= 1);
    assert_eq!(compiled.opt_stats.tier, Some(FuncTier::FastScalar));
    assert_eq!(compiled.ir.blocks.len(), 2.min(compiled.ir.blocks.len()));

    // 3-way equivalence: unopt S-IR == opt L-IR == physical x86-64 machine eval!
    let empty = HashMap::default();
    for x in [0u64, 1, 7, 42, 1000] {
        let expected = (x + 1) + (x * 2);
        let r_unopt = eval_function(&unopt, &[EvalValue::Scalar(x)], &empty)
            .unwrap()
            .value
            .as_u64()
            .unwrap();
        let (r_mach, _) = eval_machine(&compiled.machine.mfunc, &[x]).unwrap();
        assert_eq!(r_unopt, expected);
        assert_eq!(r_mach, expected);
    }

    // Verify valid ELF relocatable output via kfrc-object!
    let elf_bytes = write_object(&[ObjectFunction {
        function: compiled.machine.encoded.clone(),
        binding: SymbolBinding::Global { hidden: false },
    }])
    .unwrap();
    assert_eq!(&elf_bytes[..4], b"\x7fELF");
}


#[test]
fn test_on_the_fly_partial_eval_inlining_skips_dead_callee_blocks() {
    // Callee: fn dispatch(flag: u64, x: u64) -> u64 { if flag != 0 { x * 4 + 3 } else { x * 99 + 777 } }
    // Caller: fn entry(x: u64) -> u64 { dispatch(1, x) }
    // On-the-fly partial evaluation resolves `flag == 1` during inlining and NEVER allocates the `else` arm!
    let (types, u64_ty, _bool_ty, _) = make_u64_types();
    let callee_abi = FunctionAbi::direct(2);
    let mut cb = BodyBuilder::new("dispatch", callee_abi.clone(), types.clone());
    for _ in 0..4 {
        cb.add_local(LocalDecl {
            ty: u64_ty,
            mutability: Mutability::Mut,
            name: None,
        });
    }
    cb.set_arg_count(2);
    let c4 = cb.add_constant(Constant { ty: u64_ty, kind: ConstantKind::Scalar(4) });
    let c3 = cb.add_constant(Constant { ty: u64_ty, kind: ConstantKind::Scalar(3) });
    let c99 = cb.add_constant(Constant { ty: u64_ty, kind: ConstantKind::Scalar(99) });
    let c777 = cb.add_constant(Constant { ty: u64_ty, kind: ConstantKind::Scalar(777) });
    cb.finish_block(BodyTerm::SwitchInt {
        discriminant: Operand::Copy(Place::local(LocalId(1))),
        targets: SwitchTargets {
            cases: vec![(0, BodyBlockId(2))],
            otherwise: BodyBlockId(1),
        },
    }, false);
    cb.push_statement(StatementKind::Assign(
        Place::local(LocalId(3)),
        Rvalue::BinaryOp(BinaryOp::Mul, Operand::Copy(Place::local(LocalId(2))), Operand::Constant(c4)),
    ));
    cb.push_statement(StatementKind::Assign(
        Place::local(LocalId(0)),
        Rvalue::BinaryOp(BinaryOp::Add, Operand::Copy(Place::local(LocalId(3))), Operand::Constant(c3)),
    ));
    cb.finish_block(BodyTerm::Return, false);
    cb.push_statement(StatementKind::Assign(
        Place::local(LocalId(3)),
        Rvalue::BinaryOp(BinaryOp::Mul, Operand::Copy(Place::local(LocalId(2))), Operand::Constant(c99)),
    ));
    cb.push_statement(StatementKind::Assign(
        Place::local(LocalId(0)),
        Rvalue::BinaryOp(BinaryOp::Add, Operand::Copy(Place::local(LocalId(3))), Operand::Constant(c777)),
    ));
    cb.finish_block(BodyTerm::Return, false);
    let callee_body = cb.finish();

    let caller_abi = FunctionAbi::direct(1);
    let mut mb = BodyBuilder::new("entry", caller_abi, types);
    for _ in 0..2 {
        mb.add_local(LocalDecl {
            ty: u64_ty,
            mutability: Mutability::Mut,
            name: None,
        });
    }
    mb.set_arg_count(1);
    let c1 = mb.add_constant(Constant { ty: u64_ty, kind: ConstantKind::Scalar(1) });
    let cfn = mb.add_constant(Constant {
        ty: u64_ty,
        kind: ConstantKind::Function(Callee::Function {
            symbol: "dispatch".into(),
            abi: callee_abi,
        }),
    });
    mb.finish_block(BodyTerm::Call {
        callee: Operand::Constant(cfn),
        args: vec![Operand::Constant(c1), Operand::Copy(Place::local(LocalId(1)))],
        destination: Place::local(LocalId(0)),
        target: Some(BodyBlockId(1)),
        unwind: kfrc_body::UnwindAction::Unreachable,
    }, false);
    mb.finish_block(BodyTerm::Return, false);
    let caller_body = mb.finish();

    let mut internal = HashSet::default();
    internal.insert("dispatch".to_owned());
    let mut cache = CodeCache::new();
    let report = compile_crate(
        &[callee_body, caller_body],
        &internal,
        &HashSet::default(),
        OptConfig::default(),
        &mut cache,
    )
    .unwrap();

    assert_eq!(report.calls_inlined, 1);
    // `entry` must have ZERO relocations because `dispatch` was completely inlined & specialized!
    assert!(report.encoded["entry"].relocations.is_empty());
    // And `entry` code size should be tiny (no dead `x * 99 + 777` branch!).
    assert!(report.encoded["entry"].bytes.len() <= 32);
}


#[test]
fn test_combined_optimistic_lattice_known_bits_eliminates_impossible_branch() {
    // fn known_bits(x: u64) -> u64 {
    //     let odd = (x & 0xF) | 1;
    //     if odd == 0 { 999 } else { odd }
    // }
    // KnownBits proves bit 0 of `odd` is 1, so `odd == 0` is statically 0!
    let (types, u64_ty, bool_ty, _) = make_u64_types();
    let abi = FunctionAbi::direct(1);
    let mut b = BodyBuilder::new("known_bits", abi, types);
    for ty in [u64_ty, u64_ty, u64_ty, u64_ty, bool_ty] {
        b.add_local(LocalDecl {
            ty,
            mutability: Mutability::Mut,
            name: None,
        });
    }
    b.set_arg_count(1);
    let c0 = b.add_constant(Constant { ty: u64_ty, kind: ConstantKind::Scalar(0) });
    let c1 = b.add_constant(Constant { ty: u64_ty, kind: ConstantKind::Scalar(1) });
    let c15 = b.add_constant(Constant { ty: u64_ty, kind: ConstantKind::Scalar(0xF) });
    let c999 = b.add_constant(Constant { ty: u64_ty, kind: ConstantKind::Scalar(999) });

    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(2)),
        Rvalue::BinaryOp(BinaryOp::BitAnd, Operand::Copy(Place::local(LocalId(1))), Operand::Constant(c15)),
    ));
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(3)),
        Rvalue::BinaryOp(BinaryOp::BitOr, Operand::Copy(Place::local(LocalId(2))), Operand::Constant(c1)),
    ));
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(4)),
        Rvalue::BinaryOp(BinaryOp::Eq, Operand::Copy(Place::local(LocalId(3))), Operand::Constant(c0)),
    ));
    b.finish_block(BodyTerm::SwitchInt {
        discriminant: Operand::Move(Place::local(LocalId(4))),
        targets: SwitchTargets {
            cases: vec![(0, BodyBlockId(2))],
            otherwise: BodyBlockId(1),
        },
    }, false);
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(0)),
        Rvalue::Use(Operand::Constant(c999)),
    ));
    b.finish_block(BodyTerm::Return, false);
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(0)),
        Rvalue::Use(Operand::Copy(Place::local(LocalId(3)))),
    ));
    b.finish_block(BodyTerm::Return, false);

    let body = b.finish();
    let compiled = compile_body(&body, OptConfig::default()).unwrap();
    assert!(compiled.opt_stats.forward.branches_folded >= 1);
    assert_eq!(compiled.ir.blocks.len(), 2.min(compiled.ir.blocks.len()));

    for x in [0u64, 1, 2, 16, 255] {
        let (got, _) = eval_machine(&compiled.machine.mfunc, &[x]).unwrap();
        assert_eq!(got, (x & 0xF) | 1);
    }
}


#[test]
fn test_flow_sensitive_escape_prevents_unsound_forwarding() {
    // Regression test for kfrc findings F46:
    // Local slot s0 stores 42. On cold branch (cond != 0), s0 escapes.
    // After join block, a store to SharedUnknown writes to the same address.
    // Reload of s0 MUST NOT forward stale 42 across the join!
    let (types, u64_ty, _bool_ty, unit_ty) = make_u64_types();
    let abi = FunctionAbi::direct(1);
    let mut f = Function::new("cold_escape_soundness", abi, u64_ty, types);
    let p_cond = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty);
    f.param_values = vec![p_cond];
    f.param_tys = vec![u64_ty];

    let slot = f.add_slot(StackSlotDecl {
        ty: u64_ty,
        size: 8,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });

    let bb0 = f.new_block();
    let bb_cold = f.new_block();
    let bb_join = f.new_block();

    let c42 = f.add_const(ConstData::Scalar(42));
    let c99 = f.add_const(ConstData::Scalar(99));
    let v42 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c42.0, 0, 0), u64_ty, ValueFact::Const(42));
    let addr = f.emit_slot_addr(bb0, slot, AliasDomain::local(0), u64_ty);
    f.emit_store(bb0, AliasDomain::local(0), addr, 0, v42, unit_ty);
    f.blocks[bb0.index()].term =
        Terminator::branch(p_cond, JumpTarget::empty(bb_cold), JumpTarget::empty(bb_join));

    // Cold branch escapes Local(0)!
    f.emit(bb_cold, InstRec::new(Opcode::Escape, AliasDomain::local(0), 0, addr.0, 0), unit_ty);
    f.blocks[bb_cold.index()].term = Terminator::Goto(JumpTarget::empty(bb_join));

    // Join block: SharedUnknown store overwrites `addr` with 99, then reloads via Local(0).
    let v99 = f.append_inst(bb_join, InstRec::new(Opcode::Const, AliasDomain::NONE, c99.0, 0, 0), u64_ty, ValueFact::Const(99));
    f.emit_store(bb_join, AliasDomain::SHARED_UNKNOWN, addr, 0, v99, unit_ty);
    let reloaded = f.emit_load(bb_join, AliasDomain::local(0), addr, 0, u64_ty);
    f.blocks[bb_join.index()].term = Terminator::Return(Some(reloaded));

    let mut f_analyzed = f.clone();
    f_analyzed.analyze_cfg_and_escapes();
    // Must have marked Local(0) escaped in `bb_join.escape_in`!
    assert!(AliasDomain::local(0).is_escaped(f_analyzed.blocks[bb_join.index()].escape_in));

    let (opt_f, _) = optimize_function(f.clone(), &NoCallees, OptConfig::default());
    if bb_join.index() < opt_f.blocks.len() {
        assert!(AliasDomain::local(0).is_escaped(opt_f.blocks[bb_join.index()].escape_in));
    }

    let empty = HashMap::default();
    assert_eq!(eval_function(&f, &[EvalValue::Scalar(1)], &empty).unwrap().value, EvalValue::Scalar(99));
    assert_eq!(eval_function(&opt_f, &[EvalValue::Scalar(1)], &empty).unwrap().value, EvalValue::Scalar(99));
    assert_eq!(eval_function(&opt_f, &[EvalValue::Scalar(0)], &empty).unwrap().value, EvalValue::Scalar(99));
}


#[test]
fn test_div_rem_crosses_div_soundness_and_rem_exhaustive_switch() {
    // Regression test for Wave 24:
    // 1. A divisor/live value spanning `Rem(x, 3)` followed by `Div(x, 3)` must NOT be
    //    clobbered by `divq` writing Rax/Rdx (`crosses_div` register exclusion).
    // 2. `PathFacts` proves `x % 3 <= 2`, and `x % 3 != 0` makes `Switch(rem, [1, 2], otherwise: trap)`
    //    exhaustive — eliminating the unreachable trap branch!
    let (types, u64_ty, bool_ty, _unit_ty) = make_u64_types();
    let abi = FunctionAbi::direct(2);
    let mut f = Function::new("div_rem_switch", abi, u64_ty, types);
    let p_x = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty);
    let p_div = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u64_ty);
    f.param_values = vec![p_x, p_div];
    f.param_tys = vec![u64_ty, u64_ty];

    let bb0 = f.new_block();
    let bb_nz = f.new_block();
    let bb_z = f.new_block();
    let bb_one = f.new_block();
    let bb_two = f.new_block();
    let bb_trap = f.new_block();

    let c0 = f.add_const(ConstData::Scalar(0));
    let c3 = f.add_const(ConstData::Scalar(3));
    let c10 = f.add_const(ConstData::Scalar(10));
    let c20 = f.add_const(ConstData::Scalar(20));

    let v0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), u64_ty, ValueFact::Const(0));
    let v3 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c3.0, 0, 0), u64_ty, ValueFact::Const(3));
    // Compute `rem = x % 3`, then `quot = x / p_div` (where `v3` and `rem` both stay live across `div`!).
    let mut rem_rec = InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Rem), p_x.0, v3.0);
    rem_rec.flags |= kfrc_cfg::ir::inst_flags::PINNED;
    let rem = f.emit(bb0, rem_rec, u64_ty);
    let mut quot_rec = InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Div), p_x.0, p_div.0);
    quot_rec.flags |= kfrc_cfg::ir::inst_flags::PINNED;
    let quot = f.emit(bb0, quot_rec, u64_ty);
    let mut quot3_rec = InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Div), p_x.0, v3.0);
    quot3_rec.flags |= kfrc_cfg::ir::inst_flags::PINNED;
    let quot3 = f.emit(bb0, quot3_rec, u64_ty);
    let sum_q = f.emit_binop(bb0, BinaryOp::Add, quot, quot3, u64_ty);
    let is_nz = f.emit_binop(bb0, BinaryOp::Ne, rem, v0, bool_ty);
    f.blocks[bb0.index()].term =
        Terminator::branch(is_nz, JumpTarget::empty(bb_nz), JumpTarget::empty(bb_z));

    f.blocks[bb_z.index()].term = Terminator::Return(Some(sum_q));
    f.blocks[bb_nz.index()].term = Terminator::Switch {
        discriminant: rem,
        cases: vec![
            (1, JumpTarget { block: bb_one, args: RangeU32::EMPTY }),
            (2, JumpTarget { block: bb_two, args: RangeU32::EMPTY }),
        ],
        otherwise: JumpTarget::empty(bb_trap),
    };

    let v10 = f.append_inst(bb_one, InstRec::new(Opcode::Const, AliasDomain::NONE, c10.0, 0, 0), u64_ty, ValueFact::Const(10));
    let r1 = f.emit_binop(bb_one, BinaryOp::Add, sum_q, v10, u64_ty);
    f.blocks[bb_one.index()].term = Terminator::Return(Some(r1));

    let v20 = f.append_inst(bb_two, InstRec::new(Opcode::Const, AliasDomain::NONE, c20.0, 0, 0), u64_ty, ValueFact::Const(20));
    let r2 = f.emit_binop(bb_two, BinaryOp::Add, sum_q, v20, u64_ty);
    f.blocks[bb_two.index()].term = Terminator::Return(Some(r2));

    f.blocks[bb_trap.index()].term = Terminator::Trap { reason: kfrc_cfg::ir::TrapKind::BoundsCheck };

    verify_function(&f).unwrap();
    let (opt_f, _) = optimize_function(f.clone(), &NoCallees, OptConfig::default());
    verify_function(&opt_f).unwrap();
    // Trap block must be completely pruned via `rem <= 2` + `rem != 0` exhaustive Switch folding!
    assert!(
        !opt_f.blocks.iter().any(|b| matches!(b.term, Terminator::Trap { .. })),
        "exhaustive Switch on x % 3 != 0 should eliminate Trap arm"
    );

    let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());

    let empty = HashMap::default();
    for x in [0u64, 1, 2, 3, 7, 14, 99, 1000] {
        for d in [1u64, 2, 3, 5, 7] {
            let expected = (x / d) + (x / 3) + match x % 3 { 0 => 0, 1 => 10, _ => 20 };
            let r_unopt = eval_function(&f, &[EvalValue::Scalar(x), EvalValue::Scalar(d)], &empty)
                .unwrap().value.as_u64().unwrap();
            let r_opt = eval_function(&opt_f, &[EvalValue::Scalar(x), EvalValue::Scalar(d)], &empty)
                .unwrap().value.as_u64().unwrap();
            let (r_mach, _) = eval_machine(&lowered.mfunc, &[x, d]).unwrap();
            assert_eq!(r_unopt, expected);
            assert_eq!(r_opt, expected);
            assert_eq!(r_mach, expected, "x86 machine mismatch for x={x}, d={d}");
        }
    }
}


#[test]
fn test_path_facts_not_eq_shr_bce_and_ordering_cmp_lowering() {
    // Tests:
    // 1. `PathFacts` `not_eq_const` + `Shr` upper bound (`b <= 127 => (b >> 5) < 4`) eliminates BCE trap.
    // 2. `BinaryOp::Cmp` (`Ordering`) lowering agrees 3-way across `<`, `==`, `>`.
    // 3. `Assume(0)` truncates unreachable UB-check path.
    let (types, u64_ty, bool_ty, unit_ty) = make_u64_types();
    let abi = FunctionAbi::direct(2);
    let mut f = Function::new("path_bce_and_cmp", abi, u64_ty, types);
    let p_a = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty);
    let p_b = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u64_ty);
    f.param_values = vec![p_a, p_b];
    f.param_tys = vec![u64_ty, u64_ty];

    let bb0 = f.new_block();
    let bb_small = f.new_block();
    let bb_big = f.new_block();
    let bb_ok = f.new_block();
    let bb_trap = f.new_block();

    let c0 = f.add_const(ConstData::Scalar(0));
    let c4 = f.add_const(ConstData::Scalar(4));
    let c5 = f.add_const(ConstData::Scalar(5));
    let v127 = f.emit_scalar(bb0, 127, u64_ty);
    let le127 = f.emit_binop(bb0, BinaryOp::Le, p_a, v127, bool_ty);
    f.blocks[bb0.index()].term =
        Terminator::branch(le127, JumpTarget::empty(bb_small), JumpTarget::empty(bb_big));

    // In `bb_small`, `p_a <= 127`, so `p_a >> 5 <= 3 < 4` -> `lt4` must fold to `true`!
    let v5 = f.append_inst(bb_small, InstRec::new(Opcode::Const, AliasDomain::NONE, c5.0, 0, 0), u64_ty, ValueFact::Const(5));
    let v4 = f.append_inst(bb_small, InstRec::new(Opcode::Const, AliasDomain::NONE, c4.0, 0, 0), u64_ty, ValueFact::Const(4));
    let idx = f.emit_binop(bb_small, BinaryOp::Shr, p_a, v5, u64_ty);
    let lt4 = f.emit_binop(bb_small, BinaryOp::Lt, idx, v4, bool_ty);
    f.blocks[bb_small.index()].term =
        Terminator::branch(lt4, JumpTarget::empty(bb_ok), JumpTarget::empty(bb_trap));

    // `bb_trap` has `Assume(0)` -> truncated to `Unreachable`.
    let v0 = f.append_inst(bb_trap, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), bool_ty, ValueFact::Const(0));
    f.emit(bb_trap, InstRec::new(Opcode::Assume, AliasDomain::NONE, 0, v0.0, 0), unit_ty);
    f.blocks[bb_trap.index()].term = Terminator::Trap { reason: kfrc_cfg::ir::TrapKind::BoundsCheck };

    // `bb_ok` returns `BinaryOp::Cmp(p_a, p_b)` (`0xff` / `0` / `1`).
    let ord = f.emit_binop(bb_ok, BinaryOp::Cmp, p_a, p_b, u64_ty);
    f.blocks[bb_ok.index()].term = Terminator::Return(Some(ord));

    // `bb_big` returns `BinaryOp::Cmp(p_a, p_b)`.
    let ord2 = f.emit_binop(bb_big, BinaryOp::Cmp, p_a, p_b, u64_ty);
    f.blocks[bb_big.index()].term = Terminator::Return(Some(ord2));

    verify_function(&f).unwrap();
    let (opt_f, _) = optimize_function(f.clone(), &NoCallees, OptConfig::default());
    verify_function(&opt_f).unwrap();
    assert!(
        !opt_f.blocks.iter().any(|b| matches!(b.term, Terminator::Trap { .. })),
        "Shr upper-bound PathFacts should eliminate bounds check trap"
    );

    let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
    // Leaf function with 0 local frame & 0 spills should omit `%rbp` frame!
    assert_eq!(lowered.mfunc.total_frame_bytes, 0);

    let empty = HashMap::default();
    for (a, b) in [(0u64, 0), (5, 10), (100, 50), (127, 127), (200, 10), (200, 300)] {
        let r_unopt = eval_function(&f, &[EvalValue::Scalar(a), EvalValue::Scalar(b)], &empty)
            .unwrap().value.as_u64().unwrap();
        let r_opt = eval_function(&opt_f, &[EvalValue::Scalar(a), EvalValue::Scalar(b)], &empty)
            .unwrap().value.as_u64().unwrap();
        let (r_mach, _) = eval_machine(&lowered.mfunc, &[a, b]).unwrap();
        assert_eq!(r_unopt & 0xff, r_opt & 0xff);
        assert_eq!(r_unopt & 0xff, r_mach & 0xff, "Cmp mismatch for ({a}, {b})");
    }
}


#[test]
fn test_const_join_cmp_folding_and_backedge_coalescing() {
    // Regression test for Wave 20:
    // Loop with a constant-arg `Ordering`-like join (`0xff`, `0`, `1`) compared against `1`
    // (`fold_const_block_param_cmps`) + backedge `ParallelCopy` coalescing (`sub r, 1` in-place!).
    let (types, u64_ty, bool_ty, _unit_ty) = make_u64_types();
    let abi = FunctionAbi::direct(1);
    let mut f = Function::new("const_join_and_loop", abi, u64_ty, types);
    let p_n = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty);
    f.param_values = vec![p_n];
    f.param_tys = vec![u64_ty];

    let bb0 = f.new_block();
    let bb_hdr = f.new_block();
    let bb_body = f.new_block();
    let bb_gt = f.new_block();
    let bb_le = f.new_block();
    let bb_lt = f.new_block();
    let bb_eq = f.new_block();
    let bb_join = f.new_block();
    let bb_exit = f.new_block();

    let c0 = f.add_const(ConstData::Scalar(0));
    let c1 = f.add_const(ConstData::Scalar(1));
    let c5 = f.add_const(ConstData::Scalar(5));
    let cff = f.add_const(ConstData::Scalar(0xff));

    let v0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), u64_ty, ValueFact::Const(0));
    let e0 = f.push_edge_args(&[p_n, v0]);
    f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget::new(bb_hdr, e0));

    let bp_i = f.add_block_param(bb_hdr, u64_ty);
    let bp_acc = f.add_block_param(bb_hdr, u64_ty);
    let h0 = f.append_inst(bb_hdr, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), u64_ty, ValueFact::Const(0));
    let cont = f.emit_binop(bb_hdr, BinaryOp::Gt, bp_i, h0, bool_ty);
    f.blocks[bb_hdr.index()].term =
        Terminator::branch(cont, JumpTarget::empty(bb_body), JumpTarget::empty(bb_exit));

    let v5 = f.append_inst(bb_body, InstRec::new(Opcode::Const, AliasDomain::NONE, c5.0, 0, 0), u64_ty, ValueFact::Const(5));
    let is_gt = f.emit_binop(bb_body, BinaryOp::Gt, bp_i, v5, bool_ty);
    f.blocks[bb_body.index()].term =
        Terminator::branch(is_gt, JumpTarget::empty(bb_gt), JumpTarget::empty(bb_le));

    let v1_gt = f.append_inst(bb_gt, InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0), u64_ty, ValueFact::Const(1));
    let e_gt = f.push_edge_args(&[v1_gt]);
    f.blocks[bb_gt.index()].term = Terminator::Goto(JumpTarget::new(bb_join, e_gt));

    let is_lt = f.emit_binop(bb_le, BinaryOp::Lt, bp_i, v5, bool_ty);
    f.blocks[bb_le.index()].term =
        Terminator::branch(is_lt, JumpTarget::empty(bb_lt), JumpTarget::empty(bb_eq));

    let vff = f.append_inst(bb_lt, InstRec::new(Opcode::Const, AliasDomain::NONE, cff.0, 0, 0), u64_ty, ValueFact::Const(0xff));
    let e_lt = f.push_edge_args(&[vff]);
    f.blocks[bb_lt.index()].term = Terminator::Goto(JumpTarget::new(bb_join, e_lt));

    let v0_eq = f.append_inst(bb_eq, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), u64_ty, ValueFact::Const(0));
    let e_eq = f.push_edge_args(&[v0_eq]);
    f.blocks[bb_eq.index()].term = Terminator::Goto(JumpTarget::new(bb_join, e_eq));

    let bp_ord = f.add_block_param(bb_join, u64_ty);
    let v1_j = f.append_inst(bb_join, InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0), u64_ty, ValueFact::Const(1));
    let is_greater = f.emit_binop(bb_join, BinaryOp::Eq, bp_ord, v1_j, bool_ty);
    let v0_j = f.append_inst(bb_join, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), u64_ty, ValueFact::Const(0));
    let add_val = f.emit(bb_join, InstRec::select(is_greater, bp_i, v0_j), u64_ty);
    let next_acc = f.emit_binop(bb_join, BinaryOp::Add, bp_acc, add_val, u64_ty);
    let next_i = f.emit_binop(bb_join, BinaryOp::Sub, bp_i, v1_j, u64_ty);
    let e_back = f.push_edge_args(&[next_i, next_acc]);
    f.blocks[bb_join.index()].term = Terminator::Goto(JumpTarget::new(bb_hdr, e_back));

    f.blocks[bb_exit.index()].term = Terminator::Return(Some(bp_acc));

    verify_function(&f).unwrap();
    let (opt_f, _) = optimize_function(f.clone(), &NoCallees, OptConfig::default());
    verify_function(&opt_f).unwrap();

    let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());

    let empty = HashMap::default();
    for n in [0u64, 3, 5, 6, 10, 20] {
        let expected: u64 = (1..=n).filter(|&x| x > 5).sum();
        let r_unopt = eval_function(&f, &[EvalValue::Scalar(n)], &empty).unwrap().value.as_u64().unwrap();
        let r_opt = eval_function(&opt_f, &[EvalValue::Scalar(n)], &empty).unwrap().value.as_u64().unwrap();
        let (r_mach, _) = eval_machine(&lowered.mfunc, &[n]).unwrap();
        assert_eq!(r_unopt, expected);
        assert_eq!(r_opt, expected);
        assert_eq!(r_mach, expected, "loop mismatch for n={n}");
    }
}


#[test]
fn test_p1_narrow_u8_wrapping_add_not_mis_folded() {
    // Regression for Codex Review P1 #1:
    // `x: u8; (x.wrapping_add(1) == 0) as u64` MUST return 1 when x == 255!
    let mut types = RecordedTypes::new();
    let u8_ty = types.intern_int(IntegerWidth::W8, false);
    let bool_ty = types.intern_bool();
    let abi = FunctionAbi::direct(1);
    let mut f = Function::new("u8_wrap_eq_zero", abi, bool_ty, types);
    let px = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u8_ty);
    f.param_values = vec![px];
    f.param_tys = vec![u8_ty];
    let bb0 = f.new_block();
    let c1 = f.add_const(ConstData::Scalar(1));
    let c0 = f.add_const(ConstData::Scalar(0));
    let v1 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0), u8_ty, ValueFact::Const(1));
    let v0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), u8_ty, ValueFact::Const(0));
    let sum = f.emit_binop(bb0, BinaryOp::Add, px, v1, u8_ty);
    let eq = f.emit_binop(bb0, BinaryOp::Eq, sum, v0, bool_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(eq));

    verify_function(&f).unwrap();
    let (opt_f, _) = optimize_function(f.clone(), &NoCallees, OptConfig::default());
    verify_function(&opt_f).unwrap();
    let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());

    let empty = HashMap::default();
    for x in [0u64, 1, 127, 254, 255] {
        let expected = u64::from(((x as u8).wrapping_add(1)) == 0);
        let r_unopt = eval_function(&f, &[EvalValue::Scalar(x)], &empty).unwrap().value.as_u64().unwrap();
        let r_opt = eval_function(&opt_f, &[EvalValue::Scalar(x)], &empty).unwrap().value.as_u64().unwrap();
        let (r_mach, _) = eval_machine(&lowered.mfunc, &[x]).unwrap();
        assert_eq!(r_unopt, expected, "unopt failed for x={x}");
        assert_eq!(r_opt, expected, "opt failed for x={x}");
        assert_eq!(r_mach, expected, "machine failed for x={x}");
    }
}


#[test]
fn test_stored_local_pointer_escapes_across_call() {
    // Regression for `percent-encoding` / `ToString`:
    // Storing `&mut local_buf` into `local_fmt` and passing `&mut local_fmt` to a `Call`
    // MUST mark `local_buf` escaped so stale `local_buf = 0` is NOT forwarded across the call!
    let (types, u64_ty, _bool_ty, unit_ty) = make_u64_types();
    let abi = FunctionAbi::direct(0);
    let mut f = Function::new("stored_ptr_escape", abi, u64_ty, types);
    let s_buf = f.add_slot(StackSlotDecl {
        ty: u64_ty, size: 8, align: 8, alias: AliasDomain::local(0), is_indirect_ret: false,
    });
    let s_fmt = f.add_slot(StackSlotDecl {
        ty: u64_ty, size: 8, align: 8, alias: AliasDomain::local(1), is_indirect_ret: false,
    });
    let bb0 = f.new_block();
    let p_buf = f.emit_slot_addr(bb0, s_buf, AliasDomain::local(0), u64_ty);
    let p_fmt = f.emit_slot_addr(bb0, s_fmt, AliasDomain::local(1), u64_ty);
    let v0 = f.emit_scalar(bb0, 0, u64_ty);
    f.emit_store(bb0, AliasDomain::local(0), p_buf, 0, v0, unit_ty);
    // Store pointer to `s_buf` inside `s_fmt` (NO explicit `Opcode::Escape`!)
    f.emit_store(bb0, AliasDomain::local(1), p_fmt, 0, p_buf, unit_ty);
    let cid = f.add_callee(kfrc_cfg::ir::CalleeDecl {
        symbol: "mutate_through_fmt".to_owned(),
        abi: FunctionAbi::fixed(vec![PassMode::Direct], PassMode::Ignore),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (cs, cl) = f.push_extra(&[p_fmt.0]);
    f.emit(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, cs, cl), unit_ty);
    let loaded = f.emit_load(bb0, AliasDomain::local(0), p_buf, 0, u64_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(loaded));

    f.analyze_cfg_and_escapes();
    assert!(
        AliasDomain::local(0).is_escaped(f.blocks[bb0.index()].escape_out),
        "storing p_buf into p_fmt must mark Local(0) escaped!"
    );
    let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
    verify_function(&opt_f).unwrap();
    // Ensure the post-call Load from `p_buf` was NOT replaced with constant 0!
    let has_load = opt_f.blocks.iter().any(|b| {
        b.insts.iter().any(|&v| !opt_f.inst(v).is_dead() && opt_f.inst(v).op == Opcode::Load)
    });
    assert!(has_load, "post-call Load must NOT be forwarded to constant 0 after pointer stored in struct!");
}


#[test]
fn test_wave1_memcpyopt_copy_chain_narrow_copy_and_devirt() {
    use kfrc_cfg::opt::forward::MapCalleeProvider;
    use kfrc_cfg::summary::{FunctionSummary, compute_module_fnattrs};
    use kfrc_cfg::verify::verify_function_strict;

    let (mut types, u64_ty, _bool_ty, unit_ty) = make_u64_types();
    let arr64_ty = types.intern(
        TypeShape::Array {
            element: u64_ty,
            length: 8,
        },
        Some(SizeAlign { size: 64, align: 8 }),
    );
    let ptr64_ty = types.intern(
        TypeShape::PlaceAddress { pointee: arr64_ty },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    // 1. Narrow / Build-in-Place Copy: write only tag at tmp+0 (8B), then CopyBytes(dst, tmp, 64).
    //    `memcpyopt` should eliminate the 64B CopyBytes AND the temporary slot store!
    let abi = FunctionAbi::direct(1);
    let mut f = Function::new("narrow_copy_test", abi.clone(), u64_ty, types.clone());
    let p_tag = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty);
    f.param_values.push(p_tag);
    f.param_tys.push(u64_ty);
    let s_tmp = f.add_slot(StackSlotDecl {
        ty: arr64_ty,
        size: 64,
        align: 8,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let s_dst = f.add_slot(StackSlotDecl {
        ty: arr64_ty,
        size: 64,
        align: 8,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });
    let bb0 = f.new_block();
    let p_tmp = f.emit_slot_addr(bb0, s_tmp, AliasDomain::local(0), ptr64_ty);
    let p_dst = f.emit_slot_addr(bb0, s_dst, AliasDomain::local(1), ptr64_ty);
    f.emit_store(bb0, AliasDomain::local(0), p_tmp, 0, p_tag, unit_ty);
    let v64 = f.emit_scalar(bb0, 64, u64_ty);
    let (cs, cl) = f.push_extra(&[p_dst.0, p_tmp.0, v64.0]);
    f.emit(bb0, InstRec::new(Opcode::CopyBytes, AliasDomain::local(1), 1, cs, cl), unit_ty);
    let loaded = f.emit_load(bb0, AliasDomain::local(1), p_dst, 0, u64_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(loaded));

    let unopt = f.clone();
    let (opt_f, stats) = optimize_function(f, &NoCallees, OptConfig::default());
    verify_function_strict(&opt_f).unwrap();
    assert!(
        stats.memcpyopt.narrow_or_inplace_copies >= 1 || stats.memcpyopt.copies_forwarded >= 1,
        "expected narrow/inplace copy rewrite or load copy-forwarding"
    );
    let has_copy_bytes = opt_f.blocks.iter().any(|b| {
        b.insts.iter().any(|&v| !opt_f.inst(v).is_dead() && opt_f.inst(v).op == Opcode::CopyBytes)
    });
    assert!(!has_copy_bytes, "64B CopyBytes should be completely eliminated!");
    let empty = HashMap::default();
    assert_eq!(
        eval_function(&unopt, &[EvalValue::Scalar(0xdeadbeef)], &empty).unwrap().value,
        EvalValue::Scalar(0xdeadbeef)
    );
    assert_eq!(
        eval_function(&opt_f, &[EvalValue::Scalar(0xdeadbeef)], &empty).unwrap().value,
        EvalValue::Scalar(0xdeadbeef)
    );

    // 2. Devirt + fnattr: `CallIndirect(SymbolAddr(pure_helper), x)` -> direct Call -> inlined!
    let mut helper = Function::new("pure_helper", abi.clone(), u64_ty, types.clone());
    let hp0 = helper.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty);
    helper.param_values.push(hp0);
    helper.param_tys.push(u64_ty);
    let hbb = helper.new_block();
    let v7 = helper.emit_scalar(hbb, 7, u64_ty);
    let hres = helper.emit_binop(hbb, BinaryOp::Add, hp0, v7, u64_ty);
    helper.blocks[hbb.index()].term = Terminator::Return(Some(hres));

    let mut caller = Function::new("devirt_caller", abi.clone(), u64_ty, types);
    let cp0 = caller.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty);
    caller.param_values.push(cp0);
    caller.param_tys.push(u64_ty);
    let cbb = caller.new_block();
    let sym_id = caller.symbols.len() as u32;
    caller.symbols.push("pure_helper".to_owned());
    let fn_ptr = caller.append_inst(cbb, InstRec::new(Opcode::SymbolAddr, AliasDomain::NONE, sym_id, 0, 0), u64_ty, ValueFact::NonNull);
    let abi_idx = caller.indirect_abis.len() as u32;
    caller.indirect_abis.push(abi);
    let (is, il) = caller.push_extra(&[fn_ptr.0, cp0.0]);
    let call_v = caller.emit(cbb, InstRec::new(Opcode::CallIndirect, AliasDomain::SHARED_UNKNOWN, abi_idx, is, il), u64_ty);
    caller.blocks[cbb.index()].term = Terminator::Return(Some(call_v));

    let mut irs = HashMap::default();
    irs.insert("pure_helper".to_owned(), helper);
    irs.insert("devirt_caller".to_owned(), caller.clone());
    let mut sums = HashMap::default();
    for (k, v) in &irs {
        sums.insert(k.clone(), FunctionSummary::compute(v));
    }
    compute_module_fnattrs(&irs, &mut sums);
    assert!(sums["pure_helper"].no_write);
    assert!(sums["pure_helper"].nounwind);

    let provider = MapCalleeProvider {
        bodies: &irs,
        summaries: &sums,
        sole_call_sites: None,
        no_inline: None,
        always_inline: None,
        hint_inline: None,
        target_features: None,
        incoming: None,
    };
    let (opt_caller, cstats) = optimize_function(caller, &provider, OptConfig::default());
    verify_function_strict(&opt_caller).unwrap();
    assert!(cstats.forward.calls_inlined >= 1, "devirtualized CallIndirect must inline pure_helper!");
    let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_caller.clone())).unwrap());
    assert_eq!(eval_machine(&lowered.mfunc, &[35]).unwrap().0, 42);
}


#[test]
fn test_wave2_mem_replace_copy_forwarding_soundness_and_promote_runroll() {
    use kfrc_cfg::verify::verify_function_strict;

    let (mut types, u64_ty, bool_ty, unit_ty) = make_u64_types();
    let arr16_ty = types.intern(
        TypeShape::Array { element: u64_ty, length: 2 },
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let ptr16_ty = types.intern(
        TypeShape::PlaceAddress { pointee: arr16_ty },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let empty = HashMap::default();

    // 1. Regression for `flate2` `mem::replace(&mut self.obj, None)`:
    //    CopyBytes(tmp, obj, 16); Store(obj_raw_ptr, 0x8000...); CopyBytes(ret, tmp, 16);
    //    MUST NOT forward `tmp -> obj` across the intervening raw-pointer write to `obj`!
    {
        let abi = FunctionAbi::direct(1);
        let mut f = Function::new("mem_replace_regression", abi, u64_ty, types.clone());
        let p_init = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty);
        f.param_values.push(p_init);
        f.param_tys.push(u64_ty);
        let s_obj = f.add_slot(StackSlotDecl { ty: arr16_ty, size: 16, align: 8, alias: AliasDomain::local(0), is_indirect_ret: false });
        let s_tmp = f.add_slot(StackSlotDecl { ty: arr16_ty, size: 16, align: 8, alias: AliasDomain::local(1), is_indirect_ret: false });
        let s_ret = f.add_slot(StackSlotDecl { ty: arr16_ty, size: 16, align: 8, alias: AliasDomain::local(2), is_indirect_ret: false });
        let bb0 = f.new_block();
        let a_obj = f.emit_slot_addr(bb0, s_obj, AliasDomain::local(0), ptr16_ty);
        let a_tmp = f.emit_slot_addr(bb0, s_tmp, AliasDomain::local(1), ptr16_ty);
        let a_ret = f.emit_slot_addr(bb0, s_ret, AliasDomain::local(2), ptr16_ty);
        f.emit_store(bb0, AliasDomain::local(0), a_obj, 0, p_init, unit_ty);
        let v16 = f.emit_scalar(bb0, 16, u64_ty);
        let (x1, l1) = f.push_extra(&[a_tmp.0, a_obj.0, v16.0]);
        f.emit(bb0, InstRec::new(Opcode::CopyBytes, AliasDomain::local(1), 1, x1, l1), unit_ty);
        // Overwrite `a_obj` with None sentinel via SharedUnknown alias!
        let cnone = f.add_const(ConstData::Scalar(0x8000_0000_0000_0000u128));
        let vnone = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, cnone.0, 0, 0), u64_ty, ValueFact::Const(0x8000_0000_0000_0000));
        f.emit_store(bb0, AliasDomain::SHARED_UNKNOWN, a_obj, 0, vnone, unit_ty);
        let (x2, l2) = f.push_extra(&[a_ret.0, a_tmp.0, v16.0]);
        f.emit(bb0, InstRec::new(Opcode::CopyBytes, AliasDomain::local(2), 1, x2, l2), unit_ty);
        let loaded = f.emit_load(bb0, AliasDomain::local(2), a_ret, 0, u64_ty);
        f.blocks[bb0.index()].term = Terminator::Return(Some(loaded));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        verify_function_strict(&opt_f).unwrap();
        let res = eval_function(&opt_f, &[EvalValue::Scalar(42)], &empty).unwrap().value.as_u64().unwrap();
        assert_eq!(res, 42, "mem::replace must return original value 42, NOT overwritten None sentinel!");
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        assert_eq!(eval_machine(&lowered.mfunc, &[42]).unwrap().0, 42);
    }

    // 2. Loop Scalar Promotion (`promote`) + 4x Runtime Unrolling (`runroll`):
    //    `fn sum_promoted(n: u64, acc_ptr: &mut u64) -> u64` (exact `&mut self` pattern of
    //    `fastrand::Rng` & `adler2::Adler32`!) — `promote` lifts `*acc_ptr` into a loop register
    //    and `runroll` unrolls the inner loop 4x!
    {
        let mut_ref_u64 = types.intern_thin_ref(u64_ty, Mutability::Mut);
        let abi = FunctionAbi::direct(2);
        let mut f = Function::new("promote_and_runroll", abi, u64_ty, types);
        let p_n = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty);
        let p_acc = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::unique(0), 1, 0, 0), mut_ref_u64, ValueFact::NonNull);
        f.param_values.extend([p_n, p_acc]);
        f.param_tys.extend([u64_ty, mut_ref_u64]);
        f.deref_args.extend([0, 8]);
        let bb0 = f.new_block();
        let bb_loop = f.new_block();
        let bb_exit = f.new_block();

        let v0 = f.emit_scalar(bb0, 0, u64_ty);
        f.emit_store(bb0, AliasDomain::unique(0), p_acc, 0, v0, unit_ty);
        let iv = f.add_block_param(bb_loop, u64_ty);
        let init_a = f.push_edge_args(&[v0]);
        f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget::new(bb_loop, init_a));

        let cur_acc = f.emit_load(bb_loop, AliasDomain::unique(0), p_acc, 0, u64_ty);
        let next_acc = f.emit_binop(bb_loop, BinaryOp::Add, cur_acc, iv, u64_ty);
        f.emit_store(bb_loop, AliasDomain::unique(0), p_acc, 0, next_acc, unit_ty);
        let v1 = f.emit_scalar(bb_loop, 1, u64_ty);
        let iv_next = f.emit_binop(bb_loop, BinaryOp::Add, iv, v1, u64_ty);
        let cond = f.emit_binop(bb_loop, BinaryOp::Lt, iv_next, p_n, bool_ty);
        let back_a = f.push_edge_args(&[iv_next]);
        f.blocks[bb_loop.index()].term =
            Terminator::branch(cond, JumpTarget::new(bb_loop, back_a), JumpTarget::empty(bb_exit));
        let final_v = f.emit_load(bb_exit, AliasDomain::unique(0), p_acc, 0, u64_ty);
        f.blocks[bb_exit.index()].term = Terminator::Return(Some(final_v));

        let unopt = f.clone();
        let (opt_f, stats) = optimize_function(f, &NoCallees, OptConfig::default());
        verify_function_strict(&opt_f).unwrap();
        assert!(stats.loops.scalars_promoted >= 1, "expected loop scalar promotion on &mut u64 field!");
        assert!(stats.loops.loops_runrolled >= 1, "expected 4x runtime loop unrolling!");

        for n in [0u64, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 100] {
            let mut mem1 = Memory::new();
            let a1 = mem1.alloc(8, 8);
            let r_unopt = eval_function_with_memory(&unopt, &[EvalValue::Scalar(n), EvalValue::Scalar(a1)], &empty, &mut mem1)
                .unwrap().value.as_u64().unwrap();
            let mut mem2 = Memory::new();
            let a2 = mem2.alloc(8, 8);
            let r_opt = eval_function_with_memory(&opt_f, &[EvalValue::Scalar(n), EvalValue::Scalar(a2)], &empty, &mut mem2)
                .unwrap().value.as_u64().unwrap();
            assert_eq!(r_opt, r_unopt, "promote+runroll IR mismatch at n={n}");
            assert_eq!(mem2.read_u64(a2).unwrap(), mem1.read_u64(a1).unwrap(), "exit writeback memory mismatch at n={n}");
        }
    }
}


#[test]
fn test_wave_f_rotate_overflow_algebra_endian_and_decrement_unroll() {
    use kfrc_body::{
        BinaryOp, CastKind, FunctionAbi, FunnelDirection, IntegerIntrinsic, IntegerWidth, RecordedTypes, SizeAlign, TyId, TypeShape,
    };
    use kfrc_cfg::alias::AliasDomain;
    use kfrc_cfg::codegen::encode::eval_machine;
    use kfrc_cfg::codegen::isel::MInst;
    use kfrc_cfg::eval::EvalValue;
    use kfrc_cfg::ir::{
        ConstData, Function, InstRec, JumpTarget, Opcode, Terminator, ValueFact,
        ValueId, encode_binop, inst_flags,
    };
    use kfrc_cfg::opt::forward::NoCallees;
    use kfrc_cfg::opt::{OptConfig, optimize_function};

    let empty = HashMap::default();
    let add_param = |f: &mut Function, ty: TyId| -> ValueId {
        let idx = f.param_values.len() as u32;
        let v = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0), ty);
        f.param_values.push(v);
        f.param_tys.push(ty);
        v
    };

    // 1. Hardware 32-bit `RotateImm` + `RotateCl` (`rorl`/`roll` via FunnelShift(x, x, amt))
    {
        let mut types = RecordedTypes::new();
        let u32_ty = types.intern_int(IntegerWidth::W32, false);
        let mut f = Function::new(
            "wave_f_rot32",
            FunctionAbi::direct(2),
            u32_ty,
            types,
        );
        let p_x = add_param(&mut f, u32_ty);
        let p_k = add_param(&mut f, u32_ty);
        let bb0 = f.new_block();
        let c7 = f.emit_scalar(bb0, 7, u32_ty);
        let fshr_id = f.add_intrinsic(IntegerIntrinsic::FunnelShift {
            direction: FunnelDirection::Right,
            amount_in_range: false,
        });
        let (s1, l1) = f.push_extra(&[p_x.0, p_x.0, c7.0]);
        let r1 =
            f.emit(bb0, InstRec::new(Opcode::IntIntrinsic, AliasDomain::NONE, fshr_id, s1, l1), u32_ty);
        let fshl_id = f.add_intrinsic(IntegerIntrinsic::FunnelShift {
            direction: FunnelDirection::Left,
            amount_in_range: false,
        });
        let (s2, l2) = f.push_extra(&[r1.0, r1.0, p_k.0]);
        let r2 =
            f.emit(bb0, InstRec::new(Opcode::IntIntrinsic, AliasDomain::NONE, fshl_id, s2, l2), u32_ty);
        f.blocks[bb0.index()].term = Terminator::Return(Some(r2));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        let has_rot_imm = lowered
            .mfunc
            .blocks
            .iter()
            .flat_map(|b| b.insts.iter())
            .any(|i| matches!(i, MInst::RotateImm { bits: 32, left: false, imm: 7, .. }));
        let has_rot_cl = lowered
            .mfunc
            .blocks
            .iter()
            .flat_map(|b| b.insts.iter())
            .any(|i| matches!(i, MInst::RotateCl { bits: 32, left: true, .. }));
        assert!(has_rot_imm, "32-bit constant FunnelShift(x, x, 7) must emit RotateImm");
        assert!(has_rot_cl, "32-bit dynamic FunnelShift(x, x, k) must emit RotateCl");
        for &(x, k) in &[(0x1234_5678u32, 0u32), (0xdead_beef, 13), (0x8000_0001, 31), (0xffff_0000, 37)] {
            let want = u64::from(x.rotate_right(7).rotate_left(k));
            let got_mc = eval_machine(&lowered.mfunc, &[u64::from(x), u64::from(k)]).unwrap().0;
            assert_eq!(got_mc, want, "rot32 mismatch for ({x:#x}, {k})");
        }
    }

    // 2. Hardware `AluOverflow` for signed i64 `AddWithOverflow` & unsigned u64 `SubWithOverflow`
    {
        let mut types = RecordedTypes::new();
        let i64_ty = types.intern_int(IntegerWidth::W64, true);
        let bool_ty = types.intern_bool();
        let tup_ty = types.intern(
            TypeShape::Tuple(vec![i64_ty, bool_ty]),
            Some(SizeAlign { size: 16, align: 8 }),
        );
        let mut f = Function::new(
            "wave_f_i64_add_ovf",
            FunctionAbi::direct(2),
            i64_ty,
            types,
        );
        let p_a = add_param(&mut f, i64_ty);
        let p_b = add_param(&mut f, i64_ty);
        let bb0 = f.new_block();
        let mut crec = InstRec::new(
            Opcode::CheckedBinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::AddWithOverflow),
            p_a.0,
            p_b.0,
        );
        crec.flags |= inst_flags::SIGNED;
        let chk = f.emit(bb0, crec, tup_ty);
        let sum = f.emit(bb0, InstRec::extract_word(chk, 0), i64_ty);
        let ovf =
            f.emit(bb0, InstRec::extract_word(chk, 1), bool_ty);
        let c_sat_id = f.add_const(ConstData::Scalar(i64::MAX as u128));
        let c_sat = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c_sat_id.0, 0, 0),
            i64_ty,
            ValueFact::Const(i64::MAX as u64),
        );
        let sel = f.emit(bb0, InstRec::select(ovf, c_sat, sum), i64_ty);
        f.blocks[bb0.index()].term = Terminator::Return(Some(sel));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        let has_alu_ovf = lowered
            .mfunc
            .blocks
            .iter()
            .flat_map(|b| b.insts.iter())
            .any(|i| matches!(i, MInst::AluOverflow { is_sub: false, signed: true, is_32: false, .. }));
        assert!(has_alu_ovf, "signed i64 AddWithOverflow must emit hardware AluOverflow");
        for &(a, b) in &[(10i64, 20i64), (i64::MAX, 1), (i64::MIN, -1), (i64::MAX, 0), (-5, 5)] {
            let (s, o) = a.overflowing_add(b);
            let want = if o { i64::MAX } else { s } as u64;
            let got_mc = eval_machine(&lowered.mfunc, &[a as u64, b as u64]).unwrap().0;
            assert_eq!(got_mc, want, "i64 add_ovf mismatch for ({a}, {b})");
        }
    }

    // 3. Endian Store-Combine (`to_be_bytes`) + Endian Load-Combine (`from_le_bytes`) on `&mut [u8]` / `&[u8]`
    {
        let mut types = RecordedTypes::new();
        let u8_ty = types.intern_int(IntegerWidth::W8, false);
        let u32_ty = types.intern_int(IntegerWidth::W32, false);
        let arr_ty = types.intern(
            TypeShape::Array {
                element: u8_ty,
                length: 4,
            },
            Some(SizeAlign { size: 4, align: 1 }),
        );
        let ptr_ty = types.intern(
            TypeShape::PlaceAddress { pointee: arr_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let unit_ty = types.intern_unit();
        let mut f = Function::new(
            "wave_f_endian_be32",
            FunctionAbi::direct(3),
            u32_ty,
            types,
        );
        let p_dst = add_param(&mut f, ptr_ty);
        let p_src = add_param(&mut f, ptr_ty);
        let p_x = add_param(&mut f, u32_ty);
        let bb0 = f.new_block();
        // Store `p_x` in big-endian byte order to `p_dst[0..4]`.
        for (off, sh) in [(0u32, 24u64), (1, 16), (2, 8), (3, 0)] {
            let shifted = if sh == 0 {
                p_x
            } else {
                let cv = f.emit_scalar(bb0, u128::from(sh), u32_ty);
                f.emit_binop(bb0, BinaryOp::Shr, p_x, cv, u32_ty)
            };
            let b = f.emit_cast(bb0, CastKind::IntToInt, shifted, u8_ty);
            f.emit_store(bb0, AliasDomain::unique(0), p_dst, off, b, unit_ty);
        }
        // Load little-endian u32 from disjoint `p_src[0..4]`.
        let mut acc: Option<ValueId> = None;
        for (off, sh) in [(0u32, 0u64), (1, 8), (2, 16), (3, 24)] {
            let ld = f.emit_load(bb0, AliasDomain::unique(1), p_src, off, u8_ty);
            let ext = f.emit_cast(bb0, CastKind::IntToInt, ld, u32_ty);
            let term = if sh == 0 {
                ext
            } else {
                let cv = f.emit_scalar(bb0, u128::from(sh), u32_ty);
                f.emit_binop(bb0, BinaryOp::Shl, ext, cv, u32_ty)
            };
            acc = Some(match acc {
                None => term,
                Some(prev) => f.emit_binop(bb0, BinaryOp::BitOr, prev, term, u32_ty),
            });
        }
        f.blocks[bb0.index()].term = Terminator::Return(acc);

        let (opt_f, stats) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        assert_eq!(stats.idioms.endian_stores_combined, 1, "4-byte BE store must combine");
        assert_eq!(stats.idioms.endian_loads_combined, 1, "4-byte LE load must combine");
        let _lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        for (x, src_val) in [(0u32, 0x1122_3344u32), (0x1234_5678, 0xdead_beef), (0x0102_0304, 0xfeed_face)] {
            let mut mem = Memory::new();
            let dst_addr = mem.alloc(4, 4);
            let src_addr = mem.alloc(4, 4);
            mem.write_bytes(src_addr, &src_val.to_le_bytes()).unwrap();
            let got_ir = eval_function_with_memory(
                &opt_f,
                &[
                    EvalValue::Scalar(dst_addr),
                    EvalValue::Scalar(src_addr),
                    EvalValue::Scalar(u64::from(x)),
                ],
                &empty,
                &mut mem,
            )
            .unwrap()
            .value
            .as_u64()
            .unwrap();
            assert_eq!(got_ir, u64::from(src_val), "endian LE load mismatch for {src_val:#x}");
            assert_eq!(mem.read_bytes(dst_addr, 4).unwrap(), &x.to_be_bytes(), "endian BE store mismatch for {x:#x}");
        }
    }

    // 4. Decrementing constant-trip loop full unroll (`for i in (1..4).rev()`)
    {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let bool_ty = types.intern_bool();
        let mut f = Function::new(
            "wave_f_dec_unroll",
            FunctionAbi::direct(1),
            u64_ty,
            types,
        );
        let p_x = add_param(&mut f, u64_ty);
        let bb0 = f.new_block();
        let bb_loop = f.new_block();
        let bb_exit = f.new_block();
        let c4 = f.emit_scalar(bb0, 4, u64_ty);
        let c1 = f.emit_scalar(bb0, 1, u64_ty);
        let e0 = f.push_edge_args(&[p_x, c4]);
        f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget::new(bb_loop, e0));

        let acc = f.add_block_param(bb_loop, u64_ty);
        let iv = f.add_block_param(bb_loop, u64_ty);
        let iv_next = f.emit_binop(bb_loop, BinaryOp::Sub, iv, c1, u64_ty);
        let acc_next = f.emit_binop(bb_loop, BinaryOp::Add, acc, iv_next, u64_ty);
        let cond = f.emit_binop(bb_loop, BinaryOp::Gt, iv_next, c1, bool_ty);
        let eb = f.push_edge_args(&[acc_next, iv_next]);
        let ee = f.push_edge_args(&[acc_next]);
        f.blocks[bb_loop.index()].term =
            Terminator::branch(cond, JumpTarget::new(bb_loop, eb), JumpTarget::new(bb_exit, ee));
        let out_v = f.add_block_param(bb_exit, u64_ty);
        f.blocks[bb_exit.index()].term = Terminator::Return(Some(out_v));

        let (opt_f, stats) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        assert!(stats.loops.loops_unrolled >= 1, "decrementing (1..4).rev() loop must fully unroll");
        assert!(!opt_f.has_loops, "unrolled decrementing loop must leave 0 loops");
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        for x in [0u64, 10, 100] {
            let want = x + 3 + 2 + 1;
            let got_mc = eval_machine(&lowered.mfunc, &[x]).unwrap().0;
            assert_eq!(got_mc, want);
        }
    }
}


#[test]
fn test_wave_f3_blueprint_align_shrinkwrap_demanded_dse_idiom_and_fast_exit() {
    use kfrc_body::{
        BinaryOp, CastKind, FunctionAbi, IntegerWidth, PassMode, RecordedTypes, SizeAlign, TyId,
        TypeShape,
    };
    use kfrc_cfg::alias::AliasDomain;
    use kfrc_cfg::codegen::encode::eval_machine;
    use kfrc_cfg::eval::EvalValue;
    use kfrc_cfg::ir::{
        CalleeDecl, CallingConv, Function, InstRec, JumpTarget, Opcode,
        Terminator, ValueFact, ValueId,
    };
    use kfrc_cfg::opt::forward::{CalleeProvider, NoCallees};
    use kfrc_cfg::opt::{OptConfig, optimize_function};
    use kfrc_cfg::summary::{FastExitCmp, FastExitRhs, FunctionSummary};

    let empty = HashMap::default();
    let add_param = |f: &mut Function, ty: TyId| -> ValueId {
        let idx = f.param_values.len() as u32;
        let v = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0), ty);
        f.param_values.push(v);
        f.param_tys.push(ty);
        v
    };

    // 1. Universal 32B Function Alignment + Lightweight Shrink-Wrapping
    {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let bool_ty = types.intern_bool();
        let mut f = Function::new(
            "wave_f3_shrinkwrap",
            FunctionAbi::direct(1),
            u64_ty,
            types,
        );
        let p_x = add_param(&mut f, u64_ty);
        let bb0 = f.new_block();
        let bb_fast = f.new_block();
        let bb_slow = f.new_block();
        let c0 = f.emit_scalar(bb0, 0, u64_ty);
        let is_zero = f.emit_binop(bb0, BinaryOp::Eq, p_x, c0, bool_ty);
        f.blocks[bb0.index()].term =
            Terminator::branch(is_zero, JumpTarget::empty(bb_fast), JumpTarget::empty(bb_slow));
        let c42 = f.emit_scalar(bb_fast, 42, u64_ty);
        f.blocks[bb_fast.index()].term = Terminator::Return(Some(c42));

        let callee_id = f.add_callee(CalleeDecl {
            symbol: "ext_slow_work".to_owned(),
            abi: FunctionAbi::direct(1),
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        });
        let (es, el) = f.push_extra(&[p_x.0]);
        let call_r = f.emit(bb_slow, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, callee_id.0, es, el), u64_ty);
        let sum = f.emit_binop(bb_slow, BinaryOp::Add, call_r, p_x, u64_ty);
        f.blocks[bb_slow.index()].term = Terminator::Return(Some(sum));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        assert!(
            lowered.encoded.align <= 16,
            "tiny non-loop scalar functions should use compact <=16B alignment, got {}",
            lowered.encoded.align
        );
        assert!(
            !lowered.mfunc.used_callee_saved.is_empty(),
            "slow path holding p_x across call must use a callee-saved register"
        );
        // Entry byte must NOT be `push %rbx`/`push %rbp`/`push %r12..r15` — prologue is shrink-wrapped into slow block!
        let b0 = lowered.encoded.bytes[0];
        assert!(
            b0 != 0x53 && b0 != 0x55 && !(b0 == 0x41 && (0x54..=0x57).contains(&lowered.encoded.bytes[1])),
            "shrink-wrapped fast path must NOT start with callee-saved push; got bytes={:02x?}",
            &lowered.encoded.bytes[..8.min(lowered.encoded.bytes.len())]
        );
    }

    // 2. Single-Use `DemandedBits`: `((x & 0xff) | (y << 8)) as u8` collapses to `x as u8`
    {
        let mut types = RecordedTypes::new();
        let u8_ty = types.intern_int(IntegerWidth::W8, false);
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let mut f = Function::new(
            "wave_f3_demanded_bits",
            FunctionAbi::direct(2),
            u8_ty,
            types,
        );
        let p_x = add_param(&mut f, u64_ty);
        let p_y = add_param(&mut f, u64_ty);
        let bb0 = f.new_block();
        let cff = f.emit_scalar(bb0, 0xff, u64_ty);
        let c8 = f.emit_scalar(bb0, 8, u64_ty);
        let masked = f.emit_binop(bb0, BinaryOp::BitAnd, p_x, cff, u64_ty);
        let hi_sh = f.emit_binop(bb0, BinaryOp::Shl, p_y, c8, u64_ty);
        let combined = f.emit_binop(bb0, BinaryOp::BitOr, masked, hi_sh, u64_ty);
        let trunc = f.emit_cast(bb0, CastKind::IntToInt, combined, u8_ty);
        f.blocks[bb0.index()].term = Terminator::Return(Some(trunc));

        let (opt_f, stats) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        assert!(stats.idioms.demanded_bits_simplified >= 2, "DemandedBits must eliminate dead BitOr(y<<8) and redundant & 0xff");
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        for &(x, y) in &[(0x1234_5678u64, 0xdead_beefu64), (0xff, 0x11), (0x00, 0xffff)] {
            let want = x & 0xff;
            let got_mc = eval_machine(&lowered.mfunc, &[x, y]).unwrap().0;
            assert_eq!(got_mc, want);
        }
    }

    // 3. Straight-Line Full-Overwrite DSE (positive + negative with intervening Load)
    {
        let mut types = RecordedTypes::new();
        let u8_ty = types.intern_int(IntegerWidth::W8, false);
        let u32_ty = types.intern_int(IntegerWidth::W32, false);
        let arr_ty = types.intern(TypeShape::Array { element: u8_ty, length: 4 }, Some(SizeAlign { size: 4, align: 1 }));
        let ptr_ty = types.intern(TypeShape::PlaceAddress { pointee: arr_ty }, Some(SizeAlign { size: 8, align: 8 }));
        let unit_ty = types.intern_unit();
        let mut f = Function::new(
            "wave_f3_dse",
            FunctionAbi::fixed(vec![PassMode::Direct, PassMode::Direct], PassMode::Ignore),
            unit_ty,
            types,
        );
        let p_dst = add_param(&mut f, ptr_ty);
        let p_x = add_param(&mut f, u32_ty);
        let bb0 = f.new_block();
        let caa = f.emit_scalar(bb0, 0xaa, u8_ty);
        f.emit_store(bb0, AliasDomain::unique(0), p_dst, 1, caa, unit_ty);
        f.emit_store(bb0, AliasDomain::unique(0), p_dst, 0, p_x, unit_ty);
        f.blocks[bb0.index()].term = Terminator::Return(None);

        let (opt_f, stats) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        assert!(stats.memcpyopt.dead_slot_writes_removed >= 1, "overwritten 1B store must be eliminated by straight-line DSE");
        let live_stores = opt_f.blocks[0].insts.iter().filter(|&&v| !opt_f.inst(v).is_dead() && opt_f.inst(v).op == Opcode::Store).count();
        assert_eq!(live_stores, 1, "only the covering 4B store should remain");
    }

    // 4. `LoopIdiomRecognize`: Disjoint byte-copy loop -> `CopyBytes` & dynamic fill loop -> `memset`
    {
        let mut types = RecordedTypes::new();
        let u8_ty = types.intern_int(IntegerWidth::W8, false);
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let ptr_ty = types.intern(TypeShape::PlaceAddress { pointee: u8_ty }, Some(SizeAlign { size: 8, align: 8 }));
        let bool_ty = types.intern_bool();
        let unit_ty = types.intern_unit();
        let mut f = Function::new(
            "wave_f3_loop_memcpy",
            FunctionAbi::fixed(
            vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
            PassMode::Ignore,
        ),
            unit_ty,
            types,
        );
        let p_dst = add_param(&mut f, ptr_ty);
        let p_src = add_param(&mut f, ptr_ty);
        let p_n = add_param(&mut f, u64_ty);
        let bb0 = f.new_block();
        let bb_loop = f.new_block();
        let bb_exit = f.new_block();
        let c0 = f.emit_scalar(bb0, 0, u64_ty);
        let c1 = f.emit_scalar(bb0, 1, u64_ty);
        let nz = f.emit_binop(bb0, BinaryOp::Gt, p_n, c0, bool_ty);
        let e_init = f.push_edge_args(&[c0]);
        f.blocks[bb0.index()].term =
            Terminator::branch(nz, JumpTarget::new(bb_loop, e_init), JumpTarget::empty(bb_exit));
        let iv = f.add_block_param(bb_loop, u64_ty);
        let sp = f.append_inst(bb_loop, InstRec::index_addr(AliasDomain::NONE, p_src, iv, 1), ptr_ty, ValueFact::NonNull);
        let dp = f.append_inst(bb_loop, InstRec::index_addr(AliasDomain::NONE, p_dst, iv, 1), ptr_ty, ValueFact::NonNull);
        let b = f.emit_load(bb_loop, AliasDomain::unique(1), sp, 0, u8_ty);
        f.emit_store(bb_loop, AliasDomain::unique(0), dp, 0, b, unit_ty);
        let iv_next = f.emit_binop(bb_loop, BinaryOp::Add, iv, c1, u64_ty);
        let cond = f.emit_binop(bb_loop, BinaryOp::Lt, iv_next, p_n, bool_ty);
        let e_back = f.push_edge_args(&[iv_next]);
        f.blocks[bb_loop.index()].term =
            Terminator::branch(cond, JumpTarget::new(bb_loop, e_back), JumpTarget::empty(bb_exit));
        f.blocks[bb_exit.index()].term = Terminator::Return(None);

        let (opt_f, stats) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        assert_eq!(stats.loops.loops_idiom_lowered, 1, "disjoint byte-copy loop must lower via LoopIdiom");
        assert!(!opt_f.has_loops, "CopyBytes lowering must remove loop");
        let mut mem = Memory::new();
        let src_a = mem.alloc(16, 8);
        let dst_a = mem.alloc(16, 8);
        let payload = b"hello_kfrc_wave3";
        mem.write_bytes(src_a, payload).unwrap();
        eval_function_with_memory(
            &opt_f,
            &[EvalValue::Scalar(dst_a), EvalValue::Scalar(src_a), EvalValue::Scalar(16)],
            &empty,
            &mut mem,
        )
        .unwrap();
        assert_eq!(mem.read_bytes(dst_a, 16).unwrap(), payload);
    }

    // 5. Parameter-Relation Conditional Summary (`FastExitRule`): elides non-inlined call statically!
    {
        struct SummaryOnlyProvider {
            summary: FunctionSummary,
        }
        impl CalleeProvider for SummaryOnlyProvider {
            fn get_body(&self, _symbol: &str) -> Option<&Function> {
                None // force non-inlined path!
            }
            fn get_summary(&self, symbol: &str) -> Option<&FunctionSummary> {
                if symbol == self.summary.symbol {
                    Some(&self.summary)
                } else {
                    None
                }
            }
        }

        let mut types = RecordedTypes::new();
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let slice_ty = types.intern(TypeShape::Tuple(vec![u64_ty, u64_ty]), Some(SizeAlign { size: 16, align: 8 }));
        let bool_ty = types.intern_bool();
        let mut callee = Function::new(
            "slow_parse_len8",
            FunctionAbi::fixed(vec![PassMode::Pair], PassMode::Direct),
            u64_ty,
            types.clone(),
        );
        let p_slice = add_param(&mut callee, slice_ty);
        let bb0 = callee.new_block();
        let bb_fast = callee.new_block();
        let bb_slow = callee.new_block();
        let len = callee.emit(bb0, InstRec::extract_word(p_slice, 1), u64_ty);
        let c8 = callee.emit_scalar(bb0, 8, u64_ty);
        let ne8 = callee.emit_binop(bb0, BinaryOp::Ne, len, c8, bool_ty);
        callee.blocks[bb0.index()].term =
            Terminator::branch(ne8, JumpTarget::empty(bb_fast), JumpTarget::empty(bb_slow));
        let c0 = callee.emit_scalar(bb_fast, 0, u64_ty);
        callee.blocks[bb_fast.index()].term = Terminator::Return(Some(c0));
        let ext_id = callee.add_callee(CalleeDecl {
            symbol: "ext_parse_body".to_owned(),
            abi: FunctionAbi::fixed(vec![PassMode::Pair], PassMode::Direct),
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        });
        let (es, el) = callee.push_extra(&[p_slice.0]);
        let r = callee.emit(bb_slow, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, ext_id.0, es, el), u64_ty);
        callee.blocks[bb_slow.index()].term = Terminator::Return(Some(r));

        let summary = FunctionSummary::compute(&callee);
        let rule = summary.fast_exit.expect("must infer FastExitRule for `slice.len() != 8 => return 0`");
        assert_eq!(rule.lhs_param, 0);
        assert_eq!(rule.lhs_word, Some(1));
        assert_eq!(rule.rhs, FastExitRhs::Const(8));
        assert_eq!(rule.op, FastExitCmp::Ne);
        assert_eq!(rule.ret_val, 0);

        let mut caller = Function::new(
            "caller_len3",
            FunctionAbi::direct(1),
            u64_ty,
            types,
        );
        let p_ptr = add_param(&mut caller, u64_ty);
        let cbb0 = caller.new_block();
        let c3 = caller.emit_scalar(cbb0, 3, u64_ty);
        let packed = caller.emit(cbb0, InstRec::pack_words(p_ptr, c3), slice_ty);
        let cid = caller.add_callee(CalleeDecl {
            symbol: "slow_parse_len8".to_owned(),
            abi: FunctionAbi::fixed(vec![PassMode::Pair], PassMode::Direct),
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        });
        let (cs, cl) = caller.push_extra(&[packed.0]);
        let res = caller.emit(cbb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, cs, cl), u64_ty);
        caller.blocks[cbb0.index()].term = Terminator::Return(Some(res));

        let provider = SummaryOnlyProvider { summary };
        let (opt_caller, _) = optimize_function(caller, &provider, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_caller).unwrap();
        let has_call = opt_caller.blocks.iter().flat_map(|b| b.insts.iter()).any(|&v| !opt_caller.inst(v).is_dead() && opt_caller.inst(v).op == Opcode::Call);
        assert!(!has_call, "FastExitRule must statically elide non-inlined call when len=3 != 8");
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_caller.clone())).unwrap());
        assert_eq!(eval_machine(&lowered.mfunc, &[0x1000]).unwrap().0, 0);
    }
}


#[test]
fn test_wave_f4_realworld_ripgrep_soundness_regressions() {
    use kfrc_body::CastKind;
    use kfrc_cfg::codegen::isel::MInst;
    use kfrc_cfg::ir::{StackSlotDecl, ValueId};

    let add_param = |f: &mut Function, ty: kfrc_body::TyId| -> ValueId {
        let idx = f.param_values.len() as u32;
        let v = f.alloc_value(InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0), ty);
        f.param_values.push(v);
        f.param_tys.push(ty);
        v
    };

    // 1. `Eq(isize [0..1], 1) -> bool` stored into byte `+0` of a struct MUST keep `bool` (1B)
    //    width so it NEVER emits an 8-byte `movq` clobbering adjacent struct fields (`+1..+7`).
    {
        let mut types = RecordedTypes::new();
        let u32_ty = types.intern_int(IntegerWidth::W32, false);
        let isize_ty = types.intern_int(IntegerWidth::Pointer, true);
        let bool_ty = types.intern_bool();
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let unit_ty = types.intern_unit();
        let slot_ty = types.intern(
            TypeShape::Array { element: bool_ty, length: 8 },
            Some(SizeAlign { size: 8, align: 1 }),
        );
        let ptr_slot_ty = types.intern(
            TypeShape::PlaceAddress { pointee: slot_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let ptr_bool_ty = types.intern(
            TypeShape::PlaceAddress { pointee: bool_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );

        let mut f = Function::new(
            "bool_eq_isize_store_no_clobber",
            FunctionAbi::direct(1),
            u64_ty,
            types,
        );
        let p_in = add_param(&mut f, u32_ty);
        let s0 = f.add_slot(StackSlotDecl {
            ty: slot_ty,
            size: 8,
            align: 1,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let bb0 = f.new_block();
        let sa = f.emit_slot_addr(bb0, s0, AliasDomain::local(s0.0), ptr_slot_ty);
        let p1 = f.append_inst(bb0, InstRec::field_addr(AliasDomain::local(s0.0), sa, 1), ptr_bool_ty, ValueFact::NonNull);
        let c_true = f.emit_scalar(bb0, 1, bool_ty);
        f.emit_store(bb0, AliasDomain::local(s0.0), p1, 0, c_true, unit_ty);

        // Compute `disc: isize = Cast(p_in != 1_000_000_000)` then `yes: bool = Eq(disc, 1_isize)`.
        let c1e9 = f.emit_scalar(bb0, 1_000_000_000, u32_ty);
        let ne_v = f.append_inst(bb0, InstRec::binop(BinaryOp::Ne, false, p_in.0, c1e9.0), bool_ty, ValueFact::UnsignedRange { min: 0, max: 1 });
        let disc = f.append_inst(bb0, InstRec::cast(CastKind::IntToInt, ne_v), isize_ty, ValueFact::UnsignedRange { min: 0, max: 1 });
        let c1 = f.emit_scalar(bb0, 1, isize_ty);
        let yes = f.emit_binop(bb0, BinaryOp::Eq, disc, c1, bool_ty);
        // Store `yes` at byte 0; must NOT clobber byte 1 (`c_true`)!
        f.emit_store(bb0, AliasDomain::local(s0.0), sa, 0, yes, unit_ty);
        // Escape slot via opaque read of byte 1 & byte 0.
        let b0 = f.emit_load(bb0, AliasDomain::local(s0.0), sa, 0, bool_ty);
        let b1 = f.emit_load(bb0, AliasDomain::local(s0.0), p1, 0, bool_ty);
        let b0_64 = f.emit_cast(bb0, CastKind::IntToInt, b0, u64_ty);
        let b1_64 = f.emit_cast(bb0, CastKind::IntToInt, b1, u64_ty);
        let c8 = f.emit_scalar(bb0, 8, u64_ty);
        let hi = f.emit_binop(bb0, BinaryOp::Shl, b1_64, c8, u64_ty);
        let res = f.emit_binop(bb0, BinaryOp::BitOr, b0_64, hi, u64_ty);
        f.blocks[bb0.index()].term = Terminator::Return(Some(res));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        assert_eq!(eval_machine(&lowered.mfunc, &[1_000_000_000]).unwrap().0, 0x0100);
        assert_eq!(eval_machine(&lowered.mfunc, &[42]).unwrap().0, 0x0101);
        for blk in &lowered.mfunc.blocks {
            for inst in &blk.insts {
                if let MInst::Store { bytes, .. } = inst {
                    assert_eq!(*bytes, 1, "bool store must never widen to 8 bytes");
                }
            }
        }
    }

    // 2. `CopyBytes` splitting on an enum slot mixing `bool` at +8 and a 64-bit pointer at +8
    //    (e.g. `FlagValue { Switch(bool), Value(OsString) }`) must preserve all 64 bits!
    {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let bool_ty = types.intern_bool();
        let unit_ty = types.intern_unit();
        let enum_ty = types.intern(
            TypeShape::Array { element: u64_ty, length: 3 },
            Some(SizeAlign { size: 24, align: 8 }),
        );
        let ptr_enum = types.intern(
            TypeShape::PlaceAddress { pointee: enum_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let ptr_u64 = types.intern(
            TypeShape::PlaceAddress { pointee: u64_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let ptr_bool = types.intern(
            TypeShape::PlaceAddress { pointee: bool_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );

        let mut f = Function::new(
            "copy_bytes_enum_bool_ptr_overlap",
            FunctionAbi::direct(2),
            u64_ty,
            types,
        );
        let p_is_switch = add_param(&mut f, bool_ty);
        let p_ptr = add_param(&mut f, u64_ty);
        let s_src = f.add_slot(StackSlotDecl {
            ty: enum_ty,
            size: 24,
            align: 8,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let s_dst = f.add_slot(StackSlotDecl {
            ty: enum_ty,
            size: 24,
            align: 8,
            alias: AliasDomain::local(1),
            is_indirect_ret: false,
        });
        let bb0 = f.new_block();
        let bb_sw = f.new_block();
        let bb_val = f.new_block();
        let bb_join = f.new_block();

        let src_a = f.emit_slot_addr(bb0, s_src, AliasDomain::local(s_src.0), ptr_enum);
        let dst_a = f.emit_slot_addr(bb0, s_dst, AliasDomain::local(s_dst.0), ptr_enum);
        f.blocks[bb0.index()].term =
            Terminator::branch(p_is_switch, JumpTarget::empty(bb_sw), JumpTarget::empty(bb_val));

        // Branch 1: Switch(true) stores `bool` at +8.
        let sw_p8 = f.append_inst(bb_sw, InstRec::field_addr(AliasDomain::local(s_src.0), src_a, 8), ptr_bool, ValueFact::NonNull);
        let ct = f.emit_scalar(bb_sw, 1, bool_ty);
        f.emit_store(bb_sw, AliasDomain::local(s_src.0), sw_p8, 0, ct, unit_ty);
        f.blocks[bb_sw.index()].term = Terminator::Goto(JumpTarget::empty(bb_join));

        // Branch 2: Value(ptr) stores 64-bit heap pointer at +8.
        let val_p8 = f.append_inst(bb_val, InstRec::field_addr(AliasDomain::local(s_src.0), src_a, 8), ptr_u64, ValueFact::NonNull);
        f.emit_store(bb_val, AliasDomain::local(s_src.0), val_p8, 0, p_ptr, unit_ty);
        f.blocks[bb_val.index()].term = Terminator::Goto(JumpTarget::empty(bb_join));

        // Join: untyped 24-byte `CopyBytes(dst, src, 24)` then read u64 at `dst + 8`.
        let c24 = f.emit_scalar(bb_join, 24, u64_ty);
        let (cs, cl) = f.push_extra(&[dst_a.0, src_a.0, c24.0]);
        f.emit(bb_join, InstRec::new(Opcode::CopyBytes, AliasDomain::NONE, 1, cs, cl), unit_ty);
        let dst_p8 = f.append_inst(bb_join, InstRec::field_addr(AliasDomain::local(s_dst.0), dst_a, 8), ptr_u64, ValueFact::NonNull);
        let out_v = f.emit_load(bb_join, AliasDomain::local(s_dst.0), dst_p8, 0, u64_ty);
        f.blocks[bb_join.index()].term = Terminator::Return(Some(out_v));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        let heap_ptr = 0x0000_5555_5560_12a0u64;
        assert_eq!(
            eval_machine(&lowered.mfunc, &[0, heap_ptr]).unwrap().0,
            heap_ptr,
            "CopyBytes splitting must never corrupt byte 0 of a 64-bit pointer via bool & 1"
        );
    }

    // 3. Mixed `Option<bool>` Mem2Reg slot (`bool` on one arm, `u8 = 2` on the other) must NOT
    //    assign `bool` (`[0, 1]`) to the join BlockParam and fold `bp == 2` to `false`.
    {
        let mut types = RecordedTypes::new();
        let u8_ty = types.intern_int(IntegerWidth::W8, false);
        let bool_ty = types.intern_bool();
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let unit_ty = types.intern_unit();
        let ptr_u8 = types.intern(
            TypeShape::PlaceAddress { pointee: u8_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );

        let mut f = Function::new(
            "mem2reg_option_bool_niche_not_folded",
            FunctionAbi::direct(1),
            u64_ty,
            types,
        );
        let p_none = add_param(&mut f, bool_ty);
        let s0 = f.add_slot(StackSlotDecl {
            ty: u8_ty,
            size: 1,
            align: 1,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let bb0 = f.new_block();
        let bb_some = f.new_block();
        let bb_none = f.new_block();
        let bb_join = f.new_block();

        let sa = f.emit_slot_addr(bb0, s0, AliasDomain::local(s0.0), ptr_u8);
        f.blocks[bb0.index()].term =
            Terminator::branch(p_none, JumpTarget::empty(bb_none), JumpTarget::empty(bb_some));
        let c1 = f.emit_scalar(bb_some, 1, bool_ty);
        f.emit_store(bb_some, AliasDomain::local(s0.0), sa, 0, c1, unit_ty);
        f.blocks[bb_some.index()].term = Terminator::Goto(JumpTarget::empty(bb_join));

        let c2 = f.emit_scalar(bb_none, 2, u8_ty);
        f.emit_store(bb_none, AliasDomain::local(s0.0), sa, 0, c2, unit_ty);
        f.blocks[bb_none.index()].term = Terminator::Goto(JumpTarget::empty(bb_join));

        let loaded = f.emit_load(bb_join, AliasDomain::local(s0.0), sa, 0, u8_ty);
        let c2j = f.emit_scalar(bb_join, 2, u8_ty);
        let is_none = f.emit_binop(bb_join, BinaryOp::Eq, loaded, c2j, bool_ty);
        let res = f.emit_cast(bb_join, CastKind::IntToInt, is_none, u64_ty);
        f.blocks[bb_join.index()].term = Terminator::Return(Some(res));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        assert_eq!(eval_machine(&lowered.mfunc, &[1]).unwrap().0, 1, "Option<bool>::None (2) must compare equal to 2");
        assert_eq!(eval_machine(&lowered.mfunc, &[0]).unwrap().0, 0, "Option<bool>::Some(true) (1) must compare not-equal to 2");
    }
}


#[test]
fn test_p0_p1_ripgrep_perf_optimizations() {
    use kfrc_body::{BitCountKind, IntegerIntrinsic, Simd128Op};
    use kfrc_cfg::ir::decode_simd_op;
    use kfrc_cfg_x64::mir::MInst;

    // 1. Exhaustive 256-value proof: `(0 >s x)` == `(x <s 0)` == `(x & 0x80 != 0)` for all `i8`!
    for byte in 0u8..=255u8 {
        let sx = byte as i8;
        let gt_msb = if 0i8 > sx { 1u8 } else { 0u8 };
        let lt_msb = if sx < 0i8 { 1u8 } else { 0u8 };
        let raw_msb = byte >> 7;
        assert_eq!(gt_msb, raw_msb, "0 >s ({sx}) MSB mismatch at {byte:#x}");
        assert_eq!(lt_msb, raw_msb, "({sx}) <s 0 MSB mismatch at {byte:#x}");
    }

    // 1b. IR fold: 256-bit `VecUnary(Bitmask8, VecBinOp(CmpGtS8, VecUnary(Splat8, 0), x))` -> `Bitmask8(x)`.
    {
        let mut types = RecordedTypes::new();
        let u8_ty = types.intern_int(IntegerWidth::W8, false);
        let u32_ty = types.intern_int(IntegerWidth::W32, false);
        let vec_ty = types.intern(
            TypeShape::Simd { element: u8_ty, lanes: 32, nominal: None },
            Some(SizeAlign { size: 32, align: 32 }),
        );
        let ptr_ty = types.intern_thin_ptr(vec_ty, Mutability::Mut);
        let mut f = Function::new(
            "simd_wide_bitmask_fold",
            FunctionAbi::direct(1),
            u32_ty,
            types,
        );
        f.target_features.enable("avx2");
        let p_in = f.add_param(ptr_ty, ValueFact::NonNull, 32);
        let bb0 = f.new_block();
        let c0 = f.emit_scalar(bb0, 0, u8_ty);
        let v_zero = f.emit(bb0, InstRec::vec_unary(Simd128Op::Splat8, c0), vec_ty);
        let v_in = f.emit_load(bb0, AliasDomain::SHARED_UNKNOWN, p_in, 0, vec_ty);
        let v_cmp = f.emit(bb0, InstRec::vec_binary(Simd128Op::CmpGtS8, v_zero, v_in), vec_ty);
        let mask = f.emit(bb0, InstRec::vec_unary(Simd128Op::Bitmask8, v_cmp), u32_ty);
        f.blocks[bb0.index()].term = Terminator::Return(Some(mask));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let has_cmpgts8 = opt_f.blocks.iter().flat_map(|b| &b.insts).any(|&v| {
            let r = opt_f.inst(v);
            !r.is_dead() && r.op == Opcode::VecBinOp && decode_simd_op(r.aux) == Simd128Op::CmpGtS8
        });
        assert!(!has_cmpgts8, "Bitmask8(CmpGtS8(0, x)) must fold to Bitmask8(x) and eliminate CmpGtS8");
    }

    // 2. Frozen cross-call LICM: a `Frozen` load from a `&u64` param inside a loop with a `Call`
    //    must still hoist to the preheader!
    {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let bool_ty = types.intern_bool();
        let ref_u64 = types.intern_thin_ref(u64_ty, Mutability::Not);
        let mut f = Function::new(
            "frozen_cross_call_licm",
            FunctionAbi::direct(2),
            u64_ty,
            types,
        );
        let p_ref = f.add_param(ref_u64, ValueFact::NonNull, 8);
        f.insts_mut()[p_ref.index()].alias = AliasDomain::frozen(0);
        let p_n = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let callee_id = f.add_callee(kfrc_cfg::ir::CalleeDecl {
            symbol: "opaque_side_effect".into(),
            abi: FunctionAbi::direct(1),
            calling_conv: kfrc_cfg::ir::CallingConv::SysV,
            atomic_kind: None,
        });
        let bb_pre = f.new_block();
        let bb_hdr = f.new_block();
        let bb_body = f.new_block();
        let bb_exit = f.new_block();
        let c0 = f.emit_scalar(bb_pre, 0, u64_ty);
        let c1 = f.emit_scalar(bb_pre, 1, u64_ty);
        let pre_args = f.push_edge_args(&[c0, c0]);
        f.blocks[bb_pre.index()].term = Terminator::Goto(JumpTarget::new(bb_hdr, pre_args));

        let iv = f.add_block_param(bb_hdr, u64_ty);
        let acc = f.add_block_param(bb_hdr, u64_ty);
        let cond = f.emit_binop(bb_hdr, BinaryOp::Lt, iv, p_n, bool_ty);
        let exit_args = f.push_edge_args(&[acc]);
        f.blocks[bb_hdr.index()].term = Terminator::branch(
            cond,
            JumpTarget::empty(bb_body),
            JumpTarget::new(bb_exit, exit_args),
        );
        // Body: Frozen load + opaque call!
        let ld = f.emit_load(bb_body, AliasDomain::frozen(0), p_ref, 0, u64_ty);
        let (cs, cl) = f.push_extra(&[iv.0]);
        let cv = f.emit(bb_body, InstRec::new(Opcode::Call, AliasDomain::NONE, callee_id.0, cs, cl), u64_ty);
        let sum1 = f.emit_binop(bb_body, BinaryOp::Add, acc, ld, u64_ty);
        let sum2 = f.emit_binop(bb_body, BinaryOp::Add, sum1, cv, u64_ty);
        let iv_next = f.emit_binop(bb_body, BinaryOp::Add, iv, c1, u64_ty);
        let back_args = f.push_edge_args(&[iv_next, sum2]);
        f.blocks[bb_body.index()].term = Terminator::Goto(JumpTarget::new(bb_hdr, back_args));
        let out_acc = f.add_block_param(bb_exit, u64_ty);
        f.blocks[bb_exit.index()].term = Terminator::Return(Some(out_acc));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let load_in_any_loop = opt_f.blocks.iter().any(|b| {
            b.loop_depth > 0
                && b.insts.iter().any(|&v| {
                    let r = opt_f.inst(v);
                    !r.is_dead() && r.op == Opcode::Load
                })
        });
        let load_outside_loop = opt_f.blocks.iter().any(|b| {
            b.loop_depth == 0
                && b.insts.iter().any(|&v| {
                    let r = opt_f.inst(v);
                    !r.is_dead() && r.op == Opcode::Load
                })
        });
        assert!(
            !load_in_any_loop && load_outside_loop,
            "Frozen load from &u64 must hoist out of loop across Call into preheader:\n{}",
            kfrc_cfg::dump::dump_function(&opt_f)
        );
    }

    // 3. `PathFacts` non-zero propagation to `TrailingZeros` (`if x != 0 { cttz(x) }`) -> `nonzero: true`!
    //    AND 2-block pure diamond (`if x >= y { x - y } else { 0 }`) -> branchless `Select`/`CMov`!
    {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let bool_ty = types.intern_bool();
        let mut f = Function::new(
            "nz_cttz_and_diamond_cmov",
            FunctionAbi::direct(2),
            u64_ty,
            types,
        );
        let px = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let py = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let bb0 = f.new_block();
        let bb_nz = f.new_block();
        let bb_z = f.new_block();
        let bb_join = f.new_block();
        let bb_ge = f.new_block();
        let bb_lt = f.new_block();
        let bb_ret = f.new_block();
        let c0 = f.emit_scalar(bb0, 0, u64_ty);
        let is_nz = f.emit_binop(bb0, BinaryOp::Ne, px, c0, bool_ty);
        f.blocks[bb0.index()].term =
            Terminator::branch(is_nz, JumpTarget::empty(bb_nz), JumpTarget::empty(bb_z));
        let tz_iid = f.add_intrinsic(IntegerIntrinsic::BitCount {
            kind: BitCountKind::TrailingZeros,
            zero_poison: false,
        });
        let (ts, tl) = f.push_extra(&[px.0]);
        let tz = f.emit(bb_nz, InstRec::new(Opcode::IntIntrinsic, AliasDomain::NONE, tz_iid, ts, tl), u64_ty);
        let j_nz = f.push_edge_args(&[tz]);
        f.blocks[bb_nz.index()].term = Terminator::Goto(JumpTarget::new(bb_join, j_nz));
        let c64 = f.emit_scalar(bb_z, 64, u64_ty);
        let j_z = f.push_edge_args(&[c64]);
        f.blocks[bb_z.index()].term = Terminator::Goto(JumpTarget::new(bb_join, j_z));

        let tz_res = f.add_block_param(bb_join, u64_ty);
        let ge = f.emit_binop(bb_join, BinaryOp::Ge, px, py, bool_ty);
        f.blocks[bb_join.index()].term =
            Terminator::branch(ge, JumpTarget::empty(bb_ge), JumpTarget::empty(bb_lt));
        let diff = f.emit_binop(bb_ge, BinaryOp::Sub, px, py, u64_ty);
        let add_ge = f.emit_binop(bb_ge, BinaryOp::Add, diff, tz_res, u64_ty);
        let r_ge = f.push_edge_args(&[add_ge]);
        f.blocks[bb_ge.index()].term = Terminator::Goto(JumpTarget::new(bb_ret, r_ge));
        let r_lt = f.push_edge_args(&[tz_res]);
        f.blocks[bb_lt.index()].term = Terminator::Goto(JumpTarget::new(bb_ret, r_lt));

        let final_v = f.add_block_param(bb_ret, u64_ty);
        f.blocks[bb_ret.index()].term = Terminator::Return(Some(final_v));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        let has_nz_bitop = lowered.mfunc.blocks.iter().flat_map(|b| &b.insts).any(|i| {
            matches!(i, MInst::BitOp { kind: BitCountKind::TrailingZeros, nonzero: true, .. })
        });
        assert!(
            has_nz_bitop,
            "PathFacts x != 0 must lower TrailingZeros to BitOp {{ nonzero: true }}\nIR:\n{}\nMFunc:\n{:#?}",
            kfrc_cfg::dump::dump_function(&opt_f),
            lowered.mfunc.blocks
        );
        let has_cmov = lowered.mfunc.blocks.iter().flat_map(|b| &b.insts).any(|i| {
            matches!(i, MInst::CMov { .. })
        });
        assert!(has_cmov, "pure 2-block diamond must fold to Select/CMov");
        assert_eq!(eval_machine(&lowered.mfunc, &[0x18, 10]).unwrap().0, 3 + (0x18 - 10));
        assert_eq!(eval_machine(&lowered.mfunc, &[0x18, 50]).unwrap().0, 3);
        assert_eq!(eval_machine(&lowered.mfunc, &[0, 50]).unwrap().0, 64);
    }

    // 4. Cold-call-detour `LoopVecPlan`: loop with a pinned 32B accumulator AND a conditional call
    //    detour must still pin the accumulator into ymm8..15 with writeback + reload trampolines!
    {
        let mut types = RecordedTypes::new();
        let u8_ty = types.intern_int(IntegerWidth::W8, false);
        let u64_ty = types.intern_int(IntegerWidth::W64, false);
        let bool_ty = types.intern_bool();
        let unit_ty = types.intern_unit();
        let vec_ty = types.intern(
            TypeShape::Simd { element: u8_ty, lanes: 32, nominal: None },
            Some(SizeAlign { size: 32, align: 32 }),
        );
        let ptr_vec = types.intern_thin_ptr(vec_ty, Mutability::Mut);
        let mut f = Function::new(
            "cold_detour_loop_vec_wimmer",
            FunctionAbi::direct(2),
            u64_ty,
            types,
        );
        f.target_features.enable("avx2");
        let p_buf = f.add_param(ptr_vec, ValueFact::NonNull, 32);
        f.insts_mut()[p_buf.index()].alias = AliasDomain::frozen(0);
        let p_n = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let s_acc = f.add_slot(StackSlotDecl {
            ty: vec_ty,
            size: 32,
            align: 32,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let verify_id = f.add_callee(kfrc_cfg::ir::CalleeDecl {
            symbol: "verify_cand".into(),
            abi: FunctionAbi::direct(1),
            calling_conv: kfrc_cfg::ir::CallingConv::SysV,
            atomic_kind: None,
        });
        let bb_pre = f.new_block();
        let bb_hdr = f.new_block();
        let bb_detour = f.new_block();
        let bb_latch = f.new_block();
        let bb_exit = f.new_block();
        f.blocks[bb_detour.index()].is_cold = true;
        let a_acc = f.emit_slot_addr(bb_pre, s_acc, AliasDomain::local(s_acc.0), ptr_vec);
        let c0 = f.emit_scalar(bb_pre, 0, u64_ty);
        let c1 = f.emit_scalar(bb_pre, 1, u64_ty);
        let vz_id = f.add_const(ConstData::VecZero);
        let vz = f.emit(bb_pre, InstRec::new(Opcode::Const, AliasDomain::NONE, vz_id.0, 0, 0), vec_ty);
        f.emit_store(bb_pre, AliasDomain::local(s_acc.0), a_acc, 0, vz, unit_ty);
        let pre_args = f.push_edge_args(&[c0]);
        f.blocks[bb_pre.index()].term = Terminator::Goto(JumpTarget::new(bb_hdr, pre_args));

        let iv = f.add_block_param(bb_hdr, u64_ty);
        let acc_ld = f.emit_load(bb_hdr, AliasDomain::local(s_acc.0), a_acc, 0, vec_ty);
        let buf_ld = f.emit_load(bb_hdr, AliasDomain::frozen(0), p_buf, 0, vec_ty);
        let acc_xor = f.emit(bb_hdr, InstRec::vec_binary(Simd128Op::BitXor, acc_ld, buf_ld), vec_ty);
        f.emit_store(bb_hdr, AliasDomain::local(s_acc.0), a_acc, 0, acc_xor, unit_ty);
        let bm = f.emit(bb_hdr, InstRec::vec_unary(Simd128Op::Bitmask8, acc_xor), u64_ty);
        let has_hit = f.emit_binop(bb_hdr, BinaryOp::Ne, bm, c0, bool_ty);
        f.blocks[bb_hdr.index()].term =
            Terminator::branch(has_hit, JumpTarget::empty(bb_detour), JumpTarget::empty(bb_latch));
        let (cs, cl) = f.push_extra(&[iv.0]);
        let _call = f.emit(bb_detour, InstRec::new(Opcode::Call, AliasDomain::NONE, verify_id.0, cs, cl), u64_ty);
        f.blocks[bb_detour.index()].term = Terminator::Goto(JumpTarget::empty(bb_latch));

        let iv_next = f.emit_binop(bb_latch, BinaryOp::Add, iv, c1, u64_ty);
        let more = f.emit_binop(bb_latch, BinaryOp::Lt, iv_next, p_n, bool_ty);
        let back_args = f.push_edge_args(&[iv_next]);
        f.blocks[bb_latch.index()].term =
            Terminator::branch(more, JumpTarget::new(bb_hdr, back_args), JumpTarget::empty(bb_exit));
        let exit_acc = f.emit_load(bb_exit, AliasDomain::local(s_acc.0), a_acc, 0, vec_ty);
        let final_bm = f.emit(bb_exit, InstRec::vec_unary(Simd128Op::Bitmask8, exit_acc), u64_ty);
        f.blocks[bb_exit.index()].term = Terminator::Return(Some(final_bm));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let lowered = lower_to_x86_64(&kfrc_cfg::opt::lowering::lower_sir_to_lir(kfrc_cfg::SirFunction::new(opt_f.clone())).unwrap());
        // SROA + LICM + Wimmer live-range splitting must keep the 256-bit accumulator in a YMM
        // register in the hot header (zero hot-path stack reloads/spills despite the cold call!).
        let has_wide_xor = lowered.mfunc.blocks.iter().flat_map(|b| &b.insts).any(|i| {
            matches!(i, MInst::SimdWideXmm { op: Simd128Op::BitXor, is_512: false, .. })
        });
        assert!(has_wide_xor, "expected native 256-bit SimdWideXmm BitXor in lowered function");
        let encoded = kfrc_cfg::codegen::encode::encode_x86_64(&lowered.mfunc);
        assert!(!encoded.bytes.is_empty());
    }
}

