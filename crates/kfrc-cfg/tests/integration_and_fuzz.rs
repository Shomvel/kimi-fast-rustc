//! End-to-end tests, structured differential fuzzing (Issue #24 P0.5), ELF emission checks,
//! and compile-speed benchmarks for `kfrc-cfg`.

use std::time::Instant;

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{
    AggregateKind, AggregateLayout, BinaryOp, BlockId as BodyBlockId, Body, BodyBuilder, Callee,
    Constant, ConstantKind, EnumLayout, FieldIndex, FieldLayout, FunctionAbi, IntegerWidth,
    LocalDecl, LocalId, Mutability, Operand, PassMode, Place, ProjectionElem, RecordedTypes,
    Rvalue, SizeAlign, StatementKind, SwitchTargets, TagEncoding, Terminator as BodyTerm, TyId,
    TypeShape, VariantIndex,
};
use kfrc_cfg::alias::AliasDomain;
use kfrc_cfg::build::build_function;
use kfrc_cfg::codegen::encode::eval_machine;
use kfrc_cfg::codegen::lower_to_x86_64;
use kfrc_cfg::eval::{EvalValue, Memory, eval_function, eval_function_with_memory};
use kfrc_cfg::ir::{
    CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32, StackSlotDecl,
    Terminator, ValueFact, encode_binop,
};
use kfrc_cfg::opt::forward::NoCallees;
use kfrc_cfg::opt::{OptConfig, optimize_function};
use kfrc_cfg::summary::{CodeCache, FuncTier, ShapeKey, safe_icf_fingerprint};
use kfrc_cfg::verify::verify_function;
use kfrc_cfg::{compile_body, compile_crate};
use kfrc_object::{ObjectFunction, SymbolBinding, write_object};

fn make_u64_types() -> (RecordedTypes, TyId, TyId, TyId) {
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

fn make_result_u64_types() -> (RecordedTypes, TyId, TyId, TyId) {
    let (mut types, u64_ty, bool_ty, _unit_ty) = make_u64_types();
    let res_ty = types.intern(
        TypeShape::Adt {
            name: "Result<u64, u64>".into(),
        },
        Some(SizeAlign { size: 16, align: 8 }),
    );
    types.record_aggregate(
        res_ty,
        AggregateLayout {
            fields: vec![],
            variants: vec![
                vec![FieldLayout { ty: u64_ty, offset: 8 }],
                vec![FieldLayout { ty: u64_ty, offset: 8 }],
            ],
        },
    );
    types.record_semantic_enum(res_ty, vec![0, 1]);
    types.enums.insert(
        res_ty,
        EnumLayout {
            tag: Some(FieldLayout { ty: u64_ty, offset: 0 }),
            encoding: TagEncoding::Direct {
                discriminants: vec![0, 1],
            },
        },
    );
    (types, u64_ty, bool_ty, res_ty)
}

/// Build `fn sum_loop(n: u64) -> u64 { let mut acc = 0; let mut i = 0; while i < n { acc += i * 2 + 1; i += 1; } acc }`
fn build_sum_loop_body(symbol: &str) -> Body {
    let (types, u64_ty, bool_ty, _) = make_u64_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut b = BodyBuilder::new(symbol, abi, types);
    // _0: ret (acc), _1: n, _2: i, _3: cond, _4: tmp1, _5: tmp2
    for &(ty, name) in &[
        (u64_ty, "acc"),
        (u64_ty, "n"),
        (u64_ty, "i"),
        (bool_ty, "cond"),
        (u64_ty, "t1"),
        (u64_ty, "t2"),
    ] {
        b.add_local(LocalDecl {
            ty,
            mutability: Mutability::Mut,
            name: Some(name.into()),
        });
    }
    b.set_arg_count(1);
    let c0 = b.add_constant(Constant {
        ty: u64_ty,
        kind: ConstantKind::Scalar(0),
    });
    let c1 = b.add_constant(Constant {
        ty: u64_ty,
        kind: ConstantKind::Scalar(1),
    });
    let c2 = b.add_constant(Constant {
        ty: u64_ty,
        kind: ConstantKind::Scalar(2),
    });

    // bb0: acc = 0; i = 0; goto bb1
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(0)),
        Rvalue::Use(Operand::Constant(c0)),
    ));
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(2)),
        Rvalue::Use(Operand::Constant(c0)),
    ));
    b.finish_block(BodyTerm::Goto(BodyBlockId(1)), false);

    // bb1: cond = i < n; switch cond { 0 => bb3, _ => bb2 }
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(3)),
        Rvalue::BinaryOp(
            BinaryOp::Lt,
            Operand::Copy(Place::local(LocalId(2))),
            Operand::Copy(Place::local(LocalId(1))),
        ),
    ));
    b.finish_block(BodyTerm::SwitchInt {
        discriminant: Operand::Move(Place::local(LocalId(3))),
        targets: SwitchTargets {
            cases: vec![(0, BodyBlockId(3))],
            otherwise: BodyBlockId(2),
        },
    }, false);

    // bb2: t1 = i * 2; t2 = t1 + 1; acc = acc + t2; i = i + 1; goto bb1
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(4)),
        Rvalue::BinaryOp(
            BinaryOp::Mul,
            Operand::Copy(Place::local(LocalId(2))),
            Operand::Constant(c2),
        ),
    ));
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(5)),
        Rvalue::BinaryOp(
            BinaryOp::Add,
            Operand::Move(Place::local(LocalId(4))),
            Operand::Constant(c1),
        ),
    ));
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(0)),
        Rvalue::BinaryOp(
            BinaryOp::Add,
            Operand::Copy(Place::local(LocalId(0))),
            Operand::Move(Place::local(LocalId(5))),
        ),
    ));
    b.push_statement(StatementKind::Assign(
        Place::local(LocalId(2)),
        Rvalue::BinaryOp(
            BinaryOp::Add,
            Operand::Copy(Place::local(LocalId(2))),
            Operand::Constant(c1),
        ),
    ));
    b.finish_block(BodyTerm::Goto(BodyBlockId(1)), false);

    // bb3: return
    b.finish_block(BodyTerm::Return, false);
    b.finish()
}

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

    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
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
    let callee_abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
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

    let caller_abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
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
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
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
    assert_eq!(stats.loops.guardless_vectorizable_loops, 1);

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
    hf.append_inst(hb, InstRec::new(Opcode::HeapFree, AliasDomain::unique(10), 0, p1.0, c8.0), unit_ty, ValueFact::Unknown);
    let p2 = hf.append_inst(hb, InstRec::new(Opcode::HeapAlloc, AliasDomain::unique(11), 0, c8.0, c8.0), u64_ty, ValueFact::NonNull);
    hf.append_inst(hb, InstRec::new(Opcode::Store, AliasDomain::unique(11), 0, p2.0, v1.0), unit_ty, ValueFact::Unknown);
    let v2 = hf.append_inst(hb, InstRec::new(Opcode::Load, AliasDomain::unique(11), 0, p2.0, 0), u64_ty, ValueFact::Unknown);
    hf.append_inst(hb, InstRec::new(Opcode::HeapFree, AliasDomain::unique(11), 0, p2.0, c8.0), unit_ty, ValueFact::Unknown);
    hf.blocks[hb.index()].term = Terminator::Return(Some(v2));

    let unopt_h = eval_function(&hf, &[EvalValue::Scalar(12345)], &HashMap::default()).unwrap();
    assert_eq!(unopt_h.stats.heap_allocs_executed, 2);

    let (opt_h, hstats) = optimize_function(hf, &NoCallees, OptConfig::default());
    assert_eq!(hstats.loops.perceus_reuses, 1);
    assert_eq!(hstats.loops.heap_elided_to_stack, 1);
    let opt_eval_h = eval_function(&opt_h, &[EvalValue::Scalar(12345)], &HashMap::default()).unwrap();
    assert_eq!(opt_eval_h.value, EvalValue::Scalar(12345));
    // ZERO heap allocations at runtime!
    assert_eq!(opt_eval_h.stats.heap_allocs_executed, 0);
}

#[test]
fn test_shape_polymorphism_dedup_dual_channel_abi_and_f14_cache_key() {
    // Compile 10 monomorphized copies of an identical layout-shape function -> 9 deduplicated!
    let bodies: Vec<Body> = (0..10)
        .map(|i| build_sum_loop_body(&format!("mono_sum_T{i}")))
        .collect();
    let mut cache = CodeCache::new();
    let report1 = compile_crate(
        &bodies,
        &HashSet::default(),
        &HashSet::default(),
        OptConfig::default(),
        &mut cache,
    )
    .unwrap();
    assert_eq!(report1.encoded.len(), 10);
    // First compiles, remaining 9 hit cache/shape dedup!
    assert_eq!(report1.cache_hits + report1.shape_deduplicated as u64, 9);

    // Second build with warm function-level cache: 10/10 instant O(1) cache hits!
    let report2 = compile_crate(
        &bodies,
        &HashSet::default(),
        &HashSet::default(),
        OptConfig::default(),
        &mut cache,
    )
    .unwrap();
    assert_eq!(report2.cache_hits, 10);
    assert_eq!(
        safe_icf_fingerprint(&report1.encoded["mono_sum_T0"]),
        safe_icf_fingerprint(&report2.encoded["mono_sum_T9"])
    );

    // Verify internal 2-variant Result function selects DualChannelResult ABI!
    let (types, u64_ty, _, res_ty) = make_result_u64_types();
    let mut rb = BodyBuilder::new(
        "internal_res",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Pair,
            c_variadic: false,
        },
        types,
    );
    rb.add_local(LocalDecl { ty: res_ty, mutability: Mutability::Mut, name: None });
    rb.add_local(LocalDecl { ty: u64_ty, mutability: Mutability::Not, name: None });
    rb.set_arg_count(1);
    rb.push_statement(StatementKind::Assign(
        Place::local(LocalId(0)),
        Rvalue::Aggregate(
            AggregateKind::Adt { ty: res_ty, variant: VariantIndex(0) },
            vec![Operand::Copy(Place::local(LocalId(1)))],
        ),
    ));
    rb.finish_block(BodyTerm::Return, false);
    let rbody = rb.finish();

    let mut cache2 = CodeCache::new();
    let internal_out = kfrc_cfg::compile_body_with_context(
        &rbody,
        &NoCallees,
        &HashMap::default(),
        true,
        false,
        OptConfig::default(),
        &mut cache2,
    )
    .unwrap();
    assert!(matches!(
        internal_out.ir.calling_conv,
        CallingConv::DualChannelResult { .. }
    ));

    // Public or address-taken function must remain strict SysV!
    let public_out = kfrc_cfg::compile_body_with_context(
        &rbody,
        &NoCallees,
        &HashMap::default(),
        false,
        false,
        OptConfig::default(),
        &mut cache2,
    )
    .unwrap();
    assert_eq!(public_out.ir.calling_conv, CallingConv::SysV);
    assert_ne!(
        ShapeKey::compute(&internal_out.ir),
        ShapeKey::compute(&public_out.ir)
    );
}

