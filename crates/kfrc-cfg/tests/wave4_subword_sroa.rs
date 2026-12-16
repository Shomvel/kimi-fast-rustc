//! Wave 4 regression tests:
//! - 4B and 8B sub-word SROA splitting for non-escaping Rust enums/structs
//!   (e.g. `Result<u32, u8>` / `ControlFlow<u8, u32>` copied as 8B `Load`/`Store`).
//! - Zero-cost bit-pack/unpack folding in `forward/reduce.rs`.
//! - Soundness guard: arrays (`[u32; 4]`) and pointer-bearing 8B words are NOT split.

use kfrc_body::{
    BinaryOp, FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, SizeAlign, TypeShape,
};
use kfrc_cfg_ir::SirFunction;
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32, StackSlotDecl, Terminator,
    ValueFact, encode_binop,
};
use kfrc_cfg_opt::forward::NoCallees;
use kfrc_cfg_opt::lowering::lower_sir_to_lir;
use kfrc_cfg_opt::{OptConfig, optimize_function};
use kfrc_cfg_x64::eval::eval_machine;
use kfrc_cfg_x64::lower_to_x86_64;

fn jt(block: BlockId) -> JumpTarget {
    JumpTarget {
        block,
        args: RangeU32::default(),
    }
}

#[test]
fn result_u32_u8_8byte_enum_copy_promotes_completely_to_registers() {
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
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
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let res_ty = types.intern(
        TypeShape::Adt {
            name: "ResultU32U8".into(),
        },
        Some(SizeAlign { size: 8, align: 4 }),
    );
    let ptr_res = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: res_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    let mut f = Function::new(
        "parse_digit_result_8b",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let ch = f.add_param(u32_ty, ValueFact::Unknown, 0);
    let s_src = f.add_slot(StackSlotDecl {
        ty: res_ty,
        size: 8,
        align: 4,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let s_dst = f.add_slot(StackSlotDecl {
        ty: res_ty,
        size: 8,
        align: 4,
        alias: AliasDomain::local(1),
        is_indirect_ret: false,
    });

    let bb0 = f.new_block();
    let bb_ok = f.new_block();
    let bb_err = f.new_block();
    let bb_join = f.new_block();
    let bb_use_ok = f.new_block();
    let bb_use_err = f.new_block();

    f.append_inst(
        bb0,
        InstRec::new(Opcode::StorageLive, AliasDomain::NONE, s_src.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb0,
        InstRec::new(Opcode::StorageLive, AliasDomain::NONE, s_dst.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    let a_src = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s_src.0, 0, 0),
        ptr_res,
        ValueFact::NonNull,
    );
    let a_dst = f.append_inst(
        bb0,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(1), s_dst.0, 0, 0),
        ptr_res,
        ValueFact::NonNull,
    );
    let c10_id = f.add_const(ConstData::Scalar(10));
    let c10 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c10_id.0, 0, 0),
        u32_ty,
        ValueFact::Const(10),
    );
    let is_digit = f.append_inst(
        bb0,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Lt),
            ch.0,
            c10.0,
        ),
        bool_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb0.index()].term = Terminator::Branch {
        cond: is_digit,
        then_target: jt(bb_ok),
        else_target: jt(bb_err),
    };

    // bb_ok: tag(0) = 0, payload(+4) = ch
    let c0_id = f.add_const(ConstData::Scalar(0));
    let c0_u8 = f.append_inst(
        bb_ok,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0),
        u8_ty,
        ValueFact::Const(0),
    );
    f.append_inst(
        bb_ok,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, a_src.0, c0_u8.0),
        unit_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb_ok,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 4, a_src.0, ch.0),
        unit_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb_ok.index()].term = Terminator::Goto(jt(bb_join));

    // bb_err: tag(0) = 1, err_code(+1) = 7
    let c1_id = f.add_const(ConstData::Scalar(1));
    let c1_u8 = f.append_inst(
        bb_err,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0),
        u8_ty,
        ValueFact::Const(1),
    );
    let c7_id = f.add_const(ConstData::Scalar(7));
    let c7_u8 = f.append_inst(
        bb_err,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c7_id.0, 0, 0),
        u8_ty,
        ValueFact::Const(7),
    );
    f.append_inst(
        bb_err,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, a_src.0, c1_u8.0),
        unit_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb_err,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 1, a_src.0, c7_u8.0),
        unit_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb_err.index()].term = Terminator::Goto(jt(bb_join));

    // bb_join: whole 8B Load(s_src) -> 8B Store(s_dst), read tag at s_dst+0 and branch!
    let whole = f.append_inst(
        bb_join,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, a_src.0, 0),
        res_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb_join,
        InstRec::new(Opcode::Store, AliasDomain::local(1), 0, a_dst.0, whole.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let tag = f.append_inst(
        bb_join,
        InstRec::new(Opcode::Load, AliasDomain::local(1), 0, a_dst.0, 0),
        u8_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb_join.index()].term = Terminator::Branch {
        cond: tag,
        then_target: jt(bb_use_err),
        else_target: jt(bb_use_ok),
    };

    // bb_use_ok: load payload at +4, return zext + 100
    let ok_val = f.append_inst(
        bb_use_ok,
        InstRec::new(Opcode::Load, AliasDomain::local(1), 4, a_dst.0, 0),
        u32_ty,
        ValueFact::Unknown,
    );
    let ok_64 = f.append_inst(
        bb_use_ok,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::IntToInt),
            ok_val.0,
            0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    let c100_id = f.add_const(ConstData::Scalar(100));
    let c100 = f.append_inst(
        bb_use_ok,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c100_id.0, 0, 0),
        u64_ty,
        ValueFact::Const(100),
    );
    let ok_ret = f.append_inst(
        bb_use_ok,
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            ok_64.0,
            c100.0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb_use_ok.index()].term = Terminator::Return(Some(ok_ret));

    // bb_use_err: load err at +1, return zext
    let err_val = f.append_inst(
        bb_use_err,
        InstRec::new(Opcode::Load, AliasDomain::local(1), 1, a_dst.0, 0),
        u8_ty,
        ValueFact::Unknown,
    );
    let err_64 = f.append_inst(
        bb_use_err,
        InstRec::new(
            Opcode::Cast,
            AliasDomain::NONE,
            kfrc_cfg_ir::ir::encode_cast(kfrc_body::CastKind::IntToInt),
            err_val.0,
            0,
        ),
        u64_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb_use_err.index()].term = Terminator::Return(Some(err_64));

    let (opt, _stats) = optimize_function(f, &NoCallees, OptConfig::default());
    let lir = lower_sir_to_lir(SirFunction::new(opt)).unwrap();
    let lowered = lower_to_x86_64(&lir);

    assert_eq!(
        lowered.mfunc.local_frame_bytes, 0,
        "8B Result<u32, u8> copy chain must promote completely to registers (got {}B local frame)",
        lowered.mfunc.local_frame_bytes
    );
    assert_eq!(eval_machine(&lowered.mfunc, &[0]).unwrap().0, 100);
    assert_eq!(eval_machine(&lowered.mfunc, &[9]).unwrap().0, 109);
    assert_eq!(eval_machine(&lowered.mfunc, &[10]).unwrap().0, 7);
    assert_eq!(eval_machine(&lowered.mfunc, &[99]).unwrap().0, 7);
}

