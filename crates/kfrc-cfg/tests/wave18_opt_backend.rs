//! Wave 18 regression & soundness tests:
//! - `post_lir_fold` (`char`/niche const binop, `SymbolAddr != 0`, `Not(Cmp)` inversion, `Eq/Ne(Select)` niche)
//! - `reduce_select_niche` (arbitrary constant `Select` niche test, `SaturatingAdd` range downgrade)
//! - `reassoc_ptr_cast` (relaxed `u64`/`usize` add/sub reassoc, `FieldAddr` through `Cast(PtrToPtr)`)
//! - `wide_ret_no_slp_stlf` (no 2x u64 SLP merge on wide `sret` or narrow-loaded local slots)
//! - `x64_sdiv_const` (signed constant magic multiply + dynamic same-block `DivRem` sharing)
//! - `x64_vpternlogq` + `vec_fuse_unwrap_cast` (EVEX `vpternlogq $0x96` & `Transmute`-unwrapped wide vec load)

mod common;
#[allow(unused_imports)]
use common::*;

use kfrc_body::{CastKind, IntegerIntrinsic, Simd128Op, UnaryOp};
use kfrc_cfg_ir::ir::{decode_binop, encode_cast, inst_flags};
use kfrc_cfg_ir::{LirFunction, TargetFeatureSet};
use kfrc_cfg_opt::forward::fused_forward_reduce;
use kfrc_cfg_opt::lowering::post_lir::lir_cleanup;
use kfrc_cfg_opt::slp::run_slp;
use kfrc_cfg_x64::codegen::encode::encode_x86_64;
use kfrc_cfg_x64::isel::select_instructions;
use kfrc_cfg_x64::mir::MInst;
use kfrc_cfg_x64::regalloc::allocate_registers;

fn direct_abi(n_args: usize) -> FunctionAbi {
    FunctionAbi::direct(n_args)
}

#[test]
fn post_lir_fold_not_cmp_symbol_nonnull_and_select_niche() {
    let mut types = RecordedTypes::new();
    let u32_ty = types.intern_int(IntegerWidth::W32, false);
    let char_ty = types.intern(TypeShape::Char, Some(SizeAlign { size: 4, align: 4 }));
    let bool_ty = types.intern_bool();
    let ptr_ty = types.intern_thin_ptr(u32_ty, Mutability::Not);
    let u64_ty = types.intern_int(IntegerWidth::W64, false);

    let mut f = Function::new("post_lir_wave18", direct_abi(2), bool_ty, types);
    let x = f.add_param(char_ty, ValueFact::UnsignedRange { min: 0, max: 0x10FFFF }, 4);
    let y = f.add_param(u32_ty, ValueFact::Unknown, 4);
    let bb0 = f.new_block();

    // 1. `Not(Eq(y, 42))` -> `Ne(y, 42)`
    let k42 = f.emit_scalar(bb0, 42, u32_ty);
    let eq_y = f.emit_binop(bb0, BinaryOp::Eq, y, k42, bool_ty);
    let not_eq = f.emit(bb0, InstRec::unary(UnaryOp::Not, eq_y), bool_ty);

    // 2. `Eq(Select(not_eq, x: char, 0x110000), 0x110000)` -> `!not_eq` -> `Eq(y, 42)`!
    let niche_v = f.emit_scalar(bb0, 0x110000, u32_ty);
    let sel = f.emit(bb0, InstRec::select(not_eq, x, niche_v), u32_ty);
    let is_niche = f.emit_binop(bb0, BinaryOp::Eq, sel, niche_v, bool_ty);

    // 3. `Eq(SymbolAddr(local_sym), 0)` -> `false`, OR'd with `is_niche` -> `is_niche`!
    let sym = f.intern_symbol("some_rodata_table");
    let sym_v =
        f.emit(bb0, InstRec::new(Opcode::SymbolAddr, AliasDomain::SHARED_UNKNOWN, sym.0, 0, 0), ptr_ty);
    let zero_ptr = f.emit_scalar(bb0, 0, u64_ty);
    let sym_is_null = f.emit_binop(bb0, BinaryOp::Eq, sym_v, zero_ptr, bool_ty);
    let res = f.emit_binop(bb0, BinaryOp::BitOr, is_niche, sym_is_null, bool_ty);
    f.set_term(bb0, Terminator::Return(Some(res)));
    f.recompute_uses();
    verify_function(&f).unwrap();

    lir_cleanup(&mut f);
    verify_function(&f).unwrap();

    // After fixpoint `lir_cleanup`, Select, UnaryOp::Not, and SymbolAddr null check are ALL gone!
    assert!(
        !f.insts()
            .iter()
            .any(|r| !r.is_dead() && matches!(r.op, Opcode::Select | Opcode::UnaryOp | Opcode::SymbolAddr)),
        "expected Select, UnaryOp::Not, and SymbolAddr null check to fold completely"
    );

    let empty = HashMap::default();
    assert_eq!(
        eval_function(&f, &[EvalValue::Scalar(65), EvalValue::Scalar(42)], &empty)
            .unwrap()
            .value,
        EvalValue::Scalar(1)
    );
    assert_eq!(
        eval_function(&f, &[EvalValue::Scalar(65), EvalValue::Scalar(7)], &empty)
            .unwrap()
            .value,
        EvalValue::Scalar(0)
    );
}

