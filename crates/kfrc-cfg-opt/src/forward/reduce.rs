use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ThreeWayCmpRep {
    Signed8,
    Unsigned8,
    SignedWide(u8),
}

pub(super) fn three_way_is_neg1(c: u64, rep: ThreeWayCmpRep, cmp_bits: u8) -> bool {
    match rep {
        ThreeWayCmpRep::Unsigned8 => c == 0xff,
        ThreeWayCmpRep::Signed8 => {
            c == 0xff
                || (cmp_bits == 8 && c == u64::MAX)
                || (cmp_bits < 64 && c == ((1u64 << cmp_bits) - 1))
        }
        ThreeWayCmpRep::SignedWide(w) => {
            let eff = w.min(cmp_bits);
            if eff < 64 {
                c == ((1u64 << eff) - 1)
            } else {
                c == u64::MAX
            }
        }
    }
}

#[derive(Clone, Copy)]
enum ThreeWayStep {
    MaskU8,
    Cast(u8, bool),
}

#[derive(Clone, Copy)]
pub(super) enum ThreeWayArm {
    Cmp {
        a: ValueId,
        b: ValueId,
        signed: bool,
        rep: ThreeWayCmpRep,
    },
    Const {
        ord: i8,
        rep: ThreeWayCmpRep,
    },
}

fn byte_signedness(out: &Function, ty: TyId) -> Option<bool> {
    if let Some((8, signed)) = out.scalar_int_info(ty) {
        return Some(signed);
    }
    if kfrc_cfg_ir::summary::mem_access_bytes(out, ty) == 1
        && let Some(tag) = out.types.enum_layout(ty).and_then(|e| e.tag)
        && let Some((8, signed)) = out.scalar_int_info(tag.ty)
    {
        return Some(signed);
    }
    None
}

fn unwrap_three_way_wrappers(
    out: &Function,
    mut v: ValueId,
) -> Option<(ValueId, [Option<ThreeWayStep>; 6], usize)> {
    let mut steps: [Option<ThreeWayStep>; 6] = [None; 6];
    let mut n_steps = 0usize;
    for _ in 0..6 {
        let r = out.inst(v);
        match r.op {
            Opcode::Copy => v = ValueId(r.a),
            Opcode::Cast if decode_cast(r.aux) == CastKind::IntToInt => {
                let (dst_bits, dst_signed) = out.scalar_int_info(out.ty(v))?;
                if dst_bits < 8 || n_steps >= steps.len() {
                    return None;
                }
                steps[n_steps] = Some(ThreeWayStep::Cast(dst_bits, dst_signed));
                n_steps += 1;
                v = ValueId(r.a);
            }
            Opcode::Cast if decode_cast(r.aux) == CastKind::Transmute => {
                let src = ValueId(r.a);
                if n_steps >= steps.len()
                    || kfrc_cfg_ir::summary::mem_access_bytes(out, out.ty(v)) != 1
                    || kfrc_cfg_ir::summary::mem_access_bytes(out, out.ty(src)) != 1
                {
                    return None;
                }
                let dst_signed = byte_signedness(out, out.ty(v))?;
                steps[n_steps] = Some(ThreeWayStep::Cast(8, dst_signed));
                n_steps += 1;
                v = src;
            }
            Opcode::VariantPayload => {
                let src = ValueId(r.a);
                let src_ty = out.ty(src);
                if n_steps >= steps.len()
                    || kfrc_cfg_ir::summary::mem_access_bytes(out, out.ty(v)) != 1
                    || kfrc_cfg_ir::summary::mem_access_bytes(out, src_ty) != 1
                {
                    return None;
                }
                let el = out.types.enum_layout(src_ty)?;
                let kfrc_body::TagEncoding::Niche {
                    untagged_variant, ..
                } = el.encoding
                else {
                    return None;
                };
                if r.aux != untagged_variant {
                    return None;
                }
                let dst_signed = byte_signedness(out, out.ty(v))?;
                steps[n_steps] = Some(ThreeWayStep::Cast(8, dst_signed));
                n_steps += 1;
                v = src;
            }
            Opcode::BinOp if decode_binop(r.aux) == BinaryOp::BitAnd => {
                if n_steps >= steps.len() {
                    return None;
                }
                if const_scalar_of(out, ValueId(r.b)) == Some(0xff) {
                    steps[n_steps] = Some(ThreeWayStep::MaskU8);
                    n_steps += 1;
                    v = ValueId(r.a);
                } else if const_scalar_of(out, ValueId(r.a)) == Some(0xff) {
                    steps[n_steps] = Some(ThreeWayStep::MaskU8);
                    n_steps += 1;
                    v = ValueId(r.b);
                } else {
                    return Some((v, steps, n_steps));
                }
            }
            _ => return Some((v, steps, n_steps)),
        }
    }
    Some((v, steps, n_steps))
}

fn apply_three_way_steps(
    mut rep: ThreeWayCmpRep,
    steps: &[Option<ThreeWayStep>],
) -> Option<ThreeWayCmpRep> {
    for step in steps.iter().rev() {
        match step.as_ref().unwrap() {
            ThreeWayStep::MaskU8 => rep = ThreeWayCmpRep::Unsigned8,
            ThreeWayStep::Cast(dst_bits, dst_signed) => {
                if *dst_bits == 8 {
                    rep = if *dst_signed {
                        ThreeWayCmpRep::Signed8
                    } else {
                        ThreeWayCmpRep::Unsigned8
                    };
                } else {
                    rep = match rep {
                        ThreeWayCmpRep::Signed8 => ThreeWayCmpRep::SignedWide(*dst_bits),
                        ThreeWayCmpRep::Unsigned8 => ThreeWayCmpRep::Unsigned8,
                        ThreeWayCmpRep::SignedWide(old_bits) => {
                            if *dst_bits <= old_bits || *dst_signed {
                                ThreeWayCmpRep::SignedWide(*dst_bits)
                            } else {
                                return None;
                            }
                        }
                    };
                }
            }
        }
    }
    Some(rep)
}

/// Unwrap transparent `Copy`, `Cast(IntToInt)`, 1-byte `Cast(Transmute)`, `BitAnd(_, 0xff)`,
/// and 1-byte niche `VariantPayload` wrappers around `BinaryOp::Cmp(a, b)` (which yields `Ordering`
/// bytes `{0xff (-1), 0x00 (0), 0x01 (+1)}`).
pub(super) fn unwrap_three_way_cmp(
    out: &Function,
    v: ValueId,
) -> Option<(ValueId, ValueId, bool, ThreeWayCmpRep)> {
    let (root_v, steps, n_steps) = unwrap_three_way_wrappers(out, v)?;
    let r = out.inst(root_v);
    if r.op != Opcode::BinOp || decode_binop(r.aux) != BinaryOp::Cmp {
        return None;
    }
    let rep = apply_three_way_steps(ThreeWayCmpRep::Signed8, &steps[..n_steps])?;
    Some((ValueId(r.a), ValueId(r.b), r.is_signed(), rep))
}

/// Unwrap transparent wrappers around `Select(cond, arm_t, arm_e)` where each arm is a three-way
/// `BinaryOp::Cmp` or an `Ordering` constant (`{-1, 0, 1}`), with at least one arm being a `Cmp`.
pub(super) fn unwrap_select_three_way_cmp(
    out: &Function,
    v: ValueId,
) -> Option<(ValueId, ThreeWayArm, ThreeWayArm)> {
    if kfrc_cfg_ir::PassEnv::get().is_disabled("phi_three_way_cmp") {
        return None;
    }
    let (root_v, steps, n_steps) = unwrap_three_way_wrappers(out, v)?;
    let r = out.inst(root_v);
    if r.op != Opcode::Select {
        return None;
    }
    let sel_ty = out.ty(root_v);
    let parse_arm = |arm: ValueId| -> Option<ThreeWayArm> {
        if let Some((a, b, signed, arm_rep)) = unwrap_three_way_cmp(out, arm) {
            let rep = apply_three_way_steps(arm_rep, &steps[..n_steps])?;
            return Some(ThreeWayArm::Cmp { a, b, signed, rep });
        }
        let c = const_scalar_of(out, arm)?;
        if kfrc_cfg_ir::summary::mem_access_bytes(out, sel_ty) == 1 {
            let sel_signed = byte_signedness(out, sel_ty)?;
            let ord = if c == 0 {
                0
            } else if c == 1 {
                1
            } else if c == 0xff || (sel_signed && c == u64::MAX) {
                -1
            } else {
                return None;
            };
            let base_rep = if sel_signed {
                ThreeWayCmpRep::Signed8
            } else {
                ThreeWayCmpRep::Unsigned8
            };
            let rep = apply_three_way_steps(base_rep, &steps[..n_steps])?;
            return Some(ThreeWayArm::Const { ord, rep });
        }
        if let Some((bits, true)) = out.scalar_int_info(sel_ty)
            && bits > 8
        {
            let base_rep = ThreeWayCmpRep::SignedWide(bits);
            let ord = if c == 0 {
                0
            } else if c == 1 {
                1
            } else if three_way_is_neg1(c, base_rep, bits) {
                -1
            } else {
                return None;
            };
            let rep = apply_three_way_steps(base_rep, &steps[..n_steps])?;
            return Some(ThreeWayArm::Const { ord, rep });
        }
        None
    };
    let arm_t = parse_arm(ValueId(r.a))?;
    let arm_e = parse_arm(ValueId(r.b))?;
    if !matches!(arm_t, ThreeWayArm::Cmp { .. }) && !matches!(arm_e, ThreeWayArm::Cmp { .. }) {
        return None;
    }
    Some((ValueId(r.aux), arm_t, arm_e))
}

