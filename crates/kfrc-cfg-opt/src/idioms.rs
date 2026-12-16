//! Structured Rust Idiom Recognition & Lowering (`opt/idioms.rs`).
//!
//! Operates strictly on SSA IR topology + `AliasDomain` / `ValueFact` invariants
//! (never hardcoding `std` symbol names), covering both standard library abstractions
//! and user-written equivalents:
//! - **Idiom #6 (Endian Load/Store Combine)**:
//!   - `from_le_bytes` / `from_be_bytes`: combines 2/4/8 contiguous 1-byte `Load`s
//!     assembled via `zext + shl(8*k) + BitOr` into a single 16/32/64-bit `Load`
//!     (plus `IntegerIntrinsic::ByteSwap` for big-endian).
//!   - `to_le_bytes` / `to_be_bytes`: combines 2/4/8 contiguous 1-byte `Store`s
//!     extracted via `(x >> (8*k)) as u8` into a single 16/32/64-bit `Store`
//!     (plus `IntegerIntrinsic::ByteSwap` for big-endian).

use kfrc_body::fx_hash::HashMap;
use kfrc_body::{
    BinaryOp, CastKind, IntegerIntrinsic, IntegerWidth, SizeAlign, TypeShape,
};

use kfrc_cfg_ir::alias::{AliasDomain, write_may_clobber_read};
use crate::util::scalar_shift_count;

#[cfg(test)]
mod tests;
use kfrc_cfg_ir::ir::{
    Function, InstRec, Opcode, ValueFact, ValueId, decode_binop, decode_cast,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IdiomStats {
    pub endian_loads_combined: u32,
    pub endian_stores_combined: u32,
    pub demanded_bits_simplified: u32,
}

/// Trace a pointer value back to `(base_ptr, const_byte_offset)` through `Copy`/`PtrToPtr`/`FieldAddr`/`IndexAddr(const)`.
fn trace_ptr_const_off(func: &Function, mut v: ValueId) -> Option<(ValueId, u64)> {
    let mut off = 0u64;
    for _ in 0..8 {
        if !v.is_valid() || v.index() >= func.num_insts() {
            break;
        }
        let rec = func.inst(v);
        match rec.op {
            Opcode::Copy => v = ValueId(rec.a),
            Opcode::Cast
                if matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ) =>
            {
                v = ValueId(rec.a);
            }
            Opcode::FieldAddr => {
                off = off.checked_add(u64::from(rec.aux))?;
                v = ValueId(rec.a);
            }
            Opcode::IndexAddr => {
                let idx_v = ValueId(rec.b);
                let k = const_u64(func, idx_v)?;
                let delta = k.checked_mul(u64::from(rec.aux))?;
                off = off.checked_add(delta)?;
                v = ValueId(rec.a);
            }
            _ => break,
        }
    }
    Some((v, off))
}

#[inline]
fn const_u64(func: &Function, v: ValueId) -> Option<u64> {
    crate::util::const_scalar_of(func, v)
}

/// Match a byte extraction `(src_int >> (8 * byte_idx)) as u8` (or `src_int as u8` for `byte_idx == 0`).
fn match_byte_extract(func: &Function, v: ValueId) -> Option<(ValueId, u8)> {
    let rec = func.inst(v);
    if rec.is_dead() {
        return None;
    }
    let inner = match rec.op {
        Opcode::Cast if decode_cast(rec.aux) == CastKind::IntToInt => ValueId(rec.a),
        Opcode::Copy => ValueId(rec.a),
        _ => return None,
    };
    let irec = func.inst(inner);
    // Optional `& 0xff` mask before truncating cast.
    let shifted = if irec.op == Opcode::BinOp
        && decode_binop(irec.aux) == BinaryOp::BitAnd
        && const_u64(func, ValueId(irec.b)) == Some(0xff)
    {
        ValueId(irec.a)
    } else {
        inner
    };
    let srec = func.inst(shifted);
    if srec.op == Opcode::BinOp
        && matches!(
            decode_binop(srec.aux),
            BinaryOp::Shr | BinaryOp::ShrUnchecked
        )
        && let Some(sh) = const_u64(func, ValueId(srec.b))
        && let Some(sh) = scalar_shift_count(func, ValueId(srec.a), sh)
        && sh % 8 == 0
    {
        let src = ValueId(srec.a);
        if func.scalar_int_info(func.ty(src)).is_some_and(|(b, _)| b >= 16 && b <= 64) {
            return Some((src, (sh / 8) as u8));
        }
    }
    if func.scalar_int_info(func.ty(shifted)).is_some_and(|(b, _)| b >= 16 && b <= 64) {
        return Some((shifted, 0));
    }
    None
}

