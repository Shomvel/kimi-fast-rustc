//! 3-step L2 `post_lir` cleanup and scheduling pipeline (ir-and-simd.md §2.4):
//!
//! 1. `lir_cleanup`: 1-pass RPO `Copy` / `ExtractWord(PackWords)` chain folding,
//!    post-`legalize_i128` scalar constant folding (`Const op Const`, `UnaryOp(Const)`,
//!    `Cast(Const)`, `Select(Const, ...)`, `Branch(Const)`, `Switch(Const)`),
//!    2-way `Switch -> Branch`, algebraic identity folding (`x ^ 0 -> x`, `x | 0 -> x`,
//!    `x & 0 -> 0`, `x + 0 -> x`, `Select(c, k, k) -> k`), shared `dead_slot_dse`,
//!    and reverse-RPO linear DCE.
//! 2. `cleanup_layout_cfg`: empty-block threading & linear block merging (refreshing `loop_depth`).
//! 3. `fsched`: unconditional `sink_constants` (absorbing `abi::sink_single_use_constants`,
//!    including hot→cold cross-loop-depth sinking) + `optimize`-gated `sink_increments` &
//!    list scheduling, followed by final post-`fsched` single-block slot lifetime extraction
//!    and `StorageLive`/`StorageDead` erasure (C3).

use kfrc_body::{BinaryOp, CastKind, TypeOracle, TypeShape, UnaryOp};
use kfrc_cfg_ir::PassEnv;
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    ConstData, Function, InstRec, JumpTarget, Opcode, SymbolId, Terminator, ValueFact, ValueId, decode_binop,
    decode_cast, decode_unop, encode_binop, encode_unop,
};
use kfrc_cfg_ir::pointer::scalar_const_u64;

#[inline]
fn bit_mask(bits: u8) -> u64 {
    if bits >= 64 {
        u64::MAX
    } else if bits == 0 {
        0
    } else {
        (1u64 << bits) - 1
    }
}

#[inline]
fn sign_extend(val: u64, bits: u8) -> i64 {
    if bits >= 64 {
        val as i64
    } else if bits == 0 {
        0
    } else {
        let shift = 64 - u32::from(bits);
        ((val << shift) as i64) >> shift
    }
}

/// Evaluate a scalar integer `BinOp` on two 64-bit constants without ever folding a trap.
fn eval_const_scalar_binop(
    bop: BinaryOp,
    signed: bool,
    op_bits: u8,
    dst_bits: u8,
    ca: u64,
    cb: u64,
) -> Option<u64> {
    if op_bits == 0 || op_bits > 64 || dst_bits == 0 || dst_bits > 64 {
        return None;
    }
    let op_m = bit_mask(op_bits);
    let ua = ca & op_m;
    let ub = cb & op_m;
    match bop {
        BinaryOp::Eq => return Some(u64::from(ua == ub)),
        BinaryOp::Ne => return Some(u64::from(ua != ub)),
        BinaryOp::Lt => {
            let r = if signed {
                sign_extend(ua, op_bits) < sign_extend(ub, op_bits)
            } else {
                ua < ub
            };
            return Some(u64::from(r));
        }
        BinaryOp::Le => {
            let r = if signed {
                sign_extend(ua, op_bits) <= sign_extend(ub, op_bits)
            } else {
                ua <= ub
            };
            return Some(u64::from(r));
        }
        BinaryOp::Gt => {
            let r = if signed {
                sign_extend(ua, op_bits) > sign_extend(ub, op_bits)
            } else {
                ua > ub
            };
            return Some(u64::from(r));
        }
        BinaryOp::Ge => {
            let r = if signed {
                sign_extend(ua, op_bits) >= sign_extend(ub, op_bits)
            } else {
                ua >= ub
            };
            return Some(u64::from(r));
        }
        _ => {}
    }

    if op_bits != dst_bits {
        return None;
    }
    let dst_m = bit_mask(dst_bits);
    let raw = match bop {
        BinaryOp::Add | BinaryOp::AddUnchecked => ua.wrapping_add(ub),
        BinaryOp::Sub | BinaryOp::SubUnchecked => ua.wrapping_sub(ub),
        BinaryOp::Mul | BinaryOp::MulUnchecked => ua.wrapping_mul(ub),
        BinaryOp::BitAnd => ua & ub,
        BinaryOp::BitOr | BinaryOp::BitOrDisjoint => ua | ub,
        BinaryOp::BitXor => ua ^ ub,
        BinaryOp::Shl | BinaryOp::ShlUnchecked => {
            if ub >= u64::from(dst_bits) {
                return None;
            }
            ua.wrapping_shl(ub as u32)
        }
        BinaryOp::Shr | BinaryOp::ShrUnchecked => {
            if ub >= u64::from(dst_bits) {
                return None;
            }
            if signed {
                (sign_extend(ua, dst_bits) >> (ub as u32)) as u64
            } else {
                ua >> (ub as u32)
            }
        }
        BinaryOp::Div | BinaryOp::DivExact => {
            if ub == 0 {
                return None;
            }
            if signed {
                let sa = sign_extend(ua, dst_bits);
                let sb = sign_extend(ub, dst_bits);
                let min_s = -(1i64 << (dst_bits - 1));
                if sa == min_s && sb == -1 {
                    return None;
                }
                sa.wrapping_div(sb) as u64
            } else {
                ua / ub
            }
        }
        BinaryOp::Rem => {
            if ub == 0 {
                return None;
            }
            if signed {
                let sa = sign_extend(ua, dst_bits);
                let sb = sign_extend(ub, dst_bits);
                let min_s = -(1i64 << (dst_bits - 1));
                if sa == min_s && sb == -1 {
                    return None;
                }
                sa.wrapping_rem(sb) as u64
            } else {
                ua % ub
            }
        }
        _ => return None,
    };
    Some(raw & dst_m)
}

#[inline]
fn fold_to_scalar_const(func: &mut Function, v: ValueId, val: u64) {
    let cid = func.add_const(ConstData::Scalar(u128::from(val)));
    *func.inst_mut(v) = InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
    func.set_fact(v, ValueFact::Const(val));
}

