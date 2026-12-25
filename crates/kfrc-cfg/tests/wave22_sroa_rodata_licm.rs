//! Wave 22 regression tests:
//! - Non-power-of-2 small aggregate/enum (3/5/6/7B, e.g. `Result<[u8; 4], TryFromSliceError>`)
//!   whole-object `Load`/`Store` SROA splitting into field accesses (eliminates STLF stalls).
//! - `READONLY_CONST` `.rodata` stack-copy elision even when the local slot is indexed
//!   dynamically via `IndexAddr` (e.g. `const TABLE: [usize; N] = [...]; TABLE[idx]`).
//! - Field-disjoint `&mut self` store tracking in `run_alias_licm`, hoisting invariant fields
//!   from a loop that mutates disjoint fields of the same `Unique` root pointer.

use kfrc_body::{BinaryOp, CastKind, FunctionAbi, IntegerWidth, Mutability, RecordedTypes, SizeAlign, TypeShape};
use kfrc_cfg_ir::SirFunction;
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32, StackSlotDecl, Terminator,
    ValueFact,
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
fn wave1a_non_pow2_5byte_enum_sroa_promotes_and_matches_oracle() {
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern_unit();
    let bool_ty = types.intern_bool();
    let u8_ty = types.intern_int(IntegerWidth::W8, false);
    let u32_ty = types.intern_int(IntegerWidth::W32, false);
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let res5_ty = types.intern_adt("ResultU8x4Err", 5, 1);
    let ptr_res5 = types.intern_thin_ptr(res5_ty, Mutability::Mut);

    let mut f = Function::new("result_5b_sroa", FunctionAbi::direct(2), u64_ty, types);
    let cond_in = f.add_param(u32_ty, ValueFact::Unknown, 0);
    let payload_in = f.add_param(u32_ty, ValueFact::Unknown, 1);
    let s_src = f.add_slot(StackSlotDecl::new(res5_ty, 5, 1, AliasDomain::local(0)));
    let s_dst = f.add_slot(StackSlotDecl::new(res5_ty, 5, 1, AliasDomain::local(1)));

    let bb0 = f.new_block();
    let bb_ok = f.new_block();
    let bb_err = f.new_block();
    let bb_join = f.new_block();
    let bb_use_ok = f.new_block();
    let bb_use_err = f.new_block();

    f.emit(bb0, InstRec::new(Opcode::StorageLive, AliasDomain::NONE, s_src.0, 0, 0), unit_ty);
    f.emit(bb0, InstRec::new(Opcode::StorageLive, AliasDomain::NONE, s_dst.0, 0, 0), unit_ty);
    let a_src = f.emit_slot_addr(bb0, s_src, AliasDomain::local(0), ptr_res5);
    let a_dst = f.emit_slot_addr(bb0, s_dst, AliasDomain::local(1), ptr_res5);
    let c0_32 = f.emit_scalar(bb0, 0, u32_ty);
    let is_ok = f.emit_binop(bb0, BinaryOp::Ne, cond_in, c0_32, bool_ty);
    f.blocks[bb0.index()].term = Terminator::branch(is_ok, jt(bb_ok), jt(bb_err));

    let c0_u8 = f.emit_scalar(bb_ok, 0, u8_ty);
    f.emit_store(bb_ok, AliasDomain::local(0), a_src, 0, c0_u8, unit_ty);
    f.emit_store(bb_ok, AliasDomain::local(0), a_src, 1, payload_in, unit_ty);
    f.blocks[bb_ok.index()].term = Terminator::Goto(jt(bb_join));

    let c1_u8 = f.emit_scalar(bb_err, 1, u8_ty);
    f.emit_store(bb_err, AliasDomain::local(0), a_src, 0, c1_u8, unit_ty);
    f.blocks[bb_err.index()].term = Terminator::Goto(jt(bb_join));

    let whole = f.emit_load(bb_join, AliasDomain::local(0), a_src, 0, res5_ty);
    f.emit_store(bb_join, AliasDomain::local(1), a_dst, 0, whole, unit_ty);
    let tag = f.emit_load(bb_join, AliasDomain::local(1), a_dst, 0, u8_ty);
    f.blocks[bb_join.index()].term = Terminator::branch(tag, jt(bb_use_err), jt(bb_use_ok));

    let val = f.emit_load(bb_use_ok, AliasDomain::local(1), a_dst, 1, u32_ty);
    let val64 = f.emit_cast(bb_use_ok, CastKind::IntToInt, val, u64_ty);
    let c7 = f.emit_scalar(bb_use_ok, 7, u64_ty);
    let sum = f.emit_binop(bb_use_ok, BinaryOp::Add, val64, c7, u64_ty);
    f.blocks[bb_use_ok.index()].term = Terminator::Return(Some(sum));

    let c99 = f.emit_scalar(bb_use_err, 99, u64_ty);
    f.blocks[bb_use_err.index()].term = Terminator::Return(Some(c99));

    let (opt, _stats) = optimize_function(f, &NoCallees, OptConfig::default());
    let lir = lower_sir_to_lir(SirFunction::new(opt)).unwrap();
    let lowered = lower_to_x86_64(&lir);

    assert_eq!(
        lowered.mfunc.local_frame_bytes, 0,
        "5B Result<[u8; 4], ()> whole-object copy must SROA-split and promote to registers (got {}B)",
        lowered.mfunc.local_frame_bytes
    );

    assert_eq!(eval_machine(&lowered.mfunc, &[1, 0x1234_5678]).unwrap().0, 0x1234_5678 + 7);
    assert_eq!(eval_machine(&lowered.mfunc, &[0, 0xdead_beef]).unwrap().0, 99);
}

