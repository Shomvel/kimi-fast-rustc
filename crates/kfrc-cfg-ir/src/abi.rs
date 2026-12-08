//! Custom internal ABI selection (Issue #24 P1.1) and tracked layout lowering (F14).
//!
//! - Public / `extern` / address-taken functions use standard x86-64 System V ABI (`SysV`).
//! - Crate-internal non-address-taken functions returning multi-word aggregates opt into
//!   `InternalFast` (up to 4 return GPRs: `rax, rdx, rcx, r8`), avoiding forced SysV
//!   16-byte indirect stack spills.
//! - Crate-internal functions returning 2-variant `Result<T, E>` / `Option<T>` enums opt
//!   into `DualChannelResult`: hot `Ok` payload in `rax`, discriminant in `rdx`, cold `Err`
//!   only materialized on the error path.
//! - All layout/offset queries during lowering go through `TrackedQueryOracle` so every
//!   dependency is automatically registered in `QueryDeps` (F14 closure).

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{PassMode, TagEncoding, TyId, TypeOracle, TypeShape};

use crate::alias::AliasDomain;
use crate::ir::{
    CallingConv, ConstData, Function, InstRec, IrStage, Opcode, ValueFact, ValueId, encode_binop,
};
use crate::summary::{FunctionSummary, TrackedQueryOracle};

/// Physical x86-64 GPR ABI register sequences.
pub const SYSV_ARG_REGS: [u8; 6] = [7, 6, 2, 1, 8, 9]; // rdi, rsi, rdx, rcx, r8, r9
pub const SYSV_RET_REGS: [u8; 2] = [0, 2]; // rax, rdx

/// Select the optimal calling convention for `func` based on linkage/address-taken visibility.
pub fn select_calling_conv(
    func: &Function,
    is_internal: bool,
    is_address_taken: bool,
    oracle: &TrackedQueryOracle<'_>,
) -> CallingConv {
    if !is_internal || is_address_taken || func.abi.c_variadic {
        return CallingConv::SysV;
    }

    let ret_ty = func.return_ty;
    let sem = func.types.semantic();

    // Check for 2-variant Result/Option-shaped enum returned in a register pair -> DualChannelResult!
    // Only opt in when `abi.ret == PassMode::Pair` so register assignment (`rax`, `rdx`) stays
    // 100% compatible with SysV callers that haven't been rewritten to a custom ABI.
    if func.abi.ret == PassMode::Pair
        && sem.is_enum(ret_ty)
        && sem.variant_count(ret_ty) == Some(2)
        && let Some(sa) = oracle.size_align(ret_ty)
        && sa.size <= 16
    {
        return CallingConv::DualChannelResult {
            ok_variant: 0,
            err_variant: 1,
        };
    }

    CallingConv::SysV
}

/// Lower semantic S-IR (aggregates, enums, slices, logical fields) into layout-explicit
/// L-IR while registering every queried layout fact in `oracle` (F14).
pub fn lower_layout(
    func: &mut Function,
    summaries: &HashMap<String, FunctionSummary>,
) -> crate::summary::QueryDeps {
    lower_layout_with_cleanup(func, summaries, |_| {})
}