#[test]
fn test_flow_sensitive_escape_prevents_unsound_forwarding() {
    // Regression test for kfrc findings F46:
    // Local slot s0 stores 42. On cold branch (cond != 0), s0 escapes.
    // After join block, a store to SharedUnknown writes to the same address.
    // Reload of s0 MUST NOT forward stale 42 across the join!
    let (types, u64_ty, _bool_ty, unit_ty) = make_u64_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("cold_escape_soundness", abi, u64_ty, types);
    let p_cond = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::Unknown);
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
    let addr = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0), u64_ty, ValueFact::NonNull);
    f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(0), 0, addr.0, v42.0), unit_ty, ValueFact::Unknown);
    f.blocks[bb0.index()].term = Terminator::Branch {
        cond: p_cond,
        then_target: JumpTarget { block: bb_cold, args: RangeU32::EMPTY },
        else_target: JumpTarget { block: bb_join, args: RangeU32::EMPTY },
    };

    // Cold branch escapes Local(0)!
    f.append_inst(bb_cold, InstRec::new(Opcode::Escape, AliasDomain::local(0), 0, addr.0, 0), unit_ty, ValueFact::Unknown);
    f.blocks[bb_cold.index()].term = Terminator::Goto(JumpTarget { block: bb_join, args: RangeU32::EMPTY });

    // Join block: SharedUnknown store overwrites `addr` with 99, then reloads via Local(0).
    let v99 = f.append_inst(bb_join, InstRec::new(Opcode::Const, AliasDomain::NONE, c99.0, 0, 0), u64_ty, ValueFact::Const(99));
    f.append_inst(bb_join, InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, addr.0, v99.0), unit_ty, ValueFact::Unknown);
    let reloaded = f.append_inst(bb_join, InstRec::new(Opcode::Load, AliasDomain::local(0), 0, addr.0, 0), u64_ty, ValueFact::Unknown);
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
        let lowered = lower_to_x86_64(&opt_f);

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
fn test_div_rem_crosses_div_soundness_and_rem_exhaustive_switch() {
    // Regression test for Wave 24:
    // 1. A divisor/live value spanning `Rem(x, 3)` followed by `Div(x, 3)` must NOT be
    //    clobbered by `divq` writing Rax/Rdx (`crosses_div` register exclusion).
    // 2. `PathFacts` proves `x % 3 <= 2`, and `x % 3 != 0` makes `Switch(rem, [1, 2], otherwise: trap)`
    //    exhaustive — eliminating the unreachable trap branch!
    let (types, u64_ty, bool_ty, _unit_ty) = make_u64_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("div_rem_switch", abi, u64_ty, types);
    let p_x = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::Unknown);
    let p_div = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u64_ty, ValueFact::Unknown);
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
    let rem = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Rem), p_x.0, v3.0), u64_ty, ValueFact::Unknown);
    let quot = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Div), p_x.0, p_div.0), u64_ty, ValueFact::Unknown);
    let quot3 = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Div), p_x.0, v3.0), u64_ty, ValueFact::Unknown);
    let sum_q = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), quot.0, quot3.0), u64_ty, ValueFact::Unknown);
    let is_nz = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Ne), rem.0, v0.0), bool_ty, ValueFact::Unknown);
    f.blocks[bb0.index()].term = Terminator::Branch {
        cond: is_nz,
        then_target: JumpTarget { block: bb_nz, args: RangeU32::EMPTY },
        else_target: JumpTarget { block: bb_z, args: RangeU32::EMPTY },
    };

    f.blocks[bb_z.index()].term = Terminator::Return(Some(sum_q));
    f.blocks[bb_nz.index()].term = Terminator::Switch {
        discriminant: rem,
        cases: vec![
            (1, JumpTarget { block: bb_one, args: RangeU32::EMPTY }),
            (2, JumpTarget { block: bb_two, args: RangeU32::EMPTY }),
        ],
        otherwise: JumpTarget { block: bb_trap, args: RangeU32::EMPTY },
    };

    let v10 = f.append_inst(bb_one, InstRec::new(Opcode::Const, AliasDomain::NONE, c10.0, 0, 0), u64_ty, ValueFact::Const(10));
    let r1 = f.append_inst(bb_one, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), sum_q.0, v10.0), u64_ty, ValueFact::Unknown);
    f.blocks[bb_one.index()].term = Terminator::Return(Some(r1));

    let v20 = f.append_inst(bb_two, InstRec::new(Opcode::Const, AliasDomain::NONE, c20.0, 0, 0), u64_ty, ValueFact::Const(20));
    let r2 = f.append_inst(bb_two, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), sum_q.0, v20.0), u64_ty, ValueFact::Unknown);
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

    let lowered = lower_to_x86_64(&opt_f);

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
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("path_bce_and_cmp", abi, u64_ty, types);
    let p_a = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::Unknown);
    let p_b = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u64_ty, ValueFact::Unknown);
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
    let c127 = f.add_const(ConstData::Scalar(127));

    let v127 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c127.0, 0, 0), u64_ty, ValueFact::Const(127));
    let le127 = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Le), p_a.0, v127.0), bool_ty, ValueFact::Unknown);
    f.blocks[bb0.index()].term = Terminator::Branch {
        cond: le127,
        then_target: JumpTarget { block: bb_small, args: RangeU32::EMPTY },
        else_target: JumpTarget { block: bb_big, args: RangeU32::EMPTY },
    };

    // In `bb_small`, `p_a <= 127`, so `p_a >> 5 <= 3 < 4` -> `lt4` must fold to `true`!
    let v5 = f.append_inst(bb_small, InstRec::new(Opcode::Const, AliasDomain::NONE, c5.0, 0, 0), u64_ty, ValueFact::Const(5));
    let v4 = f.append_inst(bb_small, InstRec::new(Opcode::Const, AliasDomain::NONE, c4.0, 0, 0), u64_ty, ValueFact::Const(4));
    let idx = f.append_inst(bb_small, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Shr), p_a.0, v5.0), u64_ty, ValueFact::Unknown);
    let lt4 = f.append_inst(bb_small, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), idx.0, v4.0), bool_ty, ValueFact::Unknown);
    f.blocks[bb_small.index()].term = Terminator::Branch {
        cond: lt4,
        then_target: JumpTarget { block: bb_ok, args: RangeU32::EMPTY },
        else_target: JumpTarget { block: bb_trap, args: RangeU32::EMPTY },
    };

    // `bb_trap` has `Assume(0)` -> truncated to `Unreachable`.
    let v0 = f.append_inst(bb_trap, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), bool_ty, ValueFact::Const(0));
    f.append_inst(bb_trap, InstRec::new(Opcode::Assume, AliasDomain::NONE, 0, v0.0, 0), unit_ty, ValueFact::Unknown);
    f.blocks[bb_trap.index()].term = Terminator::Trap { reason: kfrc_cfg::ir::TrapKind::BoundsCheck };

    // `bb_ok` returns `BinaryOp::Cmp(p_a, p_b)` (`0xff` / `0` / `1`).
    let ord = f.append_inst(bb_ok, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Cmp), p_a.0, p_b.0), u64_ty, ValueFact::Unknown);
    f.blocks[bb_ok.index()].term = Terminator::Return(Some(ord));

    // `bb_big` returns `BinaryOp::Cmp(p_a, p_b)`.
    let ord2 = f.append_inst(bb_big, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Cmp), p_a.0, p_b.0), u64_ty, ValueFact::Unknown);
    f.blocks[bb_big.index()].term = Terminator::Return(Some(ord2));

    verify_function(&f).unwrap();
    let (opt_f, _) = optimize_function(f.clone(), &NoCallees, OptConfig::default());
    verify_function(&opt_f).unwrap();
    assert!(
        !opt_f.blocks.iter().any(|b| matches!(b.term, Terminator::Trap { .. })),
        "Shr upper-bound PathFacts should eliminate bounds check trap"
    );

    let lowered = lower_to_x86_64(&opt_f);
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
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("const_join_and_loop", abi, u64_ty, types);
    let p_n = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::Unknown);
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
    f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget { block: bb_hdr, args: e0 });

    let bp_i = f.add_block_param(bb_hdr, u64_ty);
    let bp_acc = f.add_block_param(bb_hdr, u64_ty);
    let h0 = f.append_inst(bb_hdr, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), u64_ty, ValueFact::Const(0));
    let cont = f.append_inst(bb_hdr, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Gt), bp_i.0, h0.0), bool_ty, ValueFact::Unknown);
    f.blocks[bb_hdr.index()].term = Terminator::Branch {
        cond: cont,
        then_target: JumpTarget { block: bb_body, args: RangeU32::EMPTY },
        else_target: JumpTarget { block: bb_exit, args: RangeU32::EMPTY },
    };

    let v5 = f.append_inst(bb_body, InstRec::new(Opcode::Const, AliasDomain::NONE, c5.0, 0, 0), u64_ty, ValueFact::Const(5));
    let is_gt = f.append_inst(bb_body, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Gt), bp_i.0, v5.0), bool_ty, ValueFact::Unknown);
    f.blocks[bb_body.index()].term = Terminator::Branch {
        cond: is_gt,
        then_target: JumpTarget { block: bb_gt, args: RangeU32::EMPTY },
        else_target: JumpTarget { block: bb_le, args: RangeU32::EMPTY },
    };

    let v1_gt = f.append_inst(bb_gt, InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0), u64_ty, ValueFact::Const(1));
    let e_gt = f.push_edge_args(&[v1_gt]);
    f.blocks[bb_gt.index()].term = Terminator::Goto(JumpTarget { block: bb_join, args: e_gt });

    let is_lt = f.append_inst(bb_le, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), bp_i.0, v5.0), bool_ty, ValueFact::Unknown);
    f.blocks[bb_le.index()].term = Terminator::Branch {
        cond: is_lt,
        then_target: JumpTarget { block: bb_lt, args: RangeU32::EMPTY },
        else_target: JumpTarget { block: bb_eq, args: RangeU32::EMPTY },
    };

    let vff = f.append_inst(bb_lt, InstRec::new(Opcode::Const, AliasDomain::NONE, cff.0, 0, 0), u64_ty, ValueFact::Const(0xff));
    let e_lt = f.push_edge_args(&[vff]);
    f.blocks[bb_lt.index()].term = Terminator::Goto(JumpTarget { block: bb_join, args: e_lt });

    let v0_eq = f.append_inst(bb_eq, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), u64_ty, ValueFact::Const(0));
    let e_eq = f.push_edge_args(&[v0_eq]);
    f.blocks[bb_eq.index()].term = Terminator::Goto(JumpTarget { block: bb_join, args: e_eq });

    let bp_ord = f.add_block_param(bb_join, u64_ty);
    let v1_j = f.append_inst(bb_join, InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0), u64_ty, ValueFact::Const(1));
    let is_greater = f.append_inst(bb_join, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), bp_ord.0, v1_j.0), bool_ty, ValueFact::Unknown);
    let v0_j = f.append_inst(bb_join, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), u64_ty, ValueFact::Const(0));
    let add_val = f.append_inst(bb_join, InstRec::new(Opcode::Select, AliasDomain::NONE, is_greater.0, bp_i.0, v0_j.0), u64_ty, ValueFact::Unknown);
    let next_acc = f.append_inst(bb_join, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), bp_acc.0, add_val.0), u64_ty, ValueFact::Unknown);
    let next_i = f.append_inst(bb_join, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Sub), bp_i.0, v1_j.0), u64_ty, ValueFact::Unknown);
    let e_back = f.push_edge_args(&[next_i, next_acc]);
    f.blocks[bb_join.index()].term = Terminator::Goto(JumpTarget { block: bb_hdr, args: e_back });

    f.blocks[bb_exit.index()].term = Terminator::Return(Some(bp_acc));

    verify_function(&f).unwrap();
    let (opt_f, _) = optimize_function(f.clone(), &NoCallees, OptConfig::default());
    verify_function(&opt_f).unwrap();

    let lowered = lower_to_x86_64(&opt_f);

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
    let u8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("u8_wrap_eq_zero", abi, bool_ty, types);
    let px = f.alloc_inst(
        InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0),
        u8_ty,
        ValueFact::Unknown,
    );
    f.param_values = vec![px];
    f.param_tys = vec![u8_ty];
    let bb0 = f.new_block();
    let c1 = f.add_const(ConstData::Scalar(1));
    let c0 = f.add_const(ConstData::Scalar(0));
    let v1 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0), u8_ty, ValueFact::Const(1));
    let v0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), u8_ty, ValueFact::Const(0));
    let sum = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), px.0, v1.0),
        u8_ty,
        ValueFact::Unknown,
    );
    let eq = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), sum.0, v0.0),
        bool_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(eq));

    verify_function(&f).unwrap();
    let (opt_f, _) = optimize_function(f.clone(), &NoCallees, OptConfig::default());
    verify_function(&opt_f).unwrap();
    let lowered = lower_to_x86_64(&opt_f);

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
fn test_p1_atomic_identity_and_acquire_load_barrier() {
    // Regression for Codex Review P1 #4 & #5:
    // 1. User function whose name contains `__kfrc_atomic_fence_` (atomic_kind: None) MUST remain a real CallDirect!
    // 2. Two loads of `x` separated by `AtomicCallKind::Load` MUST NOT be merged into one load!
    let (types, u64_ty, _bool_ty, unit_ty) = make_u64_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("atomic_probe", abi.clone(), u64_ty, types);
    let px = f.alloc_inst(
        InstRec::new(Opcode::Param, AliasDomain::SHARED_UNKNOWN, 0, 0, 0),
        u64_ty,
        ValueFact::NonNull,
    );
    let pready = f.alloc_inst(
        InstRec::new(Opcode::Param, AliasDomain::SHARED_UNKNOWN, 1, 0, 0),
        u64_ty,
        ValueFact::NonNull,
    );
    f.param_values = vec![px, pready];
    f.param_tys = vec![u64_ty, u64_ty];
    let bb0 = f.new_block();

    // Ordinary user call whose symbol happens to contain `__kfrc_atomic_fence_`!
    let user_cid = f.add_callee(kfrc_cfg::ir::CalleeDecl {
        symbol: "user__kfrc_atomic_fence_probe".to_owned(),
        abi: FunctionAbi { args: vec![PassMode::Direct], ret: PassMode::Ignore, c_variadic: false },
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (cs, cl) = f.push_extra(&[px.0]);
    f.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, user_cid.0, cs, cl), unit_ty, ValueFact::Unknown);

    // Real atomic load (x -> ready_acquire -> x): both loads of x must survive post-RA peepholes!
    let atomic_cid = f.add_callee(kfrc_cfg::ir::CalleeDecl {
        symbol: "__kfrc_atomic_load_u64".to_owned(),
        abi: FunctionAbi { args: vec![PassMode::Direct], ret: PassMode::Direct, c_variadic: false },
        calling_conv: CallingConv::SysV,
        atomic_kind: Some(kfrc_cfg::ir::AtomicCallKind::Load { bytes: 8, signed: false }),
    });
    let (as1, al1) = f.push_extra(&[px.0]);
    let x1 = f.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, atomic_cid.0, as1, al1), u64_ty, ValueFact::Unknown);
    let (as2, al2) = f.push_extra(&[pready.0]);
    let r = f.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, atomic_cid.0, as2, al2), u64_ty, ValueFact::Unknown);
    let (as3, al3) = f.push_extra(&[px.0]);
    let x2 = f.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, atomic_cid.0, as3, al3), u64_ty, ValueFact::Unknown);
    let s1 = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), x1.0, r.0), u64_ty, ValueFact::Unknown);
    let s2 = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), s1.0, x2.0), u64_ty, ValueFact::Unknown);
    f.blocks[bb0.index()].term = Terminator::Return(Some(s2));

    let lowered = lower_to_x86_64(&f);
    let mut saw_user_call = false;
    let mut atomic_loads = 0usize;
    for blk in &lowered.mfunc.blocks {
        for inst in &blk.insts {
            match inst {
                kfrc_cfg::codegen::isel::MInst::CallDirect { symbol, .. }
                    if symbol == "user__kfrc_atomic_fence_probe" =>
                {
                    saw_user_call = true;
                }
                kfrc_cfg::codegen::isel::MInst::AtomicLoad { .. } => {
                    atomic_loads += 1;
                }
                _ => {}
            }
        }
    }
    assert!(saw_user_call, "ordinary function name must NOT be replaced with MFence!");
    assert_eq!(atomic_loads, 3, "all 3 atomic loads (including both x reads around acquire) must survive!");
}

#[test]
fn test_p1_shape_key_call_arg_order_and_mem_width_distinct() {
    // Regression for Codex Review P1 #6 & #7:
    // 1. `ShapeKey` distinguishes `diff(x, y)` from `diff(y, x)`!
    // 2. `merge_parameterized_functions` does NOT merge 1-byte vs 4-byte non-int aggregate Load/Store!
    let (types, u64_ty, _bool_ty, unit_ty) = make_u64_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let make_call_fn = |name: &str, swap: bool| {
        let mut f = Function::new(name, abi.clone(), u64_ty, types.clone());
        let p0 = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::Unknown);
        let p1 = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u64_ty, ValueFact::Unknown);
        f.param_values = vec![p0, p1];
        f.param_tys = vec![u64_ty, u64_ty];
        let bb0 = f.new_block();
        let cid = f.add_callee(kfrc_cfg::ir::CalleeDecl {
            symbol: "ext_diff".to_owned(),
            abi: abi.clone(),
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        });
        let args = if swap { [p1.0, p0.0] } else { [p0.0, p1.0] };
        let (s, l) = f.push_extra(&args);
        let res = f.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::NONE, cid.0, s, l), u64_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(res));
        f
    };
    let k_xy = ShapeKey::compute(&make_call_fn("f_xy", false));
    let k_yx = ShapeKey::compute(&make_call_fn("f_yx", true));
    assert_ne!(k_xy, k_yx, "ShapeKey must distinguish swapped call arguments!");

    // Non-int 1B vs 4B aggregate copy functions must NOT merge into one parameterized helper!
    let make_copy_fn = |name: &str, bytes: u64| {
        let mut t = RecordedTypes::new();
        let ptr_ty = t.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let agg_ty = t.intern(
            TypeShape::Adt { name: format!("Bytes{bytes}") },
            Some(SizeAlign { size: bytes, align: bytes }),
        );
        let u_ty = t.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
        let mut f = Function::new(
            name,
            FunctionAbi { args: vec![PassMode::Direct, PassMode::Direct], ret: PassMode::Ignore, c_variadic: false },
            u_ty,
            t,
        );
        let p_dst = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::SHARED_UNKNOWN, 0, 0, 0), ptr_ty, ValueFact::NonNull);
        let p_src = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::SHARED_UNKNOWN, 1, 0, 0), ptr_ty, ValueFact::NonNull);
        f.param_values = vec![p_dst, p_src];
        f.param_tys = vec![ptr_ty, ptr_ty];
        let bb0 = f.new_block();
        let v = f.append_inst(bb0, InstRec::new(Opcode::Load, AliasDomain::SHARED_UNKNOWN, 0, p_src.0, 0), agg_ty, ValueFact::Unknown);
        f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, p_dst.0, v.0), u_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(None);
        f
    };
    let mut map = HashMap::default();
    map.insert("copy1".to_owned(), make_copy_fn("copy1", 1));
    map.insert("copy4".to_owned(), make_copy_fn("copy4", 4));
    let _ = unit_ty;
    let groups = kfrc_cfg::summary::merge_parameterized_functions(
        &map,
        &["copy1".to_owned(), "copy4".to_owned()],
    );
    assert!(groups.is_empty(), "1B and 4B aggregate copies MUST NOT be merged!");
}

#[test]
fn test_branch_dual_edge_args_and_switch_edge_args_trampolines() {
    // Regression for missing `skip_lbl` MBlock in `Branch` (when BOTH then & else carry args)
    // and unconditional edge-copy emission in `Switch` cases carrying args!
    let (types, u64_ty, bool_ty, _unit_ty) = make_u64_types();
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("dual_branch_and_switch", abi, u64_ty, types);
    let p_sel = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::Unknown);
    let p_a = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0), u64_ty, ValueFact::Unknown);
    let p_b = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 2, 0, 0), u64_ty, ValueFact::Unknown);
    f.param_values = vec![p_sel, p_a, p_b];
    f.param_tys = vec![u64_ty, u64_ty, u64_ty];

    let bb0 = f.new_block();
    let bb_join = f.new_block();
    let bb_sw = f.new_block();
    let bb_ret = f.new_block();

    let c10 = f.add_const(ConstData::Scalar(10));
    let c20 = f.add_const(ConstData::Scalar(20));
    let c30 = f.add_const(ConstData::Scalar(30));
    let v10 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c10.0, 0, 0), u64_ty, ValueFact::Const(10));
    let v20 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c20.0, 0, 0), u64_ty, ValueFact::Const(20));
    let v30 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c30.0, 0, 0), u64_ty, ValueFact::Const(30));
    let cond = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), p_sel.0, v10.0),
        bool_ty,
        ValueFact::Unknown,
    );
    // BOTH then_target and else_target carry 2 block arguments!
    let e_then = f.push_edge_args(&[p_a, v20]);
    let e_else = f.push_edge_args(&[p_b, v30]);
    f.blocks[bb0.index()].term = Terminator::Branch {
        cond,
        then_target: JumpTarget { block: bb_join, args: e_then },
        else_target: JumpTarget { block: bb_join, args: e_else },
    };

    let jp0 = f.add_block_param(bb_join, u64_ty);
    let jp1 = f.add_block_param(bb_join, u64_ty);
    let sum = f.append_inst(bb_join, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), jp0.0, jp1.0), u64_ty, ValueFact::Unknown);
    f.blocks[bb_join.index()].term = Terminator::Goto(JumpTarget { block: bb_sw, args: RangeU32::EMPTY });

    // Switch with edge args on EVERY case + otherwise!
    let sw_e0 = f.push_edge_args(&[sum]);
    let sw_e1 = f.push_edge_args(&[jp0]);
    let sw_eo = f.push_edge_args(&[jp1]);
    f.blocks[bb_sw.index()].term = Terminator::Switch {
        discriminant: p_sel,
        cases: vec![
            (0, JumpTarget { block: bb_ret, args: sw_e0 }),
            (15, JumpTarget { block: bb_ret, args: sw_e1 }),
        ],
        otherwise: JumpTarget { block: bb_ret, args: sw_eo },
    };
    let ret_p = f.add_block_param(bb_ret, u64_ty);
    f.blocks[bb_ret.index()].term = Terminator::Return(Some(ret_p));

    verify_function(&f).unwrap();
    // Lower directly WITHOUT optimization so dual-arg Branch & Switch trampolines are guaranteed exercised!
    let lowered = lower_to_x86_64(&f);
    assert!(!lowered.encoded.bytes.is_empty());

    let empty = HashMap::default();
    for (sel, a, b, exp) in [
        (0u64, 7, 9, 27),   // sel < 10 -> (7, 20), switch 0 -> 7 + 20 = 27
        (5, 7, 9, 20),      // sel < 10 -> (7, 20), switch otherwise -> 20
        (15, 7, 9, 9),      // sel >= 10 -> (9, 30), switch 15 -> 9
        (99, 7, 9, 30),     // sel >= 10 -> (9, 30), switch otherwise -> 30
    ] {
        let r_ir = eval_function(&f, &[EvalValue::Scalar(sel), EvalValue::Scalar(a), EvalValue::Scalar(b)], &empty)
            .unwrap()
            .value
            .as_u64()
            .unwrap();
        let (r_mach, _) = eval_machine(&lowered.mfunc, &[sel, a, b]).unwrap();
        assert_eq!(r_ir, exp);
        assert_eq!(r_mach, exp, "dual-arg Branch/Switch mismatch for sel={sel}");
    }
}

