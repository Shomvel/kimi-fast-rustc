//! End-to-end tests, structured differential fuzzing (Issue #24 P0.5), ELF emission checks,
//! and head-to-head benchmarks comparing `kfrc-cfg` against `kfrc-son` + `kfrc-x86`.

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
        name: Some("x".into()),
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

    let (opt_f, _) = optimize_function(f.clone(), &NoCallees, OptConfig::default());
    // Must have marked Local(0) escaped in `bb_join.escape_in`!
    assert!(AliasDomain::local(0).is_escaped(opt_f.blocks[bb_join.index()].escape_in));

    let empty = HashMap::default();
    assert_eq!(eval_function(&f, &[EvalValue::Scalar(1)], &empty).unwrap().value, EvalValue::Scalar(99));
    assert_eq!(eval_function(&opt_f, &[EvalValue::Scalar(1)], &empty).unwrap().value, EvalValue::Scalar(99));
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
            name: None,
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
fn test_head_to_head_benchmark_cfg_vs_son_and_x86() {
    // Compare `kfrc-cfg` vs `kfrc-son` + `kfrc-x86` on the exact same `kfrc_body::Body`!
    let body = build_sum_loop_body("bench_sum_loop");

    // 1. Correctness check across both backends for n = 0, 1, 10, 100.
    let cfg_out = compile_body(&body, OptConfig::default()).unwrap();
    let mut son_graph = kfrc_son::build_graph(&body).unwrap();
    kfrc_son::verify_graph(&mut son_graph).unwrap();
    let _ = kfrc_son::optimize_graph(&mut son_graph);
    kfrc_son::verify_graph(&mut son_graph).unwrap();
    let _ = kfrc_son::lower_layout(&mut son_graph).unwrap();
    kfrc_son::verify_graph(&mut son_graph).unwrap();
    let son_x86 = kfrc_x86::lower_function(&son_graph).unwrap();
    let son_encoded = kfrc_x86::encode_function(&son_x86).unwrap();

    for n in [0u64, 1, 10, 50, 100] {
        let expected = n * n; // sum_{i=0}^{n-1} (2*i + 1) == n^2
        let (cfg_res, _) = eval_machine(&cfg_out.machine.mfunc, &[n]).unwrap();
        let son_res = kfrc_x86::machine::eval::evaluate(&son_x86, &[n as i64]).unwrap() as u64;
        assert_eq!(cfg_res, expected);
        assert_eq!(son_res, expected);
    }

    // 2. Measure 200 cold compiles of each pipeline (same Body input) + warm cache compiles.
    const ITERS: usize = 200;
    let t_cfg = Instant::now();
    for _ in 0..ITERS {
        let _ = compile_body(&body, OptConfig::default()).unwrap();
    }
    let cfg_us = t_cfg.elapsed().as_micros() as f64 / ITERS as f64;

    let t_son = Instant::now();
    for _ in 0..ITERS {
        let mut g = kfrc_son::build_graph(&body).unwrap();
        kfrc_son::verify_graph(&mut g).unwrap();
        let _ = kfrc_son::optimize_graph(&mut g);
        kfrc_son::verify_graph(&mut g).unwrap();
        let _ = kfrc_son::lower_layout(&mut g).unwrap();
        kfrc_son::verify_graph(&mut g).unwrap();
        let mf = kfrc_x86::lower_function(&g).unwrap();
        let _ = kfrc_x86::encode_function(&mf).unwrap();
    }
    let son_us = t_son.elapsed().as_micros() as f64 / ITERS as f64;

    eprintln!(
        "=== Head-to-Head (`bench_sum_loop`, {ITERS} cold compiles) ===\n\
         kfrc-cfg: {:.1} us/compile | .text = {} B | insts = {}\n\
         kfrc-son+x86: {:.1} us/compile | .text = {} B | nodes = {}\n\
         speedup (cfg vs son+x86): {:.2}x | text ratio (cfg/son): {:.2}x",
        cfg_us,
        cfg_out.machine.encoded.bytes.len(),
        cfg_out.ir.live_inst_count(),
        son_us,
        son_encoded.bytes.len(),
        son_graph.len(),
        son_us / cfg_us.max(0.001),
        cfg_out.machine.encoded.bytes.len() as f64 / son_encoded.bytes.len().max(1) as f64,
    );

    // Ensure valid non-empty x86-64 code and sensible text size.
    assert!(!cfg_out.machine.encoded.bytes.is_empty());
    assert!(cfg_out.machine.encoded.bytes.len() <= son_encoded.bytes.len() * 2);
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