/// Lower semantic S-IR into layout-explicit L-IR and run an optional post-layout CFG cleanup
/// hook (e.g. `kfrc_cfg_opt::forward::cleanup_layout_cfg`) before final constant sinking.
pub fn lower_layout_with_cleanup(
    func: &mut Function,
    summaries: &HashMap<String, FunctionSummary>,
    cleanup_cfg: impl FnOnce(&mut Function),
) -> crate::summary::QueryDeps {
    let u64_ty = func.types.intern_shape(TypeShape::Int {
        width: kfrc_body::IntegerWidth::W64,
        signed: false,
    });
    let unit_ty = func.types.intern_shape(TypeShape::Unit);
    let u8_ty = func.types.intern_shape(TypeShape::Int {
        width: kfrc_body::IntegerWidth::W8,
        signed: false,
    });
    let raw_ptr_u8_ty = func.types.intern_shape(TypeShape::RawPointer {
        pointee: u8_ty,
        mutability: kfrc_body::Mutability::Mut,
    });
    // Move `func.types` out (O(1), zero clone) so `oracle` can borrow it while we mutate `func`.
    let types_snapshot = std::mem::take(&mut func.types);
    let oracle = TrackedQueryOracle::new(&types_snapshot, summaries);

    // Record return and parameter layout queries so F14 cache keys always cover them.
    let _ = oracle.size_align(func.return_ty);
    for &pty in &func.param_tys {
        let _ = oracle.size_align(pty);
    }

    // Walk every block and lower remaining un-folded semantic ops into scalar/word ops.
    for bi in 0..func.blocks.len() {
        let insts = std::mem::take(&mut func.blocks[bi].insts);
        let mut new_insts = Vec::with_capacity(insts.len());

        for v in insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::MakeVariant => {
                    let enum_ty = func.ty(v);
                    let enum_sa = oracle.size_align(enum_ty);
                    let variant = rec.aux;
                    let fields: Vec<u32> = func.extra_slice(rec.a, rec.b).to_vec();
                    let non_zst_fields: Vec<u32> = fields
                        .iter()
                        .copied()
                        .filter(|&fid| {
                            oracle
                                .size_align(func.ty(ValueId(fid)))
                                .is_none_or(|sa| sa.size > 0)
                        })
                        .collect();

                    // Single-variant enum (`TagEncoding::Single`, e.g. `ControlFlow<NeverShortCircuitResidual, __m128i>`,
                    // `Result<T, Infallible>`): NO discriminant tag exists in the physical representation!
                    // Prepending a synthetic tag word would corrupt 128-bit payloads and break ABI layout.
                    if let Some(el) = types_snapshot.enum_layout(enum_ty)
                        && matches!(el.encoding, TagEncoding::Single { .. })
                    {
                        if non_zst_fields.is_empty() {
                            let cid = func.add_const(ConstData::Scalar(0));
                            func.insts[v.index()] =
                                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
                            func.facts[v.index()] = ValueFact::Const(0);
                        } else if non_zst_fields.len() == 1 {
                            let payload = ValueId(non_zst_fields[0]);
                            let alias = func.value_ptr_alias(payload);
                            func.insts[v.index()] =
                                InstRec::new(Opcode::Copy, alias, 0, payload.0, 0);
                            func.facts[v.index()] = func.fact(payload);
                        } else {
                            for f in 0..fields.len() as u32 {
                                let _ = oracle.field_offset(enum_ty, Some(variant), f);
                            }
                            let (s, l) = func.push_extra(&fields);
                            func.insts[v.index()] =
                                InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, s, l);
                        }
                        new_insts.push(v);
                        continue;
                    }

                    // Single-word Niche enum (e.g. `Option<&T>`, `Option<NonNull<T>>`,
                    // `Option<NonZero*>`): untagged variant IS the payload word itself, and
                    // empty niche variant IS `niche_start` (0 for null-pointer niche)!
                    if enum_sa.is_some_and(|sa| sa.size <= 8)
                        && let Some(el) = types_snapshot.enum_layout(enum_ty)
                        && let TagEncoding::Niche {
                            untagged_variant, ..
                        } = &el.encoding
                    {
                        if variant == *untagged_variant && fields.len() == 1 {
                            let payload = ValueId(fields[0]);
                            let alias = func.value_ptr_alias(payload);
                            func.insts[v.index()] =
                                InstRec::new(Opcode::Copy, alias, 0, payload.0, 0);
                            func.facts[v.index()] = func.fact(payload);
                        } else if fields.is_empty()
                            && let Some(niche_bits) =
                                encode_niche_tag(&types_snapshot, enum_ty, variant)
                        {
                            let niche_val = niche_bits as u64;
                            let cid = func.add_const(ConstData::Scalar(niche_bits));
                            func.insts[v.index()] =
                                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
                            func.facts[v.index()] = ValueFact::Const(niche_val);
                        } else if let Some(&first) = fields.first() {
                            let payload = ValueId(first);
                            let alias = func.value_ptr_alias(payload);
                            func.insts[v.index()] =
                                InstRec::new(Opcode::Copy, alias, 0, payload.0, 0);
                            func.facts[v.index()] = func.fact(payload);
                        } else {
                            let tag_val = encode_variant_tag(&types_snapshot, enum_ty, variant);
                            let cid = func.add_const(ConstData::Scalar(u128::from(tag_val)));
                            func.insts[v.index()] =
                                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
                            func.facts[v.index()] = ValueFact::Const(tag_val);
                        }
                        new_insts.push(v);
                        continue;
                    }

                    let tag_val = encode_variant_tag(&types_snapshot, enum_ty, variant);

                    // Lower to packed scalar (tag, payload0) when <= 2 words (fast register form!).
                    let tag_cid = func.add_const(ConstData::Scalar(u128::from(tag_val)));
                    let tag_v = func.alloc_inst(
                        InstRec::new(Opcode::Const, AliasDomain::NONE, tag_cid.0, 0, 0),
                        u64_ty,
                        ValueFact::Const(tag_val),
                    );
                    new_insts.push(tag_v);

                    if fields.is_empty() {
                        func.insts[v.index()] =
                            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, tag_v.0, 0);
                        func.facts[v.index()] = ValueFact::Const(tag_val);
                    } else if fields.len() == 1 {
                        func.insts[v.index()] = InstRec::new(
                            Opcode::PackWords,
                            AliasDomain::NONE,
                            0,
                            tag_v.0,
                            fields[0],
                        );
                    } else {
                        // Keep multi-field packed aggregate after recording exact field offsets.
                        for f in 0..fields.len() as u32 {
                            let _ = oracle.field_offset(enum_ty, Some(variant), f);
                        }
                        let mut packed = Vec::with_capacity(fields.len() + 1);
                        packed.push(tag_v.0);
                        packed.extend_from_slice(&fields);
                        let (s, l) = func.push_extra(&packed);
                        func.insts[v.index()] =
                            InstRec::new(Opcode::MakeAggregate, AliasDomain::NONE, 0, s, l);
                    }
                    new_insts.push(v);
                }

                Opcode::Discriminant => {
                    let src = ValueId(rec.a);
                    let src_ty = func.ty(src);
                    let _ = oracle.size_align(src_ty);
                    // Extract tag word (word 0 of packed variant) and map niche if needed.
                    if let Some(el) = types_snapshot.enum_layout(src_ty) {
                        match &el.encoding {
                            TagEncoding::Single { discriminant, .. } => {
                                let dst_ty = func.ty(v);
                                let dval = normalize_disc_for_ty_in(&types_snapshot, dst_ty, *discriminant);
                                let cid = func.add_const(ConstData::Scalar(u128::from(dval)));
                                func.insts[v.index()] =
                                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
                                func.facts[v.index()] = ValueFact::Const(dval);
                            }
                            TagEncoding::Niche {
                                untagged_variant,
                                niche_variants,
                                niche_start,
                            } => {
                                let dst_ty = func.ty(v);
                                let tag_mask = niche_tag_mask(&types_snapshot, src_ty);
                                let tag_off = el.tag.map_or(0, |t| t.offset);
                                let (tag_word_idx, tag_bit_shift) =
                                    if let Some([f0, f1]) = types_snapshot.abi_pair(src_ty) {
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
                                            encode_binop(kfrc_body::BinaryOp::Shr),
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
                                            encode_binop(kfrc_body::BinaryOp::BitAnd),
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
                                    &types_snapshot,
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
                                func.insts[v.index()] =
                                    InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, disc_v.0, 0);
                                func.facts[v.index()] = func.fact(disc_v);
                            }
                            TagEncoding::Direct { .. } => {
                                let tag_off = el.tag.map_or(0, |t| t.offset);
                                let tag_mask = niche_tag_mask(&types_snapshot, src_ty);
                                let (tag_word_idx, tag_bit_shift) =
                                    if let Some([f0, f1]) = types_snapshot.abi_pair(src_ty) {
                                        if tag_off >= f1.offset {
                                            (1u32, (tag_off - f1.offset) * 8)
                                        } else {
                                            (0u32, (tag_off - f0.offset) * 8)
                                        }
                                    } else {
                                        ((tag_off / 8) as u32, (tag_off % 8) * 8)
                                    };
                                let tag_signed_ty = el.tag.and_then(|t| {
                                    crate::ir::scalar_int_info_in(&types_snapshot, t.ty)
                                        .filter(|&(bits, signed)| signed && bits < 64)
                                        .map(|_| t.ty)
                                });
                                if tag_bit_shift == 0
                                    && tag_mask == u64::MAX
                                    && tag_signed_ty.is_none()
                                {
                                    func.insts[v.index()] = InstRec::new(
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
                                                encode_binop(kfrc_body::BinaryOp::Shr),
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
                                        let mut crec = InstRec::new(
                                            Opcode::Cast,
                                            AliasDomain::NONE,
                                            crate::ir::encode_cast(kfrc_body::CastKind::IntToInt),
                                            w0.0,
                                            0,
                                        );
                                        crec.flags |= crate::ir::inst_flags::SIGNED;
                                        let sext =
                                            func.alloc_inst(crec, st_ty, ValueFact::Unknown);
                                        new_insts.push(sext);
                                        func.insts[v.index()] = InstRec::new(
                                            Opcode::Copy,
                                            AliasDomain::NONE,
                                            0,
                                            sext.0,
                                            0,
                                        );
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
                                        func.insts[v.index()] = InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(kfrc_body::BinaryOp::BitAnd),
                                            w0.0,
                                            mv.0,
                                        );
                                        func.facts[v.index()] = ValueFact::UnsignedRange {
                                            min: 0,
                                            max: tag_mask,
                                        };
                                    } else {
                                        func.insts[v.index()] = InstRec::new(
                                            Opcode::Copy,
                                            AliasDomain::NONE,
                                            0,
                                            w0.0,
                                            0,
                                        );
                                    }
                                }
                            }
                            _ => {
                                func.insts[v.index()] = InstRec::new(
                                    Opcode::ExtractWord,
                                    AliasDomain::NONE,
                                    0,
                                    src.0,
                                    0,
                                );
                            }
                        }
                    } else {
                        func.insts[v.index()] =
                            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, src.0, 0);
                    }
                    new_insts.push(v);
                }

                Opcode::VariantPayload => {
                    let src = ValueId(rec.a);
                    let src_ty = func.ty(src);
                    let dst_ty = func.ty(v);
                    let off = oracle.field_offset(src_ty, Some(rec.aux), rec.b);
                    let is_single = types_snapshot
                        .enum_layout(src_ty)
                        .is_some_and(|el| matches!(el.encoding, TagEncoding::Single { .. }));
                    let is_single_word_niche = oracle
                        .size_align(src_ty)
                        .is_some_and(|sa| sa.size <= 8)
                        && types_snapshot
                            .enum_layout(src_ty)
                            .is_some_and(|el| matches!(el.encoding, TagEncoding::Niche { .. }));
                    let dst_is_pair = oracle
                        .size_align(dst_ty)
                        .is_some_and(|sa| sa.size > 8 && sa.size <= 16);
                    let dst_is_vec = crate::ir::Function::vec_width_bits_in(&types_snapshot, dst_ty).is_some();
                    if is_single && (dst_is_pair || dst_is_vec) && off == 0 {
                        let alias = func.value_ptr_alias(src);
                        func.insts[v.index()] = InstRec::new(Opcode::Copy, alias, 0, src.0, 0);
                    } else {
                        // Single-variant and single-word Niche enums have no prepended tag word;
                        // tagged enums store tag in word 0 and payload field `b` in word `b + 1`.
                        let word_idx = if is_single || is_single_word_niche {
                            rec.b
                        } else {
                            rec.b + 1
                        };
                        func.insts[v.index()] =
                            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, word_idx, src.0, 0);
                    }
                    new_insts.push(v);
                }

                Opcode::MakeSlice => {
                    func.insts[v.index()] =
                        InstRec::new(Opcode::PackWords, rec.alias, 0, rec.a, rec.b);
                    new_insts.push(v);
                }

                Opcode::SlicePtr => {
                    func.insts[v.index()] =
                        InstRec::new(Opcode::ExtractWord, rec.alias, 0, rec.a, 0);
                    new_insts.push(v);
                }

                Opcode::SliceLen => {
                    func.insts[v.index()] =
                        InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, rec.a, 0);
                    new_insts.push(v);
                }

                Opcode::Field => {
                    let src = ValueId(rec.a);
                    let src_ty = func.ty(src);
                    let dst_ty = func.ty(v);
                    let off = oracle.field_offset(src_ty, None, rec.aux);
                    let dst_is_pair = oracle
                        .size_align(dst_ty)
                        .is_some_and(|sa| sa.size > 8 && sa.size <= 16);
                    let src_vec_bits =
                        crate::ir::Function::vec_width_bits_in(&types_snapshot, src_ty);
                    let dst_vec_bits =
                        crate::ir::Function::vec_width_bits_in(&types_snapshot, dst_ty);
                    if (dst_is_pair || dst_vec_bits.is_some())
                        && off == 0
                        && (src_vec_bits.is_none() || src_vec_bits == dst_vec_bits)
                    {
                        let alias = func.value_ptr_alias(src);
                        func.insts[v.index()] = InstRec::new(Opcode::Copy, alias, 0, rec.a, 0);
                    } else if let Some(bits) = src_vec_bits {
                        // Stage 2b: Sub-field extraction on a Bank-1 `TypeShape::Simd` (e.g.
                        // `u64x4.2`) must never become GPR `ExtractWord`. Spill to a typed local
                        // slot and load the lane at byte offset `off`.
                        let bytes = u32::from(bits / 8);
                        let lane_off = match types_snapshot.shape(src_ty) {
                            TypeShape::Simd { element, .. } => {
                                let elem_sz = oracle.size_align(*element).map_or(8, |sa| sa.size);
                                u64::from(rec.aux).saturating_mul(elem_sz)
                            }
                            _ => off,
                        };
                        let slot_idx = func.slots.len() as u32;
                        let slot_alias = AliasDomain::local(slot_idx);
                        let slot = func.add_slot(crate::ir::StackSlotDecl {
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
                        func.insts[v.index()] = InstRec::new(
                            Opcode::Load,
                            slot_alias,
                            lane_off as u32,
                            addr_v.0,
                            0,
                        );
                    } else {
                        func.insts[v.index()] =
                            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, rec.aux, rec.a, 0);
                    }
                    new_insts.push(v);
                }

                Opcode::Assume | Opcode::Escape => {
                    // Semantic proof / escape markers have already been consumed by S-IR
                    // lattice and alias passes; erase before machine codegen so predicate
                    // computations become dead and vanish in post-layout DCE!
                    func.insts[v.index()].mark_dead();
                }

                Opcode::Call => {
                    let _ = oracle.callee_summary(&func.callees[rec.aux as usize].symbol);
                    new_insts.push(v);
                }

                _ => new_insts.push(v),
            }
        }
        func.blocks[bi].insts = new_insts;
    }

    let deps = oracle.finish_deps();
    func.types = types_snapshot;
    func.stage = IrStage::Layout;
    // Fast O(N) post-layout Copy/ExtractWord propagation + reverse linear DCE
    // eliminates dead tag/predicate/constant computations introduced by lowering or Assume erasure!
    post_layout_cleanup(func, cleanup_cfg);
    deps
}

