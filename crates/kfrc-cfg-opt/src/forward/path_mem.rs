use super::*;
pub(super) use crate::semantic::dom_rel::{cmp_implies, invert_cmp_op, swap_cmp_op};

/// Dominator-scoped path-sensitive facts inherited down the dominator tree and refined on
/// single-predecessor `Branch` / `Switch` edges and `Assume` instructions.
///
/// Thin forward-pass adapter over [`crate::semantic::BlockRelations`] and
/// [`crate::semantic::SemanticQuery`] (single source of truth for comparison folding,
/// edge constant substitution, and offset-implied BCE).
#[derive(Clone, Default)]
pub(super) struct PathFacts {
    /// Unified dominator-scoped relational facts (`eq_vars`, `eq_consts`, `not_eq_consts`,
    /// `lt_u`, `assume_lt_u`, `u_ge_const`, `known_cmps`, and 5D `refined` facts).
    pub(super) rel: crate::semantic::BlockRelations,
    known_bool: Vec<(ValueId, bool)>,
}

impl PathFacts {
    pub(super) fn known_const_of(&self, v: ValueId) -> Option<u64> {
        self.rel.known_const_of(v)
    }

    pub(super) fn is_not_eq_const(&self, v: ValueId, c: u64) -> bool {
        self.rel.is_not_eq_const(v, c)
    }

    pub(super) fn known_bool_of(&self, v: ValueId) -> Option<bool> {
        self.known_bool
            .iter()
            .rev()
            .find(|&&(k, _)| k == v)
            .map(|&(_, b)| b)
    }

    pub(super) fn subst_const(
        &self,
        out: &mut Function,
        bb: BlockId,
        v: ValueId,
        gvn: &mut HashMap<GvnKey, ValueId>,
    ) -> ValueId {
        let cur = if !kfrc_cfg_ir::PassEnv::get().is_disabled("eqprop") {
            self.rel.canonical_var(out, v)
        } else {
            v
        };
        if let Some(c) = self.known_const_of(cur) {
            let ty = out.ty(cur);
            if out.word_int_info(ty).is_some() {
                return emit_const_scalar(out, bb, c, ty, gvn);
            }
        }
        cur
    }

    pub(super) fn record_assume_true(&mut self, out: &Function, cond: ValueId) {
        if self.known_bool.len() < 32 && !self.known_bool.iter().any(|&(k, _)| k == cond) {
            self.known_bool.push((cond, true));
        }
        self.rel.ingest_true_cond_with_vals(out, &[], cond, true);
    }

    pub(super) fn record_bounds_check(&mut self, out: &Function, idx: ValueId, len: ValueId) {
        self.rel.record_bounds_check_with_vals(out, &[], idx, len);
    }

    /// True if `idx <u len` is proven by an earlier dominating `Assume` or `BoundsCheck`.
    pub(super) fn proves_u_lt_from_assume(
        &self,
        out: &Function,
        idx: ValueId,
        len: ValueId,
    ) -> bool {
        self.rel.proves_u_lt_from_assume(out, idx, len)
    }

    pub(super) fn record_true(&mut self, out: &Function, cond: ValueId) {
        if self.known_bool.len() < 32 && !self.known_bool.iter().any(|&(k, _)| k == cond) {
            self.known_bool.push((cond, true));
        }
        self.rel.ingest_true_cond_with_vals(out, &[], cond, false);
    }

    pub(super) fn record_false(&mut self, out: &Function, cond: ValueId) {
        if self.known_bool.len() < 32 && !self.known_bool.iter().any(|&(k, _)| k == cond) {
            self.known_bool.push((cond, false));
        }
        self.rel.ingest_false_cond_with_vals(out, &[], cond);
    }

    pub(super) fn proves_u_ge_const(&self, out: &Function, v: ValueId, k: u64) -> bool {
        crate::semantic::SemanticQuery::with_block_rel(out, &[], Some(&self.rel))
            .proves_u_ge_const(v, k, None)
    }