#[test]
fn test_stored_local_pointer_escapes_across_call() {
    // Regression for `percent-encoding` / `ToString`:
    // Storing `&mut local_buf` into `local_fmt` and passing `&mut local_fmt` to a `Call`
    // MUST mark `local_buf` escaped so stale `local_buf = 0` is NOT forwarded across the call!
    let (types, u64_ty, _bool_ty, unit_ty) = make_u64_types();
    let abi = FunctionAbi { args: vec![], ret: PassMode::Direct, c_variadic: false };
    let mut f = Function::new("stored_ptr_escape", abi, u64_ty, types);
    let s_buf = f.add_slot(StackSlotDecl {
        ty: u64_ty, size: 8, align: 8, alias: AliasDomain::local(0), is_indirect_ret: false,
    });
    let s_fmt = f.add_slot(StackSlotDecl {
        ty: u64_ty, size: 8, align: 8, alias: AliasDomain::local(1), is_indirect_ret: false,
    });
    let bb0 = f.new_block();
    let p_buf = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_buf.0, 0, 0), u64_ty, ValueFact::NonNull);
    let p_fmt = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s_fmt.0, 0, 0), u64_ty, ValueFact::NonNull);
    let c0 = f.add_const(ConstData::Scalar(0));
    let v0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), u64_ty, ValueFact::Const(0));
    f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(0), 0, p_buf.0, v0.0), unit_ty, ValueFact::Unknown);
    // Store pointer to `s_buf` inside `s_fmt` (NO explicit `Opcode::Escape`!)
    f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(1), 0, p_fmt.0, p_buf.0), unit_ty, ValueFact::Unknown);
    let cid = f.add_callee(kfrc_cfg::ir::CalleeDecl {
        symbol: "mutate_through_fmt".to_owned(),
        abi: FunctionAbi { args: vec![PassMode::Direct], ret: PassMode::Ignore, c_variadic: false },
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (cs, cl) = f.push_extra(&[p_fmt.0]);
    f.append_inst(bb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, cs, cl), unit_ty, ValueFact::Unknown);
    let loaded = f.append_inst(bb0, InstRec::new(Opcode::Load, AliasDomain::local(0), 0, p_buf.0, 0), u64_ty, ValueFact::Unknown);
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
fn test_wave1_granlund_montgomery_const_div_rem_u32_and_u64() {
    use kfrc_cfg::codegen::isel::MInst;
    use kfrc_cfg::verify::verify_function_strict;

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
    let empty = HashMap::default();

    // Test u32 Div & Rem across critical divisors (including Adler32's 65521, 7, 10, u32::MAX).
    for &d in &[1u32, 2, 3, 5, 7, 10, 100, 65521, 65536, 1_000_000, u32::MAX - 1, u32::MAX] {
        for &is_rem in &[false, true] {
            let abi = FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            };
            let mut f = Function::new("u32_divrem", abi, u32_ty, types.clone());
            let p0 = f.alloc_inst(
                InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0),
                u32_ty,
                ValueFact::Unknown,
            );
            f.param_values.push(p0);
            f.param_tys.push(u32_ty);
            let bb0 = f.new_block();
            let cid = f.add_const(ConstData::Scalar(u128::from(d)));
            let dv = f.append_inst(
                bb0,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                u32_ty,
                ValueFact::Const(u64::from(d)),
            );
            let op = if is_rem { BinaryOp::Rem } else { BinaryOp::Div };
            let res = f.append_inst(
                bb0,
                InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(op), p0.0, dv.0),
                u32_ty,
                ValueFact::Unknown,
            );
            f.blocks[bb0.index()].term = Terminator::Return(Some(res));
            let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
            verify_function_strict(&opt_f).unwrap();
            let lowered = lower_to_x86_64(&opt_f);
            let has_hw_div = lowered
                .mfunc
                .blocks
                .iter()
                .any(|b| b.insts.iter().any(|i| matches!(i, MInst::Div { .. })));
            assert!(!has_hw_div, "u32 const div/rem by {d} should emit zero hardware Div!");

            let mut rng = 0x1234_5678_9abc_def1u64 ^ u64::from(d);
            let mut test_xs = vec![
                0u32,
                1,
                d.saturating_sub(1),
                d,
                d.saturating_add(1),
                d.saturating_mul(2).saturating_sub(1),
                65521u32.saturating_mul(65551).saturating_sub(1),
                65521u32.saturating_mul(65551),
                0x7fff_ffff,
                0x8000_0000,
                u32::MAX - 1,
                u32::MAX,
            ];
            for _ in 0..16 {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
                test_xs.push((rng >> 32) as u32);
            }
            for x in test_xs {
                let expected = if is_rem { u64::from(x % d) } else { u64::from(x / d) };
                let (got, _) = eval_machine(&lowered.mfunc, &[u64::from(x)]).unwrap();
                assert_eq!(
                    got as u32, expected as u32,
                    "u32 magic div/rem mismatch: x={x}, d={d}, is_rem={is_rem}"
                );
            }
        }
    }

    // Test u64 Div & Rem across critical divisors including > 2^63 and add-indicator cases (7).
    for &d in &[
        1u64,
        2,
        3,
        5,
        7,
        10,
        100,
        65521,
        1_000_000,
        0xffff_ffff,
        (1u64 << 63),
        (1u64 << 63) + 1,
        u64::MAX - 1,
        u64::MAX,
    ] {
        for &is_rem in &[false, true] {
            let abi = FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            };
            let mut f = Function::new("u64_divrem", abi, u64_ty, types.clone());
            let p0 = f.alloc_inst(
                InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0),
                u64_ty,
                ValueFact::Unknown,
            );
            f.param_values.push(p0);
            f.param_tys.push(u64_ty);
            let bb0 = f.new_block();
            let cid = f.add_const(ConstData::Scalar(u128::from(d)));
            let dv = f.append_inst(
                bb0,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                u64_ty,
                ValueFact::Const(d),
            );
            let op = if is_rem { BinaryOp::Rem } else { BinaryOp::Div };
            let res = f.append_inst(
                bb0,
                InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(op), p0.0, dv.0),
                u64_ty,
                ValueFact::Unknown,
            );
            f.blocks[bb0.index()].term = Terminator::Return(Some(res));
            let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
            verify_function_strict(&opt_f).unwrap();
            let lowered = lower_to_x86_64(&opt_f);
            let has_hw_div = lowered
                .mfunc
                .blocks
                .iter()
                .any(|b| b.insts.iter().any(|i| matches!(i, MInst::Div { .. })));
            assert!(!has_hw_div, "u64 const div/rem by {d} should emit zero hardware Div!");

            let mut rng = 0xfeed_face_cafe_beefu64 ^ d;
            let mut test_xs = vec![
                0u64,
                1,
                d.saturating_sub(1),
                d,
                d.saturating_add(1),
                u64::MAX / 2,
                u64::MAX - 1,
                u64::MAX,
            ];
            for _ in 0..16 {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                test_xs.push(rng);
            }
            for x in test_xs {
                let expected = if is_rem { x % d } else { x / d };
                let (got, _) = eval_machine(&lowered.mfunc, &[x]).unwrap();
                let ir_val = eval_function(&opt_f, &[EvalValue::Scalar(x)], &empty)
                    .unwrap()
                    .value
                    .as_u64()
                    .unwrap();
                assert_eq!(ir_val, expected);
                assert_eq!(got, expected, "u64 magic div/rem mismatch: x={x}, d={d}, is_rem={is_rem}");
            }
        }
    }
}