/// Match a single shifted byte term `zext(Load::<u8>(ptr)) << (8 * shift_byte)` (or `shift_byte == 0`).
fn match_shifted_byte_load(
    func: &Function,
    v: ValueId,
    pos_map: &HashMap<ValueId, usize>,
) -> Option<(ValueId, usize, ValueId, u64, AliasDomain, u8)> {
    let mut cur = v;
    let mut shift_byte = 0u8;
    let rec = func.inst(cur);
    if rec.op == Opcode::BinOp
        && matches!(
            decode_binop(rec.aux),
            BinaryOp::Shl | BinaryOp::ShlUnchecked
        )
        && let Some(sh) = const_u64(func, ValueId(rec.b))
        && let Some(sh) = scalar_shift_count(func, ValueId(rec.a), sh)
        && sh % 8 == 0
    {
        shift_byte = (sh / 8) as u8;
        cur = ValueId(rec.a);
    }
    // Peel unsigned widening `Cast(IntToInt)` from `u8` (never signed `i8` sign-extend!).
    let mut load_v = cur;
    for _ in 0..3 {
        let r = func.inst(load_v);
        if r.op == Opcode::Copy {
            load_v = ValueId(r.a);
        } else if r.op == Opcode::Cast && decode_cast(r.aux) == CastKind::IntToInt {
            let src = ValueId(r.a);
            if func.scalar_int_info(func.ty(src)).is_some_and(|(_, signed)| signed) {
                return None;
            }
            load_v = src;
        } else {
            break;
        }
    }
    let lrec = func.inst(load_v);
    if lrec.is_dead()
        || lrec.is_pinned()
        || lrec.op != Opcode::Load
        || kfrc_cfg_ir::summary::mem_access_bytes(func, func.ty(load_v)) != 1
    {
        return None;
    }
    let &load_pos = pos_map.get(&load_v)?;
    let (base, base_off) = trace_ptr_const_off(func, ValueId(lrec.a))?;
    let total_off = base_off.checked_add(u64::from(lrec.aux))?;
    Some((load_v, load_pos, base, total_off, func.memory_access_alias(lrec), shift_byte))
}

/// Recursively collect leaves of a `BitOr`/`BitOrDisjoint` tree (capped at 8 leaves) within the same block.
fn collect_bitor_leaves(
    func: &Function,
    v: ValueId,
    pos_map: &HashMap<ValueId, usize>,
    out: &mut Vec<ValueId>,
) -> bool {
    if out.len() > 8 {
        return false;
    }
    let rec = func.inst(v);
    if rec.op == Opcode::BinOp
        && matches!(
            decode_binop(rec.aux),
            BinaryOp::BitOr | BinaryOp::BitOrDisjoint
        )
        && pos_map.contains_key(&v)
    {
        collect_bitor_leaves(func, ValueId(rec.a), pos_map, out)
            && collect_bitor_leaves(func, ValueId(rec.b), pos_map, out)
    } else {
        out.push(v);
        out.len() <= 8
    }
}

