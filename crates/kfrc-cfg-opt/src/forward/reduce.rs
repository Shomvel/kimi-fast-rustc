use kfrc_cfg_ir::eval::low_mask;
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
            c == 0xff || (cmp_bits == 8 && c == u64::MAX) || (cmp_bits < 64 && c == ((1u64 << cmp_bits) - 1))
        }
        ThreeWayCmpRep::SignedWide(w) => c == low_mask(w.min(cmp_bits)),
    }
}

#[derive(Clone, Copy)]
enum ThreeWayStep {
    MaskU8,
    Cast(u8, bool),
}

#[derive(Clone, Copy)]
pub(super) enum ThreeWayArm {
    Cmp { a: ValueId, b: ValueId, signed: bool, rep: ThreeWayCmpRep },
    Const { ord: i8, rep: ThreeWayCmpRep },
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

fn unwrap_three_way_wrappers(out: &Function, mut v: ValueId) -> Option<(ValueId, [Option<ThreeWayStep>; 6], usize)> {
    let mut steps: [Option<ThreeWayStep>; 6] = [None; 6];
    let mut n_steps = 0usize;
    for _ in 0..6 {
        let r = out.inst(v);
        match r.op {
            Opcode::Copy => v = ValueId(r.a),
            Opcode::Cast if decode_cast(r.aux) == CastKind::IntToInt => {
                let (dst_bits, dst_signed) = out.scalar_int_info(out.ty(v))?;
                if dst_bits < 8 || n_steps >= steps.len() { return None; }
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
                let kfrc_body::TagEncoding::Niche { untagged_variant, .. } = el.encoding else { return None; };
                if r.aux != untagged_variant { return None; }
                let dst_signed = byte_signedness(out, out.ty(v))?;
                steps[n_steps] = Some(ThreeWayStep::Cast(8, dst_signed));
                n_steps += 1;
                v = src;
            }
            Opcode::BinOp if decode_binop(r.aux) == BinaryOp::BitAnd => {
                if n_steps >= steps.len() { return None; }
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

fn apply_three_way_steps(mut rep: ThreeWayCmpRep, steps: &[Option<ThreeWayStep>]) -> Option<ThreeWayCmpRep> {
    for step in steps.iter().rev() {
        match step.as_ref().unwrap() {
            ThreeWayStep::MaskU8 => rep = ThreeWayCmpRep::Unsigned8,
            ThreeWayStep::Cast(dst_bits, dst_signed) => {
                if *dst_bits == 8 {
                    rep = if *dst_signed { ThreeWayCmpRep::Signed8 } else { ThreeWayCmpRep::Unsigned8 };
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
pub(super) fn unwrap_three_way_cmp(out: &Function, v: ValueId) -> Option<(ValueId, ValueId, bool, ThreeWayCmpRep)> {
    let (root_v, steps, n_steps) = unwrap_three_way_wrappers(out, v)?;
    let r = out.inst(root_v);
    if r.binary_op() != Some(BinaryOp::Cmp) { return None; }
    let rep = apply_three_way_steps(ThreeWayCmpRep::Signed8, &steps[..n_steps])?;
    Some((ValueId(r.a), ValueId(r.b), r.is_signed(), rep))
}

pub(super) fn constant_discriminant(f: &Function, base: ValueId, dst: TyId) -> Option<u64> {
    let raw = const_scalar_of(f, base)?;
    let ty = f.ty(base);
    if f.types.enum_layout(ty).is_none() {
        return Some(kfrc_cfg_ir::abi::normalize_disc_for_ty(f, dst, u128::from(raw)));
    }
    kfrc_cfg_ir::abi::scalar_discriminant(f, ty, dst, raw)
}

/// A constant layout comparison can disappear completely. Recover integer
/// bits behind a direct tag at the comparison, without rewriting unrelated
/// uses (e.g. the same alignment may also be used in address arithmetic).
fn ordering_operand(f: &Function, v: ValueId) -> Option<u64> {
    let disc = f.inst(v);
    if disc.op != Opcode::Discriminant {
        return None;
    }
    let base = ValueId(disc.a);
    let cast = f.inst(base);
    if cast.op != Opcode::Cast || decode_cast(cast.aux) != CastKind::Transmute {
        return None;
    }
    let src = ValueId(cast.a);
    let raw = const_scalar_of(f, src)?;
    let ty = f.ty(base);
    let (_, kfrc_body::TagEncoding::Direct { .. }) = super::sroa::whole_integer_tag(f, ty)? else {
        return None;
    };
    if !super::sroa::integer_word(f, f.ty(src), f.types.size_align(ty)?.size) {
        return None;
    }
    kfrc_cfg_ir::abi::scalar_discriminant(f, ty, f.ty(v), raw)
}

/// A real three-arm match needs two tests. Compare the operands directly
/// instead of building an i8 Ordering, extending it and testing it twice.
/// Keep the complete edge, including arguments even for a shared destination.
pub(super) fn split_ordering_switch(
    f: &mut Function,
    bb: BlockId,
    (x, y, signed, rep): (ValueId, ValueId, bool, ThreeWayCmpRep),
    bits: u8,
    cases: &[(u64, JumpTarget)],
    otherwise: JumpTarget,
) -> Option<Terminator> {
    // Leave comparisons against a constant intact for later inlining.
    // A caller may expose the other operand as a constant layout tag.
    // Otherwise hoisting two predicates can increase loop register pressure.
    if cases.len() != 2
        || f.blocks[bb.index()].is_feature_guard
        || const_scalar_of(f, x).is_some()
        || const_scalar_of(f, y).is_some()
        || f.ty(x) != f.ty(y)
        || !matches!(f.types.shape(f.ty(x)), TypeShape::Int { .. } | TypeShape::Char)
        || !matches!(f.scalar_int_info(f.ty(x))?.0, 8 | 16 | 32 | 64)
    {
        return None;
    }
    let mut arms = [None; 3];
    for &(k, target) in cases {
        let i = match k {
            0 => 1,
            1 => 2,
            _ if three_way_is_neg1(k, rep, bits) => 0,
            _ => return None,
        };
        if arms[i].replace(target).is_some() {
            return None;
        }
    }
    let [less, equal, greater] = arms.map(|t| t.unwrap_or(otherwise));
    let rest = f.new_block();
    let (parents, added) = f.blocks.split_at_mut(rest.index());
    let parent = &parents[bb.index()];
    let tail = &mut added[0];
    tail.loop_depth = parent.loop_depth;
    tail.is_cold = parent.is_cold;
    tail.cold_path_hint = parent.cold_path_hint;
    tail.required_features = parent.required_features;
    let ty = f.types.intern_bool();
    let lt = f.append_inst(bb, InstRec::binop(BinaryOp::Lt, signed, x.0, y.0), ty, ValueFact::Unknown);
    let eq = f.append_inst(rest, InstRec::binop(BinaryOp::Eq, false, x.0, y.0), ty, ValueFact::Unknown);
    f.set_term(rest, Terminator::branch(eq, equal, greater));
    Some(Terminator::branch(lt, less, JumpTarget { block: rest, args: RangeU32::EMPTY }))
}

/// Unwrap transparent wrappers around `Select(cond, arm_t, arm_e)` where each arm is a three-way
/// `BinaryOp::Cmp` or an `Ordering` constant (`{-1, 0, 1}`), with at least one arm being a `Cmp`.
pub(super) fn unwrap_select_three_way_cmp(out: &Function, v: ValueId) -> Option<(ValueId, ThreeWayArm, ThreeWayArm)> {
    if kfrc_cfg_ir::PassEnv::get().is_disabled("phi_three_way_cmp") { return None; }
    let (root_v, steps, n_steps) = unwrap_three_way_wrappers(out, v)?;
    let r = out.inst(root_v);
    if r.op != Opcode::Select { return None; }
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
            let base_rep = if sel_signed { ThreeWayCmpRep::Signed8 } else { ThreeWayCmpRep::Unsigned8 };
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
    if !matches!(arm_t, ThreeWayArm::Cmp { .. }) && !matches!(arm_e, ThreeWayArm::Cmp { .. }) { return None; }
    Some((ValueId(r.aux), arm_t, arm_e))
}

/// Compare an Ordering with a constant, keeping the representation of
/// Less distinct from its signed value until equality has been tested.
fn eval_three_way_arm_cmp(
    arm: ThreeWayArm,
    op: BinaryOp,
    c: u64,
    signed_cmp: bool,
    bits: u8,
    out: &Function,
    path: &PathFacts,
) -> Option<Predicate> {
    let rep = match arm {
        ThreeWayArm::Cmp { rep, .. } | ThreeWayArm::Const { rep, .. } => rep,
    };
    let cmp = if matches!(op, BinaryOp::Eq | BinaryOp::Ne) {
        if let ThreeWayArm::Const { ord, .. } = arm {
            let equal = match ord {
                -1 => three_way_is_neg1(c, rep, bits),
                0 => c == 0,
                1 => c == 1,
                _ => false,
            };
            return Some(Predicate::Constant(equal == (op == BinaryOp::Eq)));
        }
        let ord = match c {
            0 => 0,
            1 => 1,
            _ if three_way_is_neg1(c, rep, bits) => -1,
            _ => return Some(Predicate::Constant(op == BinaryOp::Ne)),
        };
        match ord {
            0 => op,
            1 if op == BinaryOp::Eq => BinaryOp::Gt,
            1 => BinaryOp::Le,
            _ if op == BinaryOp::Eq => BinaryOp::Lt,
            _ => BinaryOp::Ge,
        }
    } else {
        if !signed_cmp || rep == ThreeWayCmpRep::Unsigned8 { return None; }
        let sc = kfrc_cfg_ir::eval::mask_or_sext(c, bits, true) as i64;
        if let ThreeWayArm::Const { ord, .. } = arm {
            return Some(Predicate::Constant(op.compare(i64::from(ord), sc)?));
        }
        match (op, sc) {
            (BinaryOp::Gt, 0) | (BinaryOp::Ge, 1) => BinaryOp::Gt,
            (BinaryOp::Ge, 0) | (BinaryOp::Gt, -1) => BinaryOp::Ge,
            (BinaryOp::Lt, 0) | (BinaryOp::Le, -1) => BinaryOp::Lt,
            (BinaryOp::Le, 0) | (BinaryOp::Lt, 1) => BinaryOp::Le,
            _ => return None,
        }
    };
    let ThreeWayArm::Cmp { a, b, signed, .. } = arm else { return None };
    Some(match path.eval_cmp(out, cmp, signed, a, b) {
        Some(b) => Predicate::Constant(b),
        None => Predicate::Compare(InstRec::binop(cmp, signed, a.0, b.0)),
    })
}

#[derive(Clone, Copy)]
enum Predicate {
    Constant(bool),
    Compare(InstRec),
}

pub(super) fn unwrap_bool_arm(out: &Function, mut v: ValueId) -> Option<ValueId> {
    for _ in 0..6 {
        if !v.is_valid() || v.index() >= out.num_insts() {
            return None;
        }
        if matches!(out.types.shape(out.ty(v)), TypeShape::Bool) {
            return Some(v);
        }
        let r = out.inst(v);
        if r.op == Opcode::Copy {
            v = ValueId(r.a);
        } else if matches!(r.cast_kind(), Some(CastKind::IntToInt | CastKind::Transmute)) {
            let src = ValueId(r.a);
            if matches!(out.types.shape(out.ty(src)), TypeShape::Bool)
                || matches!(out.fact(src), ValueFact::UnsignedRange { max, .. } if max <= 1)
            {
                v = src;
            } else {
                return None;
            }
        } else {
            return None;
        }
    }
    matches!(out.types.shape(out.ty(v)), TypeShape::Bool).then_some(v)
}

/// Unwrap same-width non-float `Copy` / `Transmute` wrappers around a scalar/enum `Select`.
fn unwrap_same_width_select(out: &Function, mut v: ValueId) -> Option<InstRec> {
    let orig_size = out.types.size_of(out.ty(v))?;
    if out.types.shape(out.ty(v)).is_float() || out.vec_width_bits(out.ty(v)).is_some() {
        return None;
    }
    for _ in 0..4 {
        let r = out.get_inst(v)?;
        if r.is_dead() {
            return None;
        }
        if r.op == Opcode::Select {
            return Some(r);
        }
        if r.op == Opcode::Copy
            || (r.cast_kind() == Some(CastKind::Transmute)
                && out.types.size_of(out.ty(ValueId(r.a))) == Some(orig_size)
                && !out.types.shape(out.ty(ValueId(r.a))).is_float()
                && out.vec_width_bits(out.ty(ValueId(r.a))).is_none())
        {
            v = ValueId(r.a);
        } else {
            return None;
        }
    }
    None
}

/// True when 8-byte pointer/niche value `v` is statically proven non-null.
///
/// When `allow_inbounds_gep` is `true` (sound inside `Select(cond, arm, 0)` where the arm
/// is only selected when its original in-bounds path was taken, or on a concrete predecessor
/// edge in `thread_variant_branch_blocks`), also walks through `IndexAddr` and arbitrary
/// `FieldAddr` on a non-null base pointer.
pub(super) fn is_proven_nonnull_ptr(out: &Function, mut v: ValueId, allow_inbounds_gep: bool) -> bool {
    let mut total_off: u64 = 0;
    let mut saw_gep = false;
    for _ in 0..6 {
        let r = out.inst(v);
        if r.is_dead() { return false; }
        if (total_off == 0 || allow_inbounds_gep) && out.types.size_of(out.ty(v)) == Some(8) {
            if matches!(out.fact(v), ValueFact::NonNull | ValueFact::UnsignedRange { min: 1.., .. })
                || out.types.is_thin_non_null(out.ty(v))
                || out
                    .types
                    .scalar_valid_range(out.ty(v))
                    .is_some_and(|vr| vr.bits() == 64 && vr.start() > 0 && vr.start() <= vr.end())
            {
                return true;
            }
            if !saw_gep && total_off == 0 && r.op == Opcode::MakeVariant && excludes_zero_word(out, out.ty(v), r.aux) {
                return true;
            }
        }
        match r.op {
            Opcode::SlotAddr => {
                return allow_inbounds_gep
                    || out.slots.get(r.aux as usize).is_some_and(|slot| total_off <= u64::from(slot.size));
            }
            Opcode::SymbolAddr if total_off == 0 || allow_inbounds_gep => {
                return !out.is_weak_extern_symbol(kfrc_cfg_ir::ir::SymbolId(r.aux));
            }
            Opcode::Const if total_off == 0 || allow_inbounds_gep => {
                return matches!(
                    out.consts.get(r.aux as usize),
                    Some(ConstData::SymbolAddress { symbol, addend })
                        if !(*addend == 0 && out.is_weak_extern_symbol(*symbol))
                );
            }
            Opcode::FieldAddr => {
                let Some(next_off) = total_off.checked_add(u64::from(r.aux)) else {
                    return false;
                };
                total_off = next_off;
                saw_gep = true;
                v = ValueId(r.a);
            }
            Opcode::IndexAddr if allow_inbounds_gep => {
                saw_gep = true;
                v = ValueId(r.a);
            }
            Opcode::Copy => v = ValueId(r.a),
            Opcode::Cast
                if matches!(decode_cast(r.aux), CastKind::PtrToPtr | CastKind::Transmute | CastKind::IntToInt)
                    && out.types.size_of(out.ty(v)) == Some(8)
                    && out.types.size_of(out.ty(ValueId(r.a))) == Some(8) =>
            {
                v = ValueId(r.a);
            }
            _ => return false,
        }
    }
    false
}

fn pred_to_mask(op: BinaryOp) -> Option<u8> {
    match op {
        BinaryOp::Lt => Some(0b001),
        BinaryOp::Eq => Some(0b010),
        BinaryOp::Gt => Some(0b100),
        BinaryOp::Le => Some(0b011),
        BinaryOp::Ne => Some(0b101),
        BinaryOp::Ge => Some(0b110),
        _ => None,
    }
}

fn mask_to_pred(mask: u8) -> Option<BinaryOp> {
    match mask {
        0b001 => Some(BinaryOp::Lt),
        0b010 => Some(BinaryOp::Eq),
        0b100 => Some(BinaryOp::Gt),
        0b011 => Some(BinaryOp::Le),
        0b101 => Some(BinaryOp::Ne),
        0b110 => Some(BinaryOp::Ge),
        _ => None,
    }
}

#[inline]
const fn swap_pred_mask(m: u8) -> u8 {
    ((m & 0b001) << 2) | (m & 0b010) | ((m & 0b100) >> 2)
}

fn are_bool_negations(out: &Function, x: ValueId, y: ValueId) -> bool {
    let x = unwrap_bool_arm(out, x).unwrap_or(x);
    let y = unwrap_bool_arm(out, y).unwrap_or(y);
    if !x.is_valid() || !y.is_valid() || x.index() >= out.num_insts() || y.index() >= out.num_insts() {
        return false;
    }
    let xr = out.inst(x);
    let yr = out.inst(y);
    if xr.is_dead() || yr.is_dead() {
        return false;
    }
    if (xr.op == Opcode::UnaryOp && decode_unop(xr.aux) == UnaryOp::Not && ValueId(xr.a) == y)
        || (yr.op == Opcode::UnaryOp && decode_unop(yr.aux) == UnaryOp::Not && ValueId(yr.a) == x)
    {
        return true;
    }
    if xr.op != Opcode::BinOp || yr.op != Opcode::BinOp || xr.is_pinned() || yr.is_pinned() {
        return false;
    }
    let (Some(mx), Some(my)) = (pred_to_mask(decode_binop(xr.aux)), pred_to_mask(decode_binop(yr.aux))) else {
        return false;
    };
    let (xa, xb) = (ValueId(xr.a), ValueId(xr.b));
    let (ya, yb) = (ValueId(yr.a), ValueId(yr.b));
    if out.types.shape(out.ty(xa)).is_float() || out.scalar_int_info(out.ty(xa)).is_none() {
        return false;
    }
    let my_aligned = if xa == ya && xb == yb {
        my
    } else if xa == yb && xb == ya {
        swap_pred_mask(my)
    } else {
        return false;
    };
    let x_ord = !matches!(decode_binop(xr.aux), BinaryOp::Eq | BinaryOp::Ne);
    let y_ord = !matches!(decode_binop(yr.aux), BinaryOp::Eq | BinaryOp::Ne);
    if x_ord && y_ord && xr.is_signed() != yr.is_signed() {
        return false;
    }
    mx == (my_aligned ^ 0b111)
}

fn try_fold_sentinel_bool_cmp(
    out: &mut Function,
    cond: ValueId,
    bool_arm: ValueId,
    cond_holds_for_bool: bool,
    want_bool_true: bool,
    invert_result: bool,
    rewrite: &mut Rewrite<'_>,
) -> Option<ValueId> {
    let c_val = unwrap_bool_arm(out, cond)?;
    let b_val = unwrap_bool_arm(out, bool_arm)?;
    let c_rec = out.inst(c_val);
    let b_rec = out.inst(b_val);
    if c_rec.is_dead() || b_rec.is_dead() || c_rec.is_pinned() || b_rec.is_pinned() {
        return None;
    }
    if c_rec.op != Opcode::BinOp || b_rec.op != Opcode::BinOp {
        return None;
    }
    let c_op = decode_binop(c_rec.aux);
    let b_op = decode_binop(b_rec.aux);
    let mut mc = pred_to_mask(c_op)?;
    let mut mb = pred_to_mask(b_op)?;
    let (ca, cb) = (ValueId(c_rec.a), ValueId(c_rec.b));
    let (ba, bb) = (ValueId(b_rec.a), ValueId(b_rec.b));
    if out.types.shape(out.ty(ba)).is_float() || out.scalar_int_info(out.ty(ba)).is_none() {
        return None;
    }
    if ca == bb && cb == ba {
        mc = swap_pred_mask(mc);
    } else if ca != ba || cb != bb {
        return None;
    }
    let c_ord = !matches!(c_op, BinaryOp::Eq | BinaryOp::Ne);
    let b_ord = !matches!(b_op, BinaryOp::Eq | BinaryOp::Ne);
    if c_ord && b_ord && c_rec.is_signed() != b_rec.is_signed() {
        return None;
    }
    let signed = if b_ord { b_rec.is_signed() } else { c_rec.is_signed() };
    if !cond_holds_for_bool {
        mc ^= 0b111;
    }
    if !want_bool_true {
        mb ^= 0b111;
    }
    let mut m = mc & mb;
    if invert_result {
        m ^= 0b111;
    }
    if m == 0 {
        return Some(rewrite.fold_const(out, 0));
    }
    if m == 0b111 {
        return Some(rewrite.fold_const(out, 1));
    }
    let op = mask_to_pred(m)?;
    let bool_ty = out.types.intern_bool();
    let cmp_v = rewrite.emit_as(
        out,
        InstRec::binop(op, signed, ba.0, bb.0),
        bool_ty,
        ValueFact::UnsignedRange { min: 0, max: 1 },
    );
    rewrite.stats.constants_folded += 1;
    if rewrite.ty == bool_ty {
        return Some(cmp_v);
    }
    Some(rewrite.emit_as(
        out,
        InstRec::cast(CastKind::IntToInt, cmp_v),
        rewrite.ty,
        ValueFact::UnsignedRange { min: 0, max: 1 },
    ))
}

fn try_fold_lex_pair_select(
    out: &mut Function,
    c: ValueId,
    mut t: ValueId,
    mut e: ValueId,
    ty: TyId,
    rewrite: &mut Rewrite<'_>,
) -> Option<ValueId> {
    let mut c = unwrap_bool_arm(out, c).unwrap_or(c);
    // Unwrap `Not(cond)` on the outer select condition (e.g. from `Ne(sentinel_sel, 2) -> Not(Eq)`).
    if let Some(cr) = out.get_inst(c)
        && cr.op == Opcode::UnaryOp
        && decode_unop(cr.aux) == UnaryOp::Not
    {
        c = ValueId(cr.a);
        std::mem::swap(&mut t, &mut e);
    }
    let cr = out.get_inst(c)?;
    if cr.is_dead() || cr.is_pinned() || cr.op != Opcode::BinOp {
        return None;
    }
    let c_op = decode_binop(cr.aux);
    let (lo_arm, hi_arm) = match c_op {
        BinaryOp::Eq => (t, e),
        BinaryOp::Ne => (e, t),
        _ => return None,
    };
    let (eq_a, eq_b) = (ValueId(cr.a), ValueId(cr.b));
    if out.scalar_int_info(out.ty(eq_a)).is_none_or(|(bits, _)| bits != 64)
        || out.scalar_int_info(out.ty(eq_b)).is_none_or(|(bits, _)| bits != 64)
    {
        return None;
    }
    let lo_v = unwrap_bool_arm(out, lo_arm)?;
    let hi_v = unwrap_bool_arm(out, hi_arm)?;
    let lo_r = out.get_inst(lo_v)?;
    let hi_r = out.get_inst(hi_v)?;
    if lo_r.is_dead() || hi_r.is_dead() || lo_r.is_pinned() || hi_r.is_pinned() {
        return None;
    }
    if lo_r.op != Opcode::BinOp || hi_r.op != Opcode::BinOp || lo_r.is_signed() {
        return None;
    }
    let lo_op = decode_binop(lo_r.aux);
    let hi_op = decode_binop(hi_r.aux);
    if !matches!(lo_op, BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge)
        || !matches!(hi_op, BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge)
    {
        return None;
    }
    let (lo_a, lo_b) = (ValueId(lo_r.a), ValueId(lo_r.b));
    let (hi_a, hi_b) = (ValueId(hi_r.a), ValueId(hi_r.b));
    if out.scalar_int_info(out.ty(lo_a)).is_none_or(|(bits, _)| bits != 64)
        || out.scalar_int_info(out.ty(lo_b)).is_none_or(|(bits, _)| bits != 64)
    {
        return None;
    }
    if !((hi_a == eq_a && hi_b == eq_b) || (hi_a == eq_b && hi_b == eq_a)) {
        return None;
    }
    let lo_is_lt = matches!(lo_op, BinaryOp::Lt | BinaryOp::Le);
    let hi_is_lt = matches!(hi_op, BinaryOp::Lt | BinaryOp::Le);
    let (hi_lhs, hi_rhs) = if lo_is_lt == hi_is_lt { (hi_a, hi_b) } else { (hi_b, hi_a) };
    let hi_signed = hi_r.is_signed();
    let ty128 = out.types.intern_int(kfrc_body::IntegerWidth::W128, hi_signed);
    let bool_ty = out.types.intern_bool();
    let lhs128 = rewrite.emit_as(
        out,
        InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, lo_a.0, hi_lhs.0),
        ty128,
        ValueFact::Unknown,
    );
    let rhs128 = rewrite.emit_as(
        out,
        InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, lo_b.0, hi_rhs.0),
        ty128,
        ValueFact::Unknown,
    );
    let cmp_v = rewrite.emit_as(
        out,
        InstRec::binop(lo_op, hi_signed, lhs128.0, rhs128.0),
        bool_ty,
        ValueFact::UnsignedRange { min: 0, max: 1 },
    );
    rewrite.stats.constants_folded += 1;
    if ty == bool_ty {
        return Some(cmp_v);
    }
    let cast = InstRec::cast(CastKind::IntToInt, cmp_v);
    Some(rewrite.emit_as(out, cast, ty, ValueFact::UnsignedRange { min: 0, max: 1 }))
}

/// One output value. Intermediates may have different types and facts,
/// and do not count as additional folds of the original instruction.
struct Rewrite<'a> {
    bb: BlockId,
    ty: TyId,
    fact: ValueFact,
    gvn: &'a mut HashMap<GvnKey, ValueId>,
    stats: &'a mut ForwardStats,
}

impl Rewrite<'_> {
    fn emit(&mut self, out: &mut Function, rec: InstRec) -> ValueId {
        self.emit_as(out, rec, self.ty, self.fact)
    }

    fn emit_as(&mut self, out: &mut Function, rec: InstRec, ty: TyId, fact: ValueFact) -> ValueId {
        emit_gvn_inst(out, self.bb, rec, ty, fact, self.gvn, self.stats)
    }

    fn folded(&mut self, value: ValueId) -> ValueId {
        self.stats.constants_folded += 1;
        value
    }

    fn fold_const(&mut self, out: &mut Function, value: u64) -> ValueId {
        let v = emit_const_scalar(out, self.bb, value, self.ty, self.gvn);
        self.folded(v)
    }

    fn fold_inst(&mut self, out: &mut Function, rec: InstRec) -> ValueId {
        let v = self.emit(out, rec);
        self.folded(v)
    }

    fn predicate(&mut self, out: &mut Function, pred: Predicate, fact: ValueFact) -> ValueId {
        match pred {
            Predicate::Constant(b) => emit_const_scalar(out, self.bb, u64::from(b), self.ty, self.gvn),
            Predicate::Compare(r) => self.emit_as(out, r, self.ty, fact),
        }
    }

    fn select_predicate(&mut self, out: &mut Function, cond: ValueId, t: Predicate, e: Predicate) -> ValueId {
        if let (Predicate::Constant(a), Predicate::Constant(b)) = (t, e) {
            if a == b {
                return self.fold_const(out, u64::from(a));
            }
            if out.ty(cond) == self.ty {
                return if a { self.folded(cond) } else { self.fold_inst(out, InstRec::unary(UnaryOp::Not, cond)) };
            }
        }
        let boolean = ValueFact::UnsignedRange { min: 0, max: 1 };
        let a = self.predicate(out, t, boolean);
        let b = self.predicate(out, e, boolean);
        if a == b { self.folded(a) } else { self.fold_inst(out, InstRec::select(cond, a, b)) }
    }

    fn aggregate(&mut self, out: &mut Function, chosen: ValueId) -> Option<ValueId> {
        let v = coerce_extracted_value(out, self.bb, chosen, self.ty, self.gvn, self.stats)?;
        self.stats.aggregates_folded += 1;
        Some(v)
    }

    fn intern(
        &mut self,
        out: &mut Function,
        key: GvnKey,
        build: impl FnOnce(&mut Function) -> (InstRec, ValueFact),
    ) -> ValueId {
        match self.gvn.entry(key) {
            Entry::Occupied(hit) => {
                self.stats.gvn_hits += 1;
                *hit.get()
            }
            Entry::Vacant(slot) => {
                let (rec, fact) = build(out);
                *slot.insert(out.append_inst(self.bb, rec, self.ty, fact))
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

    let mut rewrite = Rewrite { bb, ty, fact, gvn, stats };
    match rec.op {
        Opcode::Copy => {
            let src = path_facts.fold_dominated_select(out, resolve_val(val_map, ValueId(rec.a)));
            // L6 + Stage 2b: Never silently strip cross-bank (`Float <-> Int`, `Vec* <-> Int`,
            // or mismatched vector width) Copy; emit explicit Transmute!
            let dst_is_float = out.types.shape(ty).is_float();
            let src_is_float = out.types.shape(out.ty(src)).is_float();
            let dst_vec = out.vec_width_bits(ty);
            let src_vec = out.vec_width_bits(out.ty(src));
            if dst_is_float != src_is_float || dst_vec != src_vec {
                let nrec = InstRec::cast(CastKind::Transmute, src);
                out.emit(bb, nrec, ty)
            } else {
                src
            }
        }

        Opcode::Const => {
            let data = input.consts[rec.aux as usize].clone();
            let constant = |id| InstRec::new(Opcode::Const, rec.alias, id, 0, 0);
            match data {
                ConstData::Scalar(c) if !out.types.is_wider_than_word(ty) => {
                    emit_const_scalar(out, bb, c as u64, ty, rewrite.gvn)
                }
                ConstData::VecZero => {
                    // Vector zeros share a key independent of the constant pool index.
                    let key = GvnKey { flags: 0xff, ..GvnKey::new(constant(u32::MAX), ty) };
                    rewrite.intern(out, key, |out| (constant(out.add_const(data).0), ValueFact::Unknown))
                }
                _ => {
                    let scalar = matches!(data, ConstData::Scalar(_));
                    let symbol = matches!(data, ConstData::SymbolAddress { .. });
                    let inst = constant(out.add_const(data).0);
                    if symbol {
                        rewrite.intern(out, GvnKey::new(inst, ty), |_| (inst, fact))
                    } else if scalar {
                        out.emit(bb, inst, ty)
                    } else {
                        out.append_inst(bb, inst, ty, fact)
                    }
                }
            }
        }

        // --- First-class Semantic Aggregate / Variant / Slice Folding ---
        Opcode::Field => {
            let base = resolve_val(val_map, ValueId(rec.a));
            let brec = out.inst(base);
            if let Some(folded) = try_fold_checked_binop_field(out, bb, base, rec.aux, ty, rewrite.gvn, rewrite.stats) {
                return folded;
            }
            let field = match brec.op {
                Opcode::MakeSlice | Opcode::PackWords if out.types.size_of(ty) == Some(8) => {
                    match crate::semantic::field_offset(out, base, rec.aux, ty) {
                        Some(0) => Some(brec.a),
                        Some(8) => Some(brec.b),
                        _ => None,
                    }
                }
                Opcode::MakeAggregate => out.extra_slice(brec.a, brec.b).get(rec.aux as usize).copied(),
                _ => None,
            };
            if let Some(raw) = field
                && let Some(v) = rewrite.aggregate(out, ValueId(raw))
            {
                return v;
            }
            if brec.op == Opcode::UpdateField {
                let mut cur = base;
                // The update itself and up to eight predecessors.
                for _ in 0..=8 {
                    let r = out.inst(cur);
                    match r.op {
                        Opcode::UpdateField if r.aux != rec.aux => cur = ValueId(r.a),
                        Opcode::UpdateField => {
                            rewrite.stats.aggregates_folded += 1;
                            return ValueId(r.b);
                        }
                        Opcode::MakeAggregate => {
                            if let Some(&raw) = out.extra_slice(r.a, r.b).get(rec.aux as usize) {
                                rewrite.stats.aggregates_folded += 1;
                                return ValueId(raw);
                            }
                            break;
                        }
                        _ => break,
                    }
                }
            }
            rewrite.emit(out, InstRec::new(Opcode::Field, AliasDomain::NONE, rec.aux, base.0, 0))
        }

        Opcode::Discriminant => {
            let base = resolve_val(val_map, ValueId(rec.a));
            // The machine representation of Ordering::Less is the byte 0xff.
            // A signed discriminant compares as -1, including on Switch edges.
            // Keep the conversion explicit; substituting the enum itself loses
            // the integer type and compares zero-extended 255 against -1.
            let allow_3way = !kfrc_cfg_ir::PassEnv::get().is_disabled("three_way_cmp_switch");
            let base_is_direct_cmp =
                out.inst(base).op == Opcode::BinOp && decode_binop(out.inst(base).aux) == BinaryOp::Cmp;
            let base_unwraps_cmp = base_is_direct_cmp
                || (allow_3way
                    && (unwrap_three_way_cmp(out, base).is_some() || unwrap_select_three_way_cmp(out, base).is_some()));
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
                    rewrite.stats.variants_folded += 1;
                    return emit_const_scalar(out, bb, dval, ty, rewrite.gvn);
                }
                if let Some(tag) = el.tag
                    && matches!(el.encoding, kfrc_body::TagEncoding::Direct { .. })
                    && out.scalar_int_info(tag.ty) == Some((8, true))
                {
                    let cast = |src: ValueId| InstRec::cast(CastKind::IntToInt, src);
                    let signed = rewrite.emit_as(out, cast(base), tag.ty, ValueFact::Unknown);
                    rewrite.stats.variants_folded += 1;
                    return if tag.ty == ty {
                        signed
                    } else {
                        rewrite.emit_as(out, cast(signed), ty, ValueFact::Unknown)
                    };
                }
            }
            if out.inst(base).op == Opcode::PackWords
                && let Some(tag_c) = const_scalar_of(out, ValueId(out.inst(base).a))
                && let Some(el) = out.types.enum_layout(out.ty(base))
                && matches!(el.encoding, kfrc_body::TagEncoding::Direct { .. })
            {
                rewrite.stats.variants_folded += 1;
                return emit_const_scalar(out, bb, tag_c, ty, rewrite.gvn);
            }
            let known_var = match out.fact(base) {
                ValueFact::KnownVariant(v) => Some(v),
                _ if out.inst(base).op == Opcode::MakeVariant => Some(out.inst(base).aux),
                _ => None,
            };
            if let Some(var) = known_var {
                let disc = out.types.semantic().discriminant(out.ty(base), var).unwrap_or(u128::from(var));
                let dval = kfrc_cfg_ir::abi::normalize_disc_for_ty(out, ty, disc);
                rewrite.stats.variants_folded += 1;
                return emit_const_scalar(out, bb, dval, ty, rewrite.gvn);
            }
            if let Some(disc) = constant_discriminant(out, base, ty) {
                rewrite.stats.variants_folded += 1;
                return emit_const_scalar(out, bb, disc, ty, rewrite.gvn);
            }
            // Fold `Discriminant(non_null_niche_enum)` and `Discriminant(Select(cond, non_null, 0))`
            // (e.g. `slice.get(i)` / `Zip::next()` `Option<&T>` where 0 is the sole niche variant)!
            // L51: Never assume `NonNull` for a weak undefined extern symbol with zero addend!
            let base_ty = out.ty(base);
            if out.types.size_of(base_ty) == Some(8)
                && let Some(el) = out.types.enum_layout(base_ty)
                && el.tag.is_some_and(|t| t.offset == 0)
                && let kfrc_body::TagEncoding::Niche { untagged_variant, niche_variants, niche_start } = &el.encoding
                && *niche_start == 0
                && niche_variants.start() == niche_variants.end()
            {
                let d_some = kfrc_cfg_ir::abi::normalize_disc_for_ty(
                    out,
                    ty,
                    out.types.semantic().discriminant(base_ty, *untagged_variant).unwrap_or(u128::from(*untagged_variant)),
                );
                let base_is_nonnull = out.fact(base) == ValueFact::NonNull
                    || (!PassEnv::get().is_disabled("reduce_select_niche")
                        && is_proven_nonnull_ptr(out, base, false));
                if base_is_nonnull {
                    rewrite.stats.variants_folded += 1;
                    return emit_const_scalar(out, bb, d_some, ty, rewrite.gvn);
                }
                if !PassEnv::get().is_disabled("reduce_select_niche")
                    && !PassEnv::get().is_disabled("disc_select_niche")
                    && let Some(sel) = unwrap_same_width_select(out, base)
                {
                    let cond = ValueId(sel.aux);
                    if matches!(out.types.shape(out.ty(cond)), TypeShape::Bool) {
                        let arm_is_zero = |arm: ValueId| -> Option<bool> {
                            if let Some(c) = const_scalar_of(out, arm) {
                                return Some(c == 0);
                            }
                            if is_proven_nonnull_ptr(out, arm, true) {
                                return Some(false);
                            }
                            None
                        };
                        if let (Some(t_zero), Some(e_zero)) = (arm_is_zero(ValueId(sel.a)), arm_is_zero(ValueId(sel.b)))
                        {
                            let d_niche = kfrc_cfg_ir::abi::normalize_disc_for_ty(
                                out,
                                ty,
                                out.types
                                    .semantic()
                                    .discriminant(base_ty, *niche_variants.start())
                                    .unwrap_or(u128::from(*niche_variants.start())),
                            );
                            let dt = if t_zero { d_niche } else { d_some };
                            let de = if e_zero { d_niche } else { d_some };
                            rewrite.stats.variants_folded += 1;
                            if dt == de {
                                return emit_const_scalar(out, bb, dt, ty, rewrite.gvn);
                            }
                            if (dt == 1 && de == 0) || (dt == 0 && de == 1) {
                                let bool_res = if dt == 1 {
                                    cond
                                } else {
                                    rewrite.emit_as(
                                        out,
                                        InstRec::unary(UnaryOp::Not, cond),
                                        out.ty(cond),
                                        ValueFact::UnsignedRange { min: 0, max: 1 },
                                    )
                                };
                                if out.ty(bool_res) == ty {
                                    return bool_res;
                                }
                                if out.scalar_int_info(ty).is_some() {
                                    return rewrite.emit_as(
                                        out,
                                        InstRec::cast(CastKind::IntToInt, bool_res),
                                        ty,
                                        ValueFact::UnsignedRange { min: 0, max: 1 },
                                    );
                                }
                            }
                        }
                    }
                }
            }
            rewrite.emit(out, InstRec::new(Opcode::Discriminant, AliasDomain::NONE, 0, base.0, 0))
        }

        Opcode::VariantPayload => {
            let base = path_facts.fold_dominated_select(out, resolve_val(val_map, ValueId(rec.a)));
            let brec = out.inst(base);
            if brec.op == Opcode::MakeVariant && brec.aux == rec.aux {
                let fields = out.extra_slice(brec.a, brec.b);
                if let Some(&raw) = fields.get(rec.b as usize) {
                    rewrite.stats.variants_folded += 1;
                    return ValueId(raw);
                }
            }
            // Unwrap 8-byte `.rodata` `Const(SymbolAddress)` niche enum payload (e.g.
            // `Option<&'static u8>::Some(&b'=')` -> `&'static u8`), unlocking downstream
            // `.rodata` constant load folding!
            if brec.op == Opcode::Const
                && let Some(&ConstData::SymbolAddress { symbol, addend }) = out.consts.get(brec.aux as usize)
            {
                let base_ty = out.ty(base);
                let is_niche = out
                    .types
                    .enum_layout(base_ty)
                    .is_some_and(|el| matches!(el.encoding, kfrc_body::TagEncoding::Niche { .. }));
                if is_niche && rec.b == 0 && out.types.size_of(base_ty) == Some(8) && out.types.size_of(ty) == Some(8) {
                    let cid = out.add_const(ConstData::SymbolAddress { symbol, addend });
                    let pfact = if addend == 0 && out.is_weak_extern_symbol(symbol) {
                        ValueFact::Unknown
                    } else {
                        ValueFact::NonNull
                    };
                    rewrite.stats.variants_folded += 1;
                    return out.append_inst(bb, InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0), ty, pfact);
                }
            }
            rewrite.emit(out, InstRec::new(Opcode::VariantPayload, AliasDomain::NONE, rec.aux, base.0, rec.b))
        }

        Opcode::SlicePtr | Opcode::SliceLen => {
            let base = resolve_val(val_map, ValueId(rec.a));
            let cur = crate::module_opt::peel_copy_cast(out, base);
            let is_len = rec.op == Opcode::SliceLen;
            if let Some(pair) = crate::semantic::pair_words(out, cur)
                && let Some(value) = rewrite.aggregate(out, pair[usize::from(is_len)])
            {
                return value;
            }
            if is_len && let Some(len) = crate::semantic::slice_len_facts(out, base).and_then(|f| f.as_const()) {
                rewrite.stats.aggregates_folded += 1;
                return emit_const_scalar(out, bb, len, ty, rewrite.gvn);
            }
            let alias = if is_len { AliasDomain::NONE } else { rec.alias };
            rewrite.emit(out, InstRec::new(rec.op, alias, 0, base.0, 0))
        }

        // --- Algebraic & Constant Folding + Scoped GVN + Path-Sensitive BCE ---
        Opcode::BinOp => {
            let l = path_facts.subst_const(out, bb, resolve_val(val_map, ValueId(rec.a)), rewrite.gvn);
            let r = path_facts.subst_const(out, bb, resolve_val(val_map, ValueId(rec.b)), rewrite.gvn);
            let op = decode_binop(rec.aux);

            let int_info = out.scalar_int_info(out.ty(l)).filter(|&(bits, _)| bits > 0 && bits <= 64);
            let is_int_64 = int_info.is_some();
            if int_info.is_none()
                && let Some(answer) = crate::wide_int::compare(out, op, rec.is_signed(), l, r)
            {
                return rewrite.fold_const(out, u64::from(answer));
            }

            let constant =
                |v| const_scalar_of(out, v).or_else(|| if op == BinaryOp::Cmp { ordering_operand(out, v) } else { None });
            if let Some((int_bits, int_ty_signed)) = int_info
                && let (Some(lc), Some(rc)) = (constant(l), constant(r))
                && let Ok(res) =
                    kfrc_cfg_ir::eval::eval_binop_typed(op, lc, rc, int_bits, rec.is_signed() || int_ty_signed)
            {
                return rewrite.fold_const(out, res);
            }

            // General GVN reuse of dominating `CheckedBinOp(op, l, r).0` for wrapping or
            // unchecked `Add`/`Sub`/`Mul` on identical SSA inputs across all scalar widths.
            if !rec.is_pinned()
                && let Some((int_bits, _)) = int_info
                && out.scalar_int_info(ty).is_some_and(|(tb, _)| tb == int_bits)
                && out.scalar_int_info(out.ty(r)).is_some_and(|(rb, _)| rb == int_bits)
            {
                let base_op = match op {
                    BinaryOp::Add | BinaryOp::AddUnchecked => Some((BinaryOp::Add, true)),
                    BinaryOp::Sub | BinaryOp::SubUnchecked => Some((BinaryOp::Sub, false)),
                    BinaryOp::Mul | BinaryOp::MulUnchecked => Some((BinaryOp::Mul, true)),
                    _ => None,
                };
                if let Some((bop, comm)) = base_op {
                    let (ka, kb) = if comm && l.0 > r.0 { (r.0, l.0) } else { (l.0, r.0) };
                    let key = GvnKey {
                        op: Opcode::CheckedBinOp as u8,
                        flags: 0,
                        aux: encode_binop(bop),
                        a: ka,
                        b: kb,
                        c: 1 | (u32::from(int_bits) << 1),
                        ty: 0,
                    };
                    if let Some(&cb_v) = rewrite.gvn.get(&key)
                        && let Some(field0_ty) = out
                            .types
                            .field(out.ty(cb_v), None, 0)
                            .map(|f| f.ty)
                            .or_else(|| match out.types.shape(out.ty(cb_v)) {
                                TypeShape::Tuple(elems) => elems.first().copied(),
                                _ => None,
                            })
                        && out.scalar_int_info(field0_ty).is_some_and(|(fb, _)| fb == int_bits)
                    {
                        rewrite.stats.gvn_hits += 1;
                        let ext = emit_gvn_inst(
                            out,
                            bb,
                            InstRec::new(Opcode::Field, AliasDomain::NONE, 0, cb_v.0, 0),
                            field0_ty,
                            ValueFact::Unknown,
                            rewrite.gvn,
                            rewrite.stats,
                        );
                        if field0_ty == ty {
                            return ext;
                        }
                        return rewrite.emit(out, InstRec::cast(CastKind::IntToInt, ext));
                    }
                }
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
                    let recip_v = emit_const_scalar(out, bb, recip, ty, rewrite.gvn);
                    rewrite.stats.constants_folded += 1;
                    let mut mul_rec = InstRec::binop(BinaryOp::Mul, false, l.0, recip_v.0);
                    mul_rec.flags = rec.flags;
                    return rewrite.emit_as(out, mul_rec, ty, ValueFact::Unknown);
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
                        return rewrite.fold_const(out, u64::from(op == BinaryOp::Ne));
                    }
                }
            }

            // Fold `Eq/Ne(proven_nonnull_ptr, 0)` -> `false` / `true`.
            // Covers: `SymbolAddr` / `Const(SymbolAddress)` (non-weak), `ValueFact::NonNull`,
            // thin non-null Rust types (`&T`/`NonNull`/`Box`/`NonZero*`), and `SlotAddr` /
            // in-bounds `FieldAddr(SlotAddr, off)` through 64-bit ptr/int casts.
            if !PassEnv::get().is_disabled("reduce_select_niche")
                && matches!(op, BinaryOp::Eq | BinaryOp::Ne)
                && ((const_scalar_of(out, r) == Some(0) && is_proven_nonnull_ptr(out, l, false))
                    || (const_scalar_of(out, l) == Some(0) && is_proven_nonnull_ptr(out, r, false)))
            {
                return rewrite.fold_const(out, u64::from(op == BinaryOp::Ne));
            }

            // Test the selected arm against a constant without materializing its payload
            // (generalized from zero-only to arbitrary constant `k` disjoint from the other arm's
            // range/niche, e.g. `Option<ClassUnicodeRange>` niche `0x110000`).
            let sel_niche_enabled = !PassEnv::get().is_disabled("reduce_select_niche");
            let sel_cmp_bits = int_info.map(|(b, _)| b).or_else(|| {
                if !sel_niche_enabled
                    || out.types.shape(out.ty(l)).is_float()
                    || out.vec_width_bits(out.ty(l)).is_some()
                {
                    return None;
                }
                match out.types.size_of(out.ty(l))? {
                    s @ (1 | 2 | 4 | 8) => Some((s * 8) as u8),
                    _ => None,
                }
            });
            if let Some(bits) = sel_cmp_bits
                && matches!(op, BinaryOp::Eq | BinaryOp::Ne)
                && (matches!(out.types.shape(ty), TypeShape::Bool) || out.scalar_int_info(ty).is_some())
            {
                let mask = u64::MAX >> (64 - bits);
                for (value, k_val) in [(l, r), (r, l)] {
                    let Some(k_raw) = const_scalar_of(out, k_val) else { continue; };
                    if !sel_niche_enabled && k_raw != 0 { continue; }
                    let Some(sel) = unwrap_same_width_select(out, value) else { continue; };
                    let cond = ValueId(sel.aux);
                    if !matches!(out.types.shape(out.ty(cond)), TypeShape::Bool) { continue; }
                    let km = k_raw & mask;
                    let arm_eq = |v: ValueId| -> Option<bool> {
                        if let Some(n) = const_scalar_of(out, v) {
                            return Some((n & mask) == km);
                        }
                        if km == 0
                            && (out.fact(v) == ValueFact::NonNull
                                || (sel_niche_enabled && is_proven_nonnull_ptr(out, v, true)))
                        {
                            return Some(false);
                        }
                        if km >= 2 && is_zero_or_one_val(out, v) {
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
                    if let (Some(t_eq), Some(e_eq)) = (arm_eq(ValueId(sel.a)), arm_eq(ValueId(sel.b))) {
                        let want_eq = op == BinaryOp::Eq;
                        rewrite.stats.constants_folded += 1;
                        if t_eq == e_eq {
                            return emit_const_scalar(out, bb, u64::from(t_eq == want_eq), ty, rewrite.gvn);
                        }
                        let bool_res = if t_eq == want_eq {
                            cond
                        } else {
                            let inv = InstRec::unary(UnaryOp::Not, cond);
                            rewrite.emit_as(out, inv, out.ty(cond), ValueFact::UnsignedRange { min: 0, max: 1 })
                        };
                        if out.ty(bool_res) == ty {
                            return bool_res;
                        }
                        return rewrite.emit_as(
                            out,
                            InstRec::cast(CastKind::IntToInt, bool_res),
                            ty,
                            ValueFact::UnsignedRange { min: 0, max: 1 },
                        );
                    }
                    // Sentinel-tag boolean collapse:
                    // `Eq/Ne(Select(c, sentinel, bool_arm), 0|1)` where `sentinel != km` (e.g. `2`)
                    // and both `c` and `bool_arm` are integer predicates on the same `(a, b)`.
                    // Collapses `Eq(Select(Eq(d, 0), 2, Lt(d, 0)), 1) -> Lt(d, 0)` in one step.
                    if km <= 1 {
                        let sel_t = ValueId(sel.a);
                        let sel_e = ValueId(sel.b);
                        let pair = if arm_eq(sel_t) == Some(false) && is_zero_or_one_val(out, sel_e) {
                            Some((sel_e, false))
                        } else if arm_eq(sel_e) == Some(false) && is_zero_or_one_val(out, sel_t) {
                            Some((sel_t, true))
                        } else {
                            None
                        };
                        if let Some((bool_arm, cond_holds_for_bool)) = pair
                            && let Some(folded) = try_fold_sentinel_bool_cmp(
                                out,
                                cond,
                                bool_arm,
                                cond_holds_for_bool,
                                km == 1,
                                op == BinaryOp::Ne,
                                &mut rewrite,
                            )
                        {
                            return folded;
                        }
                    }
                }
            }

            // Apply the same predicate to a direct Ordering and to both
            // arms of a select. Only materialize after both arms match.
            if op.is_predicate() {
                let cmp = const_scalar_of(out, r)
                    .map(|c| (l, c, op))
                    .or_else(|| const_scalar_of(out, l).map(|c| (r, c, op.swapped_predicate())));
                if let Some((v, c, pred)) = cmp {
                    let (bits, signed) = int_info.unwrap_or((8, false));
                    let eval =
                        |arm| eval_three_way_arm_cmp(arm, pred, c, rec.is_signed() || signed, bits, out, path_facts);
                    if let Some((a, b, signed, rep)) = unwrap_three_way_cmp(out, v) {
                        if let Some(p) = eval(ThreeWayArm::Cmp { a, b, signed, rep }) {
                            rewrite.stats.constants_folded += 1;
                            return rewrite.predicate(out, p, fact);
                        }
                    } else if let Some((cond, t, e)) = unwrap_select_three_way_cmp(out, v)
                        && let (Some(a), Some(b)) = (eval(t), eval(e))
                    {
                        return rewrite.select_predicate(out, cond, a, b);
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
                    BinaryOp::Add
                    | BinaryOp::AddUnchecked
                    | BinaryOp::Sub
                    | BinaryOp::SubUnchecked
                    | BinaryOp::BitOr
                    | BinaryOp::BitOrDisjoint
                    | BinaryOp::BitXor
                    | BinaryOp::Shl
                    | BinaryOp::ShlUnchecked
                    | BinaryOp::Shr
                    | BinaryOp::ShrUnchecked
                        if rc == 0 =>
                    {
                        return rewrite.folded(l);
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
                                if ir.is_dead() { break; }
                                let unwrap = ir.op == Opcode::Copy
                                    || matches!(ir.cast_kind(), Some(CastKind::IntToInt | CastKind::Transmute));
                                if unwrap && out.scalar_int_info(out.ty(ValueId(ir.a))) == dst_info {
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
                                BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Sub | BinaryOp::SubUnchecked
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
                            let mask = low_mask(int_bits);
                            let inner_sub = matches!(decode_binop(lrec.aux), BinaryOp::Sub | BinaryOp::SubUnchecked);
                            let outer_sub = matches!(op, BinaryOp::Sub | BinaryOp::SubUnchecked);
                            let d1 = if inner_sub { 0u64.wrapping_sub(c1) } else { c1 };
                            let d2 = if outer_sub { 0u64.wrapping_sub(rc) } else { rc };
                            let net = d1.wrapping_add(d2) & mask;
                            if net == 0 {
                                if let Some(coerced) =
                                    coerce_extracted_value(out, bb, ValueId(lrec.a), ty, rewrite.gvn, rewrite.stats)
                                {
                                    return rewrite.folded(coerced);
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
                                let imm_v = emit_const_scalar(out, bb, imm, ty, rewrite.gvn);
                                let mut nrec = InstRec::new(
                                    Opcode::BinOp,
                                    AliasDomain::NONE,
                                    encode_binop(new_op),
                                    lrec.a,
                                    imm_v.0,
                                );
                                nrec.flags = rec.flags;
                                return rewrite.fold_inst(out, nrec);
                            }
                        }
                    }
                    BinaryOp::Mul | BinaryOp::MulUnchecked | BinaryOp::Div | BinaryOp::DivExact if rc == 1 => {
                        return rewrite.folded(l);
                    }
                    BinaryOp::Mul | BinaryOp::MulUnchecked | BinaryOp::BitAnd if rc == 0 => {
                        return rewrite.fold_const(out, 0);
                    }
                    // `x * 2^k` -> `x << k` (only when `k < int_bits`)
                    BinaryOp::Mul | BinaryOp::MulUnchecked
                        if rc.is_power_of_two() && (rc.trailing_zeros() as u64) < int_bits_u64 =>
                    {
                        let shift = rc.trailing_zeros() as u64;
                        let sh_val = emit_const_scalar(out, bb, shift, ty, rewrite.gvn);
                        let mut nrec = InstRec::binop(BinaryOp::Shl, false, l.0, sh_val.0);
                        nrec.flags = rec.flags;
                        return rewrite.fold_inst(out, nrec);
                    }
                    // Unsigned `x / 2^k` -> `x >> k` (only when `k < int_bits`)
                    BinaryOp::Div | BinaryOp::DivExact
                        if !rec.is_signed() && rc.is_power_of_two() && (rc.trailing_zeros() as u64) < int_bits_u64 =>
                    {
                        let shift = rc.trailing_zeros() as u64;
                        let sh_val = emit_const_scalar(out, bb, shift, ty, rewrite.gvn);
                        let nrec = InstRec::binop(BinaryOp::Shr, false, l.0, sh_val.0);
                        return rewrite.fold_inst(out, nrec);
                    }
                    // Engine B: Unsigned `(x / C1) / C2 -> x / (C1 * C2)` (or `0` on overflow)!
                    // Always fold to `0` on overflow; only combine `x / (C1 * C2)` when `x / C1`
                    // has a single use so `(q = x / C, r = x % C)` keeps sharing one `mul`!
                    BinaryOp::Div | BinaryOp::DivExact if !rec.is_signed() && rc >= 2 => {
                        let lrec = out.inst(l);
                        let orig_l_uses = input.inst(ValueId(rec.a)).uses;
                        if lrec.op == Opcode::BinOp
                            && !lrec.is_signed()
                            && matches!(decode_binop(lrec.aux), BinaryOp::Div | BinaryOp::DivExact)
                            && let Some(c1) = const_scalar_of(out, ValueId(lrec.b))
                            && let Some(rule) = crate::algebra::simplify_unsigned_div_div(c1, rc, int_bits_u64 as u32)
                        {
                            match rule {
                                crate::algebra::AlgebraRewrite::Const(v) => {
                                    return rewrite.fold_const(out, v);
                                }
                                crate::algebra::AlgebraRewrite::BinOpConst { op, new_rhs } if orig_l_uses <= 1 => {
                                    rewrite.stats.constants_folded += 1;
                                    let c_val = emit_const_scalar(out, bb, new_rhs, ty, rewrite.gvn);
                                    let mut nrec = InstRec::new(
                                        Opcode::BinOp,
                                        AliasDomain::NONE,
                                        encode_binop(op),
                                        lrec.a,
                                        c_val.0,
                                    );
                                    if matches!(op, BinaryOp::Div | BinaryOp::DivExact | BinaryOp::Rem) {
                                        nrec.flags |= kfrc_cfg_ir::ir::inst_flags::PINNED;
                                    }
                                    return rewrite.emit(out, nrec);
                                }
                                _ => {}
                            }
                        }
                    }
                    // Engine B: Unsigned `((x / C1) / C2 ...) <cmp> K -> x <cmp'> thresh`
                    // (walks nested constant divisions so branches resolve directly on `x`
                    // without duplicating any `(div, rem)` hardware multiplies!).
                    BinaryOp::Gt | BinaryOp::Ge | BinaryOp::Lt | BinaryOp::Le if !rec.is_signed() => {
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
                                    && matches!(decode_binop(crec.aux), BinaryOp::Div | BinaryOp::DivExact)
                                    && let Some(c1) = const_scalar_of(out, ValueId(crec.b))
                                    && let Some(rule) = crate::algebra::simplify_unsigned_div_cmp(
                                        c1,
                                        cur_op,
                                        cur_k,
                                        u32::from(lhs_bits),
                                    )
                                {
                                    rewrote = true;
                                    match rule {
                                        crate::algebra::AlgebraRewrite::Const(v) => {
                                            folded_const = Some(v);
                                            break;
                                        }
                                        crate::algebra::AlgebraRewrite::BinOpConst { op: next_op, new_rhs } => {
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
                                return rewrite.fold_const(out, v);
                            }
                            if rewrote {
                                rewrite.stats.constants_folded += 1;
                                let lhs_ty = out.ty(cur_val);
                                let c_val = emit_const_scalar(out, bb, cur_k, lhs_ty, rewrite.gvn);
                                let nrec = InstRec::new(
                                    Opcode::BinOp,
                                    AliasDomain::NONE,
                                    encode_binop(cur_op),
                                    cur_val.0,
                                    c_val.0,
                                );
                                return rewrite.emit(out, nrec);
                            }
                        }
                    }
                    // Engine B: Combine chained wrapping constant additions `(x + c1) + c2 -> x + (c1 + c2)`
                    // (folds `lea 1(%r), %d; inc %d` in 2x/4x unrolled loops into single `lea 2(%r), %d`!).
                    BinaryOp::Add if rc != 0 && int_bits_u64 <= 64 => {
                        let lrec = out.inst(l);
                        if lrec.binary_op() == Some(BinaryOp::Add)
                            && let Some(c1) = const_scalar_of(out, ValueId(lrec.b))
                        {
                            let mask = low_mask(int_bits);
                            let sum = c1.wrapping_add(rc) & mask;
                            rewrite.stats.constants_folded += 1;
                            if sum == 0 {
                                return ValueId(lrec.a);
                            }
                            let c_val = emit_const_scalar(out, bb, sum, ty, rewrite.gvn);
                            let nrec = InstRec::binop(BinaryOp::Add, false, lrec.a, c_val.0);
                            return rewrite.emit(out, nrec);
                        }
                    }
                    // `x % 1` -> `0`
                    BinaryOp::Rem if rc == 1 => {
                        return rewrite.fold_const(out, 0);
                    }
                    // Unsigned `x % 2^k` -> `x & (2^k - 1)` (eliminates hardware `divq`!)
                    BinaryOp::Rem if !rec.is_signed() && rc.is_power_of_two() => {
                        let mask_val = emit_const_scalar(out, bb, rc - 1, ty, rewrite.gvn);
                        let nrec = InstRec::binop(BinaryOp::BitAnd, false, l.0, mask_val.0);
                        return rewrite.fold_inst(out, nrec);
                    }
                    // Shift-chain & mask-chain combining:
                    // `(x >> a) >> b -> x >> (a + b)`, `(x << a) << b -> x << (a + b)`,
                    // `(zext_narrow(x) << a) >> b -> x << (a - b) / x >> (b - a)`,
                    // `(x & m1) & m2 -> x & (m1 & m2)`.
                    BinaryOp::Shr | BinaryOp::ShrUnchecked if !rec.is_signed() && rc < int_bits_u64 => {
                        let bits = int_bits_u64;
                        let lrec = out.inst(l);
                        // Unsigned `(lo | (hi << rc)) >> rc -> hi` when `lo < (1 << rc)` and
                        // `hi` fits in `bits - rc` unsigned bits (zero-cost SROA bit-unpack).
                        if matches!(lrec.binary_op(), Some(BinaryOp::BitOr | BinaryOp::BitOrDisjoint)) && rc > 0 {
                            let fits_below = |val: ValueId, shift: u64| -> bool {
                                let r = out.inst(val);
                                if r.cast_kind() == Some(CastKind::IntToInt) {
                                    let st = out.ty(ValueId(r.a));
                                    if out.scalar_int_info(st).is_some_and(|(sb, sgn)| !sgn && u64::from(sb) <= shift) {
                                        return true;
                                    }
                                }
                                let lim = if shift >= 64 { u64::MAX } else { (1u64 << shift) - 1 };
                                match out.fact(val) {
                                    ValueFact::Const(c) => c <= lim,
                                    ValueFact::UnsignedRange { max, .. } => max <= lim,
                                    _ => false,
                                }
                            };
                            let extract_shifted = |val: ValueId| -> Option<ValueId> {
                                let r = out.inst(val);
                                if matches!(r.binary_op(), Some(BinaryOp::Shl | BinaryOp::ShlUnchecked))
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
                                return rewrite.folded(hi);
                            }
                            if let Some(hi) = extract_shifted(oa)
                                && fits_below(ob, rc)
                            {
                                return rewrite.folded(hi);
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
                                let sh_val = emit_const_scalar(out, bb, prev_c + rc, ty, rewrite.gvn);
                                let nrec = InstRec::binop(BinaryOp::Shr, false, lrec.a, sh_val.0);
                                return rewrite.fold_inst(out, nrec);
                            }
                            // `(zext(narrow) << a) >> b`: safe when `narrow_bits + a <= bits`.
                            if matches!(lop, BinaryOp::Shl | BinaryOp::ShlUnchecked) && prev_c < bits {
                                let base = ValueId(lrec.a);
                                let base_fits = match out.inst(base).op {
                                    Opcode::Cast if decode_cast(out.inst(base).aux) == CastKind::IntToInt => {
                                        let src_ty = out.ty(ValueId(out.inst(base).a));
                                        out.scalar_int_info(src_ty)
                                            .is_some_and(|(sb, sgn)| !sgn && (sb as u64) + prev_c <= bits)
                                    }
                                    _ => match out.fact(base) {
                                        ValueFact::UnsignedRange { max, .. } => {
                                            max <= (u64::MAX >> (64 - bits + prev_c))
                                        }
                                        _ => false,
                                    },
                                };
                                if base_fits {
                                    rewrite.stats.constants_folded += 1;
                                    if prev_c == rc {
                                        return base;
                                    } else if prev_c > rc {
                                        let sh_val = emit_const_scalar(out, bb, prev_c - rc, ty, rewrite.gvn);
                                        let nrec = InstRec::binop(BinaryOp::Shl, false, base.0, sh_val.0);
                                        return rewrite.emit(out, nrec);
                                    } else {
                                        let sh_val = emit_const_scalar(out, bb, rc - prev_c, ty, rewrite.gvn);
                                        let nrec = InstRec::binop(BinaryOp::Shr, false, base.0, sh_val.0);
                                        return rewrite.emit(out, nrec);
                                    }
                                }
                            }
                        }
                    }
                    BinaryOp::Shl | BinaryOp::ShlUnchecked => {
                        let bits = int_bits_u64;
                        let lrec = out.inst(l);
                        if matches!(lrec.binary_op(), Some(BinaryOp::Shl | BinaryOp::ShlUnchecked))
                            && let Some(prev_c) = const_scalar_of(out, ValueId(lrec.b))
                            && prev_c.saturating_add(rc) < bits
                        {
                            let sh_val = emit_const_scalar(out, bb, prev_c + rc, ty, rewrite.gvn);
                            let nrec = InstRec::binop(BinaryOp::Shl, false, lrec.a, sh_val.0);
                            return rewrite.fold_inst(out, nrec);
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
                            && !out.types.shape(out.ty(ValueId(lrec.a))).is_float()
                            && let Some(inv_op) = decode_binop(lrec.aux).inverted_predicate()
                        {
                            let nrec = InstRec::binop(inv_op, lrec.is_signed(), lrec.a, lrec.b);
                            return rewrite.fold_inst(out, nrec);
                        }
                    }
                    BinaryOp::BitAnd => {
                        // P6: Fold redundant `x & mask` when `x` is already proven to have zero
                        // bits outside `mask` (via `UnsignedRange`, `KnownBits`, prior `BitAnd`,
                        // or unsigned zero-extending `Cast(IntToInt)`).
                        let redundant_mask = if out.same_bank_and_scalar_width(ty, out.ty(l)) {
                            let by_fact = match out.fact(l) {
                                ValueFact::UnsignedRange { max, .. } => (rc & rc.wrapping_add(1)) == 0 && max <= rc,
                                _ => false,
                            };
                            let by_cast = {
                                let lrec = out.inst(l);
                                lrec.cast_kind() == Some(CastKind::IntToInt)
                                    && out.scalar_int_info(out.ty(ValueId(lrec.a))).is_some_and(|(sb, signed)| {
                                        !signed && sb > 0 && sb < 64 && (((1u64 << sb) - 1) & !rc) == 0
                                    })
                            };
                            let by_semantic = !kfrc_cfg_ir::PassEnv::get().is_disabled("semantic_lattice_v2")
                                && if !kfrc_cfg_ir::PassEnv::get().is_disabled("semantic_query_wiring") {
                                    crate::semantic::SemanticQuery::with_block_rel(out, &[], Some(&path_facts.rel))
                                        .is_mask_redundant(l, rc, None)
                                } else {
                                    crate::semantic::seed_value_facts(out, l).is_some_and(|sf| sf.is_mask_redundant(rc))
                                };
                            by_fact || by_cast || by_semantic
                        } else {
                            false
                        };
                        if redundant_mask {
                            return rewrite.folded(l);
                        }
                        let lrec = out.inst(l);
                        if lrec.binary_op() == Some(BinaryOp::BitAnd)
                            && let Some(prev_c) = const_scalar_of(out, ValueId(lrec.b))
                        {
                            let combined = prev_c & rc;
                            if combined == prev_c && out.same_bank_and_scalar_width(ty, out.ty(l)) {
                                return rewrite.folded(l);
                            }
                            let mask_val = emit_const_scalar(out, bb, combined, ty, rewrite.gvn);
                            let nrec = InstRec::binop(BinaryOp::BitAnd, false, lrec.a, mask_val.0);
                            return rewrite.fold_inst(out, nrec);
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
                            && matches!(decode_binop(lrec.aux), BinaryOp::Sub | BinaryOp::SubUnchecked)
                            && !out.types.shape(out.ty(ValueId(lrec.a))).is_float()
                            && out.ty(ValueId(lrec.a)) == out.ty(ValueId(lrec.b))
                            && out.ty(ValueId(lrec.a)) == out.ty(l)
                        {
                            let mut nrec =
                                InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(op), lrec.a, lrec.b);
                            if rec.is_signed() {
                                nrec.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
                            }
                            return rewrite.fold_inst(out, nrec);
                        }
                        if lrec.binary_op() == Some(BinaryOp::BitAnd)
                            && const_scalar_of(out, ValueId(lrec.b)) == Some(1)
                        {
                            let srec = out.inst(ValueId(lrec.a));
                            if srec.op == Opcode::BinOp
                                && !srec.is_signed()
                                && matches!(decode_binop(srec.aux), BinaryOp::Shr | BinaryOp::ShrUnchecked)
                                && let Some(k) = const_scalar_of(out, ValueId(srec.b))
                                && k > 0
                                && k < 31
                            {
                                let x_val = ValueId(srec.a);
                                let x_ty = out.ty(x_val);
                                if out.scalar_int_info(x_ty).is_some_and(|(xb, _)| k < u64::from(xb)) {
                                    let bit_mask = emit_const_scalar(out, bb, 1u64 << k, x_ty, rewrite.gvn);
                                    let test = InstRec::binop(BinaryOp::BitAnd, false, x_val.0, bit_mask.0);
                                    let masked = rewrite.emit_as(out, test, x_ty, ValueFact::Unknown);
                                    let z_val = emit_const_scalar(out, bb, 0, x_ty, rewrite.gvn);
                                    let cmp_rec = InstRec::new(
                                        Opcode::BinOp,
                                        AliasDomain::NONE,
                                        encode_binop(op),
                                        masked.0,
                                        z_val.0,
                                    );
                                    return rewrite.fold_inst(out, cmp_rec);
                                }
                            }
                        }
                    }
                    _ => {}
                }
                if matches!((op, rc), (BinaryOp::Ne, 0) | (BinaryOp::Eq, 1)) && is_zero_or_one_val(out, l) {
                    rewrite.stats.constants_folded += 1;
                    if out.ty(l) == ty {
                        return l;
                    }
                    let lrec = out.inst(l);
                    if lrec.cast_kind() == Some(CastKind::IntToInt) && out.ty(ValueId(lrec.a)) == ty {
                        return ValueId(lrec.a);
                    }
                    let nrec = InstRec::cast(CastKind::IntToInt, l);
                    return rewrite.emit_as(out, nrec, ty, ValueFact::UnsignedRange { min: 0, max: 1 });
                }
            }
            if is_int_64 && l == r {
                match op {
                    BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitOrDisjoint => {
                        return rewrite.folded(l);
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
                    if r0.op != Opcode::BinOp || r0.is_signed() { return None; }
                    let cop = decode_binop(r0.aux);
                    let a = ValueId(r0.a);
                    let b = ValueId(r0.b);
                    let (bits, false) = out.scalar_int_info(out.ty(a))? else { return None; };
                    if let Some(c) = const_scalar_of(out, b) {
                        Some((a, cop, c, u32::from(bits)))
                    } else if let Some(c) = const_scalar_of(out, a) {
                        if !matches!(cop, BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge) { return None; }
                        let flipped = cop.swapped_predicate();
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
                        && let Some(rule) = crate::algebra::simplify_unsigned_range_and(lo, uop, hi, b1)
                    {
                        rewrite.stats.constants_folded += 1;
                        match rule {
                            crate::algebra::AlgebraRewrite::Const(v) => {
                                return emit_const_scalar(out, bb, v, ty, rewrite.gvn);
                            }
                            crate::algebra::AlgebraRewrite::RangeSubCmp { sub_const, cmp_op, cmp_const } => {
                                let x_ty = out.ty(x1);
                                let lo_v = emit_const_scalar(out, bb, sub_const, x_ty, rewrite.gvn);
                                let sub = InstRec::binop(BinaryOp::Sub, false, x1.0, lo_v.0);
                                let diff = rewrite.emit_as(out, sub, x_ty, ValueFact::Unknown);
                                let bound_v = emit_const_scalar(out, bb, cmp_const, x_ty, rewrite.gvn);
                                let cmp_rec = InstRec::new(
                                    Opcode::BinOp,
                                    AliasDomain::NONE,
                                    encode_binop(cmp_op),
                                    diff.0,
                                    bound_v.0,
                                );
                                return rewrite.emit(out, cmp_rec);
                            }
                            _ => {}
                        }
                    }
                }
            }
            if is_int_64 && let Some(lc) = const_scalar_of(out, l) {
                match op {
                    BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::BitOr | BinaryOp::BitXor if lc == 0 => {
                        return rewrite.folded(r);
                    }
                    // `0 - x` -> `UnaryOp::Neg(x)` (3B `neg` vs 12B `xor + mov + sub`!)
                    BinaryOp::Sub | BinaryOp::SubUnchecked if lc == 0 => {
                        rewrite.stats.constants_folded += 1;
                        let nrec = InstRec::unary(UnaryOp::Neg, r);
                        return rewrite.emit(out, nrec);
                    }
                    BinaryOp::Mul | BinaryOp::MulUnchecked if lc == 1 => {
                        return rewrite.folded(r);
                    }
                    BinaryOp::Mul | BinaryOp::MulUnchecked | BinaryOp::BitAnd if lc == 0 => {
                        return rewrite.fold_const(out, 0);
                    }
                    _ => {}
                }
            }
            if is_int_64 && l == r {
                match op {
                    BinaryOp::Sub
                    | BinaryOp::SubUnchecked
                    | BinaryOp::BitXor
                    | BinaryOp::Lt
                    | BinaryOp::Gt
                    | BinaryOp::Ne => {
                        return rewrite.fold_const(out, 0);
                    }
                    BinaryOp::Eq | BinaryOp::Le | BinaryOp::Ge => {
                        return rewrite.fold_const(out, 1);
                    }
                    BinaryOp::BitAnd | BinaryOp::BitOr => {
                        return rewrite.folded(l);
                    }
                    _ => {}
                }
            }
            // A4 (`rust-semantics.md`):
            // - `Offset(p, 0) -> p`
            // - `Eq/Ne(Offset(p, a), Offset(p, b)) -> Eq/Ne(a, b)` ONLY when both have identical base `p`
            //   and known NON-ZERO element stride (`elem_size > 0`, NEVER for ZST `elem_size == 0`!)
            if op == BinaryOp::Offset {
                if let Some(c2) = const_scalar_of(out, r) {
                    if c2 == 0 {
                        return rewrite.folded(l);
                    }
                    if !PassEnv::get().is_disabled("add_sub_const_reassoc") {
                        let relax_ptr = !PassEnv::get().is_disabled("reassoc_ptr_cast");
                        let mut cur_l = l;
                        if relax_ptr {
                            for _ in 0..4 {
                                let ir = out.inst(cur_l);
                                if ir.is_dead() { break; }
                                let is_thin_ptr_cast = ir.op == Opcode::Copy
                                    || (ir.cast_kind() == Some(CastKind::PtrToPtr)
                                        && out.types.size_of(out.ty(cur_l)) == Some(8)
                                        && out.types.size_of(out.ty(ValueId(ir.a))) == Some(8));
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
                                | TypeShape::PlaceAddress { pointee } => out.types.size_of(*pointee),
                                _ => None,
                            }
                        };
                        if !lrec.is_dead()
                            && lrec.binary_op() == Some(BinaryOp::Offset)
                            && (if relax_ptr {
                                out.types.size_of(out.ty(cur_l)) == Some(8)
                                    && out.types.size_of(out.ty(ValueId(lrec.a))) == Some(8)
                                    && out.types.size_of(ty) == Some(8)
                                    && ptr_stride(out.ty(cur_l)).is_some()
                                    && ptr_stride(out.ty(cur_l)) == ptr_stride(ty)
                                    && out.scalar_int_info(out.ty(ValueId(lrec.b))) == out.scalar_int_info(out.ty(r))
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
                                rewrite.stats.constants_folded += 1;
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
                                    return rewrite.emit(out, cast_rec);
                                }
                                let sum_v = emit_const_scalar(out, bb, sum as u64, out.ty(r), rewrite.gvn);
                                let mut nrec = InstRec::new(
                                    Opcode::BinOp,
                                    rec.alias,
                                    encode_binop(BinaryOp::Offset),
                                    lrec.a,
                                    sum_v.0,
                                );
                                nrec.flags = rec.flags;
                                return rewrite.emit(out, nrec);
                            }
                        }
                    }
                }
            }
            if matches!(op, BinaryOp::Eq | BinaryOp::Ne) {
                let lrec = out.inst(l);
                let rrec = out.inst(r);
                // p == p.add(limit - offset) iff limit == offset for a
                // unit byte stride, even when the arithmetic wraps.
                if (matches!(lrec.op, Opcode::Cast | Opcode::IndexAddr)
                    || matches!(rrec.op, Opcode::Cast | Opcode::IndexAddr))
                    && let Some((a, b)) = byte_range_bounds(out, l, r)
                    && !PassEnv::get().is_disabled("byte_equality")
                {
                    rewrite.stats.constants_folded += 1;
                    let cmp = InstRec::binop(op, false, a.0, b.0);
                    return rewrite.emit(out, cmp);
                }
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
                        | TypeShape::PlaceAddress { pointee } => out.types.size_of(*pointee),
                        _ => None,
                    };
                    // STRICT ZST GUARD: For ZST (`elem_size == 0`), `p.add(1) == p.add(2)` is true;
                    // NEVER fold to `1 == 2`!
                    if elem_size.is_some_and(|sz| sz > 0) {
                        let cmp_rec = InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(op), lrec.b, rrec.b);
                        return rewrite.fold_inst(out, cmp_rec);
                    }
                }
            }
            if matches!(op, BinaryOp::ShlUnchecked | BinaryOp::ShrUnchecked)
                && let Some((bits, _)) = out.scalar_int_info(ty)
                && bits.is_power_of_two()
            {
                let rrec = out.inst(r);
                if rrec.binary_op() == Some(BinaryOp::BitAnd)
                    && const_scalar_of(out, ValueId(rrec.b)) == Some(u64::from(bits - 1))
                {
                    // Removing the count mask is only valid if the replacement
                    // shift itself wraps. An unchecked shift would require s < bits.
                    let wrapping = if op == BinaryOp::ShlUnchecked { BinaryOp::Shl } else { BinaryOp::Shr };
                    let mut nrec = InstRec::binop(wrapping, rec.is_signed(), l.0, rrec.a);
                    nrec.flags = rec.flags;
                    return rewrite.fold_inst(out, nrec);
                }
            }
            // Modular cancellation identities (100% sound in two's-complement integer arithmetic!):
            // `(x + y) - x -> y`, `(y + x) - x -> y`, `x - (x - y) -> y`, `(x - y) + y -> x`!
            // Directly folds `SliceLen(&buf[i..i + 32]) = (i + 32) - i -> 32`, crushing chunk BCE!
            if is_int_64 && matches!(op, BinaryOp::Sub | BinaryOp::SubUnchecked) {
                if let Some(index) = byte_address_difference(out, l, r)
                    && out.ty(index) == ty
                {
                    return rewrite.folded(index);
                }
                let lrec = out.inst(l);
                if matches!(lrec.binary_op(), Some(BinaryOp::Add | BinaryOp::AddUnchecked)) {
                    if ValueId(lrec.a) == r {
                        return rewrite.folded(ValueId(lrec.b));
                    }
                    if ValueId(lrec.b) == r {
                        return rewrite.folded(ValueId(lrec.a));
                    }
                }
                let rrec = out.inst(r);
                // Adjacent scaled indices: (i + delta) * k - i * k.
                // The distance is constant even if either product wrapped.
                // Keep the original indices for all ordering / bounds tests.
                if lrec.op == Opcode::BinOp
                    && rrec.op == Opcode::BinOp
                    && matches!(decode_binop(lrec.aux), BinaryOp::Mul | BinaryOp::MulUnchecked)
                    && matches!(decode_binop(rrec.aux), BinaryOp::Mul | BinaryOp::MulUnchecked)
                    && lrec.b == rrec.b
                    && let Some((bits, false)) = int_info
                    && [
                        ty,
                        out.ty(l),
                        out.ty(r),
                        out.ty(ValueId(lrec.a)),
                        out.ty(ValueId(rrec.a)),
                        out.ty(ValueId(lrec.b)),
                    ]
                    .iter()
                    .all(|&t| matches!(out.types.shape(t), TypeShape::Int { .. }) && out.scalar_int_info(t) == int_info)
                    && let Some(scale) = const_scalar_of(out, ValueId(lrec.b))
                    && let InstRec { op: Opcode::BinOp, a, b, aux, .. } = out.inst(ValueId(lrec.a))
                    && a == rrec.a
                    && matches!(decode_binop(aux), BinaryOp::Add | BinaryOp::AddUnchecked)
                    && let Some(delta) = const_scalar_of(out, ValueId(b))
                {
                    let distance = scale.wrapping_mul(delta) & (u64::MAX >> (64 - bits));
                    return rewrite.fold_const(out, distance);
                }
                if matches!(rrec.binary_op(), Some(BinaryOp::Sub | BinaryOp::SubUnchecked)) && ValueId(rrec.a) == l {
                    return rewrite.folded(ValueId(rrec.b));
                }
            } else if is_int_64 && matches!(op, BinaryOp::Add | BinaryOp::AddUnchecked) {
                let lrec = out.inst(l);
                if matches!(lrec.binary_op(), Some(BinaryOp::Sub | BinaryOp::SubUnchecked)) && ValueId(lrec.b) == r {
                    return rewrite.folded(ValueId(lrec.a));
                }
                let rrec = out.inst(r);
                if matches!(rrec.binary_op(), Some(BinaryOp::Sub | BinaryOp::SubUnchecked)) && ValueId(rrec.b) == l {
                    return rewrite.folded(ValueId(rrec.a));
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
            if final_op.is_predicate()
                && let Some(b_res) = path_facts.eval_cmp(out, final_op, rec.is_signed(), ca, cb)
            {
                return rewrite.fold_const(out, u64::from(b_res));
            }
            let mut nrec = InstRec::new(Opcode::BinOp, AliasDomain::NONE, encode_binop(final_op), ca.0, cb.0);
            nrec.flags = rec.flags;
            // A range on the result can be retained on the wrapping form
            // only when the inputs already rule out overflow.
            if final_op == BinaryOp::AddUnchecked
                && !rec.is_signed()
                && !rec.is_pinned()
                && matches!(fact, ValueFact::UnsignedRange { .. })
                && path_facts.unsigned_sum_fits(out, ty, ca, cb)
            {
                nrec.aux = encode_binop(BinaryOp::Add);
            }
            let result_fact = if final_op == BinaryOp::Sub
                && !rec.is_signed()
                && fact == ValueFact::Unknown
                && out.types.shape(ty).is_unsigned_int()
                && is_int_64
            {
                path_facts.sub_range(out, ca, cb).unwrap_or(fact)
            } else {
                fact
            };
            rewrite.emit_as(out, nrec, ty, result_fact)
        }

        Opcode::UnaryOp => {
            let x = resolve_val(val_map, ValueId(rec.a));
            let uop = decode_unop(rec.aux);
            if let Some(xc) = const_scalar_of(out, x)
                && let Some(res) = kfrc_cfg_ir::eval::eval_unop_typed(uop, xc, out.types.shape(ty))
            {
                return rewrite.fold_const(out, res);
            }
            if !kfrc_cfg_ir::PassEnv::get().is_disabled("wave6_algebra") {
                let xrec = out.inst(x);
                // Double negation/complement: `!!x -> x` (bool/int), `--x -> x` (int).
                if xrec.op == Opcode::UnaryOp
                    && decode_unop(xrec.aux) == uop
                    && matches!(uop, UnaryOp::Not | UnaryOp::Neg)
                    && !out.types.shape(ty).is_float()
                    && out.ty(ValueId(xrec.a)) == ty
                {
                    return rewrite.folded(ValueId(xrec.a));
                }
                // `!(a cmp b)` -> `a inv_cmp b` for non-float integer/pointer/bool comparisons
                // (eliminates `setcc + movzbl + xor $1 + jz` across all of Rust!).
                if uop == UnaryOp::Not
                    && matches!(out.types.shape(ty), TypeShape::Bool)
                    && xrec.op == Opcode::BinOp
                    && !xrec.is_pinned()
                    && !out.types.shape(out.ty(ValueId(xrec.a))).is_float()
                    && let Some(inv_op) = decode_binop(xrec.aux).inverted_predicate()
                {
                    let nrec = InstRec::binop(inv_op, xrec.is_signed(), xrec.a, xrec.b);
                    return rewrite.fold_inst(out, nrec);
                }
            }
            let nrec = InstRec::new(Opcode::UnaryOp, AliasDomain::NONE, rec.aux, x.0, 0);
            rewrite.emit(out, nrec)
        }

        Opcode::Select => {
            let c = resolve_val(val_map, ValueId(rec.aux));
            let mut t = resolve_val(val_map, ValueId(rec.a));
            let mut e = resolve_val(val_map, ValueId(rec.b));
            // Simplify nested `Select` arms (including same-width `Transmute` enum wrappers)
            // whose condition is identical or logically negated:
            // - `Select(c, Select(c, a, b), e)  -> Select(c, a, e)`
            // - `Select(!c, Select(c, a, b), e) -> Select(!c, b, e)`
            // - `Select(c, t, Select(c, a, b))  -> Select(c, t, b)`
            // - `Select(!c, t, Select(c, a, b)) -> Select(!c, t, a)`
            let c_unwrapped = unwrap_bool_arm(out, c).unwrap_or(c);
            let coerce_arm = |out: &Function, candidate: ValueId, orig_ty: TyId| -> Option<ValueId> {
                if out.ty(candidate) == ty || out.ty(candidate) == orig_ty {
                    return Some(candidate);
                }
                if matches!(out.types.shape(ty), TypeShape::Bool)
                    && let Some(b) = unwrap_bool_arm(out, candidate)
                {
                    return Some(b);
                }
                None
            };
            if let Some(tr) = unwrap_same_width_select(out, t) {
                let tc = ValueId(tr.aux);
                let picked = if tc == c_unwrapped {
                    Some(ValueId(tr.a))
                } else if are_bool_negations(out, c_unwrapped, tc) {
                    Some(ValueId(tr.b))
                } else {
                    None
                };
                if let Some(cand) = picked
                    && let Some(rep) = coerce_arm(out, cand, out.ty(t))
                {
                    t = rep;
                }
            }
            if let Some(er) = unwrap_same_width_select(out, e) {
                let ec = ValueId(er.aux);
                let picked = if ec == c_unwrapped {
                    Some(ValueId(er.b))
                } else if are_bool_negations(out, c_unwrapped, ec) {
                    Some(ValueId(er.a))
                } else {
                    None
                };
                if let Some(cand) = picked
                    && let Some(rep) = coerce_arm(out, cand, out.ty(e))
                {
                    e = rep;
                }
            }
            if t == e {
                return rewrite.folded(t);
            }
            if let Some(cv) = const_scalar_of(out, c) {
                rewrite.stats.constants_folded += 1;
                return if cv != 0 { t } else { e };
            }
            // Fold dominated `Select(cond, t, e)` using path-sensitive branch/assume facts.
            let known_cond = path_facts
                .known_bool_of(c)
                .or_else(|| path_facts.known_const_of(c).map(|cv| cv != 0))
                .or_else(|| path_facts.is_not_eq_const(c, 0).then_some(true))
                .or_else(|| {
                    let cr = out.inst(c);
                    if cr.cast_kind() == Some(CastKind::IntToInt) {
                        let inner = ValueId(cr.a);
                        if matches!(out.types.shape(out.ty(inner)), TypeShape::Bool) {
                            return path_facts.known_bool_of(inner);
                        }
                    } else if cr.op == Opcode::BinOp && !cr.is_pinned() {
                        let bop = decode_binop(cr.aux);
                        if bop.is_predicate() {
                            return path_facts.eval_cmp(out, bop, cr.is_signed(), ValueId(cr.a), ValueId(cr.b));
                        }
                    }
                    None
                });
            if let Some(taken) = known_cond {
                rewrite.stats.constants_folded += 1;
                return if taken { t } else { e };
            }
            // Collapse Rust `NonNull::new(raw)` niche select:
            // 1. `Select(Ne(x, 0), x, 0) -> x` and `Select(Eq(x, 0), 0, x) -> x`.
            // 2. Direct truthy condition `Select(c, t, 0) -> t` when `c` and `t` strip through
            //    width-preserving `Copy`/`Cast(PtrToPtr|Transmute)` to the exact same value `x`
            //    (e.g. `v13 = PtrToPtr(v12); v14 = Transmute(v12); select(v14, v13, 0) -> v13`)!
            let strip_ptr_copy = |mut v: ValueId| -> ValueId {
                for _ in 0..4 {
                    let r = out.inst(v);
                    if r.is_dead() { break; }
                    if r.op == Opcode::Copy
                        || (r.is_pointer_cast() && out.same_bank_and_scalar_width(out.ty(v), out.ty(ValueId(r.a))))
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
                rewrite.stats.constants_folded += 1;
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
                        return rewrite.folded(t);
                    }
                    if bop == BinaryOp::Eq
                        && strip_ptr_copy(e) == rx
                        && const_scalar_of(out, t) == Some(0)
                        && out.same_bank_and_scalar_width(ty, out.ty(e))
                    {
                        return rewrite.folded(e);
                    }
                }
            }
            // Fold `Select(bool_c, 1, 0) -> bool_c` and `Select(bool_c, 0, 1) -> !bool_c`!
            // L3: Require scalar integer/bool result type (never Cast(IntToInt) to Float!)
            // and never invert IEEE-754 float comparisons (NaN breaks `!(a < b) == (a >= b)`).
            let dst_is_int_or_bool =
                out.scalar_int_info(ty).is_some() || matches!(out.types.shape(ty), TypeShape::Bool);
            if dst_is_int_or_bool
                && is_zero_or_one_val(out, c)
                && let (Some(tc), Some(ec)) = (const_scalar_of(out, t), const_scalar_of(out, e))
            {
                if tc == 1 && ec == 0 {
                    rewrite.stats.constants_folded += 1;
                    if out.ty(c) == ty {
                        return c;
                    }
                    let nrec = InstRec::cast(CastKind::IntToInt, c);
                    return rewrite.emit_as(out, nrec, ty, ValueFact::UnsignedRange { min: 0, max: 1 });
                }
                if tc == 0 && ec == 1 {
                    let crec = out.inst(c);
                    let cmp_is_float = crec.op == Opcode::BinOp && out.types.shape(out.ty(ValueId(crec.a))).is_float();
                    if crec.op == Opcode::BinOp
                        && !cmp_is_float
                        && let Some(inv_op) = decode_binop(crec.aux).inverted_predicate()
                    {
                        let bool_ty = out.types.intern_bool();
                        let inv = InstRec::binop(inv_op, crec.is_signed(), crec.a, crec.b);
                        let inv_v = rewrite.emit_as(out, inv, bool_ty, ValueFact::UnsignedRange { min: 0, max: 1 });
                        rewrite.stats.constants_folded += 1;
                        if bool_ty == ty {
                            return inv_v;
                        }
                        let nrec = InstRec::cast(CastKind::IntToInt, inv_v);
                        return rewrite.emit_as(out, nrec, ty, ValueFact::UnsignedRange { min: 0, max: 1 });
                    }
                }
            }
            // Fold 2-word lexicographic compare:
            // `Select(Eq(hi_a, hi_b), pred_lo(lo_a, lo_b), pred_hi(hi_a, hi_b))`
            // into a single 128-bit `BinOp(pred_lo, hi_signed, PackWords(lo_a, hi_a), PackWords(lo_b, hi_b))`
            // so x64 lowers it to a 3-instruction `cmpq + movq + sbbq` (`MInst::Cmp128`)!
            if dst_is_int_or_bool
                && let Some(lex_v) = try_fold_lex_pair_select(out, c, t, e, ty, &mut rewrite)
            {
                return lex_v;
            }
            let nrec = InstRec::select(c, t, e);
            rewrite.emit(out, nrec)
        }

        // --- Alias-Domain Memory Forwarding & Clobbering ---
        Opcode::Load => {
            let addr = path_facts.fold_dominated_select(out, resolve_val(val_map, ValueId(rec.a)));
            if let Some(folded) = try_fold_rodata_load(out, bb, addr, rec.aux, ty, rewrite.gvn, rewrite.stats) {
                return folded;
            }
            let (norm_base, norm_off) = normalize_mem_base_off(out, addr, rec.aux);
            let key = MemLocKey { base: norm_base, offset: norm_off, ty: ty.0 };
            if let Some(cached) = mem_cache.get(&key) {
                rewrite.stats.loads_forwarded += 1;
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
                    rewrite.stats.loads_forwarded += 1;
                    if out.ty(cval) == ty {
                        return cval;
                    }
                    let nrec = InstRec::cast(CastKind::Transmute, cval);
                    return rewrite.emit_as(out, nrec, ty, ValueFact::Unknown);
                }
            }
            // Stage 2c: Vector-to-scalar Lane-0 forwarding (`Store(Vec128/Vec256) -> Load(scalar at +0)`).
            // Eliminates XMM -> stack -> GPR/float STLF stalls (e.g. `half` F16C transmute extract).
            let is_extractable_scalar = out.scalar_int_info(ty).is_some_and(|(bits, _)| bits <= 64)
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
                    rewrite.stats.loads_forwarded += 1;
                    let crec = out.inst(cval);
                    if crec.op == Opcode::VecUnary
                        && kfrc_cfg_ir::ir::decode_simd_op(crec.aux) == kfrc_body::Simd128Op::ScalarToVecZero
                        && out.ty(ValueId(crec.a)) == ty
                    {
                        return ValueId(crec.a);
                    }
                    let nrec = InstRec::vec_unary(kfrc_body::Simd128Op::ExtractLane0, cval);
                    return rewrite.emit_as(out, nrec, ty, ValueFact::Unknown);
                }
                // High-half zero forwarding: `Store(ScalarToVecZero(_))` at `off` guarantees
                // bytes `off+8..off+16` are zero!
                if let Some((bits, _)) = out.scalar_int_info(ty)
                    && bits <= 64
                    && !rec.is_pinned()
                {
                    let load_bytes = bits.div_ceil(8) as u32;
                    let hit_zero_hi = mem_cache.iter().any(|(ckey, cached)| {
                        ckey.base == norm_base
                            && norm_off >= ckey.offset.saturating_add(8)
                            && norm_off.saturating_add(load_bytes) <= ckey.offset.saturating_add(16)
                            && out.vec_width_bits(out.ty(cached.val)) == Some(128)
                            && {
                                let crec = out.inst(cached.val);
                                !crec.is_dead()
                                    && crec.op == Opcode::VecUnary
                                    && kfrc_cfg_ir::ir::decode_simd_op(crec.aux)
                                        == kfrc_body::Simd128Op::ScalarToVecZero
                            }
                    });
                    if hit_zero_hi {
                        rewrite.stats.loads_forwarded += 1;
                        return rewrite.fold_const(out, 0);
                    }
                }
            }
            // Sub-word & width-combining load forwarding (little-endian x86-64):
            // 1) Extract narrow scalar (`1/2/4`B) from wider cached constant OR non-constant scalar
            //    store at the same normalized base (with zero-cost unpacking of `lo32 | (hi32 << 32)`!).
            // 2) Combine two contiguous cached 4-byte scalar stores into an 8-byte load
            //    (`zext(lo32) | (zext(hi32) << 32)`), eliminating 20-cycle STLF stalls on `[u32; 4]`
            //    copies (e.g. `adler2::U32X4`)!
            if let Some((bits, signed)) = out.scalar_int_info(ty)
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
                            && let Some(op) = decode_binop(checked.aux).checked_value_op()
                        {
                            checked_result = Some(InstRec::binop(op, checked.is_signed(), checked.a, checked.b));
                            break;
                        }
                        let c_bytes = kfrc_cfg_ir::summary::mem_access_bytes(out, TyId(ckey.ty));
                        // A niche may be written as u64 and inspected as usize
                        // by drop glue. Forward the exact bits across integer
                        // types, never through a pointer or a wider aggregate.
                        if ckey.offset == norm_off
                            && bits == 64
                            && c_bytes == 8
                            && !rec.is_pinned()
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
                            && (out.scalar_int_info(out.ty(cached.val)).is_some_and(|(cb, _)| cb == bits)
                                || (c_bytes == 1
                                    && out.types.enum_layout(out.ty(cached.val)).is_some()
                                    && !matches!(out.inst(cached.val).op, Opcode::MakeAggregate | Opcode::MakeVariant)))
                        {
                            if let Some(cval) = const_scalar_of(out, cached.val) {
                                found_const = Some(cval);
                                break;
                            } else if found_same_size.is_none() {
                                found_same_size = Some(cached.val);
                            }
                        } else if c_bytes > load_bytes && c_bytes <= 8 && norm_off - ckey.offset <= c_bytes - load_bytes
                        {
                            let shift = (norm_off - ckey.offset) * 8;
                            if let Some(cval) = const_scalar_of(out, cached.val) {
                                found_const = Some(cval >> shift);
                                break;
                            } else if found_wider.is_none()
                                && out.scalar_int_info(out.ty(cached.val)).is_some_and(|(cb, _)| cb <= 64)
                            {
                                found_wider = Some((cached.val, shift));
                            }
                        }
                    }
                }
                if let Some(rec) = checked_result {
                    rewrite.stats.loads_forwarded += 1;
                    return rewrite.emit_as(out, rec, ty, ValueFact::Unknown);
                }
                if let Some(val) = found_const {
                    rewrite.stats.loads_forwarded += 1;
                    return rewrite.fold_const(out, kfrc_cfg_ir::eval::mask_or_sext(val, bits, signed));
                }
                if let Some(sval) = found_same_size {
                    rewrite.stats.loads_forwarded += 1;
                    let cast_rec = InstRec::cast(CastKind::IntToInt, sval);
                    return rewrite.emit_as(out, cast_rec, ty, ValueFact::Unknown);
                }
                if let Some((wval, shift)) = found_wider {
                    // Zero-cost direct unpack of our own `BitOr(zext(lo32), Shl(zext(hi32), 32))`!
                    if load_bytes == 4 && (shift == 0 || shift == 32) {
                        let wrec = out.inst(wval);
                        if matches!(wrec.binary_op(), Some(BinaryOp::BitOr | BinaryOp::BitOrDisjoint)) {
                            let a_id = ValueId(wrec.a);
                            let b_id = ValueId(wrec.b);
                            let unpack_u32 = |v: ValueId| -> Option<ValueId> {
                                let r = out.inst(v);
                                if r.cast_kind() == Some(CastKind::IntToInt) {
                                    let inner = ValueId(r.a);
                                    if out.scalar_int_info(out.ty(inner)) == Some((32, false)) {
                                        return Some(inner);
                                    }
                                }
                                None
                            };
                            let unpack_hi32 = |v: ValueId| -> Option<ValueId> {
                                let r = out.inst(v);
                                if r.binary_op() == Some(BinaryOp::Shl)
                                    && const_scalar_of(out, ValueId(r.b)) == Some(32)
                                {
                                    return unpack_u32(ValueId(r.a));
                                }
                                None
                            };
                            if let (Some(lo32), Some(hi32)) = (unpack_u32(a_id), unpack_hi32(b_id)) {
                                let picked = if shift == 0 { lo32 } else { hi32 };
                                rewrite.stats.loads_forwarded += 1;
                                if out.ty(picked) == ty {
                                    return picked;
                                }
                                let crec = InstRec::cast(CastKind::IntToInt, picked);
                                return rewrite.emit(out, crec);
                            }
                        }
                    }
                    // General sub-word shift+truncate in registers (`(wval >> shift) as ty`).
                    let shifted = if shift == 0 {
                        wval
                    } else {
                        let u64_ty = out.types.intern_int(kfrc_body::IntegerWidth::W64, false);
                        let src_u64 = if out.scalar_int_info(out.ty(wval)) == Some((64, false)) {
                            wval
                        } else {
                            let zrec = InstRec::cast(CastKind::IntToInt, wval);
                            rewrite.emit_as(out, zrec, u64_ty, ValueFact::Unknown)
                        };
                        let sh_c = emit_const_scalar(out, bb, u64::from(shift), u64_ty, rewrite.gvn);
                        let srec = InstRec::binop(BinaryOp::Shr, false, src_u64.0, sh_c.0);
                        rewrite.emit_as(out, srec, u64_ty, ValueFact::Unknown)
                    };
                    let crec = InstRec::cast(CastKind::IntToInt, shifted);
                    rewrite.stats.loads_forwarded += 1;
                    return rewrite.emit(out, crec);
                }
                // Width-combining 8B load from two contiguous cached 4B scalar stores!
                if load_bytes == 8 {
                    let mut lo4: Option<ValueId> = None;
                    let mut hi4: Option<ValueId> = None;
                    for (ckey, cached) in mem_cache.iter() {
                        if ckey.base == norm_base
                            && kfrc_cfg_ir::summary::mem_access_bytes(out, TyId(ckey.ty)) == 4
                            && out.scalar_int_info(out.ty(cached.val)).is_some_and(|(cb, _)| cb == 32)
                        {
                            if ckey.offset == norm_off {
                                lo4 = Some(cached.val);
                            } else if ckey.offset == norm_off.saturating_add(4) {
                                hi4 = Some(cached.val);
                            }
                        }
                    }
                    if let (Some(l4), Some(h4)) = (lo4, hi4) {
                        let u32_ty = out.types.intern_int(kfrc_body::IntegerWidth::W32, false);
                        let u64_ty = out.types.intern_int(kfrc_body::IntegerWidth::W64, false);
                        let words = [l4, h4].map(|v| {
                            if out.scalar_int_info(out.ty(v)) == Some((32, false)) {
                                v
                            } else {
                                let cast = InstRec::cast(CastKind::IntToInt, v);
                                rewrite.emit_as(out, cast, u32_ty, ValueFact::Unknown)
                            }
                        });
                        let [lo, hi] = words.map(|v| {
                            let cast = InstRec::cast(CastKind::IntToInt, v);
                            rewrite.emit_as(out, cast, u64_ty, ValueFact::Unknown)
                        });
                        let c32 = emit_const_scalar(out, bb, 32, u64_ty, rewrite.gvn);
                        let shift = InstRec::binop(BinaryOp::Shl, false, hi.0, c32.0);
                        let hi_sh = rewrite.emit_as(out, shift, u64_ty, ValueFact::Unknown);
                        let combined = rewrite.emit(out, InstRec::binop(BinaryOp::BitOr, false, lo.0, hi_sh.0));
                        rewrite.stats.loads_forwarded += 1;
                        return combined;
                    }
                }
            }
            let addr_dom = out.value_ptr_alias(addr);
            let is_protected_frozen = rec.alias.is_frozen_or_const()
                && rec.alias != AliasDomain::READONLY_CONST
                && !kfrc_cfg_ir::PassEnv::get().is_disabled("field_level_freeze")
                && ((out.protected_frozen_mask & (1u64 << (rec.alias.0 - 128))) != 0);
            let reader_dom = if rec.alias == AliasDomain::READONLY_CONST || reads_literal_storage(out, addr) {
                AliasDomain::READONLY_CONST
            } else if is_protected_frozen {
                rec.alias
            } else if addr_dom.is_shared_unknown() || out.inst(addr).op == Opcode::Load {
                AliasDomain::SHARED_UNKNOWN
            } else {
                out.access_alias_at(rec.alias, addr)
            };
            let load_fact = if fact != ValueFact::Unknown {
                fact
            } else {
                let tf = type_value_fact(out, ty);
                if tf != ValueFact::Unknown {
                    tf
                } else if rec.aux == 0
                    && out.types.size_of(ty) == Some(8)
                    && !out.types.shape(ty).is_float()
                    && out.vec_width_bits(ty).is_none()
                    && let TypeShape::PlaceAddress { pointee } = out.types.shape(out.ty(addr))
                    && out.types.size_of(*pointee) == Some(8)
                    && (out.types.is_thin_non_null(*pointee)
                        || out
                            .types
                            .scalar_valid_range(*pointee)
                            .is_some_and(|vr| vr.bits() == 64 && vr.start() > 0 && vr.start() <= vr.end()))
                {
                    ValueFact::NonNull
                } else {
                    ValueFact::Unknown
                }
            };
            let nrec = InstRec::load(reader_dom, addr, rec.aux);
            let loaded = out.append_inst(bb, nrec, ty, load_fact);
            mem_cache.insert(key, CachedMemVal { val: loaded, domain: reader_dom });
            loaded
        }

        Opcode::Store => {
            let addr = path_facts.fold_dominated_select(out, resolve_val(val_map, ValueId(rec.a)));
            let val = path_facts.fold_dominated_select(out, resolve_val(val_map, ValueId(rec.b)));
            // Storing a pointer value into memory escapes its pointed-to domain!
            cur_escape.mark_escaped(out.value_ptr_alias(val));
            let addr_dom = out.value_ptr_alias(addr);
            let writer_dom = if addr_dom.is_shared_unknown() || out.inst(addr).op == Opcode::Load {
                AliasDomain::SHARED_UNKNOWN
            } else {
                out.access_alias_at(rec.alias, addr)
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
            let key = MemLocKey { base: norm_base, offset: norm_off, ty: out.ty(val).0 };
            mem_cache.insert(key, CachedMemVal { val, domain: writer_dom });
            let nrec = InstRec::store(writer_dom, addr, rec.aux, val);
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
            let idx = path_facts.subst_const(out, bb, resolve_val(val_map, ValueId(rec.a)), rewrite.gvn);
            let len = path_facts.subst_const(out, bb, resolve_val(val_map, ValueId(rec.b)), rewrite.gvn);
            if let (Some(ic), Some(lc)) = (const_scalar_of(out, idx), const_scalar_of(out, len))
                && ic < lc
            {
                return rewrite.fold_const(out, 0);
            }
            if !kfrc_cfg_ir::PassEnv::get().is_disabled("assume_dom_bce")
                && path_facts.proves_u_lt_from_assume(out, idx, len)
            {
                return rewrite.fold_const(out, 0);
            }
            out.append_inst(bb, InstRec::new(Opcode::BoundsCheck, AliasDomain::NONE, 0, idx.0, len.0), ty, fact)
        }

        Opcode::VecUnary => {
            let mut src = resolve_val(val_map, ValueId(rec.a));
            let sop = kfrc_cfg_ir::ir::decode_simd_op(rec.aux);
            if sop == kfrc_body::Simd128Op::ExtractLane0 {
                let srec = out.inst(src);
                if srec.op == Opcode::VecUnary
                    && kfrc_cfg_ir::ir::decode_simd_op(srec.aux) == kfrc_body::Simd128Op::ScalarToVecZero
                    && out.ty(ValueId(srec.a)) == ty
                {
                    return rewrite.folded(ValueId(srec.a));
                }
                if srec.op == Opcode::Const {
                    match out.consts.get(srec.aux as usize) {
                        Some(ConstData::VecZero) => {
                            return rewrite.fold_const(out, 0);
                        }
                        Some(&ConstData::Scalar(c)) => {
                            if let Some((bits, signed)) = out.word_int_info(ty) {
                                let value = kfrc_cfg_ir::eval::mask_or_sext(c as u64, bits, signed);
                                return rewrite.fold_const(out, value);
                            }
                        }
                        _ => {}
                    }
                }
            } else if sop == kfrc_body::Simd128Op::ScalarToVecZero {
                let srec = out.inst(src);
                if srec.op == Opcode::Const && matches!(out.consts.get(srec.aux as usize), Some(ConstData::Scalar(0))) {
                    let zcid = out.add_const(ConstData::VecZero);
                    rewrite.stats.constants_folded += 1;
                    return out.emit(bb, InstRec::new(Opcode::Const, AliasDomain::NONE, zcid.0, 0, 0), ty);
                }
            }
            // Algebraic fold (all widths 128/256/512): `Bitmask8(CmpLtS8(x, 0))` /
            // `Bitmask8(CmpGtS8(0, x))` -> `Bitmask8(x)`!
            if sop == kfrc_body::Simd128Op::Bitmask8 {
                let mut cur = src;
                for _ in 0..4 {
                    let cr = out.inst(cur);
                    if cr.is_copy_or_pointer_cast() {
                        cur = ValueId(cr.a);
                    } else {
                        break;
                    }
                }
                let is_zero_rodata_ptr = |f: &Function, mut addr: ValueId, req_bytes: usize| -> bool {
                    let mut total_off: i64 = 0;
                    for _ in 0..6 {
                        let Some(r) = f.get_inst(addr) else { return false; };
                        match r.op {
                            _ if r.is_copy_or_pointer_cast() => addr = ValueId(r.a),
                            Opcode::FieldAddr => {
                                total_off = total_off.saturating_add(i64::from(r.aux));
                                addr = ValueId(r.a);
                            }
                            Opcode::SymbolAddr => {
                                let Some(sym) = f.symbols.get(r.aux as usize) else { return false; };
                                if total_off < 0 { return false; }
                                let off = total_off as usize;
                                return f.data_objects.iter().any(|o| {
                                    o.symbol == *sym
                                        && !o.writable
                                        && !o.thread_local
                                        && o.relocations.is_empty()
                                        && off.checked_add(req_bytes).is_some_and(|end| {
                                            end <= o.bytes.len() && o.bytes[off..end].iter().all(|&b| b == 0)
                                        })
                                });
                            }
                            Opcode::Const => {
                                let Some(&ConstData::SymbolAddress { symbol, addend }) = f.consts.get(r.aux as usize)
                                else {
                                    return false;
                                };
                                let Some(sym) = f.symbols.get(symbol.index()) else { return false; };
                                let off_i64 = total_off.saturating_add(addend);
                                if off_i64 < 0 { return false; }
                                let off = off_i64 as usize;
                                return f.data_objects.iter().any(|o| {
                                    o.symbol == *sym
                                        && !o.writable
                                        && !o.thread_local
                                        && o.relocations.is_empty()
                                        && off.checked_add(req_bytes).is_some_and(|end| {
                                            end <= o.bytes.len() && o.bytes[off..end].iter().all(|&b| b == 0)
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
                            _ if vr.is_copy_or_pointer_cast() => v = ValueId(vr.a),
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
                                    return is_zero_rodata_ptr(out, ValueId(vr.a), usize::from(bits / 8));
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
                    if inner_op == kfrc_body::Simd128Op::CmpLtS8 && is_zero_vec(out, ValueId(cr.b)) {
                        src = ValueId(cr.a);
                        rewrite.stats.constants_folded += 1;
                    } else if inner_op == kfrc_body::Simd128Op::CmpGtS8 && is_zero_vec(out, ValueId(cr.a)) {
                        src = ValueId(cr.b);
                        rewrite.stats.constants_folded += 1;
                    }
                }
            }
            // #4 + L13: Derive Bitmask* upper bound from source vector width (`128/256/512 / lane_bits`)!
            let src_bits = out.vec_width_bits(out.ty(src)).unwrap_or(128);
            let out_fact = match sop.bitmask_lane_bits() {
                Some(bits) => ValueFact::UnsignedRange { min: 0, max: low_mask((src_bits / bits).min(64) as u8) },
                None => fact,
            };
            let nrec = InstRec::new(Opcode::VecUnary, AliasDomain::NONE, rec.aux, src.0, 0);
            rewrite.emit_as(out, nrec, ty, out_fact)
        }

        Opcode::VecBinOp => {
            let lhs = resolve_val(val_map, ValueId(rec.a));
            let rhs = resolve_val(val_map, ValueId(rec.b));
            let nrec = InstRec::new(Opcode::VecBinOp, AliasDomain::NONE, rec.aux, lhs.0, rhs.0);
            rewrite.emit(out, nrec)
        }

        Opcode::VecOp3 => {
            let ops = input.extra_slice(rec.a, rec.b);
            let a = resolve_val(val_map, ValueId(ops[0]));
            let b = resolve_val(val_map, ValueId(ops[1]));
            let c = resolve_val(val_map, ValueId(ops[2]));
            let mut inst = InstRec::new(Opcode::VecOp3, AliasDomain::NONE, rec.aux, a.0, b.0);
            let key = GvnKey { c: c.0, ..GvnKey::new(inst, ty) };
            rewrite.intern(out, key, |out| {
                (inst.a, inst.b) = out.push_extra(&[a.0, b.0, c.0]);
                (inst, fact)
            })
        }

        // --- Generic remapping for all remaining ops ---
        _ => {
            let mut nrec = rec;
            if rec.op.uses_extra_slice() {
                let ops = input.extra_slice(rec.a, rec.b);
                (nrec.a, nrec.b) = out.import_operands(ops, |v| resolve_val(val_map, v));
                let mapped = out.extra_slice(nrec.a, nrec.b);
                if rec.op == Opcode::Call {
                    let callee = input.callees[rec.aux as usize].clone();
                    if callee.atomic_kind.is_none()
                        && let &[dst, src, len] = mapped
                        && matches!(callee.symbol.as_str(), "memcpy" | "memmove" | "memset")
                        && let Some(inlined_v) = try_inline_mem_intrinsic_call(
                            out,
                            bb,
                            &callee.symbol,
                            ValueId(dst),
                            ValueId(src),
                            ValueId(len),
                            ty,
                            rewrite.gvn,
                            mem_cache,
                            *cur_escape,
                            rewrite.stats,
                        )
                    {
                        return inlined_v;
                    }
                    let mapped = out.extra_slice(nrec.a, nrec.b);
                    let summary = if callee.atomic_kind.is_none() { callees.get_summary(&callee.symbol) } else { None };
                    if let Some(s) = summary {
                        // Stage 3 ③ (Blueprint §4.1 ③ / ④): Interprocedural pure constant-return,
                        // identity passthrough, and parameter-relation `FastExitRule` call elision!
                        // A constant on all normal exits says nothing about divergence.
                        if s.is_pure
                            && !s.has_loops
                            && let ValueFact::Const(c) = s.return_fact
                            && out.word_int_info(ty).is_some()
                        {
                            return rewrite.fold_const(out, c);
                        }
                        if let Some(pp) = s.passthrough_param
                            && let Some(&arg_raw) = mapped.get(pp as usize)
                            && out.ty(ValueId(arg_raw)) == ty
                        {
                            return rewrite.folded(ValueId(arg_raw));
                        }
                        if let Some(rule) = s.fast_exit
                            && out.word_int_info(ty).is_some()
                            && eval_fast_exit_proven(out, mapped, rule)
                        {
                            return rewrite.fold_const(out, rule.ret_val);
                        }
                    }
                    let ipa_fnattr = !kfrc_cfg_ir::PassEnv::get().is_disabled("ipa_fnattr");
                    let nocapture_mask = summary.map_or(0, |s| s.nocapture_mask);
                    let no_write = summary.map_or_else(
                        || ipa_fnattr && crate::is_allocator_call(out, &callee, mapped, ty),
                        |s| s.no_write,
                    );
                    let is_wide_ret =
                        matches!(callee.calling_conv, kfrc_cfg_ir::ir::CallingConv::WideMultiRegReturn { .. });
                    apply_call_effects(
                        out,
                        mapped.iter().copied().map(ValueId),
                        mem_cache,
                        cur_escape,
                        no_write,
                        Some(nocapture_mask),
                        is_wide_ret,
                    );
                    nrec.aux = out.add_callee(callee).0;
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
                        let cid = out.add_callee(kfrc_cfg_ir::ir::CalleeDecl::sysv(sym_name.clone(), abi));
                        let (cstart, clen) = out.push_extra(&call_args);
                        let summary = callees.get_summary(&sym_name);
                        apply_call_effects(
                            out,
                            call_args.iter().copied().map(ValueId),
                            mem_cache,
                            cur_escape,
                            summary.is_some_and(|s| s.no_write),
                            Some(summary.map_or(0, |s| s.nocapture_mask)),
                            false,
                        );
                        rewrite.stats.calls_devirtualized += 1;
                        return out.append_inst(
                            bb,
                            InstRec::new(Opcode::Call, rec.alias, cid.0, cstart, clen),
                            ty,
                            fact,
                        );
                    }
                }
                let mapped = out.extra_slice(nrec.a, nrec.b);
                if matches!(rec.op, Opcode::CallIndirect | Opcode::InlineAsm | Opcode::HeapFree) {
                    if rec.op != Opcode::HeapFree {
                        for &arg_raw in mapped {
                            cur_escape.mark_escaped(out.value_ptr_alias(ValueId(arg_raw)));
                        }
                    }
                    mem_cache.retain(|_, cached| {
                        !write_may_clobber_read(AliasDomain::SHARED_UNKNOWN, cached.domain, *cur_escape)
                    });
                } else if rec.op == Opcode::CopyBytes {
                    let dst = mapped.first().copied().map(ValueId);
                    let dst_dom = dst.map_or(AliasDomain::SHARED_UNKNOWN, |v| out.ptr_access_alias(v));
                    let unescaped_local_dst = dst_dom.is_local() && !dst_dom.is_escaped(*cur_escape);
                    nrec.alias = if unescaped_local_dst {
                        dst_dom
                    } else {
                        dst.map_or(AliasDomain::SHARED_UNKNOWN, |v| out.access_alias_at(rec.alias, v))
                    };
                    mem_cache.retain(|_, cached| {
                        !write_may_clobber_read(nrec.alias, cached.domain, *cur_escape)
                            && (dst_dom.is_none() || !write_may_clobber_read(dst_dom, cached.domain, *cur_escape))
                            && (unescaped_local_dst
                                || !write_may_clobber_read(AliasDomain::SHARED_UNKNOWN, cached.domain, *cur_escape))
                    });
                } else if rec.op == Opcode::IntIntrinsic {
                    use kfrc_body::IntegerIntrinsic::{SaturatingAdd, SaturatingSub};
                    if !PassEnv::get().is_disabled("wave6_algebra")
                        && let &[a, b] = mapped
                        && let Some((bits, signed)) = out.scalar_int_info(ty)
                        && bits <= 64
                        && let Some(intr @ (SaturatingAdd | SaturatingSub)) = out.intrinsics.get(rec.aux as usize)
                    {
                        let add = matches!(intr, SaturatingAdd);
                        let (a, b) = (ValueId(a), ValueId(b));
                        let [ac, bc] = [a, b].map(|v| const_scalar_of(out, v));
                        if bc == Some(0) && out.ty(a) == ty {
                            return rewrite.folded(a);
                        }
                        if add && ac == Some(0) && out.ty(b) == ty {
                            return rewrite.folded(b);
                        }
                        if !signed {
                            if !add && ac == Some(0) {
                                return rewrite.fold_const(out, 0);
                            }
                            let mask = low_mask(bits);
                            if let (Some(x), Some(y)) = (ac, bc) {
                                let (x, y) = (x & mask, y & mask);
                                let res = if add { x.saturating_add(y).min(mask) } else { x.saturating_sub(y) };
                                return rewrite.fold_const(out, res);
                            }
                            if !PassEnv::get().is_disabled("reduce_select_niche") {
                                let (min, max) = unsigned_range_of(out, a, ac, mask);
                                let (_, rhs) = unsigned_range_of(out, b, bc, mask);
                                let (op, fits) = if add {
                                    (BinaryOp::Add, u128::from(max) + u128::from(rhs) <= u128::from(mask))
                                } else {
                                    (BinaryOp::Sub, min >= rhs)
                                };
                                if fits {
                                    return rewrite.fold_inst(out, InstRec::binop(op, false, a.0, b.0));
                                }
                            }
                        }
                    }
                    // P1-2: Propagate `PathFacts` (`x != 0`) and `ValueFact` non-zero proofs to
                    // `TrailingZeros` / `LeadingZeros` (`zero_poison = true` -> single `bsf`/`bsr`,
                    // eliminating the redundant `jne + mov $32/$64` guard!).
                    if let Some(&kfrc_body::IntegerIntrinsic::BitCount {
                        kind: kind @ (kfrc_body::BitCountKind::TrailingZeros | kfrc_body::BitCountKind::LeadingZeros),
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
                                    if matches!(decode_cast(cr.aux), CastKind::IntToInt | CastKind::Transmute) =>
                                {
                                    let dst_bits = out.scalar_int_info(out.ty(cur)).map_or(0, |(b, _)| b);
                                    let src_v = ValueId(cr.a);
                                    let src_bits = out.scalar_int_info(out.ty(src_v)).map_or(0, |(b, _)| b);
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
                            nrec.aux =
                                out.add_intrinsic(kfrc_body::IntegerIntrinsic::BitCount { kind, zero_poison: true });
                            rewrite.stats.constants_folded += 1;
                        }
                    }
                }
                let out_fact = if rec.op == Opcode::MakeVariant {
                    ValueFact::KnownVariant(rec.aux)
                } else if rec.op == Opcode::Call && fact == ValueFact::Unknown {
                    let csym = &out.callees[nrec.aux as usize].symbol;
                    callees.get_summary(csym).map_or(fact, |s| s.return_fact)
                } else {
                    fact
                };
                out.append_inst(bb, nrec, ty, out_fact)
            } else {
                match rec.op {
                    Opcode::FieldAddr => {
                        let base = path_facts.fold_dominated_select(out, resolve_val(val_map, ValueId(rec.a)));
                        if rec.aux == 0 {
                            return rewrite.folded(base);
                        }
                        if !PassEnv::get().is_disabled("add_sub_const_reassoc") {
                            let relax_ptr = !PassEnv::get().is_disabled("reassoc_ptr_cast");
                            let mut cur = base;
                            for _ in 0..4 {
                                let crec = out.inst(cur);
                                if crec.is_dead() { break; }
                                let unwrap = crec.op == Opcode::Copy
                                    || (relax_ptr
                                        && crec.cast_kind() == Some(CastKind::PtrToPtr)
                                        && out.types.size_of(out.ty(cur)) == Some(8)
                                        && out.types.size_of(out.ty(ValueId(crec.a))) == Some(8));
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
                                rewrite.stats.constants_folded += 1;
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
                        let base = path_facts.fold_dominated_select(out, resolve_val(val_map, ValueId(rec.a)));
                        let idx = path_facts.fold_dominated_select(out, resolve_val(val_map, ValueId(rec.b)));
                        let stride = rec.aux;
                        if let Some(k) = const_scalar_of(out, idx) {
                            if k == 0 || stride == 0 {
                                return rewrite.folded(base);
                            }
                            if let Some(byte_off) = k.checked_mul(u64::from(stride))
                                && let Ok(off_u32) = u32::try_from(byte_off)
                            {
                                rewrite.stats.constants_folded += 1;
                                let (fa_base, fa_off) = if !PassEnv::get().is_disabled("add_sub_const_reassoc") {
                                    let relax_ptr = !PassEnv::get().is_disabled("reassoc_ptr_cast");
                                    let mut cur = base;
                                    if relax_ptr {
                                        for _ in 0..4 {
                                            let cr = out.inst(cur);
                                            if cr.is_dead() { break; }
                                            let unwrap = cr.op == Opcode::Copy
                                                || (cr.cast_kind() == Some(CastKind::PtrToPtr)
                                                    && out.types.size_of(out.ty(cur)) == Some(8)
                                                    && out.types.size_of(out.ty(ValueId(cr.a))) == Some(8));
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
                                let fa = InstRec::new(Opcode::FieldAddr, rec.alias, fa_off, fa_base, 0);
                                return rewrite.emit(out, fa);
                            }
                        }
                        nrec.a = base.0;
                        nrec.b = idx.0;
                    }
                    Opcode::ExtractWord => {
                        let base = resolve_val(val_map, ValueId(rec.a));
                        let mut cur = base;
                        for _ in 0..6 {
                            let r = out.inst(cur);
                            // Never extract a GPR word directly from a vector bank.
                            if !r.is_copy_or_pointer_cast() || out.vec_width_bits(out.ty(ValueId(r.a))).is_some() {
                                break;
                            }
                            cur = ValueId(r.a);
                        }
                        let crec = out.inst(cur);
                        if let Some(v) =
                            try_fold_checked_binop_field(out, bb, cur, rec.aux, ty, rewrite.gvn, rewrite.stats)
                        {
                            return v;
                        }
                        if rec.aux <= 1
                            && let Some(words) = crate::semantic::pair_words(out, cur)
                            && let Some(v) = rewrite.aggregate(out, words[rec.aux as usize])
                        {
                            return v;
                        }
                        if crec.op == Opcode::Const
                            && let ConstData::Scalar(c) = out.consts[crec.aux as usize]
                            && rec.aux <= 1
                        {
                            let w = if rec.aux == 0 { c as u64 } else { (c >> 64) as u64 };
                            return rewrite.fold_const(out, w);
                        }
                        nrec.a = cur.0;
                        if rec.aux == 0 && matches!(out.types.shape(out.ty(base)), TypeShape::Reference { .. }) {
                            let nn = if fact == ValueFact::Unknown {
                                ValueFact::UnsignedRange { min: 1, max: u64::MAX }
                            } else {
                                fact
                            };
                            return rewrite.emit_as(out, nrec, ty, nn);
                        }
                    }
                    Opcode::Cast => {
                        let src = path_facts.fold_dominated_select(out, resolve_val(val_map, ValueId(rec.a)));
                        let ckind = decode_cast(rec.aux);
                        if matches!(ckind, CastKind::IntToInt | CastKind::Transmute) {
                            let src_ty = out.ty(src);
                            if ckind == CastKind::IntToInt && src_ty == ty {
                                return rewrite.folded(src);
                            }
                            // Eliminate `Transmute(Transmute(x)) -> x` when restoring the exact type.
                            if ckind == CastKind::Transmute
                                && out.inst(src).op == Opcode::Cast
                                && decode_cast(out.inst(src).aux) == CastKind::Transmute
                            {
                                let inner = ValueId(out.inst(src).a);
                                if out.ty(inner) == ty {
                                    return rewrite.folded(inner);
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
                                if srec.cast_kind() == Some(CastKind::IntToInt)
                                    && let Some((mid_bits, _)) = out.scalar_int_info(src_ty)
                                    && mid_bits >= dst_bits
                                {
                                    let inner = ValueId(srec.a);
                                    if out.ty(inner) == ty {
                                        return rewrite.folded(inner);
                                    }
                                }
                                if matches!(srec.binary_op(), Some(BinaryOp::BitOr | BinaryOp::BitOrDisjoint)) {
                                    let is_high_shift = |v: ValueId| -> bool {
                                        let r = out.inst(v);
                                        matches!(r.binary_op(), Some(BinaryOp::Shl | BinaryOp::ShlUnchecked))
                                            && const_scalar_of(out, ValueId(r.b))
                                                .and_then(|sh| crate::util::scalar_shift_count(out, ValueId(r.a), sh))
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
                                        if lorec.cast_kind() == Some(CastKind::IntToInt)
                                            && out.ty(ValueId(lorec.a)) == ty
                                        {
                                            return rewrite.folded(ValueId(lorec.a));
                                        }
                                        // Peel multi-piece SROA bit-pack chains `(a | (b << s1)) | (c << s2)`
                                        // and constant low halves, while leaving arbitrary `BitAnd` chains
                                        // for the dedicated DemandedBits pass.
                                        if matches!(lorec.op, Opcode::Const)
                                            || matches!(
                                                lorec.binary_op(),
                                                Some(BinaryOp::BitOr | BinaryOp::BitOrDisjoint)
                                            )
                                        {
                                            rewrite.stats.constants_folded += 1;
                                            nrec.a = lo.0;
                                            return rewrite.emit(out, nrec);
                                        }
                                    }
                                }
                            }
                            if let Some(c) = const_scalar_of(out, src)
                                && let Some((dst_bits, dst_signed)) = out.scalar_int_info(ty)
                                && dst_bits > 0
                                && dst_bits <= 64
                                && !out.types.shape(src_ty).is_float()
                            {
                                let can_fold = match ckind {
                                    CastKind::IntToInt => true,
                                    CastKind::Transmute => out.types.size_of(src_ty) == out.types.size_of(ty),
                                    _ => false,
                                };
                                if can_fold {
                                    let norm_in = if let Some((src_bits, src_signed)) = out.scalar_int_info(src_ty)
                                        && src_bits > 0
                                        && src_bits < 64
                                    {
                                        kfrc_cfg_ir::eval::mask_or_sext(c, src_bits, src_signed)
                                    } else {
                                        c
                                    };
                                    let folded = kfrc_cfg_ir::eval::mask_or_sext(norm_in, dst_bits, dst_signed);
                                    return rewrite.fold_const(out, folded);
                                }
                            }
                        }
                        nrec.a = src.0;
                    }
                    Opcode::Opaque | Opcode::Assume => {
                        nrec.a = resolve_val(val_map, ValueId(rec.a)).0;
                    }
                    Opcode::CheckedBinOp => {
                        let la = path_facts.subst_const(out, bb, resolve_val(val_map, ValueId(rec.a)), rewrite.gvn);
                        let rb = path_facts.subst_const(out, bb, resolve_val(val_map, ValueId(rec.b)), rewrite.gvn);
                        nrec.a = la.0;
                        nrec.b = rb.0;
                        let emitted = if !nrec.is_pinned() {
                            rewrite.emit(out, nrec)
                        } else {
                            out.append_inst(bb, nrec, ty, fact)
                        };
                        let checked_f0 = out.types.field(ty, None, 0).map(|f| f.ty).or_else(|| {
                            match out.types.shape(ty) {
                                TypeShape::Tuple(elems) => elems.first().copied(),
                                _ => None,
                            }
                        });
                        if !nrec.is_pinned()
                            && let Some(val_op) = decode_binop(nrec.aux).checked_value_op()
                            && let Some((int_bits, _)) = out.scalar_int_info(out.ty(la)).filter(|&(b, _)| b > 0 && b <= 64)
                            && out.scalar_int_info(out.ty(rb)).is_some_and(|(b, _)| b == int_bits)
                            && checked_f0.is_some_and(|ft| out.scalar_int_info(ft).is_some_and(|(b, _)| b == int_bits))
                        {
                            let comm = matches!(val_op, BinaryOp::Add | BinaryOp::Mul);
                            let (ka, kb) = if comm && la.0 > rb.0 { (rb.0, la.0) } else { (la.0, rb.0) };
                            rewrite.gvn.entry(GvnKey {
                                op: Opcode::CheckedBinOp as u8,
                                flags: 0,
                                aux: encode_binop(val_op),
                                a: ka,
                                b: kb,
                                c: 1 | (u32::from(int_bits) << 1),
                                ty: 0,
                            }).or_insert(emitted);
                        }
                        return emitted;
                    }
                    Opcode::UpdateField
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
                    rewrite.emit(out, nrec)
                } else {
                    out.append_inst(bb, nrec, ty, fact)
                }
            }
        }
    }
}

fn byte_range_bounds(out: &Function, l: ValueId, r: ValueId) -> Option<(ValueId, ValueId)> {
    let delta = byte_address_difference(out, l, r).or_else(|| byte_address_difference(out, r, l))?;
    let diff = out.inst(delta);
    if diff.op != Opcode::BinOp
        || diff.is_dead()
        || diff.is_pinned()
        || !matches!(decode_binop(diff.aux), BinaryOp::Sub | BinaryOp::SubUnchecked)
    {
        return None;
    }
    let (a, b) = (ValueId(diff.a), ValueId(diff.b));
    [a, b]
        .iter()
        .all(|&v| matches!(out.types.shape(out.ty(v)), TypeShape::Int { width, .. } if width.bits(64) == 64))
        .then_some((a, b))
}

/// Integerized byte addresses still obey (base + index) - base == index.
fn byte_address_difference(out: &Function, end: ValueId, base: ValueId) -> Option<ValueId> {
    if !matches!(out.inst(end).op, Opcode::Copy | Opcode::Cast | Opcode::IndexAddr) { return None; }
    // Only strip representation-preserving casts. A narrowing conversion or
    // extraction from a wide pointer changes the subtraction and must survive.
    let address_bits = |mut v| -> Option<ValueId> {
        for _ in 0..6 {
            if out.scalar_int_info(out.ty(v))?.0 != 64 { return None; }
            let r = out.inst(v);
            let no_op = r.op == Opcode::Copy || matches!(r.cast_kind(), Some(CastKind::PtrToPtr | CastKind::IntToInt));
            if !no_op {
                return Some(v);
            }
            v = ValueId(r.a);
        }
        None
    };
    let addr = out.inst(address_bits(end)?);
    if addr.op != Opcode::IndexAddr || addr.aux != 1 { return None; }
    let index = ValueId(addr.b);
    let ty = out.ty(index);
    if matches!(out.types.shape(ty), TypeShape::Int { .. })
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
/// `Cast(IntToInt)` whenever scalar integer widths or narrow signedness differ
/// (e.g. `u64` -> `u32` / `char`, or `i16` -> `u16`).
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
    if dst_vec != src_vec { return None; }
    let dst_is_float = out.types.shape(dst_ty).is_float();
    let src_is_float = out.types.shape(src_ty).is_float();
    if dst_is_float != src_is_float { return None; }
    if dst_is_float {
        return (out.types.shape(dst_ty) == out.types.shape(src_ty)).then_some(chosen);
    }
    let dst_int = out.scalar_int_info(dst_ty);
    let src_int = out.scalar_int_info(src_ty);
    if let (Some((db, _)), Some((sb, _))) = (dst_int, src_int) {
        if db == sb && !out.needs_integer_extension_cast(dst_ty, src_ty) {
            return Some(chosen);
        }
        if db <= 64 && sb <= 64 {
            let nrec = InstRec::cast(CastKind::IntToInt, chosen);
            return Some(emit_gvn_inst(out, bb, nrec, dst_ty, ValueFact::Unknown, gvn, stats));
        }
        return None;
    }
    let dst_sz = out.types.size_of(dst_ty);
    let src_sz = out.types.size_of(src_ty);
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
    if field_idx > 1 { return None; }
    let cb_rec = out.inst(cb_val);
    if cb_rec.op != Opcode::CheckedBinOp { return None; }
    use crate::checked_fold::{self, Field};
    let [lhs, rhs] = [ValueId(cb_rec.a), ValueId(cb_rec.b)];
    let [l, r] = [lhs, rhs].map(|v| const_scalar_of(out, v));
    let folded = checked_fold::fold(out, cb_rec, field_idx, [l, r], |max| {
        (field_idx == 1).then(|| [unsigned_range_of(out, lhs, l, max), unsigned_range_of(out, rhs, r, max)])
    })?;
    let result = match folded {
        Field::Constant(c) => emit_const_scalar(out, bb, c, dst_ty, gvn),
        Field::Identity(v) => coerce_extracted_value(out, bb, v, dst_ty, gvn, stats)?,
        Field::Range(..) => return None,
    };
    stats.constants_folded += 1;
    Some(result)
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
        if rec.is_dead() { break; }
        if rec.op == Opcode::Copy {
            v = ValueId(rec.a);
        } else if matches!(rec.cast_kind(), Some(CastKind::IntToInt | CastKind::Transmute))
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

#[test]
fn forwarded_constants_use_the_load_extension() {
    use kfrc_body::{FunctionAbi, IntegerWidth, Mutability, RecordedTypes, SizeAlign};

    for width in [IntegerWidth::W8, IntegerWidth::W16, IntegerWidth::W32] {
        let bits = width.bits(64);
        let mask = low_mask(bits);
        for signed in [false, true] {
            for wide in [false, true] {
                let mut types = RecordedTypes::new();
                let src = types.intern_int(if wide { IntegerWidth::W64 } else { width }, !signed);
                let dst = types.intern_int(width, signed);
                let ptr = types.intern(
                    TypeShape::RawPointer { pointee: src, mutability: Mutability::Mut },
                    Some(SizeAlign { size: 8, align: 8 }),
                );
                let mut f = Function::new("forward_constant", FunctionAbi::direct(1), dst, types);
                let addr = f.add_param(ptr, ValueFact::Unknown, 8);
                let bb = f.new_block();
                let alias = AliasDomain::SHARED_UNKNOWN;
                let offset = if wide { 4 } else { 0 };
                let raw = if wide { (mask << 32) | 7 } else if signed { mask } else { u64::MAX };
                let v = f.emit_scalar(bb, u128::from(raw), src);
                f.emit_store(bb, alias, addr, 0, v, src);
                let load = f.emit_load(bb, alias, addr, offset, dst);
                f.set_term(bb, Terminator::Return(Some(load)));
                f.analyze_cfg_and_uses();

                let (out, stats) = fused_forward_reduce(f, None, &NoCallees, false);
                assert_eq!(stats.loads_forwarded, 1);
                let Terminator::Return(Some(ret)) = out.blocks[0].term else { panic!() };
                assert_eq!(out.ty(ret), dst);
                assert_eq!(out.fact(ret), ValueFact::Const(if signed { u64::MAX } else { mask }));
            }
        }
    }
}

#[test]
fn narrow_signedness_coercion_emits_an_explicit_cast() {
    use kfrc_body::{FunctionAbi, IntegerWidth, RecordedTypes};
    use kfrc_cfg_ir::eval::{EvalValue, eval_function};

    for (width, bits) in [
        (IntegerWidth::W8, 8u8),
        (IntegerWidth::W16, 16),
        (IntegerWidth::W32, 32),
    ] {
        for src_signed in [false, true] {
            let dst_signed = !src_signed;
            let mut types = RecordedTypes::new();
            let src_ty = types.intern_int(width, src_signed);
            let dst_ty = types.intern_int(width, dst_signed);
            let mut f = Function::new("coerce_signedness", FunctionAbi::direct(1), dst_ty, types);
            let source = f.add_param(src_ty, ValueFact::Unknown, 0);
            let bb = f.new_block();
            let mut gvn = HashMap::default();
            let mut stats = ForwardStats::default();
            let result = coerce_extracted_value(
                &mut f,
                bb,
                source,
                dst_ty,
                &mut gvn,
                &mut stats,
            )
            .unwrap();
            assert_ne!(result, source, "{bits}-bit source signed={src_signed}");
            assert_eq!(f.inst(result).cast_kind(), Some(CastKind::IntToInt));
            f.blocks[bb.index()].term = Terminator::Return(Some(result));
            f.analyze_cfg_and_uses();

            let raw = (1u64 << (bits - 1)) | 0x25;
            let input = kfrc_cfg_ir::eval::mask_or_sext(raw, bits, src_signed);
            let expected = kfrc_cfg_ir::eval::mask_or_sext(raw, bits, dst_signed);
            let actual = eval_function(&f, &[EvalValue::Scalar(input)], &Default::default()).unwrap();
            assert_eq!(actual.value, EvalValue::Scalar(expected), "{bits}-bit source signed={src_signed}");
        }
    }
}

#[test]
fn algebra_replacements_keep_their_result_type_and_fact() {
    use kfrc_body::{FunctionAbi, IntegerWidth, RecordedTypes};
    use kfrc_cfg_ir::eval::{EvalValue, eval_function};

    for op in [BinaryOp::Div, BinaryOp::Lt, BinaryOp::BitAnd] {
        let mut types = RecordedTypes::new();
        let byte = types.intern_int(IntegerWidth::W8, false);
        let flag = types.intern_shape(TypeShape::Bool);
        let ty = if op == BinaryOp::Div { byte } else { flag };
        let mut f = Function::new("algebra", FunctionAbi::direct(1), ty, types);
        let x = f.add_param(byte, ValueFact::Unknown, 0);
        let bb = f.new_block();
        let a = f.emit_scalar(bb, 3, byte);
        let b = f.emit_scalar(bb, 7, byte);
        let value = if op == BinaryOp::BitAnd {
            let lower = f.emit_binop(bb, BinaryOp::Ge, x, a, flag);
            let upper = f.emit_binop(bb, BinaryOp::Lt, x, b, flag);
            f.emit_binop(bb, op, lower, upper, flag)
        } else {
            let q = f.emit_binop(bb, BinaryOp::Div, x, a, byte);
            f.emit_binop(bb, op, q, b, ty)
        };
        f.set_term(bb, Terminator::Return(Some(value)));
        f.analyze_cfg_and_uses();
        let (out, stats) = fused_forward_reduce(f, None, &NoCallees, false);
        assert!(stats.constants_folded > 0);
        let Terminator::Return(Some(result)) = out.blocks[0].term else { panic!() };
        assert_eq!(out.ty(result), ty);
        let inst = out.inst(result);
        assert_eq!(inst.binary_op(), Some(if op == BinaryOp::Div { op } else { BinaryOp::Lt }));
        let bound = if op == BinaryOp::BitAnd { 4 } else { 21 };
        assert_eq!(out.fact(ValueId(inst.b)), ValueFact::Const(bound));
        for x in 0..=255 {
            let expected = match op {
                BinaryOp::Div => x / 3 / 7,
                BinaryOp::Lt => u64::from(x / 3 < 7),
                _ => u64::from((3..7).contains(&x)),
            };
            let args = [EvalValue::Scalar(x)];
            let eval = eval_function(&out, &args, &Default::default()).unwrap();
            assert_eq!(eval.value, EvalValue::Scalar(expected), "{op:?} {x}");
        }
    }
}

#[test]
fn sentinel_tag_select_folds_to_direct_predicate() {
    use kfrc_body::{FunctionAbi, IntegerWidth, RecordedTypes};
    use kfrc_cfg_ir::eval::{EvalValue, eval_function};

    for (cmp_op, k) in [(BinaryOp::Eq, 1u64), (BinaryOp::Ne, 1), (BinaryOp::Eq, 0), (BinaryOp::Ne, 0)] {
        let mut types = RecordedTypes::new();
        let i32_ty = types.intern_int(IntegerWidth::W32, true);
        let u8_ty = types.intern_int(IntegerWidth::W8, false);
        let bool_ty = types.intern_shape(TypeShape::Bool);
        let mut f = Function::new("sentinel_cmp", FunctionAbi::direct(1), bool_ty, types);
        let d = f.add_param(i32_ty, ValueFact::Unknown, 0);
        let bb = f.new_block();
        let zero = f.emit_scalar(bb, 0, i32_ty);
        let two = f.emit_scalar(bb, 2, u8_ty);
        let is_eq = f.emit_binop(bb, BinaryOp::Eq, d, zero, bool_ty);
        let is_lt = f.emit(bb, InstRec::binop(BinaryOp::Lt, true, d.0, zero.0), bool_ty);
        let lt_u8 = f.emit_cast(bb, CastKind::IntToInt, is_lt, u8_ty);
        let sel = f.emit(bb, InstRec::select(is_eq, two, lt_u8), u8_ty);
        let kv = f.emit_scalar(bb, u128::from(k), u8_ty);
        let res = f.emit_binop(bb, cmp_op, sel, kv, bool_ty);
        f.set_term(bb, Terminator::Return(Some(res)));
        f.analyze_cfg_and_uses();

        let (out, stats) = fused_forward_reduce(f, None, &NoCallees, false);
        assert!(stats.constants_folded > 0);
        assert!(
            out.blocks[0].insts.iter().all(|&v| out.inst(v).is_dead() || out.inst(v).op != Opcode::Select),
            "sentinel select should fold away completely for ({cmp_op:?}, {k})"
        );
        for &x in &[i32::MIN, -100, -1, 0, 1, 100, i32::MAX] {
            let tag = if x == 0 { 2u64 } else { u64::from(x < 0) };
            let expected = u64::from(if cmp_op == BinaryOp::Eq { tag == k } else { tag != k });
            let eval = eval_function(&out, &[EvalValue::Scalar(x as u32 as u64)], &Default::default()).unwrap();
            assert_eq!(eval.value, EvalValue::Scalar(expected), "{cmp_op:?} k={k} x={x}");
        }
    }
}

#[test]
fn lex_pair_sentinel_select_folds_to_u128_compare() {
    use kfrc_body::{FunctionAbi, IntegerWidth, RecordedTypes};
    use kfrc_cfg_ir::eval::{EvalValue, eval_function};

    let mut types = RecordedTypes::new();
    let u64_ty = types.intern_int(IntegerWidth::W64, false);
    let u8_ty = types.intern_int(IntegerWidth::W8, false);
    let bool_ty = types.intern_shape(TypeShape::Bool);
    let mut f = Function::new("lex_pair", FunctionAbi::direct(4), bool_ty, types);
    let q0 = f.add_param(u64_ty, ValueFact::Unknown, 0);
    let q1 = f.add_param(u64_ty, ValueFact::Unknown, 1);
    let k0 = f.add_param(u64_ty, ValueFact::Unknown, 2);
    let k1 = f.add_param(u64_ty, ValueFact::Unknown, 3);
    let bb = f.new_block();
    let two = f.emit_scalar(bb, 2, u8_ty);
    let eq0 = f.emit_binop(bb, BinaryOp::Eq, q0, k0, bool_ty);
    let le0 = f.emit_binop(bb, BinaryOp::Le, q0, k0, bool_ty);
    let le0_u8 = f.emit_cast(bb, CastKind::IntToInt, le0, u8_ty);
    let tag = f.emit(bb, InstRec::select(eq0, two, le0_u8), u8_ty);
    let ne2 = f.emit_binop(bb, BinaryOp::Ne, tag, two, bool_ty);
    let le1 = f.emit_binop(bb, BinaryOp::Le, q1, k1, bool_ty);
    let le1_u8 = f.emit_cast(bb, CastKind::IntToInt, le1, u8_ty);
    let out_u8 = f.emit(bb, InstRec::select(ne2, tag, le1_u8), u8_ty);
    let zero_u8 = f.emit_scalar(bb, 0, u8_ty);
    let out_b = f.emit_binop(bb, BinaryOp::Ne, out_u8, zero_u8, bool_ty);
    f.set_term(bb, Terminator::Return(Some(out_b)));
    f.analyze_cfg_and_uses();

    let (out, stats) = fused_forward_reduce(f, None, &NoCallees, false);
    assert!(stats.constants_folded > 0);
    assert!(
        out.blocks[0].insts.iter().any(|&v| !out.inst(v).is_dead() && out.inst(v).op == Opcode::PackWords),
        "2-word lex compare should fold into PackWords + 128-bit compare"
    );
    let vals = [0u64, 1, 2, u64::MAX - 1, u64::MAX];
    for &a0 in &vals {
        for &a1 in &vals {
            for &b0 in &vals {
                for &b1 in &vals {
                    let expected = u64::from((a0, a1) <= (b0, b1));
                    let args = [
                        EvalValue::Scalar(a0),
                        EvalValue::Scalar(a1),
                        EvalValue::Scalar(b0),
                        EvalValue::Scalar(b1),
                    ];
                    let eval = eval_function(&out, &args, &Default::default()).unwrap();
                    assert_eq!(eval.value, EvalValue::Scalar(expected), "({a0},{a1}) <= ({b0},{b1})");
                }
            }
        }
    }
}

#[test]
fn select_nonnull_index_addr_ne_zero_folds_to_cond() {
    use kfrc_body::{FunctionAbi, IntegerWidth, Mutability, RecordedTypes, SizeAlign};
    use kfrc_cfg_ir::eval::{EvalValue, eval_function};

    let mut types = RecordedTypes::new();
    let u8_ty = types.intern_int(IntegerWidth::W8, false);
    let ptr_u8 = types.intern(
        TypeShape::RawPointer { pointee: u8_ty, mutability: Mutability::Not },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let usize_ty = types.intern_int(IntegerWidth::Pointer, false);
    let bool_ty = types.intern_shape(TypeShape::Bool);

    let mut f = Function::new("zip_next_ne_zero", FunctionAbi::direct(3), bool_ty, types);
    let base = f.add_param(ptr_u8, ValueFact::NonNull, 0);
    let idx = f.add_param(usize_ty, ValueFact::Unknown, 1);
    let len = f.add_param(usize_ty, ValueFact::Unknown, 2);
    let bb = f.new_block();
    let cond = f.emit_binop(bb, BinaryOp::Lt, idx, len, bool_ty);
    // Mimic `BinaryOp::Offset` lowering (`IndexAddr` with `ValueFact::Unknown` on a `NonNull` base).
    let elem_ptr = f.emit(bb, InstRec::index_addr(AliasDomain::SHARED_UNKNOWN, base, idx, 4), ptr_u8);
    let zero = f.emit_scalar(bb, 0, ptr_u8);
    let sel = f.emit(bb, InstRec::select(cond, elem_ptr, zero), ptr_u8);
    let res = f.emit_binop(bb, BinaryOp::Ne, sel, zero, bool_ty);
    f.set_term(bb, Terminator::Return(Some(res)));
    f.analyze_cfg_and_uses();

    let (out, stats) = fused_forward_reduce(f, None, &NoCallees, false);
    assert!(stats.constants_folded > 0);
    assert!(
        out.blocks[0].insts.iter().all(|&v| out.inst(v).is_dead() || out.inst(v).op != Opcode::Select),
        "Ne(Select(cond, IndexAddr(NonNull, idx), 0), 0) must fold directly to `cond`"
    );
    for (i, n) in [(0u64, 0u64), (0, 4), (3, 4), (4, 4), (9, 4)] {
        let eval = eval_function(
            &out,
            &[EvalValue::Scalar(0x1000), EvalValue::Scalar(i), EvalValue::Scalar(n)],
            &Default::default(),
        )
        .unwrap();
        assert_eq!(eval.value, EvalValue::Scalar(u64::from(i < n)), "i={i} n={n}");
    }
}

#[test]
fn discriminant_select_option_ref_index_addr_folds_and_elides_bounds_check() {
    use kfrc_body::{
        EnumLayout, FieldLayout, FunctionAbi, IntegerWidth, Mutability, RecordedTypes, SizeAlign, TagEncoding,
    };

    let mut types = RecordedTypes::new();
    let u8_ty = types.intern_int(IntegerWidth::W8, false);
    let ptr_u8 = types.intern(
        TypeShape::RawPointer { pointee: u8_ty, mutability: Mutability::Not },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let usize_ty = types.intern_int(IntegerWidth::Pointer, false);
    let isize_ty = types.intern_int(IntegerWidth::Pointer, true);
    let bool_ty = types.intern_shape(TypeShape::Bool);
    let opt_ref_ty = types.intern_adt("core::option::Option<&u8>", 8, 8);
    types.enums.insert(
        opt_ref_ty,
        EnumLayout {
            tag: Some(FieldLayout { offset: 0, ty: usize_ty }),
            encoding: TagEncoding::Niche { untagged_variant: 1, niche_variants: 0..=0, niche_start: 0 },
        },
    );

    let mut f = Function::new("blend_tiles_zip_disc", FunctionAbi::direct(3), usize_ty, types);
    let base = f.add_param(ptr_u8, ValueFact::NonNull, 0);
    let idx = f.add_param(usize_ty, ValueFact::Unknown, 1);
    let len = f.add_param(usize_ty, ValueFact::Unknown, 2);
    let entry = f.new_block();
    let some_bb = f.new_block();
    let none_bb = f.new_block();

    let cond = f.emit_binop(entry, BinaryOp::Lt, idx, len, bool_ty);
    let elem_ptr = f.emit(entry, InstRec::index_addr(AliasDomain::SHARED_UNKNOWN, base, idx, 4), ptr_u8);
    let elem_opt = f.emit_cast(entry, CastKind::Transmute, elem_ptr, opt_ref_ty);
    let zero_opt = f.emit_scalar(entry, 0, opt_ref_ty);
    let opt_sel = f.emit(entry, InstRec::select(cond, elem_opt, zero_opt), opt_ref_ty);
    let four = f.emit_scalar(entry, 4, usize_ty);
    let zero_u = f.emit_scalar(entry, 0, usize_ty);
    let chunk_len = f.emit(entry, InstRec::select(cond, four, zero_u), usize_ty);
    let disc = f.emit(entry, InstRec::new(Opcode::Discriminant, AliasDomain::NONE, 0, opt_sel.0, 0), isize_ty);
    f.set_term(
        entry,
        Terminator::Switch {
            discriminant: disc,
            cases: vec![(0, JumpTarget::empty(none_bb))],
            otherwise: JumpTarget::empty(some_bb),
        },
    );

    let three = f.emit_scalar(some_bb, 3, usize_ty);
    let _bc = f.emit(some_bb, InstRec::new(Opcode::BoundsCheck, AliasDomain::NONE, 0, three.0, chunk_len.0), usize_ty);
    f.set_term(some_bb, Terminator::Return(Some(chunk_len)));
    f.set_term(none_bb, Terminator::Return(Some(zero_u)));
    f.analyze_cfg_and_uses();

    let (out, stats) = fused_forward_reduce(f, None, &NoCallees, false);
    assert!(stats.variants_folded > 0);
    assert!(
        out.blocks.iter().all(|b| b.insts.iter().all(|&v| {
            let r = out.inst(v);
            r.is_dead() || !matches!(r.op, Opcode::Discriminant | Opcode::BoundsCheck | Opcode::Select)
        })),
        "Discriminant(Select(cond, IndexAddr(NonNull), 0)) must fold to `cond`, proving `chunk_len == 4` and eliding BoundsCheck"
    );
}
