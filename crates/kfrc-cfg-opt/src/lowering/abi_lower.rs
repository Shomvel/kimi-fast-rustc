//! L1 Semantic IR → L2 Layout-Explicit Machine-SSA lowering (`abi_lower`).
//!
//! Lowers all S-IR-only opcodes directly against `&RecordedTypes` with zero
//! `TrackedQueryOracle` / `RefCell<QueryDeps>` overhead:
//! - `MakeVariant`, `Discriminant`, `VariantPayload` (L15 16B Niche & real field offsets)
//! - `Field`, `UpdateField`, `MakeAggregate` (layout-exact; handles compact `{ u32, u32 }`,
//!   reordered structs, leading ZSTs, `>= 3` fields, and `TypeShape::Simd` subfields)
//! - `MakeSlice`, `SlicePtr`, `SliceLen`
//! - `BoundsCheck` (mid-block unsigned `BinOp(Lt)` + `Branch` to shared cold `Trap`)
//! - `HeapAlloc` / 3-arg `HeapFree` (L46 nullable `__rust_alloc` / `__rust_alloc_zeroed` /
//!   `__rust_dealloc(ptr, size, align)`)
//! - `Assume` / `Escape` (erased)

use kfrc_body::{
    BinaryOp, CastKind, FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, TagEncoding,
    TyId, TypeOracle, TypeShape,
};
use kfrc_cfg_ir::abi::{
    emit_niche_discriminant, encode_niche_tag, encode_variant_tag, field_byte_offset_in,
    niche_tag_mask, normalize_disc_for_ty_in,
};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, CalleeDecl, CallingConv, ConstData, Function, InstRec, JumpTarget, Opcode, RangeU32,
    StackSlotDecl, Terminator, TrapKind, ValueFact, ValueId, encode_binop, encode_cast,
};

/// True if `ty` is a scalar integer, bool, char, pointer, or reference (Bank-0 GPR value).
fn is_gpr_scalar_or_ptr(types: &RecordedTypes, ty: TyId) -> bool {
    matches!(
        types.shape(ty),
        TypeShape::Int { .. }
            | TypeShape::Bool
            | TypeShape::Char
            | TypeShape::RawPointer { .. }
            | TypeShape::Reference { .. }
            | TypeShape::PlaceAddress { .. }
    )
}

/// Emit a value-copy or explicit bitcast (`Cast(Transmute)`) if `src` and `dst_ty` cross
/// register banks (`Int <-> Float` or `ScalarPair <-> Vec`) or differ in scalar integer width (L41).
fn copy_or_bitcast_rec(
    func: &Function,
    types: &RecordedTypes,
    src: ValueId,
    dst_ty: TyId,
) -> InstRec {
    let src_ty = func.ty(src);
    let alias = func.value_ptr_alias(src);
    if src_ty == dst_ty {
        return InstRec::new(Opcode::Copy, alias, 0, src.0, 0);
    }
    let d_vec = Function::vec_width_bits_in(types, dst_ty);
    let s_vec = Function::vec_width_bits_in(types, src_ty);
    if d_vec.is_some() || s_vec.is_some() {
        if d_vec == s_vec {
            return InstRec::new(Opcode::Copy, alias, 0, src.0, 0);
        }
        return InstRec::new(
            Opcode::Cast,
            alias,
            encode_cast(CastKind::Transmute),
            src.0,
            0,
        );
    }
    let d = types.shape(dst_ty);
    let s = types.shape(src_ty);
    let needs_cast = match (d, s) {
        (TypeShape::Float { bits: db }, TypeShape::Float { bits: sb }) => db != sb,
        (TypeShape::Float { .. }, _) | (_, TypeShape::Float { .. }) => true,
        (TypeShape::Int { width: dw, .. }, TypeShape::Int { width: sw, .. }) => {
            dw.bits(64) != sw.bits(64)
        }
        (TypeShape::Bool, TypeShape::Int { width, .. })
        | (TypeShape::Int { width, .. }, TypeShape::Bool) => width.bits(64) != 8,
        (TypeShape::Char, TypeShape::Int { width, .. })
        | (TypeShape::Int { width, .. }, TypeShape::Char) => width.bits(64) != 32,
        (TypeShape::Bool, TypeShape::Char) | (TypeShape::Char, TypeShape::Bool) => true,
        _ => false,
    };
    if needs_cast {
        InstRec::new(
            Opcode::Cast,
            alias,
            encode_cast(CastKind::Transmute),
            src.0,
            0,
        )
    } else {
        InstRec::new(Opcode::Copy, alias, 0, src.0, 0)
    }
}

/// Store a 9..=16B non-SIMD SSA value (or scalar/vector SSA value) into `slot_addr + base_off`.
#[allow(clippy::too_many_arguments)]
fn store_value_to_slot(
    func: &mut Function,
    types: &RecordedTypes,
    slot_addr: ValueId,
    slot_alias: AliasDomain,
    base_off: u32,
    val: ValueId,
    val_ty: TyId,
    u64_ty: TyId,
    unit_ty: TyId,
    new_insts: &mut Vec<ValueId>,
) {
    let sa = types.size_align(val_ty);
    let is_vec = Function::vec_width_bits_in(types, val_ty).is_some();
    if !is_vec && sa.is_some_and(|s| s.size > 8 && s.size <= 16) {
        let (f0_ty, f0_off, f1_ty, f1_off) = if let Some([f0, f1]) = types.abi_pair(val_ty) {
            (f0.ty, f0.offset as u32, f1.ty, f1.offset as u32)
        } else {
            (u64_ty, 0, u64_ty, 8)
        };
        let w0 = func.alloc_inst(
            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, val.0, 0),
            f0_ty,
            ValueFact::Unknown,
        );
        let st0 = func.alloc_inst(
            InstRec::new(
                Opcode::Store,
                slot_alias,
                base_off + f0_off,
                slot_addr.0,
                w0.0,
            ),
            unit_ty,
            ValueFact::Unknown,
        );
        let w1 = func.alloc_inst(
            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, val.0, 0),
            f1_ty,
            ValueFact::Unknown,
        );
        let st1 = func.alloc_inst(
            InstRec::new(
                Opcode::Store,
                slot_alias,
                base_off + f1_off,
                slot_addr.0,
                w1.0,
            ),
            unit_ty,
            ValueFact::Unknown,
        );
        new_insts.push(w0);
        new_insts.push(st0);
        new_insts.push(w1);
        new_insts.push(st1);
    } else if sa.is_none_or(|s| s.size > 0) {
        let st = func.alloc_inst(
            InstRec::new(Opcode::Store, slot_alias, base_off, slot_addr.0, val.0),
            unit_ty,
            ValueFact::Unknown,
        );
        new_insts.push(st);
    }
}

/// Materialize an SSA value of `dst_ty` into instruction `v` by loading from `slot_addr`.
#[allow(clippy::too_many_arguments)]
fn load_value_from_slot_into(
    func: &mut Function,
    types: &RecordedTypes,
    v: ValueId,
    dst_ty: TyId,
    slot_addr: ValueId,
    slot_alias: AliasDomain,
    u64_ty: TyId,
    new_insts: &mut Vec<ValueId>,
) {
    let sa = types.size_align(dst_ty);
    let is_vec = Function::vec_width_bits_in(types, dst_ty).is_some();
    if !is_vec && sa.is_some_and(|s| s.size > 8 && s.size <= 16) {
        let (f0_ty, f0_off, f1_ty, f1_off) = if let Some([f0, f1]) = types.abi_pair(dst_ty) {
            (f0.ty, f0.offset as u32, f1.ty, f1.offset as u32)
        } else {
            (u64_ty, 0, u64_ty, 8)
        };
        let w0 = func.alloc_inst(
            InstRec::new(Opcode::Load, slot_alias, f0_off, slot_addr.0, 0),
            f0_ty,
            ValueFact::Unknown,
        );
        let w1 = func.alloc_inst(
            InstRec::new(Opcode::Load, slot_alias, f1_off, slot_addr.0, 0),
            f1_ty,
            ValueFact::Unknown,
        );
        new_insts.push(w0);
        new_insts.push(w1);
        *func.inst_mut(v) = InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, w0.0, w1.0);
    } else {
        *func.inst_mut(v) = InstRec::new(Opcode::Load, slot_alias, 0, slot_addr.0, 0);
    }
}

/// Allocate a temporary stack slot for materializing an aggregate or updating a field.
fn alloc_temp_slot(
    func: &mut Function,
    types: &RecordedTypes,
    ty: TyId,
    raw_ptr_u8_ty: TyId,
    new_insts: &mut Vec<ValueId>,
) -> (ValueId, AliasDomain) {
    let sa = types
        .size_align(ty)
        .unwrap_or(kfrc_body::SizeAlign { size: 16, align: 8 });
    let is_vec = Function::vec_width_bits_in(types, ty).is_some();
    // Ensure 9..=16B non-SIMD pairs have at least 16B backing so 8B word loads/stores at +8
    // stay strictly in bounds even for 12-byte structs `{ u64, u32 }`.
    let slot_size = if !is_vec && sa.size > 8 && sa.size < 16 {
        16
    } else {
        sa.size.max(1) as u32
    };
    let slot_align = if is_vec {
        sa.align.max(16) as u32
    } else {
        sa.align.max(8) as u32
    };
    let slot_idx = func.slots.len() as u32;
    let slot_alias = AliasDomain::local(slot_idx);
    let slot = func.add_slot(StackSlotDecl {
        ty,
        size: slot_size,
        align: slot_align,
        alias: slot_alias,
        is_indirect_ret: false,
    });
    let addr_v = func.alloc_inst(
        InstRec::new(Opcode::SlotAddr, slot_alias, slot.0, 0, 0),
        raw_ptr_u8_ty,
        ValueFact::NonNull,
    );
    new_insts.push(addr_v);
    (addr_v, slot_alias)
}