#[inline]
fn scalar_storage_bits(func: &Function, ty: kfrc_body::TyId) -> Option<u8> {
    if let Some((bits, _)) = func.scalar_int_info(ty) {
        return (bits > 0 && bits <= 64).then_some(bits);
    }
    if matches!(func.types.shape(ty), TypeShape::Float { .. }) || func.vec_width_bits(ty).is_some() {
        return None;
    }
    let sa = func.types.size_align(ty)?;
    match sa.size {
        1 | 2 | 4 | 8 => Some((sa.size * 8) as u8),
        _ => None,
    }
}

/// Test the two arms under the *corresponding* value of the guard.
/// A selected integer need not itself be a bool (e.g. a niche tag).
/// Leave the select alive if another use needs its actual bits.
fn select_branch(f: &Function, v: ValueId, yes: JumpTarget, no: JumpTarget) -> Option<Terminator> {
    let s = f.inst(v);
    if s.op != Opcode::Select || s.is_pinned() || s.is_dead() {
        return None;
    }
    let guard = ValueId(s.aux);
    if !matches!(f.types.shape(f.ty(guard)), TypeShape::Bool) {
        return None;
    }
    let bits = f.scalar_int_info(f.ty(v))?.0;
    if bits == 0 || bits > 64 {
        return None;
    }
    let mask = bit_mask(bits);
    let truth = |arm: ValueId, taken: bool| {
        if f.scalar_int_info(f.ty(arm))?.0 != bits {
            return None;
        }
        if let Some(c) = scalar_const_u64(f, arm) {
            return Some(c & mask != 0);
        }
        match f.fact(arm) {
            ValueFact::NonNull if bits == 64 => return Some(true),
            ValueFact::UnsignedRange { min, max } if min > 0 && min <= max && max <= mask => {
                return Some(true);
            }
            _ => {}
        }
        // If substituting zero would force the opposite branch, this
        // arm cannot be zero. No nonnull assumption about raw pointers.
        let cmp = f.inst(guard);
        if cmp.op != Opcode::BinOp || !matches!(f.types.shape(f.ty(arm)), TypeShape::Int { .. }) {
            return None;
        }
        let op = decode_binop(cmp.aux);
        if !matches!(
            op,
            BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
        ) {
            return None;
        }
        let at_zero = |x| {
            let id = ValueId(x);
            if f.ty(id) != f.ty(arm) {
                return None;
            }
            if id == arm {
                Some(0)
            } else {
                scalar_const_u64(f, id)
            }
        };
        let signed = cmp.is_signed();
        if signed != f.scalar_int_info(f.ty(arm))?.1 && !matches!(op, BinaryOp::Eq | BinaryOp::Ne) {
            return None;
        }
        let result =
            eval_const_scalar_binop(op, signed, bits, 1, at_zero(cmp.a)?, at_zero(cmp.b)?)?;
        ((result != 0) != taken).then_some(true)
    };
    match (truth(ValueId(s.a), true)?, truth(ValueId(s.b), false)?) {
        (true, true) => Some(Terminator::Goto(yes)),
        (false, false) => Some(Terminator::Goto(no)),
        (t, _) => Some(Terminator::Branch {
            cond: guard,
            then_target: if t { yes } else { no },
            else_target: if t { no } else { yes },
        }),
    }
}

#[inline]
fn invert_cmp_op(op: BinaryOp) -> Option<BinaryOp> {
    match op {
        BinaryOp::Eq => Some(BinaryOp::Ne),
        BinaryOp::Ne => Some(BinaryOp::Eq),
        BinaryOp::Lt => Some(BinaryOp::Ge),
        BinaryOp::Le => Some(BinaryOp::Gt),
        BinaryOp::Gt => Some(BinaryOp::Le),
        BinaryOp::Ge => Some(BinaryOp::Lt),
        _ => None,
    }
}

fn is_non_null_symbol_value(func: &Function, mut v: ValueId) -> bool {
    for _ in 0..4 {
        let rec = func.inst(v);
        if rec.is_dead() {
            return false;
        }
        match rec.op {
            Opcode::SymbolAddr => {
                return !func.is_weak_extern_symbol(SymbolId(rec.aux));
            }
            Opcode::Const => {
                return matches!(
                    func.consts.get(rec.aux as usize),
                    Some(ConstData::SymbolAddress { symbol, addend })
                        if !(*addend == 0 && func.is_weak_extern_symbol(*symbol))
                );
            }
            Opcode::Copy => {
                v = ValueId(rec.a);
            }
            Opcode::Cast
                if matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute | CastKind::IntToInt
                ) =>
            {
                let dst_sz = func.types.size_align(func.ty(v)).map(|s| s.size);
                let src = ValueId(rec.a);
                let src_sz = func.types.size_align(func.ty(src)).map(|s| s.size);
                if dst_sz == Some(8) && src_sz == Some(8) {
                    v = src;
                } else {
                    return false;
                }
            }
            _ => return false,
        }
    }
    false
}

// A byte iterator over a subslice often retains the end for later
// iterations. Compute it from the original base and length in parallel
// with the start, even if the slice is packed and cast on the way.
fn slice_end(f: &Function, base: ValueId, count: ValueId) -> Option<(ValueId, ValueId)> {
    let sub = f.inst(count);
    if sub.op != Opcode::BinOp
        || sub.is_dead()
        || sub.is_pinned()
        || !matches!(
            decode_binop(sub.aux),
            BinaryOp::Sub | BinaryOp::SubUnchecked
        )
    {
        return None;
    }
    let (len, offset) = (ValueId(sub.a), ValueId(sub.b));
    if [len, offset, count]
        .iter()
        .any(|&v| !matches!(f.types.shape(f.ty(v)),TypeShape::Int {width,..} if width.bits(64)==64))
    {
        return None;
    }
    let mut cursor = base;
    for _ in 0..6 {
        if f.scalar_int_info(f.ty(cursor))?.0 != 64 {
            return None;
        }
        let r = f.inst(cursor);
        if r.is_pinned() || r.is_dead() {
            return None;
        }
        match r.op {
            Opcode::Copy => cursor = ValueId(r.a),
            Opcode::Cast if decode_cast(r.aux) == CastKind::PtrToPtr => cursor = ValueId(r.a),
            Opcode::ExtractWord if r.aux == 0 => {
                let mut pair = ValueId(r.a);
                let cast = f.inst(pair);
                if cast.op == Opcode::Cast
                    && !cast.is_pinned()
                    && !cast.is_dead()
                    && decode_cast(cast.aux) == CastKind::Transmute
                    && f.types.size_align(f.ty(pair))?.size == 16
                {
                    pair = ValueId(cast.a);
                }
                let pack = f.inst(pair);
                if pack.op != Opcode::PackWords
                    || pack.aux != 0
                    || pack.is_dead()
                    || pack.is_pinned()
                    || f.types.size_align(f.ty(pair))?.size != 16
                    || pack.b != count.0
                {
                    return None;
                }
                cursor = ValueId(pack.a);
            }
            Opcode::IndexAddr
                if r.aux == 1
                    && r.b == offset.0
                    && f.scalar_int_info(f.ty(ValueId(r.a)))?.0 == 64 =>
            {
                return Some((ValueId(r.a), len));
            }
            _ => return None,
        }
    }
    None
}

