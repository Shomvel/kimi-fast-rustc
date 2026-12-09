#![allow(dead_code, unused_imports)]
//! End-to-end tests, structured differential fuzzing (Issue #24 P0.5), ELF emission checks,
//! and compile-speed benchmarks for `kfrc-cfg`.

pub use std::time::Instant;

pub use kfrc_body::fx_hash::{HashMap, HashSet};
pub use kfrc_body::{
    AggregateKind, AggregateLayout, BinaryOp, BlockId as BodyBlockId, Body, BodyBuilder, Callee,
    Constant, ConstantKind, EnumLayout, FieldIndex, FieldLayout, FunctionAbi, IntegerWidth,
    LocalDecl, LocalId, Mutability, Operand, PassMode, Place, ProjectionElem, RecordedTypes,
    Rvalue, SizeAlign, StatementKind, SwitchTargets, TagEncoding, Terminator as BodyTerm, TyId,
    TypeShape, VariantIndex,
};
pub use kfrc_cfg::alias::AliasDomain;
pub use kfrc_cfg::build::build_function;
pub use kfrc_cfg::codegen::encode::eval_machine;
pub use kfrc_cfg::codegen::lower_to_x86_64;
pub use kfrc_cfg::eval::{EvalValue, Memory, eval_function, eval_function_with_memory};
pub use kfrc_cfg::ir::{
    CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32, StackSlotDecl,
    Terminator, ValueFact, encode_binop,
};
pub use kfrc_cfg::opt::forward::NoCallees;
pub use kfrc_cfg::opt::{OptConfig, optimize_function};
pub use kfrc_cfg::summary::{CodeCache, FuncTier, ShapeKey, safe_icf_fingerprint};
pub use kfrc_cfg::verify::verify_function;
pub use kfrc_cfg::{compile_body, compile_crate};
pub use kfrc_object::{ObjectFunction, SymbolBinding, write_object};

pub fn make_u64_types() -> (RecordedTypes, TyId, TyId, TyId) {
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

pub fn make_result_u64_types() -> (RecordedTypes, TyId, TyId, TyId) {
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
pub fn build_sum_loop_body(symbol: &str) -> Body {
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