fn post_layout_cleanup(func: &mut Function, cleanup_cfg: impl FnOnce(&mut Function)) {
    // 1. Resolve transitive Copy / ExtractWord(PackWords) chains in one linear pass.
    let mut alias_map: Vec<ValueId> = (0..func.insts.len()).map(|i| ValueId(i as u32)).collect();
    let rpo = func.compute_rpo();
    for &bb in &rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Copy => {
                    let root = alias_map[rec.a as usize];
                    // L6 + Stage 2b: Never collapse cross-bank (`Float <-> Int` or `Vec* <-> Int`
                    // or mismatched vector width) copies.
                    let dst_ty = func.ty(v);
                    let src_ty = func.ty(root);
                    let dst_is_float = matches!(func.types.shape(dst_ty), TypeShape::Float { .. });
                    let src_is_float = matches!(func.types.shape(src_ty), TypeShape::Float { .. });
                    let dst_vec = func.vec_width_bits(dst_ty);
                    let src_vec = func.vec_width_bits(src_ty);
                    if dst_is_float == src_is_float && dst_vec == src_vec {
                        alias_map[v.index()] = root;
                    }
                }
                Opcode::ExtractWord => {
                    let src = alias_map[rec.a as usize];
                    let srec = func.inst(src);
                    if srec.op == Opcode::PackWords {
                        let dst_ty = func.ty(v);
                        let dst_vec = func.vec_width_bits(dst_ty);
                        let dst_is_pair = dst_vec.is_none()
                            && func
                                .types
                                .size_align(dst_ty)
                                .is_some_and(|sa| sa.size > 8 && sa.size <= 16);
                        let dst_is_float =
                            matches!(func.types.shape(dst_ty), TypeShape::Float { .. });
                        if rec.aux == 0 && dst_is_pair && func.vec_width_bits(func.ty(src)).is_none() {
                            alias_map[v.index()] = src;
                        } else if dst_vec.is_none() {
                            let chosen = if rec.aux == 0 {
                                alias_map[srec.a as usize]
                            } else {
                                alias_map[srec.b as usize]
                            };
                            let chosen_ty = func.ty(chosen);
                            let chosen_is_float =
                                matches!(func.types.shape(chosen_ty), TypeShape::Float { .. });
                            if dst_is_float == chosen_is_float
                                && func.vec_width_bits(chosen_ty).is_none()
                            {
                                alias_map[v.index()] = chosen;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // Rewrite operand references through `alias_map`.
    func.remap_all_operands(|v| {
        if v.index() < alias_map.len() {
            alias_map[v.index()]
        } else {
            v
        }
    });

    // 1.5. Unescaped Local-Slot Dead Store Elimination (DSE):
    //      After inlining `&self` methods (`Result::is_err`, `Option::is_some`, etc.),
    //      store->load forwarding leaves write-only unescaped local slots whose stores
    //      and stack frames can be deleted completely!
    eliminate_dead_local_slot_stores(func, &rpo);

    // Simplify remaining 2-way Switches whose `otherwise` is Unreachable (e.g. Option/Result
    // niche discriminants lowered to boolean `[0, 1]`) into 2-way `Branch` so `isel.rs` fuses
    // `Ne(w0, niche) + Branch` into a single `testq + jne` (5B vs 24B)!
    for bi in 0..func.blocks.len() {
        let new_term = match &func.blocks[bi].term {
            crate::ir::Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                let ob = &func.blocks[otherwise.block.index()];
                let oth_unreach = ob.insts.is_empty()
                    && matches!(ob.term, crate::ir::Terminator::Unreachable);
                if cases.len() == 2 && oth_unreach {
                    let (k0, t0) = cases[0];
                    let (k1, t1) = cases[1];
                    if (k0 == 0 && k1 == 1) || (k0 == 1 && k1 == 0) {
                        let (else_t, then_t) = if k0 == 0 { (t0, t1) } else { (t1, t0) };
                        Some(crate::ir::Terminator::Branch {
                            cond: *discriminant,
                            then_target: then_t,
                            else_target: else_t,
                        })
                    } else {
                        None
                    }
                } else if cases.len() == 1 && cases[0].0 == 0 {
                    Some(crate::ir::Terminator::Branch {
                        cond: *discriminant,
                        then_target: *otherwise,
                        else_target: cases[0].1,
                    })
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(t) = new_term {
            func.blocks[bi].term = t;
        }
    }

    // 2. Single reverse RPO sweep DCE using the 1-byte saturating use count!
    func.recompute_uses();
    for &bb in rpo.iter().rev() {
        let insts = std::mem::take(&mut func.blocks[bb.index()].insts);
        let mut kept = Vec::with_capacity(insts.len());
        for &v in insts.iter().rev() {
            let rec = func.inst(v);
            if !rec.is_pinned()
                && rec.uses == 0
                && rec.op != Opcode::Param
                && rec.op != Opcode::BlockParam
            {
                func.insts[v.index()].mark_dead();
                let mut ops = Vec::new();
                func.for_each_operand(v, |op| ops.push(op));
                for op in ops {
                    if op.is_valid() && op.index() < func.insts.len() {
                        func.insts[op.index()].dec_use();
                    }
                }
            } else {
                kept.push(v);
            }
        }
        kept.reverse();
        func.blocks[bb.index()].insts = kept;
    }
    // Re-run dead local-slot DSE after reverse DCE in case a slot's only Load was just deleted!
    eliminate_dead_local_slot_stores(func, &rpo);
    // Run lightweight L-IR CFG cleanup (jump-threading, diamond Select, dead BlockParam drop,
    // linear block coalescing) without introducing extra BlockParams or spills!
    cleanup_cfg(func);
    let rpo_final = func.compute_rpo();
    // Sink single-use 0-operand `Const`/`SymbolAddr` (e.g. `&'static Location` for cold panic
    // blocks) out of hot blocks into their sole consumer block so they never occupy registers
    // or spill on the hot path!
    sink_single_use_constants(func, &rpo_final);
    func.recompute_uses();
}

fn sink_single_use_constants(func: &mut Function, rpo: &[crate::ir::BlockId]) {
    let n = func.insts.len();
    if n == 0 || func.blocks.len() < 2 {
        return;
    }
    let mut def_bb: Vec<Option<usize>> = vec![None; n];
    let mut use_count: Vec<u32> = vec![0; n];
    let mut use_bb: Vec<usize> = vec![usize::MAX; n];

    for &bb in rpo {
        let bi = bb.index();
        for &v in &func.blocks[bi].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            if matches!(rec.op, Opcode::Const | Opcode::SymbolAddr) {
                def_bb[v.index()] = Some(bi);
            }
            func.for_each_operand(v, |op| {
                if op.is_valid() && op.index() < n {
                    use_count[op.index()] = use_count[op.index()].saturating_add(1);
                    use_bb[op.index()] = bi;
                }
            });
        }
        let mut mark = |op: ValueId| {
            if op.is_valid() && op.index() < n {
                use_count[op.index()] = use_count[op.index()].saturating_add(1);
                use_bb[op.index()] = bi;
            }
        };
        match &func.blocks[bi].term {
            crate::ir::Terminator::Goto(t) => {
                for &a in func.edge_arg_slice(t.args) {
                    mark(a);
                }
            }
            crate::ir::Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => {
                mark(*cond);
                for &a in func.edge_arg_slice(then_target.args) {
                    mark(a);
                }
                for &a in func.edge_arg_slice(else_target.args) {
                    mark(a);
                }
            }
            crate::ir::Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                mark(*discriminant);
                for &(_, t) in cases {
                    for &a in func.edge_arg_slice(t.args) {
                        mark(a);
                    }
                }
                for &a in func.edge_arg_slice(otherwise.args) {
                    mark(a);
                }
            }
            crate::ir::Terminator::Return(Some(rv)) => mark(*rv),
            _ => {}
        }
    }

    let block_meta: Vec<(u16, bool)> = func
        .blocks
        .iter()
        .map(|b| (b.loop_depth, b.is_cold))
        .collect();
    let mut to_prepend: Vec<Vec<ValueId>> = vec![Vec::new(); func.blocks.len()];
    let mut moved_any = false;
    for &bb in rpo {
        let bi = bb.index();
        let (def_depth, def_cold) = block_meta[bi];
        func.blocks[bi].insts.retain(|&v| {
            if def_bb[v.index()] == Some(bi) && use_count[v.index()] == 1 {
                let target_bi = use_bb[v.index()];
                if target_bi != bi
                    && target_bi < block_meta.len()
                    && (block_meta[target_bi].0 <= def_depth
                        || (block_meta[target_bi].1 && !def_cold))
                {
                    to_prepend[target_bi].push(v);
                    moved_any = true;
                    return false;
                }
            }
            true
        });
    }
    if moved_any {
        for (bi, mut prefix) in to_prepend.into_iter().enumerate() {
            if !prefix.is_empty() {
                let old = std::mem::take(&mut func.blocks[bi].insts);
                prefix.extend(old);
                func.blocks[bi].insts = prefix;
            }
        }
    }
}

/// Delete stores to unescaped `Local` stack slots that are never read or passed anywhere.
/// Also zeroes unused slot sizes so `isel.rs` omits unnecessary stack frame allocation!
fn eliminate_dead_local_slot_stores(func: &mut Function, rpo: &[crate::ir::BlockId]) {
    if func.slots.is_empty() {
        return;
    }
    let n_slots = func.slots.len();
    let mut slot_read_or_escaped = vec![false; n_slots];
    for (si, slot) in func.slots.iter().enumerate() {
        if slot.is_indirect_ret {
            slot_read_or_escaped[si] = true;
        }
    }

    // Track which ValueIds directly point to a known `SlotId`.
    let mut val_slot: Vec<Option<usize>> = vec![None; func.insts.len()];
    for &bb in rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => {
                    val_slot[v.index()] = Some(rec.aux as usize);
                }
                Opcode::FieldAddr | Opcode::IndexAddr | Opcode::Copy => {
                    val_slot[v.index()] = val_slot[rec.a as usize];
                }
                _ => {}
            }
        }
    }

    // Any instruction other than `Store(slot_ptr, val)` (where `val` is NOT a slot ptr)
    // or `SlotAddr`/`FieldAddr`/`IndexAddr` marks the referenced slot as read/escaped.
    for &bb in rpo {
        let block = &func.blocks[bb.index()];
        if let crate::ir::Terminator::Return(Some(rv)) = block.term
            && let Some(si) = val_slot[rv.index()]
        {
            slot_read_or_escaped[si] = true;
        }
        block.term.for_each_target(|t| {
            for &arg in func.edge_arg_slice(t.args) {
                if let Some(si) = val_slot[arg.index()] {
                    slot_read_or_escaped[si] = true;
                }
            }
        });
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr | Opcode::FieldAddr | Opcode::IndexAddr | Opcode::Copy => {}
                Opcode::Store => {
                    // Storing the *address* of a slot into memory escapes it!
                    if let Some(si) = val_slot[rec.b as usize] {
                        slot_read_or_escaped[si] = true;
                    }
                }
                _ => {
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < val_slot.len()
                            && let Some(si) = val_slot[op.index()]
                        {
                            slot_read_or_escaped[si] = true;
                        }
                    });
                }
            }
        }
    }

    // Mark every Store targeting an unread, unescaped local slot dead!
    for &bb in rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if !rec.is_dead()
                && rec.op == Opcode::Store
                && let Some(si) = val_slot[rec.a as usize]
                && !slot_read_or_escaped[si]
            {
                func.insts[v.index()].mark_dead();
            }
        }
    }
    for (si, &alive) in slot_read_or_escaped.iter().enumerate() {
        if !alive {
            func.slots[si].size = 0;
        }
    }
}