#[test]
fn test_wave1_i128_legalize_fastrand_wyrand_and_mulwide() {
    use kfrc_body::CastKind;
    use kfrc_cfg::codegen::isel::MInst;
    use kfrc_cfg::ir::encode_cast;
    use kfrc_cfg::verify::verify_function_strict;

    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let u128_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W128,
            signed: false,
        },
        Some(SizeAlign { size: 16, align: 16 }),
    );
    let abi = FunctionAbi {
        args: vec![PassMode::Direct, PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("wyrand_step", abi, u64_ty, types);
    let p0 = f.alloc_inst(
        InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let p1 = f.alloc_inst(
        InstRec::new(Opcode::Param, AliasDomain::NONE, 1, 0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.param_values.extend([p0, p1]);
    f.param_tys.extend([u64_ty, u64_ty]);
    let bb0 = f.new_block();
    let a128 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), p0.0, 0),
        u128_ty,
        ValueFact::Unknown,
    );
    let b128 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), p1.0, 0),
        u128_ty,
        ValueFact::Unknown,
    );
    let prod = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Mul), a128.0, b128.0),
        u128_ty,
        ValueFact::Unknown,
    );
    let c64_id = f.add_const(ConstData::Scalar(64));
    let c64 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c64_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(64),
    );
    let shifted = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Shr), prod.0, c64.0),
        u128_ty,
        ValueFact::Unknown,
    );
    let lo = f.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), prod.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let hi = f.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), shifted.0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
    let xored = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitXor), lo.0, hi.0),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Return(Some(xored));

    let unopt = f.clone();
    let (opt_f, stats) = optimize_function(f, &NoCallees, OptConfig::default());
    verify_function_strict(&opt_f).unwrap();
    assert!(stats.legalize.ops_legalized > 0, "expected i128 legalize to fire on wyrand_step");

    let lowered = lower_to_x86_64(&opt_f);
    let has_mulwide = lowered
        .mfunc
        .blocks
        .iter()
        .any(|b| b.insts.iter().any(|i| matches!(i, MInst::MulWide { .. })));
    assert!(has_mulwide, "expected fused single-instruction MulWide for 64x64->128 multiply");

    let empty = HashMap::default();
    for &(a, b) in &[
        (0u64, 0u64),
        (1, 2),
        (0xa0761d6478bd642f, 0xe7037ed1a0b428db),
        (u64::MAX, u64::MAX),
        (0x1234_5678_9abc_def0, 0xfedc_ba98_7654_3210),
    ] {
        let t = u128::from(a).wrapping_mul(u128::from(b));
        let expected = (t as u64) ^ ((t >> 64) as u64);
        let r_unopt = eval_function(&unopt, &[EvalValue::Scalar(a), EvalValue::Scalar(b)], &empty)
            .unwrap()
            .value
            .as_u64()
            .unwrap();
        let r_opt = eval_function(&opt_f, &[EvalValue::Scalar(a), EvalValue::Scalar(b)], &empty)
            .unwrap()
            .value
            .as_u64()
            .unwrap();
        let (r_mach, _) = eval_machine(&lowered.mfunc, &[a, b]).unwrap();
        assert_eq!(r_unopt, expected);
        assert_eq!(r_opt, expected);
        assert_eq!(r_mach, expected);
    }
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
    let abi = FunctionAbi {
        args: vec![PassMode::Direct],
        ret: PassMode::Direct,
        c_variadic: false,
    };
    let mut f = Function::new("narrow_copy_test", abi.clone(), u64_ty, types.clone());
    let p_tag = f.alloc_inst(
        InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0),
        u64_ty,
        ValueFact::Unknown,
    );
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
    let p_tmp = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_tmp.0, 0, 0), ptr64_ty, ValueFact::NonNull);
    let p_dst = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s_dst.0, 0, 0), ptr64_ty, ValueFact::NonNull);
    f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(0), 0, p_tmp.0, p_tag.0), unit_ty, ValueFact::Unknown);
    let c64 = f.add_const(ConstData::Scalar(64));
    let v64 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c64.0, 0, 0), u64_ty, ValueFact::Const(64));
    let (cs, cl) = f.push_extra(&[p_dst.0, p_tmp.0, v64.0]);
    f.append_inst(bb0, InstRec::new(Opcode::CopyBytes, AliasDomain::local(1), 1, cs, cl), unit_ty, ValueFact::Unknown);
    let loaded = f.append_inst(bb0, InstRec::new(Opcode::Load, AliasDomain::local(1), 0, p_dst.0, 0), u64_ty, ValueFact::Unknown);
    f.blocks[bb0.index()].term = Terminator::Return(Some(loaded));

    let unopt = f.clone();
    let (opt_f, stats) = optimize_function(f, &NoCallees, OptConfig::default());
    verify_function_strict(&opt_f).unwrap();
    assert!(stats.memcpyopt.narrow_or_inplace_copies >= 1, "expected narrow/inplace copy rewrite");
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
    let hp0 = helper.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::Unknown);
    helper.param_values.push(hp0);
    helper.param_tys.push(u64_ty);
    let hbb = helper.new_block();
    let c7 = helper.add_const(ConstData::Scalar(7));
    let v7 = helper.append_inst(hbb, InstRec::new(Opcode::Const, AliasDomain::NONE, c7.0, 0, 0), u64_ty, ValueFact::Const(7));
    let hres = helper.append_inst(hbb, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), hp0.0, v7.0), u64_ty, ValueFact::Unknown);
    helper.blocks[hbb.index()].term = Terminator::Return(Some(hres));

    let mut caller = Function::new("devirt_caller", abi.clone(), u64_ty, types);
    let cp0 = caller.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::Unknown);
    caller.param_values.push(cp0);
    caller.param_tys.push(u64_ty);
    let cbb = caller.new_block();
    let sym_id = caller.symbols.len() as u32;
    caller.symbols.push("pure_helper".to_owned());
    let fn_ptr = caller.append_inst(cbb, InstRec::new(Opcode::SymbolAddr, AliasDomain::NONE, sym_id, 0, 0), u64_ty, ValueFact::NonNull);
    let abi_idx = caller.indirect_abis.len() as u32;
    caller.indirect_abis.push(abi);
    let (is, il) = caller.push_extra(&[fn_ptr.0, cp0.0]);
    let call_v = caller.append_inst(cbb, InstRec::new(Opcode::CallIndirect, AliasDomain::SHARED_UNKNOWN, abi_idx, is, il), u64_ty, ValueFact::Unknown);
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
        caller_counts: None,
    };
    let (opt_caller, cstats) = optimize_function(caller, &provider, OptConfig::default());
    verify_function_strict(&opt_caller).unwrap();
    assert!(cstats.forward.calls_inlined >= 1, "devirtualized CallIndirect must inline pure_helper!");
    let lowered = lower_to_x86_64(&opt_caller);
    assert_eq!(eval_machine(&lowered.mfunc, &[35]).unwrap().0, 42);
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
                    let q32 = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(op), x32.0, vd.0), u32_ty, ValueFact::Unknown);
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
                    let q = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(op), cur.0, vd.0), u64_ty, ValueFact::Unknown);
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
        let lowered = lower_to_x86_64(&opt_f);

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
        let abi = FunctionAbi { args: vec![PassMode::Direct], ret: PassMode::Direct, c_variadic: false };
        let mut f = Function::new("mem_replace_regression", abi, u64_ty, types.clone());
        let p_init = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::Unknown);
        f.param_values.push(p_init);
        f.param_tys.push(u64_ty);
        let s_obj = f.add_slot(StackSlotDecl { ty: arr16_ty, size: 16, align: 8, alias: AliasDomain::local(0), is_indirect_ret: false });
        let s_tmp = f.add_slot(StackSlotDecl { ty: arr16_ty, size: 16, align: 8, alias: AliasDomain::local(1), is_indirect_ret: false });
        let s_ret = f.add_slot(StackSlotDecl { ty: arr16_ty, size: 16, align: 8, alias: AliasDomain::local(2), is_indirect_ret: false });
        let bb0 = f.new_block();
        let a_obj = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_obj.0, 0, 0), ptr16_ty, ValueFact::NonNull);
        let a_tmp = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s_tmp.0, 0, 0), ptr16_ty, ValueFact::NonNull);
        let a_ret = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(2), s_ret.0, 0, 0), ptr16_ty, ValueFact::NonNull);
        f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(0), 0, a_obj.0, p_init.0), unit_ty, ValueFact::Unknown);
        let c16 = f.add_const(ConstData::Scalar(16));
        let v16 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c16.0, 0, 0), u64_ty, ValueFact::Const(16));
        let (x1, l1) = f.push_extra(&[a_tmp.0, a_obj.0, v16.0]);
        f.append_inst(bb0, InstRec::new(Opcode::CopyBytes, AliasDomain::local(1), 1, x1, l1), unit_ty, ValueFact::Unknown);
        // Overwrite `a_obj` with None sentinel via SharedUnknown alias!
        let cnone = f.add_const(ConstData::Scalar(0x8000_0000_0000_0000u128));
        let vnone = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, cnone.0, 0, 0), u64_ty, ValueFact::Const(0x8000_0000_0000_0000));
        f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::SHARED_UNKNOWN, 0, a_obj.0, vnone.0), unit_ty, ValueFact::Unknown);
        let (x2, l2) = f.push_extra(&[a_ret.0, a_tmp.0, v16.0]);
        f.append_inst(bb0, InstRec::new(Opcode::CopyBytes, AliasDomain::local(2), 1, x2, l2), unit_ty, ValueFact::Unknown);
        let loaded = f.append_inst(bb0, InstRec::new(Opcode::Load, AliasDomain::local(2), 0, a_ret.0, 0), u64_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(loaded));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        verify_function_strict(&opt_f).unwrap();
        let res = eval_function(&opt_f, &[EvalValue::Scalar(42)], &empty).unwrap().value.as_u64().unwrap();
        assert_eq!(res, 42, "mem::replace must return original value 42, NOT overwritten None sentinel!");
        let lowered = lower_to_x86_64(&opt_f);
        assert_eq!(eval_machine(&lowered.mfunc, &[42]).unwrap().0, 42);
    }

    // 2. Loop Scalar Promotion (`promote`) + 4x Runtime Unrolling (`runroll`):
    //    `fn sum_promoted(n: u64, acc_ptr: &mut u64) -> u64` (exact `&mut self` pattern of
    //    `fastrand::Rng` & `adler2::Adler32`!) — `promote` lifts `*acc_ptr` into a loop register
    //    and `runroll` unrolls the inner loop 4x!
    {
        let mut_ref_u64 = types.intern(
            TypeShape::Reference { mutability: Mutability::Mut, pointee: u64_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let abi = FunctionAbi { args: vec![PassMode::Direct, PassMode::Direct], ret: PassMode::Direct, c_variadic: false };
        let mut f = Function::new("promote_and_runroll", abi, u64_ty, types);
        let p_n = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::NONE, 0, 0, 0), u64_ty, ValueFact::Unknown);
        let p_acc = f.alloc_inst(InstRec::new(Opcode::Param, AliasDomain::unique(0), 1, 0, 0), mut_ref_u64, ValueFact::NonNull);
        f.param_values.extend([p_n, p_acc]);
        f.param_tys.extend([u64_ty, mut_ref_u64]);
        f.deref_args.extend([0, 8]);
        let bb0 = f.new_block();
        let bb_loop = f.new_block();
        let bb_exit = f.new_block();

        let c0 = f.add_const(ConstData::Scalar(0));
        let v0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0), u64_ty, ValueFact::Const(0));
        f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::unique(0), 0, p_acc.0, v0.0), unit_ty, ValueFact::Unknown);
        let iv = f.add_block_param(bb_loop, u64_ty);
        let init_a = f.push_edge_args(&[v0]);
        f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget { block: bb_loop, args: init_a });

        let cur_acc = f.append_inst(bb_loop, InstRec::new(Opcode::Load, AliasDomain::unique(0), 0, p_acc.0, 0), u64_ty, ValueFact::Unknown);
        let next_acc = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), cur_acc.0, iv.0), u64_ty, ValueFact::Unknown);
        f.append_inst(bb_loop, InstRec::new(Opcode::Store, AliasDomain::unique(0), 0, p_acc.0, next_acc.0), unit_ty, ValueFact::Unknown);
        let c1 = f.add_const(ConstData::Scalar(1));
        let v1 = f.append_inst(bb_loop, InstRec::new(Opcode::Const, AliasDomain::NONE, c1.0, 0, 0), u64_ty, ValueFact::Const(1));
        let iv_next = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), iv.0, v1.0), u64_ty, ValueFact::Unknown);
        let cond = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), iv_next.0, p_n.0), bool_ty, ValueFact::Unknown);
        let back_a = f.push_edge_args(&[iv_next]);
        f.blocks[bb_loop.index()].term = Terminator::Branch {
            cond,
            then_target: JumpTarget { block: bb_loop, args: back_a },
            else_target: JumpTarget { block: bb_exit, args: RangeU32::EMPTY },
        };
        let final_v = f.append_inst(bb_exit, InstRec::new(Opcode::Load, AliasDomain::unique(0), 0, p_acc.0, 0), u64_ty, ValueFact::Unknown);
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
            let lowered = lower_to_x86_64(&opt_f);
            assert_eq!(eval_machine(&lowered.mfunc, &[byte]).unwrap().0, r_unopt);
        }
    }

    // 2. 512-bit `Opcode::SimdWide` + dead `CopyBytes` chain (exact `crc32fast::reduce512` shape):
    //    `CopyBytes(mid, src, 64)` -> `SimdWide(tmp, mid, key)` -> `CopyBytes(dst, tmp, 64)`
    //    must forward `mid -> src`, eliminate dead `CopyBytes(mid, ...)`, build `SimdWide` in-place
    //    into `dst`, and encode valid EVEX (`0x62 ...`) + `vzeroupper` (`0xc5 0xf8 0x77`)!
    {
        let arr64 = types.intern(TypeShape::Array { element: u8_ty, length: 64 }, Some(SizeAlign { size: 64, align: 64 }));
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
            ty: arr64,
            size: 64,
            align: 64,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let s_tmp = f.add_slot(kfrc_cfg::ir::StackSlotDecl {
            ty: arr64,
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
        let (e2, l2) = f.push_extra(&[a_tmp.0, a_mid.0, p_key.0]);
        let sw_aux = kfrc_cfg::ir::encode_simd_wide(true, kfrc_body::Simd128Op::from_pclmul_imm(0));
        f.append_inst(bb0, InstRec::new(Opcode::SimdWide, AliasDomain::local(1), sw_aux, e2, l2), unit_ty, ValueFact::Unknown);
        let (e3, l3) = f.push_extra(&[p_dst.0, a_tmp.0, c64.0]);
        f.append_inst(bb0, InstRec::new(Opcode::CopyBytes, AliasDomain::unique(0), 1, e3, l3), unit_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(None);

        let (opt_f, stats) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        assert!(stats.memcpyopt.copies_forwarded >= 1, "expected SimdWide operand copy-forwarded");
        assert!(stats.memcpyopt.dead_slot_writes_removed >= 1, "expected dead CopyBytes eliminated");
        let live_copies = opt_f.blocks.iter().flat_map(|b| b.insts.iter()).filter(|&&v| {
            let r = opt_f.inst(v);
            !r.is_dead() && r.op == Opcode::CopyBytes
        }).count();
        assert_eq!(live_copies, 0, "all intermediate 64B copies should be eliminated via forwarding + DSE + build-in-place");

        let enc = kfrc_cfg::encode_lowered_function(&opt_f);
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
        let lowered = lower_to_x86_64(&opt_f);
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
        let lowered = lower_to_x86_64(&opt_f);
        let has_jt = lowered.mfunc.blocks.iter().any(|b| {
            b.insts.iter().any(|i| matches!(i, kfrc_cfg::codegen::isel::MInst::JumpTable { .. }))
        });
        assert!(has_jt, "dense 8-case 4-target switch must emit MInst::JumpTable");
        let enc = kfrc_cfg::encode_lowered_function(&opt_f);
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
        let v16_ty = types.intern(
            TypeShape::Array { element: u64_ty, length: 2 },
            Some(SizeAlign { size: 16, align: 16 }),
        );
        let abi = FunctionAbi {
            args: vec![PassMode::Pair],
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
        let (e0, l0) = f.push_extra(&[c0.0]);
        let zvec = f.append_inst(bb0, InstRec::new(Opcode::Simd128, AliasDomain::NONE, kfrc_body::Simd128Op::Splat8.to_payload(), e0, l0), v16_ty, ValueFact::Unknown);
        let (e1, l1) = f.push_extra(&[p_v.0, zvec.0]);
        let cmp = f.append_inst(bb0, InstRec::new(Opcode::Simd128, AliasDomain::NONE, kfrc_body::Simd128Op::CmpLtS8.to_payload(), e1, l1), v16_ty, ValueFact::Unknown);
        let (e2, l2) = f.push_extra(&[cmp.0]);
        let mask = f.append_inst(bb0, InstRec::new(Opcode::Simd128, AliasDomain::NONE, kfrc_body::Simd128Op::Bitmask8.to_payload(), e2, l2), u64_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(mask));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let simd_ops: Vec<kfrc_body::Simd128Op> = opt_f.blocks.iter().flat_map(|b| b.insts.iter()).filter_map(|&v| {
            let r = opt_f.inst(v);
            (!r.is_dead() && r.op == Opcode::Simd128).then(|| kfrc_cfg::ir::decode_simd128(r.aux))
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
        let lowered = lower_to_x86_64(&opt_f);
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
        let lowered = lower_to_x86_64(&opt_f);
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
        let lowered = lower_to_x86_64(&opt_f);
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
                && r.op == Opcode::Simd128
                && kfrc_cfg::ir::decode_simd128(r.aux) == kfrc_body::Simd128Op::PsadBw
        });
        assert!(has_psadbw, "auto-vectorized byte-sum must emit Simd128Op::PsadBw");
        let lowered = lower_to_x86_64(&opt_f);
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
fn test_wave_f_rotate_overflow_algebra_endian_and_decrement_unroll() {
    use kfrc_body::{
        BinaryOp, CastKind, FunctionAbi, FunnelDirection, IntegerIntrinsic, IntegerWidth,
        PassMode, RecordedTypes, SizeAlign, TyId, TypeShape,
    };
    use kfrc_cfg::alias::AliasDomain;
    use kfrc_cfg::codegen::encode::eval_machine;
    use kfrc_cfg::codegen::isel::MInst;
    use kfrc_cfg::eval::EvalValue;
    use kfrc_cfg::ir::{
        ConstData, Function, InstRec, JumpTarget, Opcode, Terminator, ValueFact,
        ValueId, encode_binop, encode_cast, inst_flags,
    };
    use kfrc_cfg::opt::forward::NoCallees;
    use kfrc_cfg::opt::{OptConfig, optimize_function};

    let empty = HashMap::default();
    let add_param = |f: &mut Function, ty: TyId| -> ValueId {
        let idx = f.param_values.len() as u32;
        let v = f.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0),
            ty,
            ValueFact::Unknown,
        );
        f.param_values.push(v);
        f.param_tys.push(ty);
        v
    };

    // 1. Hardware 32-bit `RotateImm` + `RotateCl` (`rorl`/`roll` via FunnelShift(x, x, amt))
    {
        let mut types = RecordedTypes::new();
        let u32_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W32,
                signed: false,
            },
            Some(SizeAlign { size: 4, align: 4 }),
        );
        let mut f = Function::new(
            "wave_f_rot32",
            FunctionAbi {
                args: vec![PassMode::Direct, PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            u32_ty,
            types,
        );
        let p_x = add_param(&mut f, u32_ty);
        let p_k = add_param(&mut f, u32_ty);
        let bb0 = f.new_block();
        let c7_id = f.add_const(ConstData::Scalar(7));
        let c7 = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c7_id.0, 0, 0),
            u32_ty,
            ValueFact::Const(7),
        );
        let fshr_id = f.add_intrinsic(IntegerIntrinsic::FunnelShift {
            direction: FunnelDirection::Right,
            amount_in_range: false,
        });
        let (s1, l1) = f.push_extra(&[p_x.0, p_x.0, c7.0]);
        let r1 = f.append_inst(
            bb0,
            InstRec::new(Opcode::IntIntrinsic, AliasDomain::NONE, fshr_id, s1, l1),
            u32_ty,
            ValueFact::Unknown,
        );
        let fshl_id = f.add_intrinsic(IntegerIntrinsic::FunnelShift {
            direction: FunnelDirection::Left,
            amount_in_range: false,
        });
        let (s2, l2) = f.push_extra(&[r1.0, r1.0, p_k.0]);
        let r2 = f.append_inst(
            bb0,
            InstRec::new(Opcode::IntIntrinsic, AliasDomain::NONE, fshl_id, s2, l2),
            u32_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(r2));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        let lowered = lower_to_x86_64(&opt_f);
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
        let i64_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed: true,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let tup_ty = types.intern(
            TypeShape::Tuple(vec![i64_ty, bool_ty]),
            Some(SizeAlign { size: 16, align: 8 }),
        );
        let mut f = Function::new(
            "wave_f_i64_add_ovf",
            FunctionAbi {
                args: vec![PassMode::Direct, PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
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
        let chk = f.append_inst(bb0, crec, tup_ty, ValueFact::Unknown);
        let sum = f.append_inst(
            bb0,
            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, chk.0, 0),
            i64_ty,
            ValueFact::Unknown,
        );
        let ovf = f.append_inst(
            bb0,
            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, chk.0, 0),
            bool_ty,
            ValueFact::Unknown,
        );
        let c_sat_id = f.add_const(ConstData::Scalar(i64::MAX as u128));
        let c_sat = f.append_inst(
            bb0,
            InstRec::new(Opcode::Const, AliasDomain::NONE, c_sat_id.0, 0, 0),
            i64_ty,
            ValueFact::Const(i64::MAX as u64),
        );
        let sel = f.append_inst(
            bb0,
            InstRec::new(Opcode::Select, AliasDomain::NONE, ovf.0, c_sat.0, sum.0),
            i64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(sel));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        let lowered = lower_to_x86_64(&opt_f);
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
        let u8_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W8,
                signed: false,
            },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        let u32_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W32,
                signed: false,
            },
            Some(SizeAlign { size: 4, align: 4 }),
        );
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
        let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
        let mut f = Function::new(
            "wave_f_endian_be32",
            FunctionAbi {
                args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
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
                let cid = f.add_const(ConstData::Scalar(u128::from(sh)));
                let cv = f.append_inst(
                    bb0,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                    u32_ty,
                    ValueFact::Const(sh),
                );
                f.append_inst(
                    bb0,
                    InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Shr), p_x.0, cv.0),
                    u32_ty,
                    ValueFact::Unknown,
                )
            };
            let b = f.append_inst(
                bb0,
                InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), shifted.0, 0),
                u8_ty,
                ValueFact::Unknown,
            );
            f.append_inst(
                bb0,
                InstRec::new(Opcode::Store, AliasDomain::unique(0), off, p_dst.0, b.0),
                unit_ty,
                ValueFact::Unknown,
            );
        }
        // Load little-endian u32 from disjoint `p_src[0..4]`.
        let mut acc: Option<ValueId> = None;
        for (off, sh) in [(0u32, 0u64), (1, 8), (2, 16), (3, 24)] {
            let ld = f.append_inst(
                bb0,
                InstRec::new(Opcode::Load, AliasDomain::unique(1), off, p_src.0, 0),
                u8_ty,
                ValueFact::Unknown,
            );
            let ext = f.append_inst(
                bb0,
                InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), ld.0, 0),
                u32_ty,
                ValueFact::Unknown,
            );
            let term = if sh == 0 {
                ext
            } else {
                let cid = f.add_const(ConstData::Scalar(u128::from(sh)));
                let cv = f.append_inst(
                    bb0,
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                    u32_ty,
                    ValueFact::Const(sh),
                );
                f.append_inst(
                    bb0,
                    InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Shl), ext.0, cv.0),
                    u32_ty,
                    ValueFact::Unknown,
                )
            };
            acc = Some(match acc {
                None => term,
                Some(prev) => f.append_inst(
                    bb0,
                    InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitOr), prev.0, term.0),
                    u32_ty,
                    ValueFact::Unknown,
                ),
            });
        }
        f.blocks[bb0.index()].term = Terminator::Return(acc);

        let (opt_f, stats) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        assert_eq!(stats.idioms.endian_stores_combined, 1, "4-byte BE store must combine");
        assert_eq!(stats.idioms.endian_loads_combined, 1, "4-byte LE load must combine");
        let _lowered = lower_to_x86_64(&opt_f);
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
        let u64_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W64,
                signed: false,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let mut f = Function::new(
            "wave_f_dec_unroll",
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            u64_ty,
            types,
        );
        let p_x = add_param(&mut f, u64_ty);
        let bb0 = f.new_block();
        let bb_loop = f.new_block();
        let bb_exit = f.new_block();
        let c4_id = f.add_const(ConstData::Scalar(4));
        let c4 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c4_id.0, 0, 0), u64_ty, ValueFact::Const(4));
        let c1_id = f.add_const(ConstData::Scalar(1));
        let c1 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0), u64_ty, ValueFact::Const(1));
        let e0 = f.push_edge_args(&[p_x, c4]);
        f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget { block: bb_loop, args: e0 });

        let acc = f.add_block_param(bb_loop, u64_ty);
        let iv = f.add_block_param(bb_loop, u64_ty);
        let iv_next = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Sub), iv.0, c1.0), u64_ty, ValueFact::Unknown);
        let acc_next = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), acc.0, iv_next.0), u64_ty, ValueFact::Unknown);
        let cond = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Gt), iv_next.0, c1.0), bool_ty, ValueFact::Unknown);
        let eb = f.push_edge_args(&[acc_next, iv_next]);
        let ee = f.push_edge_args(&[acc_next]);
        f.blocks[bb_loop.index()].term = Terminator::Branch {
            cond,
            then_target: JumpTarget { block: bb_loop, args: eb },
            else_target: JumpTarget { block: bb_exit, args: ee },
        };
        let out_v = f.add_block_param(bb_exit, u64_ty);
        f.blocks[bb_exit.index()].term = Terminator::Return(Some(out_v));

        let (opt_f, stats) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        assert!(stats.loops.loops_unrolled >= 1, "decrementing (1..4).rev() loop must fully unroll");
        assert!(!opt_f.has_loops, "unrolled decrementing loop must leave 0 loops");
        let lowered = lower_to_x86_64(&opt_f);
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
        CalleeDecl, CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32,
        Terminator, ValueFact, ValueId, encode_binop, encode_cast,
    };
    use kfrc_cfg::opt::forward::{CalleeProvider, NoCallees};
    use kfrc_cfg::opt::{OptConfig, optimize_function};
    use kfrc_cfg::summary::{FastExitCmp, FastExitRhs, FunctionSummary};

    let empty = HashMap::default();
    let add_param = |f: &mut Function, ty: TyId| -> ValueId {
        let idx = f.param_values.len() as u32;
        let v = f.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0),
            ty,
            ValueFact::Unknown,
        );
        f.param_values.push(v);
        f.param_tys.push(ty);
        v
    };

    // 1. Universal 32B Function Alignment + Lightweight Shrink-Wrapping
    {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let mut f = Function::new(
            "wave_f3_shrinkwrap",
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            u64_ty,
            types,
        );
        let p_x = add_param(&mut f, u64_ty);
        let bb0 = f.new_block();
        let bb_fast = f.new_block();
        let bb_slow = f.new_block();
        let c0_id = f.add_const(ConstData::Scalar(0));
        let c0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0), u64_ty, ValueFact::Const(0));
        let is_zero = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), p_x.0, c0.0), bool_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Branch {
            cond: is_zero,
            then_target: JumpTarget { block: bb_fast, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_slow, args: RangeU32::EMPTY },
        };
        let c42_id = f.add_const(ConstData::Scalar(42));
        let c42 = f.append_inst(bb_fast, InstRec::new(Opcode::Const, AliasDomain::NONE, c42_id.0, 0, 0), u64_ty, ValueFact::Const(42));
        f.blocks[bb_fast.index()].term = Terminator::Return(Some(c42));

        let callee_id = f.add_callee(CalleeDecl {
            symbol: "ext_slow_work".to_owned(),
            abi: FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        });
        let (es, el) = f.push_extra(&[p_x.0]);
        let call_r = f.append_inst(bb_slow, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, callee_id.0, es, el), u64_ty, ValueFact::Unknown);
        let sum = f.append_inst(bb_slow, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), call_r.0, p_x.0), u64_ty, ValueFact::Unknown);
        f.blocks[bb_slow.index()].term = Terminator::Return(Some(sum));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        let lowered = lower_to_x86_64(&opt_f);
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
        let u8_ty = types.intern(TypeShape::Int { width: IntegerWidth::W8, signed: false }, Some(SizeAlign { size: 1, align: 1 }));
        let u64_ty = types.intern(TypeShape::Int { width: IntegerWidth::W64, signed: false }, Some(SizeAlign { size: 8, align: 8 }));
        let mut f = Function::new(
            "wave_f3_demanded_bits",
            FunctionAbi {
                args: vec![PassMode::Direct, PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            u8_ty,
            types,
        );
        let p_x = add_param(&mut f, u64_ty);
        let p_y = add_param(&mut f, u64_ty);
        let bb0 = f.new_block();
        let cff_id = f.add_const(ConstData::Scalar(0xff));
        let cff = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, cff_id.0, 0, 0), u64_ty, ValueFact::Const(0xff));
        let c8_id = f.add_const(ConstData::Scalar(8));
        let c8 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c8_id.0, 0, 0), u64_ty, ValueFact::Const(8));
        let masked = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitAnd), p_x.0, cff.0), u64_ty, ValueFact::Unknown);
        let hi_sh = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Shl), p_y.0, c8.0), u64_ty, ValueFact::Unknown);
        let combined = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitOr), masked.0, hi_sh.0), u64_ty, ValueFact::Unknown);
        let trunc = f.append_inst(bb0, InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), combined.0, 0), u8_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(trunc));

        let (opt_f, stats) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        assert!(stats.idioms.demanded_bits_simplified >= 2, "DemandedBits must eliminate dead BitOr(y<<8) and redundant & 0xff");
        let lowered = lower_to_x86_64(&opt_f);
        for &(x, y) in &[(0x1234_5678u64, 0xdead_beefu64), (0xff, 0x11), (0x00, 0xffff)] {
            let want = x & 0xff;
            let got_mc = eval_machine(&lowered.mfunc, &[x, y]).unwrap().0;
            assert_eq!(got_mc, want);
        }
    }

    // 3. Straight-Line Full-Overwrite DSE (positive + negative with intervening Load)
    {
        let mut types = RecordedTypes::new();
        let u8_ty = types.intern(TypeShape::Int { width: IntegerWidth::W8, signed: false }, Some(SizeAlign { size: 1, align: 1 }));
        let u32_ty = types.intern(TypeShape::Int { width: IntegerWidth::W32, signed: false }, Some(SizeAlign { size: 4, align: 4 }));
        let arr_ty = types.intern(TypeShape::Array { element: u8_ty, length: 4 }, Some(SizeAlign { size: 4, align: 1 }));
        let ptr_ty = types.intern(TypeShape::PlaceAddress { pointee: arr_ty }, Some(SizeAlign { size: 8, align: 8 }));
        let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
        let mut f = Function::new(
            "wave_f3_dse",
            FunctionAbi {
                args: vec![PassMode::Direct, PassMode::Direct],
                ret: PassMode::Ignore,
                c_variadic: false,
            },
            unit_ty,
            types,
        );
        let p_dst = add_param(&mut f, ptr_ty);
        let p_x = add_param(&mut f, u32_ty);
        let bb0 = f.new_block();
        let caa_id = f.add_const(ConstData::Scalar(0xaa));
        let caa = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, caa_id.0, 0, 0), u8_ty, ValueFact::Const(0xaa));
        f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::unique(0), 1, p_dst.0, caa.0), unit_ty, ValueFact::Unknown);
        f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::unique(0), 0, p_dst.0, p_x.0), unit_ty, ValueFact::Unknown);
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
        let u8_ty = types.intern(TypeShape::Int { width: IntegerWidth::W8, signed: false }, Some(SizeAlign { size: 1, align: 1 }));
        let u64_ty = types.intern(TypeShape::Int { width: IntegerWidth::W64, signed: false }, Some(SizeAlign { size: 8, align: 8 }));
        let ptr_ty = types.intern(TypeShape::PlaceAddress { pointee: u8_ty }, Some(SizeAlign { size: 8, align: 8 }));
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
        let mut f = Function::new(
            "wave_f3_loop_memcpy",
            FunctionAbi {
                args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
                ret: PassMode::Ignore,
                c_variadic: false,
            },
            unit_ty,
            types,
        );
        let p_dst = add_param(&mut f, ptr_ty);
        let p_src = add_param(&mut f, ptr_ty);
        let p_n = add_param(&mut f, u64_ty);
        let bb0 = f.new_block();
        let bb_loop = f.new_block();
        let bb_exit = f.new_block();
        let c0_id = f.add_const(ConstData::Scalar(0));
        let c0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0), u64_ty, ValueFact::Const(0));
        let c1_id = f.add_const(ConstData::Scalar(1));
        let c1 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0), u64_ty, ValueFact::Const(1));
        let nz = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Gt), p_n.0, c0.0), bool_ty, ValueFact::Unknown);
        let e_init = f.push_edge_args(&[c0]);
        f.blocks[bb0.index()].term = Terminator::Branch {
            cond: nz,
            then_target: JumpTarget { block: bb_loop, args: e_init },
            else_target: JumpTarget { block: bb_exit, args: RangeU32::EMPTY },
        };
        let iv = f.add_block_param(bb_loop, u64_ty);
        let sp = f.append_inst(bb_loop, InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, 1, p_src.0, iv.0), ptr_ty, ValueFact::NonNull);
        let dp = f.append_inst(bb_loop, InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, 1, p_dst.0, iv.0), ptr_ty, ValueFact::NonNull);
        let b = f.append_inst(bb_loop, InstRec::new(Opcode::Load, AliasDomain::unique(1), 0, sp.0, 0), u8_ty, ValueFact::Unknown);
        f.append_inst(bb_loop, InstRec::new(Opcode::Store, AliasDomain::unique(0), 0, dp.0, b.0), unit_ty, ValueFact::Unknown);
        let iv_next = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), iv.0, c1.0), u64_ty, ValueFact::Unknown);
        let cond = f.append_inst(bb_loop, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), iv_next.0, p_n.0), bool_ty, ValueFact::Unknown);
        let e_back = f.push_edge_args(&[iv_next]);
        f.blocks[bb_loop.index()].term = Terminator::Branch {
            cond,
            then_target: JumpTarget { block: bb_loop, args: e_back },
            else_target: JumpTarget { block: bb_exit, args: RangeU32::EMPTY },
        };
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
        let u64_ty = types.intern(TypeShape::Int { width: IntegerWidth::W64, signed: false }, Some(SizeAlign { size: 8, align: 8 }));
        let slice_ty = types.intern(TypeShape::Tuple(vec![u64_ty, u64_ty]), Some(SizeAlign { size: 16, align: 8 }));
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let mut callee = Function::new(
            "slow_parse_len8",
            FunctionAbi {
                args: vec![PassMode::Pair],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            u64_ty,
            types.clone(),
        );
        let p_slice = add_param(&mut callee, slice_ty);
        let bb0 = callee.new_block();
        let bb_fast = callee.new_block();
        let bb_slow = callee.new_block();
        let len = callee.append_inst(bb0, InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, p_slice.0, 0), u64_ty, ValueFact::Unknown);
        let c8_id = callee.add_const(ConstData::Scalar(8));
        let c8 = callee.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c8_id.0, 0, 0), u64_ty, ValueFact::Const(8));
        let ne8 = callee.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Ne), len.0, c8.0), bool_ty, ValueFact::Unknown);
        callee.blocks[bb0.index()].term = Terminator::Branch {
            cond: ne8,
            then_target: JumpTarget { block: bb_fast, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_slow, args: RangeU32::EMPTY },
        };
        let c0_id = callee.add_const(ConstData::Scalar(0));
        let c0 = callee.append_inst(bb_fast, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0), u64_ty, ValueFact::Const(0));
        callee.blocks[bb_fast.index()].term = Terminator::Return(Some(c0));
        let ext_id = callee.add_callee(CalleeDecl {
            symbol: "ext_parse_body".to_owned(),
            abi: FunctionAbi { args: vec![PassMode::Pair], ret: PassMode::Direct, c_variadic: false },
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        });
        let (es, el) = callee.push_extra(&[p_slice.0]);
        let r = callee.append_inst(bb_slow, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, ext_id.0, es, el), u64_ty, ValueFact::Unknown);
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
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            u64_ty,
            types,
        );
        let p_ptr = add_param(&mut caller, u64_ty);
        let cbb0 = caller.new_block();
        let c3_id = caller.add_const(ConstData::Scalar(3));
        let c3 = caller.append_inst(cbb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c3_id.0, 0, 0), u64_ty, ValueFact::Const(3));
        let packed = caller.append_inst(cbb0, InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, p_ptr.0, c3.0), slice_ty, ValueFact::Unknown);
        let cid = caller.add_callee(CalleeDecl {
            symbol: "slow_parse_len8".to_owned(),
            abi: FunctionAbi { args: vec![PassMode::Pair], ret: PassMode::Direct, c_variadic: false },
            calling_conv: CallingConv::SysV,
            atomic_kind: None,
        });
        let (cs, cl) = caller.push_extra(&[packed.0]);
        let res = caller.append_inst(cbb0, InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, cid.0, cs, cl), u64_ty, ValueFact::Unknown);
        caller.blocks[cbb0.index()].term = Terminator::Return(Some(res));

        let provider = SummaryOnlyProvider { summary };
        let (opt_caller, _) = optimize_function(caller, &provider, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_caller).unwrap();
        let has_call = opt_caller.blocks.iter().flat_map(|b| b.insts.iter()).any(|&v| !opt_caller.inst(v).is_dead() && opt_caller.inst(v).op == Opcode::Call);
        assert!(!has_call, "FastExitRule must statically elide non-inlined call when len=3 != 8");
        let lowered = lower_to_x86_64(&opt_caller);
        assert_eq!(eval_machine(&lowered.mfunc, &[0x1000]).unwrap().0, 0);
    }
}