    /// Bound a new unsigned subtraction under a dominating guard. Check the
    /// total offset against the original base, including a shared earlier
    /// subtraction, without changing facts on either of those definitions.
    pub(super) fn sub_range(&self, f: &Function, lhs: ValueId, rhs: ValueId) -> Option<ValueFact> {
        let mut offset = const_scalar_of(f, rhs)?;
        let mut base = lhs;
        let r = f.inst(lhs);
        if r.op == Opcode::BinOp
            && !r.is_signed()
            && matches!(decode_binop(r.aux), BinaryOp::Sub | BinaryOp::SubUnchecked)
        {
            offset = offset.checked_add(const_scalar_of(f, ValueId(r.b))?)?;
            base = ValueId(r.a);
        }
        let ValueFact::UnsignedRange { min, max } = f.fact(base) else {
            return None;
        };
        if max == u64::MAX || !self.proves_u_ge_const(f, base, offset) {
            return None;
        }
        Some(ValueFact::UnsignedRange {
            min: min.saturating_sub(offset),
            max: max.checked_sub(offset)?,
        })
    }

    pub(super) fn max_u_of(&self, out: &Function, v: ValueId, depth: u8) -> Option<u64> {
        crate::semantic::SemanticQuery::with_block_rel(out, &[], Some(&self.rel))
            .max_u_of(v, None, depth)
    }

    /// Bound both operands independently of the result. In particular,
    /// a strict comparison may exclude MAX without a constant bound.
    pub(super) fn unsigned_sum_fits(&self, f: &Function, ty: TyId, a: ValueId, b: ValueId) -> bool {
        let Some((bits, false)) = crate::util::integer(f, a) else {
            return false;
        };
        if f.ty(a) != ty || crate::util::integer(f, b) != Some((bits, false)) {
            return false;
        }
        let max = u64::MAX >> (64 - bits);
        let q = crate::semantic::SemanticQuery::with_block_rel(f, &[], Some(&self.rel));
        let upper = |v| {
            let bound = q.max_u_of(v, None, 1).unwrap_or(max).min(max);
            bound - u64::from(bound == max && !q.may_equal_const(v, max, None))
        };
        upper(a) <= max - upper(b)
    }

    pub(super) fn eval_cmp(
        &self,
        out: &Function,
        op: BinaryOp,
        is_signed: bool,
        a: ValueId,
        b: ValueId,
    ) -> Option<bool> {
        crate::semantic::SemanticQuery::with_block_rel(out, &[], Some(&self.rel))
            .eval_cmp(op, is_signed, a, b, None)
    }
}

pub(super) fn refine_path_facts_from_edge(
    input: &Function,
    out: &Function,
    val_map: &[ValueId],
    pred_old: BlockId,
    dst_old: BlockId,
    facts: &mut PathFacts,
) {
    match &input.blocks[pred_old.index()].term {
        Terminator::Branch {
            cond,
            then_target,
            else_target,
        } => {
            if then_target.block == dst_old && else_target.block != dst_old {
                let c = resolve_val(val_map, *cond);
                if c.is_valid() && c.index() < out.num_insts() {
                    facts.record_true(out, c);
                }
            } else if else_target.block == dst_old && then_target.block != dst_old {
                let c = resolve_val(val_map, *cond);
                if c.is_valid() && c.index() < out.num_insts() {
                    facts.record_false(out, c);
                }
            }
        }
        Terminator::Switch {
            discriminant,
            cases,
            otherwise,
        } => {
            let matching: Vec<u64> = cases
                .iter()
                .filter(|&&(_, t)| t.block == dst_old)
                .map(|&(k, _)| k)
                .collect();
            if !matching.is_empty() && otherwise.block != dst_old {
                let d = resolve_val(val_map, *discriminant);
                if d.is_valid() && d.index() < out.num_insts() {
                    facts.rel.record_switch_arm(d, &matching);
                }
            } else if matching.is_empty() && otherwise.block == dst_old {
                // On the `otherwise` edge of a `Switch`, `d` is provably NOT equal to any case key!
                let d = resolve_val(val_map, *discriminant);
                if d.is_valid() && d.index() < out.num_insts() {
                    facts.rel.record_switch_otherwise(d, cases);
                }
            }
        }
        _ => {}
    }
}