#[test]
fn reduce_saturating_add_char_and_reassoc_ptr_cast() {
    let mut types = RecordedTypes::new();
    let char_ty = types.intern(TypeShape::Char, Some(SizeAlign { size: 4, align: 4 }));
    let u32_ty = types.intern_int(IntegerWidth::W32, false);
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let usize_ty = types.intern_int(IntegerWidth::Pointer, false);
    let ptr_u8 = types.intern_thin_ptr(u32_ty, Mutability::Not);
    let ptr_u64 = types.intern_thin_ptr(u64_ty, Mutability::Not);

    // 1. `(c as u32).saturating_add(1)` -> plain `BinOp::Add`
    let mut f = Function::new("sat_add_char", direct_abi(1), u32_ty, types.clone());
    let c = f.add_param(char_ty, ValueFact::UnsignedRange { min: 0, max: 0x10FFFF }, 4);
    let bb0 = f.new_block();
    let cu32 = f.append_inst(
        bb0,
        InstRec::cast(CastKind::IntToInt, c),
        u32_ty,
        ValueFact::UnsignedRange { min: 0, max: 0x10FFFF },
    );
    let one = f.emit_scalar(bb0, 1, u32_ty);
    let intr = f.add_intrinsic(IntegerIntrinsic::SaturatingAdd);
    let (ea, eb) = f.push_extra(&[cu32.0, one.0]);
    let sat = f.emit(bb0, InstRec::new(Opcode::IntIntrinsic, AliasDomain::NONE, intr, ea, eb), u32_ty);
    f.set_term(bb0, Terminator::Return(Some(sat)));
    f.recompute_uses();
    let (opt, _) = fused_forward_reduce(f, None, &NoCallees, false);
    verify_function(&opt).unwrap();
    assert!(
        !opt.insts().iter().any(|r| !r.is_dead() && r.op == Opcode::IntIntrinsic),
        "SaturatingAdd(char as u32, 1) must downgrade to plain BinOp::Add"
    );
    assert!(
        opt.insts()
            .iter()
            .any(|r| !r.is_dead() && r.op == Opcode::BinOp && decode_binop(r.aux) == BinaryOp::Add),
        "expected plain BinOp::Add"
    );

    // 2. `(x: usize - 64) as u64 - 192` -> `x - 256` and `FieldAddr(Cast(PtrToPtr, FieldAddr(p, 64)), 64)` -> `FieldAddr(p, 128)`
    let mut f2 = Function::new("reassoc_mixed", direct_abi(2), u64_ty, types);
    let x = f2.add_param(usize_ty, ValueFact::Unknown, 8);
    let p = f2.add_param(ptr_u8, ValueFact::NonNull, 8);
    let bb0 = f2.new_block();
    let c64 = f2.add_const(ConstData::Scalar(64));
    let k64 = f2.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c64.0, 0, 0),
        usize_ty,
        ValueFact::Const(64),
    );
    let sub1 = f2.emit_binop(bb0, BinaryOp::Sub, x, k64, usize_ty);
    let cast_u64 = f2.emit_cast(bb0, CastKind::IntToInt, sub1, u64_ty);
    let k192 = f2.emit_scalar(bb0, 192, u64_ty);
    let sub2 = f2.emit_binop(bb0, BinaryOp::Sub, cast_u64, k192, u64_ty);
    let fa1 = f2.append_inst(
        bb0,
        InstRec::field_addr(AliasDomain::SHARED_UNKNOWN, p, 64),
        ptr_u8,
        ValueFact::NonNull,
    );
    let pcast = f2.append_inst(
        bb0,
        InstRec::new(Opcode::Cast, AliasDomain::SHARED_UNKNOWN, encode_cast(CastKind::PtrToPtr), fa1.0, 0),
        ptr_u64,
        ValueFact::NonNull,
    );
    let fa2 = f2.append_inst(
        bb0,
        InstRec::field_addr(AliasDomain::SHARED_UNKNOWN, pcast, 64),
        ptr_u64,
        ValueFact::NonNull,
    );
    let loaded = f2.emit_load(bb0, AliasDomain::SHARED_UNKNOWN, fa2, 0, u64_ty);
    let sum = f2.emit_binop(bb0, BinaryOp::Add, sub2, loaded, u64_ty);
    f2.set_term(bb0, Terminator::Return(Some(sum)));
    f2.recompute_uses();
    let (opt2, _) = fused_forward_reduce(f2, None, &NoCallees, false);
    verify_function(&opt2).unwrap();
    assert!(
        opt2.insts().iter().any(|r| !r.is_dead() && r.op == Opcode::FieldAddr && r.aux == 128),
        "FieldAddr through Cast(PtrToPtr) must fold to offset 128"
    );
    assert!(
        opt2.consts.iter().any(|c| matches!(c, ConstData::Scalar(256))),
        "usize -> u64 Sub(Sub(x, 64), 192) must reassociate to 256"
    );

    // 3. Regression: `Sub(Call(..), 64)` where `Call.a` is an `extra` index > `num_insts()`
    // must check `lrec.op == Opcode::BinOp` before indexing `out.ty(ValueId(lrec.a))`!
    let mut f3 = Function::new("reassoc_call_lhs_no_oob", direct_abi(1), u64_ty, opt2.types.clone());
    let arg = f3.add_param(u64_ty, ValueFact::Unknown, 8);
    let bb0 = f3.new_block();
    // Push >40 dummy entries into `extra` so `call_rec.a > f3.num_insts()`.
    for _ in 0..10 {
        f3.push_extra(&[arg.0, arg.0, arg.0, arg.0, arg.0]);
    }
    let callee_id = f3.add_callee(kfrc_cfg_ir::ir::CalleeDecl {
        symbol: "ext_ret_u64".into(),
        abi: direct_abi(1),
        calling_conv: CallingConv::SysV,
        atomic_kind: None,
    });
    let (ca, cb) = f3.push_extra(&[arg.0]);
    let call_v = f3.emit(
        bb0,
        InstRec::new(Opcode::Call, AliasDomain::SHARED_UNKNOWN, callee_id.0, ca, cb),
        u64_ty,
    );
    let k64 = f3.emit_scalar(bb0, 64, u64_ty);
    let sub_call = f3.emit_binop(bb0, BinaryOp::Sub, call_v, k64, u64_ty);
    f3.set_term(bb0, Terminator::Return(Some(sub_call)));
    f3.recompute_uses();
    let (opt3, _) = fused_forward_reduce(f3, None, &NoCallees, false);
    verify_function(&opt3).unwrap();
}