#[test]
fn checked_binop_tuple_store_is_not_split_by_subword_sroa() {
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let i32_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: true,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let tuple_ty = types.intern(
        TypeShape::Tuple(vec![i32_ty, bool_ty]),
        Some(SizeAlign { size: 8, align: 4 }),
    );
    let ptr_tuple = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: tuple_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    let mut f = Function::new(
        "checked_add_i32_no_stack",
        FunctionAbi {
            args: vec![PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        i32_ty,
        types,
    );
    let x = f.add_param(i32_ty, ValueFact::Unknown, 0);
    let s = f.add_slot(StackSlotDecl {
        ty: tuple_ty,
        size: 8,
        align: 4,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let bb = f.new_block();
    f.append_inst(
        bb,
        InstRec::new(Opcode::StorageLive, AliasDomain::NONE, s.0, 0, 0),
        unit_ty,
        ValueFact::Unknown,
    );
    let a = f.append_inst(
        bb,
        InstRec::new(Opcode::SlotAddr, AliasDomain::local(0), s.0, 0, 0),
        ptr_tuple,
        ValueFact::NonNull,
    );
    let c1_id = f.add_const(ConstData::Scalar(1));
    let c1 = f.append_inst(
        bb,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0),
        i32_ty,
        ValueFact::Const(1),
    );
    let chk = f.append_inst(
        bb,
        InstRec::new(
            Opcode::CheckedBinOp,
            AliasDomain::NONE,
            encode_binop(BinaryOp::Add),
            x.0,
            c1.0,
        ),
        tuple_ty,
        ValueFact::Unknown,
    );
    f.append_inst(
        bb,
        InstRec::new(Opcode::Store, AliasDomain::local(0), 0, a.0, chk.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let sum = f.append_inst(
        bb,
        InstRec::new(Opcode::Load, AliasDomain::local(0), 0, a.0, 0),
        i32_ty,
        ValueFact::Unknown,
    );
    f.blocks[bb.index()].term = Terminator::Return(Some(sum));

    let (opt, _stats) = optimize_function(f, &NoCallees, OptConfig::default());
    let has_transmute = opt.blocks.iter().any(|b| {
        b.insts.iter().any(|&v| {
            let r = opt.inst(v);
            !r.is_dead()
                && r.op == Opcode::Cast
                && kfrc_cfg_ir::ir::decode_cast(r.aux) == kfrc_body::CastKind::Transmute
        })
    });
    assert!(
        !has_transmute,
        "CheckedBinOp store must not be transmuted by subword SROA"
    );
    let lir = lower_sir_to_lir(SirFunction::new(opt)).unwrap();
    let lowered = lower_to_x86_64(&lir);
    assert_eq!(eval_machine(&lowered.mfunc, &[41]).unwrap().0 as i32, 42);
}

#[test]
fn projected_checked_tuple_keeps_the_overflow_flag_in_a_register() {
    use kfrc_body::{AggregateLayout, FieldLayout};
    let mut types = RecordedTypes::new();
    let word = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: false,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let flag = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let pair = types.intern(
        TypeShape::Tuple(vec![word, flag]),
        Some(SizeAlign { size: 8, align: 4 }),
    );
    types.record_aggregate(
        pair,
        AggregateLayout {
            fields: vec![
                FieldLayout {
                    ty: word,
                    offset: 0,
                },
                FieldLayout {
                    ty: flag,
                    offset: 4,
                },
            ],
            variants: vec![],
        },
    );
    let ptr = types.intern_shape(TypeShape::PlaceAddress { pointee: pair });
    let bool_ptr = types.intern_shape(TypeShape::PlaceAddress { pointee: flag });
    let unit = types.intern_shape(TypeShape::Unit);
    let mut f = Function::new(
        "checked_flag",
        FunctionAbi {
            args: vec![PassMode::Direct; 2],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        flag,
        types,
    );
    let [x, y] = [(); 2].map(|_| f.add_param(word, ValueFact::Unknown, 0));
    let bb = f.new_block();
    let local = AliasDomain::local(0);
    let slot = f.add_slot(StackSlotDecl {
        ty: pair,
        size: 8,
        align: 4,
        alias: local,
        is_indirect_ret: false,
    });
    let mut add = |op, aux, a, b, ty| {
        let alias = if op == Opcode::CheckedBinOp {
            AliasDomain::NONE
        } else {
            local
        };
        f.append_inst(
            bb,
            InstRec::new(op, alias, aux, a, b),
            ty,
            ValueFact::Unknown,
        )
    };
    let checked = add(
        Opcode::CheckedBinOp,
        encode_binop(BinaryOp::AddWithOverflow),
        x.0,
        y.0,
        pair,
    );
    let addr = add(Opcode::SlotAddr, slot.0, 0, 0, ptr);
    add(Opcode::Store, 0, addr.0, checked.0, unit);
    let projected = add(Opcode::FieldAddr, 4, addr.0, 0, bool_ptr);
    let load = add(Opcode::Load, 0, projected.0, 0, flag);
    f.set_term(bb, Terminator::Return(Some(load)));

    // A second address of the same slot can observe the physical representation.
    let mut observed = f.clone();
    let other = observed.append_inst(bb, f.inst(addr), ptr, ValueFact::NonNull);
    observed.append_inst(
        bb,
        InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, other.0, 0),
        ptr,
        ValueFact::Unknown,
    );
    let observed = lower_sir_to_lir(SirFunction::new(observed)).unwrap();
    assert!(lower_to_x86_64(&observed).mfunc.local_frame_bytes > 0);

    let lir = lower_sir_to_lir(SirFunction::new(f)).unwrap();
    let mf = lower_to_x86_64(&lir).mfunc;
    assert_eq!(mf.local_frame_bytes, 0);
    for x in [0, 1, 0x7fff_ffff, 0x8000_0000, u32::MAX] {
        for y in [0, 1, 2, u32::MAX] {
            let actual = eval_machine(&mf, &[u64::from(x), u64::from(y)]).unwrap().0;
            assert_eq!(actual, u64::from(x.overflowing_add(y).1));
        }
    }
}