/// A slice data projection through a change of slice view still addresses
/// the original allocation. Keep the typed casts in IR; only canonicalize
/// the memory-cache key, so the normal overlap and alias checks still apply.
fn slice_data(f: &Function, mut v: ValueId) -> Option<ValueId> {
    for _ in 0..6 {
        let ty = f.ty(v);
        let (TypeShape::Reference { pointee, .. } | TypeShape::RawPointer { pointee, .. })
            = f.types.shape(ty) else { return None };
        if !matches!(f.types.shape(*pointee), TypeShape::Slice { .. } | TypeShape::Str)
            || f.types.size_align(ty)?.size != 16
        {
            return None;
        }
        let r = f.inst(v);
        match r.op {
            Opcode::Cast if matches!(decode_cast(r.aux), CastKind::Transmute | CastKind::PtrToPtr) => {
                v = ValueId(r.a);
            }
            Opcode::MakeSlice => return Some(ValueId(r.a)),
            _ => return None,
        }
    }
    None
}

pub(super) fn normalize_mem_base_off(out: &Function, mut addr: ValueId, mut off: u32) -> (ValueId, u32) {
    for _ in 0..8 {
        if !addr.is_valid() || addr.index() >= out.num_insts() {
            break;
        }
        let rec = out.inst(addr);
        match rec.op {
            Opcode::Copy => addr = ValueId(rec.a),
            Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => addr = ValueId(rec.a),
            Opcode::Field if rec.aux == 0 => {
                let Some(data) = slice_data(out, ValueId(rec.a)) else { break };
                addr = data;
            }
            Opcode::FieldAddr => {
                if let Some(next_off) = off.checked_add(rec.aux) {
                    off = next_off;
                    addr = ValueId(rec.a);
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    (addr, off)
}

/// A dynamic index changes the offset, not the allocation. Stop at loads:
/// a pointer fetched from a constant table can point at writable storage.
pub(super) fn reads_literal_storage(f: &Function, mut base: ValueId) -> bool {
    if f.data_objects.is_empty() { return false; }
    for _ in 0..8 {
        let r = f.inst(base);
        let sym = match r.op {
            Opcode::SymbolAddr => f.symbols.get(r.aux as usize),
            Opcode::Const => match f.consts.get(r.aux as usize) {
                Some(ConstData::SymbolAddress { symbol, .. }) => f.symbols.get(symbol.index()),
                _ => return false,
            },
            Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr => { base = ValueId(r.a); continue; }
            Opcode::Cast if matches!(decode_cast(r.aux), CastKind::PtrToPtr | CastKind::Transmute)
                && f.types.size_align(f.ty(base)).is_some_and(|l| l.size == 8)
                && f.types.size_align(f.ty(ValueId(r.a))).is_some_and(|l| l.size == 8) =>
            {
                base = ValueId(r.a);
                continue;
            }
            _ => return false,
        };
        return sym.is_some_and(|name| f.data_objects.iter().any(|obj| obj.symbol == *name
            && obj.binding == kfrc_body::DataBinding::Local && !obj.writable && !obj.thread_local));
    }
    false
}

pub(super) fn try_fold_rodata_load(
    out: &mut Function,
    bb: BlockId,
    addr: ValueId,
    load_off: u32,
    ty: TyId,
    gvn: &mut HashMap<GvnKey, ValueId>,
    stats: &mut ForwardStats,
) -> Option<ValueId> {
    if out.data_objects.is_empty() {
        return None;
    }
    let mut cur = addr;
    let mut total_off = i64::from(load_off);
    for _ in 0..8 {
        let rec = out.inst(cur);
        match rec.op {
            Opcode::Copy => cur = ValueId(rec.a),
            Opcode::Cast
                if matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ) =>
            {
                cur = ValueId(rec.a);
            }
            Opcode::FieldAddr => {
                total_off = total_off.checked_add(i64::from(rec.aux))?;
                cur = ValueId(rec.a);
            }
            Opcode::IndexAddr => {
                let idx_rec = out.inst(ValueId(rec.b));
                if idx_rec.op != Opcode::Const {
                    return None;
                }
                let ConstData::Scalar(c) = out.consts.get(idx_rec.aux as usize)? else {
                    return None;
                };
                let step = (*c as i64).checked_mul(i64::from(rec.aux))?;
                total_off = total_off.checked_add(step)?;
                cur = ValueId(rec.a);
            }
            Opcode::BinOp => {
                let bop = decode_binop(rec.aux);
                let const_i64 = |vid: ValueId| -> Option<i64> {
                    let r = out.inst(vid);
                    if r.op == Opcode::Const {
                        if let Some(ConstData::Scalar(c)) = out.consts.get(r.aux as usize) {
                            return Some(*c as i64);
                        }
                    }
                    None
                };
                match bop {
                    BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset => {
                        if let Some(k) = const_i64(ValueId(rec.b)) {
                            total_off = total_off.checked_add(k)?;
                            cur = ValueId(rec.a);
                        } else if matches!(bop, BinaryOp::Add | BinaryOp::AddUnchecked)
                            && let Some(k) = const_i64(ValueId(rec.a))
                        {
                            total_off = total_off.checked_add(k)?;
                            cur = ValueId(rec.b);
                        } else {
                            return None;
                        }
                    }
                    BinaryOp::Sub | BinaryOp::SubUnchecked => {
                        let k = const_i64(ValueId(rec.b))?;
                        total_off = total_off.checked_sub(k)?;
                        cur = ValueId(rec.a);
                    }
                    _ => return None,
                }
            }
            Opcode::SymbolAddr => {
                let sym = out.symbols.get(rec.aux as usize)?.clone();
                return fold_rodata_bytes(out, bb, &sym, total_off, ty, gvn, stats);
            }
            Opcode::Const => {
                if let ConstData::SymbolAddress { symbol, addend } =
                    out.consts.get(rec.aux as usize)?
                {
                    let sym = out.symbols.get(symbol.index())?.clone();
                    let off = total_off.checked_add(*addend)?;
                    return fold_rodata_bytes(out, bb, &sym, off, ty, gvn, stats);
                }
                return None;
            }
            _ => return None,
        }
    }
    None
}

pub(super) fn fold_rodata_bytes(
    out: &mut Function,
    bb: BlockId,
    sym: &str,
    byte_off: i64,
    ty: TyId,
    gvn: &mut HashMap<GvnKey, ValueId>,
    stats: &mut ForwardStats,
) -> Option<ValueId> {
    if byte_off < 0 {
        return None;
    }
    // L16 + Stage 2b: Never fold Bank-1 SIMD vectors into scalar PackWords; keep vector
    // `.rodata` loads as `Load(SymbolAddr)` (`AliasDomain::ReadOnlyConst` -> LICM hoists them).
    if out.vec_width_bits(ty).is_some() || out.types.semantic().is_vector(ty) {
        return None;
    }
    let off = byte_off as usize;

    enum RodataFold {
        Scalar(u64),
        SymPtr { target: String, addend: i64 },
        FatPtr { target: String, addend: i64, len: u64 },
        TwoWords(u64, u64),
    }

    // Borrow `out.data_objects` immutably to inspect bytes/relocations with zero `Vec` clones.
    let plan = {
        let obj = out
            .data_objects
            .iter()
            .find(|o| o.symbol == sym && !o.writable && !o.thread_local)?;
        let bytes = &obj.bytes;
        let relocs = &obj.relocations;

        let overlaps_reloc = |start: usize, len: usize| -> bool {
            let end = start.saturating_add(len);
            relocs.iter().any(|r| {
                let rs = r.offset as usize;
                let re = rs.saturating_add(8);
                rs < end && re > start
            })
        };

        let read_le = |start: usize, len: usize| -> Option<u64> {
            if start.checked_add(len)? > bytes.len() || len == 0 || len > 8 {
                return None;
            }
            if overlaps_reloc(start, len) {
                return None;
            }
            let mut buf = [0u8; 8];
            buf[..len].copy_from_slice(&bytes[start..start + len]);
            Some(u64::from_le_bytes(buf))
        };

        // 1. Scalar / 1-word load (`1..=8` bytes) with no overlapping relocation.
        if let Some((bits, _)) = out.scalar_int_info(ty) {
            let n = bits.div_ceil(8) as usize;
            if let Some(val) = read_le(off, n) {
                Some(RodataFold::Scalar(val))
            } else {
                None
            }
        } else {
            None
        }
        .or_else(|| {
            let sa = out.types.size_align(ty)?;
            if sa.size >= 1 && sa.size <= 8 {
                if let Some(val) = read_le(off, sa.size as usize) {
                    return Some(RodataFold::Scalar(val));
                }
                if sa.size == 8
                    && let Some(r) = relocs.iter().find(|r| r.offset as usize == off)
                    && !out.weak_extern_symbols.contains(&r.target)
                    && matches!(
                        out.types.shape(ty),
                        TypeShape::Reference { .. }
                            | TypeShape::RawPointer { .. }
                            | TypeShape::Int {
                                width: kfrc_body::IntegerWidth::W64,
                                ..
                            }
                            | TypeShape::Adt { .. }
                            | TypeShape::Tuple(_)
                            | TypeShape::Other { .. }
                    )
                {
                    return Some(RodataFold::SymPtr {
                        target: r.target.clone(),
                        addend: r.addend,
                    });
                }
                return None;
            }
            // 2. 2-word (`9..=16` byte) immutable `.rodata` fat pointer / struct / tuple / enum.
            if sa.size == 16
                && matches!(
                    out.types.shape(ty),
                    TypeShape::Reference { .. }
                        | TypeShape::RawPointer { .. }
                        | TypeShape::Adt { .. }
                        | TypeShape::Tuple(_)
                )
                && let Some(r) = relocs.iter().find(|r| r.offset as usize == off)
                && !out.weak_extern_symbols.contains(&r.target)
                && let Some(len_val) = read_le(off + 8, 8)
            {
                return Some(RodataFold::FatPtr {
                    target: r.target.clone(),
                    addend: r.addend,
                    len: len_val,
                });
            }
            if sa.size > 8 && sa.size <= 16 {
                // L16: Always read the full 8-byte low word (`w0`) for 9..=16B enums so payload
                // bytes packed in bytes `1..8` alongside a 1/2/4-byte tag are never zeroed!
                let w0 = if (out.types.enum_layout(ty).is_some()
                    || matches!(
                        out.types.shape(ty),
                        TypeShape::Adt { .. } | TypeShape::Tuple(_)
                    ))
                    && !matches!(out.types.shape(ty), TypeShape::Simd { .. })
                {
                    read_le(off, 8)?
                } else {
                    return None;
                };
                let rem = (sa.size as usize).saturating_sub(8);
                let w1 = if rem > 0 { read_le(off + 8, rem)? } else { 0 };
                return Some(RodataFold::TwoWords(w0, w1));
            }
            None
        })
    }?;

    match plan {
        RodataFold::Scalar(val) => {
            stats.constants_folded += 1;
            Some(emit_const_scalar(out, bb, val, ty, gvn))
        }
        RodataFold::SymPtr { target, addend } => {
            let sym_id = out.intern_symbol(&target);
            let cid = out.add_const(ConstData::SymbolAddress {
                symbol: sym_id,
                addend,
            });
            stats.constants_folded += 1;
            Some(out.append_inst(
                bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                ty,
                ValueFact::NonNull,
            ))
        }
        RodataFold::FatPtr {
            target,
            addend,
            len,
        } => {
            let u64_ty = out.types.intern_shape(kfrc_body::TypeShape::Int {
                width: kfrc_body::IntegerWidth::W64,
                signed: false,
            });
            let sym_id = out.intern_symbol(&target);
            let cid = out.add_const(ConstData::SymbolAddress {
                symbol: sym_id,
                addend,
            });
            let ptr_v = out.append_inst(
                bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                u64_ty,
                ValueFact::NonNull,
            );
            let len_v = emit_const_scalar(out, bb, len, u64_ty, gvn);
            let nrec = InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, ptr_v.0, len_v.0);
            stats.constants_folded += 1;
            Some(emit_gvn_inst(out, bb, nrec, ty, ValueFact::Unknown, gvn, stats))
        }
        RodataFold::TwoWords(w0, w1) => {
            let u64_ty = out.types.intern_shape(kfrc_body::TypeShape::Int {
                width: kfrc_body::IntegerWidth::W64,
                signed: false,
            });
            let c0 = emit_const_scalar(out, bb, w0, u64_ty, gvn);
            let c1 = emit_const_scalar(out, bb, w1, u64_ty, gvn);
            let nrec = InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, c0.0, c1.0);
            stats.constants_folded += 1;
            Some(emit_gvn_inst(out, bb, nrec, ty, ValueFact::Unknown, gvn, stats))
        }
    }
}


/// Inline small constant-length `memcpy`, `memmove`, and `memset` calls directly into
/// scalar `Load`/`Store` sequences (or `CopyBytes` for 33..=64B `memcpy`).
///
/// For `memmove` (and `memcpy` <= 32B), ALL chunk `Load`s are emitted BEFORE any `Store`,
/// making the transformation 100% overlap-safe while exposing the accesses to Mem2Reg/SROA,
/// load-store forwarding, and avoiding `crosses_call` register clobbering in hot loops!
#[allow(clippy::too_many_arguments)]
pub(super) fn try_inline_mem_intrinsic_call(
    out: &mut Function,
    bb: BlockId,
    symbol: &str,
    dst: ValueId,
    arg1: ValueId,
    len_v: ValueId,
    ret_ty: TyId,
    gvn: &mut HashMap<GvnKey, ValueId>,
    mem_cache: &mut HashMap<MemLocKey, CachedMemVal>,
    cur_escape: EscapeState,
    stats: &mut ForwardStats,
) -> Option<ValueId> {
    let n = const_scalar_of(out, len_v)?;
    let is_cold = out.blocks[bb.index()].is_cold;
    let ret_val = |out: &mut Function, dst: ValueId, ret_ty: TyId| -> ValueId {
        if out.types.size_align(ret_ty).is_some_and(|sa| sa.size == 0) {
            let cid = out.add_const(ConstData::ZeroSized);
            out.append_inst(
                bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                ret_ty,
                ValueFact::Unknown,
            )
        } else if out.ty(dst) == ret_ty {
            dst
        } else {
            out.append_inst(
                bb,
                InstRec::new(
                    Opcode::Cast,
                    out.value_ptr_alias(dst),
                    kfrc_cfg_ir::ir::encode_cast(CastKind::Transmute),
                    dst.0,
                    0,
                ),
                ret_ty,
                out.fact(dst),
            )
        }
    };

    if n == 0 {
        stats.loads_forwarded += 1;
        return Some(ret_val(out, dst, ret_ty));
    }

    let dst_dom = {
        let d = out.value_ptr_alias(dst);
        if d.is_none() {
            AliasDomain::SHARED_UNKNOWN
        } else {
            d
        }
    };
    let unit_ty = out.types.intern(
        TypeShape::Unit,
        Some(kfrc_body::SizeAlign { size: 0, align: 1 }),
    );
    let intern_uint = |out: &mut Function, w: u32| -> TyId {
        let width = match w {
            1 => kfrc_body::IntegerWidth::W8,
            2 => kfrc_body::IntegerWidth::W16,
            4 => kfrc_body::IntegerWidth::W32,
            _ => kfrc_body::IntegerWidth::W64,
        };
        out.types.intern(
            TypeShape::Int {
                width,
                signed: false,
            },
            Some(kfrc_body::SizeAlign {
                size: u64::from(w),
                align: u64::from(w),
            }),
        )
    };

    match symbol {
        "memcpy" | "memmove" => {
            let max_inline = if is_cold { 16 } else { 32 };
            if n <= max_inline {
                let src = arg1;
                let src_dom = {
                    let d = out.value_ptr_alias(src);
                    if d.is_none() {
                        AliasDomain::SHARED_UNKNOWN
                    } else {
                        d
                    }
                };
                // Decompose `[0, n)` into greedy non-overlapping 8/4/2/1-byte chunks.
                let mut chunks: Vec<(u32, u32)> = Vec::with_capacity(6);
                let mut off = 0u32;
                let mut rem = n as u32;
                while rem > 0 {
                    let w = if rem >= 8 {
                        8
                    } else if rem >= 4 {
                        4
                    } else if rem >= 2 {
                        2
                    } else {
                        1
                    };
                    chunks.push((off, w));
                    off += w;
                    rem -= w;
                }
                // Phase 1: emit ALL Loads before any Store (100% overlap-safe for `memmove`!).
                let mut loaded: Vec<(u32, ValueId)> = Vec::with_capacity(chunks.len());
                for &(co, cw) in &chunks {
                    let cty = intern_uint(out, cw);
                    let lv = out.append_inst(
                        bb,
                        InstRec::new(Opcode::Load, src_dom, co, src.0, 0),
                        cty,
                        ValueFact::Unknown,
                    );
                    loaded.push((co, lv));
                }
                // Invalidate clobbered `mem_cache` entries for `dst_dom`.
                mem_cache.retain(|_, cached| {
                    !write_may_clobber_read(dst_dom, cached.domain, cur_escape)
                });
                // Phase 2: emit ALL Stores.
                for &(co, lv) in &loaded {
                    out.append_inst(
                        bb,
                        InstRec::new(Opcode::Store, dst_dom, co, dst.0, lv.0),
                        unit_ty,
                        ValueFact::Unknown,
                    );
                }
                stats.loads_forwarded += 1;
                return Some(ret_val(out, dst, ret_ty));
            }
            if symbol == "memcpy" && !is_cold && n <= 64 {
                let (start, len) = out.push_extra(&[dst.0, arg1.0, len_v.0]);
                mem_cache.retain(|_, cached| {
                    !write_may_clobber_read(dst_dom, cached.domain, cur_escape)
                });
                out.append_inst(
                    bb,
                    InstRec::new(Opcode::CopyBytes, dst_dom, 1, start, len),
                    unit_ty,
                    ValueFact::Unknown,
                );
                stats.loads_forwarded += 1;
                return Some(ret_val(out, dst, ret_ty));
            }
            None
        }
        "memset" => {
            let const_byte = const_scalar_of(out, arg1).map(|v| (v & 0xff) as u64);
            let max_inline = if is_cold {
                16
            } else if const_byte.is_some() {
                64
            } else {
                32
            };
            if n > max_inline {
                return None;
            }
            let mut chunks: Vec<(u32, u32)> = Vec::with_capacity(8);
            let mut off = 0u32;
            let mut rem = n as u32;
            while rem > 0 {
                let w = if rem >= 8 {
                    8
                } else if rem >= 4 {
                    4
                } else if rem >= 2 {
                    2
                } else {
                    1
                };
                chunks.push((off, w));
                off += w;
                rem -= w;
            }
            mem_cache.retain(|_, cached| {
                !write_may_clobber_read(dst_dom, cached.domain, cur_escape)
            });
            if let Some(byte) = const_byte {
                let splat64 = byte.wrapping_mul(0x0101_0101_0101_0101u64);
                for &(co, cw) in &chunks {
                    let cty = intern_uint(out, cw);
                    let mask = if cw == 8 {
                        u64::MAX
                    } else {
                        (1u64 << (cw * 8)) - 1
                    };
                    let sv = emit_const_scalar(out, bb, splat64 & mask, cty, gvn);
                    out.append_inst(
                        bb,
                        InstRec::new(Opcode::Store, dst_dom, co, dst.0, sv.0),
                        unit_ty,
                        ValueFact::Unknown,
                    );
                }
            } else {
                // Runtime byte value: compute `splat64 = (val & 0xff) * 0x0101_0101_0101_0101` once.
                let u64_ty = intern_uint(out, 8);
                let val64 = if out.ty(arg1) == u64_ty {
                    arg1
                } else {
                    out.append_inst(
                        bb,
                        InstRec::new(
                            Opcode::Cast,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                            arg1.0,
                            0,
                        ),
                        u64_ty,
                        ValueFact::Unknown,
                    )
                };
                let c_ff = emit_const_scalar(out, bb, 0xff, u64_ty, gvn);
                let byte64 = emit_gvn_inst(
                    out,
                    bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        encode_binop(BinaryOp::BitAnd),
                        val64.0,
                        c_ff.0,
                    ),
                    u64_ty,
                    ValueFact::UnsignedRange { min: 0, max: 255 },
                    gvn,
                    stats,
                );
                let splat64 = if n >= 2 {
                    let c_rep = emit_const_scalar(out, bb, 0x0101_0101_0101_0101, u64_ty, gvn);
                    emit_gvn_inst(
                        out,
                        bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(BinaryOp::Mul),
                            byte64.0,
                            c_rep.0,
                        ),
                        u64_ty,
                        ValueFact::Unknown,
                        gvn,
                        stats,
                    )
                } else {
                    byte64
                };
                for &(co, cw) in &chunks {
                    let cty = intern_uint(out, cw);
                    let sv = if cw == 8 {
                        splat64
                    } else {
                        out.append_inst(
                            bb,
                            InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                splat64.0,
                                0,
                            ),
                            cty,
                            ValueFact::Unknown,
                        )
                    };
                    out.append_inst(
                        bb,
                        InstRec::new(Opcode::Store, dst_dom, co, dst.0, sv.0),
                        unit_ty,
                        ValueFact::Unknown,
                    );
                }
            }
            stats.loads_forwarded += 1;
            Some(ret_val(out, dst, ret_ty))
        }
        _ => None,
    }
}