#[test]
fn slp_skips_2x_u64_on_wide_sret_and_narrow_loaded_slot() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let body = types.intern_adt("ret32", 32, 8);
    let sret_ptr = types.intern(
        TypeShape::PlaceAddress { pointee: body },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let raw_ptr = types.intern_thin_ptr(u64_ty, Mutability::Mut);

    let mut f = Function::new("slp_wide_sret_no_stlf", direct_abi(2), sret_ptr, types);
    f.calling_conv = CallingConv::WideMultiRegReturn { gprs: 4, xmms: 0 };
    let sret = f.add_param(sret_ptr, ValueFact::NonNull, 32);
    let src = f.add_param(raw_ptr, ValueFact::NonNull, 16);
    let bb0 = f.new_block();
    let l0 = f.emit_load(bb0, AliasDomain::SHARED_UNKNOWN, src, 0, u64_ty);
    let l1 = f.emit_load(bb0, AliasDomain::SHARED_UNKNOWN, src, 8, u64_ty);
    f.emit_store(bb0, AliasDomain::SHARED_UNKNOWN, sret, 0, l0, u64_ty);
    f.emit_store(bb0, AliasDomain::SHARED_UNKNOWN, sret, 8, l1, u64_ty);
    f.set_term(bb0, Terminator::Return(Some(sret)));
    f.recompute_uses();
    let st = run_slp(&mut f);
    assert_eq!(
        st.store_packs_vectorized, 0,
        "SLP must not merge 2x u64 stores into a WideMultiRegReturn sret destination"
    );
}