#[test]
fn wave1b_readonly_const_slot_copy_elides_with_dynamic_index() {
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern_unit();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let arr_ty = types.intern(
        TypeShape::Array { element: u64_ty, length: 4 },
        Some(SizeAlign { size: 32, align: 8 }),
    );
    let ptr_arr = types.intern_thin_ptr(arr_ty, Mutability::Mut);
    let ptr_u64 = types.intern_thin_ptr(u64_ty, Mutability::Not);

    let mut f = Function::new("rodata_dyn_index_elide", FunctionAbi::direct(1), u64_ty, types);
    let idx = f.add_param(u64_ty, ValueFact::UnsignedRange { min: 0, max: 3 }, 0);
    let slot = f.add_slot(StackSlotDecl::new(arr_ty, 32, 8, AliasDomain::local(0)));

    let bb0 = f.new_block();
    f.emit(bb0, InstRec::new(Opcode::StorageLive, AliasDomain::NONE, slot.0, 0, 0), unit_ty);
    let dst = f.emit_slot_addr(bb0, slot, AliasDomain::local(0), ptr_arr);
    let sym_id = f.intern_symbol("RO_TABLE");
    let sym_c = f.add_const(ConstData::SymbolAddress { symbol: sym_id, addend: 0 });
    let src = f.emit(bb0, InstRec::new(Opcode::Const, AliasDomain::READONLY_CONST, sym_c.0, 0, 0), ptr_arr);
    let c32 = f.emit_scalar(bb0, 32, u64_ty);
    let (args_start, args_len) = f.push_extra(&[dst.0, src.0, c32.0]);
    f.emit(
        bb0,
        InstRec::new(Opcode::CopyBytes, AliasDomain::local(0), 1, args_start, args_len),
        unit_ty,
    );
    let elem_ptr = f.emit(
        bb0,
        InstRec::new(Opcode::IndexAddr, AliasDomain::local(0), 8, dst.0, idx.0),
        ptr_u64,
    );
    let val = f.emit_load(bb0, AliasDomain::local(0), elem_ptr, 0, u64_ty);
    f.emit(bb0, InstRec::new(Opcode::StorageDead, AliasDomain::NONE, slot.0, 0, 0), unit_ty);
    f.blocks[bb0.index()].term = Terminator::Return(Some(val));

    let (opt, stats) = optimize_function(f, &NoCallees, OptConfig::default());
    let has_copy = opt
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .any(|&v| !opt.inst(v).is_dead() && opt.inst(v).op == Opcode::CopyBytes);
    assert!(
        !has_copy,
        "CopyBytes not elided (mc={:?}, v3={:?}, v5={:?}, extra={:?}):\n{}",
        stats.memcpyopt,
        opt.inst(kfrc_cfg_ir::ir::ValueId(3)),
        opt.inst(kfrc_cfg_ir::ir::ValueId(5)),
        opt.extra_slice(opt.inst(kfrc_cfg_ir::ir::ValueId(5)).a, opt.inst(kfrc_cfg_ir::ir::ValueId(5)).b),
        kfrc_cfg_ir::dump::dump_function(&opt)
    );
    assert!(
        opt.slots.is_empty() || opt.is_slot_retired(slot),
        "elided READONLY_CONST copy slot must be retired or compacted (slots={})",
        opt.slots.len()
    );
}