/// Byte-width bitmask for an enum's niche tag field (falling back to enum size if tag is absent).
pub fn niche_tag_mask(types: &kfrc_body::RecordedTypes, enum_ty: TyId) -> u64 {
    let bytes = types
        
        .enum_layout(enum_ty)
        .and_then(|el| el.tag.as_ref())
        .and_then(|t| types.size_align(t.ty))
        .or_else(|| types.size_align(enum_ty))
        .map_or(8, |sa| sa.size);
    if bytes == 0 || bytes >= 8 {
        u64::MAX
    } else {
        (1u64 << (bytes * 8)) - 1
    }
}

/// Encode the physical tag bits for a niche variant `variant` of `enum_ty`.
pub fn encode_niche_tag(
    types: &kfrc_body::RecordedTypes,
    enum_ty: TyId,
    variant: u32,
) -> Option<u128> {
    let el = types.enum_layout(enum_ty)?;
    if let TagEncoding::Niche {
        niche_variants,
        niche_start,
        ..
    } = &el.encoding
        && niche_variants.contains(&variant)
    {
        let mask = u128::from(niche_tag_mask(types, enum_ty));
        let off = u128::from(variant - *niche_variants.start());
        return Some(niche_start.wrapping_add(off) & mask);
    }
    None
}

/// Single-source-of-truth decoder mapping raw physical tag bits of a `TagEncoding::Niche`
/// enum (supporting 2-variant AND multi-variant `niche_variants` ranges) to `(variant, discriminant)`.
pub fn decode_niche_variant(
    types: &kfrc_body::RecordedTypes,
    enum_ty: TyId,
    tag_bits: u128,
) -> Option<(u32, u64)> {
    let el = types.enum_layout(enum_ty)?;
    let TagEncoding::Niche {
        untagged_variant,
        niche_variants,
        niche_start,
    } = &el.encoding
    else {
        return None;
    };
    let mask = u128::from(niche_tag_mask(types, enum_ty));
    let rel = (tag_bits & mask).wrapping_sub(*niche_start & mask) & mask;
    let span = u128::from(*niche_variants.end() - *niche_variants.start());
    let variant = if rel <= span {
        *niche_variants.start() + rel as u32
    } else {
        *untagged_variant
    };
    let disc = types
        .semantic()
        .discriminant(enum_ty, variant)
        .map_or(u64::from(variant), |d| d as u64);
    Some((variant, disc))
}