#[test]
fn test_wave_f4_realworld_ripgrep_soundness_regressions() {
    use kfrc_body::CastKind;
    use kfrc_cfg::codegen::isel::MInst;
    use kfrc_cfg::ir::{StackSlotDecl, ValueId, encode_cast};

    let add_param = |f: &mut Function, ty: kfrc_body::TyId| -> ValueId {
        let idx = f.param_values.len() as u32;
        let v = f.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0),
            ty,
            ValueFact::Unknown,
        );
        f.param_values.push(v);
        f.param_tys.push(ty);
        v
    };

    // 1. `Eq(isize [0..1], 1) -> bool` stored into byte `+0` of a struct MUST keep `bool` (1B)
    //    width so it NEVER emits an 8-byte `movq` clobbering adjacent struct fields (`+1..+7`).
    {
        let mut types = RecordedTypes::new();
        let u32_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W32, signed: false },
            Some(SizeAlign { size: 4, align: 4 }),
        );
        let isize_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::Pointer, signed: true },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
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
            FunctionAbi { args: vec![PassMode::Direct], ret: PassMode::Direct, c_variadic: false },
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
        let sa = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(s0.0), s0.0, 0, 0), ptr_slot_ty, ValueFact::NonNull);
        let p1 = f.append_inst(bb0, InstRec::new(Opcode::FieldAddr, AliasDomain::local(s0.0), 1, sa.0, 0), ptr_bool_ty, ValueFact::NonNull);
        let c_true_id = f.add_const(ConstData::Scalar(1));
        let c_true = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c_true_id.0, 0, 0), bool_ty, ValueFact::Const(1));
        f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(s0.0), 0, p1.0, c_true.0), unit_ty, ValueFact::Unknown);

        // Compute `disc: isize = Cast(p_in != 1_000_000_000)` then `yes: bool = Eq(disc, 1_isize)`.
        let c1e9_id = f.add_const(ConstData::Scalar(1_000_000_000));
        let c1e9 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c1e9_id.0, 0, 0), u32_ty, ValueFact::Const(1_000_000_000));
        let ne_v = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Ne), p_in.0, c1e9.0), bool_ty, ValueFact::UnsignedRange { min: 0, max: 1 });
        let disc = f.append_inst(bb0, InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), ne_v.0, 0), isize_ty, ValueFact::UnsignedRange { min: 0, max: 1 });
        let c1_id = f.add_const(ConstData::Scalar(1));
        let c1 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0), isize_ty, ValueFact::Const(1));
        let yes = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), disc.0, c1.0), bool_ty, ValueFact::Unknown);
        // Store `yes` at byte 0; must NOT clobber byte 1 (`c_true`)!
        f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(s0.0), 0, sa.0, yes.0), unit_ty, ValueFact::Unknown);
        // Escape slot via opaque read of byte 1 & byte 0.
        let b0 = f.append_inst(bb0, InstRec::new(Opcode::Load, AliasDomain::local(s0.0), 0, sa.0, 0), bool_ty, ValueFact::Unknown);
        let b1 = f.append_inst(bb0, InstRec::new(Opcode::Load, AliasDomain::local(s0.0), 0, p1.0, 0), bool_ty, ValueFact::Unknown);
        let b0_64 = f.append_inst(bb0, InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), b0.0, 0), u64_ty, ValueFact::Unknown);
        let b1_64 = f.append_inst(bb0, InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), b1.0, 0), u64_ty, ValueFact::Unknown);
        let c8_id = f.add_const(ConstData::Scalar(8));
        let c8 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c8_id.0, 0, 0), u64_ty, ValueFact::Const(8));
        let hi = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Shl), b1_64.0, c8.0), u64_ty, ValueFact::Unknown);
        let res = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitOr), b0_64.0, hi.0), u64_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(res));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let lowered = lower_to_x86_64(&opt_f);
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
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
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
            FunctionAbi {
                args: vec![PassMode::Direct, PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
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

        let src_a = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(s_src.0), s_src.0, 0, 0), ptr_enum, ValueFact::NonNull);
        let dst_a = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(s_dst.0), s_dst.0, 0, 0), ptr_enum, ValueFact::NonNull);
        f.blocks[bb0.index()].term = Terminator::Branch {
            cond: p_is_switch,
            then_target: JumpTarget { block: bb_sw, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_val, args: RangeU32::EMPTY },
        };

        // Branch 1: Switch(true) stores `bool` at +8.
        let sw_p8 = f.append_inst(bb_sw, InstRec::new(Opcode::FieldAddr, AliasDomain::local(s_src.0), 8, src_a.0, 0), ptr_bool, ValueFact::NonNull);
        let ct_id = f.add_const(ConstData::Scalar(1));
        let ct = f.append_inst(bb_sw, InstRec::new(Opcode::Const, AliasDomain::NONE, ct_id.0, 0, 0), bool_ty, ValueFact::Const(1));
        f.append_inst(bb_sw, InstRec::new(Opcode::Store, AliasDomain::local(s_src.0), 0, sw_p8.0, ct.0), unit_ty, ValueFact::Unknown);
        f.blocks[bb_sw.index()].term = Terminator::Goto(JumpTarget { block: bb_join, args: RangeU32::EMPTY });

        // Branch 2: Value(ptr) stores 64-bit heap pointer at +8.
        let val_p8 = f.append_inst(bb_val, InstRec::new(Opcode::FieldAddr, AliasDomain::local(s_src.0), 8, src_a.0, 0), ptr_u64, ValueFact::NonNull);
        f.append_inst(bb_val, InstRec::new(Opcode::Store, AliasDomain::local(s_src.0), 0, val_p8.0, p_ptr.0), unit_ty, ValueFact::Unknown);
        f.blocks[bb_val.index()].term = Terminator::Goto(JumpTarget { block: bb_join, args: RangeU32::EMPTY });

        // Join: untyped 24-byte `CopyBytes(dst, src, 24)` then read u64 at `dst + 8`.
        let c24_id = f.add_const(ConstData::Scalar(24));
        let c24 = f.append_inst(bb_join, InstRec::new(Opcode::Const, AliasDomain::NONE, c24_id.0, 0, 0), u64_ty, ValueFact::Const(24));
        let (cs, cl) = f.push_extra(&[dst_a.0, src_a.0, c24.0]);
        f.append_inst(bb_join, InstRec::new(Opcode::CopyBytes, AliasDomain::NONE, 1, cs, cl), unit_ty, ValueFact::Unknown);
        let dst_p8 = f.append_inst(bb_join, InstRec::new(Opcode::FieldAddr, AliasDomain::local(s_dst.0), 8, dst_a.0, 0), ptr_u64, ValueFact::NonNull);
        let out_v = f.append_inst(bb_join, InstRec::new(Opcode::Load, AliasDomain::local(s_dst.0), 0, dst_p8.0, 0), u64_ty, ValueFact::Unknown);
        f.blocks[bb_join.index()].term = Terminator::Return(Some(out_v));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let lowered = lower_to_x86_64(&opt_f);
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
        let u8_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W8, signed: false },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
        let ptr_u8 = types.intern(
            TypeShape::PlaceAddress { pointee: u8_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );

        let mut f = Function::new(
            "mem2reg_option_bool_niche_not_folded",
            FunctionAbi { args: vec![PassMode::Direct], ret: PassMode::Direct, c_variadic: false },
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

        let sa = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(s0.0), s0.0, 0, 0), ptr_u8, ValueFact::NonNull);
        f.blocks[bb0.index()].term = Terminator::Branch {
            cond: p_none,
            then_target: JumpTarget { block: bb_none, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_some, args: RangeU32::EMPTY },
        };
        let c1_id = f.add_const(ConstData::Scalar(1));
        let c1 = f.append_inst(bb_some, InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0), bool_ty, ValueFact::Const(1));
        f.append_inst(bb_some, InstRec::new(Opcode::Store, AliasDomain::local(s0.0), 0, sa.0, c1.0), unit_ty, ValueFact::Unknown);
        f.blocks[bb_some.index()].term = Terminator::Goto(JumpTarget { block: bb_join, args: RangeU32::EMPTY });

        let c2_id = f.add_const(ConstData::Scalar(2));
        let c2 = f.append_inst(bb_none, InstRec::new(Opcode::Const, AliasDomain::NONE, c2_id.0, 0, 0), u8_ty, ValueFact::Const(2));
        f.append_inst(bb_none, InstRec::new(Opcode::Store, AliasDomain::local(s0.0), 0, sa.0, c2.0), unit_ty, ValueFact::Unknown);
        f.blocks[bb_none.index()].term = Terminator::Goto(JumpTarget { block: bb_join, args: RangeU32::EMPTY });

        let loaded = f.append_inst(bb_join, InstRec::new(Opcode::Load, AliasDomain::local(s0.0), 0, sa.0, 0), u8_ty, ValueFact::Unknown);
        let c2j_id = f.add_const(ConstData::Scalar(2));
        let c2j = f.append_inst(bb_join, InstRec::new(Opcode::Const, AliasDomain::NONE, c2j_id.0, 0, 0), u8_ty, ValueFact::Const(2));
        let is_none = f.append_inst(bb_join, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), loaded.0, c2j.0), bool_ty, ValueFact::Unknown);
        let res = f.append_inst(bb_join, InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), is_none.0, 0), u64_ty, ValueFact::Unknown);
        f.blocks[bb_join.index()].term = Terminator::Return(Some(res));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let lowered = lower_to_x86_64(&opt_f);
        assert_eq!(eval_machine(&lowered.mfunc, &[1]).unwrap().0, 1, "Option<bool>::None (2) must compare equal to 2");
        assert_eq!(eval_machine(&lowered.mfunc, &[0]).unwrap().0, 0, "Option<bool>::Some(true) (1) must compare not-equal to 2");
    }
}