/// Run Idiom #6 (Endian Load-Combine & Store-Combine) across all basic blocks of `func`.
pub fn run_endian_combine(func: &mut Function) -> IdiomStats {
    let mut stats = IdiomStats::default();
    if !cfg!(target_endian = "little") {
        return stats;
    }
    let mut ty_cache: [Option<kfrc_body::TyId>; 4] = [None; 4]; // [u16, u32, u64, unit]
    let get_int_ty = |f: &mut Function, cache: &mut [Option<kfrc_body::TyId>; 4], bytes: u8| {
        let (idx, width) = match bytes {
            2 => (0, IntegerWidth::W16),
            4 => (1, IntegerWidth::W32),
            _ => (2, IntegerWidth::W64),
        };
        *cache[idx].get_or_insert_with(|| {
            f.types.intern(
                TypeShape::Int {
                    width,
                    signed: false,
                },
                Some(SizeAlign {
                    size: u64::from(bytes),
                    align: u64::from(bytes),
                }),
            )
        })
    };
    let get_unit_ty = |f: &mut Function, cache: &mut [Option<kfrc_body::TyId>; 4]| {
        *cache[3].get_or_insert_with(|| {
            f.types
                .intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }))
        })
    };

    for bi in 0..func.blocks.len() {
        let mut store_cnt = 0usize;
        let mut load_cnt = 0usize;
        let mut bitor_cnt = 0usize;
        for &v in &func.blocks[bi].insts {
            let r = func.inst(v);
            if r.is_dead() {
                continue;
            }
            match r.op {
                Opcode::Store => store_cnt += 1,
                Opcode::Load => load_cnt += 1,
                Opcode::BinOp
                    if matches!(
                        decode_binop(r.aux),
                        BinaryOp::BitOr | BinaryOp::BitOrDisjoint
                    ) =>
                {
                    bitor_cnt += 1;
                }
                _ => {}
            }
        }

        // --- Pass 1: Endian Store-Combine (`to_le_bytes` / `to_be_bytes`) ---
        if store_cnt >= 2 {
            struct ByteStore {
                pos: usize,
                inst_v: ValueId,
                off: u64,
                byte_idx: u8,
            }
            struct StoreCombinePlan {
                last_pos: usize,
                base_ptr: ValueId,
                alias: AliasDomain,
                off: u32,
                src_int: ValueId,
                bytes: u8,
                big_endian: bool,
                dead: Vec<ValueId>,
            }
            let old_insts = func.blocks[bi].insts.clone();
            let mut active: Option<(ValueId, AliasDomain, ValueId)> = None;
            let mut run: Vec<ByteStore> = Vec::new();
            let mut plans: Vec<StoreCombinePlan> = Vec::new();

            let flush_run = |active: &mut Option<(ValueId, AliasDomain, ValueId)>,
                             run: &mut Vec<ByteStore>,
                             plans: &mut Vec<StoreCombinePlan>,
                             f: &Function| {
                if let Some((base_ptr, alias, src_int)) = *active
                    && matches!(run.len(), 2 | 4 | 8)
                {
                    let w = run.len() as u8;
                    if f.scalar_int_info(f.ty(src_int))
                        .is_some_and(|(bits, _)| u32::from(bits) >= u32::from(w) * 8)
                    {
                        run.sort_by_key(|s| s.off);
                        let off0 = run[0].off;
                        let contiguous = run
                            .iter()
                            .enumerate()
                            .all(|(i, s)| s.off == off0 + i as u64);
                        if contiguous && u32::try_from(off0).is_ok() {
                            let is_le = run
                                .iter()
                                .enumerate()
                                .all(|(i, s)| s.byte_idx == i as u8);
                            let is_be = run
                                .iter()
                                .enumerate()
                                .all(|(i, s)| s.byte_idx == (w - 1 - i as u8));
                            if is_le || is_be {
                                let last_pos = run.iter().map(|s| s.pos).max().unwrap_or(0);
                                let dead = run.iter().map(|s| s.inst_v).collect();
                                plans.push(StoreCombinePlan {
                                    last_pos,
                                    base_ptr,
                                    alias,
                                    off: off0 as u32,
                                    src_int,
                                    bytes: w,
                                    big_endian: is_be && !is_le,
                                    dead,
                                });
                            }
                        }
                    }
                }
                *active = None;
                run.clear();
            };

            for (pos, &v) in old_insts.iter().enumerate() {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Store => {
                        let val_v = ValueId(rec.b);
                        if kfrc_cfg_ir::summary::mem_access_bytes(func, func.ty(val_v)) == 1
                            && let Some((src_int, byte_idx)) = match_byte_extract(func, val_v)
                            && let Some((base_ptr, base_off)) =
                                trace_ptr_const_off(func, ValueId(rec.a))
                            && let Some(total_off) = base_off.checked_add(u64::from(rec.aux))
                        {
                            let key = (base_ptr, func.memory_access_alias(rec), src_int);
                            if active != Some(key) {
                                flush_run(&mut active, &mut run, &mut plans, func);
                                active = Some(key);
                            }
                            run.push(ByteStore {
                                pos,
                                inst_v: v,
                                off: total_off,
                                byte_idx,
                            });
                            continue;
                        }
                        flush_run(&mut active, &mut run, &mut plans, func);
                    }
                    Opcode::Const
                    | Opcode::Copy
                    | Opcode::SymbolAddr
                    | Opcode::SlotAddr
                    | Opcode::FieldAddr
                    | Opcode::IndexAddr
                    | Opcode::Cast
                    | Opcode::UnaryOp
                    | Opcode::Select
                    | Opcode::VecUnary
                    | Opcode::VecBinOp
                    | Opcode::VecOp3
                    | Opcode::Assume
                    | Opcode::Escape => {}
                    Opcode::BinOp if !decode_binop(rec.aux).may_trap() && !rec.is_pinned() => {}
                    _ => flush_run(&mut active, &mut run, &mut plans, func),
                }
            }
            flush_run(&mut active, &mut run, &mut plans, func);

            if !plans.is_empty() {
                let unit_ty = get_unit_ty(func, &mut ty_cache);
                let mut insert_at: HashMap<usize, Vec<ValueId>> = HashMap::default();
                for p in plans {
                    for dv in p.dead {
                        func.insts_mut()[dv.index()].mark_dead();
                    }
                    let int_ty = get_int_ty(func, &mut ty_cache, p.bytes);
                    let mut extra = Vec::with_capacity(3);
                    let mut store_val = p.src_int;
                    if func.ty(store_val) != int_ty {
                        let c = func.alloc_inst(
                            InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                store_val.0,
                                0,
                            ),
                            int_ty,
                            ValueFact::Unknown,
                        );
                        extra.push(c);
                        store_val = c;
                    }
                    if p.big_endian {
                        let bs_id = func.add_intrinsic(IntegerIntrinsic::ByteSwap);
                        let (es, el) = func.push_extra(&[store_val.0]);
                        let swapped = func.alloc_inst(
                            InstRec::new(Opcode::IntIntrinsic, AliasDomain::NONE, bs_id, es, el),
                            int_ty,
                            ValueFact::Unknown,
                        );
                        extra.push(swapped);
                        store_val = swapped;
                    }
                    let st = func.alloc_inst(
                        InstRec::new(Opcode::Store, p.alias, p.off, p.base_ptr.0, store_val.0),
                        unit_ty,
                        ValueFact::Unknown,
                    );
                    extra.push(st);
                    insert_at.entry(p.last_pos).or_default().extend(extra);
                    stats.endian_stores_combined += 1;
                }
                let mut new_insts = Vec::with_capacity(old_insts.len() + 8);
                for (pos, v) in old_insts.into_iter().enumerate() {
                    if !func.inst(v).is_dead() {
                        new_insts.push(v);
                    }
                    if let Some(extra) = insert_at.remove(&pos) {
                        new_insts.extend(extra);
                    }
                }
                func.blocks[bi].insts = new_insts;
            }
        }

        // --- Pass 2: Endian Load-Combine (`from_le_bytes` / `from_be_bytes`) ---
        if load_cnt >= 2 && bitor_cnt >= 1 {
            let block_escape = func.blocks[bi].escape_out;
            let old_insts = func.blocks[bi].insts.clone();
            let mut pos_map: HashMap<ValueId, usize> = HashMap::default();
            for (pos, &v) in old_insts.iter().enumerate() {
                if !func.inst(v).is_dead() {
                    pos_map.insert(v, pos);
                }
            }
            struct LoadCombinePlan {
                root_pos: usize,
                root_v: ValueId,
                base_ptr: ValueId,
                alias: AliasDomain,
                off: u32,
                bytes: u8,
                big_endian: bool,
                root_ty: kfrc_body::TyId,
            }
            let mut plans: Vec<LoadCombinePlan> = Vec::new();
            let mut consumed_roots: HashMap<ValueId, ()> = HashMap::default();

            // Walk backward so outer `BitOr` roots are matched before inner sub-trees!
            for (pos, &v) in old_insts.iter().enumerate().rev() {
                let rec = func.inst(v);
                if rec.is_dead()
                    || rec.is_pinned()
                    || consumed_roots.contains_key(&v)
                    || rec.op != Opcode::BinOp
                    || !matches!(
                        decode_binop(rec.aux),
                        BinaryOp::BitOr | BinaryOp::BitOrDisjoint
                    )
                {
                    continue;
                }
                let root_ty = func.ty(v);
                let Some((root_bits, _)) = func.scalar_int_info(root_ty) else {
                    continue;
                };
                if !matches!(root_bits, 16 | 32 | 64) {
                    continue;
                }
                let mut leaves = Vec::with_capacity(8);
                if !collect_bitor_leaves(func, v, &pos_map, &mut leaves) {
                    continue;
                }
                let w = leaves.len();
                if !matches!(w, 2 | 4 | 8) || (w as u32) * 8 > u32::from(root_bits) {
                    continue;
                }
                let mut parsed = Vec::with_capacity(w);
                let mut ok = true;
                for &lv in &leaves {
                    if let Some(info) = match_shifted_byte_load(func, lv, &pos_map) {
                        parsed.push(info);
                    } else {
                        ok = false;
                        break;
                    }
                }
                if !ok {
                    continue;
                }
                let base_ptr = parsed[0].2;
                let alias = parsed[0].4;
                if !parsed.iter().all(|p| p.2 == base_ptr && p.4 == alias) {
                    continue;
                }
                parsed.sort_by_key(|p| p.3);
                let off0 = parsed[0].3;
                let contiguous = parsed
                    .iter()
                    .enumerate()
                    .all(|(i, p)| p.3 == off0 + i as u64);
                if !contiguous || u32::try_from(off0).is_err() {
                    continue;
                }
                let w_u8 = w as u8;
                let is_le = parsed.iter().enumerate().all(|(i, p)| p.5 == i as u8);
                let is_be = parsed
                    .iter()
                    .enumerate()
                    .all(|(i, p)| p.5 == (w_u8 - 1 - i as u8));
                if !is_le && !is_be {
                    continue;
                }
                // Verify no clobbering Store/Call/Fence/Trap occurred between the earliest Load and `root_pos`!
                let min_load_pos = parsed.iter().map(|p| p.1).min().unwrap_or(pos);
                let mut clobbered = false;
                for &mid_v in &old_insts[min_load_pos..pos] {
                    let mr = func.inst(mid_v);
                    if mr.is_dead() {
                        continue;
                    }
                    match mr.op {
                        Opcode::Store => {
                            if write_may_clobber_read(func.memory_access_alias(mr), alias, block_escape) {
                                clobbered = true;
                                break;
                            }
                        }
                        _ if mr.blocks_load_motion() => {
                            clobbered = true;
                            break;
                        }
                        _ => {}
                    }
                }
                if clobbered {
                    continue;
                }
                // Mark inner `BitOr` nodes consumed so we don't double-combine sub-trees.
                let mut mark_stack = vec![v];
                while let Some(cur) = mark_stack.pop() {
                    if consumed_roots.insert(cur, ()).is_none() {
                        let cr = func.inst(cur);
                        if cr.op == Opcode::BinOp
                            && matches!(
                                decode_binop(cr.aux),
                                BinaryOp::BitOr | BinaryOp::BitOrDisjoint
                            )
                        {
                            mark_stack.push(ValueId(cr.a));
                            mark_stack.push(ValueId(cr.b));
                        }
                    }
                }
                plans.push(LoadCombinePlan {
                    root_pos: pos,
                    root_v: v,
                    base_ptr,
                    alias,
                    off: off0 as u32,
                    bytes: w_u8,
                    big_endian: is_be && !is_le,
                    root_ty,
                });
            }

            if !plans.is_empty() {
                let mut insert_before: HashMap<usize, Vec<ValueId>> = HashMap::default();
                for p in plans {
                    let load_ty = get_int_ty(func, &mut ty_cache, p.bytes);
                    let mut pre = Vec::with_capacity(2);
                    let ld = func.alloc_inst(
                        InstRec::new(Opcode::Load, p.alias, p.off, p.base_ptr.0, 0),
                        load_ty,
                        ValueFact::Unknown,
                    );
                    pre.push(ld);
                    let mut res_v = ld;
                    if p.big_endian {
                        let bs_id = func.add_intrinsic(IntegerIntrinsic::ByteSwap);
                        let (es, el) = func.push_extra(&[res_v.0]);
                        let swapped = func.alloc_inst(
                            InstRec::new(Opcode::IntIntrinsic, AliasDomain::NONE, bs_id, es, el),
                            load_ty,
                            ValueFact::Unknown,
                        );
                        pre.push(swapped);
                        res_v = swapped;
                    }
                    // Replace `root_v` in-place with `Copy(res_v)` (or widening `IntToInt` cast)!
                    if load_ty == p.root_ty {
                        func.insts_mut()[p.root_v.index()] =
                            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, res_v.0, 0);
                    } else {
                        func.insts_mut()[p.root_v.index()] = InstRec::new(
                            Opcode::Cast,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                            res_v.0,
                            0,
                        );
                    }
                    insert_before.entry(p.root_pos).or_default().extend(pre);
                    stats.endian_loads_combined += 1;
                }
                let mut new_insts = Vec::with_capacity(old_insts.len() + 8);
                for (pos, v) in old_insts.into_iter().enumerate() {
                    if let Some(pre) = insert_before.remove(&pos) {
                        new_insts.extend(pre);
                    }
                    new_insts.push(v);
                }
                func.blocks[bi].insts = new_insts;
            }
        }
    }

    if stats.endian_loads_combined > 0 || stats.endian_stores_combined > 0 {
        func.recompute_uses();
    }
    stats
}