/// Normalize a raw discriminant constant to the canonical signed/unsigned representation of `dst_ty`.
pub fn normalize_disc_for_ty_in(
    types: &kfrc_body::RecordedTypes,
    dst_ty: TyId,
    disc: u128,
) -> u64 {
    match crate::ir::scalar_int_info_in(types, dst_ty) {
        Some((bits, signed)) if bits < 64 => crate::eval::mask_or_sext(disc as u64, bits, signed),
        _ => disc as u64,
    }
}

/// Normalize a raw discriminant constant to the canonical signed/unsigned representation of `dst_ty`.
pub fn normalize_disc_for_ty(func: &Function, dst_ty: TyId, disc: u128) -> u64 {
    normalize_disc_for_ty_in(&func.types, dst_ty, disc)
}

/// Single-source-of-truth IR emitter decoding an already-extracted, already-masked unsigned tag
/// value `tag_val` (type `tag_ty`) of a `TagEncoding::Niche` enum into its logical discriminant
/// of type `dst_ty`. Appends all emitted `ValueId`s to `out` and returns the result `ValueId`.
#[allow(clippy::too_many_arguments)]
pub fn emit_niche_discriminant(
    func: &mut Function,
    types: &kfrc_body::RecordedTypes,
    enum_ty: TyId,
    dst_ty: TyId,
    tag_val: ValueId,
    tag_ty: TyId,
    cmp_ty: TyId,
    tag_mask: u64,
    untagged_variant: u32,
    niche_variants: &std::ops::RangeInclusive<u32>,
    niche_start: u128,
    out: &mut Vec<ValueId>,
) -> ValueId {
    let start_v = *niche_variants.start();
    let end_v = *niche_variants.end();
    let untagged_disc = normalize_disc_for_ty_in(
        types,
        dst_ty,
        types
            .semantic()
            .discriminant(enum_ty, untagged_variant)
            .unwrap_or(u128::from(untagged_variant)),
    );
    let niche_start_masked = (niche_start as u64) & tag_mask;
    let niche_c = func.add_const(ConstData::Scalar(u128::from(niche_start_masked)));
    let niche_v = func.alloc_inst(
        InstRec::new(Opcode::Const, AliasDomain::NONE, niche_c.0, 0, 0),
        tag_ty,
        ValueFact::Const(niche_start_masked),
    );
    out.push(niche_v);

    if start_v == end_v {
        let niche_disc = normalize_disc_for_ty_in(
            types,
            dst_ty,
            types
                .semantic()
                .discriminant(enum_ty, start_v)
                .unwrap_or(u128::from(start_v)),
        );
        if (niche_disc == 1 && untagged_disc == 0) || (niche_disc == 0 && untagged_disc == 1) {
            let cmp_op = if niche_disc == 1 {
                kfrc_body::BinaryOp::Eq
            } else {
                kfrc_body::BinaryOp::Ne
            };
            let cmp = func.alloc_inst(
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(cmp_op),
                    tag_val.0,
                    niche_v.0,
                ),
                dst_ty,
                ValueFact::UnsignedRange { min: 0, max: 1 },
            );
            out.push(cmp);
            return cmp;
        }
        let eq_v = func.alloc_inst(
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(kfrc_body::BinaryOp::Eq),
                tag_val.0,
                niche_v.0,
            ),
            cmp_ty,
            ValueFact::UnsignedRange { min: 0, max: 1 },
        );
        out.push(eq_v);
        let tc = func.add_const(ConstData::Scalar(u128::from(niche_disc)));
        let tv = func.alloc_inst(
            InstRec::new(Opcode::Const, AliasDomain::NONE, tc.0, 0, 0),
            dst_ty,
            ValueFact::Const(niche_disc),
        );
        out.push(tv);
        let fc = func.add_const(ConstData::Scalar(u128::from(untagged_disc)));
        let fv = func.alloc_inst(
            InstRec::new(Opcode::Const, AliasDomain::NONE, fc.0, 0, 0),
            dst_ty,
            ValueFact::Const(untagged_disc),
        );
        out.push(fv);
        let sel = func.alloc_inst(
            InstRec::new(Opcode::Select, AliasDomain::NONE, eq_v.0, tv.0, fv.0),
            dst_ty,
            ValueFact::Unknown,
        );
        out.push(sel);
        return sel;
    }

    // Multi-variant niche enum (`start_v < end_v`): `rel = (tag_val - niche_start_masked) & tag_mask`.
    let diff = func.alloc_inst(
        InstRec::new(
            Opcode::BinOp,
            AliasDomain::NONE,
            encode_binop(kfrc_body::BinaryOp::Sub),
            tag_val.0,
            niche_v.0,
        ),
        tag_ty,
        ValueFact::Unknown,
    );
    out.push(diff);
    let rel = if tag_mask != u64::MAX {
        let mc = func.add_const(ConstData::Scalar(u128::from(tag_mask)));
        let mv = func.alloc_inst(
            InstRec::new(Opcode::Const, AliasDomain::NONE, mc.0, 0, 0),
            tag_ty,
            ValueFact::Const(tag_mask),
        );
        out.push(mv);
        let masked = func.alloc_inst(
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(kfrc_body::BinaryOp::BitAnd),
                diff.0,
                mv.0,
            ),
            tag_ty,
            ValueFact::UnsignedRange {
                min: 0,
                max: tag_mask,
            },
        );
        out.push(masked);
        masked
    } else {
        diff
    };

    let span = u64::from(end_v - start_v);
    let sequential_discs = (start_v..=end_v).all(|var| {
        let d = normalize_disc_for_ty_in(
            types,
            dst_ty,
            types
                .semantic()
                .discriminant(enum_ty, var)
                .unwrap_or(u128::from(var)),
        );
        d == u64::from(var)
    });
    if sequential_discs {
        let sc = func.add_const(ConstData::Scalar(u128::from(span)));
        let sv = func.alloc_inst(
            InstRec::new(Opcode::Const, AliasDomain::NONE, sc.0, 0, 0),
            tag_ty,
            ValueFact::Const(span),
        );
        out.push(sv);
        let in_niche = func.alloc_inst(
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(kfrc_body::BinaryOp::Le),
                rel.0,
                sv.0,
            ),
            cmp_ty,
            ValueFact::UnsignedRange { min: 0, max: 1 },
        );
        out.push(in_niche);
        let rel_dst = if tag_ty == dst_ty {
            rel
        } else {
            let casted = func.alloc_inst(
                InstRec::new(
                    Opcode::Cast,
                    AliasDomain::NONE,
                    crate::ir::encode_cast(kfrc_body::CastKind::IntToInt),
                    rel.0,
                    0,
                ),
                dst_ty,
                ValueFact::Unknown,
            );
            out.push(casted);
            casted
        };
        let niche_disc_v = if start_v == 0 {
            rel_dst
        } else {
            let bc = func.add_const(ConstData::Scalar(u128::from(start_v)));
            let bv = func.alloc_inst(
                InstRec::new(Opcode::Const, AliasDomain::NONE, bc.0, 0, 0),
                dst_ty,
                ValueFact::Const(u64::from(start_v)),
            );
            out.push(bv);
            let added = func.alloc_inst(
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(kfrc_body::BinaryOp::Add),
                    rel_dst.0,
                    bv.0,
                ),
                dst_ty,
                ValueFact::Unknown,
            );
            out.push(added);
            added
        };
        let uc = func.add_const(ConstData::Scalar(u128::from(untagged_disc)));
        let uv = func.alloc_inst(
            InstRec::new(Opcode::Const, AliasDomain::NONE, uc.0, 0, 0),
            dst_ty,
            ValueFact::Const(untagged_disc),
        );
        out.push(uv);
        let sel = func.alloc_inst(
            InstRec::new(
                Opcode::Select,
                AliasDomain::NONE,
                in_niche.0,
                niche_disc_v.0,
                uv.0,
            ),
            dst_ty,
            ValueFact::Unknown,
        );
        out.push(sel);
        return sel;
    }

    let uc = func.add_const(ConstData::Scalar(u128::from(untagged_disc)));
    let mut acc = func.alloc_inst(
        InstRec::new(Opcode::Const, AliasDomain::NONE, uc.0, 0, 0),
        dst_ty,
        ValueFact::Const(untagged_disc),
    );
    out.push(acc);
    for var in start_v..=end_v {
        let off = u64::from(var - start_v);
        let oc = func.add_const(ConstData::Scalar(u128::from(off)));
        let ov = func.alloc_inst(
            InstRec::new(Opcode::Const, AliasDomain::NONE, oc.0, 0, 0),
            tag_ty,
            ValueFact::Const(off),
        );
        out.push(ov);
        let eq = func.alloc_inst(
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(kfrc_body::BinaryOp::Eq),
                rel.0,
                ov.0,
            ),
            cmp_ty,
            ValueFact::UnsignedRange { min: 0, max: 1 },
        );
        out.push(eq);
        let d = normalize_disc_for_ty_in(
            types,
            dst_ty,
            types
                .semantic()
                .discriminant(enum_ty, var)
                .unwrap_or(u128::from(var)),
        );
        let dc = func.add_const(ConstData::Scalar(u128::from(d)));
        let dv = func.alloc_inst(
            InstRec::new(Opcode::Const, AliasDomain::NONE, dc.0, 0, 0),
            dst_ty,
            ValueFact::Const(d),
        );
        out.push(dv);
        acc = func.alloc_inst(
            InstRec::new(Opcode::Select, AliasDomain::NONE, eq.0, dv.0, acc.0),
            dst_ty,
            ValueFact::Unknown,
        );
        out.push(acc);
    }
    acc
}

fn encode_variant_tag(types: &kfrc_body::RecordedTypes, enum_ty: TyId, variant: u32) -> u64 {
    if let Some(el) = types.enum_layout(enum_ty) {
        match &el.encoding {
            TagEncoding::Direct { discriminants } => {
                if let Some(&d) = discriminants.get(variant as usize) {
                    return d as u64;
                }
            }
            TagEncoding::Single { discriminant, .. } => return *discriminant as u64,
            TagEncoding::Niche {
                untagged_variant,
                niche_start,
                ..
            } => {
                if let Some(bits) = encode_niche_tag(types, enum_ty, variant) {
                    return bits as u64;
                }
                return if variant == *untagged_variant {
                    niche_start.wrapping_add(1) as u64
                } else {
                    *niche_start as u64
                };
            }
            TagEncoding::Empty => return 0,
        }
    }
    types
        .semantic()
        .discriminant(enum_ty, variant)
        .unwrap_or(u128::from(variant)) as u64
}