#[test]
fn test_p0_soundness_regressions_shape_key_canon_view_heap_and_eval() {
    use kfrc_body::fx_hash::HashMap;
    use kfrc_cfg::summary::{ShapeKey, merge_parameterized_functions};

    // 1. ShapeKey::compute must distinguish ConstData::SymbolAddress with different symbol names or addends.
    let build_sym_const_fn = |fn_name: &str, target_sym: &str, addend: i64| -> Function {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            fn_name,
            FunctionAbi { args: vec![], ret: PassMode::Direct, c_variadic: false },
            u64_ty,
            types,
        );
        let bb0 = f.new_block();
        let sid = f.intern_symbol(target_sym);
        let cid = f.add_const(ConstData::SymbolAddress { symbol: sid, addend });
        let v = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0), u64_ty, ValueFact::NonNull);
        f.blocks[bb0.index()].term = Terminator::Return(Some(v));
        f
    };
    let fa = build_sym_const_fn("sym_a", "STATIC_A", 0);
    let fb = build_sym_const_fn("sym_b", "STATIC_B", 0);
    let fc = build_sym_const_fn("sym_a_off", "STATIC_A", 16);
    assert_ne!(ShapeKey::compute(&fa), ShapeKey::compute(&fb), "distinct SymbolAddress targets must have distinct ShapeKey");
    assert_ne!(ShapeKey::compute(&fa), ShapeKey::compute(&fc), "distinct SymbolAddress addends must have distinct ShapeKey");

    // 2. CanonView / merge_parameterized_functions must NOT merge distinct IntIntrinsics
    //    (e.g. ByteSwap vs BitReverse) and MUST keep `deref_args` in sync when merging valid groups.
    let build_intr_fn = |fn_name: &str, intr: kfrc_body::IntegerIntrinsic| -> Function {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            fn_name,
            FunctionAbi { args: vec![PassMode::Direct], ret: PassMode::Direct, c_variadic: false },
            u64_ty,
            types,
        );
        let p0 = f.add_param(u64_ty, ValueFact::Unknown, 8);
        let bb0 = f.new_block();
        let mut cur = p0;
        for _ in 0..12 {
            let iid = f.add_intrinsic(intr.clone());
            let (s, l) = f.push_extra(&[cur.0]);
            cur = f.append_inst(bb0, InstRec::new(Opcode::IntIntrinsic, AliasDomain::NONE, iid, s, l), u64_ty, ValueFact::Unknown);
        }
        f.blocks[bb0.index()].term = Terminator::Return(Some(cur));
        f
    };
    let mut intr_map = HashMap::default();
    intr_map.insert("bswap_fn".to_string(), build_intr_fn("bswap_fn", kfrc_body::IntegerIntrinsic::ByteSwap));
    intr_map.insert("bitrev_fn".to_string(), build_intr_fn("bitrev_fn", kfrc_body::IntegerIntrinsic::BitReverse));
    let merged_intr = merge_parameterized_functions(
        &intr_map,
        &["bswap_fn".to_string(), "bitrev_fn".to_string()],
    );
    assert!(merged_intr.is_empty(), "ByteSwap and BitReverse must NEVER merge in merge_parameterized_functions");

    // Verify valid parameterized merge with non-empty `deref_args` passes `verify_function_strict`!
    let build_mergeable_fn = |fn_name: &str, k: u128| -> Function {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            fn_name,
            FunctionAbi { args: vec![PassMode::Direct], ret: PassMode::Direct, c_variadic: false },
            u64_ty,
            types,
        );
        let p0 = f.add_param(u64_ty, ValueFact::Unknown, 8);
        let bb0 = f.new_block();
        let cid = f.add_const(ConstData::Scalar(k));
        let ck = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0), u64_ty, ValueFact::Const(k as u64));
        let mut cur = p0;
        for _ in 0..28 {
            cur = f.append_inst(
                bb0,
                InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), cur.0, ck.0),
                u64_ty,
                ValueFact::Unknown,
            );
        }
        f.blocks[bb0.index()].term = Terminator::Return(Some(cur));
        f
    };
    let mut merge_map = HashMap::default();
    merge_map.insert("m_a".to_string(), build_mergeable_fn("m_a", 111));
    merge_map.insert("m_b".to_string(), build_mergeable_fn("m_b", 222));
    let merged_ok = merge_parameterized_functions(&merge_map, &["m_a".to_string(), "m_b".to_string()]);
    assert_eq!(merged_ok.len(), 1, "expected 1 merged group for parameterized add functions");
    kfrc_cfg::verify::verify_function_strict(&merged_ok[0].helper)
        .expect("merged helper with deref_args must pass verify_function_strict");

    // 3. `eval::mask_or_sext` handles `bits == 0` without shift overflow.
    assert_eq!(kfrc_cfg::eval::mask_or_sext(0xdeadbeef, 0, false), 0);
    assert_eq!(kfrc_cfg::eval::mask_or_sext(0xdeadbeef, 0, true), 0);

    // 4. `build_function` assigns distinct `AliasDomain::unique(...)` IDs to distinct `HeapAlloc`s.
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern(
        TypeShape::Int { width: IntegerWidth::W64, signed: false },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_u8_ty = types.intern(
        TypeShape::RawPointer { pointee: u64_ty, mutability: Mutability::Mut },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let fn_ty = types.intern(TypeShape::Other { name: "__rust_alloc".into() }, Some(SizeAlign { size: 0, align: 1 }));
    let abi = FunctionAbi { args: vec![], ret: PassMode::Direct, c_variadic: false };
    let mut bb = BodyBuilder::new("two_allocs", abi, types);
    bb.add_local(LocalDecl { ty: u64_ty, mutability: Mutability::Mut, name: None });
    bb.add_local(LocalDecl { ty: ptr_u8_ty, mutability: Mutability::Mut, name: None });
    bb.add_local(LocalDecl { ty: ptr_u8_ty, mutability: Mutability::Mut, name: None });
    bb.set_arg_count(0);
    let c_sz = bb.add_constant(Constant { ty: u64_ty, kind: ConstantKind::Scalar(16) });
    let c_al = bb.add_constant(Constant { ty: u64_ty, kind: ConstantKind::Scalar(8) });
    let c_alloc = bb.add_constant(Constant {
        ty: fn_ty,
        kind: ConstantKind::Function(Callee::Intrinsic {
            name: "__rust_alloc".into(),
        }),
    });
    bb.finish_block(
        BodyTerm::Call {
            callee: Operand::Constant(c_alloc),
            args: vec![Operand::Constant(c_sz), Operand::Constant(c_al)],
            destination: Place::local(LocalId(1)),
            target: Some(BodyBlockId(1)),
            unwind: kfrc_body::UnwindAction::Unreachable,
        },
        false,
    );
    bb.finish_block(
        BodyTerm::Call {
            callee: Operand::Constant(c_alloc),
            args: vec![Operand::Constant(c_sz), Operand::Constant(c_al)],
            destination: Place::local(LocalId(2)),
            target: Some(BodyBlockId(2)),
            unwind: kfrc_body::UnwindAction::Unreachable,
        },
        false,
    );
    bb.push_statement(StatementKind::Assign(
        Place::local(LocalId(0)),
        Rvalue::Cast(
            kfrc_body::CastKind::PtrToPtr,
            Operand::Copy(Place::local(LocalId(1))),
            u64_ty,
        ),
    ));
    bb.finish_block(BodyTerm::Return, false);
    let body = bb.finish();
    let built = kfrc_cfg::build::build_function(&body).unwrap();
    let alloc_domains: Vec<AliasDomain> = built
        .insts
        .iter()
        .filter(|r| !r.is_dead() && r.op == Opcode::HeapAlloc)
        .map(|r| r.alias)
        .collect();
    assert_eq!(alloc_domains.len(), 2);
    assert_ne!(alloc_domains[0], alloc_domains[1], "distinct HeapAllocs must receive distinct unique AliasDomains");
}

#[test]
fn test_wave_f6_r11_aliasing_and_shared_types_overlay() {
    use kfrc_body::fx_hash::HashMap;
    use kfrc_body::{CastKind, EnumLayout, FieldLayout, TagEncoding};
    use kfrc_cfg::codegen::encode::encode_x86_64;
    use kfrc_cfg::codegen::isel::{AluOp, MBlock, MFunc, MInst, PReg, Reg};
    use kfrc_cfg::ir::ValueId;
    use std::sync::Arc;

    let add_param = |f: &mut Function, ty: TyId| -> ValueId {
        let idx = f.param_values.len() as u32;
        let v = f.alloc_inst(
            InstRec::new(Opcode::Param, AliasDomain::NONE, idx, 0, 0),
            ty,
            ValueFact::Unknown,
        );
        f.param_values.push(v);
        f.param_tys.push(ty);
        v
    };

    // 1. Shared-base `Arc<RecordedTypes>` overlay: verify niche enum (`Option<&u8>`) lowering,
    //    overlay `intern_shape` (no TyId collision with base!), and machine execution.
    {
        let mut base = RecordedTypes::new();
        let u8_ty = base.intern(
            TypeShape::Int { width: IntegerWidth::W8, signed: false },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        let u64_ty = base.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = base.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let ptr_u8 = base.intern(
            TypeShape::PlaceAddress { pointee: u8_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let opt_ptr = base.intern(
            TypeShape::Adt { name: "Option<&u8>".into() },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        base.enums.insert(
            opt_ptr,
            EnumLayout {
                tag: Some(FieldLayout { ty: u64_ty, offset: 0 }),
                encoding: TagEncoding::Niche {
                    untagged_variant: 1,
                    niche_variants: 0..=0,
                    niche_start: 0,
                },
            },
        );
        base.record_semantic_enum(opt_ptr, vec![0, 1]);
        base.record_aggregate(
            opt_ptr,
            AggregateLayout {
                fields: vec![],
                variants: vec![vec![], vec![FieldLayout { ty: ptr_u8, offset: 0 }]],
            },
        );
        let base_arc = Arc::new(base);
        let mut overlay = RecordedTypes::with_base(Arc::clone(&base_arc));
        let new_ty = overlay.intern_shape(TypeShape::PlaceAddress { pointee: u64_ty });
        assert!(new_ty.0 >= overlay.base_len());
        assert!(overlay.enum_layout(opt_ptr).is_some());

        let mut f = Function::new(
            "shared_base_niche_option",
            FunctionAbi {
                args: vec![PassMode::Direct, PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            u64_ty,
            overlay,
        );
        let p_is_some = add_param(&mut f, bool_ty);
        let p_val = add_param(&mut f, ptr_u8);
        let bb0 = f.new_block();
        let bb_some = f.new_block();
        let bb_none = f.new_block();
        let bb_join = f.new_block();
        let opt_param = f.add_block_param(bb_join, opt_ptr);

        f.blocks[bb0.index()].term = Terminator::Branch {
            cond: p_is_some,
            then_target: JumpTarget { block: bb_some, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_none, args: RangeU32::EMPTY },
        };
        let (s_some, l_some) = f.push_extra(&[p_val.0]);
        let v_some = f.append_inst(
            bb_some,
            InstRec::new(Opcode::MakeVariant, AliasDomain::NONE, 1, s_some, l_some),
            opt_ptr,
            ValueFact::KnownVariant(1),
        );
        let a_some = f.push_edge_args(&[v_some]);
        f.blocks[bb_some.index()].term = Terminator::Goto(JumpTarget { block: bb_join, args: a_some });

        let v_none = f.append_inst(
            bb_none,
            InstRec::new(Opcode::MakeVariant, AliasDomain::NONE, 0, 0, 0),
            opt_ptr,
            ValueFact::KnownVariant(0),
        );
        let a_none = f.push_edge_args(&[v_none]);
        f.blocks[bb_none.index()].term = Terminator::Goto(JumpTarget { block: bb_join, args: a_none });

        let disc = f.append_inst(
            bb_join,
            InstRec::new(Opcode::Discriminant, AliasDomain::NONE, 0, opt_param.0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        let payload = f.append_inst(
            bb_join,
            InstRec::new(Opcode::VariantPayload, AliasDomain::NONE, 1, opt_param.0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        let out = f.append_inst(
            bb_join,
            InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), disc.0, payload.0),
            u64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb_join.index()].term = Terminator::Return(Some(out));

        let (mut opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let _ = kfrc_cfg::abi::lower_layout(&mut opt_f, &HashMap::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let lowered = lower_to_x86_64(&opt_f);
        assert_eq!(eval_machine(&lowered.mfunc, &[1, 41]).unwrap().0, 42);
        assert_eq!(eval_machine(&lowered.mfunc, &[0, 41]).unwrap().0, 0);
    }

    // 2. `encode.rs` R11 aliasing regression: `AluRR(Sub)` / `AluOverflow(Sub)` / `ShrdImm` / `FloatToInt`
    {
        let mf = MFunc {
            symbol: "r11_alias_encode_check".into(),
            blocks: vec![MBlock {
                label: 0,
                insts: vec![
                    MInst::AluRR {
                        op: AluOp::Sub,
                        dst: Reg::Phys(PReg::R11),
                        lhs: Reg::Phys(PReg::Rsi),
                        rhs: Reg::Phys(PReg::R11),
                        is_32: false,
                    },
                    MInst::AluOverflow {
                        is_sub: true,
                        signed: false,
                        is_32: false,
                        dst: Reg::Phys(PReg::R11),
                        ovf: Reg::Phys(PReg::Rax),
                        lhs: Reg::Phys(PReg::Rdi),
                        rhs: Reg::Phys(PReg::R11),
                    },
                    MInst::ShrdImm {
                        dst: Reg::Phys(PReg::R11),
                        lo: Reg::Phys(PReg::Rdi),
                        hi: Reg::Phys(PReg::R11),
                        imm: 7,
                    },
                    MInst::FloatCastXmm {
                        kind: CastKind::FloatToInt,
                        src_bits: 64,
                        src_signed: true,
                        dst_bits: 64,
                        dst_signed: false,
                        dst: Reg::Phys(PReg::R11),
                        src: Reg::Phys(PReg::Rax),
                    },
                    MInst::Ret { ret_regs: Vec::new() },
                ],
                is_cold: false,
                loop_depth: 0,
                is_diverging: false,
            }],
            vreg_count: 0,
            vreg_classes: Vec::new(),
            remat_consts: HashMap::default(),
            reg_hints: HashMap::default(),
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
        };
        let enc = encode_x86_64(&mf);
        assert!(
            enc.bytes.windows(6).any(|w| w == [0x49, 0xF7, 0xDB, 0x49, 0x01, 0xF3]),
            "expected zero-scratch `neg r11; add r11, rsi` for Sub(d=r11, l=rsi, r=r11)"
        );
        assert!(
            !enc.bytes.windows(3).any(|w| w == [0x4D, 0x29, 0xDB]),
            "must NOT emit self-cancelling `sub r11, r11`"
        );
        assert!(
            enc.bytes.windows(5).any(|w| w == [0x49, 0x0F, 0xBA, 0xEB, 0x3F]),
            "expected `btsq $63, %r11` for unsigned u64 FloatToInt into R11"
        );
    }
}

#[test]
fn test_sha_aes_f16c_simd_encodings() {
    use kfrc_body::Simd128Op;
    use kfrc_cfg_x64::encode::encode_x86_64;
    use kfrc_cfg_x64::mir::{MBlock, MFunc, MInst};

    let mf = MFunc {
        symbol: "sha_aes_f16c_enc".to_owned(),
        blocks: vec![MBlock {
            label: 0,
            insts: vec![
                // sha256msg1 xmm0, xmm1 => 0F 38 CC C1
                MInst::Simd128Xmm { op: Simd128Op::Sha256Msg1, dst: 0, rhs: 1, bitmask_dst: None },
                // sha256msg2 xmm2, xmm3 => 0F 38 CD D3
                MInst::Simd128Xmm { op: Simd128Op::Sha256Msg2, dst: 2, rhs: 3, bitmask_dst: None },
                // sha256rnds2 xmm2, xmm1, xmm0 => 0F 38 CB D1
                MInst::Simd128Xmm { op: Simd128Op::Sha256Rnds2, dst: 2, rhs: 1, bitmask_dst: None },
                // sha1rnds4 xmm0, xmm1, 2 => 0F 3A CC C1 02
                MInst::Simd128Xmm { op: Simd128Op::Sha1Rnds4(2), dst: 0, rhs: 1, bitmask_dst: None },
                // sha1nexte xmm0, xmm1 => 0F 38 C8 C1
                MInst::Simd128Xmm { op: Simd128Op::Sha1NextE, dst: 0, rhs: 1, bitmask_dst: None },
                // aesenc xmm0, xmm1 => 66 0F 38 DC C1
                MInst::Simd128Xmm { op: Simd128Op::AesEnc, dst: 0, rhs: 1, bitmask_dst: None },
                // aeskeygenassist xmm0, xmm0, 0x01 => 66 0F 3A DF C0 01
                MInst::Simd128Xmm { op: Simd128Op::AesKeygenAssist(1), dst: 0, rhs: 0, bitmask_dst: None },
                // vcvtph2ps xmm0, xmm0 => C4 E2 79 13 C0
                MInst::Simd128Xmm { op: Simd128Op::VcvtPh2Ps, dst: 0, rhs: 0, bitmask_dst: None },
                // vcvtps2ph xmm0, xmm0, 0 => C4 E3 79 1D C0 00
                MInst::Simd128Xmm { op: Simd128Op::VcvtPs2Ph(0), dst: 0, rhs: 0, bitmask_dst: None },
                MInst::Ret { ret_regs: Vec::new() },
            ],
            is_cold: false,
            loop_depth: 0,
            is_diverging: false,
        }],
        vreg_count: 0,
        vreg_classes: Vec::new(),
        remat_consts: HashMap::default(),
        reg_hints: HashMap::default(),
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
fn test_inline_asm_end_to_end_and_encoders() {
    use kfrc_body::{
        AsmOperand, AsmOptions, AsmReg, AsmRegClass, AsmRegSpec, AsmTemplatePiece,
        BlockId as BodyBlockId, Body, BodyBuilder, InlineAsmStmt, LocalDecl, Mutability, Operand,
        Place, Terminator as BodyTerm,
    };
    use kfrc_cfg::build::build_function;
    use kfrc_cfg_x64::inline_asm_encode::encode_inline_asm;

    // 1. Full pipeline test: `cpuid` (`mov {0:r}, rbx; cpuid; xchg {0:r}, rbx`) through
    //    `Body -> build_function -> optimize_function -> verify_function_strict -> lower_to_x86_64`.
    {
        let mut types = RecordedTypes::new();
        let u32_ty = types.intern(
            TypeShape::Int {
                width: IntegerWidth::W32,
                signed: false,
            },
            Some(SizeAlign { size: 4, align: 4 }),
        );
        let mut b = BodyBuilder::new(
            "test_cpuid_asm",
            FunctionAbi {
                args: vec![PassMode::Direct, PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            types,
        );
        let ret = b.add_local(LocalDecl {
            ty: u32_ty,
            mutability: Mutability::Mut,
            name: Some("ret".into()),
        });
        let leaf = b.add_local(LocalDecl {
            ty: u32_ty,
            mutability: Mutability::Not,
            name: Some("leaf".into()),
        });
        let sub = b.add_local(LocalDecl {
            ty: u32_ty,
            mutability: Mutability::Not,
            name: Some("sub".into()),
        });
        let out_eax = b.add_local(LocalDecl {
            ty: u32_ty,
            mutability: Mutability::Mut,
            name: None,
        });
        let out_ecx = b.add_local(LocalDecl {
            ty: u32_ty,
            mutability: Mutability::Mut,
            name: None,
        });
        let out_edx = b.add_local(LocalDecl {
            ty: u32_ty,
            mutability: Mutability::Mut,
            name: None,
        });
        b.set_arg_count(2);
        b.finish_block(
            BodyTerm::InlineAsm(Box::new(InlineAsmStmt {
                template: vec![
                    AsmTemplatePiece::Str("mov ".into()),
                    AsmTemplatePiece::Placeholder {
                        operand_idx: 0,
                        modifier: Some('r'),
                    },
                    AsmTemplatePiece::Str(", rbx\ncpuid\nxchg ".into()),
                    AsmTemplatePiece::Placeholder {
                        operand_idx: 0,
                        modifier: Some('r'),
                    },
                    AsmTemplatePiece::Str(", rbx".into()),
                ],
                operands: vec![
                    AsmOperand::Out {
                        reg: AsmRegSpec::Class(AsmRegClass::Reg),
                        late: false,
                        place: Some(Place::local(ret)),
                        ty: Some(u32_ty),
                    },
                    AsmOperand::InOut {
                        reg: AsmRegSpec::Explicit(AsmReg::Gpr(0)),
                        late: false,
                        in_val: Operand::Copy(Place::local(leaf)),
                        out_place: Some(Place::local(out_eax)),
                        in_ty: u32_ty,
                        out_ty: Some(u32_ty),
                    },
                    AsmOperand::InOut {
                        reg: AsmRegSpec::Explicit(AsmReg::Gpr(1)),
                        late: false,
                        in_val: Operand::Copy(Place::local(sub)),
                        out_place: Some(Place::local(out_ecx)),
                        in_ty: u32_ty,
                        out_ty: Some(u32_ty),
                    },
                    AsmOperand::Out {
                        reg: AsmRegSpec::Explicit(AsmReg::Gpr(2)),
                        late: true,
                        place: Some(Place::local(out_edx)),
                        ty: Some(u32_ty),
                    },
                ],
                options: AsmOptions {
                    nomem: true,
                    nostack: true,
                    preserves_flags: true,
                    ..AsmOptions::default()
                },
                target: Some(BodyBlockId(1)),
                unwind: kfrc_body::UnwindAction::Unreachable,
            })),
            false,
        );
        b.finish_block(BodyTerm::Return, false);
        let body: Body = b.finish();

        let ir = build_function(&body).expect("build_function should support InlineAsm");
        kfrc_cfg::verify::verify_function_strict(&ir).unwrap();
        let (mut opt_f, _) = optimize_function(ir, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let _ = kfrc_cfg::abi::lower_layout(&mut opt_f, &HashMap::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let lowered = lower_to_x86_64(&opt_f);
        // Must contain `cpuid` (`0F A2`) and must NOT emit `mov rbx, rbx` (`48 89 DB`).
        assert!(
            lowered.encoded.bytes.windows(2).any(|w| w == [0x0F, 0xA2]),
            "expected cpuid bytes `0F A2` in {:02X?}",
            lowered.encoded.bytes
        );
        assert!(
            !lowered.encoded.bytes.windows(3).any(|w| w == [0x48, 0x89, 0xDB]),
            "must never allocate `rbx` for `out(reg)` in cpuid!"
        );
    }

    // 2. Fast zero-subprocess native encoders (`syscall`, `div`, `test+cmovnz`, `vfmadd213sd`).
    {
        let (b, r) = encode_inline_asm("syscall", false);
        assert_eq!(b, vec![0x0F, 0x05]);
        assert!(r.is_empty());

        let (b, r) = encode_inline_asm("div rcx", false);
        assert_eq!(b, vec![0x48, 0xF7, 0xF1]);
        assert!(r.is_empty());

        let (b, r) = encode_inline_asm("test sil, sil\ncmovnz rax, rdx", false);
        assert_eq!(b, vec![0x40, 0x84, 0xF6, 0x48, 0x0F, 0x45, 0xC2]);
        assert!(r.is_empty());

        let (b, r) = encode_inline_asm("vfmadd213sd xmm0, xmm1, xmm2", false);
        assert_eq!(b, vec![0xC4, 0xE2, 0xF1, 0xA9, 0xC2]);
        assert!(r.is_empty());
    }

    // 3. General cached ELF64 assembler fallback (`lock cmpxchg16b` + `call ext_sym`).
    {
        let (b, r) = encode_inline_asm("lock cmpxchg16b [rdi]\ncall ext_asm_helper", false);
        assert!(
            b.windows(5).any(|w| w == [0xF0, 0x48, 0x0F, 0xC7, 0x0F]),
            "expected `lock cmpxchg16b [rdi]` bytes in {:02X?}",
            b
        );
        assert_eq!(r.len(), 1, "expected 1 relocation for `call ext_asm_helper`");
        assert_eq!(r[0].target, "ext_asm_helper");
        assert_eq!(r[0].kind, kfrc_body::CodeRelocationKind::Call);
    }

    // 4. Regression test: a VReg live strictly across `MInst::InlineAsm` must NEVER be allocated
    //    to any register in `asm.clobber_mask` (catches `pop_avoiding` bypassing `is_reg_allowed`!).
    {
        use kfrc_cfg_x64::mir::{MBlock, MFunc, MInlineAsm, MInst, PReg, Reg, VReg};
        use kfrc_cfg_x64::regalloc::allocate_registers;

        let mut mf = MFunc {
            symbol: "inline_asm_clobber_guard".into(),
            blocks: vec![MBlock {
                label: 0,
                insts: vec![
                    MInst::Mov {
                        dst: Reg::Virt(VReg(0)),
                        src: Reg::Phys(PReg::Rdi),
                    },
                    MInst::InlineAsmRendered(Box::new(MInlineAsm {
                        rendered: "div rcx".into(),
                        att_syntax: false,
                        preserves_flags: false,
                        in_gprs: Vec::new(),
                        in_xmms: Vec::new(),
                        out_gprs: Vec::new(),
                        out_xmms: Vec::new(),
                        clobber_mask: (1 << (PReg::Rax as u8))
                            | (1 << (PReg::Rcx as u8))
                            | (1 << (PReg::Rdx as u8)),
                        xmm_clobber_mask: 0,
                    })),
                    MInst::Mov {
                        dst: Reg::Phys(PReg::Rax),
                        src: Reg::Virt(VReg(0)),
                    },
                    MInst::Ret {
                        ret_regs: vec![PReg::Rax],
                    },
                ],
                is_cold: false,
                loop_depth: 0,
                is_diverging: false,
            }],
            vreg_count: 1,
            vreg_classes: vec![kfrc_cfg_x64::wimmer::RegClass::Int],
            remat_consts: HashMap::default(),
            reg_hints: HashMap::default(),
            local_frame_bytes: 0,
            used_callee_saved: Vec::new(),
            total_frame_bytes: 0,
            has_calls: true,
            rbp_as_gpr: false,
            target_features: kfrc_cfg_ir::target_features::TargetFeatureSet::default(),
            func_allows_avx: false,
            ret_is_wide_vec: false,
            max_local_slot_align: 8,
            dynamic_realign_outgoing_bytes: 0,
        };
        allocate_registers(&mut mf);
        // The final `Mov { dst: Rax, src }` after `InlineAsm` must NOT read `Rax`/`Rcx`/`Rdx`!
        let asm_pos = mf.blocks[0]
            .insts
            .iter()
            .position(|i| matches!(i, MInst::InlineAsmRendered(_)))
            .expect("InlineAsm must remain");
        let after = &mf.blocks[0].insts[asm_pos + 1..];
        let mut bad = false;
        for inst in after {
            if let MInst::Mov {
                dst: Reg::Phys(PReg::Rax),
                src: Reg::Phys(s),
            } = *inst
                && matches!(s, PReg::Rax | PReg::Rcx | PReg::Rdx)
            {
                bad = true;
            }
        }
        assert!(
            !bad,
            "VReg live across InlineAsm must never be allocated to clobbered Rax/Rcx/Rdx: {:?}",
            mf.blocks[0].insts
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

    // Lower directly through `lower_layout` without folding so both `MakeVariant`
    // and `VariantPayload` are exercised on a 16-byte `TagEncoding::Single` enum!
    let _ = kfrc_cfg::abi::lower_layout(&mut f, &kfrc_body::fx_hash::HashMap::default());
    assert_eq!(f.stage, kfrc_cfg::ir::IrStage::Layout);
    kfrc_cfg::verify::verify_function_strict(&f).unwrap();
    let lowered = lower_to_x86_64(&f);
    let lo = 0x6162_6380_0000_0000u64;
    let hi = 0x1122_3344_5566_7788u64;
    let got = eval_machine(&lowered.mfunc, &[lo, hi]).unwrap().0;
    assert_eq!(got, lo ^ hi.wrapping_mul(3), "both lo64 and hi64 must be preserved");
}

#[test]
fn test_p0_p1_ripgrep_perf_optimizations() {
    use kfrc_body::{BitCountKind, IntegerIntrinsic, Simd128Op};
    use kfrc_cfg::ir::{decode_simd_wide, encode_simd_wide};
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

    // 1b. IR fold: 256-bit `SimdWide(Bitmask8, CmpGtS8(Splat8(0), x))` -> `Bitmask8(x)` + DSE of `CmpGtS8`.
    {
        let mut types = RecordedTypes::new();
        let u8_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W8, signed: false },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        let u32_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W32, signed: false },
            Some(SizeAlign { size: 4, align: 4 }),
        );
        let vec_ty = types.intern(
            TypeShape::Array { element: u8_ty, length: 32 },
            Some(SizeAlign { size: 32, align: 32 }),
        );
        let ptr_ty = types.intern(
            TypeShape::RawPointer { pointee: vec_ty, mutability: Mutability::Mut },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            "simd_wide_bitmask_fold",
            FunctionAbi { args: vec![PassMode::Direct], ret: PassMode::Direct, c_variadic: false },
            u32_ty,
            types,
        );
        let p_in = f.add_param(ptr_ty, ValueFact::NonNull, 32);
        let s_zero = f.add_slot(StackSlotDecl {
            ty: vec_ty,
            size: 32,
            align: 32,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let s_cmp = f.add_slot(StackSlotDecl {
            ty: vec_ty,
            size: 32,
            align: 32,
            alias: AliasDomain::local(1),
            is_indirect_ret: false,
        });
        let bb0 = f.new_block();
        let a_zero = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(s_zero.0), s_zero.0, 0, 0), ptr_ty, ValueFact::NonNull);
        let a_cmp = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(s_cmp.0), s_cmp.0, 0, 0), ptr_ty, ValueFact::NonNull);
        let c0_id = f.add_const(ConstData::Scalar(0));
        let c0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0), u8_ty, ValueFact::Const(0));
        let (s1, l1) = f.push_extra(&[a_zero.0, c0.0]);
        f.append_inst(bb0, InstRec::new(Opcode::SimdWide, AliasDomain::local(s_zero.0), encode_simd_wide(false, Simd128Op::Splat8), s1, l1), u32_ty, ValueFact::Unknown);
        let (s2, l2) = f.push_extra(&[a_cmp.0, a_zero.0, p_in.0]);
        f.append_inst(bb0, InstRec::new(Opcode::SimdWide, AliasDomain::local(s_cmp.0), encode_simd_wide(false, Simd128Op::CmpGtS8), s2, l2), u32_ty, ValueFact::Unknown);
        let (s3, l3) = f.push_extra(&[a_cmp.0]);
        let mask = f.append_inst(bb0, InstRec::new(Opcode::SimdWide, AliasDomain::NONE, encode_simd_wide(false, Simd128Op::Bitmask8), s3, l3), u32_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Return(Some(mask));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let has_cmpgts8 = opt_f.blocks.iter().flat_map(|b| &b.insts).any(|&v| {
            let r = opt_f.inst(v);
            !r.is_dead() && r.op == Opcode::SimdWide && decode_simd_wide(r.aux).1 == Simd128Op::CmpGtS8
        });
        assert!(!has_cmpgts8, "Bitmask8(CmpGtS8(0, x)) must fold to Bitmask8(x) and eliminate CmpGtS8");
    }

    // 2. Frozen cross-call LICM: a `Frozen` load from a `&u64` param inside a loop with a `Call`
    //    must still hoist to the preheader!
    {
        let mut types = RecordedTypes::new();
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let ref_u64 = types.intern(
            TypeShape::Reference { pointee: u64_ty, mutability: Mutability::Not },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            "frozen_cross_call_licm",
            FunctionAbi { args: vec![PassMode::Direct, PassMode::Direct], ret: PassMode::Direct, c_variadic: false },
            u64_ty,
            types,
        );
        let p_ref = f.add_param(ref_u64, ValueFact::NonNull, 8);
        f.insts[p_ref.index()].alias = AliasDomain::frozen(0);
        let p_n = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let callee_id = f.add_callee(kfrc_cfg::ir::CalleeDecl {
            symbol: "opaque_side_effect".into(),
            abi: FunctionAbi { args: vec![PassMode::Direct], ret: PassMode::Direct, c_variadic: false },
            calling_conv: kfrc_cfg::ir::CallingConv::SysV,
            atomic_kind: None,
        });
        let bb_pre = f.new_block();
        let bb_hdr = f.new_block();
        let bb_body = f.new_block();
        let bb_exit = f.new_block();
        let c0_id = f.add_const(ConstData::Scalar(0));
        let c0 = f.append_inst(bb_pre, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0), u64_ty, ValueFact::Const(0));
        let c1_id = f.add_const(ConstData::Scalar(1));
        let c1 = f.append_inst(bb_pre, InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0), u64_ty, ValueFact::Const(1));
        let pre_args = f.push_edge_args(&[c0, c0]);
        f.blocks[bb_pre.index()].term = Terminator::Goto(JumpTarget { block: bb_hdr, args: pre_args });

        let iv = f.add_block_param(bb_hdr, u64_ty);
        let acc = f.add_block_param(bb_hdr, u64_ty);
        let cond = f.append_inst(bb_hdr, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), iv.0, p_n.0), bool_ty, ValueFact::Unknown);
        let exit_args = f.push_edge_args(&[acc]);
        f.blocks[bb_hdr.index()].term = Terminator::Branch {
            cond,
            then_target: JumpTarget { block: bb_body, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_exit, args: exit_args },
        };
        // Body: Frozen load + opaque call!
        let ld = f.append_inst(bb_body, InstRec::new(Opcode::Load, AliasDomain::frozen(0), 0, p_ref.0, 0), u64_ty, ValueFact::Unknown);
        let (cs, cl) = f.push_extra(&[iv.0]);
        let cv = f.append_inst(bb_body, InstRec::new(Opcode::Call, AliasDomain::NONE, callee_id.0, cs, cl), u64_ty, ValueFact::Unknown);
        let sum1 = f.append_inst(bb_body, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), acc.0, ld.0), u64_ty, ValueFact::Unknown);
        let sum2 = f.append_inst(bb_body, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), sum1.0, cv.0), u64_ty, ValueFact::Unknown);
        let iv_next = f.append_inst(bb_body, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), iv.0, c1.0), u64_ty, ValueFact::Unknown);
        let back_args = f.push_edge_args(&[iv_next, sum2]);
        f.blocks[bb_body.index()].term = Terminator::Goto(JumpTarget { block: bb_hdr, args: back_args });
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
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let mut f = Function::new(
            "nz_cttz_and_diamond_cmov",
            FunctionAbi { args: vec![PassMode::Direct, PassMode::Direct], ret: PassMode::Direct, c_variadic: false },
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
        let c0_id = f.add_const(ConstData::Scalar(0));
        let c0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0), u64_ty, ValueFact::Const(0));
        let is_nz = f.append_inst(bb0, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Ne), px.0, c0.0), bool_ty, ValueFact::Unknown);
        f.blocks[bb0.index()].term = Terminator::Branch {
            cond: is_nz,
            then_target: JumpTarget { block: bb_nz, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_z, args: RangeU32::EMPTY },
        };
        let tz_iid = f.add_intrinsic(IntegerIntrinsic::BitCount {
            kind: BitCountKind::TrailingZeros,
            zero_poison: false,
        });
        let (ts, tl) = f.push_extra(&[px.0]);
        let tz = f.append_inst(bb_nz, InstRec::new(Opcode::IntIntrinsic, AliasDomain::NONE, tz_iid, ts, tl), u64_ty, ValueFact::Unknown);
        let j_nz = f.push_edge_args(&[tz]);
        f.blocks[bb_nz.index()].term = Terminator::Goto(JumpTarget { block: bb_join, args: j_nz });
        let c64_id = f.add_const(ConstData::Scalar(64));
        let c64 = f.append_inst(bb_z, InstRec::new(Opcode::Const, AliasDomain::NONE, c64_id.0, 0, 0), u64_ty, ValueFact::Const(64));
        let j_z = f.push_edge_args(&[c64]);
        f.blocks[bb_z.index()].term = Terminator::Goto(JumpTarget { block: bb_join, args: j_z });

        let tz_res = f.add_block_param(bb_join, u64_ty);
        let ge = f.append_inst(bb_join, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Ge), px.0, py.0), bool_ty, ValueFact::Unknown);
        f.blocks[bb_join.index()].term = Terminator::Branch {
            cond: ge,
            then_target: JumpTarget { block: bb_ge, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_lt, args: RangeU32::EMPTY },
        };
        let diff = f.append_inst(bb_ge, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Sub), px.0, py.0), u64_ty, ValueFact::Unknown);
        let add_ge = f.append_inst(bb_ge, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), diff.0, tz_res.0), u64_ty, ValueFact::Unknown);
        let r_ge = f.push_edge_args(&[add_ge]);
        f.blocks[bb_ge.index()].term = Terminator::Goto(JumpTarget { block: bb_ret, args: r_ge });
        let r_lt = f.push_edge_args(&[tz_res]);
        f.blocks[bb_lt.index()].term = Terminator::Goto(JumpTarget { block: bb_ret, args: r_lt });

        let final_v = f.add_block_param(bb_ret, u64_ty);
        f.blocks[bb_ret.index()].term = Terminator::Return(Some(final_v));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let lowered = lower_to_x86_64(&opt_f);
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
        let u8_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W8, signed: false },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        let u64_ty = types.intern(
            TypeShape::Int { width: IntegerWidth::W64, signed: false },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let vec_ty = types.intern(
            TypeShape::Array { element: u8_ty, length: 32 },
            Some(SizeAlign { size: 32, align: 32 }),
        );
        let ptr_vec = types.intern(
            TypeShape::RawPointer { pointee: vec_ty, mutability: Mutability::Mut },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            "cold_detour_loop_vec_plan",
            FunctionAbi { args: vec![PassMode::Direct, PassMode::Direct], ret: PassMode::Direct, c_variadic: false },
            u64_ty,
            types,
        );
        let p_buf = f.add_param(ptr_vec, ValueFact::NonNull, 32);
        f.insts[p_buf.index()].alias = AliasDomain::frozen(0);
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
            abi: FunctionAbi { args: vec![PassMode::Direct], ret: PassMode::Direct, c_variadic: false },
            calling_conv: kfrc_cfg::ir::CallingConv::SysV,
            atomic_kind: None,
        });
        let bb_pre = f.new_block();
        let bb_hdr = f.new_block();
        let bb_detour = f.new_block();
        let bb_latch = f.new_block();
        let bb_exit = f.new_block();
        let a_acc = f.append_inst(bb_pre, InstRec::new(Opcode::SlotAddr, AliasDomain::local(s_acc.0), s_acc.0, 0, 0), ptr_vec, ValueFact::NonNull);
        let c0_id = f.add_const(ConstData::Scalar(0));
        let c0 = f.append_inst(bb_pre, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0), u64_ty, ValueFact::Const(0));
        let c1_id = f.add_const(ConstData::Scalar(1));
        let c1 = f.append_inst(bb_pre, InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0), u64_ty, ValueFact::Const(1));
        let c0b_id = f.add_const(ConstData::Scalar(0));
        let c0b = f.append_inst(bb_pre, InstRec::new(Opcode::Const, AliasDomain::NONE, c0b_id.0, 0, 0), u8_ty, ValueFact::Const(0));
        let (sp_s, sp_l) = f.push_extra(&[a_acc.0, c0b.0]);
        f.append_inst(bb_pre, InstRec::new(Opcode::SimdWide, AliasDomain::local(s_acc.0), encode_simd_wide(false, Simd128Op::Splat8), sp_s, sp_l), u64_ty, ValueFact::Unknown);
        let pre_args = f.push_edge_args(&[c0]);
        f.blocks[bb_pre.index()].term = Terminator::Goto(JumpTarget { block: bb_hdr, args: pre_args });

        let iv = f.add_block_param(bb_hdr, u64_ty);
        let (ax_s, ax_l) = f.push_extra(&[a_acc.0, a_acc.0, p_buf.0]);
        f.append_inst(bb_hdr, InstRec::new(Opcode::SimdWide, AliasDomain::local(s_acc.0), encode_simd_wide(false, Simd128Op::BitXor), ax_s, ax_l), u64_ty, ValueFact::Unknown);
        let (bm_s, bm_l) = f.push_extra(&[a_acc.0]);
        let bm = f.append_inst(bb_hdr, InstRec::new(Opcode::SimdWide, AliasDomain::NONE, encode_simd_wide(false, Simd128Op::Bitmask8), bm_s, bm_l), u64_ty, ValueFact::Unknown);
        let has_hit = f.append_inst(bb_hdr, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Ne), bm.0, c0.0), bool_ty, ValueFact::Unknown);
        f.blocks[bb_hdr.index()].term = Terminator::Branch {
            cond: has_hit,
            then_target: JumpTarget { block: bb_detour, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_latch, args: RangeU32::EMPTY },
        };
        let (cs, cl) = f.push_extra(&[iv.0]);
        let _call = f.append_inst(bb_detour, InstRec::new(Opcode::Call, AliasDomain::NONE, verify_id.0, cs, cl), u64_ty, ValueFact::Unknown);
        f.blocks[bb_detour.index()].term = Terminator::Goto(JumpTarget { block: bb_latch, args: RangeU32::EMPTY });

        let iv_next = f.append_inst(bb_latch, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), iv.0, c1.0), u64_ty, ValueFact::Unknown);
        let more = f.append_inst(bb_latch, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), iv_next.0, p_n.0), bool_ty, ValueFact::Unknown);
        let back_args = f.push_edge_args(&[iv_next]);
        f.blocks[bb_latch.index()].term = Terminator::Branch {
            cond: more,
            then_target: JumpTarget { block: bb_hdr, args: back_args },
            else_target: JumpTarget { block: bb_exit, args: RangeU32::EMPTY },
        };
        let (eb_s, eb_l) = f.push_extra(&[a_acc.0]);
        let final_bm = f.append_inst(bb_exit, InstRec::new(Opcode::SimdWide, AliasDomain::NONE, encode_simd_wide(false, Simd128Op::Bitmask8), eb_s, eb_l), u64_ty, ValueFact::Unknown);
        f.blocks[bb_exit.index()].term = Terminator::Return(Some(final_bm));

        let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
        kfrc_cfg::verify::verify_function_strict(&opt_f).unwrap();
        let lowered = lower_to_x86_64(&opt_f);
        // Header (`SimdWideXmm` `BitXor`) must pin `s_acc` and/or `p_buf` into `ymm8..15`!
        let uses_pinned_ymm = lowered.mfunc.blocks.iter().flat_map(|b| &b.insts).any(|i| {
            matches!(i, MInst::SimdWideXmm { dst, .. } if *dst >= 8)
        });
        assert!(uses_pinned_ymm, "LoopVecPlan must pin 32B accumulator into ymm8..15 despite cold call detour");
        let encoded = kfrc_cfg::codegen::encode::encode_x86_64(&lowered.mfunc);
        assert!(!encoded.bytes.is_empty());
    }
}