#[inline]
fn int_width_mask(bits: u8) -> u64 {
    if bits >= 64 {
        u64::MAX
    } else if bits == 0 {
        0
    } else {
        (1u64 << bits) - 1
    }
}

/// Conservative upper bound on bits that may be `1` in `v` (0 in returned mask = proven 0).
fn possible_one_bits(func: &Function, v: ValueId) -> u64 {
    if !v.is_valid() || v.index() >= func.num_insts() {
        return u64::MAX;
    }
    let mut mask = u64::MAX;
    if let Some((bits, false)) = func.scalar_int_info(func.ty(v)) {
        mask &= int_width_mask(bits);
    }
    match func.fact(v) {
        ValueFact::Const(c) => return c & mask,
        ValueFact::UnsignedRange { max, .. } => {
            mask &= if max == 0 {
                0
            } else {
                u64::MAX >> max.leading_zeros()
            };
        }
        _ => {}
    }
    let rec = func.inst(v);
    if !rec.is_dead() && rec.op == Opcode::BinOp {
        match decode_binop(rec.aux) {
            BinaryOp::Shl | BinaryOp::ShlUnchecked => {
                if let Some(sh) = const_u64(func, ValueId(rec.b))
                    && let Some(sh) = scalar_shift_count(func, ValueId(rec.a), sh)
                {
                    mask &= u64::MAX << sh;
                }
            }
            BinaryOp::BitAnd => {
                if let Some(c) = const_u64(func, ValueId(rec.b)) {
                    mask &= c;
                }
                if let Some(c) = const_u64(func, ValueId(rec.a)) {
                    mask &= c;
                }
            }
            _ => {}
        }
    }
    mask
}