fn eval_three_way_arm_cmp(
    arm: ThreeWayArm,
    norm_op: BinaryOp,
    c: u64,
    cmp_is_signed: bool,
    cmp_bits: u8,
) -> Option<Result<(BinaryOp, ValueId, ValueId, bool), bool>> {
    match arm {
        ThreeWayArm::Cmp { a, b, signed, rep } => {
            if matches!(norm_op, BinaryOp::Eq | BinaryOp::Ne) {
                let is_eq = norm_op == BinaryOp::Eq;
                let is_neg1 = three_way_is_neg1(c, rep, cmp_bits);
                if c == 0 {
                    Some(Ok((if is_eq { BinaryOp::Eq } else { BinaryOp::Ne }, a, b, signed)))
                } else if c == 1 {
                    Some(Ok((if is_eq { BinaryOp::Gt } else { BinaryOp::Le }, a, b, signed)))
                } else if is_neg1 {
                    Some(Ok((if is_eq { BinaryOp::Lt } else { BinaryOp::Ge }, a, b, signed)))
                } else {
                    Some(Err(!is_eq))
                }
            } else if cmp_is_signed
                && matches!(rep, ThreeWayCmpRep::Signed8 | ThreeWayCmpRep::SignedWide(_))
            {
                let sc = if cmp_bits < 64 {
                    let sh = 64 - u32::from(cmp_bits);
                    ((c << sh) as i64) >> sh
                } else {
                    c as i64
                };
                let fop = match (norm_op, sc) {
                    (BinaryOp::Gt, 0) | (BinaryOp::Ge, 1) => Some(BinaryOp::Gt),
                    (BinaryOp::Ge, 0) | (BinaryOp::Gt, -1) => Some(BinaryOp::Ge),
                    (BinaryOp::Lt, 0) | (BinaryOp::Le, -1) => Some(BinaryOp::Lt),
                    (BinaryOp::Le, 0) | (BinaryOp::Lt, 1) => Some(BinaryOp::Le),
                    _ => None,
                }?;
                Some(Ok((fop, a, b, signed)))
            } else {
                None
            }
        }
        ThreeWayArm::Const { ord, rep } => {
            if matches!(norm_op, BinaryOp::Eq | BinaryOp::Ne) {
                let is_eq = norm_op == BinaryOp::Eq;
                let is_neg1 = three_way_is_neg1(c, rep, cmp_bits);
                let matches_c = (ord == 0 && c == 0)
                    || (ord == 1 && c == 1)
                    || (ord == -1 && is_neg1);
                Some(Err(if is_eq { matches_c } else { !matches_c }))
            } else if cmp_is_signed
                && matches!(rep, ThreeWayCmpRep::Signed8 | ThreeWayCmpRep::SignedWide(_))
            {
                let sc = if cmp_bits < 64 {
                    let sh = 64 - u32::from(cmp_bits);
                    ((c << sh) as i64) >> sh
                } else {
                    c as i64
                };
                let o = i64::from(ord);
                let res = match norm_op {
                    BinaryOp::Gt => o > sc,
                    BinaryOp::Ge => o >= sc,
                    BinaryOp::Lt => o < sc,
                    BinaryOp::Le => o <= sc,
                    _ => return None,
                };
                Some(Err(res))
            } else {
                None
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn reduce_single_inst(
    input: &Function,
    out: &mut Function,
    bb: BlockId,
    old_v: ValueId,
    ty: TyId,
    alias_override: Option<AliasDomain>,
    val_map: &[ValueId],
    gvn: &mut HashMap<GvnKey, ValueId>,
    path_facts: &PathFacts,
    mem_cache: &mut HashMap<MemLocKey, CachedMemVal>,
    cur_escape: &mut EscapeState,
    callees: &dyn CalleeProvider,
    stats: &mut ForwardStats,
) -> ValueId {
    let mut rec = input.inst(old_v);
    if let Some(a) = alias_override {
        rec.alias = a;
    }
    let fact = input.fact(old_v);

    match rec.op {
        Opcode::Copy => {
            let src = resolve_val(val_map, ValueId(rec.a));
            // L6 + Stage 2b: Never silently strip cross-bank (`Float <-> Int`, `Vec* <-> Int`,
            // or mismatched vector width) Copy; emit explicit Transmute!
            let dst_is_float = matches!(out.types.shape(ty), TypeShape::Float { .. });
            let src_is_float = matches!(out.types.shape(out.ty(src)), TypeShape::Float { .. });
            let dst_vec = out.vec_width_bits(ty);
            let src_vec = out.vec_width_bits(out.ty(src));
            if dst_is_float != src_is_float || dst_vec != src_vec {
                let nrec = InstRec::new(
                    Opcode::Cast,
                    AliasDomain::NONE,
                    kfrc_cfg_ir::ir::encode_cast(CastKind::Transmute),
                    src.0,
                    0,
                );
                out.append_inst(bb, nrec, ty, ValueFact::Unknown)
            } else {
                src
            }
        }

        Opcode::Const => {
            let data = input.consts[rec.aux as usize].clone();
            if let ConstData::Scalar(c) = data {
                if out
                    .types
                    .size_align(ty)
                    .is_some_and(|sa| sa.size > 8)
                {
                    let cid = out.add_const(ConstData::Scalar(c));
                    out.append_inst(
                        bb,
                        InstRec::new(Opcode::Const, rec.alias, cid.0, 0, 0),
                        ty,
                        ValueFact::Unknown,
                    )
                } else {
                    emit_const_scalar(out, bb, c as u64, ty, gvn)
                }
            } else if matches!(data, ConstData::VecZero) {
                let key = GvnKey {
                    op: Opcode::Const as u8,
                    flags: 0xFF,
                    aux: u32::MAX,
                    a: 0,
                    b: 0,
                    c: 0,
                    ty: ty.0,
                };
                if let Some(&existing) = gvn.get(&key) {
                    stats.gvn_hits += 1;
                    return existing;
                }
                let cid = out.add_const(ConstData::VecZero);
                let v = out.append_inst(
                    bb,
                    InstRec::new(Opcode::Const, rec.alias, cid.0, 0, 0),
                    ty,
                    ValueFact::Unknown,
                );
                gvn.insert(key, v);
                v
            } else {
                let is_sym_addr = matches!(data, ConstData::SymbolAddress { .. });
                let cid = out.add_const(data);
                if is_sym_addr {
                    let key = GvnKey {
                        op: Opcode::Const as u8,
                        flags: 0,
                        aux: cid.0,
                        a: 0,
                        b: 0,
                        c: 0,
                        ty: ty.0,
                    };
                    if let Some(&existing) = gvn.get(&key) {
                        stats.gvn_hits += 1;
                        return existing;
                    }
                    let v = out.append_inst(
                        bb,
                        InstRec::new(Opcode::Const, rec.alias, cid.0, 0, 0),
                        ty,
                        fact,
                    );
                    gvn.insert(key, v);
                    v
                } else {
                    out.append_inst(
                        bb,
                        InstRec::new(Opcode::Const, rec.alias, cid.0, 0, 0),
                        ty,
                        fact,
                    )
                }
            }
        }

        // --- First-class Semantic Aggregate / Variant / Slice Folding ---
        Opcode::Field => {
            let base = resolve_val(val_map, ValueId(rec.a));
            let brec = out.inst(base);
            if brec.op == Opcode::CheckedBinOp
                && rec.aux <= 1
                && let Some(folded) =
                    try_fold_checked_binop_field(out, bb, base, rec.aux, ty, gvn, stats)
            {
                return folded;
            }
            if (brec.op == Opcode::MakeSlice || brec.op == Opcode::PackWords) && rec.aux <= 1 {
                let chosen = ValueId(if rec.aux == 0 { brec.a } else { brec.b });
                if let Some(coerced) = coerce_extracted_value(out, bb, chosen, ty, gvn, stats) {
                    stats.aggregates_folded += 1;
                    return coerced;
                }
            }
            if brec.op == Opcode::MakeAggregate {
                let fields = out.extra_slice(brec.a, brec.b);
                if let Some(&raw) = fields.get(rec.aux as usize)
                    && let Some(coerced) =
                        coerce_extracted_value(out, bb, ValueId(raw), ty, gvn, stats)
                {
                    stats.aggregates_folded += 1;
                    return coerced;
                }
            }
            if brec.op == Opcode::UpdateField {
                if brec.aux == rec.aux {
                    stats.aggregates_folded += 1;
                    return ValueId(brec.b);
                }
                // Walk through non-matching field update to its base!
                let mut cur = ValueId(brec.a);
                let mut steps = 0;
                while steps < 8 {
                    let crec = out.inst(cur);
                    if crec.op == Opcode::UpdateField {
                        if crec.aux == rec.aux {
                            stats.aggregates_folded += 1;
                            return ValueId(crec.b);
                        }
                        cur = ValueId(crec.a);
                    } else if crec.op == Opcode::MakeAggregate {
                        let fields = out.extra_slice(crec.a, crec.b);
                        if let Some(&raw) = fields.get(rec.aux as usize) {
                            stats.aggregates_folded += 1;
                            return ValueId(raw);
                        }
                        break;
                    } else {
                        break;
                    }
                    steps += 1;
                }
            }
            emit_gvn_inst(
                out,
                bb,
                InstRec::new(Opcode::Field, AliasDomain::NONE, rec.aux, base.0, 0),
                ty,
                fact,
                gvn,
                stats,
            )
        }

        Opcode::Discriminant => {
            let base = resolve_val(val_map, ValueId(rec.a));
            // The machine representation of Ordering::Less is the byte 0xff.
            // A signed discriminant compares as -1, including on Switch edges.
            // Keep the conversion explicit; substituting the enum itself loses
            // the integer type and compares zero-extended 255 against -1.
            let allow_3way = !kfrc_cfg_ir::PassEnv::get().is_disabled("three_way_cmp_switch");
            let base_is_direct_cmp = out.inst(base).op == Opcode::BinOp
                && decode_binop(out.inst(base).aux) == BinaryOp::Cmp;
            let base_unwraps_cmp = base_is_direct_cmp
                || (allow_3way
                    && (unwrap_three_way_cmp(out, base).is_some()
                        || unwrap_select_three_way_cmp(out, base).is_some()));
            if base_unwraps_cmp && let Some(el) = out.types.enum_layout(out.ty(base)) {
                if allow_3way
                    && matches!(el.encoding, kfrc_body::TagEncoding::Niche { .. })
                    && kfrc_cfg_ir::summary::mem_access_bytes(out, out.ty(base)) == 1
                    && let (Some((_, d_lt)), Some((_, d_eq)), Some((_, d_gt))) = (
                        kfrc_cfg_ir::abi::decode_niche_variant(&out.types, out.ty(base), 0xff),
                        kfrc_cfg_ir::abi::decode_niche_variant(&out.types, out.ty(base), 0x00),
                        kfrc_cfg_ir::abi::decode_niche_variant(&out.types, out.ty(base), 0x01),
                    )
                    && d_lt == d_eq
                    && d_eq == d_gt
                {
                    let dval = kfrc_cfg_ir::abi::normalize_disc_for_ty(out, ty, u128::from(d_eq));
                    stats.variants_folded += 1;
                    return emit_const_scalar(out, bb, dval, ty, gvn);
                }
                if let Some(tag) = el.tag
                    && matches!(el.encoding, kfrc_body::TagEncoding::Direct { .. })
                    && out.scalar_int_info(tag.ty) == Some((8, true))
                {
                    let cast = |src: ValueId| {
                        InstRec::new(
                            Opcode::Cast,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                            src.0,
                            0,
                        )
                    };
                    let signed =
                        emit_gvn_inst(out, bb, cast(base), tag.ty, ValueFact::Unknown, gvn, stats);
                    stats.variants_folded += 1;
                    return if tag.ty == ty {
                        signed
                    } else {
                        emit_gvn_inst(out, bb, cast(signed), ty, ValueFact::Unknown, gvn, stats)
                    };
                }
            }
            if out.inst(base).op == Opcode::PackWords
                && let Some(tag_c) = const_scalar_of(out, ValueId(out.inst(base).a))
                && let Some(el) = out.types.enum_layout(out.ty(base))
                && matches!(el.encoding, kfrc_body::TagEncoding::Direct { .. })
            {
                stats.variants_folded += 1;
                return emit_const_scalar(out, bb, tag_c, ty, gvn);
            }
            let known_var = match out.fact(base) {
                ValueFact::KnownVariant(v) => Some(v),
                _ if out.inst(base).op == Opcode::MakeVariant => Some(out.inst(base).aux),
                _ => None,
            };
            if let Some(var) = known_var {
                let disc = out
                    .types
                    .semantic()
                    .discriminant(out.ty(base), var)
                    .unwrap_or(u128::from(var));
                let dval = kfrc_cfg_ir::abi::normalize_disc_for_ty(out, ty, disc);
                stats.variants_folded += 1;
                return emit_const_scalar(out, bb, dval, ty, gvn);
            }
            // Fold `Discriminant(Const(c))` (e.g. `Ordering::Acquire`, `Level::Info`, `None`)!
            if let Some(c) = const_scalar_of(out, base) {
                let base_ty = out.ty(base);
                let disc = if let Some(el) = out.types.enum_layout(base_ty) {
                    match &el.encoding {
                        kfrc_body::TagEncoding::Single { discriminant, .. } => {
                            Some(kfrc_cfg_ir::abi::normalize_disc_for_ty(out, ty, *discriminant))
                        }
                        kfrc_body::TagEncoding::Direct { .. } => {
                            Some(kfrc_cfg_ir::abi::normalize_disc_for_ty(out, ty, u128::from(c)))
                        }
                        kfrc_body::TagEncoding::Empty => None,
                        kfrc_body::TagEncoding::Niche { .. } => {
                            kfrc_cfg_ir::abi::decode_niche_variant(&out.types, base_ty, u128::from(c))
                                .map(|(_, d)| {
                                    kfrc_cfg_ir::abi::normalize_disc_for_ty(out, ty, u128::from(d))
                                })
                        }
                    }
                } else {
                    Some(c)
                };
                if let Some(dval) = disc {
                    stats.variants_folded += 1;
                    return emit_const_scalar(out, bb, dval, ty, gvn);
                }
            }
            // Fold `Discriminant(non_null_niche_enum)` (e.g. `Option<&u8>` from `.rodata`
            // `Const(SymbolAddress)` or `NonNull` value where 0 is the sole niche variant)!
            // L51: Never assume `NonNull` for a weak undefined extern symbol with zero addend!
            let base_is_nonnull = out.fact(base) == ValueFact::NonNull
                || (!PassEnv::get().is_disabled("reduce_select_niche")
                    && out.inst(base).op == Opcode::SymbolAddr
                    && !out.is_weak_extern_symbol(kfrc_cfg_ir::ir::SymbolId(out.inst(base).aux)))
                || (out.inst(base).op == Opcode::Const
                    && matches!(
                        out.consts.get(out.inst(base).aux as usize),
                        Some(ConstData::SymbolAddress { symbol, addend })
                            if !(*addend == 0 && out.is_weak_extern_symbol(*symbol))
                    ));
            if base_is_nonnull {
                let base_ty = out.ty(base);
                if out.types.size_align(base_ty).is_some_and(|sa| sa.size == 8)
                    && let Some(el) = out.types.enum_layout(base_ty)
                    && el.tag.is_some_and(|t| t.offset == 0)
                    && let kfrc_body::TagEncoding::Niche {
                        untagged_variant,
                        niche_variants,
                        niche_start,
                    } = &el.encoding
                    && *niche_start == 0
                    && niche_variants.start() == niche_variants.end()
                {
                    let disc = out
                        .types
                        .semantic()
                        .discriminant(base_ty, *untagged_variant)
                        .unwrap_or(u128::from(*untagged_variant));
                    let dval = kfrc_cfg_ir::abi::normalize_disc_for_ty(out, ty, disc);
                    stats.variants_folded += 1;
                    return emit_const_scalar(out, bb, dval, ty, gvn);
                }
            }
            emit_gvn_inst(
                out,
                bb,
                InstRec::new(Opcode::Discriminant, AliasDomain::NONE, 0, base.0, 0),
                ty,
                fact,
                gvn,
                stats,
            )
        }

        Opcode::VariantPayload => {
            let base = resolve_val(val_map, ValueId(rec.a));
            let brec = out.inst(base);
            if brec.op == Opcode::MakeVariant && brec.aux == rec.aux {
                let fields = out.extra_slice(brec.a, brec.b);
                if let Some(&raw) = fields.get(rec.b as usize) {
                    stats.variants_folded += 1;
                    return ValueId(raw);
                }
            }
            // Unwrap 8-byte `.rodata` `Const(SymbolAddress)` niche enum payload (e.g.
            // `Option<&'static u8>::Some(&b'=')` -> `&'static u8`), unlocking downstream
            // `.rodata` constant load folding!
            if brec.op == Opcode::Const
                && let Some(&ConstData::SymbolAddress { symbol, addend }) =
                    out.consts.get(brec.aux as usize)
            {
                let base_ty = out.ty(base);
                let is_niche = out
                    .types
                    
                    .enum_layout(base_ty)
                    .is_some_and(|el| matches!(el.encoding, kfrc_body::TagEncoding::Niche { .. }));
                if is_niche
                    && rec.b == 0
                    && out.types.size_align(base_ty).is_some_and(|sa| sa.size == 8)
                    && out.types.size_align(ty).is_some_and(|sa| sa.size == 8)
                {
                    let cid = out.add_const(ConstData::SymbolAddress { symbol, addend });
                    let pfact = if addend == 0 && out.is_weak_extern_symbol(symbol) {
                        ValueFact::Unknown
                    } else {
                        ValueFact::NonNull
                    };
                    stats.variants_folded += 1;
                    return out.append_inst(
                        bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                        ty,
                        pfact,
                    );
                }
            }
            emit_gvn_inst(
                out,
                bb,
                InstRec::new(Opcode::VariantPayload, AliasDomain::NONE, rec.aux, base.0, rec.b),
                ty,
                fact,
                gvn,
                stats,
            )
        }

        Opcode::SlicePtr => {
            let base = resolve_val(val_map, ValueId(rec.a));
            let mut cur = base;
            for _ in 0..6 {
                let crec = out.inst(cur);
                if crec.op == Opcode::Copy
                    || (crec.op == Opcode::Cast
                        && matches!(
                            decode_cast(crec.aux),
                            CastKind::PtrToPtr | CastKind::Transmute
                        ))
                {
                    cur = ValueId(crec.a);
                } else {
                    break;
                }
            }
            let crec = out.inst(cur);
            if crec.op == Opcode::MakeSlice || crec.op == Opcode::PackWords {
                stats.aggregates_folded += 1;
                return ValueId(crec.a);
            }
            if crec.op == Opcode::MakeAggregate && crec.b >= 1 {
                let fields = out.extra_slice(crec.a, crec.b);
                stats.aggregates_folded += 1;
                return ValueId(fields[0]);
            }
            emit_gvn_inst(
                out,
                bb,
                InstRec::new(Opcode::SlicePtr, rec.alias, 0, base.0, 0),
                ty,
                fact,
                gvn,
                stats,
            )
        }

        Opcode::SliceLen => {
            let base = resolve_val(val_map, ValueId(rec.a));
            let mut cur = base;
            for _ in 0..6 {
                let crec = out.inst(cur);
                if crec.op == Opcode::Copy
                    || (crec.op == Opcode::Cast
                        && matches!(
                            decode_cast(crec.aux),
                            CastKind::PtrToPtr | CastKind::Transmute
                        ))
                {
                    cur = ValueId(crec.a);
                } else {
                    break;
                }
            }
            let crec = out.inst(cur);
            if crec.op == Opcode::MakeSlice || crec.op == Opcode::PackWords {
                stats.aggregates_folded += 1;
                return ValueId(crec.b);
            }
            if crec.op == Opcode::MakeAggregate && crec.b >= 2 {
                let fields = out.extra_slice(crec.a, crec.b);
                stats.aggregates_folded += 1;
                return ValueId(fields[1]);
            }
            // Also fold static array length (`[T; N]` / `&[T; N]`) directly to `Const(N)`!
            let static_len = match out.types.shape(out.ty(base)) {
                TypeShape::Array { length, .. } => Some(*length),
                TypeShape::Reference { pointee, .. } | TypeShape::RawPointer { pointee, .. } => {
                    if let TypeShape::Array { length, .. } = out.types.shape(*pointee) {
                        Some(*length)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(len) = static_len {
                stats.aggregates_folded += 1;
                return emit_const_scalar(out, bb, len, ty, gvn);
            }
            emit_gvn_inst(
                out,
                bb,
                InstRec::new(Opcode::SliceLen, AliasDomain::NONE, 0, base.0, 0),
                ty,
                fact,
                gvn,
                stats,
            )
        }

        // --- Algebraic & Constant Folding + Scoped GVN + Path-Sensitive BCE ---
        Opcode::BinOp => {
            let l = path_facts.subst_const(out, bb, resolve_val(val_map, ValueId(rec.a)), gvn);
            let r = path_facts.subst_const(out, bb, resolve_val(val_map, ValueId(rec.b)), gvn);
            let op = decode_binop(rec.aux);

            let int_info = out
                .scalar_int_info(out.ty(l))
                .filter(|&(bits, _)| bits > 0 && bits <= 64);
            let is_int_64 = int_info.is_some();
            if int_info.is_none()
                && let Some(answer) = crate::wide_int::compare(out, op, rec.is_signed(), l, r)
            {
                stats.constants_folded += 1;
                return emit_const_scalar(out, bb, u64::from(answer), ty, gvn);
            }

            if let Some((int_bits, int_ty_signed)) = int_info
                && let (Some(lc), Some(rc)) = (const_scalar_of(out, l), const_scalar_of(out, r))
                && let Ok(res) = kfrc_cfg_ir::eval::eval_binop_typed(
                    op,
                    lc,
                    rc,
                    int_bits,
                    rec.is_signed() || int_ty_signed,
                )
            {
                stats.constants_folded += 1;
                return emit_const_scalar(out, bb, res, ty, gvn);
            }

            // Wave 21 (`x64_fdiv_pow2_fmul`): exact IEEE-754 float division by a normal
            // power-of-2 constant whose reciprocal is also normal (`x / (±2^k) == x * (±2^-k)`
            // bit-for-bit for all finite, subnormal, ±0.0, ±Inf, and NaN inputs).
            if op == BinaryOp::Div
                && !PassEnv::get().is_disabled("x64_fdiv_pow2_fmul")
                && let TypeShape::Float { bits } = *out.types.shape(ty)
                && matches!(bits, 32 | 64)
                && let Some(rc) = const_scalar_of(out, r)
            {
                let recip_bits = if bits == 64 {
                    let exp = (rc >> 52) & 0x7ff;
                    ((rc & ((1u64 << 52) - 1)) == 0 && (1..=2045).contains(&exp))
                        .then(|| (rc & (1u64 << 63)) | ((2046 - exp) << 52))
                } else {
                    let rc32 = rc as u32;
                    let exp = (rc32 >> 23) & 0xff;
                    ((rc32 & ((1u32 << 23) - 1)) == 0 && (1..=253).contains(&exp))
                        .then(|| u64::from((rc32 & (1u32 << 31)) | ((254 - exp) << 23)))
                };
                if let Some(recip) = recip_bits {
                    let recip_v = emit_const_scalar(out, bb, recip, ty, gvn);
                    stats.constants_folded += 1;
                    let mut mul_rec = InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        encode_binop(BinaryOp::Mul),
                        l.0,
                        recip_v.0,
                    );
                    mul_rec.flags = rec.flags;
                    return emit_gvn_inst(out, bb, mul_rec, ty, ValueFact::Unknown, gvn, stats);
                }
            }

            // Inlined option tests can compare a constructed niche word
            // directly with integer zero, without a Discriminant instruction.
            if matches!(op, BinaryOp::Eq | BinaryOp::Ne) {
                for (value, zero) in [(l, r), (r, l)] {
                    let ctor = out.inst(value);
                    if ctor.op == Opcode::MakeVariant
                        && const_scalar_of(out, zero) == Some(0)
                        && matches!(out.scalar_int_info(out.ty(zero)), Some((64, _)))
                        && excludes_zero_word(out, out.ty(value), ctor.aux)
                    {
                        stats.constants_folded += 1;
                        return emit_const_scalar(out, bb, u64::from(op == BinaryOp::Ne), ty, gvn);
                    }
                }
            }

            // Fold `Eq/Ne(SymbolAddr | Const(SymbolAddress), 0)` -> `false` / `true`.
            if !PassEnv::get().is_disabled("reduce_select_niche")
                && matches!(op, BinaryOp::Eq | BinaryOp::Ne)
            {
                let is_nonnull_sym = |mut v: ValueId| -> bool {
                    for _ in 0..4 {
                        let r = out.inst(v);
                        if r.is_dead() {
                            return false;
                        }
                        match r.op {
                            Opcode::SymbolAddr => {
                                return !out
                                    .is_weak_extern_symbol(kfrc_cfg_ir::ir::SymbolId(r.aux));
                            }
                            Opcode::Const => {
                                return matches!(
                                    out.consts.get(r.aux as usize),
                                    Some(ConstData::SymbolAddress { symbol, addend })
                                        if !(*addend == 0 && out.is_weak_extern_symbol(*symbol))
                                );
                            }
                            Opcode::Copy => v = ValueId(r.a),
                            Opcode::Cast
                                if matches!(
                                    decode_cast(r.aux),
                                    CastKind::PtrToPtr | CastKind::Transmute | CastKind::IntToInt
                                ) && out.types.size_align(out.ty(v)).map(|s| s.size) == Some(8)
                                    && out.types.size_align(out.ty(ValueId(r.a))).map(|s| s.size)
                                        == Some(8) =>
                            {
                                v = ValueId(r.a);
                            }
                            _ => return false,
                        }
                    }
                    false
                };
                if (const_scalar_of(out, r) == Some(0) && is_nonnull_sym(l))
                    || (const_scalar_of(out, l) == Some(0) && is_nonnull_sym(r))
                {
                    stats.constants_folded += 1;
                    return emit_const_scalar(out, bb, u64::from(op == BinaryOp::Ne), ty, gvn);
                }
            }

            // Test the selected arm against a constant without materializing its payload
            // (generalized from zero-only to arbitrary constant `k` disjoint from the other arm's
            // range/niche, e.g. `Option<ClassUnicodeRange>` niche `0x110000`).
            let sel_niche_enabled = !PassEnv::get().is_disabled("reduce_select_niche");
            let sel_cmp_bits = int_info.map(|(b, _)| b).or_else(|| {
                if !sel_niche_enabled
                    || matches!(out.types.shape(out.ty(l)), TypeShape::Float { .. })
                    || out.vec_width_bits(out.ty(l)).is_some()
                {
                    return None;
                }
                match out.types.size_align(out.ty(l))?.size {
                    s @ (1 | 2 | 4 | 8) => Some((s * 8) as u8),
                    _ => None,
                }
            });
            if let Some(bits) = sel_cmp_bits
                && matches!(op, BinaryOp::Eq | BinaryOp::Ne)
                && matches!(out.types.shape(ty), TypeShape::Bool)
            {
                let mask = u64::MAX >> (64 - bits);
                for (value, k_val) in [(l, r), (r, l)] {
                    let sel = out.inst(value);
                    let Some(k_raw) = const_scalar_of(out, k_val) else {
                        continue;
                    };
                    if sel.op != Opcode::Select || (!sel_niche_enabled && k_raw != 0) {
                        continue;
                    }
                    let cond = ValueId(sel.aux);
                    if out.ty(cond) != ty {
                        continue;
                    }
                    let km = k_raw & mask;
                    let arm_eq = |v: ValueId| -> Option<bool> {
                        if let Some(n) = const_scalar_of(out, v) {
                            return Some((n & mask) == km);
                        }
                        if km == 0 && out.fact(v) == ValueFact::NonNull {
                            return Some(false);
                        }
                        if out.scalar_int_info(out.ty(v)).is_some_and(|(_, s)| !s) {
                            if let ValueFact::UnsignedRange { min, max } = out.fact(v)
                                && max <= mask
                                && (km < min || km > max)
                            {
                                return Some(false);
                            }
                            if sel_niche_enabled
                                && matches!(out.types.shape(out.ty(v)), TypeShape::Char)
                                && km > 0x0010_FFFF
                            {
                                return Some(false);
                            }
                        }
                        None
                    };
                    if let (Some(t_eq), Some(e_eq)) = (arm_eq(ValueId(sel.a)), arm_eq(ValueId(sel.b)))
                    {
                        let want_eq = op == BinaryOp::Eq;
                        stats.constants_folded += 1;
                        if t_eq == e_eq {
                            return emit_const_scalar(
                                out,
                                bb,
                                u64::from(t_eq == want_eq),
                                ty,
                                gvn,
                            );
                        }
                        if t_eq == want_eq {
                            return cond;
                        }
                        let inv = InstRec::new(
                            Opcode::UnaryOp,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_unop(UnaryOp::Not),
                            cond.0,
                            0,
                        );
                        return emit_gvn_inst(out, bb, inv, ty, ValueFact::Unknown, gvn, stats);
                    }
                }
            }

            // Semantic three-way `Ordering` (`BinaryOp::Cmp`) folding:
            // Unwrap transparent `Cast(IntToInt)` / `BitAnd(_, 0xff)` wrappers around
            // `BinOp::Cmp(a, b)` (which ONLY produces `i8` values `-1 (0xff), 0, 1`):
            // 1) `Eq/Ne(cmp, 0 / 1 / 0xff / -1)` -> direct `Eq/Ne/Gt/Le/Lt/Ge(a, b)`.
            // 2) `Eq/Ne(cmp, c)` for any out-of-range niche `c` (e.g. `Option<Ordering>::None == 2`)
            //    -> `const false` / `const true`!
            // 3) Signed `Gt/Ge/Lt/Le(cmp, 0 / -1 / 1)` -> direct `Gt/Ge/Lt/Le(a, b)`!
            // Collapses `Ord::cmp` & `PartialOrd` (`Option<Ordering>`) in `regex-automata` DFA
            // loops, `binary_search`, `sort`, `semver`, `unicode-*` into a single `cmp + jcc`!
            if matches!(
                op,
                BinaryOp::Eq
                    | BinaryOp::Ne
                    | BinaryOp::Gt
                    | BinaryOp::Ge
                    | BinaryOp::Lt
                    | BinaryOp::Le
            ) {
                let cmp_and_const = if let Some(rc) = const_scalar_of(out, r) {
                    Some((l, rc, false))
                } else if let Some(lc) = const_scalar_of(out, l) {
                    Some((r, lc, true))
                } else {
                    None
                };
                if let Some((cmp_v, c, swapped)) = cmp_and_const {
                    let norm_op = if swapped {
                        match op {
                            BinaryOp::Gt => BinaryOp::Lt,
                            BinaryOp::Ge => BinaryOp::Le,
                            BinaryOp::Lt => BinaryOp::Gt,
                            BinaryOp::Le => BinaryOp::Ge,
                            other => other,
                        }
                    } else {
                        op
                    };
                    let cmp_is_signed =
                        rec.is_signed() || int_info.is_some_and(|(_, s)| s);
                    let cmp_bits = int_info.map_or(8u8, |(b, _)| b);
                    if let Some((ca, cb, csigned, rep)) = unwrap_three_way_cmp(out, cmp_v) {
                        if let Some(folded) = eval_three_way_arm_cmp(
                            ThreeWayArm::Cmp {
                                a: ca,
                                b: cb,
                                signed: csigned,
                                rep,
                            },
                            norm_op,
                            c,
                            cmp_is_signed,
                            cmp_bits,
                        ) {
                            match folded {
                                Err(const_bool) => {
                                    stats.constants_folded += 1;
                                    return emit_const_scalar(
                                        out,
                                        bb,
                                        u64::from(const_bool),
                                        ty,
                                        gvn,
                                    );
                                }
                                Ok((fop, fa, fb, fsigned)) => {
                                    if let Some(b_res) =
                                        path_facts.eval_cmp(out, fop, fsigned, fa, fb)
                                    {
                                        stats.constants_folded += 1;
                                        return emit_const_scalar(
                                            out,
                                            bb,
                                            u64::from(b_res),
                                            ty,
                                            gvn,
                                        );
                                    }
                                    let mut nrec = InstRec::new(
                                        Opcode::BinOp,
                                        AliasDomain::NONE,
                                        encode_binop(fop),
                                        fa.0,
                                        fb.0,
                                    );
                                    if fsigned {
                                        nrec.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
                                    }
                                    stats.constants_folded += 1;
                                    return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                                }
                            }
                        }
                    } else if let Some((sel_cond, arm_t, arm_e)) =
                        unwrap_select_three_way_cmp(out, cmp_v)
                        && let (Some(mut res_t), Some(mut res_e)) = (
                            eval_three_way_arm_cmp(arm_t, norm_op, c, cmp_is_signed, cmp_bits),
                            eval_three_way_arm_cmp(arm_e, norm_op, c, cmp_is_signed, cmp_bits),
                        )
                    {
                        if let Ok((fop, fa, fb, fsigned)) = res_t
                            && let Some(b_res) = path_facts.eval_cmp(out, fop, fsigned, fa, fb)
                        {
                            res_t = Err(b_res);
                        }
                        if let Ok((fop, fa, fb, fsigned)) = res_e
                            && let Some(b_res) = path_facts.eval_cmp(out, fop, fsigned, fa, fb)
                        {
                            res_e = Err(b_res);
                        }
                        if let (Err(bt), Err(be)) = (res_t, res_e) {
                            if bt == be {
                                stats.constants_folded += 1;
                                return emit_const_scalar(out, bb, u64::from(bt), ty, gvn);
                            }
                            if out.ty(sel_cond) == ty {
                                stats.constants_folded += 1;
                                if bt && !be {
                                    return sel_cond;
                                }
                                let inv = InstRec::new(
                                    Opcode::UnaryOp,
                                    AliasDomain::NONE,
                                    kfrc_cfg_ir::ir::encode_unop(UnaryOp::Not),
                                    sel_cond.0,
                                    0,
                                );
                                return emit_gvn_inst(out, bb, inv, ty, fact, gvn, stats);
                            }
                        }
                        let mut materialize =
                            |res: Result<(BinaryOp, ValueId, ValueId, bool), bool>| -> ValueId {
                                match res {
                                    Err(b) => emit_const_scalar(out, bb, u64::from(b), ty, gvn),
                                    Ok((fop, fa, fb, fsigned)) => {
                                        let mut nrec = InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(fop),
                                            fa.0,
                                            fb.0,
                                        );
                                        if fsigned {
                                            nrec.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
                                        }
                                        emit_gvn_inst(
                                            out,
                                            bb,
                                            nrec,
                                            ty,
                                            ValueFact::UnsignedRange { min: 0, max: 1 },
                                            gvn,
                                            stats,
                                        )
                                    }
                                }
                            };
                        let vt = materialize(res_t);
                        let ve = materialize(res_e);
                        stats.constants_folded += 1;
                        if vt == ve {
                            return vt;
                        }
                        let sel = InstRec::new(
                            Opcode::Select,
                            AliasDomain::NONE,
                            sel_cond.0,
                            vt.0,
                            ve.0,
                        );
                        return emit_gvn_inst(out, bb, sel, ty, fact, gvn, stats);
                    }
                }
            }

            // Strength reduction & algebraic identities (strictly for `<= 64`-bit integers,
            // NEVER for IEEE-754 floats or 128-bit integers)!
            if let Some((int_bits, _)) = int_info
                && let Some(rc) = const_scalar_of(out, r)
            {
                let int_bits_u64 = u64::from(int_bits);
                match op {
                    BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Sub | BinaryOp::SubUnchecked
                    | BinaryOp::BitOr | BinaryOp::BitOrDisjoint | BinaryOp::BitXor
                    | BinaryOp::Shl | BinaryOp::ShlUnchecked | BinaryOp::Shr | BinaryOp::ShrUnchecked
                        if rc == 0 =>
                    {
                        stats.constants_folded += 1;
                        return l;
                    }
                    // Modular constant reassociation (`add_sub_const_reassoc`):
                    // `(x - c1) - c2 -> x - (c1 + c2)`, `(x + c1) + c2 -> x + (c1 + c2)`,
                    // `(x + c1) - c2 -> x +/- diff`, `(x - c1) + c2 -> x +/- diff`.
                    BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Sub | BinaryOp::SubUnchecked
                        if !PassEnv::get().is_disabled("add_sub_const_reassoc")
                            && (int_bits == 64 || !rec.is_signed()) =>
                    {
                        let relax_ty = !PassEnv::get().is_disabled("reassoc_ptr_cast");
                        let dst_info = out.scalar_int_info(ty);
                        let mut inner_l = l;
                        if relax_ty && dst_info.is_some() {
                            for _ in 0..4 {
                                let ir = out.inst(inner_l);
                                if ir.is_dead() {
                                    break;
                                }
                                let unwrap = ir.op == Opcode::Copy
                                    || (ir.op == Opcode::Cast
                                        && matches!(
                                            decode_cast(ir.aux),
                                            CastKind::IntToInt | CastKind::Transmute
                                        ));
                                if unwrap
                                    && out.scalar_int_info(out.ty(ValueId(ir.a))) == dst_info
                                {
                                    inner_l = ValueId(ir.a);
                                } else {
                                    break;
                                }
                            }
                        }
                        let lrec = out.inst(inner_l);
                        if !lrec.is_dead()
                            && lrec.op == Opcode::BinOp
                            && matches!(
                                decode_binop(lrec.aux),
                                BinaryOp::Add
                                    | BinaryOp::AddUnchecked
                                    | BinaryOp::Sub
                                    | BinaryOp::SubUnchecked
                            )
                            && (if relax_ty {
                                dst_info.is_some()
                                    && out.scalar_int_info(out.ty(inner_l)) == dst_info
                                    && out.scalar_int_info(out.ty(ValueId(lrec.a))) == dst_info
                            } else {
                                out.ty(inner_l) == ty && out.ty(ValueId(lrec.a)) == ty
                            })
                            && let Some(c1) = const_scalar_of(out, ValueId(lrec.b))
                        {
                            let mask = if int_bits >= 64 {
                                u64::MAX
                            } else {
                                (1u64 << int_bits) - 1
                            };
                            let inner_sub = matches!(
                                decode_binop(lrec.aux),
                                BinaryOp::Sub | BinaryOp::SubUnchecked
                            );
                            let outer_sub = matches!(op, BinaryOp::Sub | BinaryOp::SubUnchecked);
                            let d1 = if inner_sub {
                                0u64.wrapping_sub(c1)
                            } else {
                                c1
                            };
                            let d2 = if outer_sub {
                                0u64.wrapping_sub(rc)
                            } else {
                                rc
                            };
                            let net = d1.wrapping_add(d2) & mask;
                            if net == 0 {
                                if let Some(coerced) = coerce_extracted_value(
                                    out,
                                    bb,
                                    ValueId(lrec.a),
                                    ty,
                                    gvn,
                                    stats,
                                ) {
                                    stats.constants_folded += 1;
                                    return coerced;
                                }
                            } else {
                                let half = mask >> 1;
                                let (new_op, imm) = if net <= half {
                                    (BinaryOp::Add, net)
                                } else {
                                    let neg = 0u64.wrapping_sub(net) & mask;
                                    if rec.is_signed() && neg == half.wrapping_add(1) {
                                        (BinaryOp::Add, net)
                                    } else {
                                        (BinaryOp::Sub, neg)
                                    }
                                };
                                let imm_v = emit_const_scalar(out, bb, imm, ty, gvn);
                                let mut nrec = InstRec::new(
                                    Opcode::BinOp,
                                    AliasDomain::NONE,
                                    encode_binop(new_op),
                                    lrec.a,
                                    imm_v.0,
                                );
                                nrec.flags = rec.flags;
                                stats.constants_folded += 1;
                                return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                            }
                        }
                    }
                    BinaryOp::Mul | BinaryOp::MulUnchecked | BinaryOp::Div | BinaryOp::DivExact
                        if rc == 1 =>
                    {
                        stats.constants_folded += 1;
                        return l;
                    }
                    BinaryOp::Mul | BinaryOp::MulUnchecked | BinaryOp::BitAnd if rc == 0 => {
                        stats.constants_folded += 1;
                        return emit_const_scalar(out, bb, 0, ty, gvn);
                    }
                    // `x * 2^k` -> `x << k` (only when `k < int_bits`)
                    BinaryOp::Mul | BinaryOp::MulUnchecked
                        if rc.is_power_of_two() && (rc.trailing_zeros() as u64) < int_bits_u64 =>
                    {
                        let shift = rc.trailing_zeros() as u64;
                        let sh_val = emit_const_scalar(out, bb, shift, ty, gvn);
                        let mut nrec = InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(BinaryOp::Shl),
                            l.0,
                            sh_val.0,
                        );
                        nrec.flags = rec.flags;
                        stats.constants_folded += 1;
                        return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                    }
                    // Unsigned `x / 2^k` -> `x >> k` (only when `k < int_bits`)
                    BinaryOp::Div | BinaryOp::DivExact
                        if !rec.is_signed()
                            && rc.is_power_of_two()
                            && (rc.trailing_zeros() as u64) < int_bits_u64 =>
                    {
                        let shift = rc.trailing_zeros() as u64;
                        let sh_val = emit_const_scalar(out, bb, shift, ty, gvn);
                        let nrec = InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(BinaryOp::Shr),
                            l.0,
                            sh_val.0,
                        );
                        stats.constants_folded += 1;
                        return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                    }
                    // Engine B: Unsigned `(x / C1) / C2 -> x / (C1 * C2)` (or `0` on overflow)!
                    // Always fold to `0` on overflow; only combine `x / (C1 * C2)` when `x / C1`
                    // has a single use so `(q = x / C, r = x % C)` keeps sharing one `mul`!
                    BinaryOp::Div | BinaryOp::DivExact if !rec.is_signed() && rc >= 2 => {
                        let lrec = out.inst(l);
                        let orig_l_uses = input.inst(ValueId(rec.a)).uses;
                        if lrec.op == Opcode::BinOp
                            && !lrec.is_signed()
                            && matches!(
                                decode_binop(lrec.aux),
                                BinaryOp::Div | BinaryOp::DivExact
                            )
                            && let Some(c1) = const_scalar_of(out, ValueId(lrec.b))
                            && let Some(rw) = crate::algebra::simplify_unsigned_div_div(
                                c1,
                                rc,
                                int_bits_u64 as u32,
                            )
                        {
                            match rw {
                                crate::algebra::AlgebraRewrite::Const(v) => {
                                    stats.constants_folded += 1;
                                    return emit_const_scalar(out, bb, v, ty, gvn);
                                }
                                crate::algebra::AlgebraRewrite::BinOpConst { op, new_rhs }
                                    if orig_l_uses <= 1 =>
                                {
                                    stats.constants_folded += 1;
                                    let c_val = emit_const_scalar(out, bb, new_rhs, ty, gvn);
                                    let mut nrec = InstRec::new(
                                        Opcode::BinOp,
                                        AliasDomain::NONE,
                                        encode_binop(op),
                                        lrec.a,
                                        c_val.0,
                                    );
                                    if matches!(
                                        op,
                                        BinaryOp::Div | BinaryOp::DivExact | BinaryOp::Rem
                                    ) {
                                        nrec.flags |= kfrc_cfg_ir::ir::inst_flags::PINNED;
                                    }
                                    return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                                }
                                _ => {}
                            }
                        }
                    }
                    // Engine B: Unsigned `((x / C1) / C2 ...) <cmp> K -> x <cmp'> thresh`
                    // (walks nested constant divisions so branches resolve directly on `x`
                    // without duplicating any `(div, rem)` hardware multiplies!).
                    BinaryOp::Gt | BinaryOp::Ge | BinaryOp::Lt | BinaryOp::Le
                        if !rec.is_signed() =>
                    {
                        if let Some((lhs_bits, false)) = out.scalar_int_info(out.ty(l)) {
                            let mut cur_val = l;
                            let mut cur_op = op;
                            let mut cur_k = rc;
                            let mut folded_const: Option<u64> = None;
                            let mut rewrote = false;
                            for _ in 0..4 {
                                let crec = out.inst(cur_val);
                                if crec.op == Opcode::BinOp
                                    && !crec.is_signed()
                                    && matches!(
                                        decode_binop(crec.aux),
                                        BinaryOp::Div | BinaryOp::DivExact
                                    )
                                    && let Some(c1) = const_scalar_of(out, ValueId(crec.b))
                                    && let Some(rw) =
                                        crate::algebra::simplify_unsigned_div_cmp(
                                            c1,
                                            cur_op,
                                            cur_k,
                                            u32::from(lhs_bits),
                                        )
                                {
                                    rewrote = true;
                                    match rw {
                                        crate::algebra::AlgebraRewrite::Const(v) => {
                                            folded_const = Some(v);
                                            break;
                                        }
                                        crate::algebra::AlgebraRewrite::BinOpConst {
                                            op: next_op,
                                            new_rhs,
                                        } => {
                                            cur_val = ValueId(crec.a);
                                            cur_op = next_op;
                                            cur_k = new_rhs;
                                        }
                                        _ => break,
                                    }
                                } else {
                                    break;
                                }
                            }
                            if let Some(v) = folded_const {
                                stats.constants_folded += 1;
                                return emit_const_scalar(out, bb, v, ty, gvn);
                            }
                            if rewrote {
                                stats.constants_folded += 1;
                                let lhs_ty = out.ty(cur_val);
                                let c_val = emit_const_scalar(out, bb, cur_k, lhs_ty, gvn);
                                let nrec = InstRec::new(
                                    Opcode::BinOp,
                                    AliasDomain::NONE,
                                    encode_binop(cur_op),
                                    cur_val.0,
                                    c_val.0,
                                );
                                return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                            }
                        }
                    }
                    // Engine B: Combine chained wrapping constant additions `(x + c1) + c2 -> x + (c1 + c2)`
                    // (folds `lea 1(%r), %d; inc %d` in 2x/4x unrolled loops into single `lea 2(%r), %d`!).
                    BinaryOp::Add if rc != 0 && int_bits_u64 <= 64 => {
                        let lrec = out.inst(l);
                        if lrec.op == Opcode::BinOp
                            && decode_binop(lrec.aux) == BinaryOp::Add
                            && let Some(c1) = const_scalar_of(out, ValueId(lrec.b))
                        {
                            let mask = if int_bits_u64 == 64 {
                                u64::MAX
                            } else {
                                (1u64 << int_bits_u64) - 1
                            };
                            let sum = c1.wrapping_add(rc) & mask;
                            stats.constants_folded += 1;
                            if sum == 0 {
                                return ValueId(lrec.a);
                            }
                            let c_val = emit_const_scalar(out, bb, sum, ty, gvn);
                            let nrec = InstRec::new(
                                Opcode::BinOp,
                                AliasDomain::NONE,
                                encode_binop(BinaryOp::Add),
                                lrec.a,
                                c_val.0,
                            );
                            return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                        }
                    }
                    // `x % 1` -> `0`
                    BinaryOp::Rem if rc == 1 => {
                        stats.constants_folded += 1;
                        return emit_const_scalar(out, bb, 0, ty, gvn);
                    }
                    // Unsigned `x % 2^k` -> `x & (2^k - 1)` (eliminates hardware `divq`!)
                    BinaryOp::Rem if !rec.is_signed() && rc.is_power_of_two() => {
                        let mask_val = emit_const_scalar(out, bb, rc - 1, ty, gvn);
                        let nrec = InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(BinaryOp::BitAnd),
                            l.0,
                            mask_val.0,
                        );
                        stats.constants_folded += 1;
                        return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                    }
                    // Shift-chain & mask-chain combining:
                    // `(x >> a) >> b -> x >> (a + b)`, `(x << a) << b -> x << (a + b)`,
                    // `(zext_narrow(x) << a) >> b -> x << (a - b) / x >> (b - a)`,
                    // `(x & m1) & m2 -> x & (m1 & m2)`.
                    BinaryOp::Shr | BinaryOp::ShrUnchecked if !rec.is_signed() => {
                        let bits = out.scalar_int_info(ty).map_or(64, |(b, _)| b) as u64;
                        let lrec = out.inst(l);
                        // Unsigned `(lo | (hi << rc)) >> rc -> hi` when `lo < (1 << rc)` and
                        // `hi` fits in `bits - rc` unsigned bits (zero-cost SROA bit-unpack).
                        if lrec.op == Opcode::BinOp
                            && matches!(
                                decode_binop(lrec.aux),
                                BinaryOp::BitOr | BinaryOp::BitOrDisjoint
                            )
                            && rc > 0
                            && rc < bits
                        {
                            let fits_below = |val: ValueId, shift: u64| -> bool {
                                let r = out.inst(val);
                                if r.op == Opcode::Cast && decode_cast(r.aux) == CastKind::IntToInt
                                {
                                    let st = out.ty(ValueId(r.a));
                                    if out
                                        .scalar_int_info(st)
                                        .is_some_and(|(sb, sgn)| !sgn && u64::from(sb) <= shift)
                                    {
                                        return true;
                                    }
                                }
                                let lim = if shift >= 64 {
                                    u64::MAX
                                } else {
                                    (1u64 << shift) - 1
                                };
                                match out.fact(val) {
                                    ValueFact::Const(c) => c <= lim,
                                    ValueFact::UnsignedRange { max, .. } => max <= lim,
                                    _ => false,
                                }
                            };
                            let extract_shifted = |val: ValueId| -> Option<ValueId> {
                                let r = out.inst(val);
                                if r.op == Opcode::BinOp
                                    && matches!(
                                        decode_binop(r.aux),
                                        BinaryOp::Shl | BinaryOp::ShlUnchecked
                                    )
                                    && const_scalar_of(out, ValueId(r.b)) == Some(rc)
                                {
                                    let base = ValueId(r.a);
                                    if fits_below(base, bits - rc) {
                                        return Some(base);
                                    }
                                }
                                None
                            };
                            let (oa, ob) = (ValueId(lrec.a), ValueId(lrec.b));
                            if let Some(hi) = extract_shifted(ob)
                                && fits_below(oa, rc)
                            {
                                stats.constants_folded += 1;
                                return hi;
                            }
                            if let Some(hi) = extract_shifted(oa)
                                && fits_below(ob, rc)
                            {
                                stats.constants_folded += 1;
                                return hi;
                            }
                        }
                        if lrec.op == Opcode::BinOp
                            && let Some(prev_c) = const_scalar_of(out, ValueId(lrec.b))
                        {
                            let lop = decode_binop(lrec.aux);
                            if matches!(lop, BinaryOp::Shr | BinaryOp::ShrUnchecked)
                                && !lrec.is_signed()
                                && prev_c.saturating_add(rc) < bits
                            {
                                let sh_val = emit_const_scalar(out, bb, prev_c + rc, ty, gvn);
                                let nrec = InstRec::new(
                                    Opcode::BinOp,
                                    AliasDomain::NONE,
                                    encode_binop(BinaryOp::Shr),
                                    lrec.a,
                                    sh_val.0,
                                );
                                stats.constants_folded += 1;
                                return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                            }
                            // `(zext(narrow) << a) >> b`: safe when `narrow_bits + a <= bits`.
                            if matches!(lop, BinaryOp::Shl | BinaryOp::ShlUnchecked) {
                                let base = ValueId(lrec.a);
                                let base_fits = match out.inst(base).op {
                                    Opcode::Cast => {
                                        let src_ty = out.ty(ValueId(out.inst(base).a));
                                        out.scalar_int_info(src_ty).is_some_and(|(sb, sgn)| {
                                            !sgn && (sb as u64) + prev_c <= bits
                                        })
                                    }
                                    _ => match out.fact(base) {
                                        ValueFact::UnsignedRange { max, .. } => {
                                            prev_c < bits && max <= (u64::MAX >> (64 - bits + prev_c))
                                        }
                                        _ => false,
                                    },
                                };
                                if base_fits {
                                    stats.constants_folded += 1;
                                    if prev_c == rc {
                                        return base;
                                    } else if prev_c > rc {
                                        let sh_val =
                                            emit_const_scalar(out, bb, prev_c - rc, ty, gvn);
                                        let nrec = InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::Shl),
                                            base.0,
                                            sh_val.0,
                                        );
                                        return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                                    } else {
                                        let sh_val =
                                            emit_const_scalar(out, bb, rc - prev_c, ty, gvn);
                                        let nrec = InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::Shr),
                                            base.0,
                                            sh_val.0,
                                        );
                                        return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                                    }
                                }
                            }
                        }
                    }
                    BinaryOp::Shl | BinaryOp::ShlUnchecked => {
                        let bits = out.scalar_int_info(ty).map_or(64, |(b, _)| b) as u64;
                        let lrec = out.inst(l);
                        if lrec.op == Opcode::BinOp
                            && matches!(
                                decode_binop(lrec.aux),
                                BinaryOp::Shl | BinaryOp::ShlUnchecked
                            )
                            && let Some(prev_c) = const_scalar_of(out, ValueId(lrec.b))
                            && prev_c.saturating_add(rc) < bits
                        {
                            let sh_val = emit_const_scalar(out, bb, prev_c + rc, ty, gvn);
                            let nrec = InstRec::new(
                                Opcode::BinOp,
                                AliasDomain::NONE,
                                encode_binop(BinaryOp::Shl),
                                lrec.a,
                                sh_val.0,
                            );
                            stats.constants_folded += 1;
                            return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                        }
                    }
                    BinaryOp::BitXor
                        if rc == 1
                            && matches!(out.types.shape(ty), TypeShape::Bool)
                            && !kfrc_cfg_ir::PassEnv::get().is_disabled("wave6_algebra") =>
                    {
                        let lrec = out.inst(l);
                        if lrec.op == Opcode::BinOp
                            && !lrec.is_pinned()
                            && !matches!(
                                out.types.shape(out.ty(ValueId(lrec.a))),
                                TypeShape::Float { .. }
                            )
                            && let Some(inv_op) = match decode_binop(lrec.aux) {
                                BinaryOp::Eq => Some(BinaryOp::Ne),
                                BinaryOp::Ne => Some(BinaryOp::Eq),
                                BinaryOp::Lt => Some(BinaryOp::Ge),
                                BinaryOp::Le => Some(BinaryOp::Gt),
                                BinaryOp::Gt => Some(BinaryOp::Le),
                                BinaryOp::Ge => Some(BinaryOp::Lt),
                                _ => None,
                            }
                        {
                            let mut nrec = InstRec::new(
                                Opcode::BinOp,
                                AliasDomain::NONE,
                                encode_binop(inv_op),
                                lrec.a,
                                lrec.b,
                            );
                            if lrec.is_signed() {
                                nrec.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
                            }
                            stats.constants_folded += 1;
                            return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                        }
                    }
                    BinaryOp::BitAnd => {
                        // P6: Fold redundant `x & mask` when `x` is already proven to have zero
                        // bits outside `mask` (via `UnsignedRange`, `KnownBits`, prior `BitAnd`,
                        // or unsigned zero-extending `Cast(IntToInt)`).
                        let redundant_mask = if out.same_bank_and_scalar_width(ty, out.ty(l)) {
                            let by_fact = match out.fact(l) {
                                ValueFact::UnsignedRange { max, .. } => {
                                    (rc & rc.wrapping_add(1)) == 0 && max <= rc
                                }
                                _ => false,
                            };
                            let by_cast = {
                                let lrec = out.inst(l);
                                lrec.op == Opcode::Cast
                                    && decode_cast(lrec.aux) == CastKind::IntToInt
                                    && out
                                        .scalar_int_info(out.ty(ValueId(lrec.a)))
                                        .is_some_and(|(sb, signed)| {
                                            !signed
                                                && sb > 0
                                                && sb < 64
                                                && (((1u64 << sb) - 1) & !rc) == 0
                                        })
                            };
                            let by_semantic =
                                !kfrc_cfg_ir::PassEnv::get().is_disabled("semantic_lattice_v2")
                                    && if !kfrc_cfg_ir::PassEnv::get()
                                        .is_disabled("semantic_query_wiring")
                                    {
                                        crate::semantic::SemanticQuery::with_block_rel(
                                            out,
                                            &[],
                                            Some(&path_facts.rel),
                                        )
                                        .is_mask_redundant(l, rc, None)
                                    } else {
                                        crate::semantic::seed_value_facts(out, l)
                                            .is_some_and(|sf| sf.is_mask_redundant(rc))
                                    };
                            by_fact || by_cast || by_semantic
                        } else {
                            false
                        };
                        if redundant_mask {
                            stats.constants_folded += 1;
                            return l;
                        }
                        let lrec = out.inst(l);
                        if lrec.op == Opcode::BinOp
                            && decode_binop(lrec.aux) == BinaryOp::BitAnd
                            && let Some(prev_c) = const_scalar_of(out, ValueId(lrec.b))
                        {
                            let combined = prev_c & rc;
                            if combined == prev_c
                                && out.same_bank_and_scalar_width(ty, out.ty(l))
                            {
                                stats.constants_folded += 1;
                                return l;
                            }
                            let mask_val = emit_const_scalar(out, bb, combined, ty, gvn);
                            let nrec = InstRec::new(
                                Opcode::BinOp,
                                AliasDomain::NONE,
                                encode_binop(BinaryOp::BitAnd),
                                lrec.a,
                                mask_val.0,
                            );
                            stats.constants_folded += 1;
                            return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                        }
                    }
                    // Idiom #18: `((x >> k) & 1) == 0 / != 0` -> `(x & (1 << k)) == 0 / != 0`
                    // (for `k < 31` so `isel.rs` fuses into a single `test $(1 << k), x`!).
                    BinaryOp::Eq | BinaryOp::Ne if rc == 0 => {
                        let lrec = out.inst(l);
                        // Wave 6C (`wave6_algebra`): `(a - b) == 0` <=> `a == b`, `(a - b) != 0` <=> `a != b`
                        // for wrapping <=64-bit integer subtraction (eliminates `mov $C; sub; je`).
                        if !kfrc_cfg_ir::PassEnv::get().is_disabled("wave6_algebra")
                            && lrec.op == Opcode::BinOp
                            && !lrec.is_pinned()
                            && matches!(
                                decode_binop(lrec.aux),
                                BinaryOp::Sub | BinaryOp::SubUnchecked
                            )
                            && !matches!(
                                out.types.shape(out.ty(ValueId(lrec.a))),
                                TypeShape::Float { .. }
                            )
                            && out.ty(ValueId(lrec.a)) == out.ty(ValueId(lrec.b))
                            && out.ty(ValueId(lrec.a)) == out.ty(l)
                        {
                            let mut nrec = InstRec::new(
                                Opcode::BinOp,
                                AliasDomain::NONE,
                                encode_binop(op),
                                lrec.a,
                                lrec.b,
                            );
                            if rec.is_signed() {
                                nrec.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
                            }
                            stats.constants_folded += 1;
                            return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                        }
                        if lrec.op == Opcode::BinOp
                            && decode_binop(lrec.aux) == BinaryOp::BitAnd
                            && const_scalar_of(out, ValueId(lrec.b)) == Some(1)
                        {
                            let srec = out.inst(ValueId(lrec.a));
                            if srec.op == Opcode::BinOp
                                && !srec.is_signed()
                                && matches!(
                                    decode_binop(srec.aux),
                                    BinaryOp::Shr | BinaryOp::ShrUnchecked
                                )
                                && let Some(k) = const_scalar_of(out, ValueId(srec.b))
                                && k > 0
                                && k < 31
                            {
                                let x_val = ValueId(srec.a);
                                let x_ty = out.ty(x_val);
                                if out
                                    .scalar_int_info(x_ty)
                                    .is_some_and(|(xb, _)| k < u64::from(xb))
                                {
                                    let bit_mask = emit_const_scalar(out, bb, 1u64 << k, x_ty, gvn);
                                    let masked = emit_gvn_inst(
                                        out,
                                        bb,
                                        InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::BitAnd),
                                            x_val.0,
                                            bit_mask.0,
                                        ),
                                        x_ty,
                                        ValueFact::Unknown,
                                        gvn,
                                        stats,
                                    );
                                    let z_val = emit_const_scalar(out, bb, 0, x_ty, gvn);
                                    let cmp_rec = InstRec::new(
                                        Opcode::BinOp,
                                        AliasDomain::NONE,
                                        encode_binop(op),
                                        masked.0,
                                        z_val.0,
                                    );
                                    stats.constants_folded += 1;
                                    return emit_gvn_inst(out, bb, cmp_rec, ty, fact, gvn, stats);
                                }
                            }
                        }
                        if op == BinaryOp::Ne && is_zero_or_one_val(out, l) {
                            stats.constants_folded += 1;
                            if out.ty(l) == ty {
                                return l;
                            }
                            let lrec = out.inst(l);
                            if lrec.op == Opcode::Cast
                                && decode_cast(lrec.aux) == CastKind::IntToInt
                                && out.ty(ValueId(lrec.a)) == ty
                            {
                                return ValueId(lrec.a);
                            }
                            let nrec = InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                l.0,
                                0,
                            );
                            return emit_gvn_inst(
                                out,
                                bb,
                                nrec,
                                ty,
                                ValueFact::UnsignedRange { min: 0, max: 1 },
                                gvn,
                                stats,
                            );
                        }
                    }
                    BinaryOp::Eq if rc == 1 => {
                        if is_zero_or_one_val(out, l) {
                            stats.constants_folded += 1;
                            if out.ty(l) == ty {
                                return l;
                            }
                            let lrec = out.inst(l);
                            if lrec.op == Opcode::Cast
                                && decode_cast(lrec.aux) == CastKind::IntToInt
                                && out.ty(ValueId(lrec.a)) == ty
                            {
                                return ValueId(lrec.a);
                            }
                            let nrec = InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                l.0,
                                0,
                            );
                            return emit_gvn_inst(
                                out,
                                bb,
                                nrec,
                                ty,
                                ValueFact::UnsignedRange { min: 0, max: 1 },
                                gvn,
                                stats,
                            );
                        }
                    }
                    _ => {}
                }
            }
            if is_int_64 && l == r {
                match op {
                    BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitOrDisjoint => {
                        stats.constants_folded += 1;
                        return l;
                    }
                    _ => {}
                }
            }
            // Engine B / Idiom #7: Unsigned range-check fusion:
            // `(x >= lo) & (x < hi)` -> `(x - lo) < (hi - lo)`
            // `(x >= lo) & (x <= hi)` -> `(x - lo) <= (hi - lo)`!
            if op == BinaryOp::BitAnd && matches!(out.types.shape(ty), TypeShape::Bool) {
                let parse_unsigned_cmp = |v: ValueId| -> Option<(ValueId, BinaryOp, u64, u32)> {
                    let r0 = out.inst(v);
                    if r0.op != Opcode::BinOp || r0.is_signed() {
                        return None;
                    }
                    let cop = decode_binop(r0.aux);
                    let a = ValueId(r0.a);
                    let b = ValueId(r0.b);
                    let (bits, false) = out.scalar_int_info(out.ty(a))? else {
                        return None;
                    };
                    if let Some(c) = const_scalar_of(out, b) {
                        Some((a, cop, c, u32::from(bits)))
                    } else if let Some(c) = const_scalar_of(out, a) {
                        let flipped = match cop {
                            BinaryOp::Lt => BinaryOp::Gt,
                            BinaryOp::Le => BinaryOp::Ge,
                            BinaryOp::Gt => BinaryOp::Lt,
                            BinaryOp::Ge => BinaryOp::Le,
                            _ => return None,
                        };
                        Some((b, flipped, c, u32::from(bits)))
                    } else {
                        None
                    }
                };
                if let (Some((x1, op1, c1, b1)), Some((x2, op2, c2, b2))) =
                    (parse_unsigned_cmp(l), parse_unsigned_cmp(r))
                    && x1 == x2
                    && b1 == b2
                {
                    let lower_upper = if op1 == BinaryOp::Ge && matches!(op2, BinaryOp::Lt | BinaryOp::Le) {
                        Some((c1, op2, c2))
                    } else if op2 == BinaryOp::Ge && matches!(op1, BinaryOp::Lt | BinaryOp::Le) {
                        Some((c2, op1, c1))
                    } else if op1 == BinaryOp::Gt && matches!(op2, BinaryOp::Lt | BinaryOp::Le) && c1 < u64::MAX {
                        Some((c1 + 1, op2, c2))
                    } else if op2 == BinaryOp::Gt && matches!(op1, BinaryOp::Lt | BinaryOp::Le) && c2 < u64::MAX {
                        Some((c2 + 1, op1, c1))
                    } else {
                        None
                    };
                    if let Some((lo, uop, hi)) = lower_upper
                        && let Some(rw) =
                            crate::algebra::simplify_unsigned_range_and(lo, uop, hi, b1)
                    {
                        stats.constants_folded += 1;
                        match rw {
                            crate::algebra::AlgebraRewrite::Const(v) => {
                                return emit_const_scalar(out, bb, v, ty, gvn);
                            }
                            crate::algebra::AlgebraRewrite::RangeSubCmp {
                                sub_const,
                                cmp_op,
                                cmp_const,
                            } => {
                                let x_ty = out.ty(x1);
                                let lo_v = emit_const_scalar(out, bb, sub_const, x_ty, gvn);
                                let diff = emit_gvn_inst(
                                    out,
                                    bb,
                                    InstRec::new(
                                        Opcode::BinOp,
                                        AliasDomain::NONE,
                                        encode_binop(BinaryOp::Sub),
                                        x1.0,
                                        lo_v.0,
                                    ),
                                    x_ty,
                                    ValueFact::Unknown,
                                    gvn,
                                    stats,
                                );
                                let bound_v = emit_const_scalar(out, bb, cmp_const, x_ty, gvn);
                                let cmp_rec = InstRec::new(
                                    Opcode::BinOp,
                                    AliasDomain::NONE,
                                    encode_binop(cmp_op),
                                    diff.0,
                                    bound_v.0,
                                );
                                return emit_gvn_inst(out, bb, cmp_rec, ty, fact, gvn, stats);
                            }
                            _ => {}
                        }
                    }
                }
            }
            if is_int_64 && let Some(lc) = const_scalar_of(out, l) {
                match op {
                    BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::BitOr | BinaryOp::BitXor
                        if lc == 0 =>
                    {
                        stats.constants_folded += 1;
                        return r;
                    }
                    // `0 - x` -> `UnaryOp::Neg(x)` (3B `neg` vs 12B `xor + mov + sub`!)
                    BinaryOp::Sub | BinaryOp::SubUnchecked if lc == 0 => {
                        stats.constants_folded += 1;
                        let nrec = InstRec::new(
                            Opcode::UnaryOp,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_unop(UnaryOp::Neg),
                            r.0,
                            0,
                        );
                        return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                    }
                    BinaryOp::Mul | BinaryOp::MulUnchecked if lc == 1 => {
                        stats.constants_folded += 1;
                        return r;
                    }
                    BinaryOp::Mul | BinaryOp::MulUnchecked | BinaryOp::BitAnd if lc == 0 => {
                        stats.constants_folded += 1;
                        return emit_const_scalar(out, bb, 0, ty, gvn);
                    }
                    _ => {}
                }
            }
            if is_int_64 && l == r {
                match op {
                    BinaryOp::Sub | BinaryOp::SubUnchecked | BinaryOp::BitXor | BinaryOp::Lt
                    | BinaryOp::Gt | BinaryOp::Ne => {
                        stats.constants_folded += 1;
                        return emit_const_scalar(out, bb, 0, ty, gvn);
                    }
                    BinaryOp::Eq | BinaryOp::Le | BinaryOp::Ge => {
                        stats.constants_folded += 1;
                        return emit_const_scalar(out, bb, 1, ty, gvn);
                    }
                    BinaryOp::BitAnd | BinaryOp::BitOr => {
                        stats.constants_folded += 1;
                        return l;
                    }
                    _ => {}
                }
            }
            // A4 (`rust-semantics.md`):
            // - `Offset(p, 0) -> p`
            // - `Eq/Ne(Offset(p, a), Offset(p, b)) -> Eq/Ne(a, b)` ONLY when both have identical base `p`
            //   and known NON-ZERO element stride (`elem_size > 0`, NEVER for ZST `elem_size == 0`!)
            // - `ShlUnchecked(x, s & (bits - 1))` / `ShrUnchecked(x, s & (bits - 1))` -> strip mask
            if op == BinaryOp::Offset {
                if let Some(c2) = const_scalar_of(out, r) {
                    if c2 == 0 {
                        stats.constants_folded += 1;
                        return l;
                    }
                    if !PassEnv::get().is_disabled("add_sub_const_reassoc") {
                        let relax_ptr = !PassEnv::get().is_disabled("reassoc_ptr_cast");
                        let mut cur_l = l;
                        if relax_ptr {
                            for _ in 0..4 {
                                let ir = out.inst(cur_l);
                                if ir.is_dead() {
                                    break;
                                }
                                let is_thin_ptr_cast = ir.op == Opcode::Copy
                                    || (ir.op == Opcode::Cast
                                        && decode_cast(ir.aux) == CastKind::PtrToPtr
                                        && out.types.size_align(out.ty(cur_l)).map(|s| s.size)
                                            == Some(8)
                                        && out
                                            .types
                                            .size_align(out.ty(ValueId(ir.a)))
                                            .map(|s| s.size)
                                            == Some(8));
                                if is_thin_ptr_cast {
                                    cur_l = ValueId(ir.a);
                                } else {
                                    break;
                                }
                            }
                        }
                        let lrec = out.inst(cur_l);
                        let ptr_stride = |p_ty: TyId| -> Option<u64> {
                            match out.types.shape(p_ty) {
                                TypeShape::RawPointer { pointee, .. }
                                | TypeShape::Reference { pointee, .. }
                                | TypeShape::PlaceAddress { pointee } => {
                                    out.types.size_align(*pointee).map(|sa| sa.size)
                                }
                                _ => None,
                            }
                        };
                        if !lrec.is_dead()
                            && lrec.op == Opcode::BinOp
                            && decode_binop(lrec.aux) == BinaryOp::Offset
                            && (if relax_ptr {
                                out.types.size_align(out.ty(cur_l)).map(|s| s.size) == Some(8)
                                    && out.types.size_align(out.ty(ValueId(lrec.a))).map(|s| s.size)
                                        == Some(8)
                                    && out.types.size_align(ty).map(|s| s.size) == Some(8)
                                    && ptr_stride(out.ty(cur_l)).is_some()
                                    && ptr_stride(out.ty(cur_l)) == ptr_stride(ty)
                                    && out.scalar_int_info(out.ty(ValueId(lrec.b)))
                                        == out.scalar_int_info(out.ty(r))
                            } else {
                                out.ty(cur_l) == ty
                                    && out.ty(ValueId(lrec.a)) == ty
                                    && out.ty(ValueId(lrec.b)) == out.ty(r)
                            })
                            && let Some(c1) = const_scalar_of(out, ValueId(lrec.b))
                        {
                            let s1 = c1 as i64;
                            let s2 = c2 as i64;
                            if (s1 == 0 || s2 == 0 || s1.signum() == s2.signum())
                                && let Some(sum) = s1.checked_add(s2)
                            {
                                stats.constants_folded += 1;
                                if sum == 0 {
                                    if out.ty(ValueId(lrec.a)) == ty {
                                        return ValueId(lrec.a);
                                    }
                                    let cast_rec = InstRec::new(
                                        Opcode::Cast,
                                        rec.alias,
                                        kfrc_cfg_ir::ir::encode_cast(CastKind::PtrToPtr),
                                        lrec.a,
                                        0,
                                    );
                                    return emit_gvn_inst(out, bb, cast_rec, ty, fact, gvn, stats);
                                }
                                let sum_v = emit_const_scalar(out, bb, sum as u64, out.ty(r), gvn);
                                let mut nrec = InstRec::new(
                                    Opcode::BinOp,
                                    rec.alias,
                                    encode_binop(BinaryOp::Offset),
                                    lrec.a,
                                    sum_v.0,
                                );
                                nrec.flags = rec.flags;
                                return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                            }
                        }
                    }
                }
            }
            if matches!(op, BinaryOp::Eq | BinaryOp::Ne) {
                let lrec = out.inst(l);
                let rrec = out.inst(r);
                if lrec.op == Opcode::BinOp
                    && rrec.op == Opcode::BinOp
                    && decode_binop(lrec.aux) == BinaryOp::Offset
                    && decode_binop(rrec.aux) == BinaryOp::Offset
                    && lrec.a == rrec.a
                    && out.ty(ValueId(lrec.b)) == out.ty(ValueId(rrec.b))
                {
                    let base_ty = out.ty(ValueId(lrec.a));
                    let elem_size = match out.types.shape(base_ty) {
                        TypeShape::RawPointer { pointee, .. }
                        | TypeShape::Reference { pointee, .. }
                        | TypeShape::PlaceAddress { pointee } => {
                            out.types.size_align(*pointee).map(|sa| sa.size)
                        }
                        _ => None,
                    };
                    // STRICT ZST GUARD: For ZST (`elem_size == 0`), `p.add(1) == p.add(2)` is true;
                    // NEVER fold to `1 == 2`!
                    if elem_size.is_some_and(|sz| sz > 0) {
                        let cmp_rec = InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(op),
                            lrec.b,
                            rrec.b,
                        );
                        stats.constants_folded += 1;
                        return emit_gvn_inst(out, bb, cmp_rec, ty, fact, gvn, stats);
                    }
                }
            }
            if matches!(op, BinaryOp::ShlUnchecked | BinaryOp::ShrUnchecked)
                && let Some((bits, _)) = out.scalar_int_info(ty)
                && bits.is_power_of_two()
            {
                let rrec = out.inst(r);
                if rrec.op == Opcode::BinOp
                    && decode_binop(rrec.aux) == BinaryOp::BitAnd
                    && const_scalar_of(out, ValueId(rrec.b)) == Some(u64::from(bits - 1))
                {
                    let mut nrec = InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        encode_binop(op),
                        l.0,
                        rrec.a,
                    );
                    nrec.flags = rec.flags;
                    stats.constants_folded += 1;
                    return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                }
            }
            // Modular cancellation identities (100% sound in two's-complement integer arithmetic!):
            // `(x + y) - x -> y`, `(y + x) - x -> y`, `x - (x - y) -> y`, `(x - y) + y -> x`!
            // Directly folds `SliceLen(&buf[i..i + 32]) = (i + 32) - i -> 32`, crushing chunk BCE!
            if is_int_64 && matches!(op, BinaryOp::Sub | BinaryOp::SubUnchecked) {
                if let Some(index) = byte_address_difference(out, l, r, ty) {
                    stats.constants_folded += 1;
                    return index;
                }
                let lrec = out.inst(l);
                if lrec.op == Opcode::BinOp
                    && matches!(decode_binop(lrec.aux), BinaryOp::Add | BinaryOp::AddUnchecked)
                {
                    if ValueId(lrec.a) == r {
                        stats.constants_folded += 1;
                        return ValueId(lrec.b);
                    }
                    if ValueId(lrec.b) == r {
                        stats.constants_folded += 1;
                        return ValueId(lrec.a);
                    }
                }
                let rrec = out.inst(r);
                // Adjacent scaled indices: (i + delta) * k - i * k.
                // The distance is constant even if either product wrapped.
                // Keep the original indices for all ordering / bounds tests.
                if lrec.op == Opcode::BinOp && rrec.op == Opcode::BinOp
                    && matches!(decode_binop(lrec.aux), BinaryOp::Mul | BinaryOp::MulUnchecked)
                    && matches!(decode_binop(rrec.aux), BinaryOp::Mul | BinaryOp::MulUnchecked)
                    && lrec.b == rrec.b
                    && let Some((bits, false)) = int_info
                    && [ty, out.ty(l), out.ty(r), out.ty(ValueId(lrec.a)),
                        out.ty(ValueId(rrec.a)), out.ty(ValueId(lrec.b))].iter().all(|&t| {
                        matches!(out.types.shape(t), TypeShape::Int { .. })
                            && out.scalar_int_info(t) == int_info
                    })
                    && let Some(scale) = const_scalar_of(out, ValueId(lrec.b))
                    && let InstRec { op: Opcode::BinOp, a, b, aux, .. } = out.inst(ValueId(lrec.a))
                    && a == rrec.a
                    && matches!(decode_binop(aux), BinaryOp::Add | BinaryOp::AddUnchecked)
                    && let Some(delta) = const_scalar_of(out, ValueId(b))
                {
                    let distance = scale.wrapping_mul(delta) & (u64::MAX >> (64 - bits));
                    stats.constants_folded += 1;
                    return emit_const_scalar(out, bb, distance, ty, gvn);
                }
                if rrec.op == Opcode::BinOp
                    && matches!(decode_binop(rrec.aux), BinaryOp::Sub | BinaryOp::SubUnchecked)
                    && ValueId(rrec.a) == l
                {
                    stats.constants_folded += 1;
                    return ValueId(rrec.b);
                }
            } else if is_int_64 && matches!(op, BinaryOp::Add | BinaryOp::AddUnchecked) {
                let lrec = out.inst(l);
                if lrec.op == Opcode::BinOp
                    && matches!(decode_binop(lrec.aux), BinaryOp::Sub | BinaryOp::SubUnchecked)
                    && ValueId(lrec.b) == r
                {
                    stats.constants_folded += 1;
                    return ValueId(lrec.a);
                }
                let rrec = out.inst(r);
                if rrec.op == Opcode::BinOp
                    && matches!(decode_binop(rrec.aux), BinaryOp::Sub | BinaryOp::SubUnchecked)
                    && ValueId(rrec.b) == l
                {
                    stats.constants_folded += 1;
                    return ValueId(rrec.a);
                }
            }

            // Canonicalize constants to the RHS so ISel always folds immediates (`cmp $imm, %reg`,
            // `add $imm, %reg`, `and $imm, %reg`), including flipping ordered comparisons!
            let l_is_const = const_scalar_of(out, l).is_some();
            let r_is_const = const_scalar_of(out, r).is_some();
            let (final_op, ca, cb) = if l_is_const && !r_is_const {
                match op {
                    BinaryOp::Lt => (BinaryOp::Gt, r, l),
                    BinaryOp::Le => (BinaryOp::Ge, r, l),
                    BinaryOp::Gt => (BinaryOp::Lt, r, l),
                    BinaryOp::Ge => (BinaryOp::Le, r, l),
                    _ if is_commutative(op) => (op, r, l),
                    _ => (op, l, r),
                }
            } else if is_commutative(op) && !r_is_const && l.0 > r.0 {
                (op, r, l)
            } else {
                (op, l, r)
            };
            if matches!(
                final_op,
                BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
            ) && let Some(b_res) = path_facts.eval_cmp(out, final_op, rec.is_signed(), ca, cb)
            {
                stats.constants_folded += 1;
                return emit_const_scalar(out, bb, u64::from(b_res), ty, gvn);
            }
            let mut nrec = InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(final_op),
                ca.0,
                cb.0,
            );
            nrec.flags = rec.flags;
            let fact = if final_op == BinaryOp::Sub && !rec.is_signed()
                && fact == ValueFact::Unknown
                && matches!(out.types.shape(ty), TypeShape::Int { signed: false, .. })
                && is_int_64
            {
                path_facts.sub_range(out, ca, cb).unwrap_or(fact)
            } else {
                fact
            };
            if nrec.is_pinned() {
                out.append_inst(bb, nrec, ty, fact)
            } else {
                emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats)
            }
        }

        Opcode::UnaryOp => {
            let x = resolve_val(val_map, ValueId(rec.a));
            let uop = decode_unop(rec.aux);
            if let Some(xc) = const_scalar_of(out, x)
                && let Some(res) =
                    kfrc_cfg_ir::eval::eval_unop_typed(uop, xc, out.types.shape(ty))
            {
                stats.constants_folded += 1;
                return emit_const_scalar(out, bb, res, ty, gvn);
            }
            if !kfrc_cfg_ir::PassEnv::get().is_disabled("wave6_algebra") {
                let xrec = out.inst(x);
                // Double negation/complement: `!!x -> x` (bool/int), `--x -> x` (int).
                if xrec.op == Opcode::UnaryOp
                    && decode_unop(xrec.aux) == uop
                    && matches!(uop, UnaryOp::Not | UnaryOp::Neg)
                    && !matches!(out.types.shape(ty), TypeShape::Float { .. })
                    && out.ty(ValueId(xrec.a)) == ty
                {
                    stats.constants_folded += 1;
                    return ValueId(xrec.a);
                }
                // `!(a cmp b)` -> `a inv_cmp b` for non-float integer/pointer/bool comparisons
                // (eliminates `setcc + movzbl + xor $1 + jz` across all of Rust!).
                if uop == UnaryOp::Not
                    && matches!(out.types.shape(ty), TypeShape::Bool)
                    && xrec.op == Opcode::BinOp
                    && !xrec.is_pinned()
                    && !matches!(
                        out.types.shape(out.ty(ValueId(xrec.a))),
                        TypeShape::Float { .. }
                    )
                    && let Some(inv_op) = match decode_binop(xrec.aux) {
                        BinaryOp::Eq => Some(BinaryOp::Ne),
                        BinaryOp::Ne => Some(BinaryOp::Eq),
                        BinaryOp::Lt => Some(BinaryOp::Ge),
                        BinaryOp::Le => Some(BinaryOp::Gt),
                        BinaryOp::Gt => Some(BinaryOp::Le),
                        BinaryOp::Ge => Some(BinaryOp::Lt),
                        _ => None,
                    }
                {
                    let mut nrec = InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        encode_binop(inv_op),
                        xrec.a,
                        xrec.b,
                    );
                    if xrec.is_signed() {
                        nrec.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
                    }
                    stats.constants_folded += 1;
                    return emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats);
                }
            }
            let nrec = InstRec::new(Opcode::UnaryOp, AliasDomain::NONE, rec.aux, x.0, 0);
            emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats)
        }

        Opcode::Select => {
            let c = resolve_val(val_map, ValueId(rec.aux));
            let t = resolve_val(val_map, ValueId(rec.a));
            let e = resolve_val(val_map, ValueId(rec.b));
            if t == e {
                stats.constants_folded += 1;
                return t;
            }
            if let Some(cv) = const_scalar_of(out, c) {
                stats.constants_folded += 1;
                return if cv != 0 { t } else { e };
            }
            // Collapse Rust `NonNull::new(raw)` niche select:
            // 1. `Select(Ne(x, 0), x, 0) -> x` and `Select(Eq(x, 0), 0, x) -> x`.
            // 2. Direct truthy condition `Select(c, t, 0) -> t` when `c` and `t` strip through
            //    width-preserving `Copy`/`Cast(PtrToPtr|Transmute)` to the exact same value `x`
            //    (e.g. `v13 = PtrToPtr(v12); v14 = Transmute(v12); select(v14, v13, 0) -> v13`)!
            let strip_ptr_copy = |mut v: ValueId| -> ValueId {
                for _ in 0..4 {
                    let r = out.inst(v);
                    if r.is_dead() {
                        break;
                    }
                    if r.op == Opcode::Copy
                        || (r.op == Opcode::Cast
                            && matches!(
                                decode_cast(r.aux),
                                CastKind::PtrToPtr | CastKind::Transmute
                            )
                            && out.same_bank_and_scalar_width(out.ty(v), out.ty(ValueId(r.a))))
                    {
                        v = ValueId(r.a);
                    } else {
                        break;
                    }
                }
                v
            };
            if const_scalar_of(out, e) == Some(0)
                && strip_ptr_copy(c) == strip_ptr_copy(t)
                && out.same_bank_and_scalar_width(ty, out.ty(t))
            {
                stats.constants_folded += 1;
                if out.ty(t) == ty {
                    return t;
                }
                let nrec = InstRec::new(
                    Opcode::Cast,
                    out.inst(t).alias,
                    kfrc_cfg_ir::ir::encode_cast(CastKind::PtrToPtr),
                    t.0,
                    0,
                );
                return out.append_inst(bb, nrec, ty, out.fact(t));
            }
            let crec = out.inst(c);
            if !crec.is_dead() && crec.op == Opcode::BinOp {
                let bop = decode_binop(crec.aux);
                let ca = ValueId(crec.a);
                let cb = ValueId(crec.b);
                let compared_to_zero = if const_scalar_of(out, cb) == Some(0) {
                    Some(ca)
                } else if const_scalar_of(out, ca) == Some(0) {
                    Some(cb)
                } else {
                    None
                };
                if let Some(x) = compared_to_zero {
                    let rx = strip_ptr_copy(x);
                    if bop == BinaryOp::Ne
                        && strip_ptr_copy(t) == rx
                        && const_scalar_of(out, e) == Some(0)
                        && out.same_bank_and_scalar_width(ty, out.ty(t))
                    {
                        stats.constants_folded += 1;
                        return t;
                    }
                    if bop == BinaryOp::Eq
                        && strip_ptr_copy(e) == rx
                        && const_scalar_of(out, t) == Some(0)
                        && out.same_bank_and_scalar_width(ty, out.ty(e))
                    {
                        stats.constants_folded += 1;
                        return e;
                    }
                }
            }
            // Fold `Select(bool_c, 1, 0) -> bool_c` and `Select(bool_c, 0, 1) -> !bool_c`!
            // L3: Require scalar integer/bool result type (never Cast(IntToInt) to Float!)
            // and never invert IEEE-754 float comparisons (NaN breaks `!(a < b) == (a >= b)`).
            let dst_is_int_or_bool = out.scalar_int_info(ty).is_some()
                || matches!(out.types.shape(ty), TypeShape::Bool);
            if dst_is_int_or_bool
                && is_zero_or_one_val(out, c)
                && let (Some(tc), Some(ec)) = (const_scalar_of(out, t), const_scalar_of(out, e))
            {
                if tc == 1 && ec == 0 {
                    stats.constants_folded += 1;
                    if out.ty(c) == ty {
                        return c;
                    }
                    let nrec = InstRec::new(
                        Opcode::Cast,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                        c.0,
                        0,
                    );
                    return emit_gvn_inst(out, bb, nrec, ty, ValueFact::UnsignedRange { min: 0, max: 1 }, gvn, stats);
                }
                if tc == 0 && ec == 1 {
                    let crec = out.inst(c);
                    let cmp_is_float = crec.op == Opcode::BinOp
                        && matches!(out.types.shape(out.ty(ValueId(crec.a))), TypeShape::Float { .. });
                    if crec.op == Opcode::BinOp
                        && !cmp_is_float
                        && let Some(inv_op) = match decode_binop(crec.aux) {
                            BinaryOp::Eq => Some(BinaryOp::Ne),
                            BinaryOp::Ne => Some(BinaryOp::Eq),
                            BinaryOp::Lt => Some(BinaryOp::Ge),
                            BinaryOp::Le => Some(BinaryOp::Gt),
                            BinaryOp::Gt => Some(BinaryOp::Le),
                            BinaryOp::Ge => Some(BinaryOp::Lt),
                            _ => None,
                        }
                    {
                        let bool_ty = out.types.intern(
                            kfrc_body::TypeShape::Bool,
                            Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
                        );
                        let mut inv = InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(inv_op),
                            crec.a,
                            crec.b,
                        );
                        if crec.is_signed() {
                            inv.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
                        }
                        let inv_v = emit_gvn_inst(
                            out,
                            bb,
                            inv,
                            bool_ty,
                            ValueFact::UnsignedRange { min: 0, max: 1 },
                            gvn,
                            stats,
                        );
                        stats.constants_folded += 1;
                        if bool_ty == ty {
                            return inv_v;
                        }
                        let nrec = InstRec::new(
                            Opcode::Cast,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                            inv_v.0,
                            0,
                        );
                        return emit_gvn_inst(
                            out,
                            bb,
                            nrec,
                            ty,
                            ValueFact::UnsignedRange { min: 0, max: 1 },
                            gvn,
                            stats,
                        );
                    }
                }
            }
            let nrec = InstRec::new(Opcode::Select, AliasDomain::NONE, c.0, t.0, e.0);
            emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats)
        }

        // --- Alias-Domain Memory Forwarding & Clobbering ---
        Opcode::Load => {
            let addr = resolve_val(val_map, ValueId(rec.a));
            if let Some(folded) = try_fold_rodata_load(out, bb, addr, rec.aux, ty, gvn, stats) {
                return folded;
            }
            let (norm_base, norm_off) = normalize_mem_base_off(out, addr, rec.aux);
            let key = MemLocKey {
                base: norm_base,
                offset: norm_off,
                ty: ty.0,
            };
            if let Some(cached) = mem_cache.get(&key) {
                stats.loads_forwarded += 1;
                return cached.val;
            }
            // Stage 2b: Same-width Bank-1 `TypeShape::Simd` bit-compatible forwarding
            // (e.g. store `__m256i`, load `i8x32` at the exact same `(norm_base, norm_off)`).
            if let Some(bits) = out.vec_width_bits(ty) {
                if let Some(cval) = mem_cache.iter().find_map(|(ckey, cached)| {
                    (ckey.base == norm_base
                        && ckey.offset == norm_off
                        && out.vec_width_bits(out.ty(cached.val)) == Some(bits))
                    .then_some(cached.val)
                }) {
                    stats.loads_forwarded += 1;
                    if out.ty(cval) == ty {
                        return cval;
                    }
                    let nrec = InstRec::new(
                        Opcode::Cast,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_cast(CastKind::Transmute),
                        cval.0,
                        0,
                    );
                    return emit_gvn_inst(out, bb, nrec, ty, ValueFact::Unknown, gvn, stats);
                }
            }
            // Stage 2c: Vector-to-scalar Lane-0 forwarding (`Store(Vec128/Vec256) -> Load(scalar at +0)`).
            // Eliminates XMM -> stack -> GPR/float STLF stalls (e.g. `half` F16C transmute extract).
            let is_extractable_scalar = out
                .scalar_int_info(ty)
                .is_some_and(|(bits, _)| bits <= 64)
                || matches!(out.types.shape(ty), TypeShape::Float { bits: 32 | 64 });
            if is_extractable_scalar {
                let has_avx2 = out.target_features.has_avx2();
                if let Some(cval) = mem_cache.iter().find_map(|(ckey, cached)| {
                    (ckey.base == norm_base
                        && ckey.offset == norm_off
                        && match out.vec_width_bits(out.ty(cached.val)) {
                            Some(128) => true,
                            Some(256) => has_avx2,
                            _ => false,
                        })
                    .then_some(cached.val)
                }) {
                    stats.loads_forwarded += 1;
                    let crec = out.inst(cval);
                    if crec.op == Opcode::VecUnary
                        && kfrc_cfg_ir::ir::decode_simd_op(crec.aux)
                            == kfrc_body::Simd128Op::ScalarToVecZero
                        && out.ty(ValueId(crec.a)) == ty
                    {
                        return ValueId(crec.a);
                    }
                    let nrec = InstRec::new(
                        Opcode::VecUnary,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_simd_op(kfrc_body::Simd128Op::ExtractLane0),
                        cval.0,
                        0,
                    );
                    return emit_gvn_inst(out, bb, nrec, ty, ValueFact::Unknown, gvn, stats);
                }
            }
            // Sub-word & width-combining load forwarding (little-endian x86-64):
            // 1) Extract narrow scalar (`1/2/4`B) from wider cached constant OR non-constant scalar
            //    store at the same normalized base (with zero-cost unpacking of `lo32 | (hi32 << 32)`!).
            // 2) Combine two contiguous cached 4-byte scalar stores into an 8-byte load
            //    (`zext(lo32) | (zext(hi32) << 32)`), eliminating 20-cycle STLF stalls on `[u32; 4]`
            //    copies (e.g. `adler2::U32X4`)!
            if let Some((bits, _is_signed)) = out.scalar_int_info(ty)
                && bits <= 64
            {
                let load_bytes = bits.div_ceil(8) as u32;
                let mut found_const: Option<u64> = None;
                let mut found_same_size: Option<ValueId> = None;
                let mut found_wider: Option<(ValueId, u32)> = None;
                let mut checked_result = None;
                for (ckey, cached) in mem_cache.iter() {
                    if ckey.base == norm_base && ckey.offset <= norm_off {
                        // A load of the arithmetic field from a cached overflow tuple
                        // only needs the wrapping result. Leave the tuple and any flag
                        // consumers intact; DCE removes them if this was the last use.
                        let checked = out.inst(cached.val);
                        if checked.op == Opcode::CheckedBinOp
                            && out.ty(ValueId(checked.a)) == ty
                            && out.ty(ValueId(checked.b)) == ty
                            && let Some(field) = out.types.field(out.ty(cached.val), None, 0)
                            && field.ty == ty
                            && u64::from(norm_off - ckey.offset) == field.offset
                        {
                            let op = match decode_binop(checked.aux) {
                                BinaryOp::AddWithOverflow => Some(BinaryOp::Add),
                                BinaryOp::SubWithOverflow => Some(BinaryOp::Sub),
                                BinaryOp::MulWithOverflow => Some(BinaryOp::Mul),
                                _ => None,
                            };
                            if let Some(op) = op {
                                checked_result = Some(InstRec::binop(
                                    op, checked.is_signed(), checked.a, checked.b,
                                ));
                                break;
                            }
                        }
                        let c_bytes = kfrc_cfg_ir::summary::mem_access_bytes(out, TyId(ckey.ty));
                        // A niche may be written as u64 and inspected as usize
                        // by drop glue. Forward the exact bits across integer
                        // types, never through a pointer or a wider aggregate.
                        if ckey.offset == norm_off && bits == 64 && c_bytes == 8 && !rec.is_pinned()
                            && matches!(out.types.shape(ty), TypeShape::Int { .. })
                            && matches!(out.types.shape(out.ty(cached.val)), TypeShape::Int { width, .. } if width.bits(64) == 64)
                            && let Some(cval) = const_scalar_of(out, cached.val)
                        {
                            found_const = Some(cval);
                            break;
                        }
                        if ckey.offset == norm_off
                            && c_bytes == load_bytes
                            && c_bytes <= 4
                            && (out
                                .scalar_int_info(out.ty(cached.val))
                                .is_some_and(|(cb, _)| cb == bits)
                                || (c_bytes == 1
                                    && out.types.enum_layout(out.ty(cached.val)).is_some()
                                    && !matches!(
                                        out.inst(cached.val).op,
                                        Opcode::MakeAggregate | Opcode::MakeVariant
                                    )))
                        {
                            if let Some(cval) = const_scalar_of(out, cached.val) {
                                let mask = if bits == 64 {
                                    u64::MAX
                                } else {
                                    (1u64 << bits) - 1
                                };
                                found_const = Some(cval & mask);
                                break;
                            } else if found_same_size.is_none() {
                                found_same_size = Some(cached.val);
                            }
                        } else if c_bytes > load_bytes
                            && c_bytes <= 8
                            && norm_off.saturating_add(load_bytes)
                                <= ckey.offset.saturating_add(c_bytes)
                        {
                            let shift = (norm_off - ckey.offset) * 8;
                            if let Some(cval) = const_scalar_of(out, cached.val) {
                                let mask = if bits == 64 {
                                    u64::MAX
                                } else {
                                    (1u64 << bits) - 1
                                };
                                found_const = Some((cval >> shift) & mask);
                                break;
                            } else if found_wider.is_none()
                                && out
                                    .scalar_int_info(out.ty(cached.val))
                                    .is_some_and(|(cb, _)| cb <= 64)
                            {
                                found_wider = Some((cached.val, shift));
                            }
                        }
                    }
                }
                if let Some(rec) = checked_result {
                    stats.loads_forwarded += 1;
                    return emit_gvn_inst(out, bb, rec, ty, ValueFact::Unknown, gvn, stats);
                }
                if let Some(val) = found_const {
                    stats.loads_forwarded += 1;
                    stats.constants_folded += 1;
                    return emit_const_scalar(out, bb, val, ty, gvn);
                }
                if let Some(sval) = found_same_size {
                    stats.loads_forwarded += 1;
                    let cast_rec = InstRec::new(
                        Opcode::Cast,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                        sval.0,
                        0,
                    );
                    return emit_gvn_inst(out, bb, cast_rec, ty, ValueFact::Unknown, gvn, stats);
                }
                if let Some((wval, shift)) = found_wider {
                    // Zero-cost direct unpack of our own `BitOr(zext(lo32), Shl(zext(hi32), 32))`!
                    if load_bytes == 4 && (shift == 0 || shift == 32) {
                        let wrec = out.inst(wval);
                        if wrec.op == Opcode::BinOp
                            && matches!(
                                decode_binop(wrec.aux),
                                BinaryOp::BitOr | BinaryOp::BitOrDisjoint
                            )
                        {
                            let a_id = ValueId(wrec.a);
                            let b_id = ValueId(wrec.b);
                            let unpack_u32 = |v: ValueId| -> Option<ValueId> {
                                let r = out.inst(v);
                                if r.op == Opcode::Cast && decode_cast(r.aux) == CastKind::IntToInt {
                                    let inner = ValueId(r.a);
                                    if out.scalar_int_info(out.ty(inner)) == Some((32, false)) {
                                        return Some(inner);
                                    }
                                }
                                None
                            };
                            let unpack_hi32 = |v: ValueId| -> Option<ValueId> {
                                let r = out.inst(v);
                                if r.op == Opcode::BinOp
                                    && decode_binop(r.aux) == BinaryOp::Shl
                                    && const_scalar_of(out, ValueId(r.b)) == Some(32)
                                {
                                    return unpack_u32(ValueId(r.a));
                                }
                                None
                            };
                            if let (Some(lo32), Some(hi32)) = (unpack_u32(a_id), unpack_hi32(b_id)) {
                                let picked = if shift == 0 { lo32 } else { hi32 };
                                stats.loads_forwarded += 1;
                                if out.ty(picked) == ty {
                                    return picked;
                                }
                                let crec = InstRec::new(
                                    Opcode::Cast,
                                    AliasDomain::NONE,
                                    kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                    picked.0,
                                    0,
                                );
                                return emit_gvn_inst(out, bb, crec, ty, fact, gvn, stats);
                            }
                        }
                    }
                    // General sub-word shift+truncate in registers (`(wval >> shift) as ty`).
                    let shifted = if shift == 0 {
                        wval
                    } else {
                        let u64_ty = out.types.intern(
                            TypeShape::Int {
                                width: kfrc_body::IntegerWidth::W64,
                                signed: false,
                            },
                            Some(kfrc_body::SizeAlign { size: 8, align: 8 }),
                        );
                        let src_u64 = if out.scalar_int_info(out.ty(wval)) == Some((64, false)) {
                            wval
                        } else {
                            let zrec = InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                wval.0,
                                0,
                            );
                            emit_gvn_inst(out, bb, zrec, u64_ty, ValueFact::Unknown, gvn, stats)
                        };
                        let sh_c = emit_const_scalar(out, bb, u64::from(shift), u64_ty, gvn);
                        let srec = InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(BinaryOp::Shr),
                            src_u64.0,
                            sh_c.0,
                        );
                        emit_gvn_inst(out, bb, srec, u64_ty, ValueFact::Unknown, gvn, stats)
                    };
                    let crec = InstRec::new(
                        Opcode::Cast,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                        shifted.0,
                        0,
                    );
                    stats.loads_forwarded += 1;
                    return emit_gvn_inst(out, bb, crec, ty, fact, gvn, stats);
                }
                // Width-combining 8B load from two contiguous cached 4B scalar stores!
                if load_bytes == 8 {
                    let mut lo4: Option<ValueId> = None;
                    let mut hi4: Option<ValueId> = None;
                    for (ckey, cached) in mem_cache.iter() {
                        if ckey.base == norm_base
                            && kfrc_cfg_ir::summary::mem_access_bytes(out, TyId(ckey.ty)) == 4
                            && out
                                .scalar_int_info(out.ty(cached.val))
                                .is_some_and(|(cb, _)| cb == 32)
                        {
                            if ckey.offset == norm_off {
                                lo4 = Some(cached.val);
                            } else if ckey.offset == norm_off.saturating_add(4) {
                                hi4 = Some(cached.val);
                            }
                        }
                    }
                    if let (Some(l4), Some(h4)) = (lo4, hi4) {
                        let u32_ty = out.types.intern(
                            TypeShape::Int {
                                width: kfrc_body::IntegerWidth::W32,
                                signed: false,
                            },
                            Some(kfrc_body::SizeAlign { size: 4, align: 4 }),
                        );
                        let u64_ty = out.types.intern(
                            TypeShape::Int {
                                width: kfrc_body::IntegerWidth::W64,
                                signed: false,
                            },
                            Some(kfrc_body::SizeAlign { size: 8, align: 8 }),
                        );
                        let lu32 = if out.scalar_int_info(out.ty(l4)) == Some((32, false)) {
                            l4
                        } else {
                            let r = InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                l4.0,
                                0,
                            );
                            emit_gvn_inst(out, bb, r, u32_ty, ValueFact::Unknown, gvn, stats)
                        };
                        let hu32 = if out.scalar_int_info(out.ty(h4)) == Some((32, false)) {
                            h4
                        } else {
                            let r = InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                h4.0,
                                0,
                            );
                            emit_gvn_inst(out, bb, r, u32_ty, ValueFact::Unknown, gvn, stats)
                        };
                        let lo64 = emit_gvn_inst(
                            out,
                            bb,
                            InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                lu32.0,
                                0,
                            ),
                            u64_ty,
                            ValueFact::Unknown,
                            gvn,
                            stats,
                        );
                        let hi64 = emit_gvn_inst(
                            out,
                            bb,
                            InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                hu32.0,
                                0,
                            ),
                            u64_ty,
                            ValueFact::Unknown,
                            gvn,
                            stats,
                        );
                        let c32 = emit_const_scalar(out, bb, 32, u64_ty, gvn);
                        let hi_sh = emit_gvn_inst(
                            out,
                            bb,
                            InstRec::new(
                                Opcode::BinOp,
                                AliasDomain::NONE,
                                encode_binop(BinaryOp::Shl),
                                hi64.0,
                                c32.0,
                            ),
                            u64_ty,
                            ValueFact::Unknown,
                            gvn,
                            stats,
                        );
                        let combined = emit_gvn_inst(
                            out,
                            bb,
                            InstRec::new(
                                Opcode::BinOp,
                                AliasDomain::NONE,
                                encode_binop(BinaryOp::BitOr),
                                lo64.0,
                                hi_sh.0,
                            ),
                            ty,
                            fact,
                            gvn,
                            stats,
                        );
                        stats.loads_forwarded += 1;
                        return combined;
                    }
                }
            }
            let addr_dom = out.value_ptr_alias(addr);
            let is_protected_frozen = rec.alias.is_frozen_or_const()
                && rec.alias != AliasDomain::READONLY_CONST
                && !kfrc_cfg_ir::PassEnv::get().is_disabled("field_level_freeze")
                && ((out.protected_frozen_mask & (1u64 << (rec.alias.0 - 128))) != 0);
            let reader_dom =
                if rec.alias == AliasDomain::READONLY_CONST || reads_literal_storage(out, addr) {
                    AliasDomain::READONLY_CONST
                } else if is_protected_frozen {
                    rec.alias
                } else if rec.alias.is_none()
                    || addr_dom == AliasDomain::SHARED_UNKNOWN
                    || out.inst(addr).op == Opcode::Load
                {
                    AliasDomain::SHARED_UNKNOWN
                } else {
                    rec.alias
                };
            let load_fact = if fact != ValueFact::Unknown {
                fact
            } else {
                type_value_fact(out, ty)
            };
            let nrec = InstRec::new(Opcode::Load, reader_dom, rec.aux, addr.0, 0);
            let loaded = out.append_inst(bb, nrec, ty, load_fact);
            mem_cache.insert(
                key,
                CachedMemVal {
                    val: loaded,
                    domain: reader_dom,
                },
            );
            loaded
        }

        Opcode::Store => {
            let addr = resolve_val(val_map, ValueId(rec.a));
            let val = resolve_val(val_map, ValueId(rec.b));
            // Storing a pointer value into memory escapes its pointed-to domain!
            cur_escape.mark_escaped(out.value_ptr_alias(val));
            let addr_dom = out.value_ptr_alias(addr);
            let writer_dom = if rec.alias.is_none()
                || addr_dom == AliasDomain::SHARED_UNKNOWN
                || out.inst(addr).op == Opcode::Load
            {
                AliasDomain::SHARED_UNKNOWN
            } else {
                rec.alias
            };
            let (norm_base, norm_off) = normalize_mem_base_off(out, addr, rec.aux);
            let w_bytes = kfrc_cfg_ir::summary::mem_access_bytes(out, out.ty(val));
            // O(1) per-entry invalidation using static Rust alias domains + flow-sensitive escape,
            // preserving provably disjoint field offsets on the exact same base pointer!
            mem_cache.retain(|ckey, cached| {
                if ckey.base == norm_base && w_bytes > 0 {
                    let c_bytes = kfrc_cfg_ir::summary::mem_access_bytes(out, TyId(ckey.ty));
                    if c_bytes > 0 {
                        let w_start = u64::from(norm_off);
                        let w_end = w_start + u64::from(w_bytes);
                        let c_start = u64::from(ckey.offset);
                        let c_end = c_start + u64::from(c_bytes);
                        return w_end <= c_start || c_end <= w_start;
                    }
                }
                !write_may_clobber_read(writer_dom, cached.domain, *cur_escape)
                    && (addr_dom.is_none()
                        || addr_dom == writer_dom
                        || !write_may_clobber_read(addr_dom, cached.domain, *cur_escape))
            });
            let key = MemLocKey {
                base: norm_base,
                offset: norm_off,
                ty: out.ty(val).0,
            };
            mem_cache.insert(
                key,
                CachedMemVal {
                    val,
                    domain: writer_dom,
                },
            );
            let nrec = InstRec::new(Opcode::Store, writer_dom, rec.aux, addr.0, val.0);
            out.append_inst(bb, nrec, ty, fact)
        }

        Opcode::Escape => {
            let ptr = resolve_val(val_map, ValueId(rec.a));
            cur_escape.mark_escaped(rec.alias);
            cur_escape.mark_escaped(out.value_ptr_alias(ptr));
            let nrec = InstRec::new(Opcode::Escape, rec.alias, rec.aux, ptr.0, 0);
            out.append_inst(bb, nrec, ty, fact)
        }

        Opcode::BoundsCheck => {
            let idx = path_facts.subst_const(out, bb, resolve_val(val_map, ValueId(rec.a)), gvn);
            let len = path_facts.subst_const(out, bb, resolve_val(val_map, ValueId(rec.b)), gvn);
            if let (Some(ic), Some(lc)) = (const_scalar_of(out, idx), const_scalar_of(out, len))
                && ic < lc
            {
                stats.constants_folded += 1;
                return emit_const_scalar(out, bb, 0, ty, gvn);
            }
            if !kfrc_cfg_ir::PassEnv::get().is_disabled("assume_dom_bce")
                && path_facts.proves_u_lt_from_assume(out, idx, len)
            {
                stats.constants_folded += 1;
                return emit_const_scalar(out, bb, 0, ty, gvn);
            }
            out.append_inst(
                bb,
                InstRec::new(Opcode::BoundsCheck, AliasDomain::NONE, 0, idx.0, len.0),
                ty,
                fact,
            )
        }

        Opcode::VecUnary => {
            let mut src = resolve_val(val_map, ValueId(rec.a));
            let sop = kfrc_cfg_ir::ir::decode_simd_op(rec.aux);
            if sop == kfrc_body::Simd128Op::ExtractLane0 {
                let srec = out.inst(src);
                if srec.op == Opcode::VecUnary
                    && kfrc_cfg_ir::ir::decode_simd_op(srec.aux)
                        == kfrc_body::Simd128Op::ScalarToVecZero
                    && out.ty(ValueId(srec.a)) == ty
                {
                    stats.constants_folded += 1;
                    return ValueId(srec.a);
                }
                if srec.op == Opcode::Const {
                    match out.consts.get(srec.aux as usize) {
                        Some(ConstData::VecZero) => {
                            stats.constants_folded += 1;
                            return emit_const_scalar(out, bb, 0, ty, gvn);
                        }
                        Some(&ConstData::Scalar(c))
                            if out.scalar_int_info(ty).is_some_and(|(b, _)| b <= 64) =>
                        {
                            let (bits, _) = out.scalar_int_info(ty).unwrap();
                            let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
                            stats.constants_folded += 1;
                            return emit_const_scalar(out, bb, (c as u64) & mask, ty, gvn);
                        }
                        _ => {}
                    }
                }
            } else if sop == kfrc_body::Simd128Op::ScalarToVecZero {
                let srec = out.inst(src);
                if srec.op == Opcode::Const
                    && matches!(out.consts.get(srec.aux as usize), Some(ConstData::Scalar(0)))
                {
                    let zcid = out.add_const(ConstData::VecZero);
                    stats.constants_folded += 1;
                    return out.append_inst(
                        bb,
                        InstRec::new(Opcode::Const, AliasDomain::NONE, zcid.0, 0, 0),
                        ty,
                        ValueFact::Unknown,
                    );
                }
            }
            // Algebraic fold (all widths 128/256/512): `Bitmask8(CmpLtS8(x, 0))` /
            // `Bitmask8(CmpGtS8(0, x))` -> `Bitmask8(x)`!
            if sop == kfrc_body::Simd128Op::Bitmask8 {
                let mut cur = src;
                for _ in 0..4 {
                    let cr = out.inst(cur);
                    if cr.op == Opcode::Copy
                        || (cr.op == Opcode::Cast
                            && matches!(
                                decode_cast(cr.aux),
                                CastKind::Transmute | CastKind::PtrToPtr
                            ))
                    {
                        cur = ValueId(cr.a);
                    } else {
                        break;
                    }
                }
                let is_zero_rodata_ptr = |f: &Function, mut addr: ValueId, req_bytes: usize| -> bool {
                    let mut total_off: i64 = 0;
                    for _ in 0..6 {
                        if !addr.is_valid() || addr.index() >= f.num_insts() {
                            return false;
                        }
                        let r = f.inst(addr);
                        match r.op {
                            Opcode::Copy => addr = ValueId(r.a),
                            Opcode::Cast
                                if matches!(
                                    decode_cast(r.aux),
                                    CastKind::PtrToPtr | CastKind::Transmute
                                ) =>
                            {
                                addr = ValueId(r.a);
                            }
                            Opcode::FieldAddr => {
                                total_off = total_off.saturating_add(i64::from(r.aux));
                                addr = ValueId(r.a);
                            }
                            Opcode::SymbolAddr => {
                                let Some(sym) = f.symbols.get(r.aux as usize) else {
                                    return false;
                                };
                                if total_off < 0 {
                                    return false;
                                }
                                let off = total_off as usize;
                                return f.data_objects.iter().any(|o| {
                                    o.symbol == *sym
                                        && !o.writable
                                        && !o.thread_local
                                        && o.relocations.is_empty()
                                        && off.checked_add(req_bytes).is_some_and(|end| {
                                            end <= o.bytes.len()
                                                && o.bytes[off..end].iter().all(|&b| b == 0)
                                        })
                                });
                            }
                            Opcode::Const => {
                                let Some(&ConstData::SymbolAddress { symbol, addend }) =
                                    f.consts.get(r.aux as usize)
                                else {
                                    return false;
                                };
                                let Some(sym) = f.symbols.get(symbol.index()) else {
                                    return false;
                                };
                                let off_i64 = total_off.saturating_add(addend);
                                if off_i64 < 0 {
                                    return false;
                                }
                                let off = off_i64 as usize;
                                return f.data_objects.iter().any(|o| {
                                    o.symbol == *sym
                                        && !o.writable
                                        && !o.thread_local
                                        && o.relocations.is_empty()
                                        && off.checked_add(req_bytes).is_some_and(|end| {
                                            end <= o.bytes.len()
                                                && o.bytes[off..end].iter().all(|&b| b == 0)
                                        })
                                });
                            }
                            _ => return false,
                        }
                    }
                    false
                };
                let is_zero_vec = |out: &Function, mut v: ValueId| -> bool {
                    for _ in 0..4 {
                        let vr = out.inst(v);
                        match vr.op {
                            Opcode::Copy => v = ValueId(vr.a),
                            Opcode::Cast
                                if matches!(
                                    decode_cast(vr.aux),
                                    CastKind::Transmute | CastKind::PtrToPtr
                                ) =>
                            {
                                v = ValueId(vr.a);
                            }
                            Opcode::Const => {
                                return matches!(
                                    out.consts.get(vr.aux as usize),
                                    Some(ConstData::VecZero | ConstData::Scalar(0))
                                );
                            }
                            Opcode::PackWords => {
                                return const_scalar_of(out, ValueId(vr.a)) == Some(0)
                                    && const_scalar_of(out, ValueId(vr.b)) == Some(0);
                            }
                            Opcode::VecUnary => {
                                let inner = kfrc_cfg_ir::ir::decode_simd_op(vr.aux);
                                if inner.splat_bits().is_some() {
                                    return const_scalar_of(out, ValueId(vr.a)) == Some(0);
                                }
                                return false;
                            }
                            Opcode::VecBinOp => {
                                let inner = kfrc_cfg_ir::ir::decode_simd_op(vr.aux);
                                return inner == kfrc_body::Simd128Op::BitXor && vr.a == vr.b;
                            }
                            Opcode::Load => {
                                if let Some(bits) = out.vec_width_bits(out.ty(v)) {
                                    return is_zero_rodata_ptr(
                                        out,
                                        ValueId(vr.a),
                                        usize::from(bits / 8),
                                    );
                                }
                                return false;
                            }
                            _ => return false,
                        }
                    }
                    false
                };
                let cr = out.inst(cur);
                if cr.op == Opcode::VecBinOp {
                    let inner_op = kfrc_cfg_ir::ir::decode_simd_op(cr.aux);
                    if inner_op == kfrc_body::Simd128Op::CmpLtS8
                        && is_zero_vec(out, ValueId(cr.b))
                    {
                        src = ValueId(cr.a);
                        stats.constants_folded += 1;
                    } else if inner_op == kfrc_body::Simd128Op::CmpGtS8
                        && is_zero_vec(out, ValueId(cr.a))
                    {
                        src = ValueId(cr.b);
                        stats.constants_folded += 1;
                    }
                }
            }
            // #4 + L13: Derive Bitmask* upper bound from source vector width (`128/256/512 / lane_bits`)!
            let src_bits = out.vec_width_bits(out.ty(src)).unwrap_or(128);
            let mask_max = |lane_bits: u16| -> u64 {
                let lanes = src_bits / lane_bits;
                if lanes >= 64 {
                    u64::MAX
                } else {
                    (1u64 << lanes) - 1
                }
            };
            let out_fact = match sop {
                kfrc_body::Simd128Op::Bitmask8 => ValueFact::UnsignedRange {
                    min: 0,
                    max: mask_max(8),
                },
                kfrc_body::Simd128Op::Bitmask16 => ValueFact::UnsignedRange {
                    min: 0,
                    max: mask_max(16),
                },
                kfrc_body::Simd128Op::Bitmask32 => ValueFact::UnsignedRange {
                    min: 0,
                    max: mask_max(32),
                },
                kfrc_body::Simd128Op::Bitmask64 => ValueFact::UnsignedRange {
                    min: 0,
                    max: mask_max(64),
                },
                _ => fact,
            };
            let nrec = InstRec::new(Opcode::VecUnary, AliasDomain::NONE, rec.aux, src.0, 0);
            emit_gvn_inst(out, bb, nrec, ty, out_fact, gvn, stats)
        }

        Opcode::VecBinOp => {
            let lhs = resolve_val(val_map, ValueId(rec.a));
            let rhs = resolve_val(val_map, ValueId(rec.b));
            let nrec = InstRec::new(Opcode::VecBinOp, AliasDomain::NONE, rec.aux, lhs.0, rhs.0);
            emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats)
        }

        Opcode::VecOp3 => {
            let ops = input.extra_slice(rec.a, rec.b);
            let a = resolve_val(val_map, ValueId(ops[0]));
            let b = resolve_val(val_map, ValueId(ops[1]));
            let c = resolve_val(val_map, ValueId(ops[2]));
            let key = GvnKey {
                op: Opcode::VecOp3 as u8,
                flags: 0,
                aux: rec.aux,
                a: a.0,
                b: b.0,
                c: c.0,
                ty: ty.0,
            };
            if let Some(&existing) = gvn.get(&key) {
                stats.gvn_hits += 1;
                return existing;
            }
            let (start, len) = out.push_extra(&[a.0, b.0, c.0]);
            let id = out.append_inst(
                bb,
                InstRec::new(Opcode::VecOp3, AliasDomain::NONE, rec.aux, start, len),
                ty,
                fact,
            );
            gvn.insert(key, id);
            id
        }

        // --- Generic remapping for all remaining ops ---
        _ => {
            let mut nrec = rec;
            if rec.op.uses_extra_slice() {
                let mapped: Vec<u32> = input
                    .extra_slice(rec.a, rec.b)
                    .iter()
                    .map(|&raw| resolve_val(val_map, ValueId(raw)).0)
                    .collect();
                let (start, len) = out.push_extra(&mapped);
                nrec.a = start;
                nrec.b = len;
                if rec.op == Opcode::Call {
                    let callee = input.callees[rec.aux as usize].clone();
                    if callee.atomic_kind.is_none()
                        && mapped.len() == 3
                        && matches!(callee.symbol.as_str(), "memcpy" | "memmove" | "memset")
                        && let Some(inlined_v) = try_inline_mem_intrinsic_call(
                            out,
                            bb,
                            &callee.symbol,
                            ValueId(mapped[0]),
                            ValueId(mapped[1]),
                            ValueId(mapped[2]),
                            ty,
                            gvn,
                            mem_cache,
                            *cur_escape,
                            stats,
                        )
                    {
                        return inlined_v;
                    }
                    let summary = if callee.atomic_kind.is_none() {
                        callees.get_summary(&callee.symbol)
                    } else {
                        None
                    };
                    // Rust 1.94+ allocator unstable-shim marker is an empty `ret` function emitted
                    // by `allocator.rs` before `__rust_alloc`; folding it away matches LLVM's
                    // inlining of the empty `ret` and removes spurious call barriers in PEA/loops.
                    if mapped.is_empty()
                        && (callee.symbol == "__rust_no_alloc_shim_is_unstable_v2"
                            || callee
                                .symbol
                                .ends_with("___rust_no_alloc_shim_is_unstable_v2"))
                    {
                        stats.constants_folded += 1;
                        let cid = out.add_const(ConstData::ZeroSized);
                        return out.append_inst(
                            bb,
                            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                            ty,
                            ValueFact::Unknown,
                        );
                    }
                    if let Some(s) = summary {
                        // Stage 3 ③ (Blueprint §4.1 ③ / ④): Interprocedural pure constant-return,
                        // identity passthrough, and parameter-relation `FastExitRule` call elision!
                        if s.is_pure
                            && let ValueFact::Const(c) = s.return_fact
                            && out.scalar_int_info(ty).is_some()
                        {
                            stats.constants_folded += 1;
                            return emit_const_scalar(out, bb, c, ty, gvn);
                        }
                        if let Some(pp) = s.passthrough_param
                            && let Some(&arg_raw) = mapped.get(pp as usize)
                            && out.ty(ValueId(arg_raw)) == ty
                        {
                            stats.constants_folded += 1;
                            return ValueId(arg_raw);
                        }
                        if let Some(rule) = s.fast_exit
                            && out.scalar_int_info(ty).is_some()
                            && eval_fast_exit_proven(out, &mapped, rule)
                        {
                            stats.constants_folded += 1;
                            return emit_const_scalar(out, bb, rule.ret_val, ty, gvn);
                        }
                    }
                    let ipa_fnattr = !kfrc_cfg_ir::PassEnv::get().is_disabled("ipa_fnattr");
                    let is_pure_alloc_sym = |sym: &str| {
                        sym == "__rust_alloc"
                            || sym == "__rust_alloc_zeroed"
                            || sym == "malloc"
                            || sym == "calloc"
                            || sym.contains("exchange_malloc")
                    };
                    let nocapture_mask = summary.map_or(0, |s| s.nocapture_mask);
                    let no_write = summary.is_some_and(|s| s.no_write)
                        || (ipa_fnattr && is_pure_alloc_sym(&callee.symbol));
                    let is_wide_ret = matches!(
                        callee.calling_conv,
                        kfrc_cfg_ir::ir::CallingConv::WideMultiRegReturn { .. }
                    );
                    let mut arg_domains: Vec<AliasDomain> = Vec::new();
                    for (ai, &arg_raw) in mapped.iter().enumerate() {
                        let arg_v = ValueId(arg_raw);
                        let dom = out.value_ptr_alias(arg_v);
                        let is_ro_freeze = ipa_fnattr && out.is_freeze_shared_ref_val(arg_v);
                        if !dom.is_none() && !is_ro_freeze {
                            arg_domains.push(dom);
                        }
                        // Wave 2-A: Under `WideMultiRegReturn`, arg 0 (`sret` slot) is NEVER
                        // passed to the callee — the caller writes the returned registers into
                        // it locally on return, so arg 0 cannot escape through the call!
                        if !(is_wide_ret && ai == 0)
                            && (ai >= 64 || (nocapture_mask & (1u64 << ai)) == 0)
                        {
                            if is_ro_freeze {
                                cur_escape.mark_ro_escaped(dom);
                            } else {
                                cur_escape.mark_escaped(dom);
                            }
                        }
                    }
                    nrec.aux = out.add_callee(callee).0;
                    // Non-atomic `no_write` callees cannot modify any caller-visible memory,
                    // keeping `mem_cache` completely alive across pure/readonly helper calls!
                    // Writing callees clobber `SharedUnknown` PLUS any pointer domain passed as an arg
                    // (even if that argument is `nocapture`, the callee may still write through it!).
                    if !no_write {
                        mem_cache.retain(|_, cached| {
                            if write_may_clobber_read(
                                AliasDomain::SHARED_UNKNOWN,
                                cached.domain,
                                *cur_escape,
                            ) {
                                return false;
                            }
                            !arg_domains.iter().any(|&w| {
                                write_may_clobber_read(w, cached.domain, *cur_escape)
                            })
                        });
                    }
                } else if rec.op == Opcode::CallIndirect {
                    // Lightweight devirtualization (`devirt`): if the indirect callee pointer
                    // resolved to a known static `SymbolAddr(sym)` (e.g., `hashbrown` key-equality
                    // closure or trait helper after inlining), rewrite to a direct `Opcode::Call`
                    // so the next round can inline and apply `fnattr`!
                    if let Some(&fn_ptr_raw) = mapped.first()
                        && let Some(sym_name) = resolve_static_callee_symbol(out, ValueId(fn_ptr_raw))
                    {
                        let call_args: Vec<u32> = mapped[1..].to_vec();
                        let abi = out.indirect_abis[rec.aux as usize].clone();
                        let cid = out.add_callee(kfrc_cfg_ir::ir::CalleeDecl {
                            symbol: sym_name.clone(),
                            abi,
                            calling_conv: kfrc_cfg_ir::ir::CallingConv::SysV,
                            atomic_kind: None,
                        });
                        let (cstart, clen) = out.push_extra(&call_args);
                        let summary = callees.get_summary(&sym_name);
                        let ipa_fnattr = !kfrc_cfg_ir::PassEnv::get().is_disabled("ipa_fnattr");
                        let nocapture_mask = summary.map_or(0, |s| s.nocapture_mask);
                        let no_write = summary.is_some_and(|s| s.no_write);
                        let mut arg_domains: Vec<AliasDomain> = Vec::new();
                        for (ai, &arg_raw) in call_args.iter().enumerate() {
                            let arg_v = ValueId(arg_raw);
                            let dom = out.value_ptr_alias(arg_v);
                            let is_ro_freeze = ipa_fnattr && out.is_freeze_shared_ref_val(arg_v);
                            if !dom.is_none() && !is_ro_freeze {
                                arg_domains.push(dom);
                            }
                            if ai >= 64 || (nocapture_mask & (1u64 << ai)) == 0 {
                                if is_ro_freeze {
                                    cur_escape.mark_ro_escaped(dom);
                                } else {
                                    cur_escape.mark_escaped(dom);
                                }
                            }
                        }
                        if !no_write {
                            mem_cache.retain(|_, cached| {
                                if write_may_clobber_read(
                                    AliasDomain::SHARED_UNKNOWN,
                                    cached.domain,
                                    *cur_escape,
                                ) {
                                    return false;
                                }
                                !arg_domains.iter().any(|&w| {
                                    write_may_clobber_read(w, cached.domain, *cur_escape)
                                })
                            });
                        }
                        stats.calls_devirtualized += 1;
                        return out.append_inst(
                            bb,
                            InstRec::new(Opcode::Call, rec.alias, cid.0, cstart, clen),
                            ty,
                            fact,
                        );
                    }
                    for &arg_raw in &mapped {
                        cur_escape.mark_escaped(out.value_ptr_alias(ValueId(arg_raw)));
                    }
                    mem_cache.retain(|_, cached| {
                        !write_may_clobber_read(
                            AliasDomain::SHARED_UNKNOWN,
                            cached.domain,
                            *cur_escape,
                        )
                    });
                } else if rec.op == Opcode::InlineAsm {
                    for &arg_raw in &mapped {
                        cur_escape.mark_escaped(out.value_ptr_alias(ValueId(arg_raw)));
                    }
                    mem_cache.retain(|_, cached| {
                        !write_may_clobber_read(
                            AliasDomain::SHARED_UNKNOWN,
                            cached.domain,
                            *cur_escape,
                        )
                    });
                } else if rec.op == Opcode::CopyBytes {
                    let dst_dom = mapped
                        .first()
                        .map(|&r| out.ptr_access_alias(ValueId(r)))
                        .unwrap_or(AliasDomain::SHARED_UNKNOWN);
                    let unescaped_local_dst =
                        dst_dom.is_local() && !dst_dom.is_escaped(*cur_escape);
                    let w_dom = if unescaped_local_dst {
                        dst_dom
                    } else if rec.alias.is_none() {
                        AliasDomain::SHARED_UNKNOWN
                    } else {
                        rec.alias
                    };
                    mem_cache.retain(|_, cached| {
                        !write_may_clobber_read(w_dom, cached.domain, *cur_escape)
                            && (dst_dom.is_none()
                                || !write_may_clobber_read(dst_dom, cached.domain, *cur_escape))
                            && (unescaped_local_dst
                                || !write_may_clobber_read(
                                    AliasDomain::SHARED_UNKNOWN,
                                    cached.domain,
                                    *cur_escape,
                                ))
                    });
                } else if rec.op == Opcode::HeapFree {
                    mem_cache.retain(|_, cached| {
                        !write_may_clobber_read(
                            AliasDomain::SHARED_UNKNOWN,
                            cached.domain,
                            *cur_escape,
                        )
                    });
                } else if rec.op == Opcode::IntIntrinsic {
                    // Wave 6C (`wave6_algebra`): SaturatingAdd/SaturatingSub identities with 0
                    // (eliminates `sub + cmp + cmovb` on `chunk_start = 0` in `unicode-segmentation`!).
                    if !kfrc_cfg_ir::PassEnv::get().is_disabled("wave6_algebra")
                        && mapped.len() == 2
                        && let Some((bits, signed)) = out.scalar_int_info(ty)
                        && bits <= 64
                        && let Some(intr) = out.intrinsics.get(rec.aux as usize).cloned()
                    {
                        let a_v = ValueId(mapped[0]);
                        let b_v = ValueId(mapped[1]);
                        let ac = const_scalar_of(out, a_v);
                        let bc = const_scalar_of(out, b_v);
                        match intr {
                            kfrc_body::IntegerIntrinsic::SaturatingSub => {
                                if bc == Some(0) && out.ty(a_v) == ty {
                                    stats.constants_folded += 1;
                                    return a_v;
                                }
                                if !signed && ac == Some(0) {
                                    stats.constants_folded += 1;
                                    return emit_const_scalar(out, bb, 0, ty, gvn);
                                }
                                if !signed
                                    && let (Some(av), Some(bv)) = (ac, bc)
                                {
                                    let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
                                    let res = (av & mask).saturating_sub(bv & mask);
                                    stats.constants_folded += 1;
                                    return emit_const_scalar(out, bb, res, ty, gvn);
                                }
                                if !signed && !PassEnv::get().is_disabled("reduce_select_niche") {
                                    let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
                                    let (amin, _) = unsigned_range_of(out, a_v, ac, mask);
                                    let (_, bmax) = unsigned_range_of(out, b_v, bc, mask);
                                    if amin >= bmax {
                                        let sub_rec = InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::Sub),
                                            a_v.0,
                                            b_v.0,
                                        );
                                        stats.constants_folded += 1;
                                        return emit_gvn_inst(out, bb, sub_rec, ty, fact, gvn, stats);
                                    }
                                }
                            }
                            kfrc_body::IntegerIntrinsic::SaturatingAdd => {
                                if bc == Some(0) && out.ty(a_v) == ty {
                                    stats.constants_folded += 1;
                                    return a_v;
                                }
                                if ac == Some(0) && out.ty(b_v) == ty {
                                    stats.constants_folded += 1;
                                    return b_v;
                                }
                                if !signed
                                    && let (Some(av), Some(bv)) = (ac, bc)
                                {
                                    let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
                                    let res = (av & mask).saturating_add(bv & mask).min(mask);
                                    stats.constants_folded += 1;
                                    return emit_const_scalar(out, bb, res, ty, gvn);
                                }
                                if !signed && !PassEnv::get().is_disabled("reduce_select_niche") {
                                    let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
                                    let (_, amax) = unsigned_range_of(out, a_v, ac, mask);
                                    let (_, bmax) = unsigned_range_of(out, b_v, bc, mask);
                                    if u128::from(amax) + u128::from(bmax) <= u128::from(mask) {
                                        let add_rec = InstRec::new(
                                            Opcode::BinOp,
                                            AliasDomain::NONE,
                                            encode_binop(BinaryOp::Add),
                                            a_v.0,
                                            b_v.0,
                                        );
                                        stats.constants_folded += 1;
                                        return emit_gvn_inst(out, bb, add_rec, ty, fact, gvn, stats);
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    // P1-2: Propagate `PathFacts` (`x != 0`) and `ValueFact` non-zero proofs to
                    // `TrailingZeros` / `LeadingZeros` (`zero_poison = true` -> single `bsf`/`bsr`,
                    // eliminating the redundant `jne + mov $32/$64` guard!).
                    if let Some(&kfrc_body::IntegerIntrinsic::BitCount {
                        kind:
                            kind @ (kfrc_body::BitCountKind::TrailingZeros
                            | kfrc_body::BitCountKind::LeadingZeros),
                        zero_poison: false,
                    }) = out.intrinsics.get(rec.aux as usize)
                        && let Some(&op0_raw) = mapped.first()
                    {
                        let mut cur = ValueId(op0_raw);
                        let mut proven_nz = false;
                        for _ in 0..4 {
                            if path_facts.is_not_eq_const(cur, 0)
                                || path_facts.proves_u_ge_const(out, cur, 1)
                                || matches!(
                                    out.fact(cur),
                                    ValueFact::NonNull
                                        | ValueFact::Const(1..)
                                        | ValueFact::UnsignedRange { min: 1.., .. }
                                )
                            {
                                proven_nz = true;
                                break;
                            }
                            let cr = out.inst(cur);
                            match cr.op {
                                Opcode::Copy => cur = ValueId(cr.a),
                                Opcode::Cast
                                    if matches!(
                                        decode_cast(cr.aux),
                                        CastKind::IntToInt | CastKind::Transmute
                                    ) =>
                                {
                                    let dst_bits =
                                        out.scalar_int_info(out.ty(cur)).map_or(0, |(b, _)| b);
                                    let src_v = ValueId(cr.a);
                                    let src_bits =
                                        out.scalar_int_info(out.ty(src_v)).map_or(0, |(b, _)| b);
                                    // Widening/same-width cast preserves non-zero!
                                    if src_bits > 0 && dst_bits >= src_bits {
                                        cur = src_v;
                                    } else {
                                        break;
                                    }
                                }
                                _ => break,
                            }
                        }
                        if proven_nz {
                            nrec.aux = out.add_intrinsic(kfrc_body::IntegerIntrinsic::BitCount {
                                kind,
                                zero_poison: true,
                            });
                            stats.constants_folded += 1;
                        }
                    }
                }
                let out_fact = if rec.op == Opcode::MakeVariant {
                    ValueFact::KnownVariant(rec.aux)
                } else if rec.op == Opcode::Call && fact == ValueFact::Unknown {
                    let csym = &out.callees[nrec.aux as usize].symbol;
                    callees
                        .get_summary(csym)
                        .map_or(fact, |s| s.return_fact)
                } else {
                    fact
                };
                out.append_inst(bb, nrec, ty, out_fact)
            } else {
                match rec.op {
                    Opcode::FieldAddr => {
                        let base = resolve_val(val_map, ValueId(rec.a));
                        if rec.aux == 0 {
                            stats.constants_folded += 1;
                            return base;
                        }
                        if !PassEnv::get().is_disabled("add_sub_const_reassoc") {
                            let relax_ptr = !PassEnv::get().is_disabled("reassoc_ptr_cast");
                            let mut cur = base;
                            for _ in 0..4 {
                                let crec = out.inst(cur);
                                if crec.is_dead() {
                                    break;
                                }
                                let unwrap = crec.op == Opcode::Copy
                                    || (relax_ptr
                                        && crec.op == Opcode::Cast
                                        && decode_cast(crec.aux) == CastKind::PtrToPtr
                                        && out.types.size_align(out.ty(cur)).map(|s| s.size)
                                            == Some(8)
                                        && out
                                            .types
                                            .size_align(out.ty(ValueId(crec.a)))
                                            .map(|s| s.size)
                                            == Some(8));
                                if unwrap {
                                    cur = ValueId(crec.a);
                                } else {
                                    break;
                                }
                            }
                            let crec = out.inst(cur);
                            if !crec.is_dead()
                                && crec.op == Opcode::FieldAddr
                                && let Some(total) = crec.aux.checked_add(rec.aux)
                            {
                                stats.constants_folded += 1;
                                nrec.a = crec.a;
                                nrec.aux = total;
                            } else {
                                nrec.a = base.0;
                            }
                        } else {
                            nrec.a = base.0;
                        }
                    }
                    Opcode::IndexAddr => {
                        let base = resolve_val(val_map, ValueId(rec.a));
                        let idx = resolve_val(val_map, ValueId(rec.b));
                        let stride = rec.aux;
                        if let Some(k) = const_scalar_of(out, idx) {
                            if k == 0 || stride == 0 {
                                stats.constants_folded += 1;
                                return base;
                            }
                            if let Some(byte_off) = k.checked_mul(u64::from(stride))
                                && let Ok(off_u32) = u32::try_from(byte_off)
                            {
                                stats.constants_folded += 1;
                                let (fa_base, fa_off) =
                                    if !PassEnv::get().is_disabled("add_sub_const_reassoc") {
                                        let relax_ptr =
                                            !PassEnv::get().is_disabled("reassoc_ptr_cast");
                                        let mut cur = base;
                                        if relax_ptr {
                                            for _ in 0..4 {
                                                let cr = out.inst(cur);
                                                if cr.is_dead() {
                                                    break;
                                                }
                                                let unwrap = cr.op == Opcode::Copy
                                                    || (cr.op == Opcode::Cast
                                                        && decode_cast(cr.aux)
                                                            == CastKind::PtrToPtr
                                                        && out
                                                            .types
                                                            .size_align(out.ty(cur))
                                                            .map(|s| s.size)
                                                            == Some(8)
                                                        && out
                                                            .types
                                                            .size_align(out.ty(ValueId(cr.a)))
                                                            .map(|s| s.size)
                                                            == Some(8));
                                                if unwrap {
                                                    cur = ValueId(cr.a);
                                                } else {
                                                    break;
                                                }
                                            }
                                        }
                                        let brec = out.inst(cur);
                                        if !brec.is_dead()
                                            && brec.op == Opcode::FieldAddr
                                            && let Some(total) = brec.aux.checked_add(off_u32)
                                        {
                                            (brec.a, total)
                                        } else {
                                            (base.0, off_u32)
                                        }
                                    } else {
                                        (base.0, off_u32)
                                    };
                                let fa = InstRec::new(
                                    Opcode::FieldAddr,
                                    rec.alias,
                                    fa_off,
                                    fa_base,
                                    0,
                                );
                                return emit_gvn_inst(out, bb, fa, ty, fact, gvn, stats);
                            }
                        }
                        nrec.a = base.0;
                        nrec.b = idx.0;
                    }
                    Opcode::ExtractWord => {
                        let base = resolve_val(val_map, ValueId(rec.a));
                        let mut cur = base;
                        for _ in 0..6 {
                            let crec = out.inst(cur);
                            if crec.op == Opcode::Copy {
                                if out.vec_width_bits(out.ty(ValueId(crec.a))).is_some() {
                                    break;
                                }
                                cur = ValueId(crec.a);
                            } else if crec.op == Opcode::Cast
                                && matches!(
                                    decode_cast(crec.aux),
                                    CastKind::PtrToPtr | CastKind::Transmute
                                )
                            {
                                // Stage 2b: Never strip Transmute onto a Bank-1 `Vec*` for GPR ExtractWord!
                                if out.vec_width_bits(out.ty(ValueId(crec.a))).is_some() {
                                    break;
                                }
                                cur = ValueId(crec.a);
                            } else {
                                break;
                            }
                        }
                        let crec = out.inst(cur);
                        if crec.op == Opcode::CheckedBinOp
                            && rec.aux <= 1
                            && let Some(folded) =
                                try_fold_checked_binop_field(out, bb, cur, rec.aux, ty, gvn, stats)
                        {
                            return folded;
                        }
                        if (crec.op == Opcode::PackWords || crec.op == Opcode::MakeSlice)
                            && rec.aux <= 1
                        {
                            let chosen = ValueId(if rec.aux == 0 { crec.a } else { crec.b });
                            if let Some(coerced) =
                                coerce_extracted_value(out, bb, chosen, ty, gvn, stats)
                            {
                                stats.aggregates_folded += 1;
                                return coerced;
                            }
                        }
                        if crec.op == Opcode::MakeAggregate
                            && crec.b == 2
                            && rec.aux <= 1
                        {
                            // L15: Map `ExtractWord(word_idx)` to a `MakeAggregate` field ONLY
                            // when the recorded layout confirms exact byte offsets `(0, 8)`.
                            let agg_ty = out.ty(cur);
                            let off0 = kfrc_cfg_ir::abi::field_byte_offset_in(
                                &out.types, agg_ty, None, 0,
                            );
                            let off1 = kfrc_cfg_ir::abi::field_byte_offset_in(
                                &out.types, agg_ty, None, 1,
                            );
                            let fs = out.extra_slice(crec.a, crec.b);
                            let f0_sz = out.types.size_align(out.ty(ValueId(fs[0]))).map(|s| s.size);
                            let chosen_opt = match (off0, off1) {
                                (Some(0), Some(8)) => Some(ValueId(fs[rec.aux as usize])),
                                (Some(8), Some(0)) => Some(ValueId(fs[1 - rec.aux as usize])),
                                (None, None) if f0_sz == Some(8) => {
                                    Some(ValueId(fs[rec.aux as usize]))
                                }
                                _ => None,
                            };
                            if let Some(chosen) = chosen_opt
                                && let Some(coerced) =
                                    coerce_extracted_value(out, bb, chosen, ty, gvn, stats)
                            {
                                stats.aggregates_folded += 1;
                                return coerced;
                            }
                        }
                        if crec.op == Opcode::Const
                            && let ConstData::Scalar(c) = out.consts[crec.aux as usize]
                            && rec.aux <= 1
                        {
                            let w = if rec.aux == 0 {
                                c as u64
                            } else {
                                (c >> 64) as u64
                            };
                            stats.constants_folded += 1;
                            return emit_const_scalar(out, bb, w, ty, gvn);
                        }
                        nrec.a = cur.0;
                        if rec.aux == 0
                            && matches!(
                                out.types.shape(out.ty(base)),
                                TypeShape::Reference { .. }
                            )
                        {
                            let nn = if fact == ValueFact::Unknown {
                                ValueFact::UnsignedRange { min: 1, max: u64::MAX }
                            } else {
                                fact
                            };
                            return emit_gvn_inst(out, bb, nrec, ty, nn, gvn, stats);
                        }
                    }
                    Opcode::Cast => {
                        let src = resolve_val(val_map, ValueId(rec.a));
                        let ckind = decode_cast(rec.aux);
                        if matches!(ckind, CastKind::IntToInt | CastKind::Transmute) {
                            let src_ty = out.ty(src);
                            if ckind == CastKind::IntToInt && src_ty == ty {
                                stats.constants_folded += 1;
                                return src;
                            }
                            // Eliminate `Transmute(Transmute(x)) -> x` when restoring the exact type.
                            if ckind == CastKind::Transmute
                                && out.inst(src).op == Opcode::Cast
                                && decode_cast(out.inst(src).aux) == CastKind::Transmute
                            {
                                let inner = ValueId(out.inst(src).a);
                                if out.ty(inner) == ty {
                                    stats.constants_folded += 1;
                                    return inner;
                                }
                            }
                            // Eliminate lossless widen-then-narrow `IntToInt(IntToInt(x)) -> x`,
                            // and `trunc_K(a | (b << shift)) -> trunc_K(a)` when `shift >= K`.
                            if ckind == CastKind::IntToInt
                                && let Some((dst_bits, _)) = out.scalar_int_info(ty)
                                && dst_bits > 0
                                && dst_bits < 64
                            {
                                let srec = out.inst(src);
                                if srec.op == Opcode::Cast
                                    && decode_cast(srec.aux) == CastKind::IntToInt
                                    && let Some((mid_bits, _)) = out.scalar_int_info(src_ty)
                                    && mid_bits >= dst_bits
                                {
                                    let inner = ValueId(srec.a);
                                    if out.ty(inner) == ty {
                                        stats.constants_folded += 1;
                                        return inner;
                                    }
                                }
                                if srec.op == Opcode::BinOp
                                    && matches!(
                                        decode_binop(srec.aux),
                                        BinaryOp::BitOr | BinaryOp::BitOrDisjoint
                                    )
                                {
                                    let is_high_shift = |v: ValueId| -> bool {
                                        let r = out.inst(v);
                                        r.op == Opcode::BinOp
                                            && matches!(
                                                decode_binop(r.aux),
                                                BinaryOp::Shl | BinaryOp::ShlUnchecked
                                            )
                                            && const_scalar_of(out, ValueId(r.b))
                                                .is_some_and(|sh| sh >= u64::from(dst_bits))
                                    };
                                    let (oa, ob) = (ValueId(srec.a), ValueId(srec.b));
                                    let kept_low = if is_high_shift(ob) {
                                        Some(oa)
                                    } else if is_high_shift(oa) {
                                        Some(ob)
                                    } else {
                                        None
                                    };
                                    if let Some(lo) = kept_low {
                                        let lorec = out.inst(lo);
                                        if lorec.op == Opcode::Cast
                                            && decode_cast(lorec.aux) == CastKind::IntToInt
                                            && out.ty(ValueId(lorec.a)) == ty
                                        {
                                            stats.constants_folded += 1;
                                            return ValueId(lorec.a);
                                        }
                                        // Peel multi-piece SROA bit-pack chains `(a | (b << s1)) | (c << s2)`
                                        // and constant low halves, while leaving arbitrary `BitAnd` chains
                                        // for the dedicated DemandedBits pass.
                                        if matches!(lorec.op, Opcode::Const)
                                            || (lorec.op == Opcode::BinOp
                                                && matches!(
                                                    decode_binop(lorec.aux),
                                                    BinaryOp::BitOr | BinaryOp::BitOrDisjoint
                                                ))
                                        {
                                            stats.constants_folded += 1;
                                            nrec.a = lo.0;
                                            return emit_gvn_inst(
                                                out, bb, nrec, ty, fact, gvn, stats,
                                            );
                                        }
                                    }
                                }
                            }
                            if let Some(c) = const_scalar_of(out, src)
                                && let Some((dst_bits, dst_signed)) = out.scalar_int_info(ty)
                                && dst_bits > 0
                                && dst_bits <= 64
                                && !matches!(out.types.shape(src_ty), TypeShape::Float { .. })
                            {
                                let can_fold = match ckind {
                                    CastKind::IntToInt => true,
                                    CastKind::Transmute => {
                                        out.types.size_align(src_ty).map(|s| s.size)
                                            == out.types.size_align(ty).map(|s| s.size)
                                    }
                                    _ => false,
                                };
                                if can_fold {
                                    let norm_in =
                                        if let Some((src_bits, src_signed)) = out.scalar_int_info(src_ty)
                                            && src_bits > 0
                                            && src_bits < 64
                                        {
                                            kfrc_cfg_ir::eval::mask_or_sext(c, src_bits, src_signed)
                                        } else {
                                            c
                                        };
                                    let folded = kfrc_cfg_ir::eval::mask_or_sext(
                                        norm_in, dst_bits, dst_signed,
                                    );
                                    stats.constants_folded += 1;
                                    return emit_const_scalar(out, bb, folded, ty, gvn);
                                }
                            }
                        }
                        nrec.a = src.0;
                    }
                    Opcode::Opaque | Opcode::Assume => {
                        nrec.a = resolve_val(val_map, ValueId(rec.a)).0;
                    }
                    Opcode::CheckedBinOp
                    | Opcode::UpdateField
                    | Opcode::MakeSlice
                    | Opcode::HeapAlloc
                    | Opcode::PackWords => {
                        nrec.a = resolve_val(val_map, ValueId(rec.a)).0;
                        nrec.b = resolve_val(val_map, ValueId(rec.b)).0;
                    }
                    Opcode::SlotAddr | Opcode::SymbolAddr | Opcode::TlsAddr => {}
                    _ => {}
                }
                if nrec.op.is_pure_for_gvn() && !nrec.is_pinned() {
                    emit_gvn_inst(out, bb, nrec, ty, fact, gvn, stats)
                } else {
                    out.append_inst(bb, nrec, ty, fact)
                }
            }
        }
    }
}

/// Integerized byte addresses still obey (base + index) - base == index.
fn byte_address_difference(
    out: &Function,
    end: ValueId,
    base: ValueId,
    ty: TyId,
) -> Option<ValueId> {
    if !matches!(out.inst(end).op, Opcode::Copy | Opcode::Cast | Opcode::IndexAddr) {
        return None;
    }
    // Only strip representation-preserving casts. A narrowing conversion or
    // extraction from a wide pointer changes the subtraction and must survive.
    let address_bits = |mut v| -> Option<ValueId> {
        for _ in 0..6 {
            if out.scalar_int_info(out.ty(v))?.0 != 64 {
                return None;
            }
            let r = out.inst(v);
            let no_op = r.op == Opcode::Copy
                || (r.op == Opcode::Cast
                    && matches!(decode_cast(r.aux), CastKind::PtrToPtr | CastKind::IntToInt));
            if !no_op {
                return Some(v);
            }
            v = ValueId(r.a);
        }
        None
    };
    let addr = out.inst(address_bits(end)?);
    if addr.op != Opcode::IndexAddr || addr.aux != 1 {
        return None;
    }
    let index = ValueId(addr.b);
    if out.ty(index) == ty
        && matches!(out.types.shape(ty), TypeShape::Int { .. })
        && out.scalar_int_info(ty)?.0 == 64
        && address_bits(ValueId(addr.a))? == address_bits(base)?
    {
        Some(index)
    } else {
        None
    }
}

/// L41-safe scalar/vector coercion helper shared by `Field`/`ExtractWord` folding and
/// `forward/inline.rs` return paths (C8): preserves register bank and emits an explicit
/// `Cast(IntToInt)` whenever scalar integer widths differ (e.g. `u64` -> `u32` / `char`).
pub(super) fn coerce_extracted_value(
    out: &mut Function,
    bb: BlockId,
    chosen: ValueId,
    dst_ty: TyId,
    gvn: &mut HashMap<GvnKey, ValueId>,
    stats: &mut ForwardStats,
) -> Option<ValueId> {
    let src_ty = out.ty(chosen);
    if src_ty == dst_ty {
        return Some(chosen);
    }
    let dst_vec = out.vec_width_bits(dst_ty);
    let src_vec = out.vec_width_bits(src_ty);
    if dst_vec != src_vec {
        return None;
    }
    let dst_is_float = matches!(out.types.shape(dst_ty), TypeShape::Float { .. });
    let src_is_float = matches!(out.types.shape(src_ty), TypeShape::Float { .. });
    if dst_is_float != src_is_float {
        return None;
    }
    if dst_is_float {
        return (out.types.shape(dst_ty) == out.types.shape(src_ty)).then_some(chosen);
    }
    let dst_int = out.scalar_int_info(dst_ty);
    let src_int = out.scalar_int_info(src_ty);
    if let (Some((db, _)), Some((sb, _))) = (dst_int, src_int) {
        if db == sb {
            return Some(chosen);
        }
        if db <= 64 && sb <= 64 {
            let nrec = InstRec::new(
                Opcode::Cast,
                AliasDomain::NONE,
                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                chosen.0,
                0,
            );
            return Some(emit_gvn_inst(
                out,
                bb,
                nrec,
                dst_ty,
                ValueFact::Unknown,
                gvn,
                stats,
            ));
        }
        return None;
    }
    let dst_sz = out.types.size_align(dst_ty).map(|s| s.size);
    let src_sz = out.types.size_align(src_ty).map(|s| s.size);
    (dst_sz.is_some() && dst_sz == src_sz).then_some(chosen)
}

/// Wave 1-A: Constant, identity, and unsigned-range folding for
/// `Field(CheckedBinOp, 0|1)` and `ExtractWord(CheckedBinOp, 0|1)`.
/// Eliminates dead overflow branches (`xor r8d, r8d; test r8d, r8d`) in
/// `Vec::with_capacity` / `Layout::array` and lets `downgrade_dead_overflow_binops`
/// lower the surviving `CheckedBinOp` to a plain wrapping `BinOp`.
fn try_fold_checked_binop_field(
    out: &mut Function,
    bb: BlockId,
    cb_val: ValueId,
    field_idx: u32,
    dst_ty: TyId,
    gvn: &mut HashMap<GvnKey, ValueId>,
    stats: &mut ForwardStats,
) -> Option<ValueId> {
    if field_idx > 1 {
        return None;
    }
    let cb_rec = out.inst(cb_val);
    if cb_rec.op != Opcode::CheckedBinOp {
        return None;
    }
    let op = decode_binop(cb_rec.aux);
    let lhs = ValueId(cb_rec.a);
    let rhs = ValueId(cb_rec.b);
    let (bits, ty_signed) = out.scalar_int_info(out.ty(lhs))?;
    if !matches!(bits, 8 | 16 | 32 | 64) {
        return None;
    }
    let signed = cb_rec.is_signed() || ty_signed;
    let lc = const_scalar_of(out, lhs);
    let rc = const_scalar_of(out, rhs);

    // 1. Const x Const folding.
    if let (Some(l), Some(r)) = (lc, rc)
        && let Some((res, ovf)) =
            kfrc_cfg_ir::eval::eval_checked_binop_typed(op, l, r, bits, signed)
    {
        stats.constants_folded += 1;
        return Some(emit_const_scalar(
            out,
            bb,
            if field_idx == 0 { res } else { u64::from(ovf) },
            dst_ty,
            gvn,
        ));
    }

    // 2. Algebraic identities (`+ 0`, `- 0`, `x - x`, `* 1`, `* 0`).
    match op {
        BinaryOp::AddWithOverflow => {
            if rc == Some(0) {
                if field_idx == 1 {
                    stats.constants_folded += 1;
                    return Some(emit_const_scalar(out, bb, 0, dst_ty, gvn));
                }
                if let Some(coerced) = coerce_extracted_value(out, bb, lhs, dst_ty, gvn, stats) {
                    stats.constants_folded += 1;
                    return Some(coerced);
                }
            }
            if lc == Some(0) {
                if field_idx == 1 {
                    stats.constants_folded += 1;
                    return Some(emit_const_scalar(out, bb, 0, dst_ty, gvn));
                }
                if let Some(coerced) = coerce_extracted_value(out, bb, rhs, dst_ty, gvn, stats) {
                    stats.constants_folded += 1;
                    return Some(coerced);
                }
            }
        }
        BinaryOp::SubWithOverflow => {
            if rc == Some(0) {
                if field_idx == 1 {
                    stats.constants_folded += 1;
                    return Some(emit_const_scalar(out, bb, 0, dst_ty, gvn));
                }
                if let Some(coerced) = coerce_extracted_value(out, bb, lhs, dst_ty, gvn, stats) {
                    stats.constants_folded += 1;
                    return Some(coerced);
                }
            }
            if lhs == rhs {
                stats.constants_folded += 1;
                return Some(emit_const_scalar(out, bb, 0, dst_ty, gvn));
            }
        }
        BinaryOp::MulWithOverflow => {
            if rc == Some(1) {
                if field_idx == 1 {
                    stats.constants_folded += 1;
                    return Some(emit_const_scalar(out, bb, 0, dst_ty, gvn));
                }
                if let Some(coerced) = coerce_extracted_value(out, bb, lhs, dst_ty, gvn, stats) {
                    stats.constants_folded += 1;
                    return Some(coerced);
                }
            }
            if lc == Some(1) {
                if field_idx == 1 {
                    stats.constants_folded += 1;
                    return Some(emit_const_scalar(out, bb, 0, dst_ty, gvn));
                }
                if let Some(coerced) = coerce_extracted_value(out, bb, rhs, dst_ty, gvn, stats) {
                    stats.constants_folded += 1;
                    return Some(coerced);
                }
            }
            if rc == Some(0) || lc == Some(0) {
                stats.constants_folded += 1;
                return Some(emit_const_scalar(out, bb, 0, dst_ty, gvn));
            }
        }
        _ => return None,
    }

    // 3. Unsigned range-proven overflow / non-overflow on `field 1`.
    if !signed && field_idx == 1 {
        let max_val = if bits == 64 {
            u64::MAX
        } else {
            (1u64 << bits) - 1
        };
        let (lmin, lmax) = unsigned_range_of(out, lhs, lc, max_val);
        let (rmin, rmax) = unsigned_range_of(out, rhs, rc, max_val);
        let known_ovf = match op {
            BinaryOp::AddWithOverflow => {
                if u128::from(lmax) + u128::from(rmax) <= u128::from(max_val) {
                    Some(0u64)
                } else if u128::from(lmin) + u128::from(rmin) > u128::from(max_val) {
                    Some(1u64)
                } else {
                    None
                }
            }
            BinaryOp::SubWithOverflow => {
                if lmin >= rmax {
                    Some(0u64)
                } else if lmax < rmin {
                    Some(1u64)
                } else {
                    None
                }
            }
            BinaryOp::MulWithOverflow => {
                if u128::from(lmax) * u128::from(rmax) <= u128::from(max_val) {
                    Some(0u64)
                } else if u128::from(lmin) * u128::from(rmin) > u128::from(max_val) {
                    Some(1u64)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(ovf_bit) = known_ovf {
            stats.constants_folded += 1;
            return Some(emit_const_scalar(out, bb, ovf_bit, dst_ty, gvn));
        }
    }
    None
}

/// Sound unsigned `[min, max]` range for an unsigned integer value, incorporating
/// `ValueFact`, `char`/`bool` validity bounds, and widening/same-width unsigned casts.
fn unsigned_range_of(out: &Function, mut v: ValueId, c_opt: Option<u64>, max_val: u64) -> (u64, u64) {
    if let Some(c) = c_opt {
        let cv = c & max_val;
        return (cv, cv);
    }
    let mut lo = 0u64;
    let mut hi = max_val;
    for _ in 0..3 {
        match out.fact(v) {
            ValueFact::Const(c) => {
                let cv = c & max_val;
                return (cv, cv);
            }
            ValueFact::UnsignedRange { min, max } => {
                lo = lo.max(min.min(max_val));
                hi = hi.min(max.min(max_val));
            }
            _ => {}
        }
        match out.types.shape(out.ty(v)) {
            TypeShape::Char => hi = hi.min(0x0010_FFFFu64.min(max_val)),
            TypeShape::Bool => hi = hi.min(1u64.min(max_val)),
            TypeShape::Int { width, signed: false } => {
                let wb = width.bits(64);
                if wb < 64 {
                    hi = hi.min(((1u64 << wb) - 1).min(max_val));
                }
            }
            _ => {}
        }
        let rec = out.inst(v);
        if rec.is_dead() {
            break;
        }
        if rec.op == Opcode::Copy {
            v = ValueId(rec.a);
        } else if rec.op == Opcode::Cast
            && matches!(decode_cast(rec.aux), CastKind::IntToInt | CastKind::Transmute)
            && let Some((sb, false)) = out.scalar_int_info(out.ty(ValueId(rec.a)))
            && let Some((db, false)) = out.scalar_int_info(out.ty(v))
            && db >= sb
        {
            v = ValueId(rec.a);
        } else {
            break;
        }
    }
    if lo <= hi { (lo, hi) } else { (0, max_val) }
}


