//! Wave 6 regression tests:
//! - 6A (`copy_fwd_dom` + `slot_tag_thread`): Dominator-tree `CopyBytes` forwarding across
//!   disjoint slots, byte-range non-overlap stores, pure allocator calls (`exchange_malloc`),
//!   and slot-tag jump threading across wide `Result`/`ControlFlow` diamonds.
//! - 6B (`phi_three_way_cmp`): 1-byte signed/unsigned SROA (`Ordering <-> Option<Ordering>`)
//!   + `BlockParam(Cmp1, Cmp2)` jump threading collapsing lexicographical `PartialOrd` into direct
//!   `cmp + jcc`.
//! - 6C (`wave6_algebra`): `UnaryOp::Not(Cmp)` inversion, `Eq/Ne(Sub(a, b), 0)` folding,
//!   `SaturatingSub(x, 0)` / `SaturatingAdd(x, 0)` identity folding, and negative-constant
//!   stride `IndexAddr` addressing-mode folding (`hashbrown::Bucket::as_ptr`).

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{
    BinaryOp, CastKind, EnumLayout, FieldLayout, FunctionAbi, IntegerIntrinsic, IntegerWidth,
    Mutability, PassMode, RecordedTypes, SizeAlign, TagEncoding, TypeShape, UnaryOp,
};
use kfrc_cfg_ir::SirFunction;
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::eval::{EvalValue, Memory, eval_function_with_memory};
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32, StackSlotDecl, Terminator,
    ValueFact, decode_binop, encode_binop, encode_cast, encode_unop,
};
use kfrc_cfg_opt::forward::NoCallees;
use kfrc_cfg_opt::lowering::lower_sir_to_lir;
use kfrc_cfg_opt::{OptConfig, optimize_function};
use kfrc_cfg_x64::eval::eval_machine;
use kfrc_cfg_x64::lower_to_x86_64;
use kfrc_cfg_x64::mir::MInst;

fn jt(block: BlockId) -> JumpTarget {
    JumpTarget {
        block,
        args: RangeU32::default(),
    }
}