/// Layout-exact lowering of an aggregate (struct/tuple/single-variant enum payload/niche untagged
/// variant payload) with field values `fields` into instruction `v` of type `dst_ty`.
#[allow(clippy::too_many_arguments)]
fn lower_aggregate_into(
    func: &mut Function,
    types: &RecordedTypes,
    v: ValueId,
    dst_ty: TyId,
    variant: Option<u32>,
    fields: &[u32],
    u64_ty: TyId,
    unit_ty: TyId,
    raw_ptr_u8_ty: TyId,
    new_insts: &mut Vec<ValueId>,
) {
    let dst_sa = types.size_align(dst_ty);
    if dst_sa.is_some_and(|sa| sa.size == 0) {
        let cid = func.add_const(ConstData::ZeroSized);
        *func.inst_mut(v) = InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
        func.set_fact(v, ValueFact::Const(0));
        return;
    }

    // Collect `(logical_field_idx, ValueId, field_ty, byte_offset_opt, field_size_opt)` for non-ZST fields.
    let mut non_zst: Vec<(u32, ValueId, TyId, Option<u64>, Option<u64>)> =
        Vec::with_capacity(fields.len());
    for (fi, &fid) in fields.iter().enumerate() {
        let fv = ValueId(fid);
        let fty = func.ty(fv);
        let fsz = types.size_align(fty).map(|s| s.size);
        if fsz == Some(0) {
            continue;
        }
        let off = field_byte_offset_in(types, dst_ty, variant, fi as u32);
        non_zst.push((fi as u32, fv, fty, off, fsz));
    }

    if non_zst.is_empty() {
        let cid = func.add_const(ConstData::Scalar(0));
        *func.inst_mut(v) = InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
        func.set_fact(v, ValueFact::Const(0));
        return;
    }

    // Single non-ZST field covering offset 0 and the full aggregate size -> Copy / Transmute!
    if non_zst.len() == 1 {
        let (_, fv, _, off_opt, fsz_opt) = non_zst[0];
        let full_cover = off_opt.is_none_or(|o| o == 0)
            && match (dst_sa, fsz_opt) {
                (Some(dsa), Some(fsz)) => dsa.size == fsz,
                _ => true,
            };
        if full_cover {
            *func.inst_mut(v) = copy_or_bitcast_rec(func, types, fv, dst_ty);
            if func.inst(v).op == Opcode::Copy {
                func.set_fact(v, func.fact(fv));
            }
            return;
        }
    }

    // Exact 2-word `ScalarPair`: ONLY use `PackWords` when `dst_ty` is NOT a SIMD vector AND
    // either rustc's `abi_pair` confirms exact `(0, 8)` word offsets matching the 2 fields, OR
    // (synthetic IR with no recorded aggregate layout) there are 2 non-ZST fields and `size > 8 && size <= 16`.
    let dst_is_vec = Function::vec_width_bits_in(types, dst_ty).is_some();
    if !dst_is_vec && non_zst.len() == 2 {
        if let Some([f0, f1]) = types.abi_pair(dst_ty)
            && f0.offset == 0
            && f1.offset == 8
        {
            let f0_sz = types.size_align(f0.ty).map(|s| s.size);
            let f1_sz = types.size_align(f1.ty).map(|s| s.size);
            let mut w0_val = None;
            let mut w1_val = None;
            for &(_, fv, _, off_opt, fsz_opt) in &non_zst {
                if off_opt == Some(0) && (f0_sz.is_none() || fsz_opt == f0_sz) {
                    w0_val = Some(fv);
                } else if off_opt == Some(8) && (f1_sz.is_none() || fsz_opt == f1_sz) {
                    w1_val = Some(fv);
                }
            }
            if let (Some(a), Some(b)) = (w0_val, w1_val) {
                *func.inst_mut(v) = InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, a.0, b.0);
                return;
            }
        } else if types.aggregate(dst_ty).is_none()
            && dst_sa.is_none_or(|sa| sa.size > 8 && sa.size <= 16)
        {
            // Synthetic hand-constructed IR without recorded AggregateLayout.
            *func.inst_mut(v) = InstRec::new(
                Opcode::PackWords,
                AliasDomain::NONE,
                0,
                non_zst[0].1.0,
                non_zst[1].1.0,
            );
            return;
        }
    }

    // General layout-exact fallback: materialize via temp `StackSlot` + exact byte-offset Stores
    // + `Load` / `PackWords(Load(+0), Load(+8))`!
    // Handles compact `{ u32, u32 }` (offsets 0, 4), padded structs, `>= 3` fields, etc.
    let (slot_addr, slot_alias) = alloc_temp_slot(func, types, dst_ty, raw_ptr_u8_ty, new_insts);
    // Zero-initialize the temp slot first so padding / uninitialized high bytes are deterministic.
    let total_sz = func.slots[func.slots.len() - 1].size;
    let zero_c = func.add_const(ConstData::Scalar(0));
    let zero_v = func.alloc_inst(
        InstRec::new(Opcode::Const, AliasDomain::NONE, zero_c.0, 0, 0),
        u64_ty,
        ValueFact::Const(0),
    );
    new_insts.push(zero_v);
    let mut zoff = 0u32;
    while zoff + 8 <= total_sz {
        let zst = func.alloc_inst(
            InstRec::new(Opcode::Store, slot_alias, zoff, slot_addr.0, zero_v.0),
            unit_ty,
            ValueFact::Unknown,
        );
        new_insts.push(zst);
        zoff += 8;
    }
    for (idx_pos, &(fi, fv, fty, off_opt, _)) in non_zst.iter().enumerate() {
        let off = off_opt.unwrap_or(u64::from(fi) * 8) as u32;
        let _ = idx_pos;
        store_value_to_slot(
            func,
            types,
            slot_addr,
            slot_alias,
            off,
            fv,
            fty,
            u64_ty,
            unit_ty,
            new_insts,
        );
    }
    load_value_from_slot_into(
        func, types, v, dst_ty, slot_addr, slot_alias, u64_ty, new_insts,
    );
}

/// Extract a field at exact byte offset `off` from an SSA aggregate/enum `src` (of `src_ty`)
/// into instruction `v` (of `dst_ty`). Handles reordered structs, leading ZSTs, subword
/// packed fields (`{ a: u32, b: u32 }`), floats, and 16B pairs!
#[allow(clippy::too_many_arguments)]
fn lower_field_extract_at_offset(
    func: &mut Function,
    types: &RecordedTypes,
    v: ValueId,
    src: ValueId,
    src_ty: TyId,
    dst_ty: TyId,
    off: u64,
    u64_ty: TyId,
    unit_ty: TyId,
    raw_ptr_u8_ty: TyId,
    new_insts: &mut Vec<ValueId>,
) {
    let src_sa = types.size_align(src_ty);
    let dst_sa = types.size_align(dst_ty);
    let dst_sz = dst_sa.map_or(8, |s| s.size);
    let dst_is_float = matches!(types.shape(dst_ty), TypeShape::Float { .. });
    let dst_is_vec = Function::vec_width_bits_in(types, dst_ty).is_some();

    if dst_sz == 0 {
        let cid = func.add_const(ConstData::ZeroSized);
        *func.inst_mut(v) = InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
        func.set_fact(v, ValueFact::Const(0));
        return;
    }

    // Full-coverage offset-0 field (e.g. single-field wrapper, 16B `&str` payload in `Option<&str>`,
    // or 32B/64B SIMD wrapper).
    if off == 0 && src_sa.is_some_and(|s| s.size == dst_sz) {
        *func.inst_mut(v) = copy_or_bitcast_rec(func, types, src, dst_ty);
        return;
    }

    // Exact ABI `ScalarPair` word match (`abi_pair` gives `[f0, f1]` where `f0` is word 0 and `f1` is word 1).
    if let Some([f0, f1]) = types.abi_pair(src_ty) {
        let f0_sz = types.size_align(f0.ty).map_or(8, |s| s.size);
        let f1_sz = types.size_align(f1.ty).map_or(8, |s| s.size);
        if off == f0.offset && dst_sz == f0_sz && !dst_is_vec {
            *func.inst_mut(v) = InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, src.0, 0);
            return;
        }
        if off == f1.offset && dst_sz == f1_sz && !dst_is_vec {
            *func.inst_mut(v) = InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, src.0, 0);
            return;
        }
    }

    // Fast integer register shift/narrow extraction when `src` is `<= 8B` scalar/aggregate and
    // `dst` is a non-float, non-vector scalar integer/bool/char/ptr fitting inside word 0.
    if !dst_is_float
        && !dst_is_vec
        && src_sa.is_some_and(|s| s.size <= 8)
        && off + dst_sz <= 8
        && is_gpr_scalar_or_ptr(types, dst_ty)
    {
        let mut cur = if off == 0 && is_gpr_scalar_or_ptr(types, src_ty) {
            src
        } else {
            let w0 = func.alloc_inst(
                InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, src.0, 0),
                u64_ty,
                ValueFact::Unknown,
            );
            new_insts.push(w0);
            w0
        };
        if off > 0 {
            let sh_bits = off * 8;
            let sc = func.add_const(ConstData::Scalar(u128::from(sh_bits)));
            let sv = func.alloc_inst(
                InstRec::new(Opcode::Const, AliasDomain::NONE, sc.0, 0, 0),
                u64_ty,
                ValueFact::Const(sh_bits),
            );
            new_insts.push(sv);
            let shifted = func.alloc_inst(
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::Shr),
                    cur.0,
                    sv.0,
                ),
                u64_ty,
                ValueFact::Unknown,
            );
            new_insts.push(shifted);
            cur = shifted;
        }
        if func.ty(cur) == dst_ty {
            *func.inst_mut(v) = InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, cur.0, 0);
        } else {
            *func.inst_mut(v) = InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                encode_cast(CastKind::IntToInt),
                cur.0,
                0,
            );
        }
        return;
    }

    // General exact fallback (subword float, cross-word field, 16B sub-field at non-pair offset, etc.):
    // spill `src` to a temporary stack slot and `Load` at exact byte offset `off`.
    let (slot_addr, slot_alias) = alloc_temp_slot(func, types, src_ty, raw_ptr_u8_ty, new_insts);
    store_value_to_slot(
        func, types, slot_addr, slot_alias, 0, src, src_ty, u64_ty, unit_ty, new_insts,
    );
    *func.inst_mut(v) = InstRec::new(Opcode::Load, slot_alias, off as u32, slot_addr.0, 0);
}