#[test]
fn test_wave2_rsp_fixed_frame_and_loop_slot_coloring() {
    use kfrc_cfg::codegen::isel::{MInst, PReg, Reg};

    // 1. Fixed-frame RSP addressing frees `%rbp` as 14th GPR when local stack slots are tiny
    //    and there are no incoming stack arguments or dynamic RSP adjustments; `eval_machine`
    //    must match `eval_function` bit-exact across inputs!
    {
        let (mut types, u64_ty, _bool_ty, unit_ty) = make_u64_types();
        let ptr_u64 = types.intern(
            TypeShape::RawPointer {
                mutability: Mutability::Mut,
                pointee: u64_ty,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            "wave2_rsp_fixed_frame",
            FunctionAbi {
                args: vec![PassMode::Direct, PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            u64_ty,
            types,
        );
        let p_a = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let p_b = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let slot = f.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 8,
            align: 8,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let bb0 = f.new_block();
        let saddr = f.append_inst(
            bb0,
            InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), slot.0, 0, 0),
            ptr_u64,
            ValueFact::NonNull,
        );
        let sum = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Add),
                p_a.0,
                p_b.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        f.append_inst(
            bb0,
            InstRec::new(Opcode::Store, AliasDomain::local(0), 0, saddr.0, sum.0),
            unit_ty,
            ValueFact::Unknown,
        );
        let ld = f.append_inst(
            bb0,
            InstRec::new(Opcode::Load, AliasDomain::local(0), 0, saddr.0, 0),
            u64_ty,
            ValueFact::Unknown,
        );
        let out = f.append_inst(
            bb0,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::BitXor),
                ld.0,
                p_a.0,
            ),
            u64_ty,
            ValueFact::Unknown,
        );
        f.blocks[bb0.index()].term = Terminator::Return(Some(out));

        // Lower directly (bypassing SROA) so the local stack slot stays live in machine IR.
        let lowered = lower_to_x86_64(&f);
        assert!(
            lowered.mfunc.rbp_as_gpr,
            "tiny local-frame function without stack args should use RSP fixed frame (`rbp_as_gpr == true`)"
        );
        assert!(lowered.mfunc.total_frame_bytes >= 8);
        let uses_rsp_mem = lowered.mfunc.blocks.iter().flat_map(|b| &b.insts).any(|i| {
            matches!(
                i,
                MInst::Store { mem, .. } | MInst::Load { mem, .. }
                    if mem.base == Reg::Phys(PReg::Rsp) && mem.disp >= 0
            )
        });
        assert!(uses_rsp_mem, "local slot must be addressed via [rsp + non_neg_disp]");
        for (a, b) in [(7u64, 13u64), (0xdead_beef, 0x1234_5678), (u64::MAX, 1)] {
            let want = a.wrapping_add(b) ^ a;
            let got = eval_machine(&lowered.mfunc, &[a, b]).unwrap().0;
            assert_eq!(got, want);
        }
        let encoded = kfrc_cfg::codegen::encode::encode_x86_64(&lowered.mfunc);
        assert!(!encoded.bytes.is_empty());
    }

    // 2. Precise loop-local stack slot coloring: two sibling written-before-read slots inside
    //    mutually exclusive loop branches share stack bytes while a loop-carried slot remains
    //    disjoint across back-edges (`eval_machine` bit-exact against `eval_function`)!
    {
        let (mut types, u64_ty, bool_ty, unit_ty) = make_u64_types();
        let ptr_u64 = types.intern(
            TypeShape::RawPointer {
                mutability: Mutability::Mut,
                pointee: u64_ty,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            "wave2_precise_loop_slot_coloring",
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            u64_ty,
            types,
        );
        let p_n = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let s_acc = f.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 8,
            align: 8,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let s_even = f.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 16,
            align: 8,
            alias: AliasDomain::local(1),
            is_indirect_ret: false,
        });
        let s_odd = f.add_slot(StackSlotDecl {
            ty: u64_ty,
            size: 16,
            align: 8,
            alias: AliasDomain::local(2),
            is_indirect_ret: false,
        });
        let bb0 = f.new_block();
        let bb_hdr = f.new_block();
        let bb_even = f.new_block();
        let bb_odd = f.new_block();
        let bb_latch = f.new_block();
        let bb_exit = f.new_block();

        let a_acc = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_acc.0, 0, 0), ptr_u64, ValueFact::NonNull);
        let a_even = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s_even.0, 0, 0), ptr_u64, ValueFact::NonNull);
        let a_odd = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(2), s_odd.0, 0, 0), ptr_u64, ValueFact::NonNull);
        let c0_id = f.add_const(ConstData::Scalar(0));
        let c1_id = f.add_const(ConstData::Scalar(1));
        let c3_id = f.add_const(ConstData::Scalar(3));
        let c5_id = f.add_const(ConstData::Scalar(5));
        let c0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0), u64_ty, ValueFact::Const(0));
        let c1 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0), u64_ty, ValueFact::Const(1));
        let c3 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c3_id.0, 0, 0), u64_ty, ValueFact::Const(3));
        let c5 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c5_id.0, 0, 0), u64_ty, ValueFact::Const(5));
        f.append_inst(bb0, InstRec::new(Opcode::Store, AliasDomain::local(0), 0, a_acc.0, c0.0), unit_ty, ValueFact::Unknown);
        let init_e = f.push_edge_args(&[c0]);
        f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget { block: bb_hdr, args: init_e });

        let iv = f.add_block_param(bb_hdr, u64_ty);
        let bit = f.append_inst(bb_hdr, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitAnd), iv.0, c1.0), u64_ty, ValueFact::Unknown);
        let is_even = f.append_inst(bb_hdr, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), bit.0, c0.0), bool_ty, ValueFact::Unknown);
        f.blocks[bb_hdr.index()].term = Terminator::Branch {
            cond: is_even,
            then_target: JumpTarget { block: bb_even, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_odd, args: RangeU32::EMPTY },
        };

        let ev_v = f.append_inst(bb_even, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), iv.0, c3.0), u64_ty, ValueFact::Unknown);
        f.append_inst(bb_even, InstRec::new(Opcode::Store, AliasDomain::local(1), 0, a_even.0, ev_v.0), unit_ty, ValueFact::Unknown);
        let ev_ld = f.append_inst(bb_even, InstRec::new(Opcode::Load, AliasDomain::local(1), 0, a_even.0, 0), u64_ty, ValueFact::Unknown);
        let ev_edge = f.push_edge_args(&[ev_ld]);
        f.blocks[bb_even.index()].term = Terminator::Goto(JumpTarget { block: bb_latch, args: ev_edge });

        let od_v = f.append_inst(bb_odd, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Mul), iv.0, c5.0), u64_ty, ValueFact::Unknown);
        f.append_inst(bb_odd, InstRec::new(Opcode::Store, AliasDomain::local(2), 0, a_odd.0, od_v.0), unit_ty, ValueFact::Unknown);
        let od_ld = f.append_inst(bb_odd, InstRec::new(Opcode::Load, AliasDomain::local(2), 0, a_odd.0, 0), u64_ty, ValueFact::Unknown);
        let od_edge = f.push_edge_args(&[od_ld]);
        f.blocks[bb_odd.index()].term = Terminator::Goto(JumpTarget { block: bb_latch, args: od_edge });

        let delta = f.add_block_param(bb_latch, u64_ty);
        let cur_acc = f.append_inst(bb_latch, InstRec::new(Opcode::Load, AliasDomain::local(0), 0, a_acc.0, 0), u64_ty, ValueFact::Unknown);
        let next_acc = f.append_inst(bb_latch, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), cur_acc.0, delta.0), u64_ty, ValueFact::Unknown);
        f.append_inst(bb_latch, InstRec::new(Opcode::Store, AliasDomain::local(0), 0, a_acc.0, next_acc.0), unit_ty, ValueFact::Unknown);
        let iv_next = f.append_inst(bb_latch, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), iv.0, c1.0), u64_ty, ValueFact::Unknown);
        let more = f.append_inst(bb_latch, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), iv_next.0, p_n.0), bool_ty, ValueFact::Unknown);
        let back = f.push_edge_args(&[iv_next]);
        f.blocks[bb_latch.index()].term = Terminator::Branch {
            cond: more,
            then_target: JumpTarget { block: bb_hdr, args: back },
            else_target: JumpTarget { block: bb_exit, args: RangeU32::EMPTY },
        };

        let final_acc = f.append_inst(bb_exit, InstRec::new(Opcode::Load, AliasDomain::local(0), 0, a_acc.0, 0), u64_ty, ValueFact::Unknown);
        f.blocks[bb_exit.index()].term = Terminator::Return(Some(final_acc));

        // Lower directly so all 3 local slots remain in isel slot coloring.
        let lowered = lower_to_x86_64(&f);
        assert!(
            lowered.mfunc.local_frame_bytes <= 24,
            "s_even (16B) and s_odd (16B) should color into the same 16B interval alongside 8B s_acc (got {}B)",
            lowered.mfunc.local_frame_bytes
        );
        let empty: HashMap<String, &Function> = HashMap::default();
        for n in [1u64, 5, 17] {
            let want = eval_function(&f, &[EvalValue::Scalar(n)], &empty).unwrap().value.as_u64().unwrap();
            let got = eval_machine(&lowered.mfunc, &[n]).unwrap().0;
            assert_eq!(got, want, "loop slot coloring mismatch for n={n}");
        }
    }

    // 3. Regression test for `slots.rs` `Load`/`Store` `rec.aux` byte offset in `slot_written_before_read`:
    //    a 16B slot written at offset 0 and read at offset 8 inside one loop block MUST NOT be
    //    classified as `slot_written_before_read` (offset 8 is loop-carried!), so a sibling loop
    //    block's temporary slot MUST NOT share its bytes!
    {
        let (mut types, u64_ty, bool_ty, unit_ty) = make_u64_types();
        let pair_ty = types.intern(
            TypeShape::Array { element: u64_ty, length: 2 },
            Some(SizeAlign { size: 16, align: 8 }),
        );
        let ptr_u64 = types.intern(
            TypeShape::RawPointer { mutability: Mutability::Mut, pointee: u64_ty },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let mut f = Function::new(
            "wave2_slot_aux_offset_loop_carried",
            FunctionAbi {
                args: vec![PassMode::Direct],
                ret: PassMode::Direct,
                c_variadic: false,
            },
            u64_ty,
            types,
        );
        let p_n = f.add_param(u64_ty, ValueFact::Unknown, 0);
        let s_pair = f.add_slot(StackSlotDecl {
            ty: pair_ty,
            size: 16,
            align: 8,
            alias: AliasDomain::local(0),
            is_indirect_ret: false,
        });
        let s_sib = f.add_slot(StackSlotDecl {
            ty: pair_ty,
            size: 16,
            align: 8,
            alias: AliasDomain::local(1),
            is_indirect_ret: false,
        });
        let bb0 = f.new_block();
        let bb_hdr = f.new_block();
        let bb_use_pair = f.new_block();
        let bb_use_sib = f.new_block();
        let bb_latch = f.new_block();
        let bb_exit = f.new_block();

        let a_pair = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_pair.0, 0, 0), ptr_u64, ValueFact::NonNull);
        let a_sib = f.append_inst(bb0, InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s_sib.0, 0, 0), ptr_u64, ValueFact::NonNull);
        let c0_id = f.add_const(ConstData::Scalar(0));
        let c1_id = f.add_const(ConstData::Scalar(1));
        let c99_id = f.add_const(ConstData::Scalar(99));
        let c0 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0), u64_ty, ValueFact::Const(0));
        let c1 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0), u64_ty, ValueFact::Const(1));
        let c99 = f.append_inst(bb0, InstRec::new(Opcode::Const, AliasDomain::NONE, c99_id.0, 0, 0), u64_ty, ValueFact::Const(99));
        let init_e = f.push_edge_args(&[c0, c0]);
        f.blocks[bb0.index()].term = Terminator::Goto(JumpTarget { block: bb_hdr, args: init_e });

        let iv = f.add_block_param(bb_hdr, u64_ty);
        let acc = f.add_block_param(bb_hdr, u64_ty);
        let bit = f.append_inst(bb_hdr, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::BitAnd), iv.0, c1.0), u64_ty, ValueFact::Unknown);
        let is_even = f.append_inst(bb_hdr, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), bit.0, c0.0), bool_ty, ValueFact::Unknown);
        f.blocks[bb_hdr.index()].term = Terminator::Branch {
            cond: is_even,
            then_target: JumpTarget { block: bb_use_pair, args: RangeU32::EMPTY },
            else_target: JumpTarget { block: bb_use_sib, args: RangeU32::EMPTY },
        };

        // In `bb_use_pair` (sole block touching `s_pair`!): write offset 0, read offset 8 (aux=8!),
        // then write updated value to offset 8. Offset 8 carries state across iterations!
        f.append_inst(bb_use_pair, InstRec::new(Opcode::Store, AliasDomain::local(0), 0, a_pair.0, iv.0), unit_ty, ValueFact::Unknown);
        let prev_hi = f.append_inst(bb_use_pair, InstRec::new(Opcode::Load, AliasDomain::local(0), 8, a_pair.0, 0), u64_ty, ValueFact::Unknown);
        let next_hi = f.append_inst(bb_use_pair, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), prev_hi.0, c1.0), u64_ty, ValueFact::Unknown);
        f.append_inst(bb_use_pair, InstRec::new(Opcode::Store, AliasDomain::local(0), 8, a_pair.0, next_hi.0), unit_ty, ValueFact::Unknown);
        let pe = f.push_edge_args(&[next_hi]);
        f.blocks[bb_use_pair.index()].term = Terminator::Goto(JumpTarget { block: bb_latch, args: pe });

        // Sibling branch writes 99 to both halves of `s_sib` (must NOT clobber `s_pair`+8!).
        f.append_inst(bb_use_sib, InstRec::new(Opcode::Store, AliasDomain::local(1), 0, a_sib.0, c99.0), unit_ty, ValueFact::Unknown);
        f.append_inst(bb_use_sib, InstRec::new(Opcode::Store, AliasDomain::local(1), 8, a_sib.0, c99.0), unit_ty, ValueFact::Unknown);
        let sib_ld = f.append_inst(bb_use_sib, InstRec::new(Opcode::Load, AliasDomain::local(1), 8, a_sib.0, 0), u64_ty, ValueFact::Unknown);
        let se = f.push_edge_args(&[sib_ld]);
        f.blocks[bb_use_sib.index()].term = Terminator::Goto(JumpTarget { block: bb_latch, args: se });

        let delta = f.add_block_param(bb_latch, u64_ty);
        let next_acc = f.append_inst(bb_latch, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), acc.0, delta.0), u64_ty, ValueFact::Unknown);
        let iv_next = f.append_inst(bb_latch, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), iv.0, c1.0), u64_ty, ValueFact::Unknown);
        let more = f.append_inst(bb_latch, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Lt), iv_next.0, p_n.0), bool_ty, ValueFact::Unknown);
        let back = f.push_edge_args(&[iv_next, next_acc]);
        let done = f.push_edge_args(&[next_acc]);
        f.blocks[bb_latch.index()].term = Terminator::Branch {
            cond: more,
            then_target: JumpTarget { block: bb_hdr, args: back },
            else_target: JumpTarget { block: bb_exit, args: done },
        };
        let ret_v = f.add_block_param(bb_exit, u64_ty);
        f.blocks[bb_exit.index()].term = Terminator::Return(Some(ret_v));

        let lowered = lower_to_x86_64(&f);
        assert!(
            lowered.mfunc.local_frame_bytes >= 32,
            "loop-carried `s_pair` (aux=8 read before write) must NOT share stack bytes with `s_sib` (got {}B)",
            lowered.mfunc.local_frame_bytes
        );
        // On n=6: even iters 0,2,4 increment `s_pair[1]` (0->1->2->3 = 6), odd iters 1,3,5 add 99*3 = 297 -> total 303!
        assert_eq!(eval_machine(&lowered.mfunc, &[6]).unwrap().0, 303);
    }

    // 4. Regression test for `LatticeVal::join` on `variant_mask`: joining a known enum variant
    //    (`variant_mask != 0`) with an unconstrained value (`variant_mask == 0`, e.g. from `Load`/`Call`)
    //    MUST clear `variant_mask` to `0` instead of preserving `KnownVariant(0)`!
    {
        use kfrc_cfg::opt::lattice::LatticeVal;
        let v0 = LatticeVal::variant(0);
        let unknown_var = LatticeVal::range(0, 1);
        let joined = v0.join(unknown_var);
        assert_eq!(
            joined.as_single_variant(),
            None,
            "joining KnownVariant(0) with unconstrained range (variant_mask=0) must not claim single variant"
        );
        let joined_rev = unknown_var.join(v0);
        assert_eq!(joined_rev.as_single_variant(), None);
        // Joining two distinct known variants keeps both bits (not single variant).
        assert_eq!(v0.join(LatticeVal::variant(1)).as_single_variant(), None);
        // Joining identical known variants preserves the single variant.
        assert_eq!(v0.join(LatticeVal::variant(0)).as_single_variant(), Some(0));
    }
}