#[test]
fn wave6a_slot_tag_thread_and_cross_block_copy_fwd_collapse_wide_result_diamond() {
    // Models an inlined wide `Result<Payload72, Error120>?` diamond:
    //   entry:  CopyBytes(s1, s0, 128); CopyBytes(s2, s0, 128);
    //           if Load(s1 + 0) != OK_TAG { goto err_bb } else { goto ok_bb }
    //   ok_bb:  CopyBytes(cf + 8, s2 + 8, 72); Store(cf + 0, OK_TAG); goto join
    //   err_bb: CopyBytes(cf, s2, 128); goto join
    //   join:   CopyBytes(out_slot, cf, 128);
    //           if Load(cf + 0) != OK_TAG { goto ret_err } else { goto ret_ok }
    //   ret_ok: CopyBytes(dst_ok, out_slot + 8, 72); return 1
    //   ret_err: CopyBytes(dst_err, out_slot, 128); return 0
    //
    // After Wave 6A, `s1`, `s2`, `cf`, and `out_slot` collapse: `ret_ok` copies directly from
    // `s0 + 8` and `ret_err` copies directly from `s0`, with `join` completely bypassed!
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let buf128_ty = types.intern(
        TypeShape::Adt {
            name: "WideRes128".into(),
        },
        Some(SizeAlign {
            size: 128,
            align: 8,
        }),
    );
    let ptr_u8_ty = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: buf128_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    let mut f = Function::new(
        "wave6a_wide_result_diamond",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let p_in = f.add_param(ptr_u8_ty, ValueFact::NonNull, 0);
    let p_dst_ok = f.add_param(ptr_u8_ty, ValueFact::NonNull, 1);
    let p_dst_err = f.add_param(ptr_u8_ty, ValueFact::NonNull, 2);

    let bb_entry = f.new_block();
    let bb_ok = f.new_block();
    let bb_err = f.new_block();
    let bb_join = f.new_block();
    let bb_ret_ok = f.new_block();
    let bb_ret_err = f.new_block();

    let mut mk_slot = |idx: u32| {
        let alias = AliasDomain::local(idx);
        let sid = f.add_slot(StackSlotDecl {
            ty: buf128_ty,
            size: 128,
            align: 8,
            alias,
            is_indirect_ret: false,
        });
        (sid, alias)
    };
    let (s0, a0) = mk_slot(0);
    let (s1, a1) = mk_slot(1);
    let (s2, a2) = mk_slot(2);
    let (s_cf, a_cf) = mk_slot(3);
    let (s_out, a_out) = mk_slot(4);

    let ok_tag = 0x8000_0000_0000_0000u64;
    let c128_id = f.add_const(ConstData::Scalar(128));
    let c72_id = f.add_const(ConstData::Scalar(72));
    let cok_id = f.add_const(ConstData::Scalar(u128::from(ok_tag)));
    let c0_id = f.add_const(ConstData::Scalar(0));
    let c1_id = f.add_const(ConstData::Scalar(1));

    // entry: init s0 from p_in, copy s0 -> s1 and s0 -> s2, branch on Load(s1 + 0) != OK_TAG
    let v_s0 = f.append_inst(bb_entry, InstRec::new(Opcode::SlotAddr, a0, s0.0, 0, 0), ptr_u8_ty, ValueFact::NonNull);
    let v_s1 = f.append_inst(bb_entry, InstRec::new(Opcode::SlotAddr, a1, s1.0, 0, 0), ptr_u8_ty, ValueFact::NonNull);
    let v_s2 = f.append_inst(bb_entry, InstRec::new(Opcode::SlotAddr, a2, s2.0, 0, 0), ptr_u8_ty, ValueFact::NonNull);
    let v_128 = f.append_inst(bb_entry, InstRec::new(Opcode::Const, AliasDomain::NONE, c128_id.0, 0, 0), u64_ty, ValueFact::Const(128));
    let (ea, eb) = f.push_extra(&[v_s0.0, p_in.0, v_128.0]);
    f.append_inst(bb_entry, InstRec::new(Opcode::CopyBytes, a0, 1, ea, eb), unit_ty, ValueFact::Unknown);
    let (ea, eb) = f.push_extra(&[v_s1.0, v_s0.0, v_128.0]);
    f.append_inst(bb_entry, InstRec::new(Opcode::CopyBytes, a1, 1, ea, eb), unit_ty, ValueFact::Unknown);
    let (ea, eb) = f.push_extra(&[v_s2.0, v_s0.0, v_128.0]);
    f.append_inst(bb_entry, InstRec::new(Opcode::CopyBytes, a2, 1, ea, eb), unit_ty, ValueFact::Unknown);
    let v_tag1 = f.append_inst(bb_entry, InstRec::new(Opcode::Load, a1, 0, v_s1.0, 0), u64_ty, ValueFact::Unknown);
    let v_ok_c = f.append_inst(bb_entry, InstRec::new(Opcode::Const, AliasDomain::NONE, cok_id.0, 0, 0), u64_ty, ValueFact::Const(ok_tag));
    let v_cmp1 = f.append_inst(bb_entry, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Ne), v_tag1.0, v_ok_c.0), bool_ty, ValueFact::Unknown);
    f.set_term(bb_entry, Terminator::Branch { cond: v_cmp1, then_target: jt(bb_err), else_target: jt(bb_ok) });

    // ok_bb: CopyBytes(cf + 8, s2 + 8, 72); Store(cf + 0, OK_TAG); goto join
    let v_cf_ok = f.append_inst(bb_ok, InstRec::new(Opcode::SlotAddr, a_cf, s_cf.0, 0, 0), ptr_u8_ty, ValueFact::NonNull);
    let v_cf_ok8 = f.append_inst(bb_ok, InstRec::new(Opcode::FieldAddr, a_cf, 8, v_cf_ok.0, 0), ptr_u8_ty, ValueFact::NonNull);
    let v_s2_8 = f.append_inst(bb_ok, InstRec::new(Opcode::FieldAddr, a2, 8, v_s2.0, 0), ptr_u8_ty, ValueFact::NonNull);
    let v_72 = f.append_inst(bb_ok, InstRec::new(Opcode::Const, AliasDomain::NONE, c72_id.0, 0, 0), u64_ty, ValueFact::Const(72));
    let (ea, eb) = f.push_extra(&[v_cf_ok8.0, v_s2_8.0, v_72.0]);
    f.append_inst(bb_ok, InstRec::new(Opcode::CopyBytes, a_cf, 1, ea, eb), unit_ty, ValueFact::Unknown);
    f.append_inst(bb_ok, InstRec::new(Opcode::Store, a_cf, 0, v_cf_ok.0, v_ok_c.0), unit_ty, ValueFact::Unknown);
    f.set_term(bb_ok, Terminator::Goto(jt(bb_join)));

    // err_bb: CopyBytes(cf, s2, 128); goto join
    let v_cf_err = f.append_inst(bb_err, InstRec::new(Opcode::SlotAddr, a_cf, s_cf.0, 0, 0), ptr_u8_ty, ValueFact::NonNull);
    let (ea, eb) = f.push_extra(&[v_cf_err.0, v_s2.0, v_128.0]);
    f.append_inst(bb_err, InstRec::new(Opcode::CopyBytes, a_cf, 1, ea, eb), unit_ty, ValueFact::Unknown);
    f.set_term(bb_err, Terminator::Goto(jt(bb_join)));

    // join: CopyBytes(out_slot, cf, 128); if Load(cf + 0) != OK_TAG goto ret_err else ret_ok
    let v_cf_j = f.append_inst(bb_join, InstRec::new(Opcode::SlotAddr, a_cf, s_cf.0, 0, 0), ptr_u8_ty, ValueFact::NonNull);
    let v_out_j = f.append_inst(bb_join, InstRec::new(Opcode::SlotAddr, a_out, s_out.0, 0, 0), ptr_u8_ty, ValueFact::NonNull);
    let (ea, eb) = f.push_extra(&[v_out_j.0, v_cf_j.0, v_128.0]);
    f.append_inst(bb_join, InstRec::new(Opcode::CopyBytes, a_out, 1, ea, eb), unit_ty, ValueFact::Unknown);
    let v_tag2 = f.append_inst(bb_join, InstRec::new(Opcode::Load, a_cf, 0, v_cf_j.0, 0), u64_ty, ValueFact::Unknown);
    let v_cmp2 = f.append_inst(bb_join, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Ne), v_tag2.0, v_ok_c.0), bool_ty, ValueFact::Unknown);
    f.set_term(bb_join, Terminator::Branch { cond: v_cmp2, then_target: jt(bb_ret_err), else_target: jt(bb_ret_ok) });

    // ret_ok: CopyBytes(dst_ok, out_slot + 8, 72); return 1
    let v_out_ok = f.append_inst(bb_ret_ok, InstRec::new(Opcode::SlotAddr, a_out, s_out.0, 0, 0), ptr_u8_ty, ValueFact::NonNull);
    let v_out_ok8 = f.append_inst(bb_ret_ok, InstRec::new(Opcode::FieldAddr, a_out, 8, v_out_ok.0, 0), ptr_u8_ty, ValueFact::NonNull);
    let v_72_2 = f.append_inst(bb_ret_ok, InstRec::new(Opcode::Const, AliasDomain::NONE, c72_id.0, 0, 0), u64_ty, ValueFact::Const(72));
    let (ea, eb) = f.push_extra(&[p_dst_ok.0, v_out_ok8.0, v_72_2.0]);
    f.append_inst(bb_ret_ok, InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, ea, eb), unit_ty, ValueFact::Unknown);
    let v_ret1 = f.append_inst(bb_ret_ok, InstRec::new(Opcode::Const, AliasDomain::NONE, c1_id.0, 0, 0), u64_ty, ValueFact::Const(1));
    f.set_term(bb_ret_ok, Terminator::Return(Some(v_ret1)));

    // ret_err: CopyBytes(dst_err, out_slot, 128); return 0
    let v_out_err = f.append_inst(bb_ret_err, InstRec::new(Opcode::SlotAddr, a_out, s_out.0, 0, 0), ptr_u8_ty, ValueFact::NonNull);
    let (ea, eb) = f.push_extra(&[p_dst_err.0, v_out_err.0, v_128.0]);
    f.append_inst(bb_ret_err, InstRec::new(Opcode::CopyBytes, AliasDomain::SHARED_UNKNOWN, 1, ea, eb), unit_ty, ValueFact::Unknown);
    let v_ret0 = f.append_inst(bb_ret_err, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0), u64_ty, ValueFact::Const(0));
    f.set_term(bb_ret_err, Terminator::Return(Some(v_ret0)));

    let run_eval = |func: &Function, tag: u64, overlap: bool| -> (u64, Vec<u64>, Vec<u64>) {
        let mut mem = Memory::new();
        let src = mem.alloc(144, 8);
        let dst_ok = if overlap { src + 16 } else { mem.alloc(128, 8) };
        let dst_err = if overlap { src + 8 } else { mem.alloc(128, 8) };
        mem.write_bytes(dst_ok, &[0; 128]).unwrap();
        mem.write_bytes(dst_err, &[0; 128]).unwrap();
        mem.write_u64(src, tag).unwrap();
        for i in 1..16u64 {
            mem.write_u64(src + i * 8, 0x1000 + i * 17).unwrap();
        }
        let res = eval_function_with_memory(
            func,
            &[
                EvalValue::Scalar(src),
                EvalValue::Scalar(dst_ok),
                EvalValue::Scalar(dst_err),
            ],
            &HashMap::default(),
            &mut mem,
        )
        .unwrap();
        let ok_words = (0..9u64).map(|i| mem.read_u64(dst_ok + i * 8).unwrap()).collect();
        let err_words = (0..16u64).map(|i| mem.read_u64(dst_err + i * 8).unwrap()).collect();
        let EvalValue::Scalar(rv) = res.value else {
            panic!("expected scalar return");
        };
        (rv, ok_words, err_words)
    };

    let cases = [(ok_tag, false), (7, false), (ok_tag, true), (7, true)];
    let expected = cases.map(|(tag, overlap)| run_eval(&f, tag, overlap));

    let (opt, _st) = optimize_function(f, &NoCallees, OptConfig::default());
    kfrc_cfg_ir::verify::verify_function(&opt).expect("optimized IR must verify");

    // Count remaining live CopyBytes: originally 8, after Wave 6A forwarding + slot_tag_thread
    // only the initial load into s0 (or direct p_in!) and the 2 final output copies remain (<= 3).
    let live_copies: usize = opt
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|&&v| !opt.inst(v).is_dead() && opt.inst(v).op == Opcode::CopyBytes)
        .count();
    assert!(
        live_copies <= 3,
        "expected <= 3 CopyBytes after 6A copy_fwd_dom + slot_tag_thread, got {live_copies}"
    );
    // The evaluator uses a temporary for CopyBytes, so also check the IR's
    // non-overlap contract. Raw inputs and outputs may refer to one buffer.
    for &v in opt.blocks.iter().flat_map(|b| &b.insts) {
        let r = opt.inst(v);
        if r.op == Opcode::CopyBytes && !r.is_dead() {
            let args = opt.extra_slice(r.a, r.b);
            assert!(args[..2].iter().any(|&ptr| {
                kfrc_cfg_ir::pointer::trace_slot_offset(&opt, kfrc_cfg_ir::ir::ValueId(ptr)).is_some()
            }));
        }
    }
    assert_eq!(cases.map(|(tag, overlap)| run_eval(&opt, tag, overlap)), expected);
}