/// Erase `StorageLive`/`StorageDead` markers for slots that are NOT single-block paired
/// candidates before `cleanup_layout_cfg` runs, so cross-block `StorageDead` markers never
/// block empty-block threading while preserving single-block markers until post-`fsched`
/// lifetime extraction (C3).
pub(crate) fn erase_non_single_block_storage_markers(func: &mut Function) {
    let n_slots = func.slots.len();
    if n_slots == 0 {
        return;
    }
    let mut live_blk: Vec<Option<usize>> = vec![None; n_slots];
    let mut dead_blk: Vec<Option<usize>> = vec![None; n_slots];
    let mut invalid = vec![false; n_slots];
    let mut any_marker = false;
    for (bi, blk) in func.blocks.iter().enumerate() {
        for &v in &blk.insts {
            let r = func.inst(v);
            if r.is_dead() {
                continue;
            }
            match r.op {
                Opcode::StorageLive => {
                    any_marker = true;
                    let si = r.aux as usize;
                    if si < n_slots {
                        if live_blk[si].is_some() {
                            invalid[si] = true;
                        } else {
                            live_blk[si] = Some(bi);
                        }
                    }
                }
                Opcode::StorageDead => {
                    any_marker = true;
                    let si = r.aux as usize;
                    if si < n_slots {
                        if dead_blk[si].is_some() {
                            invalid[si] = true;
                        } else {
                            dead_blk[si] = Some(bi);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if !any_marker {
        return;
    }
    let keep_slot: Vec<bool> = (0..n_slots)
        .map(|si| {
            !invalid[si]
                && !func.slots[si].is_indirect_ret
                && !func.is_slot_retired(kfrc_cfg_ir::ir::SlotId(si as u32))
                && matches!((live_blk[si], dead_blk[si]), (Some(lb), Some(db)) if lb == db)
        })
        .collect();
    for blk in &func.blocks {
        for &v in &blk.insts {
            let r = func.inst_table.get_mut(v);
            if r.is_dead() || !matches!(r.op, Opcode::StorageLive | Opcode::StorageDead) {
                continue;
            }
            let si = r.aux as usize;
            if si >= n_slots || !keep_slot[si] {
                r.mark_dead();
            }
        }
    }
}

/// Extract verified cross-block, call-aware slot conflict bit-matrix from MIR
/// `StorageLive`/`StorageDead` markers via forward may-be-live CFG dataflow (Wave 1.1).
///
/// Soundness invariants (fail-closed to conservatively unbounded on any violation):
/// 1. Candidate slots must be live, non-`is_indirect_ret`, and have >= 1 reachable
///    `StorageLive` and >= 1 reachable `StorageDead`.
/// 2. Pointer provenance is traced through `SlotAddr`, `Copy`, `FieldAddr`, `IndexAddr`,
///    `Cast(PtrToPtr | Transmute)`, and `BlockParam` joins; merging distinct slots or
///    non-slot pointers disqualifies the slot.
/// 3. Storing a slot pointer as a value, returning it, passing it to `InlineAsm`, `PtrToInt`,
///    pointer comparisons, or unknown opcodes disqualifies the slot. Direct `Call` /
///    `CallIndirect` arguments (`sret`, `&T`, `&mut T`) ARE permitted because `StorageDead`
///    terminates allocation lifetime in Rust operational semantics.
/// 4. Every memory/call access (`Load`, `Store`, `CopyBytes`, `Call`, `CallIndirect`) to a
///    candidate slot MUST observe the slot as live in the forward may-be-live state; any
///    access outside `[StorageLive, StorageDead]` immediately disqualifies the slot.
pub(crate) fn extract_cross_block_slot_conflicts(func: &mut Function) {
    func.slot_liveness_verified.clear();
    func.slot_conflict_bits.clear();
    let n_slots = func.slots.len();
    if n_slots == 0
        || n_slots > 512
        || func.blocks.len() > 2048
        || kfrc_cfg_ir::PassEnv::get().is_disabled("cross_block_slot_color")
    {
        return;
    }

    let rpo = func.compute_rpo();
    let n_blocks = func.blocks.len();
    let mut reachable = vec![false; n_blocks];
    for &bb in &rpo {
        reachable[bb.index()] = true;
    }

    let mut has_live = vec![false; n_slots];
    let mut has_dead = vec![false; n_slots];
    let mut cand: Vec<bool> = (0..n_slots)
        .map(|si| {
            !func.slots[si].is_indirect_ret
                && !func.is_slot_retired(kfrc_cfg_ir::ir::SlotId(si as u32))
        })
        .collect();

    for &bb in &rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::StorageLive => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        has_live[si] = true;
                    }
                }
                Opcode::StorageDead => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        has_dead[si] = true;
                    }
                }
                _ => {}
            }
        }
    }
    let mut any_cand = false;
    for si in 0..n_slots {
        if cand[si] && !(has_live[si] && has_dead[si]) {
            cand[si] = false;
        }
        any_cand |= cand[si];
    }
    if !any_cand {
        return;
    }

    // Trace slot provenance through address ops and BlockParam joins (bounded fixpoint).
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Prov {
        None,
        Slot(usize),
        Mixed,
    }
    let mut prov = vec![Prov::None; func.num_insts()];
    for _round in 0..8 {
        let mut changed = false;
        for &bb in &rpo {
            let blk = &func.blocks[bb.index()];
            for &v in &blk.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                let next = match rec.op {
                    Opcode::SlotAddr => {
                        let si = rec.aux as usize;
                        if si < n_slots {
                            Prov::Slot(si)
                        } else {
                            Prov::None
                        }
                    }
                    Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr => prov[rec.a as usize],
                    Opcode::Cast
                        if matches!(
                            kfrc_cfg_ir::ir::decode_cast(rec.aux),
                            CastKind::PtrToPtr | CastKind::Transmute
                        ) =>
                    {
                        prov[rec.a as usize]
                    }
                    _ => continue,
                };
                if next != prov[v.index()] {
                    prov[v.index()] = next;
                    changed = true;
                }
            }
            blk.term.for_each_target(|t| {
                let dst_params = &func.blocks[t.block.index()].params;
                let args = func.edge_arg_slice(t.args);
                for (&arg, &param) in args.iter().zip(dst_params.iter()) {
                    if !arg.is_valid()
                        || arg.index() >= prov.len()
                        || !param.is_valid()
                        || param.index() >= prov.len()
                    {
                        continue;
                    }
                    let ap = prov[arg.index()];
                    let pp = prov[param.index()];
                    let merged = match (pp, ap) {
                        (Prov::Mixed, _) | (_, Prov::Mixed) => Prov::Mixed,
                        (Prov::None, x) => x,
                        (x, Prov::None) => x,
                        (Prov::Slot(a), Prov::Slot(b)) if a == b => Prov::Slot(a),
                        (Prov::Slot(a), Prov::Slot(b)) => {
                            cand[a] = false;
                            cand[b] = false;
                            Prov::Mixed
                        }
                    };
                    if merged != pp {
                        prov[param.index()] = merged;
                        changed = true;
                    }
                }
            });
        }
        if !changed {
            break;
        }
    }

    // If a BlockParam receives a slot pointer from one predecessor and a non-slot pointer from
    // another, conservatively disqualify that slot.
    for &bb in &rpo {
        func.blocks[bb.index()].term.for_each_target(|t| {
            let dst_params = &func.blocks[t.block.index()].params;
            let args = func.edge_arg_slice(t.args);
            for (&arg, &param) in args.iter().zip(dst_params.iter()) {
                if arg.is_valid()
                    && arg.index() < prov.len()
                    && param.is_valid()
                    && param.index() < prov.len()
                    && let Prov::Slot(si) = prov[param.index()]
                    && prov[arg.index()] != Prov::Slot(si)
                {
                    cand[si] = false;
                }
            }
        });
    }

    // Escape disqualification: any use other than address derivation, Load, Store-address,
    // CopyBytes dst/src, or Call/CallIndirect argument disqualifies the slot.
    for &bb in &rpo {
        let blk = &func.blocks[bb.index()];
        for &v in &blk.insts {
            let rec = func.inst(v);
            if rec.is_dead() || matches!(rec.op, Opcode::StorageLive | Opcode::StorageDead) {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr
                | Opcode::Copy
                | Opcode::FieldAddr
                | Opcode::IndexAddr
                | Opcode::Load
                | Opcode::Call => {}
                Opcode::Cast
                    if matches!(
                        kfrc_cfg_ir::ir::decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) => {}
                Opcode::CallIndirect => {
                    // Callee pointer (args[0]) must not be a stack slot; remaining args are fine.
                    let args = func.extra_slice(rec.a, rec.b);
                    if let Some(&callee_raw) = args.first()
                        && (callee_raw as usize) < prov.len()
                        && let Prov::Slot(si) = prov[callee_raw as usize]
                    {
                        cand[si] = false;
                    }
                }
                Opcode::Store => {
                    if let Prov::Slot(si) = prov[rec.b as usize] {
                        cand[si] = false;
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    for &raw in args.iter().skip(2) {
                        if (raw as usize) < prov.len()
                            && let Prov::Slot(si) = prov[raw as usize]
                        {
                            cand[si] = false;
                        }
                    }
                }
                _ => {
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < prov.len()
                            && let Prov::Slot(si) = prov[op.index()]
                        {
                            cand[si] = false;
                        }
                    });
                }
            }
        }
        if let Terminator::Return(Some(rv)) = blk.term
            && rv.is_valid()
            && rv.index() < prov.len()
            && let Prov::Slot(si) = prov[rv.index()]
        {
            cand[si] = false;
        }
    }

    if !cand.iter().any(|&c| c) {
        return;
    }

    // Forward may-be-live dataflow over reachable blocks.
    let words = n_slots.div_ceil(64);
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
    for &bb in &rpo {
        let bi = bb.index();
        func.blocks[bi].term.for_each_target(|t| {
            let ti = t.block.index();
            if reachable[ti] {
                preds[ti].push(bi);
            }
        });
    }
    let mut live_in: Vec<Vec<u64>> = vec![vec![0u64; words]; n_blocks];
    let mut live_out: Vec<Vec<u64>> = vec![vec![0u64; words]; n_blocks];
    let mut cur = vec![0u64; words];

    let mut converged = false;
    for _iter in 0..32 {
        let mut changed = false;
        for &bb in &rpo {
            let bi = bb.index();
            cur.fill(0);
            if bi != 0 {
                for &p in &preds[bi] {
                    for w in 0..words {
                        cur[w] |= live_out[p][w];
                    }
                }
            }
            if cur != live_in[bi] {
                live_in[bi].copy_from_slice(&cur);
            }
            for &v in &func.blocks[bi].insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::StorageLive => {
                        let si = rec.aux as usize;
                        if si < n_slots && cand[si] {
                            cur[si / 64] |= 1u64 << (si % 64);
                        }
                    }
                    Opcode::StorageDead => {
                        let si = rec.aux as usize;
                        if si < n_slots && cand[si] {
                            cur[si / 64] &= !(1u64 << (si % 64));
                        }
                    }
                    _ => {}
                }
            }
            if cur != live_out[bi] {
                live_out[bi].copy_from_slice(&cur);
                changed = true;
            }
        }
        if !changed {
            converged = true;
            break;
        }
    }
    if !converged {
        return;
    }

    // Final validation & symmetric conflict bit-matrix construction.
    let mut conflicts: Vec<Vec<u64>> = vec![vec![0u64; words]; n_slots];
    for si in 0..n_slots {
        conflicts[si][si / 64] |= 1u64 << (si % 64);
    }
    let record_live_set = |conflicts: &mut [Vec<u64>], set: &[u64]| {
        for (w, &bits) in set.iter().enumerate() {
            let mut m = bits;
            while m != 0 {
                let b = m.trailing_zeros() as usize;
                let si = w * 64 + b;
                for cw in 0..words {
                    conflicts[si][cw] |= set[cw];
                }
                m &= m - 1;
            }
        }
    };

    for &bb in &rpo {
        let bi = bb.index();
        cur.copy_from_slice(&live_in[bi]);
        record_live_set(&mut conflicts, &cur);
        for &v in &func.blocks[bi].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::StorageLive => {
                    let si = rec.aux as usize;
                    if si < n_slots && cand[si] {
                        cur[si / 64] |= 1u64 << (si % 64);
                        for cw in 0..words {
                            conflicts[si][cw] |= cur[cw];
                        }
                        for (w, &bits) in cur.iter().enumerate() {
                            let mut m = bits;
                            while m != 0 {
                                let sj = w * 64 + m.trailing_zeros() as usize;
                                conflicts[sj][si / 64] |= 1u64 << (si % 64);
                                m &= m - 1;
                            }
                        }
                    }
                }
                Opcode::StorageDead => {
                    let si = rec.aux as usize;
                    if si < n_slots && cand[si] {
                        cur[si / 64] &= !(1u64 << (si % 64));
                    }
                }
                Opcode::Load
                | Opcode::Store
                | Opcode::CopyBytes
                | Opcode::Call
                | Opcode::CallIndirect => {
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < prov.len()
                            && let Prov::Slot(si) = prov[op.index()]
                            && cand[si]
                            && (cur[si / 64] & (1u64 << (si % 64))) == 0
                        {
                            // Memory or call access occurred while slot was NOT live -> fail closed!
                            cand[si] = false;
                        }
                    });
                }
                _ => {}
            }
        }
    }

    if cand.iter().any(|&c| c) {
        func.slot_liveness_verified = cand;
        func.slot_conflict_bits = conflicts;
    }
}