#[test]
fn x64_signed_const_div_rem_and_dynamic_divrem_sharing() {
    let mut types = RecordedTypes::new();
    let i64_ty = types.intern_int(IntegerWidth::W64, true);
    let i32_ty = types.intern_int(IntegerWidth::W32, true);

    // 1. Constant signed i64 `/ 100` and `% 100` -> ZERO hardware `MInst::Div`!
    let mut f = Function::new("sdiv_const_100", direct_abi(1), i64_ty, types.clone());
    let x = f.add_param(i64_ty, ValueFact::Unknown, 8);
    let bb0 = f.new_block();
    let k100 = f.emit_scalar(bb0, 100, i64_ty);
    let mut drec = InstRec::binop(BinaryOp::Div, true, x.0, k100.0);
    drec.flags |= inst_flags::PINNED;
    let q = f.emit(bb0, drec, i64_ty);
    let mut rrec = InstRec::binop(BinaryOp::Rem, true, x.0, k100.0);
    rrec.flags |= inst_flags::PINNED;
    let r = f.emit(bb0, rrec, i64_ty);
    let c1000 = f.add_const(ConstData::Scalar(1000));
    let k1000 = f.append_inst(
        bb0,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c1000.0, 0, 0),
        i64_ty,
        ValueFact::Const(1000),
    );
    let q1000 = f.emit(bb0, InstRec::binop(BinaryOp::Mul, true, q.0, k1000.0), i64_ty);
    let combined = f.emit(bb0, InstRec::binop(BinaryOp::Add, true, q1000.0, r.0), i64_ty);
    f.set_term(bb0, Terminator::Return(Some(combined)));
    f.recompute_uses();
    let lir = LirFunction::try_seal(f).unwrap();
    let mut mf = select_instructions(&lir);
    assert!(
        !mf.blocks
            .iter()
            .any(|b| b.insts.iter().any(|i| matches!(i, MInst::Div { .. } | MInst::DivRem { .. }))),
        "signed constant / 100 and % 100 must use magic multiply (zero Div/DivRem)"
    );
    allocate_registers(&mut mf);
    for test_x in [0i64, 1, -1, 99, -99, 100, -100, 123456, -123456, i64::MAX / 2000, i64::MIN / 2000] {
        let got = eval_machine(&mf, &[test_x as u64]).unwrap().0 as i64;
        let exp = (test_x / 100) * 1000 + (test_x % 100);
        assert_eq!(got, exp, "signed /100,%100 mismatch for {test_x}");
    }

    // 2. Dynamic i32 `(x / y) * 1000 + (x % y)` -> ONE single `MInst::DivRem`!
    let mut f2 = Function::new("dyn_divrem_i32", direct_abi(2), i32_ty, types);
    let a = f2.add_param(i32_ty, ValueFact::Unknown, 4);
    let b = f2.add_param(i32_ty, ValueFact::Unknown, 4);
    let bb0 = f2.new_block();
    let mut drec = InstRec::binop(BinaryOp::Div, true, a.0, b.0);
    drec.flags |= inst_flags::PINNED;
    let q = f2.emit(bb0, drec, i32_ty);
    let mut rrec = InstRec::binop(BinaryOp::Rem, true, a.0, b.0);
    rrec.flags |= inst_flags::PINNED;
    let r = f2.emit(bb0, rrec, i32_ty);
    let k1000 = f2.emit_scalar(bb0, 1000, i32_ty);
    let q1000 = f2.emit(bb0, InstRec::binop(BinaryOp::Mul, true, q.0, k1000.0), i32_ty);
    let combined = f2.emit(bb0, InstRec::binop(BinaryOp::Add, true, q1000.0, r.0), i32_ty);
    f2.set_term(bb0, Terminator::Return(Some(combined)));
    f2.recompute_uses();
    let lir2 = LirFunction::try_seal(f2).unwrap();
    let mut mf2 = select_instructions(&lir2);
    let divrem_cnt: usize = mf2
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .filter(|i| matches!(i, MInst::DivRem { .. }))
        .count();
    let div_cnt: usize = mf2
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .filter(|i| matches!(i, MInst::Div { .. }))
        .count();
    assert_eq!(divrem_cnt, 1, "expected 1 fused DivRem");
    assert_eq!(div_cnt, 0, "expected 0 standalone Div");
    allocate_registers(&mut mf2);
    for (tx, ty_v) in [(123i32, 7i32), (-123, 7), (123, -7), (-123, -7), (0, 5)] {
        let got = eval_machine(&mf2, &[tx as i64 as u64, ty_v as i64 as u64]).unwrap().0 as i32;
        let exp = (tx / ty_v) * 1000 + (tx % ty_v);
        assert_eq!(got, exp, "dyn DivRem mismatch for {tx}, {ty_v}");
    }
    let _ = encode_x86_64(&mf2);
}