/// Stage 2 ③ (Blueprint §4.2 ②): Single-use backward `DemandedBits` simplification.
///
/// Seeds demanded bitmasks from truncating `Cast(IntToInt)`, `BitAnd(x, Const(M))`, and narrow
/// `Store`s (1/2/4B), propagating strictly through single-use (`uses == 1`) pure total integer
/// chains (`BitAnd`, `BitOr`, `BitXor`, `Add`, `Sub`, `Cast(IntToInt)`).
pub fn run_demanded_bits(func: &mut Function) -> u32 {
    if func.num_insts() > 4096 {
        return 0;
    }
    func.recompute_uses();
    let mut simplified = 0u32;
    // Track per-value demanded bitmask (only populated for `uses == 1` values when a narrower
    // mask than the full integer width is demanded by its sole consumer).
    let mut demanded: Vec<Option<u64>> = vec![None; func.num_insts()];

    let rpo = func.compute_rpo();
    for &bb in rpo.iter().rev() {
        let insts = func.blocks[bb.index()].insts.clone();
        for &v in insts.iter().rev() {
            let rec = func.inst(v);
            if rec.is_dead() || (rec.is_pinned() && rec.op != Opcode::Store) {
                continue;
            }
            match rec.op {
                Opcode::Store => {
                    let val_v = ValueId(rec.b);
                    let w = kfrc_cfg_ir::summary::mem_access_bytes(func, func.ty(val_v));
                    if matches!(w, 1 | 2 | 4)
                        && val_v.index() < demanded.len()
                        && func.inst(val_v).uses == 1
                    {
                        demanded[val_v.index()] = Some(int_width_mask((w * 8) as u8));
                    }
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::IntToInt => {
                    let src_v = ValueId(rec.a);
                    if let Some((dst_bits, dst_signed)) = func.scalar_int_info(func.ty(v))
                        && let Some((src_bits, src_signed)) = func.scalar_int_info(func.ty(src_v))
                    {
                        // Short-circuit `trunc(ext(orig))` even when `orig` has multiple uses!
                        let srec = func.inst(src_v);
                        if !srec.is_dead()
                            && srec.op == Opcode::Cast
                            && decode_cast(srec.aux) == CastKind::IntToInt
                        {
                            let orig_v = ValueId(srec.a);
                            if let Some((orig_bits, orig_signed)) =
                                func.scalar_int_info(func.ty(orig_v))
                            {
                                // Case 1: `dst_bits <= orig_bits < src_bits` -> `ext` bits are all discarded!
                                if dst_bits <= orig_bits && orig_bits < src_bits {
                                    if func.ty(orig_v) == func.ty(v) {
                                        func.insts_mut()[v.index()] = InstRec::new(
                                            Opcode::Copy,
                                            AliasDomain::NONE,
                                            0,
                                            orig_v.0,
                                            0,
                                        );
                                        func.facts_mut()[v.index()] = func.fact(orig_v);
                                    } else {
                                        func.insts_mut()[v.index()].a = orig_v.0;
                                    }
                                    simplified += 1;
                                    continue;
                                }
                                // Case 2: unsigned `orig_bits < dst_bits < src_bits` -> direct zext `orig -> dst`!
                                if !orig_signed
                                    && !src_signed
                                    && !dst_signed
                                    && orig_bits < dst_bits
                                    && dst_bits < src_bits
                                {
                                    func.insts_mut()[v.index()].a = orig_v.0;
                                    simplified += 1;
                                    continue;
                                }
                            }
                        }
                        if dst_bits < src_bits
                            && src_v.index() < demanded.len()
                            && func.inst(src_v).uses == 1
                        {
                            let d = demanded[v.index()]
                                .unwrap_or(int_width_mask(dst_bits))
                                & int_width_mask(dst_bits);
                            demanded[src_v.index()] = Some(d);
                        }
                    }
                }
                Opcode::BinOp => {
                    let Some((bits @ 1..=64, _)) = func.scalar_int_info(func.ty(v)) else {
                        continue;
                    };
                    let full = int_width_mask(bits);
                    let cur_dem = demanded[v.index()].unwrap_or(full) & full;
                    let op = decode_binop(rec.aux);
                    let lhs = ValueId(rec.a);
                    let rhs = ValueId(rec.b);
                    match op {
                        BinaryOp::BitAnd => {
                            if let Some(m) = const_u64(func, rhs) {
                                if (m & cur_dem) == cur_dem {
                                    // Mask preserves every demanded bit -> drop `BitAnd`!
                                    func.insts_mut()[v.index()] = InstRec::new(
                                        Opcode::Copy,
                                        AliasDomain::NONE,
                                        0,
                                        lhs.0,
                                        0,
                                    );
                                    func.facts_mut()[v.index()] = func.fact(lhs);
                                    if lhs.index() < demanded.len() && func.inst(lhs).uses == 1 {
                                        demanded[lhs.index()] = Some(cur_dem);
                                    }
                                    simplified += 1;
                                    continue;
                                }
                                if lhs.index() < demanded.len() && func.inst(lhs).uses == 1 {
                                    demanded[lhs.index()] = Some(cur_dem & m);
                                }
                            } else if let Some(m) = const_u64(func, lhs) {
                                if (m & cur_dem) == cur_dem {
                                    func.insts_mut()[v.index()] = InstRec::new(
                                        Opcode::Copy,
                                        AliasDomain::NONE,
                                        0,
                                        rhs.0,
                                        0,
                                    );
                                    func.facts_mut()[v.index()] = func.fact(rhs);
                                    if rhs.index() < demanded.len() && func.inst(rhs).uses == 1 {
                                        demanded[rhs.index()] = Some(cur_dem);
                                    }
                                    simplified += 1;
                                    continue;
                                }
                                if rhs.index() < demanded.len() && func.inst(rhs).uses == 1 {
                                    demanded[rhs.index()] = Some(cur_dem & m);
                                }
                            } else if cur_dem != full {
                                if lhs.index() < demanded.len() && func.inst(lhs).uses == 1 {
                                    demanded[lhs.index()] = Some(cur_dem);
                                }
                                if rhs.index() < demanded.len() && func.inst(rhs).uses == 1 {
                                    demanded[rhs.index()] = Some(cur_dem);
                                }
                            }
                        }
                        BinaryOp::BitOr | BinaryOp::BitOrDisjoint | BinaryOp::BitXor => {
                            if cur_dem != full {
                                if (possible_one_bits(func, rhs) & cur_dem) == 0 {
                                    func.insts_mut()[v.index()] = InstRec::new(
                                        Opcode::Copy,
                                        AliasDomain::NONE,
                                        0,
                                        lhs.0,
                                        0,
                                    );
                                    func.facts_mut()[v.index()] = func.fact(lhs);
                                    if lhs.index() < demanded.len() && func.inst(lhs).uses == 1 {
                                        demanded[lhs.index()] = Some(cur_dem);
                                    }
                                    simplified += 1;
                                    continue;
                                }
                                if (possible_one_bits(func, lhs) & cur_dem) == 0 {
                                    func.insts_mut()[v.index()] = InstRec::new(
                                        Opcode::Copy,
                                        AliasDomain::NONE,
                                        0,
                                        rhs.0,
                                        0,
                                    );
                                    func.facts_mut()[v.index()] = func.fact(rhs);
                                    if rhs.index() < demanded.len() && func.inst(rhs).uses == 1 {
                                        demanded[rhs.index()] = Some(cur_dem);
                                    }
                                    simplified += 1;
                                    continue;
                                }
                                if lhs.index() < demanded.len() && func.inst(lhs).uses == 1 {
                                    demanded[lhs.index()] = Some(cur_dem);
                                }
                                if rhs.index() < demanded.len() && func.inst(rhs).uses == 1 {
                                    demanded[rhs.index()] = Some(cur_dem);
                                }
                            }
                        }
                        BinaryOp::Add | BinaryOp::Sub => {
                            if cur_dem != full && cur_dem != 0 {
                                // Carries propagate strictly upward: bits `0..=msb(cur_dem)` are needed.
                                let low_mask = u64::MAX >> cur_dem.leading_zeros();
                                if (possible_one_bits(func, rhs) & low_mask) == 0 {
                                    func.insts_mut()[v.index()] = InstRec::new(
                                        Opcode::Copy,
                                        AliasDomain::NONE,
                                        0,
                                        lhs.0,
                                        0,
                                    );
                                    func.facts_mut()[v.index()] = func.fact(lhs);
                                    if lhs.index() < demanded.len() && func.inst(lhs).uses == 1 {
                                        demanded[lhs.index()] = Some(low_mask);
                                    }
                                    simplified += 1;
                                    continue;
                                }
                                if op == BinaryOp::Add
                                    && (possible_one_bits(func, lhs) & low_mask) == 0
                                {
                                    func.insts_mut()[v.index()] = InstRec::new(
                                        Opcode::Copy,
                                        AliasDomain::NONE,
                                        0,
                                        rhs.0,
                                        0,
                                    );
                                    func.facts_mut()[v.index()] = func.fact(rhs);
                                    if rhs.index() < demanded.len() && func.inst(rhs).uses == 1 {
                                        demanded[rhs.index()] = Some(low_mask);
                                    }
                                    simplified += 1;
                                    continue;
                                }
                                if lhs.index() < demanded.len() && func.inst(lhs).uses == 1 {
                                    demanded[lhs.index()] = Some(low_mask);
                                }
                                if rhs.index() < demanded.len() && func.inst(rhs).uses == 1 {
                                    demanded[rhs.index()] = Some(low_mask);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Opcode::Copy => {
                    if let Some(d) = demanded[v.index()] {
                        let src_v = ValueId(rec.a);
                        if src_v.index() < demanded.len() && func.inst(src_v).uses == 1 {
                            demanded[src_v.index()] = Some(d);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if simplified > 0 {
        func.recompute_uses();
    }
    simplified
}