// Aggregate publication commonly writes several independent fields,
// then reloads the cursor from the very first one. Look through a short
// contiguous run of plain word stores. A different base, an overlap or
// any intervening operation ends the proof.
fn stored_word(f: &Function, v: ValueId, prefix: &[ValueId]) -> Option<ValueId> {
    let load = f.inst(v);
    let is_word = |x: ValueId| matches!(f.types.shape(f.ty(x)),TypeShape::Int{width,signed:false} if width.bits(64)==64);
    for &prev in prefix.iter().rev().take(8) {
        let s = f.inst(prev);
        if s.is_dead() {
            continue;
        }
        if s.op != Opcode::Store || load.a != s.a || load.alias != s.alias {
            return None;
        }
        let val = ValueId(s.b);
        if !is_word(val) {
            return None;
        }
        if load.aux == s.aux {
            return is_word(v).then_some(val);
        }
        // Offsets are encoded as signed x64 displacements.
        if load.aux.abs_diff(s.aux) < 8 || (load.aux as i32).abs_diff(s.aux as i32) < 8 {
            return None;
        }
    }
    None
}

/// A threaded switch may pass different values to the same successor.
/// Compare the actual arguments, not just the destination or pool offset.
fn same_edge(f: &Function, a: JumpTarget, b: JumpTarget) -> bool {
    a.block == b.block && (a.args == b.args || f.edge_arg_slice(a.args) == f.edge_arg_slice(b.args))
}

/// Follow a single empty edge. Reverse order lets a cascade of identical
/// switches collapse without scanning the graph again. Never bypass a
/// parameter definition, an effect, or a target-feature boundary.
fn empty_edge(f: &Function, t: JumpTarget) -> JumpTarget {
    let b = &f.blocks[t.block.index()];
    if t.args.is_empty()
        && b.insts.is_empty()
        && b.params.is_empty()
        && !b.is_feature_guard
        && let Terminator::Goto(next) = b.term
        && b.required_features == f.blocks[next.block.index()].required_features
    {
        next
    } else {
        t
    }
}