#[test]
fn slice_view_observes_the_last_overlapping_store() {
    use kfrc_body::{FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, SizeAlign};
    let mut t = RecordedTypes::new();
    let byte = t.intern(TypeShape::Int { width: IntegerWidth::W8, signed: false },
        Some(SizeAlign { size: 1, align: 1 }));
    let word = t.intern(TypeShape::Int { width: IntegerWidth::Pointer, signed: false },
        Some(SizeAlign { size: 8, align: 8 }));
    let text = t.intern_shape(TypeShape::Str);
    let bytes = t.intern_shape(TypeShape::Slice { element: byte });
    let [ptr, slice, view] = [(byte, 8), (bytes, 16), (text, 16)].map(|(pointee, size)| {
        t.intern(TypeShape::RawPointer { pointee, mutability: Mutability::Mut },
            Some(SizeAlign { size, align: 8 }))
    });
    let mut f = Function::new("slice_view", FunctionAbi {
        args: vec![PassMode::Direct; 3], ret: PassMode::Direct, c_variadic: false,
    }, byte, t);
    let p = f.add_param(ptr, ValueFact::Unknown, 2);
    let a = f.add_param(byte, ValueFact::Unknown, 0);
    let b = f.add_param(byte, ValueFact::Unknown, 0);
    let bb = f.new_block();
    let len = crate::reducers::emit_scalar_const(&mut f, bb, 2, word);
    let alias = AliasDomain::SHARED_UNKNOWN;
    let store = |offset, v| InstRec::new(Opcode::Store, alias, offset, p.0, v);
    f.append_inst(bb, store(0, a.0), byte, ValueFact::Unknown);
    let s = f.append_inst(bb, InstRec::new(Opcode::MakeSlice, alias, 0, p.0, len.0),
        slice, ValueFact::Unknown);
    let cast = kfrc_cfg_ir::ir::encode_cast(CastKind::Transmute);
    let v = f.append_inst(bb, InstRec::new(Opcode::Cast, alias, cast, s.0, 0), view, ValueFact::Unknown);
    let data = f.append_inst(bb, InstRec::new(Opcode::Field, alias, 0, v.0, 0), ptr, ValueFact::Unknown);
    for (offset, expected) in [(0, 2), (1, 1)] {
        let mut f = f.clone();
        f.append_inst(bb, store(offset, b.0), byte, ValueFact::Unknown);
        let value = f.append_inst(bb, InstRec::new(Opcode::Load, alias, 0, data.0, 0),
            byte, ValueFact::Unknown);
        f.set_term(bb, Terminator::Return(Some(value)));
        f.analyze_cfg_and_uses();
        let (out, _) = fused_forward_reduce(f, None, &NoCallees, false);
        assert_eq!(out.blocks[0].term, Terminator::Return(Some(out.param_values[expected])));
    }
}