#[test]
fn wave6b_block_param_ordering_jump_threading_and_1b_sroa() {
    // Models lexicographical `PartialOrd::lt` on `(u32, u32)`:
    //   c1 = Cmp(a0, b0); if a0 != b0 { goto merge(c1) } else { goto second }
    //   second: c2 = Cmp(a1, b1); goto merge(c2)
    //   merge(bp: Ordering):
    //     Store(slot_1b, bp); opt = Load(slot_1b) as Option<Ordering>
    //     disc = Discriminant(opt); if disc == 0 /* None */ { return 0 } else { goto chk }
    //   chk:
    //     ord = VariantPayload(opt) as i8; if ord < 0 { return 1 } else { return 0 }
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let i8_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: true,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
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
    let ord_ty = types.intern(
        TypeShape::Adt {
            name: "core::cmp::Ordering".into(),
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    types.enums.insert(
        ord_ty,
        EnumLayout {
            tag: Some(FieldLayout {
                offset: 0,
                ty: i8_ty,
            }),
            encoding: TagEncoding::Direct {
                discriminants: vec![u128::from(0xffu8), 0, 1],
            },
        },
    );
    types.record_semantic_enum(ord_ty, vec![u128::from(0xffu8), 0, 1]);
    let opt_ord_ty = types.intern(
        TypeShape::Adt {
            name: "core::option::Option<core::cmp::Ordering>".into(),
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    types.enums.insert(
        opt_ord_ty,
        EnumLayout {
            tag: Some(FieldLayout {
                offset: 0,
                ty: u8_ty,
            }),
            encoding: TagEncoding::Niche {
                untagged_variant: 1, // Some
                niche_variants: 0..=0,
                niche_start: 2,
            },
        },
    );
    types.record_semantic_enum(opt_ord_ty, vec![0, 1]);
    let ptr_opt_ty = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Mut,
            pointee: opt_ord_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    let mut f = Function::new(
        "wave6b_lex_lt",
        FunctionAbi {
            args: vec![
                PassMode::Direct,
                PassMode::Direct,
                PassMode::Direct,
                PassMode::Direct,
            ],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let a0 = f.add_param(u32_ty, ValueFact::Unknown, 0);
    let a1 = f.add_param(u32_ty, ValueFact::Unknown, 1);
    let b0 = f.add_param(u32_ty, ValueFact::Unknown, 2);
    let b1 = f.add_param(u32_ty, ValueFact::Unknown, 3);

    let bb0 = f.new_block();
    let bb_second = f.new_block();
    let bb_merge = f.new_block();
    let bb_chk = f.new_block();
    let bb_true = f.new_block();
    let bb_false = f.new_block();

    let slot_alias = AliasDomain::local(0);
    let slot_1b = f.add_slot(StackSlotDecl {
        ty: opt_ord_ty,
        size: 1,
        align: 1,
        alias: slot_alias,
        is_indirect_ret: false,
    });

    // bb0: c1 = Cmp(a0, b0); if a0 != b0 goto merge(c1) else second
    let c1 = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Cmp), a0.0, b0.0),
        i8_ty,
        ValueFact::Unknown,
    );
    let ne0 = f.append_inst(
        bb0,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Ne), a0.0, b0.0),
        bool_ty,
        ValueFact::Unknown,
    );
    let args1 = f.push_edge_args(&[c1]);
    f.set_term(
        bb0,
        Terminator::Branch {
            cond: ne0,
            then_target: JumpTarget {
                block: bb_merge,
                args: args1,
            },
            else_target: jt(bb_second),
        },
    );

    // bb_second: c2 = Cmp(a1, b1); goto merge(c2)
    let c2 = f.append_inst(
        bb_second,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Cmp), a1.0, b1.0),
        i8_ty,
        ValueFact::Unknown,
    );
    let args2 = f.push_edge_args(&[c2]);
    f.set_term(
        bb_second,
        Terminator::Goto(JumpTarget {
            block: bb_merge,
            args: args2,
        }),
    );

    // bb_merge(bp: i8): store to 1B slot, load as Option<Ordering>, check Discriminant
    let bp = f.add_block_param(bb_merge, i8_ty);
    let sa = f.append_inst(
        bb_merge,
        InstRec::new(Opcode::SlotAddr, slot_alias, slot_1b.0, 0, 0),
        ptr_opt_ty,
        ValueFact::NonNull,
    );
    f.append_inst(
        bb_merge,
        InstRec::new(Opcode::Store, slot_alias, 0, sa.0, bp.0),
        unit_ty,
        ValueFact::Unknown,
    );
    let opt = f.append_inst(
        bb_merge,
        InstRec::new(Opcode::Load, slot_alias, 0, sa.0, 0),
        opt_ord_ty,
        ValueFact::Unknown,
    );
    let disc = f.append_inst(
        bb_merge,
        InstRec::new(Opcode::Discriminant, AliasDomain::NONE, 0, opt.0, 0),
        u8_ty,
        ValueFact::Unknown,
    );
    let c0_u8 = f.add_const(ConstData::Scalar(0));
    let v_none = f.append_inst(
        bb_merge,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0_u8.0, 0, 0),
        u8_ty,
        ValueFact::Const(0),
    );
    let is_none = f.append_inst(
        bb_merge,
        InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), disc.0, v_none.0),
        bool_ty,
        ValueFact::Unknown,
    );
    f.set_term(
        bb_merge,
        Terminator::Branch {
            cond: is_none,
            then_target: jt(bb_false),
            else_target: jt(bb_chk),
        },
    );

    // bb_chk: extract payload, cast to i8, test < 0
    let payload = f.append_inst(
        bb_chk,
        InstRec::new(Opcode::VariantPayload, AliasDomain::NONE, 1, opt.0, 0),
        ord_ty,
        ValueFact::Unknown,
    );
    let ord_i8 = f.append_inst(
        bb_chk,
        InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::Transmute), payload.0, 0),
        i8_ty,
        ValueFact::Unknown,
    );
    let c0_i8 = f.add_const(ConstData::Scalar(0));
    let v_zero = f.append_inst(
        bb_chk,
        InstRec::new(Opcode::Const, AliasDomain::NONE, c0_i8.0, 0, 0),
        i8_ty,
        ValueFact::Const(0),
    );
    let mut lt_rec = InstRec::new(
        Opcode::BinOp,
        AliasDomain::NONE,
        encode_binop(BinaryOp::Lt),
        ord_i8.0,
        v_zero.0,
    );
    lt_rec.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
    let is_lt = f.append_inst(bb_chk, lt_rec, bool_ty, ValueFact::Unknown);
    f.set_term(
        bb_chk,
        Terminator::Branch {
            cond: is_lt,
            then_target: jt(bb_true),
            else_target: jt(bb_false),
        },
    );

    let c1_u64 = f.add_const(ConstData::Scalar(1));
    let r1 = f.append_inst(bb_true, InstRec::new(Opcode::Const, AliasDomain::NONE, c1_u64.0, 0, 0), u64_ty, ValueFact::Const(1));
    f.set_term(bb_true, Terminator::Return(Some(r1)));
    let c0_u64 = f.add_const(ConstData::Scalar(0));
    let r0 = f.append_inst(bb_false, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_u64.0, 0, 0), u64_ty, ValueFact::Const(0));
    f.set_term(bb_false, Terminator::Return(Some(r0)));

    let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
    kfrc_cfg_ir::verify::verify_function(&opt_f).expect("optimized IR must verify");

    let has_cmp = opt_f.blocks.iter().flat_map(|b| &b.insts).any(|&v| {
        let r = opt_f.inst(v);
        !r.is_dead() && r.op == Opcode::BinOp && decode_binop(r.aux) == BinaryOp::Cmp
    });
    assert!(!has_cmp, "expected all BinaryOp::Cmp to fold after Wave 6B");
    assert_eq!(
        opt_f.live_slot_count(),
        0,
        "expected 1B Ordering/Option<Ordering> slot to be retired/compacted by 6B SROA"
    );

    let lir = lower_sir_to_lir(SirFunction::new(opt_f)).expect("lower_sir_to_lir");
    let lowered = lower_to_x86_64(&lir);
    for (x0, x1, y0, y1) in [
        (1u64, 5, 2, 0),
        (2, 0, 1, 5),
        (5, 3, 5, 4),
        (5, 4, 5, 4),
        (5, 5, 5, 4),
        (0, 0, 0, 0),
    ] {
        let want = u64::from((x0, x1) < (y0, y1));
        let got = eval_machine(&lowered.mfunc, &[x0, x1, y0, y1]).expect("eval_machine").0;
        assert_eq!(got, want, "mismatch for ({x0},{x1}) < ({y0},{y1})");
    }
}