/// Step 1: RPO cleanup & constant-folding sweep (fixpoint up to 4 rounds) + shared dead-slot DSE
/// + linear reverse-RPO DCE.
/// Returns `true` if any terminator was simplified (e.g. `Branch(Const) -> Goto`).
pub fn lir_cleanup(func: &mut Function) -> bool {
    let post_lir_fold = !PassEnv::get().is_disabled("post_lir_fold");
    let forward_words = post_lir_fold && !PassEnv::get().is_disabled("stored_word");
    let max_rounds = if post_lir_fold { 4 } else { 1 };
    let rpo = func.compute_rpo();

    // Folds replace records and may intern constants, but never append
    // instructions or change block membership during this sweep.
    let n = func.num_insts();
    let mut alias_map = Vec::with_capacity(n);
    for _round in 0..max_rounds {
        alias_map.clear();
        alias_map.extend((0..n).map(|i| ValueId(i as u32)));
        let mut folded_any = false;

        for &bb in &rpo {
            for pos in 0..func.blocks[bb.index()].insts.len() {
                let v = func.blocks[bb.index()].insts[pos];
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Copy => {
                        let src = alias_map[rec.a as usize];
                        if func.same_bank_and_scalar_width(func.ty(v), func.ty(src)) {
                            alias_map[v.index()] = src;
                        }
                    }
                    Opcode::Cast if !rec.is_pinned() => {
                        let kind = decode_cast(rec.aux);
                        let src = alias_map[rec.a as usize];
                        let dst_ty = func.ty(v);
                        let src_ty = func.ty(src);
                        if kind == CastKind::IntToInt && dst_ty == src_ty {
                            // Fold identity `Cast(IntToInt)` (e.g. `u64 -> u64` emitted by `legalize_i128`).
                            *func.inst_mut(v) = InstRec::new(
                                Opcode::Copy,
                                func.value_ptr_alias(src),
                                0,
                                src.0,
                                0,
                            );
                            alias_map[v.index()] = src;
                            folded_any = true;
                        } else if kind == CastKind::IntToInt
                            && let Some(c) = scalar_const_u64(func, src)
                            && let Some((src_bits, src_signed)) = func.scalar_int_info(src_ty)
                            && let Some((dst_bits, _)) = func.scalar_int_info(dst_ty)
                            && src_bits <= 64
                            && dst_bits <= 64
                        {
                            let folded = if dst_bits <= src_bits {
                                c & bit_mask(dst_bits)
                            } else if src_signed {
                                (sign_extend(c, src_bits) as u64) & bit_mask(dst_bits)
                            } else {
                                c & bit_mask(src_bits)
                            };
                            fold_to_scalar_const(func, v, folded);
                            folded_any = true;
                        }
                    }
                    Opcode::UnaryOp if !rec.is_pinned() => {
                        let dst_ty = func.ty(v);
                        if matches!(func.types.shape(dst_ty), TypeShape::Float { .. })
                            || func.vec_width_bits(dst_ty).is_some()
                        {
                            continue;
                        }
                        let a = alias_map[rec.a as usize];
                        if let Some(ca) = scalar_const_u64(func, a)
                            && let Some((dst_bits, _)) = func.scalar_int_info(dst_ty)
                            && dst_bits <= 64
                        {
                            let folded = match decode_unop(rec.aux) {
                                UnaryOp::Not => {
                                    if matches!(func.types.shape(dst_ty), TypeShape::Bool) {
                                        Some(u64::from((ca & 1) == 0))
                                    } else {
                                        Some((!ca) & bit_mask(dst_bits))
                                    }
                                }
                                UnaryOp::Neg => Some(ca.wrapping_neg() & bit_mask(dst_bits)),
                                UnaryOp::PtrMetadata => None,
                            };
                            if let Some(res) = folded {
                                fold_to_scalar_const(func, v, res);
                                folded_any = true;
                                continue;
                            }
                        }
                        if post_lir_fold
                            && decode_unop(rec.aux) == UnaryOp::Not
                            && matches!(func.types.shape(dst_ty), TypeShape::Bool)
                            && matches!(func.types.shape(func.ty(a)), TypeShape::Bool)
                        {
                            let arec = func.inst(a);
                            if !arec.is_dead()
                                && arec.op == Opcode::UnaryOp
                                && decode_unop(arec.aux) == UnaryOp::Not
                            {
                                let inner = alias_map[arec.a as usize];
                                if func.same_bank_and_scalar_width(dst_ty, func.ty(inner))
                                    && matches!(func.types.shape(func.ty(inner)), TypeShape::Bool)
                                {
                                    alias_map[v.index()] = inner;
                                    folded_any = true;
                                    continue;
                                }
                            }
                            // Enum discriminants often encode a comparison
                            // as isize before casting the 0/1 result to bool.
                            let arec = if arec.op == Opcode::Cast
                                && !arec.is_dead() && !arec.is_pinned()
                                && decode_cast(arec.aux) == CastKind::IntToInt
                            {
                                let inner = alias_map[arec.a as usize];
                                if matches!(func.types.shape(func.ty(inner)), TypeShape::Int { .. })
                                    && func.scalar_int_info(func.ty(inner)).is_some_and(|(n, _)| n <= 64)
                                {
                                    func.inst(inner)
                                } else {
                                    arec
                                }
                            } else {
                                arec
                            };
                            if !arec.is_dead()
                                && !arec.is_pinned()
                                && arec.op == Opcode::BinOp
                                && let Some(inv_op) = invert_cmp_op(decode_binop(arec.aux))
                            {
                                let ca_v = alias_map[arec.a as usize];
                                let cb_v = alias_map[arec.b as usize];
                                if !matches!(func.types.shape(func.ty(ca_v)), TypeShape::Float { .. })
                                    && func.vec_width_bits(func.ty(ca_v)).is_none()
                                {
                                    let mut nrec = InstRec::new(
                                        Opcode::BinOp,
                                        AliasDomain::NONE,
                                        encode_binop(inv_op),
                                        ca_v.0,
                                        cb_v.0,
                                    );
                                    if arec.is_signed() {
                                        nrec.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
                                    }
                                    *func.inst_mut(v) = nrec;
                                    folded_any = true;
                                    continue;
                                }
                            }
                        }
                    }
                    // Preserve single-use loads for DAG folding into
                    // memory-source arithmetic and in-place updates.
                    Opcode::Load if forward_words && rec.uses > 1 && !rec.is_pinned() => {
                        if let Some(src) = stored_word(func, v, &func.blocks[bb.index()].insts[..pos]) {
                            alias_map[v.index()] = alias_map[src.index()];
                        }
                    }
                    Opcode::IndexAddr if post_lir_fold && rec.aux == 1 && !rec.is_pinned() => {
                        if let Some((base, len)) = slice_end(func, ValueId(rec.a), ValueId(rec.b))
                            && !PassEnv::get().is_disabled("slice_end")
                        {
                            let dst = func.inst_mut(v);
                            dst.a = base.0;
                            dst.b = len.0;
                            func.bump_def_epoch();
                            folded_any = true;
                        }
                    }
                    Opcode::ExtractWord if !rec.is_pinned() && rec.aux <= 1 => {
                        let src = alias_map[rec.a as usize];
                        let srec = func.inst(src);
                        if !srec.is_dead() && srec.op == Opcode::PackWords {
                            let cand = if rec.aux == 0 {
                                alias_map[srec.a as usize]
                            } else {
                                alias_map[srec.b as usize]
                            };
                            if func.same_bank_and_scalar_width(func.ty(v), func.ty(cand)) {
                                alias_map[v.index()] = cand;
                            }
                        }
                    }
                    Opcode::Select if !rec.is_pinned() => {
                        let cond = alias_map[rec.aux as usize];
                        let t = alias_map[rec.a as usize];
                        let e = alias_map[rec.b as usize];
                        if let Some(cc) = scalar_const_u64(func, cond) {
                            let chosen = if cc != 0 { t } else { e };
                            if func.same_bank_and_scalar_width(func.ty(v), func.ty(chosen)) {
                                alias_map[v.index()] = chosen;
                                continue;
                            }
                        }
                        if t == e && func.same_bank_and_scalar_width(func.ty(v), func.ty(t)) {
                            alias_map[v.index()] = t;
                        } else if let (Some(ct), Some(ce)) =
                            (scalar_const_u64(func, t), scalar_const_u64(func, e))
                            && ct == ce
                            && !matches!(func.types.shape(func.ty(v)), TypeShape::Float { .. })
                            && func.vec_width_bits(func.ty(v)).is_none()
                        {
                            fold_to_scalar_const(func, v, ct);
                            folded_any = true;
                        }
                    }
                    Opcode::BinOp if !rec.is_pinned() => {
                        // Lightweight constant & algebraic identity folding for post-`legalize_i128` half-words.
                        let dst_ty = func.ty(v);
                        if matches!(func.types.shape(dst_ty), TypeShape::Float { .. })
                            || func.vec_width_bits(dst_ty).is_some()
                        {
                            continue;
                        }
                        let a = alias_map[rec.a as usize];
                        let b = alias_map[rec.b as usize];
                        let ca = scalar_const_u64(func, a);
                        let cb = scalar_const_u64(func, b);
                        let bop = decode_binop(rec.aux);
                        if let Some(answer) =
                            crate::wide_int::compare(func, bop, rec.is_signed(), a, b)
                        {
                            fold_to_scalar_const(func, v, u64::from(answer));
                            folded_any = true;
                            continue;
                        }
                        if let (Some(va), Some(vb)) = (ca, cb) {
                            let bits_opt = if post_lir_fold {
                                scalar_storage_bits(func, func.ty(a))
                                    .zip(scalar_storage_bits(func, func.ty(b)))
                                    .filter(|(ba, bb)| ba == bb)
                                    .and_then(|(ba, _)| {
                                        scalar_storage_bits(func, dst_ty).map(|db| (ba, db))
                                    })
                            } else {
                                func.scalar_int_info(func.ty(a))
                                    .zip(func.scalar_int_info(func.ty(b)))
                                    .filter(|((ba, _), (bb, _))| ba == bb)
                                    .and_then(|((ba, _), _)| {
                                        func.scalar_int_info(dst_ty).map(|(db, _)| (ba, db))
                                    })
                            };
                            let signed = rec.is_signed()
                                || (post_lir_fold
                                    && func
                                        .scalar_int_info(func.ty(a))
                                        .is_some_and(|(_, s)| s));
                            if let Some((op_bits, dst_bits)) = bits_opt
                                && let Some(res) =
                                    eval_const_scalar_binop(bop, signed, op_bits, dst_bits, va, vb)
                            {
                                fold_to_scalar_const(func, v, res);
                                folded_any = true;
                                continue;
                            }
                        }
                        if post_lir_fold && matches!(bop, BinaryOp::Eq | BinaryOp::Ne) {
                            // Fold `Eq/Ne(SymbolAddr | Const(SymbolAddress), 0)` -> `false` / `true`.
                            if (cb == Some(0) && is_non_null_symbol_value(func, a))
                                || (ca == Some(0) && is_non_null_symbol_value(func, b))
                            {
                                fold_to_scalar_const(func, v, u64::from(bop == BinaryOp::Ne));
                                folded_any = true;
                                continue;
                            }
                            // Fold `Eq/Ne(Select(c, t, e), k)` when `k` matches one arm and is
                            // disjoint from the other (e.g. niche enum / `GraphemeState` checks).
                            if matches!(func.types.shape(dst_ty), TypeShape::Bool) {
                                let mut select_folded = false;
                                for (sel_v, k_opt) in [(a, cb), (b, ca)] {
                                    let Some(kv) = k_opt else { continue };
                                    let srec = func.inst(sel_v);
                                    if srec.is_dead() || srec.op != Opcode::Select {
                                        continue;
                                    }
                                    let c = alias_map[srec.aux as usize];
                                    if !matches!(func.types.shape(func.ty(c)), TypeShape::Bool) {
                                        continue;
                                    }
                                    let Some(op_bits) =
                                        scalar_storage_bits(func, func.ty(sel_v))
                                    else {
                                        continue;
                                    };
                                    let mask = bit_mask(op_bits);
                                    let km = kv & mask;
                                    let t = alias_map[srec.a as usize];
                                    let e = alias_map[srec.b as usize];
                                    let arm_eq = |arm: ValueId| -> Option<bool> {
                                        if let Some(cv) = scalar_const_u64(func, arm) {
                                            return Some((cv & mask) == km);
                                        }
                                        if km == 0
                                            && (func.fact(arm) == ValueFact::NonNull
                                                || is_non_null_symbol_value(func, arm))
                                        {
                                            return Some(false);
                                        }
                                        if func
                                            .scalar_int_info(func.ty(arm))
                                            .is_some_and(|(_, s)| !s)
                                        {
                                            if let ValueFact::UnsignedRange { min, max } =
                                                func.fact(arm)
                                                && max <= mask
                                                && (km < min || km > max)
                                            {
                                                return Some(false);
                                            }
                                            if matches!(
                                                func.types.shape(func.ty(arm)),
                                                TypeShape::Char
                                            ) && km > 0x0010_FFFF
                                            {
                                                return Some(false);
                                            }
                                        }
                                        None
                                    };
                                    if let (Some(t_eq), Some(e_eq)) = (arm_eq(t), arm_eq(e)) {
                                        let want_eq = bop == BinaryOp::Eq;
                                        if t_eq == e_eq {
                                            fold_to_scalar_const(
                                                func,
                                                v,
                                                u64::from(t_eq == want_eq),
                                            );
                                        } else if t_eq == want_eq
                                            && func.same_bank_and_scalar_width(dst_ty, func.ty(c))
                                        {
                                            alias_map[v.index()] = c;
                                        } else if t_eq != want_eq {
                                            *func.inst_mut(v) = InstRec::new(
                                                Opcode::UnaryOp,
                                                AliasDomain::NONE,
                                                encode_unop(UnaryOp::Not),
                                                c.0,
                                                0,
                                            );
                                        }
                                        folded_any = true;
                                        select_folded = true;
                                        break;
                                    }
                                }
                                if select_folded {
                                    continue;
                                }
                            }
                        }
                        if post_lir_fold && matches!(func.types.shape(dst_ty), TypeShape::Bool) {
                            let inv_bool_target = match bop {
                                BinaryOp::BitXor if cb == Some(1) => Some((a, true)),
                                BinaryOp::BitXor if ca == Some(1) => Some((b, true)),
                                BinaryOp::Eq if cb == Some(0) => Some((a, true)),
                                BinaryOp::Eq if ca == Some(0) => Some((b, true)),
                                BinaryOp::Ne if cb == Some(0) => Some((a, false)),
                                BinaryOp::Ne if ca == Some(0) => Some((b, false)),
                                BinaryOp::Eq if cb == Some(1) => Some((a, false)),
                                BinaryOp::Eq if ca == Some(1) => Some((b, false)),
                                _ => None,
                            };
                            if let Some((other, invert)) = inv_bool_target
                                && matches!(func.types.shape(func.ty(other)), TypeShape::Bool)
                            {
                                if !invert {
                                    if func.same_bank_and_scalar_width(dst_ty, func.ty(other)) {
                                        alias_map[v.index()] = other;
                                        folded_any = true;
                                        continue;
                                    }
                                } else {
                                    let orec = func.inst(other);
                                    if !orec.is_dead()
                                        && orec.op == Opcode::BinOp
                                        && let Some(inv_op) = invert_cmp_op(decode_binop(orec.aux))
                                    {
                                        let oa = alias_map[orec.a as usize];
                                        let ob = alias_map[orec.b as usize];
                                        if !matches!(
                                            func.types.shape(func.ty(oa)),
                                            TypeShape::Float { .. }
                                        ) && func.vec_width_bits(func.ty(oa)).is_none()
                                        {
                                            let mut nrec = InstRec::new(
                                                Opcode::BinOp,
                                                AliasDomain::NONE,
                                                encode_binop(inv_op),
                                                oa.0,
                                                ob.0,
                                            );
                                            if orec.is_signed() {
                                                nrec.flags |= kfrc_cfg_ir::ir::inst_flags::SIGNED;
                                            }
                                            *func.inst_mut(v) = nrec;
                                            folded_any = true;
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                        match bop {
                            BinaryOp::BitXor
                            | BinaryOp::BitOr
                            | BinaryOp::BitOrDisjoint
                            | BinaryOp::Add => {
                                if cb == Some(0)
                                    && func.same_bank_and_scalar_width(dst_ty, func.ty(a))
                                {
                                    alias_map[v.index()] = a;
                                } else if ca == Some(0)
                                    && func.same_bank_and_scalar_width(dst_ty, func.ty(b))
                                {
                                    alias_map[v.index()] = b;
                                } else if matches!(bop, BinaryOp::BitOr | BinaryOp::BitOrDisjoint)
                                    && let Some((dst_bits, _)) = func.scalar_int_info(dst_ty)
                                    && dst_bits <= 64
                                {
                                    let all_ones = bit_mask(dst_bits);
                                    if ca == Some(all_ones) || cb == Some(all_ones) {
                                        fold_to_scalar_const(func, v, all_ones);
                                        folded_any = true;
                                    }
                                }
                            }
                            BinaryOp::Sub => {
                                if cb == Some(0)
                                    && func.same_bank_and_scalar_width(dst_ty, func.ty(a))
                                {
                                    alias_map[v.index()] = a;
                                } else if a == b
                                    && func
                                        .scalar_int_info(dst_ty)
                                        .is_some_and(|(bits, _)| bits <= 64)
                                {
                                    fold_to_scalar_const(func, v, 0);
                                    folded_any = true;
                                }
                            }
                            BinaryOp::BitAnd => {
                                if ca == Some(0) || cb == Some(0) {
                                    fold_to_scalar_const(func, v, 0);
                                    folded_any = true;
                                } else if let Some((dst_bits, _)) = func.scalar_int_info(dst_ty)
                                    && dst_bits <= 64
                                {
                                    let all_ones = bit_mask(dst_bits);
                                    if cb == Some(all_ones)
                                        && func.same_bank_and_scalar_width(dst_ty, func.ty(a))
                                    {
                                        alias_map[v.index()] = a;
                                    } else if ca == Some(all_ones)
                                        && func.same_bank_and_scalar_width(dst_ty, func.ty(b))
                                    {
                                        alias_map[v.index()] = b;
                                    }
                                }
                            }
                            BinaryOp::Mul | BinaryOp::MulUnchecked => {
                                if ca == Some(0) || cb == Some(0) {
                                    fold_to_scalar_const(func, v, 0);
                                    folded_any = true;
                                } else if cb == Some(1)
                                    && func.same_bank_and_scalar_width(dst_ty, func.ty(a))
                                {
                                    alias_map[v.index()] = a;
                                } else if ca == Some(1)
                                    && func.same_bank_and_scalar_width(dst_ty, func.ty(b))
                                {
                                    alias_map[v.index()] = b;
                                }
                            }
                            BinaryOp::Shl
                            | BinaryOp::Shr
                            | BinaryOp::ShlUnchecked
                            | BinaryOp::ShrUnchecked => {
                                if cb == Some(0)
                                    && func.same_bank_and_scalar_width(dst_ty, func.ty(a))
                                {
                                    alias_map[v.index()] = a;
                                }
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
        }

        let any_remapped = alias_map
            .iter()
            .enumerate()
            .any(|(i, &m)| m.index() != i);
        let mut replaced = false;
        if any_remapped {
            func.remap_all_operands(|v| {
                if v.is_valid() && v.index() < alias_map.len() {
                    let mapped = alias_map[v.index()];
                    replaced |= mapped != v;
                    mapped
                } else {
                    v
                }
            });
        }
        // An alias whose last use was rewritten in a previous round
        // does not change the IR and cannot expose further folds.
        if !replaced && !folded_any {
            break;
        }
    }

    // Fold constant `Branch`/`Switch` terminators and 2-way Switches (`[0 => a, 1 => b] -> Branch`).
    let select_truth = post_lir_fold && !PassEnv::get().is_disabled("select_truth");
    let fold_edges = post_lir_fold && !PassEnv::get().is_disabled("uniform_edges");
    let mut cfg_changed = false;
    for &bb in rpo.iter().rev() {
        let block = &func.blocks[bb.index()];
        let replacement = match &block.term {
            Terminator::Switch { cases, otherwise, .. }
                if fold_edges && !block.is_feature_guard
                    && cases.iter().all(|&(_, t)| same_edge(func, t, *otherwise)) =>
            {
                Some(Terminator::Goto(*otherwise))
            }
            Terminator::Branch { then_target, else_target, .. }
                if fold_edges && !block.is_feature_guard
                    && (same_edge(func, *then_target, *else_target)
                        || (cfg_changed && same_edge(func, empty_edge(func, *then_target),
                            empty_edge(func, *else_target)))) =>
            {
                Some(Terminator::Goto(*then_target))
            }
            Terminator::Branch {
                cond,
                then_target,
                else_target,
            } => scalar_const_u64(func, *cond).map(|c| {
                Terminator::Goto(if c != 0 { *then_target } else { *else_target })
            }).or_else(|| {
                if select_truth {
                    select_branch(func, *cond, *then_target, *else_target)
                } else {
                    None
                }
            }),
            Terminator::Switch {
                discriminant,
                cases,
                otherwise,
            } => {
                let d = *discriminant;
                if let Some(dv) = scalar_const_u64(func, d) {
                    let chosen = cases
                        .iter()
                        .find(|&&(k, _)| k == dv)
                        .map_or(*otherwise, |&(_, t)| t);
                    Some(Terminator::Goto(chosen))
                } else if select_truth
                    && let [(0, zero)] = cases.as_slice()
                    && let Some(branch) = select_branch(func, d, *otherwise, *zero)
                {
                    Some(branch)
                } else if let [(key @ (0 | 1), target)] = cases.as_slice()
                    && matches!(func.types.shape(func.ty(d)), TypeShape::Bool | TypeShape::Int { .. })
                    && func.scalar_int_info(func.ty(d)).is_some_and(|(bits, _)| bits <= 64)
                    && func.inst(d).op == Opcode::BinOp
                    && matches!(decode_binop(func.inst(d).aux),
                        BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le
                        | BinaryOp::Gt | BinaryOp::Ge)
                {
                    // Layout lowering can represent a comparison as a pointer-sized
                    // discriminant. Its value is still exactly 0 or 1.
                    let (then_target, else_target) = if *key == 1 {
                        (*target, *otherwise)
                    } else {
                        (*otherwise, *target)
                    };
                    Some(Terminator::Branch { cond: d, then_target, else_target })
                } else {
                    let other_blk = &func.blocks[otherwise.block.index()];
                    let other_is_unreach = other_blk.insts.iter().all(|&v| func.inst(v).is_dead())
                        && matches!(other_blk.term, Terminator::Unreachable);
                    if cases.len() == 2 && other_is_unreach {
                        let (k0, t0) = cases[0];
                        let (k1, t1) = cases[1];
                        if (k0 == 0 && k1 == 1) || (k0 == 1 && k1 == 0) {
                            let (else_t, then_t) = if k0 == 0 { (t0, t1) } else { (t1, t0) };
                            Some(Terminator::Branch {
                                cond: d,
                                then_target: then_t,
                                else_target: else_t,
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                }
            }
            _ => None,
        };
        if let Some(new_term) = replacement {
            func.blocks[bb.index()].term = new_term;
            cfg_changed = true;
        }
    }

    // A folded terminator can make blocks unreachable. DSE, use counting
    // and reverse DCE must agree on the same set of live blocks.
    let dce_rpo = if cfg_changed { func.compute_rpo() } else { rpo };
    crate::memcpyopt::run_dead_slot_dse_in(func, &dce_rpo);
    func.recompute_uses_in(&dce_rpo);
    let mut worklist: Vec<ValueId> = Vec::new();
    for &bb in dce_rpo.iter().rev() {
        for &v in func.blocks[bb.index()].insts.iter().rev() {
            let rec = func.inst(v);
            if !rec.is_dead()
                && !rec.is_pinned()
                && !matches!(rec.op, Opcode::Param | Opcode::BlockParam)
                && rec.uses == 0
            {
                worklist.push(v);
            }
        }
    }
    let n_now = func.num_insts();
    while let Some(v) = worklist.pop() {
        let rec = func.inst(v);
        if rec.is_dead()
            || rec.is_pinned()
            || matches!(rec.op, Opcode::Param | Opcode::BlockParam)
            || rec.uses != 0
        {
            continue;
        }
        func.inst_mut(v).mark_dead();
        let mut ops = [ValueId::NONE; 4];
        let mut n = 0usize;
        let mut extra_ops: Vec<ValueId> = Vec::new();
        func.for_each_operand(v, |op| {
            if n < ops.len() {
                ops[n] = op;
                n += 1;
            } else {
                extra_ops.push(op);
            }
        });
        for &op in ops[..n].iter().chain(extra_ops.iter()) {
            if op.is_valid() && op.index() < n_now {
                let r = func.inst_mut(op);
                if !r.is_dead() && r.uses < u8::MAX {
                    r.uses = r.uses.saturating_sub(1);
                    if r.uses == 0
                        && !r.is_pinned()
                        && !matches!(r.op, Opcode::Param | Opcode::BlockParam)
                    {
                        worklist.push(op);
                    }
                }
            }
        }
    }
    cfg_changed
}

/// Distribute a word selection over a boolean selection with a constant arm.
/// Both comparisons can then feed conditional moves directly. Do this after
/// linear block merging, which exposes the nested condition behind a phi copy.
fn distribute_loop_selects(func: &mut Function) -> bool {
    let mut changed = false;
    for bi in 0..func.blocks.len() {
        if func.blocks[bi].loop_depth == 0 || func.blocks[bi].is_cold {
            continue;
        }
        let mut pos = 0;
        while pos < func.blocks[bi].insts.len() {
            let v = func.blocks[bi].insts[pos];
            pos += 1;
            let sel = func.inst(v);
            if sel.op != Opcode::Select
                || sel.is_dead()
                || sel.is_pinned()
                || !func
                    .scalar_int_info(func.ty(v))
                    .is_some_and(|(w, _)| (16..=64).contains(&w))
            {
                continue;
            }
            let mut pred = ValueId(sel.aux);
            // Block merging can leave a short chain of phi copies.
            for _ in 0..4 {
                if func.inst(pred).op != Opcode::Copy || func.inst(pred).uses > 1 {
                    break;
                }
                pred = ValueId(func.inst(pred).a);
            }
            let nested = func.inst(pred);
            if nested.op != Opcode::Select
                || nested.uses > 1
                || !matches!(func.types.shape(func.ty(pred)), TypeShape::Bool)
            {
                continue;
            }
            let (guard_true, constant, condition) =
                if let Some(c) = scalar_const_u64(func, ValueId(nested.a)) {
                    (true, c, ValueId(nested.b))
                } else if let Some(c) = scalar_const_u64(func, ValueId(nested.b)) {
                    (false, c, ValueId(nested.a))
                } else {
                    continue;
                };
            let is_compare = |v| {
                let r = func.inst(v);
                r.op == Opcode::BinOp
                    && matches!(
                        decode_binop(r.aux),
                        BinaryOp::Eq
                            | BinaryOp::Ne
                            | BinaryOp::Lt
                            | BinaryOp::Le
                            | BinaryOp::Gt
                            | BinaryOp::Ge
                    )
                    && func
                        .scalar_int_info(func.ty(ValueId(r.a)))
                        .is_some_and(|(w, _)| w <= 64)
            };
            if constant > 1 || !is_compare(ValueId(nested.aux)) {
                continue;
            }
            // A folded diamond often leaves select(c, false, true). Route
            // the two words directly, without materializing and testing !c.
            let arm = |bit| if bit == 0 { sel.b } else { sel.a };
            let other = if let Some(bit @ 0..=1) = scalar_const_u64(func, condition) {
                arm(bit)
            } else if is_compare(condition) {
                let conditional = func.alloc_inst(
                    InstRec::new(Opcode::Select, AliasDomain::NONE, condition.0, sel.a, sel.b),
                    func.ty(v),
                    ValueFact::Unknown,
                );
                func.blocks[bi].insts.insert(pos - 1, conditional);
                pos += 1;
                conditional.0
            } else {
                continue;
            };
            let fixed = arm(constant);
            let (t, e) = if guard_true { (fixed, other) } else { (other, fixed) };
            *func.inst_mut(v) = if t == e {
                InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, t, 0)
            } else {
                InstRec::new(Opcode::Select, AliasDomain::NONE, nested.aux, t, e)
            };
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests;

/// Run the full 3-step L2 `post_lir` sequence on unsealed L-IR `func`.
pub fn run_post_lir(func: &mut Function, optimize: bool) {
    // Step 1: RPO copy/pack/i128 constant & identity cleanup + shared dead-slot DSE + linear DCE.
    if optimize {
        if !PassEnv::get().is_disabled("select_guard") {
            super::select_guard::fold(func);
        }
        super::guarded_args::fold(func);
        super::range_pair::fold(func);
        if !PassEnv::get().is_disabled("memcpyopt") {
            if !PassEnv::get().is_disabled("word_prefix") {
                crate::memcpyopt::forward_word_prefixes(func);
            }
            crate::memcpyopt::sink_discarded_copies(func);
        }
    }
    let peeled = optimize && func.has_loops && !PassEnv::get().is_disabled("peel_checked")
        && super::peel_checked::fold(func);
    let mut term_folded = lir_cleanup(func) || peeled;
    let ordered = optimize && !PassEnv::get().is_disabled("ordering_join")
        && super::ordering_join::fold(func);
    let stepped = optimize && func.has_loops && !PassEnv::get().is_disabled("step_join")
        && super::step_join::fold(func);
    let projected = optimize && !PassEnv::get().is_disabled("stored_select")
        && super::stored_select::fold(func);
    let niche = optimize && !PassEnv::get().is_disabled("niche_guard")
        && super::select_guard::niche::fold(func);
    let cached = optimize && !PassEnv::get().is_disabled("cached_field")
        && super::cached_field::fold(func);
    let pair = optimize && !PassEnv::get().is_disabled("pair_guard")
        && super::pair_guard::fold(func);
    if optimize && (super::range_pair::fold_nested_bounds(func) || niche || cached || pair || projected || stepped || ordered) {
        lir_cleanup(func);
        if stepped && !PassEnv::get().is_disabled("step_compare") {
            super::step_join::compare::fold(func);
        }
        term_folded = true;
    }

    // Step 1.5 (C3 + Wave 1.1): Extract cross-block call-aware slot conflict bitsets FIRST
    // while cross-block markers are intact, then ALWAYS erase non-single-block markers before
    // `cleanup_layout_cfg` and `forward_final_return` so `StorageDead`-only blocks never block
    // return-edge threading. (`fsched` strictly serializes all memory/call effects in order.)
    super::abi_lower::extract_cross_block_slot_conflicts(func);
    super::abi_lower::erase_non_single_block_storage_markers(func);

    // Step 2: Empty-block threading & linear block merging (refreshes `loop_depth` if CFG changed).
    let before_blocks = func.blocks.len();
    crate::forward::cleanup_layout_cfg(func);
    let env = PassEnv::get();
    let exposed = optimize && !env.is_disabled("wide_ret_join")
        && !env.is_disabled("wide_edges_general") && super::wide_return::expose_returns(func);
    let threaded = optimize && !env.is_disabled("stored_guard")
        && super::stored_guard::thread(func);
    if exposed || threaded || term_folded || func.blocks.len() != before_blocks || func.has_loops {
        func.analyze_cfg_and_escapes();
    }

    // Step 3: `fsched` — unconditional `sink_constants` (even at `-O0`, including hot→cold sinking),
    // plus `optimize`-gated `sink_increments` + critical-path list scheduling.
    // Threading return edges exposes final-destination stores that did not
    // jump directly to the ABI return block earlier in the pipeline.
    if optimize && !env.is_disabled("memcpyopt") && crate::memcpyopt::forward_final_return(func) {
        // Forwarding a return copy across edges may alter slot live ranges; fail closed.
        func.slot_liveness_verified.clear();
        func.slot_conflict_bits.clear();
        func.recompute_uses();
    }
    if optimize && !env.is_disabled("byte_scan") && super::byte_scan::fold(func) {
        lir_cleanup(func);
        crate::forward::cleanup_layout_cfg(func);
        func.analyze_cfg_and_escapes();
    }
    if optimize && !env.is_disabled("ordered_scan") && super::ordered_scan::fold(func) {
        lir_cleanup(func);
        func.analyze_cfg_and_escapes();
    }
    if optimize && !env.is_disabled("scan_range") && super::scan_range::fold(func) {
        func.analyze_cfg_and_escapes();
    }
    if optimize && !env.is_disabled("loop_offset") {
        super::loop_offset::fold(func);
    }
    if optimize && func.has_loops && !env.is_disabled("loop_step") && super::loop_step::fold(func) {
        lir_cleanup(func);
    }
    if optimize && !env.is_disabled("scaled_iv") && crate::loops::scaled_iv::reduce(func) {
        lir_cleanup(func);
    }
    // Widen related loop-carried lanes exposed by ABI lowering and CFG cleanup.
    if optimize && !env.is_disabled("slp") && crate::slp::recurrence::run(func) {
        lir_cleanup(func);
    }
    if optimize && func.has_loops && distribute_loop_selects(func) {
        lir_cleanup(func);
    }
    if optimize && !env.is_disabled("range_table") && !env.is_disabled("low_keys") {
        super::range_table::low_keys::run(func);
    }
    if optimize && super::checked_tuple::reuse_checked_word(func) {
        func.bump_def_epoch();
        func.recompute_uses();
    }
    if optimize && crate::wide_int::reuse_low_products(func) {
        func.recompute_uses();
    }
    if optimize && !env.is_disabled("cold_store") {
        super::cold_store::sink(func);
    }
    crate::fsched::run_sink_constants(func);
    if optimize && !env.is_disabled("fsched") {
        crate::fsched::run_fsched_post_sink(func);
    }
    // Refresh exact SSA use counts after `cleanup_layout_cfg` / `fsched` so single-use
    // instruction selection patterns never see stale counts.
    func.recompute_uses();

    // Step 4 (C3): Extract exact post-`fsched` single-block slot lifetimes, then erase every
    // remaining `StorageLive`/`StorageDead` marker before `LirFunction::try_seal`.
    super::abi_lower::extract_and_erase_storage_lifetimes(func);
}