/// A5 (`rust-semantics.md`) + C3 soundness fix + Wave 1.1 cross-block `StackColoring`:
/// Extract verified single-block slot lifetimes AFTER all L-IR lowering, `legalize_i128`,
/// `cleanup_layout_cfg`, and `fsched` reordering, then erase every remaining
/// `StorageLive`/`StorageDead` marker before `LirFunction::try_seal`.
/// Preserves cross-block `slot_liveness_verified`/`slot_conflict_bits` extracted earlier in
/// `post_lir` before non-single-block marker erasure.
pub(crate) fn extract_and_erase_storage_lifetimes(func: &mut Function) -> bool {
    let n_slots = func.slots.len();
    func.slot_single_block_lifetime = vec![None; n_slots];
    if n_slots == 0 {
        return false;
    }
    let mut has_any_marker = false;
    for blk in &func.blocks {
        for &v in &blk.insts {
            let r = func.inst(v);
            if !r.is_dead() && matches!(r.op, Opcode::StorageLive | Opcode::StorageDead) {
                has_any_marker = true;
                break;
            }
        }
        if has_any_marker {
            break;
        }
    }
    if !has_any_marker {
        return false;
    }

    // Track `SlotAddr`-derived values (including `Cast(PtrToPtr | Transmute)`) so we verify
    // every use stays inside `[live_pos, dead_pos]` and no address escapes in final L-IR.
    let mut val_slot: Vec<Option<usize>> = vec![None; func.num_insts()];
    let mut live_loc: Vec<Option<(usize, u32)>> = vec![None; n_slots];
    let mut dead_loc: Vec<Option<(usize, u32)>> = vec![None; n_slots];
    let mut invalid = vec![false; n_slots];

    for (si, slot) in func.slots.iter().enumerate() {
        if slot.is_indirect_ret || func.is_slot_retired(kfrc_cfg_ir::ir::SlotId(si as u32)) {
            invalid[si] = true;
        }
    }

    for bb in func.compute_rpo() {
        let bi = bb.index();
        let blk = &func.blocks[bi];
        for (pos, &v) in blk.insts.iter().enumerate() {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::StorageLive => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        if live_loc[si].is_some() {
                            invalid[si] = true;
                        } else {
                            live_loc[si] = Some((bi, pos as u32));
                        }
                    }
                }
                Opcode::StorageDead => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        if dead_loc[si].is_some() {
                            invalid[si] = true;
                        } else {
                            dead_loc[si] = Some((bi, pos as u32));
                        }
                    }
                }
                Opcode::SlotAddr => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        val_slot[v.index()] = Some(si);
                    }
                }
                Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr => {
                    if let Some(si) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some(si);
                    }
                }
                Opcode::Cast
                    if matches!(
                        kfrc_cfg_ir::ir::decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    if let Some(si) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some(si);
                    }
                }
                _ => {}
            }
        }
    }

    // Validate that every reference to a candidate slot stays strictly within `(bi, live..=dead)`
    // AND does not escape via store-value, call, inline asm, terminator, or unknown op.
    for (bi, blk) in func.blocks.iter().enumerate() {
        for (pos, &v) in blk.insts.iter().enumerate() {
            let rec = func.inst(v);
            if rec.is_dead() || matches!(rec.op, Opcode::StorageLive | Opcode::StorageDead) {
                continue;
            }
            let pos = pos as u32;
            // Any non-Load/Store-addr/CopyBytes-dst-src/addr-derivation use escapes the slot.
            match rec.op {
                Opcode::SlotAddr | Opcode::Copy | Opcode::FieldAddr => {}
                Opcode::Cast
                    if matches!(
                        kfrc_cfg_ir::ir::decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) => {}
                Opcode::Load => {}
                Opcode::Store => {
                    if let Some(si) = val_slot[rec.b as usize] {
                        invalid[si] = true;
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    for &raw in args.iter().skip(2) {
                        if (raw as usize) < val_slot.len()
                            && let Some(si) = val_slot[raw as usize]
                        {
                            invalid[si] = true;
                        }
                    }
                }
                _ => {
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < val_slot.len()
                            && let Some(si) = val_slot[op.index()]
                        {
                            invalid[si] = true;
                        }
                    });
                }
            }
            let mut check_si = |si: usize| {
                if invalid[si] {
                    return;
                }
                match (live_loc[si], dead_loc[si]) {
                    (Some((lb, lp)), Some((db, dp)))
                        if lb == db && lb == bi && lp < dp && pos >= lp && pos <= dp => {}
                    _ => invalid[si] = true,
                }
            };
            if rec.op == Opcode::SlotAddr && (rec.aux as usize) < n_slots {
                check_si(rec.aux as usize);
            }
            func.for_each_operand(v, |op| {
                if op.is_valid()
                    && op.index() < val_slot.len()
                    && let Some(si) = val_slot[op.index()]
                {
                    check_si(si);
                }
            });
        }
        if let Terminator::Return(Some(rv)) = blk.term
            && rv.is_valid()
            && rv.index() < val_slot.len()
            && let Some(si) = val_slot[rv.index()]
        {
            invalid[si] = true;
        }
        blk.term.for_each_target(|t| {
            for &arg in func.edge_arg_slice(t.args) {
                if arg.is_valid()
                    && arg.index() < val_slot.len()
                    && let Some(si) = val_slot[arg.index()]
                {
                    invalid[si] = true;
                }
            }
        });
    }

    for si in 0..n_slots {
        if !invalid[si]
            && let (Some((lb, lp)), Some((db, dp))) = (live_loc[si], dead_loc[si])
            && lb == db
            && lp < dp
        {
            func.slot_single_block_lifetime[si] = Some((lb as u32, lp, dp));
        }
    }

    // Finally erase all `StorageLive`/`StorageDead` markers before `LirFunction::try_seal`.
    for blk in &func.blocks {
        for &v in &blk.insts {
            let r = func.inst_table.get_mut(v);
            if !r.is_dead() && matches!(r.op, Opcode::StorageLive | Opcode::StorageDead) {
                r.mark_dead();
            }
        }
    }
    true
}

