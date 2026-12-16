//! Wave 4 regression tests:
//! - 4B and 8B sub-word SROA splitting for non-escaping Rust enums/structs
//!   (e.g. `Result<u32, u8>` / `ControlFlow<u8, u32>` copied as 8B `Load`/`Store`).
//! - Zero-cost bit-pack/unpack folding in `forward/reduce.rs`.
//! - Soundness guard: arrays (`[u32; 4]`) and pointer-bearing 8B words are NOT split.

use kfrc_body::{
    BinaryOp, FunctionAbi, IntegerWidth, Mutability, RecordedTypes, SizeAlign, TypeShape,
};
use kfrc_cfg_ir::SirFunction;
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, Function, InstRec, JumpTarget, Opcode, RangeU32, StackSlotDecl, Terminator,
    ValueFact, encode_binop,
};
use kfrc_cfg_opt::forward::NoCallees;
use kfrc_cfg_opt::lowering::lower_sir_to_lir;
use kfrc_cfg_opt::{OptConfig, optimize_function};
use kfrc_cfg_x64::eval::eval_machine;
use kfrc_cfg_x64::lower_to_x86_64;

fn jt(block: BlockId) -> JumpTarget {
    JumpTarget::new(block, RangeU32::default())
}

#[test]
fn result_u32_u8_8byte_enum_copy_promotes_completely_to_registers() {
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern_unit();
    let bool_ty = types.intern_bool();
    let u8_ty = types.intern_int(IntegerWidth::W8, false);
    let u32_ty = types.intern_int(IntegerWidth::W32, false);
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let res_ty = types.intern_adt("ResultU32U8", 8, 4);
    let ptr_res = types.intern_thin_ptr(res_ty, Mutability::Mut);

    let mut f = Function::new(
        "parse_digit_result_8b",
        FunctionAbi::direct(1),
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

    f.emit(bb0, InstRec::new(Opcode::StorageLive, AliasDomain::NONE, s_src.0, 0, 0), unit_ty);
    f.emit(bb0, InstRec::new(Opcode::StorageLive, AliasDomain::NONE, s_dst.0, 0, 0), unit_ty);
    let a_src = f.emit_slot_addr(bb0, s_src, AliasDomain::local(0), ptr_res);
    let a_dst = f.emit_slot_addr(bb0, s_dst, AliasDomain::local(1), ptr_res);
    let c10 = f.emit_scalar(bb0, 10, u32_ty);
    let is_digit = f.emit_binop(bb0, BinaryOp::Lt, ch, c10, bool_ty);
    f.blocks[bb0.index()].term = Terminator::branch(is_digit, jt(bb_ok), jt(bb_err));

    // bb_ok: tag(0) = 0, payload(+4) = ch
    let c0_u8 = f.emit_scalar(bb_ok, 0, u8_ty);
    f.emit_store(bb_ok, AliasDomain::local(0), a_src, 0, c0_u8, unit_ty);
    f.emit_store(bb_ok, AliasDomain::local(0), a_src, 4, ch, unit_ty);
    f.blocks[bb_ok.index()].term = Terminator::Goto(jt(bb_join));

    // bb_err: tag(0) = 1, err_code(+1) = 7
    let c1_u8 = f.emit_scalar(bb_err, 1, u8_ty);
    let c7_u8 = f.emit_scalar(bb_err, 7, u8_ty);
    f.emit_store(bb_err, AliasDomain::local(0), a_src, 0, c1_u8, unit_ty);
    f.emit_store(bb_err, AliasDomain::local(0), a_src, 1, c7_u8, unit_ty);
    f.blocks[bb_err.index()].term = Terminator::Goto(jt(bb_join));

    // bb_join: whole 8B Load(s_src) -> 8B Store(s_dst), read tag at s_dst+0 and branch!
    let whole = f.emit_load(bb_join, AliasDomain::local(0), a_src, 0, res_ty);
    f.emit_store(bb_join, AliasDomain::local(1), a_dst, 0, whole, unit_ty);
    let tag = f.emit_load(bb_join, AliasDomain::local(1), a_dst, 0, u8_ty);
    f.blocks[bb_join.index()].term = Terminator::branch(tag, jt(bb_use_err), jt(bb_use_ok));

    // bb_use_ok: load payload at +4, return zext + 100
    let ok_val = f.emit_load(bb_use_ok, AliasDomain::local(1), a_dst, 4, u32_ty);
    let ok_64 = f.emit_cast(bb_use_ok, kfrc_body::CastKind::IntToInt, ok_val, u64_ty);
    let c100 = f.emit_scalar(bb_use_ok, 100, u64_ty);
    let ok_ret = f.emit_binop(bb_use_ok, BinaryOp::Add, ok_64, c100, u64_ty);
    f.blocks[bb_use_ok.index()].term = Terminator::Return(Some(ok_ret));

    // bb_use_err: load err at +1, return zext
    let err_val = f.emit_load(bb_use_err, AliasDomain::local(1), a_dst, 1, u8_ty);
    let err_64 = f.emit_cast(bb_use_err, kfrc_body::CastKind::IntToInt, err_val, u64_ty);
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
    let unit_ty = types.intern_unit();
    let bool_ty = types.intern_bool();
    let i32_ty = types.intern_int(IntegerWidth::W32, true);
    let tuple_ty = types.intern(
        TypeShape::Tuple(vec![i32_ty, bool_ty]),
        Some(SizeAlign { size: 8, align: 4 }),
    );
    let ptr_tuple = types.intern_thin_ptr(tuple_ty, Mutability::Mut);

    let mut f = Function::new(
        "checked_add_i32_no_stack",
        FunctionAbi::direct(1),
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
    f.emit(bb, InstRec::new(Opcode::StorageLive, AliasDomain::NONE, s.0, 0, 0), unit_ty);
    let a = f.emit_slot_addr(bb, s, AliasDomain::local(0), ptr_tuple);
    let c1 = f.emit_scalar(bb, 1, i32_ty);
    let chk = f.emit(
        bb,
        InstRec::new(Opcode::CheckedBinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), x.0, c1.0),
        tuple_ty,
    );
    f.emit_store(bb, AliasDomain::local(0), a, 0, chk, unit_ty);
    let sum = f.emit_load(bb, AliasDomain::local(0), a, 0, i32_ty);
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
    let word = types.intern_int(IntegerWidth::W32, false);
    let flag = types.intern_bool();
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
        FunctionAbi::direct(2),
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
        f.emit(bb, InstRec::new(op, alias, aux, a, b), ty)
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
    observed.emit(bb, InstRec::new(Opcode::Opaque, AliasDomain::NONE, 0, other.0, 0), ptr);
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