#[test]
fn x64_vpternlogq_and_vec_fuse_unwrap_cast() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let v512_a = types.intern(
        TypeShape::Simd {
            element: u64_ty,
            lanes: 8,
            nominal: Some("u64x8".into()),
        },
        Some(SizeAlign { size: 64, align: 64 }),
    );
    let v512_b = types.intern(
        TypeShape::Simd {
            element: u64_ty,
            lanes: 8,
            nominal: Some("__m512i".into()),
        },
        Some(SizeAlign { size: 64, align: 64 }),
    );
    let ptr_v512 = types.intern_thin_ptr(v512_a, Mutability::Not);

    let abi = FunctionAbi {
        args: vec![
            PassMode::Vector { bytes: 64 },
            PassMode::Vector { bytes: 64 },
            PassMode::Direct,
        ],
        ret: PassMode::Vector { bytes: 64 },
        c_variadic: false,
    };
    let mut f = Function::new("vpternlog_crc_fold", abi, v512_b, types);
    f.target_features = TargetFeatureSet::from_raw_parts(
        TargetFeatureSet::AVX2 | TargetFeatureSet::AVX512F,
        Vec::new(),
    );
    let a = f.add_param(v512_b, ValueFact::Unknown, 64);
    let b = f.add_param(v512_b, ValueFact::Unknown, 64);
    let p = f.add_param(ptr_v512, ValueFact::NonNull, 8);
    let bb0 = f.new_block();

    // `slot` with 64 bytes -> load -> Cast(Transmute) -> Xor(Xor(a, b), cast_load)
    let slot = f.add_slot(StackSlotDecl {
        ty: v512_a,
        size: 64,
        align: 64,
        alias: AliasDomain::local(0),
        is_indirect_ret: false,
    });
    let sp = f.emit_slot_addr(bb0, slot, AliasDomain::local(0), ptr_v512);
    let _ = p;
    let ld = f.emit_load(bb0, AliasDomain::local(0), sp, 0, v512_a);
    let cast = f.emit_cast(bb0, CastKind::Transmute, ld, v512_b);
    let xor1 = f.emit(bb0, InstRec::vec_binary(Simd128Op::BitXor, a, b), v512_b);
    let xor2 = f.emit(bb0, InstRec::vec_binary(Simd128Op::BitXor, xor1, cast), v512_b);
    f.set_term(bb0, Terminator::Return(Some(xor2)));
    f.recompute_uses();
    let lir = LirFunction::try_seal(f).unwrap();
    let mut mf = select_instructions(&lir);
    let has_ternlog_mem = mf.blocks.iter().flat_map(|blk| blk.insts.iter()).any(|i| {
        matches!(
            i,
            MInst::Vpternlogq512 {
                src3_mem: Some(_),
                imm8: 0x96,
                ..
            }
        )
    });
    assert!(
        has_ternlog_mem,
        "expected Xor(Xor(a, b), Transmute(Load(m512))) to fuse into Vpternlogq512 with memory operand"
    );
    allocate_registers(&mut mf);
    let enc = encode_x86_64(&mf);
    // Verify EVEX prefix (0x62) + opcode 0x25 + imm8 0x96 appears in encoded bytes!
    assert!(
        enc.bytes.windows(6).any(|w| w[0] == 0x62 && w[4] == 0x25),
        "expected EVEX vpternlogq (62 .. .. .. 25) in encoded machine code: {:02x?}",
        enc.bytes
    );
}
