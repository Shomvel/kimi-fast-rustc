//! Calling convention selection and shared enum/niche tag helpers.
//!
//! Full S-IR → L-IR layout lowering lives in `kfrc_cfg_opt::lowering::abi_lower`.
//! SysV register tables (`SYSV_ARG_REGS` / `SYSV_RET_REGS`) live in `kfrc_cfg_x64`.

use kfrc_body::{PassMode, TagEncoding, TyId, TypeOracle};

use crate::alias::AliasDomain;
use crate::ir::{CallingConv, ConstData, Function, InstRec, Opcode, ValueFact, ValueId, encode_binop};
use crate::summary::TrackedQueryOracle;

/// Select the optimal calling convention for `func` directly from `&RecordedTypes`
/// with zero `TrackedQueryOracle` / `RefCell<QueryDeps>` overhead (Stage 3 main path).
pub fn select_calling_conv_direct(
    func: &Function,
    is_internal: bool,
    is_address_taken: bool,
) -> CallingConv {
    if !is_internal || is_address_taken || func.abi.c_variadic {
        return CallingConv::SysV;
    }

    // Backend v3 M1 (Pillar 2 / S10): preserve frontend-requested internal conventions
    // strictly when their soundness gates hold.
    match func.calling_conv {
        CallingConv::ColdPreserveMost => {
            let ret_uses_rdx = matches!(func.abi.ret, PassMode::Pair | PassMode::ScalarPair(_))
                || matches!(func.abi.ret, PassMode::Cast(c) if c.lanes[1].is_some())
                || (matches!(func.abi.ret, PassMode::Direct)
                    && func
                        .types
                        .size_align(func.return_ty)
                        .is_some_and(|sa| sa.size > 8));
            if func.is_nounwind && !ret_uses_rdx {
                return CallingConv::ColdPreserveMost;
            }
            return CallingConv::SysV;
        }
        CallingConv::WideMultiRegReturn { gprs, xmms } => {
            if (3..=6).contains(&gprs)
                && xmms == 0
                && func.abi.ret == PassMode::Indirect
                && !func.param_values.is_empty()
                && func
                    .types
                    .size_align(func.return_ty)
                    .is_some_and(|sa| sa.size == u64::from(gprs) * 8)
            {
                return CallingConv::WideMultiRegReturn { gprs, xmms };
            }
            return CallingConv::SysV;
        }
        CallingConv::SysV | CallingConv::DualChannelResult { .. } => {}
    }

    let ret_ty = func.return_ty;
    let sem = func.types.semantic();

    if func.abi.ret == PassMode::Pair
        && sem.is_enum(ret_ty)
        && sem.variant_count(ret_ty) == Some(2)
        && let Some(sa) = func.types.size_align(ret_ty)
        && sa.size <= 16
    {
        return CallingConv::DualChannelResult {
            ok_variant: 0,
            err_variant: 1,
        };
    }

    CallingConv::SysV
}

/// Select the optimal calling convention while recording layout queries into `oracle`
/// (used only by single-function `CodeCache` callers).
pub fn select_calling_conv(
    func: &Function,
    is_internal: bool,
    is_address_taken: bool,
    oracle: &TrackedQueryOracle<'_>,
) -> CallingConv {
    if !is_internal || is_address_taken || func.abi.c_variadic {
        return CallingConv::SysV;
    }

    match func.calling_conv {
        CallingConv::ColdPreserveMost => {
            let ret_uses_rdx = matches!(func.abi.ret, PassMode::Pair | PassMode::ScalarPair(_))
                || matches!(func.abi.ret, PassMode::Cast(c) if c.lanes[1].is_some())
                || (matches!(func.abi.ret, PassMode::Direct)
                    && oracle
                        .size_align(func.return_ty)
                        .is_some_and(|sa| sa.size > 8));
            if func.is_nounwind && !ret_uses_rdx {
                return CallingConv::ColdPreserveMost;
            }
            return CallingConv::SysV;
        }
        CallingConv::WideMultiRegReturn { gprs, xmms } => {
            if (3..=6).contains(&gprs)
                && xmms == 0
                && func.abi.ret == PassMode::Indirect
                && !func.param_values.is_empty()
                && oracle
                    .size_align(func.return_ty)
                    .is_some_and(|sa| sa.size == u64::from(gprs) * 8)
            {
                return CallingConv::WideMultiRegReturn { gprs, xmms };
            }
            return CallingConv::SysV;
        }
        CallingConv::SysV | CallingConv::DualChannelResult { .. } => {}
    }

    let ret_ty = func.return_ty;
    let sem = func.types.semantic();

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

/// Look up the exact recorded byte offset of `field` in `ty` (or `variant` of an enum).
/// Returns `None` if `ty` has no recorded `AggregateLayout` entry for that field.
pub fn field_byte_offset_in(
    types: &kfrc_body::RecordedTypes,
    ty: TyId,
    variant: Option<u32>,
    field: u32,
) -> Option<u64> {
    let agg = types.aggregate(ty)?;
    if let Some(v) = variant {
        agg.variants
            .get(v as usize)?
            .get(field as usize)
            .map(|fl| fl.offset)
    } else {
        agg.fields.get(field as usize).map(|fl| fl.offset)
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

/// Encode the physical tag value for a variant of `enum_ty`.
pub fn encode_variant_tag(types: &kfrc_body::RecordedTypes, enum_ty: TyId, variant: u32) -> u64 {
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