#[test]
fn wave1c_field_disjoint_mut_self_licm_hoists_invariant_field() {
    let mut types = RecordedTypes::new();
    let unit_ty = types.intern_unit();
    let bool_ty = types.intern_bool();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let state_ty = types.intern_adt("ReaderState", 16, 8);
    let mut_self_ty = types.intern(
        TypeShape::Reference { mutability: Mutability::Mut, pointee: state_ty },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    let mut f = Function::new("mut_self_disjoint_licm", FunctionAbi::direct(1), u64_ty, types);
    let self_ptr = f.add_param(mut_self_ty, ValueFact::NonNull, 0);
    let unique0 = AliasDomain::unique(0);
    f.inst_mut(self_ptr).alias = unique0;

    let bb_pre = f.new_block();
    let bb_hdr = f.new_block();
    let bb_body = f.new_block();
    let bb_exit = f.new_block();

    let c0 = f.emit_scalar(bb_pre, 0, u64_ty);
    let c1 = f.emit_scalar(bb_pre, 1, u64_ty);
    f.blocks[bb_pre.index()].term = Terminator::Goto(f.edge(bb_hdr, &[c0]));

    let acc = f.add_block_param(bb_hdr, u64_ty);
    // Read self.pos (+0) and invariant self.len (+8) in header
    let pos = f.emit_load(bb_hdr, unique0, self_ptr, 0, u64_ty);
    let len = f.emit_load(bb_hdr, unique0, self_ptr, 8, u64_ty);
    let cont = f.emit_binop(bb_hdr, BinaryOp::Lt, pos, len, bool_ty);
    f.blocks[bb_hdr.index()].term = Terminator::branch(cont, jt(bb_body), jt(bb_exit));

    // Mutate ONLY self.pos (+0) in body — disjoint from self.len (+8)!
    let next_pos = f.emit_binop(bb_body, BinaryOp::Add, pos, c1, u64_ty);
    f.emit_store(bb_body, unique0, self_ptr, 0, next_pos, unit_ty);
    let next_acc = f.emit_binop(bb_body, BinaryOp::Add, acc, pos, u64_ty);
    f.blocks[bb_body.index()].term = Terminator::Goto(f.edge(bb_hdr, &[next_acc]));

    f.blocks[bb_exit.index()].term = Terminator::Return(Some(acc));

    let (opt, _stats) = optimize_function(f, &NoCallees, OptConfig::default());
    // Check that no live Load at offset +8 remains inside any loop block (loop_depth > 0).
    let loop_loads_off8 = opt
        .blocks
        .iter()
        .filter(|b| b.loop_depth > 0)
        .flat_map(|b| &b.insts)
        .filter(|&&v| {
            let r = opt.inst(v);
            !r.is_dead() && r.op == Opcode::Load && r.aux == 8
        })
        .count();
    assert_eq!(loop_loads_off8, 0, "invariant self.len (+8) must be hoisted out of loop mutating self.pos (+0)");
}

#[test]
fn wave3b_checked_binop_gvn_reuses_low_word_and_folds_dominated_select() {
    use kfrc_cfg_ir::ir::encode_binop;

    let mut types = RecordedTypes::new();
    let bool_ty = types.intern_bool();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let checked_ty = types.intern(
        TypeShape::Tuple(vec![u64_ty, bool_ty]),
        Some(SizeAlign { size: 16, align: 8 }),
    );
    let mut f = Function::new("checked_gvn_and_select", FunctionAbi::direct(2), u64_ty, types);
    let x = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let y = f.add_param(u64_ty, ValueFact::Unknown, 1);

    let bb0 = f.new_block();
    let bb_ok = f.new_block();
    let bb_err = f.new_block();

    let cb = f.emit(
        bb0,
        InstRec::new(Opcode::CheckedBinOp, AliasDomain::NONE, encode_binop(BinaryOp::AddWithOverflow), x.0, y.0),
        checked_ty,
    );
    let ovf = f.emit(bb0, InstRec::new(Opcode::Field, AliasDomain::NONE, 1, cb.0, 0), bool_ty);
    f.blocks[bb0.index()].term = Terminator::branch(ovf, jt(bb_err), jt(bb_ok));

    // In bb_ok, ovf == false is known from branch path_facts, AND y + x (commuted!) matches CheckedBinOp.0!
    let sum = f.emit_binop(bb_ok, BinaryOp::AddUnchecked, y, x, u64_ty);
    let c0 = f.emit_scalar(bb_ok, 0, u64_ty);
    let picked = f.emit(bb_ok, InstRec::select(ovf, c0, sum), u64_ty);
    f.blocks[bb_ok.index()].term = Terminator::Return(Some(picked));

    let c_max = f.emit_scalar(bb_err, u64::MAX.into(), u64_ty);
    f.blocks[bb_err.index()].term = Terminator::Return(Some(c_max));

    let (opt, _stats) = optimize_function(f, &NoCallees, OptConfig::default());
    let has_add_unchecked = opt
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .any(|&v| {
            let r = opt.inst(v);
            !r.is_dead() && r.op == Opcode::BinOp && kfrc_cfg_ir::ir::decode_binop(r.aux) == BinaryOp::AddUnchecked
        });
    let has_select = opt
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .any(|&v| !opt.inst(v).is_dead() && opt.inst(v).op == Opcode::Select);
    assert!(!has_add_unchecked, "commuted AddUnchecked must reuse dominating CheckedBinOp.0");
    assert!(!has_select, "dominated Select(ovf, 0, sum) must fold using branch path_facts");

    let lir = lower_sir_to_lir(SirFunction::new(opt)).unwrap();
    let lowered = lower_to_x86_64(&lir);
    assert_eq!(eval_machine(&lowered.mfunc, &[10, 25]).unwrap().0, 35);
    assert_eq!(eval_machine(&lowered.mfunc, &[u64::MAX, 1]).unwrap().0, u64::MAX);
}

#[test]
fn wave4_field_addr_of_slot_folds_nonnull_and_const_join_threads() {
    let mut types = RecordedTypes::new();
    let bool_ty = types.intern_bool();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let rec_ty = types.intern_adt("Pair16", 16, 8);
    let ptr_rec = types.intern_thin_ptr(rec_ty, Mutability::Mut);
    let ptr_u64 = types.intern_thin_ptr(u64_ty, Mutability::Mut);

    let mut f = Function::new("nonnull_field_and_const_join", FunctionAbi::direct(1), u64_ty, types);
    let cond = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let slot = f.add_slot(StackSlotDecl::new(rec_ty, 16, 8, AliasDomain::local(0)));

    let bb0 = f.new_block();
    let bb_a = f.new_block();
    let bb_b = f.new_block();
    let bb_join = f.new_block();
    let bb_yes = f.new_block();
    let bb_no = f.new_block();

    // 1. FieldAddr(SlotAddr, 8) cast to u64 != 0 must fold to true!
    let saddr = f.emit_slot_addr(bb0, slot, AliasDomain::local(0), ptr_rec);
    let faddr = f.emit(bb0, InstRec::new(Opcode::FieldAddr, AliasDomain::local(0), 8, saddr.0, 0), ptr_u64);
    let as_int = f.emit_cast(bb0, CastKind::Transmute, faddr, u64_ty);
    let c0 = f.emit_scalar(bb0, 0, u64_ty);
    let nz = f.emit_binop(bb0, BinaryOp::Ne, as_int, c0, bool_ty);
    let is_c = f.emit_binop(bb0, BinaryOp::Ne, cond, c0, bool_ty);
    let both = f.emit_binop(bb0, BinaryOp::BitAnd, nz, is_c, bool_ty);
    f.blocks[bb0.index()].term = Terminator::branch(both, jt(bb_a), jt(bb_b));

    let tag1 = f.emit_scalar(bb_a, 1, u64_ty);
    f.blocks[bb_a.index()].term = Terminator::Goto(f.edge(bb_join, &[tag1]));
    let tag0 = f.emit_scalar(bb_b, 0, u64_ty);
    f.blocks[bb_b.index()].term = Terminator::Goto(f.edge(bb_join, &[tag0]));

    let tag = f.add_block_param(bb_join, u64_ty);
    let c1 = f.emit_scalar(bb_join, 1, u64_ty);
    let is1 = f.emit_binop(bb_join, BinaryOp::Eq, tag, c1, bool_ty);
    f.blocks[bb_join.index()].term = Terminator::branch(is1, jt(bb_yes), jt(bb_no));

    let r1 = f.emit_scalar(bb_yes, 111, u64_ty);
    f.blocks[bb_yes.index()].term = Terminator::Return(Some(r1));
    let r2 = f.emit_scalar(bb_no, 222, u64_ty);
    f.blocks[bb_no.index()].term = Terminator::Return(Some(r2));

    let (opt, _stats) = optimize_function(f, &NoCallees, OptConfig::default());
    let has_slot_addr = opt
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .any(|&v| !opt.inst(v).is_dead() && opt.inst(v).op == Opcode::SlotAddr);
    assert!(!has_slot_addr, "in-bounds FieldAddr(SlotAddr, 8) != 0 must fold to constant true");

    let lir = lower_sir_to_lir(SirFunction::new(opt)).unwrap();
    let lowered = lower_to_x86_64(&lir);
    assert_eq!(eval_machine(&lowered.mfunc, &[1]).unwrap().0, 111);
    assert_eq!(eval_machine(&lowered.mfunc, &[0]).unwrap().0, 222);
}

#[test]
fn wave4_u128_variable_shl_shld_matches_oracle_all_shifts() {
    let mut types = RecordedTypes::new();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let u128_ty = types.intern_int(IntegerWidth::W128, false);

    // Case 1: `1u128 << c` (5-insn fast path) and Case 2: general `x_u128 << c` (`shldq`).
    for general in [false, true] {
        let mut f = Function::new(
            if general { "shl128_gen" } else { "shl128_one" },
            FunctionAbi::direct(if general { 3 } else { 1 }),
            u64_ty,
            types.clone(),
        );
        let bb = f.new_block();
        let (lhs, shift) = if general {
            let lo = f.add_param(u64_ty, ValueFact::Unknown, 0);
            let hi = f.add_param(u64_ty, ValueFact::Unknown, 1);
            let c = f.add_param(u64_ty, ValueFact::Unknown, 2);
            let packed = f.emit(bb, InstRec::pack_words(lo, hi), u128_ty);
            (packed, c)
        } else {
            let c = f.add_param(u64_ty, ValueFact::Unknown, 0);
            let one = f.emit_scalar(bb, 1, u128_ty);
            (one, c)
        };
        let shifted = f.emit_binop(bb, BinaryOp::Shl, lhs, shift, u128_ty);
        let out_lo = f.emit(bb, InstRec::extract_word(shifted, 0), u64_ty);
        let out_hi = f.emit(bb, InstRec::extract_word(shifted, 1), u64_ty);
        // Combine lo ^ rotl(hi, 13) so both halves are live and distinguishable.
        let c13 = f.emit_scalar(bb, 13, u64_ty);
        let c51 = f.emit_scalar(bb, 51, u64_ty);
        let h1 = f.emit_binop(bb, BinaryOp::Shl, out_hi, c13, u64_ty);
        let h2 = f.emit_binop(bb, BinaryOp::Shr, out_hi, c51, u64_ty);
        let hrot = f.emit_binop(bb, BinaryOp::BitOr, h1, h2, u64_ty);
        let mixed = f.emit_binop(bb, BinaryOp::BitXor, out_lo, hrot, u64_ty);
        f.blocks[bb.index()].term = Terminator::Return(Some(mixed));

        let (opt, _) = optimize_function(f, &NoCallees, OptConfig::default());
        let lir = lower_sir_to_lir(SirFunction::new(opt)).unwrap();
        let lowered = lower_to_x86_64(&lir);

        let sample_vals: &[(u64, u64)] = if general {
            &[
                (0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210),
                (1, 0),
                (0, 1),
                (u64::MAX, u64::MAX),
            ]
        } else {
            &[(1, 0)]
        };
        for &(lo, hi) in sample_vals {
            let full = (u128::from(hi) << 64) | u128::from(lo);
            for s in [0u64, 1, 7, 31, 63, 64, 65, 95, 127, 128, 191, 255] {
                let expect = full.wrapping_shl(s as u32);
                let elo = expect as u64;
                let ehi = (expect >> 64) as u64;
                let emixed = elo ^ ehi.rotate_left(13);
                let got = if general {
                    eval_machine(&lowered.mfunc, &[lo, hi, s]).unwrap().0
                } else {
                    eval_machine(&lowered.mfunc, &[s]).unwrap().0
                };
                assert_eq!(got, emixed, "general={general} lo={lo:#x} hi={hi:#x} s={s}");
            }
        }
    }
}