pub fn lower_abi_and_semantics(func: &mut Function) {
    super::checked_tuple::materialize_compact_results(func);
    // Clear any stale lifetime snapshot; exact post-lowering/post-fsched coordinates are
    // extracted at the end of `post_lir::run_post_lir` right before `LirFunction::try_seal`.
    func.clear_slot_lifetimes();
    let u64_ty = func.types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W64,
        signed: false,
    });
    let usize_ty = func.types.intern_shape(TypeShape::Int {
        width: IntegerWidth::Pointer,
        signed: false,
    });
    let bool_ty = func.types.intern_shape(TypeShape::Bool);
    let unit_ty = func.types.intern_shape(TypeShape::Unit);
    let u8_ty = func.types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W8,
        signed: false,
    });
    let raw_ptr_u8_ty = func.types.intern_shape(TypeShape::RawPointer {
        pointee: u8_ty,
        mutability: Mutability::Mut,
    });

    // Move `func.types` out (O(1), zero clone) so we can read layouts while mutating `func`.
    let types = std::mem::take(&mut func.types);

    // Lazily created shared cold Trap block for `BoundsCheck` mid-block splits (ir-and-simd.md §2.3).
    let mut shared_bounds_trap_bb: Option<BlockId> = None;
    let mut did_split_block = false;

    // Worklist-style index loop: `BoundsCheck` mid-block splits append `cont_bb` to `func.blocks`,
    // so `while bi < func.blocks.len()` guarantees every newly created continuation block is lowered!
    let mut bi = 0usize;
    while bi < func.blocks.len() {
        let insts = std::mem::take(&mut func.blocks[bi].insts);
        let mut new_insts = Vec::with_capacity(insts.len());
        let mut iter = insts.into_iter();

        while let Some(v) = iter.next() {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::MakeVariant => {
                    let enum_ty = func.ty(v);
                    let enum_sa = types.size_align(enum_ty);
                    let variant = rec.aux;
                    let fields: Vec<u32> = func.extra_slice(rec.a, rec.b).to_vec();

                    if let Some(el) = types.enum_layout(enum_ty) {
                        match &el.encoding {
                            TagEncoding::Single { .. } => {
                                lower_aggregate_into(
                                    func,
                                    &types,
                                    v,
                                    enum_ty,
                                    Some(variant),
                                    &fields,
                                    u64_ty,
                                    unit_ty,
                                    raw_ptr_u8_ty,
                                    &mut new_insts,
                                );
                                new_insts.push(v);
                                continue;
                            }
                            TagEncoding::Niche {
                                untagged_variant, ..
                            } => {
                                if variant == *untagged_variant {
                                    // L15: Untagged variant of ANY Niche enum (including 16B
                                    // `Option<&str>` / `Option<&[u8]>`) has NO prepended tag word!
                                    lower_aggregate_into(
                                        func,
                                        &types,
                                        v,
                                        enum_ty,
                                        Some(variant),
                                        &fields,
                                        u64_ty,
                                        unit_ty,
                                        raw_ptr_u8_ty,
                                        &mut new_insts,
                                    );
                                    new_insts.push(v);
                                    continue;
                                }
                                let niche_bits = encode_niche_tag(&types, enum_ty, variant)
                                    .unwrap_or_else(|| {
                                        u128::from(encode_variant_tag(&types, enum_ty, variant))
                                    });
                                let tag_off = el.tag.map_or(0, |t| t.offset);
                                if fields.is_empty() && enum_sa.is_some_and(|sa| sa.size <= 8) {
                                    let val = (niche_bits as u64) << ((tag_off % 8) * 8);
                                    let cid = func.add_const(ConstData::Scalar(u128::from(val)));
                                    *func.inst_mut(v) = InstRec::new(
                                        Opcode::Const,
                                        AliasDomain::NONE,
                                        cid.0,
                                        0,
                                        0,
                                    );
                                    func.set_fact(v, ValueFact::Const(val));
                                    new_insts.push(v);
                                    continue;
                                }
                                if fields.is_empty()
                                    && enum_sa.is_some_and(|sa| sa.size > 8 && sa.size <= 16)
                                {
                                    let (tag_word_idx, tag_shift) =
                                        if let Some([f0, f1]) = types.abi_pair(enum_ty) {
                                            if tag_off >= f1.offset {
                                                (1u32, (tag_off - f1.offset) * 8)
                                            } else {
                                                (0u32, (tag_off - f0.offset) * 8)
                                            }
                                        } else {
                                            ((tag_off / 8) as u32, (tag_off % 8) * 8)
                                        };
                                    let shifted_tag = (niche_bits as u64) << tag_shift;
                                    let tc =
                                        func.add_const(ConstData::Scalar(u128::from(shifted_tag)));
                                    let tv = func.alloc_inst(
                                        InstRec::new(Opcode::Const, AliasDomain::NONE, tc.0, 0, 0),
                                        u64_ty,
                                        ValueFact::Const(shifted_tag),
                                    );
                                    let zc = func.add_const(ConstData::Scalar(0));
                                    let zv = func.alloc_inst(
                                        InstRec::new(Opcode::Const, AliasDomain::NONE, zc.0, 0, 0),
                                        u64_ty,
                                        ValueFact::Const(0),
                                    );
                                    new_insts.push(tv);
                                    new_insts.push(zv);
                                    let (w0, w1) = if tag_word_idx == 0 {
                                        (tv, zv)
                                    } else {
                                        (zv, tv)
                                    };
                                    *func.inst_mut(v) = InstRec::new(
                                        Opcode::PackWords,
                                        AliasDomain::NONE,
                                        0,
                                        w0.0,
                                        w1.0,
                                    );
                                    new_insts.push(v);
                                    continue;
                                }
                                // Niche variant with payload fields: materialize via temp slot.
                                let (slot_addr, slot_alias) = alloc_temp_slot(
                                    func,
                                    &types,
                                    enum_ty,
                                    raw_ptr_u8_ty,
                                    &mut new_insts,
                                );
                                let tag_ty = el.tag.map_or(u64_ty, |t| t.ty);
                                let tc = func.add_const(ConstData::Scalar(niche_bits));
                                let tv = func.alloc_inst(
                                    InstRec::new(Opcode::Const, AliasDomain::NONE, tc.0, 0, 0),
                                    tag_ty,
                                    ValueFact::Const(niche_bits as u64),
                                );
                                new_insts.push(tv);
                                store_value_to_slot(
                                    func,
                                    &types,
                                    slot_addr,
                                    slot_alias,
                                    tag_off as u32,
                                    tv,
                                    tag_ty,
                                    u64_ty,
                                    unit_ty,
                                    &mut new_insts,
                                );
                                for (fi, &fid) in fields.iter().enumerate() {
                                    let fv = ValueId(fid);
                                    let fty = func.ty(fv);
                                    let foff =
                                        field_byte_offset_in(&types, enum_ty, Some(variant), fi as u32)
                                            .unwrap_or((fi as u64 + 1) * 8)
                                            as u32;
                                    store_value_to_slot(
                                        func,
                                        &types,
                                        slot_addr,
                                        slot_alias,
                                        foff,
                                        fv,
                                        fty,
                                        u64_ty,
                                        unit_ty,
                                        &mut new_insts,
                                    );
                                }
                                load_value_from_slot_into(
                                    func,
                                    &types,
                                    v,
                                    enum_ty,
                                    slot_addr,
                                    slot_alias,
                                    u64_ty,
                                    &mut new_insts,
                                );
                                new_insts.push(v);
                                continue;
                            }
                            TagEncoding::Direct { .. } => {
                                let tag_val = encode_variant_tag(&types, enum_ty, variant);
                                let tag_off = el.tag.map_or(0, |t| t.offset);
                                let tag_ty = el.tag.map_or(u64_ty, |t| t.ty);
                                let non_zst_fields: Vec<(u32, ValueId)> = fields
                                    .iter()
                                    .enumerate()
                                    .filter_map(|(fi, &fid)| {
                                        let fv = ValueId(fid);
                                        if types
                                            .size_align(func.ty(fv))
                                            .is_some_and(|s| s.size == 0)
                                        {
                                            None
                                        } else {
                                            Some((fi as u32, fv))
                                        }
                                    })
                                    .collect();
                                if non_zst_fields.is_empty() && tag_off == 0 {
                                    let tc = func.add_const(ConstData::Scalar(u128::from(tag_val)));
                                    *func.inst_mut(v) = InstRec::new(
                                        Opcode::Const,
                                        AliasDomain::NONE,
                                        tc.0,
                                        0,
                                        0,
                                    );
                                    func.set_fact(v, ValueFact::Const(tag_val));
                                    new_insts.push(v);
                                    continue;
                                }
                                // Check if direct 2-word pair layout: tag at word 0 (offset 0), single payload at word 1 (offset 8).
                                if non_zst_fields.len() == 1
                                    && tag_off == 0
                                    && enum_sa.is_some_and(|sa| sa.size > 8 && sa.size <= 16)
                                {
                                    let (fi, fv) = non_zst_fields[0];
                                    let foff = field_byte_offset_in(&types, enum_ty, Some(variant), fi);
                                    if foff.is_none_or(|o| o == 8) {
                                        let tc =
                                            func.add_const(ConstData::Scalar(u128::from(tag_val)));
                                        let tv = func.alloc_inst(
                                            InstRec::new(
                                                Opcode::Const,
                                                AliasDomain::NONE,
                                                tc.0,
                                                0,
                                                0,
                                            ),
                                            u64_ty,
                                            ValueFact::Const(tag_val),
                                        );
                                        new_insts.push(tv);
                                        *func.inst_mut(v) = InstRec::new(
                                            Opcode::PackWords,
                                            AliasDomain::NONE,
                                            0,
                                            tv.0,
                                            fv.0,
                                        );
                                        new_insts.push(v);
                                        continue;
                                    }
                                }
                                // General direct enum (compact <= 8B tagged, multi-field, or non-standard offsets):
                                // materialize via temp slot with exact tag + field offsets!
                                let (slot_addr, slot_alias) = alloc_temp_slot(
                                    func,
                                    &types,
                                    enum_ty,
                                    raw_ptr_u8_ty,
                                    &mut new_insts,
                                );
                                let zero_c = func.add_const(ConstData::Scalar(0));
                                let zero_v = func.alloc_inst(
                                    InstRec::new(Opcode::Const, AliasDomain::NONE, zero_c.0, 0, 0),
                                    u64_ty,
                                    ValueFact::Const(0),
                                );
                                new_insts.push(zero_v);
                                let total_sz = func.slots[func.slots.len() - 1].size;
                                let mut zoff = 0u32;
                                while zoff + 8 <= total_sz {
                                    let zst = func.alloc_inst(
                                        InstRec::new(
                                            Opcode::Store,
                                            slot_alias,
                                            zoff,
                                            slot_addr.0,
                                            zero_v.0,
                                        ),
                                        unit_ty,
                                        ValueFact::Unknown,
                                    );
                                    new_insts.push(zst);
                                    zoff += 8;
                                }
                                let tc = func.add_const(ConstData::Scalar(u128::from(tag_val)));
                                let tv = func.alloc_inst(
                                    InstRec::new(Opcode::Const, AliasDomain::NONE, tc.0, 0, 0),
                                    tag_ty,
                                    ValueFact::Const(tag_val),
                                );
                                new_insts.push(tv);
                                store_value_to_slot(
                                    func,
                                    &types,
                                    slot_addr,
                                    slot_alias,
                                    tag_off as u32,
                                    tv,
                                    tag_ty,
                                    u64_ty,
                                    unit_ty,
                                    &mut new_insts,
                                );
                                for (fi, fv) in non_zst_fields {
                                    let fty = func.ty(fv);
                                    let foff =
                                        field_byte_offset_in(&types, enum_ty, Some(variant), fi)
                                            .unwrap_or((u64::from(fi) + 1) * 8)
                                            as u32;
                                    store_value_to_slot(
                                        func,
                                        &types,
                                        slot_addr,
                                        slot_alias,
                                        foff,
                                        fv,
                                        fty,
                                        u64_ty,
                                        unit_ty,
                                        &mut new_insts,
                                    );
                                }
                                load_value_from_slot_into(
                                    func,
                                    &types,
                                    v,
                                    enum_ty,
                                    slot_addr,
                                    slot_alias,
                                    u64_ty,
                                    &mut new_insts,
                                );
                                new_insts.push(v);
                                continue;
                            }
                            TagEncoding::Empty => {
                                let cid = func.add_const(ConstData::ZeroSized);
                                *func.inst_mut(v) =
                                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
                                func.set_fact(v, ValueFact::Const(0));
                                new_insts.push(v);
                                continue;
                            }
                        }
                    }

                    // Synthetic enum without recorded EnumLayout: tag in word 0, payload in word 1.
                    let tag_val = encode_variant_tag(&types, enum_ty, variant);
                    let tag_cid = func.add_const(ConstData::Scalar(u128::from(tag_val)));
                    let tag_v = func.alloc_inst(
                        InstRec::new(Opcode::Const, AliasDomain::NONE, tag_cid.0, 0, 0),
                        u64_ty,
                        ValueFact::Const(tag_val),
                    );
                    new_insts.push(tag_v);
                    if fields.is_empty() {
                        *func.inst_mut(v) =
                            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, tag_v.0, 0);
                        func.set_fact(v, ValueFact::Const(tag_val));
                    } else if fields.len() == 1 {
                        *func.inst_mut(v) = InstRec::new(
                            Opcode::PackWords,
                            AliasDomain::NONE,
                            0,
                            tag_v.0,
                            fields[0],
                        );
                    } else {
                        let (slot_addr, slot_alias) =
                            alloc_temp_slot(func, &types, enum_ty, raw_ptr_u8_ty, &mut new_insts);
                        store_value_to_slot(
                            func,
                            &types,
                            slot_addr,
                            slot_alias,
                            0,
                            tag_v,
                            u64_ty,
                            u64_ty,
                            unit_ty,
                            &mut new_insts,
                        );
                        for (fi, &fid) in fields.iter().enumerate() {
                            let fv = ValueId(fid);
                            let fty = func.ty(fv);
                            store_value_to_slot(
                                func,
                                &types,
                                slot_addr,
                                slot_alias,
                                ((fi + 1) * 8) as u32,
                                fv,
                                fty,
                                u64_ty,
                                unit_ty,
                                &mut new_insts,
                            );
                        }
                        load_value_from_slot_into(
                            func,
                            &types,
                            v,
                            enum_ty,
                            slot_addr,
                            slot_alias,
                            u64_ty,
                            &mut new_insts,
                        );
                    }
                    new_insts.push(v);
                }

                Opcode::Discriminant => {
                    let src = ValueId(rec.a);
                    let src_ty = func.ty(src);
                    if let Some(el) = types.enum_layout(src_ty) {
                        match &el.encoding {
                            TagEncoding::Single { discriminant, .. } => {
                                let dst_ty = func.ty(v);
                                let dval = normalize_disc_for_ty_in(&types, dst_ty, *discriminant);
                                let cid = func.add_const(ConstData::Scalar(u128::from(dval)));
                                *func.inst_mut(v) =
                                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
                                func.set_fact(v, ValueFact::Const(dval));
                            }
                            TagEncoding::Niche {
                                untagged_variant,
                                niche_variants,
                                niche_start,
                            } => {
                                let dst_ty = func.ty(v);
                                let tag_mask = niche_tag_mask(&types, src_ty);
                                let tag_off = el.tag.map_or(0, |t| t.offset);
                                let (tag_word_idx, tag_bit_shift) =
                                    if let Some([f0, f1]) = types.abi_pair(src_ty) {
                                        if tag_off >= f1.offset {
                                            (1u32, (tag_off - f1.offset) * 8)
                                        } else {
                                            (0u32, (tag_off - f0.offset) * 8)
                                        }
                                    } else {
                                        ((tag_off / 8) as u32, (tag_off % 8) * 8)
                                    };
                                let mut w0 = func.alloc_inst(
                                    InstRec::new(
                                        Opcode::ExtractWord,
                                        AliasDomain::NONE,
                                        tag_word_idx,
                                        src.0,
                                        0,
                                    ),
                                    u64_ty,
                                    ValueFact::Unknown,
                                );
                                new_insts.push(w0);
                                if tag_bit_shift > 0 {
                                    let sc = func
                                        .add_const(ConstData::Scalar(u128::from(tag_bit_shift)));
                                    let sv = func.alloc_inst(
                                        InstRec::new(Opcode::Const, AliasDomain::NONE, sc.0, 0, 0),
                                        u64_ty,
                                        ValueFact::Const(u64::from(tag_bit_shift)),
                                    );
                                    new_insts.push(sv);
                                    let shifted = func.alloc_inst(
                                        InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::Shr),
                                            w0.0,
                                            sv.0,
                                        ),
                                        u64_ty,
                                        ValueFact::Unknown,
                                    );
                                    new_insts.push(shifted);
                                    w0 = shifted;
                                }
                                if tag_mask != u64::MAX {
                                    let mc = func.add_const(ConstData::Scalar(u128::from(tag_mask)));
                                    let mv = func.alloc_inst(
                                        InstRec::new(Opcode::Const, AliasDomain::NONE, mc.0, 0, 0),
                                        u64_ty,
                                        ValueFact::Const(tag_mask),
                                    );
                                    new_insts.push(mv);
                                    let masked = func.alloc_inst(
                                        InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::BitAnd),
                                            w0.0,
                                            mv.0,
                                        ),
                                        u64_ty,
                                        ValueFact::UnsignedRange {
                                            min: 0,
                                            max: tag_mask,
                                        },
                                    );
                                    new_insts.push(masked);
                                    w0 = masked;
                                }
                                let disc_v = emit_niche_discriminant(
                                    func,
                                    &types,
                                    src_ty,
                                    dst_ty,
                                    w0,
                                    u64_ty,
                                    u64_ty,
                                    tag_mask,
                                    *untagged_variant,
                                    niche_variants,
                                    *niche_start,
                                    &mut new_insts,
                                );
                                *func.inst_mut(v) = copy_or_bitcast_rec(func, &types, disc_v, dst_ty);
                                if func.inst(v).op == Opcode::Copy {
                                    func.set_fact(v, func.fact(disc_v));
                                }
                            }
                            TagEncoding::Direct { .. } => {
                                let dst_ty = func.ty(v);
                                let tag_off = el.tag.map_or(0, |t| t.offset);
                                let tag_mask = niche_tag_mask(&types, src_ty);
                                let (tag_word_idx, tag_bit_shift) =
                                    if let Some([f0, f1]) = types.abi_pair(src_ty) {
                                        if tag_off >= f1.offset {
                                            (1u32, (tag_off - f1.offset) * 8)
                                        } else {
                                            (0u32, (tag_off - f0.offset) * 8)
                                        }
                                    } else {
                                        ((tag_off / 8) as u32, (tag_off % 8) * 8)
                                    };
                                let tag_signed_ty = el.tag.and_then(|t| {
                                    kfrc_cfg_ir::ir::scalar_int_info_in(&types, t.ty)
                                        .filter(|&(bits, signed)| signed && bits < 64)
                                        .map(|_| t.ty)
                                });
                                if tag_bit_shift == 0
                                    && tag_mask == u64::MAX
                                    && tag_signed_ty.is_none()
                                {
                                    *func.inst_mut(v) = InstRec::new(
                                        Opcode::ExtractWord,
                                        AliasDomain::NONE,
                                        tag_word_idx,
                                        src.0,
                                        0,
                                    );
                                } else {
                                    let mut w0 = func.alloc_inst(
                                        InstRec::new(
                                            Opcode::ExtractWord,
                                            AliasDomain::NONE,
                                            tag_word_idx,
                                            src.0,
                                            0,
                                        ),
                                        u64_ty,
                                        ValueFact::Unknown,
                                    );
                                    new_insts.push(w0);
                                    if tag_bit_shift > 0 {
                                        let sc = func.add_const(ConstData::Scalar(u128::from(
                                            tag_bit_shift,
                                        )));
                                        let sv = func.alloc_inst(
                                            InstRec::new(
                                                Opcode::Const,
                                                AliasDomain::NONE,
                                                sc.0,
                                                0,
                                                0,
                                            ),
                                            u64_ty,
                                            ValueFact::Const(u64::from(tag_bit_shift)),
                                        );
                                        new_insts.push(sv);
                                        let shifted = func.alloc_inst(
                                            InstRec::new(
                                                Opcode::BinOp,
                                                AliasDomain::NONE,
                                                encode_binop(BinaryOp::Shr),
                                                w0.0,
                                                sv.0,
                                            ),
                                            u64_ty,
                                            ValueFact::Unknown,
                                        );
                                        new_insts.push(shifted);
                                        w0 = shifted;
                                    }
                                    if let Some(st_ty) = tag_signed_ty {
                                        // L30: Cast leaves `inst_flags::SIGNED` cleared.
                                        let sext = func.alloc_inst(
                                            InstRec::new(
                                                Opcode::Cast,
                                                AliasDomain::NONE,
                                                encode_cast(CastKind::IntToInt),
                                                w0.0,
                                                0,
                                            ),
                                            st_ty,
                                            ValueFact::Unknown,
                                        );
                                        new_insts.push(sext);
                                        *func.inst_mut(v) =
                                            copy_or_bitcast_rec(func, &types, sext, dst_ty);
                                    } else if tag_mask != u64::MAX {
                                        let mc =
                                            func.add_const(ConstData::Scalar(u128::from(tag_mask)));
                                        let mv = func.alloc_inst(
                                            InstRec::new(
                                                Opcode::Const,
                                                AliasDomain::NONE,
                                                mc.0,
                                                0,
                                                0,
                                            ),
                                            u64_ty,
                                            ValueFact::Const(tag_mask),
                                        );
                                        new_insts.push(mv);
                                        let masked = func.alloc_inst(
                                            InstRec::new(
                                                Opcode::BinOp,
                                                AliasDomain::NONE,
                                                encode_binop(BinaryOp::BitAnd),
                                                w0.0,
                                                mv.0,
                                            ),
                                            u64_ty,
                                            ValueFact::UnsignedRange {
                                                min: 0,
                                                max: tag_mask,
                                            },
                                        );
                                        new_insts.push(masked);
                                        if dst_ty == u64_ty {
                                            *func.inst_mut(v) = InstRec::new(
                                                Opcode::Copy,
                                                AliasDomain::NONE,
                                                0,
                                                masked.0,
                                                0,
                                            );
                                            func.set_fact(
                                                v,
                                                ValueFact::UnsignedRange {
                                                    min: 0,
                                                    max: tag_mask,
                                                },
                                            );
                                        } else {
                                            *func.inst_mut(v) = InstRec::new(
                                                Opcode::Cast,
                                                AliasDomain::NONE,
                                                encode_cast(CastKind::IntToInt),
                                                masked.0,
                                                0,
                                            );
                                            func.set_fact(
                                                v,
                                                ValueFact::UnsignedRange {
                                                    min: 0,
                                                    max: tag_mask,
                                                },
                                            );
                                        }
                                    } else {
                                        *func.inst_mut(v) =
                                            copy_or_bitcast_rec(func, &types, w0, dst_ty);
                                    }
                                }
                            }
                            _ => {
                                *func.inst_mut(v) = InstRec::new(
                                    Opcode::ExtractWord,
                                    AliasDomain::NONE,
                                    0,
                                    src.0,
                                    0,
                                );
                            }
                        }
                    } else {
                        *func.inst_mut(v) =
                            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, src.0, 0);
                    }
                    new_insts.push(v);
                }

                Opcode::VariantPayload => {
                    let src = ValueId(rec.a);
                    let src_ty = func.ty(src);
                    let dst_ty = func.ty(v);
                    let off_opt = field_byte_offset_in(&types, src_ty, Some(rec.aux), rec.b);
                    let el = types.enum_layout(src_ty);
                    let is_untagged = el.is_some_and(|e| match &e.encoding {
                        TagEncoding::Single { .. } => true,
                        TagEncoding::Niche {
                            untagged_variant, ..
                        } => rec.aux == *untagged_variant,
                        _ => false,
                    });
                    if let Some(off) = off_opt {
                        // L15: Use the exact recorded byte offset for ALL enums (16B Niche
                        // `Option<&str>`, Single, Direct, subword fields, 32B/64B SIMD wrappers)!
                        lower_field_extract_at_offset(
                            func,
                            &types,
                            v,
                            src,
                            src_ty,
                            dst_ty,
                            off,
                            u64_ty,
                            unit_ty,
                            raw_ptr_u8_ty,
                            &mut new_insts,
                        );
                    } else if is_untagged {
                        let dst_sa = types.size_align(dst_ty);
                        let src_sa = types.size_align(src_ty);
                        let dst_is_vec = Function::vec_width_bits_in(&types, dst_ty).is_some();
                        if rec.b == 0
                            && (dst_is_vec
                                || (dst_sa.is_some() && dst_sa.map(|s| s.size) == src_sa.map(|s| s.size)))
                        {
                            *func.inst_mut(v) = copy_or_bitcast_rec(func, &types, src, dst_ty);
                        } else {
                            *func.inst_mut(v) = InstRec::new(
                                Opcode::ExtractWord,
                                AliasDomain::NONE,
                                rec.b,
                                src.0,
                                0,
                            );
                        }
                    } else {
                        // Synthetic enum without recorded EnumLayout: tag in word 0, payload `b` in word `b + 1`.
                        *func.inst_mut(v) = InstRec::new(
                            Opcode::ExtractWord,
                            AliasDomain::NONE,
                            rec.b + 1,
                            src.0,
                            0,
                        );
                    }
                    new_insts.push(v);
                }

                Opcode::MakeSlice => {
                    *func.inst_mut(v) =
                        InstRec::new(Opcode::PackWords, rec.alias, 0, rec.a, rec.b);
                    new_insts.push(v);
                }

                Opcode::SlicePtr => {
                    *func.inst_mut(v) =
                        InstRec::new(Opcode::ExtractWord, rec.alias, 0, rec.a, 0);
                    new_insts.push(v);
                }

                Opcode::SliceLen => {
                    *func.inst_mut(v) =
                        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, rec.a, 0);
                    new_insts.push(v);
                }

                Opcode::Field => {
                    let src = ValueId(rec.a);
                    let src_ty = func.ty(src);
                    let dst_ty = func.ty(v);
                    let src_vec_bits = Function::vec_width_bits_in(&types, src_ty);
                    let dst_vec_bits = Function::vec_width_bits_in(&types, dst_ty);
                    let off_opt = field_byte_offset_in(&types, src_ty, None, rec.aux);

                    if let Some(bits) = src_vec_bits {
                        if dst_vec_bits == Some(bits) && off_opt.is_none_or(|o| o == 0) {
                            *func.inst_mut(v) = copy_or_bitcast_rec(func, &types, src, dst_ty);
                        } else {
                            // Sub-field extraction on a Bank-1 `TypeShape::Simd` (e.g. `u64x4.2`)
                            // MUST never emit GPR `ExtractWord`: spill to typed slot + Load lane.
                            let bytes = u32::from(bits / 8);
                            let lane_off = match types.shape(src_ty) {
                                TypeShape::Simd { element, .. } => {
                                    let elem_sz =
                                        types.size_align(*element).map_or(8, |sa| sa.size);
                                    u64::from(rec.aux).saturating_mul(elem_sz)
                                }
                                _ => off_opt.unwrap_or(u64::from(rec.aux) * 8),
                            };
                            let slot_idx = func.slots.len() as u32;
                            let slot_alias = AliasDomain::local(slot_idx);
                            let slot = func.add_slot(StackSlotDecl {
                                ty: src_ty,
                                size: bytes,
                                align: bytes,
                                alias: slot_alias,
                                is_indirect_ret: false,
                            });
                            let addr_v = func.alloc_inst(
                                InstRec::new(Opcode::SlotAddr, slot_alias, slot.0, 0, 0),
                                raw_ptr_u8_ty,
                                ValueFact::NonNull,
                            );
                            let st_v = func.alloc_inst(
                                InstRec::new(Opcode::Store, slot_alias, 0, addr_v.0, src.0),
                                unit_ty,
                                ValueFact::Unknown,
                            );
                            new_insts.push(addr_v);
                            new_insts.push(st_v);
                            *func.inst_mut(v) = InstRec::new(
                                Opcode::Load,
                                slot_alias,
                                lane_off as u32,
                                addr_v.0,
                                0,
                            );
                        }
                    } else if let Some(off) = off_opt {
                        // L15: Exact recorded field byte offset (handles reordered structs,
                        // leading ZSTs, compact subword fields, 32B/64B wrappers, etc.).
                        lower_field_extract_at_offset(
                            func,
                            &types,
                            v,
                            src,
                            src_ty,
                            dst_ty,
                            off,
                            u64_ty,
                            unit_ty,
                            raw_ptr_u8_ty,
                            &mut new_insts,
                        );
                    } else if dst_vec_bits.is_some()
                        && rec.aux == 0
                        && types.size_align(dst_ty) == types.size_align(src_ty)
                    {
                        *func.inst_mut(v) = copy_or_bitcast_rec(func, &types, src, dst_ty);
                    } else {
                        // Synthetic IR test without recorded AggregateLayout: word index = field index.
                        *func.inst_mut(v) = InstRec::new(
                            Opcode::ExtractWord,
                            AliasDomain::NONE,
                            rec.aux,
                            rec.a,
                            0,
                        );
                    }
                    new_insts.push(v);
                }

                Opcode::MakeAggregate => {
                    let dst_ty = func.ty(v);
                    let fields: Vec<u32> = func.extra_slice(rec.a, rec.b).to_vec();
                    lower_aggregate_into(
                        func,
                        &types,
                        v,
                        dst_ty,
                        None,
                        &fields,
                        u64_ty,
                        unit_ty,
                        raw_ptr_u8_ty,
                        &mut new_insts,
                    );
                    new_insts.push(v);
                }

                Opcode::UpdateField => {
                    let base = ValueId(rec.a);
                    let new_val = ValueId(rec.b);
                    let dst_ty = func.ty(v);
                    let new_ty = func.ty(new_val);
                    let dst_sa = types.size_align(dst_ty);
                    let new_sa = types.size_align(new_ty);
                    let off_opt = field_byte_offset_in(&types, dst_ty, None, rec.aux);
                    let off = off_opt.unwrap_or(u64::from(rec.aux) * 8);

                    if new_sa.is_some_and(|s| s.size == 0) {
                        *func.inst_mut(v) = copy_or_bitcast_rec(func, &types, base, dst_ty);
                        new_insts.push(v);
                        continue;
                    }
                    if off == 0 && dst_sa.is_some() && dst_sa == new_sa {
                        *func.inst_mut(v) = copy_or_bitcast_rec(func, &types, new_val, dst_ty);
                        new_insts.push(v);
                        continue;
                    }

                    // Fast 2-word `ScalarPair` register update when `new_val` exactly replaces word 0 or word 1.
                    let dst_is_vec = Function::vec_width_bits_in(&types, dst_ty).is_some();
                    let mut fast_paired = false;
                    if !dst_is_vec
                        && let Some([f0, f1]) = types.abi_pair(dst_ty)
                        && f0.offset == 0
                        && f1.offset == 8
                    {
                        let f0_sz = types.size_align(f0.ty).map(|s| s.size);
                        let f1_sz = types.size_align(f1.ty).map(|s| s.size);
                        let new_sz = new_sa.map(|s| s.size);
                        if off == 0 && (f0_sz.is_none() || new_sz == f0_sz) {
                            let old_w1 = func.alloc_inst(
                                InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, base.0, 0),
                                f1.ty,
                                ValueFact::Unknown,
                            );
                            new_insts.push(old_w1);
                            *func.inst_mut(v) = InstRec::new(
                                Opcode::PackWords,
                                AliasDomain::NONE,
                                0,
                                new_val.0,
                                old_w1.0,
                            );
                            fast_paired = true;
                        } else if off == 8 && (f1_sz.is_none() || new_sz == f1_sz) {
                            let old_w0 = func.alloc_inst(
                                InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, base.0, 0),
                                f0.ty,
                                ValueFact::Unknown,
                            );
                            new_insts.push(old_w0);
                            *func.inst_mut(v) = InstRec::new(
                                Opcode::PackWords,
                                AliasDomain::NONE,
                                0,
                                old_w0.0,
                                new_val.0,
                            );
                            fast_paired = true;
                        }
                    } else if !dst_is_vec
                        && types.aggregate(dst_ty).is_none()
                        && dst_sa.is_none_or(|sa| sa.size > 8 && sa.size <= 16)
                        && rec.aux <= 1
                    {
                        let other_word = 1 - rec.aux;
                        let other = func.alloc_inst(
                            InstRec::new(
                                Opcode::ExtractWord,
                                AliasDomain::NONE,
                                other_word,
                                base.0,
                                0,
                            ),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        new_insts.push(other);
                        let (w0, w1) = if rec.aux == 0 {
                            (new_val, other)
                        } else {
                            (other, new_val)
                        };
                        *func.inst_mut(v) =
                            InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, w0.0, w1.0);
                        fast_paired = true;
                    }

                    if !fast_paired {
                        let (slot_addr, slot_alias) =
                            alloc_temp_slot(func, &types, dst_ty, raw_ptr_u8_ty, &mut new_insts);
                        store_value_to_slot(
                            func,
                            &types,
                            slot_addr,
                            slot_alias,
                            0,
                            base,
                            func.ty(base),
                            u64_ty,
                            unit_ty,
                            &mut new_insts,
                        );
                        store_value_to_slot(
                            func,
                            &types,
                            slot_addr,
                            slot_alias,
                            off as u32,
                            new_val,
                            new_ty,
                            u64_ty,
                            unit_ty,
                            &mut new_insts,
                        );
                        load_value_from_slot_into(
                            func,
                            &types,
                            v,
                            dst_ty,
                            slot_addr,
                            slot_alias,
                            u64_ty,
                            &mut new_insts,
                        );
                    }
                    new_insts.push(v);
                }

                Opcode::BoundsCheck => {
                    // Stage 3 §2.3: Mid-block CFG split into unsigned `BinOp(Lt, idx, len)`
                    // (`flags = NONE`, strictly unsigned!) + `Branch(cont_bb, shared_trap_bb)`.
                    let idx = ValueId(rec.a);
                    let len = ValueId(rec.b);
                    let trap_bb = match shared_bounds_trap_bb {
                        Some(tb) => tb,
                        None => {
                            let tb = func.new_block();
                            func.blocks[tb.index()].is_cold = true;
                            func.blocks[tb.index()].loop_depth = 0;
                            func.blocks[tb.index()].term = Terminator::Trap {
                                reason: TrapKind::BoundsCheck,
                            };
                            shared_bounds_trap_bb = Some(tb);
                            tb
                        }
                    };
                    let cont_bb = func.new_block();
                    let cur_depth = func.blocks[bi].loop_depth;
                    let cur_cold = func.blocks[bi].is_cold;
                    let orig_term = std::mem::replace(
                        &mut func.blocks[bi].term,
                        Terminator::Unreachable,
                    );
                    let remaining: Vec<ValueId> = iter.collect();
                    func.blocks[cont_bb.index()].insts = remaining;
                    func.blocks[cont_bb.index()].term = orig_term;
                    func.blocks[cont_bb.index()].loop_depth = cur_depth;
                    func.blocks[cont_bb.index()].is_cold = cur_cold;
                    func.blocks[cont_bb.index()].returns_err = func.blocks[bi].returns_err;

                    // Rewrite `v` dead and emit unsigned `cond = Lt(idx, len)` in `bi`.
                    func.inst_mut(v).mark_dead();
                    let cond = func.alloc_inst(
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(BinaryOp::Lt),
                            idx.0,
                            len.0,
                        ),
                        bool_ty,
                        ValueFact::UnsignedRange { min: 0, max: 1 },
                    );
                    new_insts.push(cond);
                    func.blocks[bi].term = Terminator::Branch {
                        cond,
                        then_target: JumpTarget {
                            block: cont_bb,
                            args: RangeU32::EMPTY,
                        },
                        else_target: JumpTarget {
                            block: trap_bb,
                            args: RangeU32::EMPTY,
                        },
                    };
                    did_split_block = true;
                    break;
                }

                Opcode::HeapAlloc => {
                    // L46 + Backend v3 M4: Read `HeapAllocDecl` from `Function::heap_allocs`
                    // (preserving exact v0-mangled Rust 1.94+ allocator shim symbols when present)
                    // and fallible nullable contract (`ValueFact::Unknown`).
                    let decl = func.heap_alloc_decl(rec.aux);
                    let symbol = if let Some(sid) = decl.alloc_sym {
                        func.symbols
                            .get(sid as usize)
                            .cloned()
                            .unwrap_or_else(|| {
                                if decl.zeroed {
                                    "__rust_alloc_zeroed".to_owned()
                                } else {
                                    "__rust_alloc".to_owned()
                                }
                            })
                    } else if decl.zeroed {
                        "__rust_alloc_zeroed".to_owned()
                    } else {
                        "__rust_alloc".to_owned()
                    };
                    let callee_id = func.add_callee(CalleeDecl {
                        symbol,
                        abi: FunctionAbi {
                            args: vec![PassMode::Direct, PassMode::Direct],
                            ret: PassMode::Direct,
                            c_variadic: false,
                        },
                        calling_conv: CallingConv::SysV,
                        atomic_kind: None,
                    });
                    let (start, len) = func.push_extra(&[rec.a, rec.b]);
                    *func.inst_mut(v) = InstRec::new(
                        Opcode::Call,
                        AliasDomain::SHARED_UNKNOWN,
                        callee_id.0,
                        start,
                        len,
                    );
                    func.set_fact(v, ValueFact::Unknown);
                    new_insts.push(v);
                }

                Opcode::HeapFree => {
                    // L46: Losslessly lower 3-arg `HeapFree([ptr, size, align])` to
                    // `Call(__rust_dealloc(ptr, size, align))`.
                    let ops: Vec<u32> = func.extra_slice(rec.a, rec.b).to_vec();
                    let (ptr_raw, size_raw, align_raw) = if ops.len() >= 3 {
                        (ops[0], ops[1], ops[2])
                    } else {
                        let cid = func.add_const(ConstData::Scalar(1));
                        let align_v = func.alloc_inst(
                            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                            usize_ty,
                            ValueFact::Const(1),
                        );
                        new_insts.push(align_v);
                        (
                            ops.first().copied().unwrap_or(0),
                            ops.get(1).copied().unwrap_or(0),
                            align_v.0,
                        )
                    };
                    let dealloc_symbol = if rec.aux >= 1 {
                        func.symbols
                            .get((rec.aux - 1) as usize)
                            .cloned()
                            .unwrap_or_else(|| "__rust_dealloc".to_owned())
                    } else {
                        "__rust_dealloc".to_owned()
                    };
                    let callee_id = func.add_callee(CalleeDecl {
                        symbol: dealloc_symbol,
                        abi: FunctionAbi {
                            args: vec![PassMode::Direct, PassMode::Direct, PassMode::Direct],
                            ret: PassMode::Ignore,
                            c_variadic: false,
                        },
                        calling_conv: CallingConv::SysV,
                        atomic_kind: None,
                    });
                    let (start, len) = func.push_extra(&[ptr_raw, size_raw, align_raw]);
                    *func.inst_mut(v) = InstRec::new(
                        Opcode::Call,
                        AliasDomain::SHARED_UNKNOWN,
                        callee_id.0,
                        start,
                        len,
                    );
                    new_insts.push(v);
                }

                Opcode::Assume | Opcode::Escape => {
                    // Semantic proof / escape markers already consumed by S-IR passes; erase.
                    func.inst_mut(v).mark_dead();
                }

                Opcode::StorageLive | Opcode::StorageDead => {
                    // C3: Keep `StorageLive`/`StorageDead` markers alive through `legalize_i128`,
                    // `cleanup_layout_cfg`, and `fsched` so exact final L-IR single-block slot
                    // lifetimes are extracted and erased right before `LirFunction::try_seal`.
                    new_insts.push(v);
                }

                _ => new_insts.push(v),
            }
        }
        func.blocks[bi].insts = new_insts;
        bi += 1;
    }

    func.types = types;
    if did_split_block {
        func.analyze_cfg_and_escapes();
    }
}