#[test]
fn wave6c_algebra_not_cmp_sub_zero_saturating_and_neg_stride_index_addr() {
    // Verifies:
    // 1. `UnaryOp::Not(Ne(x, 16))` -> `Eq(x, 16)` (no UnaryOp::Not remains)
    // 2. `Eq(Sub(46, x), 0)` -> `Eq(x, 46)` (no Sub remains)
    // 3. `SaturatingSub(x, 0)` -> `x` (no IntIntrinsic remains)
    // 4. `IndexAddr(base, -1, 16)` -> folded into `Lea [base - 16]` (no Shl/Add!)
    let mut types = RecordedTypes::new();
    let bool_ty = types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
    let u64_ty = types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let ptr_ty = types.intern(
        TypeShape::RawPointer {
            mutability: Mutability::Not,
            pointee: u64_ty,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    let mut f = Function::new(
        "wave6c_algebra_combo",
        FunctionAbi {
            args: vec![PassMode::Direct, PassMode::Direct],
            ret: PassMode::Direct,
            c_variadic: false,
        },
        u64_ty,
        types,
    );
    let p_x = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let p_ptr = f.add_param(ptr_ty, ValueFact::NonNull, 1);
    let bb = f.new_block();

    let c0_id = f.add_const(ConstData::Scalar(0));
    let c16_id = f.add_const(ConstData::Scalar(16));
    let c46_id = f.add_const(ConstData::Scalar(46));
    let cneg1_id = f.add_const(ConstData::Scalar(u128::from(u64::MAX)));

    let v0 = f.append_inst(bb, InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0), u64_ty, ValueFact::Const(0));
    let v16 = f.append_inst(bb, InstRec::new(Opcode::Const, AliasDomain::NONE, c16_id.0, 0, 0), u64_ty, ValueFact::Const(16));
    let v46 = f.append_inst(bb, InstRec::new(Opcode::Const, AliasDomain::NONE, c46_id.0, 0, 0), u64_ty, ValueFact::Const(46));
    let vneg1 = f.append_inst(bb, InstRec::new(Opcode::Const, AliasDomain::NONE, cneg1_id.0, 0, 0), u64_ty, ValueFact::Const(u64::MAX));

    let sat_id = f.add_intrinsic(IntegerIntrinsic::SaturatingSub);
    let (ea, eb) = f.push_extra(&[p_x.0, v0.0]);
    let v_sat = f.append_inst(bb, InstRec::new(Opcode::IntIntrinsic, AliasDomain::NONE, sat_id, ea, eb), u64_ty, ValueFact::Unknown);

    let v_ne = f.append_inst(bb, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Ne), v_sat.0, v16.0), bool_ty, ValueFact::Unknown);
    let v_not_ne = f.append_inst(bb, InstRec::new(Opcode::UnaryOp, AliasDomain::NONE, encode_unop(UnaryOp::Not), v_ne.0, 0), bool_ty, ValueFact::Unknown);

    let v_sub = f.append_inst(bb, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Sub), v46.0, v_sat.0), u64_ty, ValueFact::Unknown);
    let v_eq46 = f.append_inst(bb, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Eq), v_sub.0, v0.0), bool_ty, ValueFact::Unknown);

    let v_back = f.append_inst(bb, InstRec::new(Opcode::IndexAddr, AliasDomain::NONE, 16, p_ptr.0, vneg1.0), ptr_ty, ValueFact::Unknown);
    let v_back_u = f.append_inst(bb, InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::Transmute), v_back.0, 0), u64_ty, ValueFact::Unknown);
    let v_b1 = f.append_inst(bb, InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), v_not_ne.0, 0), u64_ty, ValueFact::Unknown);
    let v_b2 = f.append_inst(bb, InstRec::new(Opcode::Cast, AliasDomain::NONE, encode_cast(CastKind::IntToInt), v_eq46.0, 0), u64_ty, ValueFact::Unknown);
    let v_sum1 = f.append_inst(bb, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), v_b1.0, v_b2.0), u64_ty, ValueFact::Unknown);
    let v_sum = f.append_inst(bb, InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(BinaryOp::Add), v_back_u.0, v_sum1.0), u64_ty, ValueFact::Unknown);
    f.set_term(bb, Terminator::Return(Some(v_sum)));

    let (opt_f, _) = optimize_function(f, &NoCallees, OptConfig::default());
    kfrc_cfg_ir::verify::verify_function(&opt_f).expect("optimized IR must verify");

    for b in &opt_f.blocks {
        for &v in &b.insts {
            let r = opt_f.inst(v);
            if r.is_dead() {
                continue;
            }
            assert_ne!(r.op, Opcode::UnaryOp, "UnaryOp::Not(Ne) should have folded");
            assert_ne!(r.op, Opcode::IntIntrinsic, "SaturatingSub(x, 0) should have folded");
            if r.op == Opcode::BinOp {
                assert_ne!(decode_binop(r.aux), BinaryOp::Sub, "Eq(Sub(46, x), 0) should have folded");
            }
        }
    }

    let lir = lower_sir_to_lir(SirFunction::new(opt_f)).expect("lower_sir_to_lir");
    let lowered = lower_to_x86_64(&lir);
    let has_lea_neg16 = lowered.mfunc.blocks.iter().flat_map(|b| &b.insts).any(|mi| {
        matches!(mi, MInst::Lea { mem, .. } if mem.disp == -16 && mem.index.is_none())
    });
    assert!(has_lea_neg16, "expected IndexAddr(ptr, -1, 16) to lower to Lea [ptr - 16]");

    for x in [0u64, 16, 46, 99] {
        let base = 0x1000u64;
        let want = (base - 16) + u64::from(x == 16) + u64::from(x == 46);
        let got = eval_machine(&lowered.mfunc, &[x, base]).expect("eval_machine").0;
        assert_eq!(got, want, "mismatch for x={x}");
    }
}
