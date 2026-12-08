//! Rust-Specific `memcpyopt` Suite (inspired by `forge-opt/src/memcpyopt.rs`).
//!
//! Performs two O(N) sound transformations gated by `FuncFlags::HAS_COPY_BYTES`:
//! 1. **Copy Forwarding (Copy-Chain Bypass)**:
//!    `CopyBytes(mid, src, N)` followed by `CopyBytes(dst, mid, N)` with no intervening
//!    clobber of `mid` or `src` rewrites the second copy to `CopyBytes(dst, src, N)` and
//!    deletes dead `mid` copies when `mid` is an unescaped local slot with no other reads.
//! 2. **Unified Build-in-Place + Slot Merging + Narrow Copies**:
//!    When an unescaped local `StackSlot` `tmp` is written solely by constant-offset `Store`s
//!    in the same block prior to `CopyBytes(dst, tmp, N)` (and never written elsewhere or
//!    dynamically indexed), replaces `CopyBytes(dst, tmp, N)` directly with scalar
//!    `Store(dst + off, val)` of ONLY the written bytes!
//!    - Eliminates dead padding / uninitialized enum payload copies (e.g. `Option<[u8; 512]>::None`).
//!    - Sinks aggregate construction straight into `sret` / target slots (build-in-place).
//!    - Merges nested wrapper slots (`dst = FieldAddr(outer_slot, base_off)`).

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{BinaryOp, CastKind, IntegerWidth, SizeAlign, TypeOracle, TypeShape};

use crate::alias::{AliasDomain, write_may_clobber_read};
use crate::ir::{
    BlockId, ConstData, FuncFlags, Function, InstRec, Opcode, SlotId, Terminator, ValueFact,
    ValueId, decode_binop, decode_cast, encode_binop, encode_cast,
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemcpyOptStats {
    pub copies_forwarded: u32,
    pub narrow_or_inplace_copies: u32,
    pub dead_slot_writes_removed: u32,
}

/// Run the `memcpyopt` suite on `func`.
pub fn run_memcpyopt(func: &mut Function) -> MemcpyOptStats {
    let mut stats = MemcpyOptStats::default();
    let flags = func.compute_flags();

    run_splat_store_coalesce(func, &mut stats);
    stats.narrow_or_inplace_copies += run_store_merge(func);

    if flags.has(FuncFlags::HAS_COPY_BYTES) {
        run_copy_forwarding(func, &mut stats);
        run_dead_slot_write_dse(func, &mut stats);
        run_sret_nrvo(func, &mut stats);
        run_simd_wide_build_in_place(func, &mut stats);
        run_narrow_and_inplace_copies(func, &mut stats);
        run_dead_slot_write_dse(func, &mut stats);
    } else if !func.slots.is_empty() {
        run_dead_slot_write_dse(func, &mut stats);
    }

    if stats.copies_forwarded > 0
        || stats.narrow_or_inplace_copies > 0
        || stats.dead_slot_writes_removed > 0
    {
        func.recompute_uses();
    }
    stats
}

/// Canonical base pointer for contiguous store/copy-pair merging: either a direct
/// pointer (`Direct(base)`) or a dynamically indexed base (`Indexed(base, idx, stride)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum PtrBase {
    Direct(ValueId),
    Indexed(ValueId, ValueId, u32),
}

impl PtrBase {
    #[inline]
    fn root_val(self) -> ValueId {
        match self {
            PtrBase::Direct(v) | PtrBase::Indexed(v, _, _) => v,
        }
    }
}

/// Trace a pointer value back to `(PtrBase, constant_byte_offset)` through `Copy`,
/// `PtrToPtr`/`Transmute`, `FieldAddr`, and `IndexAddr` (including proven non-wrapping
/// `idx + Const(k)` and `(x << s) | k` with `k < (1 << s)`).
fn trace_indexed_offset(func: &Function, mut v: ValueId) -> Option<(PtrBase, i64)> {
    let mut off = 0i64;
    for _ in 0..8 {
        if !v.is_valid() || v.index() >= func.insts.len() {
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
                off = off.checked_add(i64::from(rec.aux))?;
                v = ValueId(rec.a);
            }
            Opcode::IndexAddr => {
                let stride = i64::from(rec.aux);
                let idx_v = ValueId(rec.b);
                if let ValueFact::Const(k) = func.fact(idx_v) {
                    let delta = i64::try_from(k).ok()?.checked_mul(stride)?;
                    off = off.checked_add(delta)?;
                    v = ValueId(rec.a);
                    continue;
                }
                let irec = func.inst(idx_v);
                if irec.op == Opcode::Const
                    && let ConstData::Scalar(c) = func.consts[irec.aux as usize]
                {
                    let delta = i64::try_from(c).ok()?.checked_mul(stride)?;
                    off = off.checked_add(delta)?;
                    v = ValueId(rec.a);
                    continue;
                }
                // Peel `idx_base + Const(k)` or `(x << s) | Const(k)` when proven non-wrapping!
                let mut dyn_idx = idx_v;
                if irec.op == Opcode::BinOp {
                    let bop = decode_binop(irec.aux);
                    let lhs = ValueId(irec.a);
                    let rhs = ValueId(irec.b);
                    let rhs_c = match func.fact(rhs) {
                        ValueFact::Const(c) => Some(c),
                        _ => {
                            let rrec = func.inst(rhs);
                            if rrec.op == Opcode::Const
                                && let ConstData::Scalar(c) = func.consts[rrec.aux as usize]
                            {
                                Some(c as u64)
                            } else {
                                None
                            }
                        }
                    };
                    if let Some(k) = rhs_c
                        && k <= 64
                    {
                        let non_wrapping = match bop {
                            BinaryOp::AddUnchecked => true,
                            BinaryOp::Add => {
                                matches!(func.fact(idx_v), ValueFact::UnsignedRange { min, .. } if min >= k)
                                    || matches!(func.fact(lhs), ValueFact::UnsignedRange { max, .. } if max.checked_add(k).is_some())
                            }
                            BinaryOp::BitOr => {
                                let lrec = func.inst(lhs);
                                lrec.op == Opcode::BinOp
                                    && matches!(
                                        decode_binop(lrec.aux),
                                        BinaryOp::Shl | BinaryOp::ShlUnchecked
                                    )
                                    && matches!(
                                        func.fact(ValueId(lrec.b)),
                                        ValueFact::Const(s) if s >= 1 && s < 64 && k < (1u64 << s)
                                    )
                            }
                            _ => false,
                        };
                        if non_wrapping {
                            let delta = (k as i64).checked_mul(stride)?;
                            off = off.checked_add(delta)?;
                            dyn_idx = lhs;
                        }
                    }
                }
                let (base_root, base_off) = trace_base_offset(func, ValueId(rec.a));
                let total_off = off.checked_add(i64::try_from(base_off).ok()?)?;
                return Some((PtrBase::Indexed(base_root, dyn_idx, rec.aux), total_off));
            }
            _ => break,
        }
    }
    Some((PtrBase::Direct(v), off))
}

/// Returns true if `root` is a read-only non-TLS `.rodata` global symbol (either in
/// `func.data_objects` with `!writable && !thread_local`, or an immutable `&T` static
/// tagged `AliasDomain::READONLY_CONST` such as crate-level lookup tables).
fn is_readonly_rodata_ptr(func: &Function, root: ValueId) -> bool {
    if !root.is_valid() || root.index() >= func.insts.len() {
        return false;
    }
    let rec = func.inst(root);
    let sym_id = match rec.op {
        Opcode::SymbolAddr => Some(rec.aux as usize),
        Opcode::Const => match func.consts.get(rec.aux as usize) {
            Some(ConstData::SymbolAddress { symbol, .. }) => Some(symbol.0 as usize),
            _ => None,
        },
        _ => None,
    };
    let Some(sid) = sym_id else {
        return false;
    };
    if rec.alias == AliasDomain::READONLY_CONST
        && matches!(
            func.types.shape(func.ty(root)),
            TypeShape::Reference {
                mutability: kfrc_body::Mutability::Not,
                ..
            }
        )
    {
        return true;
    }
    let Some(sym) = func.symbols.get(sid) else {
        return false;
    };
    func.data_objects
        .iter()
        .any(|o| !o.writable && !o.thread_local && o.symbol == *sym)
}

/// Trace a pointer value back to `(root_base_ptr, constant_byte_offset)` through
/// `Copy` / `PtrToPtr` / `FieldAddr`.
fn trace_base_offset(func: &Function, mut v: ValueId) -> (ValueId, u64) {
    let mut off = 0u64;
    for _ in 0..8 {
        if !v.is_valid() || v.index() >= func.insts.len() {
            break;
        }
        let rec = func.inst(v);
        match rec.op {
            Opcode::Copy => v = ValueId(rec.a),
            Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => v = ValueId(rec.a),
            Opcode::FieldAddr => {
                if let Some(next_off) = off.checked_add(u64::from(rec.aux)) {
                    off = next_off;
                    v = ValueId(rec.a);
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    (v, off)
}

/// Pass 0: Coalesce runs of 8/16/32 contiguous 1-byte stores of the same scalar value
/// into 64-bit broadcast-multiply stores (`(v & 0xff) * 0x0101_0101_0101_0101`).
/// Directly eliminates `_mm_set1_epi8` / `_mm256_set1_epi8` byte-store STLF storms
/// exposed after `_mm_set_epi8` inlining!
fn run_splat_store_coalesce(func: &mut Function, stats: &mut MemcpyOptStats) {
    struct ByteStore {
        inst_pos: usize,
        inst_v: ValueId,
        off: u64,
        alias: AliasDomain,
    }

    let mut u64_ty_cache = None;
    let get_u64_ty = |f: &mut Function, cache: &mut Option<kfrc_body::TyId>| {
        *cache.get_or_insert_with(|| {
            f.types.intern(
                TypeShape::Int {
                    width: IntegerWidth::W64,
                    signed: false,
                },
                Some(SizeAlign { size: 8, align: 8 }),
            )
        })
    };

    for bi in 0..func.blocks.len() {
        let store_count = func.blocks[bi]
            .insts
            .iter()
            .filter(|&&v| {
                let rec = func.inst(v);
                !rec.is_dead() && rec.op == Opcode::Store
            })
            .count();
        if store_count < 8 {
            continue;
        }

        let old_insts = func.blocks[bi].insts.clone();
        // Track pending runs of 1-byte stores `(base_ptr, val) -> Vec<ByteStore>` with NO
        // intervening memory/side-effecting instructions or stores to any other base/value.
        let mut active_base: Option<(ValueId, ValueId)> = None;
        let mut run: Vec<ByteStore> = Vec::new();
        // Planned replacements: `(insert_at_pos, base_ptr, val, alias, offsets: Vec<u32>, dead_stores: Vec<ValueId>)`.
        let mut plans: Vec<(usize, ValueId, ValueId, AliasDomain, Vec<u32>, Vec<ValueId>)> =
            Vec::new();

        let flush_run = |active_base: &mut Option<(ValueId, ValueId)>,
                         run: &mut Vec<ByteStore>,
                         plans: &mut Vec<(
            usize,
            ValueId,
            ValueId,
            AliasDomain,
            Vec<u32>,
            Vec<ValueId>,
        )>| {
            if let Some((base_ptr, val)) = *active_base
                && run.len() >= 8
            {
                // Deduplicate offsets (keep latest store if overwritten at same byte offset).
                let mut by_off: HashMap<u64, (usize, ValueId, AliasDomain)> = HashMap::default();
                for bs in run.iter() {
                    by_off.insert(bs.off, (bs.inst_pos, bs.inst_v, bs.alias));
                }
                let mut offs: Vec<u64> = by_off.keys().copied().collect();
                offs.sort_unstable();
                let mut chunks: Vec<u32> = Vec::new();
                let mut dead_stores: Vec<ValueId> = Vec::new();
                let mut last_pos = 0usize;
                let mut alias = AliasDomain::SHARED_UNKNOWN;
                let mut idx = 0usize;
                while idx + 8 <= offs.len() {
                    let start = offs[idx];
                    if offs[idx + 7] == start + 7 && start <= u64::from(u32::MAX) {
                        chunks.push(start as u32);
                        for k in 0..8 {
                            let (p, sv, a) = by_off[&(start + k as u64)];
                            last_pos = last_pos.max(p);
                            alias = a;
                            dead_stores.push(sv);
                        }
                        idx += 8;
                    } else {
                        idx += 1;
                    }
                }
                if !chunks.is_empty() {
                    // Also kill any superseded earlier stores to the exact same coalesced offsets.
                    let covered: HashSet<u64> = chunks
                        .iter()
                        .flat_map(|&s| (u64::from(s))..(u64::from(s) + 8))
                        .collect();
                    dead_stores.clear();
                    for bs in run.iter() {
                        if covered.contains(&bs.off) {
                            dead_stores.push(bs.inst_v);
                        }
                    }
                    plans.push((last_pos, base_ptr, val, alias, chunks, dead_stores));
                }
            }
            *active_base = None;
            run.clear();
        };

        for (pos, &v) in old_insts.iter().enumerate() {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Store => {
                    let val = ValueId(rec.b);
                    let bytes = crate::summary::mem_access_bytes(func, func.ty(val));
                    let (base_ptr, base_off) = trace_base_offset(func, ValueId(rec.a));
                    if bytes == 1
                        && let Some(full_off) = base_off.checked_add(u64::from(rec.aux))
                    {
                        if active_base == Some((base_ptr, val)) {
                            run.push(ByteStore {
                                inst_pos: pos,
                                inst_v: v,
                                off: full_off,
                                alias: rec.alias,
                            });
                        } else {
                            flush_run(&mut active_base, &mut run, &mut plans);
                            active_base = Some((base_ptr, val));
                            run.push(ByteStore {
                                inst_pos: pos,
                                inst_v: v,
                                off: full_off,
                                alias: rec.alias,
                            });
                        }
                    } else {
                        flush_run(&mut active_base, &mut run, &mut plans);
                    }
                }
                Opcode::Const
                | Opcode::SlotAddr
                | Opcode::FieldAddr
                | Opcode::Copy
                | Opcode::Cast
                | Opcode::BinOp
                | Opcode::UnaryOp
                | Opcode::SymbolAddr
                | Opcode::Assume => {}
                _ => {
                    flush_run(&mut active_base, &mut run, &mut plans);
                }
            }
        }
        flush_run(&mut active_base, &mut run, &mut plans);

        if plans.is_empty() {
            continue;
        }

        let u64_ty = get_u64_ty(func, &mut u64_ty_cache);
        let mut insert_at: HashMap<usize, Vec<ValueId>> = HashMap::default();
        for (last_pos, base_ptr, val, alias, chunks, dead_stores) in plans {
            for dv in dead_stores {
                func.insts[dv.index()].mark_dead();
                stats.dead_slot_writes_removed += 1;
            }
            let widened = func.alloc_inst(
                InstRec::new(
                    Opcode::Cast,
                    AliasDomain::NONE,
                    encode_cast(CastKind::IntToInt),
                    val.0,
                    0,
                ),
                u64_ty,
                ValueFact::Unknown,
            );
            let mcid = func.add_const(ConstData::Scalar(0xff));
            let mask_c = func.alloc_inst(
                InstRec::new(Opcode::Const, AliasDomain::NONE, mcid.0, 0, 0),
                u64_ty,
                ValueFact::Const(0xff),
            );
            let masked = func.alloc_inst(
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::BitAnd),
                    widened.0,
                    mask_c.0,
                ),
                u64_ty,
                ValueFact::Unknown,
            );
            let mult_cid = func.add_const(ConstData::Scalar(0x0101_0101_0101_0101));
            let mult_c = func.alloc_inst(
                InstRec::new(Opcode::Const, AliasDomain::NONE, mult_cid.0, 0, 0),
                u64_ty,
                ValueFact::Const(0x0101_0101_0101_0101),
            );
            let word = func.alloc_inst(
                InstRec::new(
                    Opcode::BinOp,
                    AliasDomain::NONE,
                    encode_binop(BinaryOp::Mul),
                    masked.0,
                    mult_c.0,
                ),
                u64_ty,
                ValueFact::Unknown,
            );
            let entry = insert_at.entry(last_pos).or_default();
            entry.extend([widened, mask_c, masked, mult_c, word]);
            for off in chunks {
                let st = func.alloc_inst(
                    InstRec::new(Opcode::Store, alias, off, base_ptr.0, word.0),
                    u64_ty,
                    ValueFact::Unknown,
                );
                entry.push(st);
                stats.narrow_or_inplace_copies += 1;
            }
        }

        let mut new_insts = Vec::with_capacity(old_insts.len() + 16);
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

/// Wave E4.2: Adjacent Narrow Store-Merging & Contiguous Copy-Pair Merging.
///
/// 1. **Constant Store-Merging**: merges contiguous non-overlapping 1/2/4-byte stores of
///    compile-time scalar constants to the same base pointer into single 2/4/8-byte stores
///    (`movw`/`movl`/`movq` immediate).
/// 2. **Contiguous Copy-Pair Merging**: merges contiguous non-overlapping 1/2/4-byte
///    `Load(src + off) -> Store(dst + off)` pairs (including both `L0,S0,L1,S1` and
///    `L0,L1,S0,S1` schedules) when `!write_may_clobber_read(dst_alias, src_alias, escape)`
///    into single 2/4/8-byte `Load` + `Store` pairs.
pub fn run_store_merge(func: &mut Function) -> u32 {
    let mut merged_total = 0u32;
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
        let mut store_count = 0usize;
        let mut load_count = 0usize;
        for &v in &func.blocks[bi].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            if rec.op == Opcode::Store {
                store_count += 1;
            } else if rec.op == Opcode::Load {
                load_count += 1;
            }
        }
        if store_count < 2 {
            continue;
        }

        // --- Pass A: Adjacent Constant Store-Merging ---
        {
            struct ConstStore {
                pos: usize,
                inst_v: ValueId,
                off: u64,
                bytes: u8,
                val: u64,
            }
            struct ConstMergePlan {
                last_pos: usize,
                base_ptr: ValueId,
                alias: AliasDomain,
                off: u32,
                bytes: u8,
                packed: u64,
                dead: Vec<ValueId>,
            }
            let old_insts = func.blocks[bi].insts.clone();
            let mut active: Option<(ValueId, AliasDomain)> = None;
            let mut run: Vec<ConstStore> = Vec::new();
            let mut plans: Vec<ConstMergePlan> = Vec::new();

            let flush_const = |active: &mut Option<(ValueId, AliasDomain)>,
                               run: &mut Vec<ConstStore>,
                               plans: &mut Vec<ConstMergePlan>| {
                if let Some((base_ptr, alias)) = *active
                    && run.len() >= 2
                {
                    run.sort_by_key(|s| (s.off, s.pos));
                    // Verify pairwise non-overlapping offsets; deduplicate/skip any overlapping pair.
                    let mut clean: Vec<&ConstStore> = Vec::with_capacity(run.len());
                    for s in run.iter() {
                        if let Some(prev) = clean.last()
                            && s.off < prev.off + u64::from(prev.bytes)
                        {
                            // Overlapping constant store: bail out cleanly for this run.
                            clean.clear();
                            break;
                        }
                        clean.push(s);
                    }
                    let mut i = 0usize;
                    while i < clean.len() {
                        let start = clean[i].off;
                        let mut best: Option<(usize, u8)> = None;
                        let mut end = start;
                        let mut j = i;
                        while j < clean.len() && clean[j].off == end && end - start < 8 {
                            end += u64::from(clean[j].bytes);
                            j += 1;
                            let span = end - start;
                            if j - i >= 2
                                && matches!(span, 2 | 4 | 8)
                                && start <= u64::from(u32::MAX)
                            {
                                best = Some((j, span as u8));
                            }
                        }
                        if let Some((end_idx, span)) = best {
                            let mut packed = 0u64;
                            let mut last_pos = 0usize;
                            let mut dead = Vec::with_capacity(end_idx - i);
                            for cs in &clean[i..end_idx] {
                                let shift = (cs.off - start) * 8;
                                let mask = if cs.bytes >= 8 {
                                    u64::MAX
                                } else {
                                    (1u64 << (cs.bytes * 8)) - 1
                                };
                                packed |= (cs.val & mask) << shift;
                                last_pos = last_pos.max(cs.pos);
                                dead.push(cs.inst_v);
                            }
                            plans.push(ConstMergePlan {
                                last_pos,
                                base_ptr,
                                alias,
                                off: start as u32,
                                bytes: span,
                                packed,
                                dead,
                            });
                            i = end_idx;
                        } else {
                            i += 1;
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
                        let val_id = ValueId(rec.b);
                        let val_ty = func.ty(val_id);
                        let bytes = crate::summary::mem_access_bytes(func, val_ty);
                        let is_int_or_bool = matches!(
                            func.types.shape(val_ty),
                            TypeShape::Int { .. } | TypeShape::Bool
                        );
                        let const_val = if is_int_or_bool && matches!(bytes, 1 | 2 | 4) {
                            match func.fact(val_id) {
                                ValueFact::Const(c) => Some(c),
                                _ => {
                                    let vrec = func.inst(val_id);
                                    if vrec.op == Opcode::Const
                                        && let ConstData::Scalar(c) = func.consts[vrec.aux as usize]
                                    {
                                        Some(c as u64)
                                    } else {
                                        None
                                    }
                                }
                            }
                        } else {
                            None
                        };
                        if let Some(cval) = const_val {
                            let (base_ptr, base_off) = trace_base_offset(func, ValueId(rec.a));
                            if let Some(total_off) = base_off.checked_add(u64::from(rec.aux)) {
                                if active != Some((base_ptr, rec.alias)) {
                                    flush_const(&mut active, &mut run, &mut plans);
                                    active = Some((base_ptr, rec.alias));
                                }
                                run.push(ConstStore {
                                    pos,
                                    inst_v: v,
                                    off: total_off,
                                    bytes: bytes as u8,
                                    val: cval,
                                });
                                continue;
                            }
                        }
                        flush_const(&mut active, &mut run, &mut plans);
                    }
                    Opcode::Const
                    | Opcode::Copy
                    | Opcode::SymbolAddr
                    | Opcode::SlotAddr
                    | Opcode::FieldAddr
                    | Opcode::IndexAddr
                    | Opcode::Cast
                    | Opcode::BinOp
                    | Opcode::UnaryOp
                    | Opcode::Select => {}
                    _ => {
                        flush_const(&mut active, &mut run, &mut plans);
                    }
                }
            }
            flush_const(&mut active, &mut run, &mut plans);

            if !plans.is_empty() {
                let unit_ty = get_unit_ty(func, &mut ty_cache);
                let mut insert_at: HashMap<usize, Vec<ValueId>> = HashMap::default();
                for p in plans {
                    for dv in p.dead {
                        func.insts[dv.index()].mark_dead();
                    }
                    let int_ty = get_int_ty(func, &mut ty_cache, p.bytes);
                    let cid = func.add_const(ConstData::Scalar(u128::from(p.packed)));
                    let cv = func.alloc_inst(
                        InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                        int_ty,
                        ValueFact::Const(p.packed),
                    );
                    let st = func.alloc_inst(
                        InstRec::new(Opcode::Store, p.alias, p.off, p.base_ptr.0, cv.0),
                        unit_ty,
                        ValueFact::Unknown,
                    );
                    insert_at.entry(p.last_pos).or_default().extend([cv, st]);
                    merged_total += 1;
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

        // --- Pass B: Adjacent Contiguous Copy-Pair Merging (`Load + Store` -> wider `Load + Store`) ---
        if load_count < 2 {
            continue;
        }
        {
            struct CopyPair {
                load_v: ValueId,
                store_v: ValueId,
                store_pos: usize,
                src_ptr_v: ValueId,
                src_aux: u32,
                dst_ptr_v: ValueId,
                dst_aux: u32,
                src_off: i64,
                dst_off: i64,
                bytes: u8,
            }
            struct CopyMergePlan {
                last_pos: usize,
                src_ptr_v: ValueId,
                dst_ptr_v: ValueId,
                src_alias: AliasDomain,
                dst_alias: AliasDomain,
                src_aux: u32,
                dst_aux: u32,
                bytes: u8,
                dead: Vec<ValueId>,
            }
            let block_escape = func.blocks[bi].escape_out;
            let old_insts = func.blocks[bi].insts.clone();
            let mut pending_loads: HashMap<ValueId, (PtrBase, i64, ValueId, u32, u8, AliasDomain)> =
                HashMap::default();
            let mut active_key: Option<(PtrBase, PtrBase, AliasDomain, AliasDomain, i64)> = None;
            let mut run: Vec<CopyPair> = Vec::new();
            let mut plans: Vec<CopyMergePlan> = Vec::new();

            let flush_copy = |active_key: &mut Option<(PtrBase, PtrBase, AliasDomain, AliasDomain, i64)>,
                              run: &mut Vec<CopyPair>,
                              plans: &mut Vec<CopyMergePlan>| {
                if let Some((_src_base, _dst_base, src_alias, dst_alias, _delta)) = *active_key
                    && run.len() >= 2
                {
                    run.sort_by_key(|p| (p.dst_off, p.store_pos));
                    let mut clean: Vec<&CopyPair> = Vec::with_capacity(run.len());
                    for p in run.iter() {
                        if let Some(prev) = clean.last()
                            && p.dst_off < prev.dst_off + i64::from(prev.bytes)
                        {
                            clean.clear();
                            break;
                        }
                        clean.push(p);
                    }
                    let mut i = 0usize;
                    while i < clean.len() {
                        let d_start = clean[i].dst_off;
                        let s_start = clean[i].src_off;
                        let mut best: Option<(usize, u8)> = None;
                        let mut d_end = d_start;
                        let mut s_end = s_start;
                        let mut j = i;
                        while j < clean.len()
                            && clean[j].dst_off == d_end
                            && clean[j].src_off == s_end
                            && d_end - d_start < 8
                        {
                            d_end += i64::from(clean[j].bytes);
                            s_end += i64::from(clean[j].bytes);
                            j += 1;
                            let span = d_end - d_start;
                            if j - i >= 2 && matches!(span, 2 | 4 | 8) {
                                best = Some((j, span as u8));
                            }
                        }
                        if let Some((end_idx, span)) = best {
                            let mut last_pos = 0usize;
                            let mut dead = Vec::with_capacity((end_idx - i) * 2);
                            for cp in &clean[i..end_idx] {
                                last_pos = last_pos.max(cp.store_pos);
                                dead.push(cp.load_v);
                                dead.push(cp.store_v);
                            }
                            plans.push(CopyMergePlan {
                                last_pos,
                                src_ptr_v: clean[i].src_ptr_v,
                                dst_ptr_v: clean[i].dst_ptr_v,
                                src_alias,
                                dst_alias,
                                src_aux: clean[i].src_aux,
                                dst_aux: clean[i].dst_aux,
                                bytes: span,
                                dead,
                            });
                            i = end_idx;
                        } else {
                            i += 1;
                        }
                    }
                }
                *active_key = None;
                run.clear();
            };

            for (pos, &v) in old_insts.iter().enumerate() {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Load => {
                        let bytes = crate::summary::mem_access_bytes(func, func.ty(v));
                        if rec.uses == 1
                            && matches!(bytes, 1 | 2 | 4)
                            && let Some((src_base, base_off)) =
                                trace_indexed_offset(func, ValueId(rec.a))
                            && let Some(src_off) = base_off.checked_add(i64::from(rec.aux))
                        {
                            let eff_alias = if !rec.alias.is_frozen_or_const()
                                && is_readonly_rodata_ptr(func, src_base.root_val())
                            {
                                AliasDomain::READONLY_CONST
                            } else {
                                rec.alias
                            };
                            pending_loads.insert(
                                v,
                                (
                                    src_base,
                                    src_off,
                                    ValueId(rec.a),
                                    rec.aux,
                                    bytes as u8,
                                    eff_alias,
                                ),
                            );
                        }
                    }
                    Opcode::Store => {
                        let val_id = ValueId(rec.b);
                        let st_bytes = crate::summary::mem_access_bytes(func, func.ty(val_id));
                        if let Some((src_base, src_off, src_ptr_v, src_aux, ld_bytes, src_alias)) =
                            pending_loads.remove(&val_id)
                            && u32::from(ld_bytes) == st_bytes
                            && !write_may_clobber_read(rec.alias, src_alias, block_escape)
                            && let Some((dst_base, base_off)) =
                                trace_indexed_offset(func, ValueId(rec.a))
                            && src_base.root_val() != dst_base.root_val()
                            && let Some(dst_off) = base_off.checked_add(i64::from(rec.aux))
                        {
                            let key = (
                                src_base,
                                dst_base,
                                src_alias,
                                rec.alias,
                                dst_off.wrapping_sub(src_off),
                            );
                            if active_key != Some(key) {
                                flush_copy(&mut active_key, &mut run, &mut plans);
                                active_key = Some(key);
                            }
                            run.push(CopyPair {
                                load_v: val_id,
                                store_v: v,
                                store_pos: pos,
                                src_ptr_v,
                                src_aux,
                                dst_ptr_v: ValueId(rec.a),
                                dst_aux: rec.aux,
                                src_off,
                                dst_off,
                                bytes: ld_bytes,
                            });
                            // Invalidate any pending load that this store could clobber.
                            pending_loads.retain(|_, &mut (_, _, _, _, _, sa)| {
                                !write_may_clobber_read(rec.alias, sa, block_escape)
                            });
                            continue;
                        }
                        flush_copy(&mut active_key, &mut run, &mut plans);
                        pending_loads.clear();
                    }
                    Opcode::Const
                    | Opcode::Copy
                    | Opcode::SymbolAddr
                    | Opcode::SlotAddr
                    | Opcode::FieldAddr
                    | Opcode::IndexAddr
                    | Opcode::Cast
                    | Opcode::BinOp
                    | Opcode::UnaryOp
                    | Opcode::Select
                    | Opcode::Assume
                    | Opcode::Escape => {}
                    _ => {
                        flush_copy(&mut active_key, &mut run, &mut plans);
                        pending_loads.clear();
                    }
                }
            }
            flush_copy(&mut active_key, &mut run, &mut plans);

            if !plans.is_empty() {
                let unit_ty = get_unit_ty(func, &mut ty_cache);
                let mut insert_at: HashMap<usize, Vec<ValueId>> = HashMap::default();
                for p in plans {
                    for dv in p.dead {
                        func.insts[dv.index()].mark_dead();
                    }
                    let int_ty = get_int_ty(func, &mut ty_cache, p.bytes);
                    let ld = func.alloc_inst(
                        InstRec::new(Opcode::Load, p.src_alias, p.src_aux, p.src_ptr_v.0, 0),
                        int_ty,
                        ValueFact::Unknown,
                    );
                    let st = func.alloc_inst(
                        InstRec::new(Opcode::Store, p.dst_alias, p.dst_aux, p.dst_ptr_v.0, ld.0),
                        unit_ty,
                        ValueFact::Unknown,
                    );
                    insert_at.entry(p.last_pos).or_default().extend([ld, st]);
                    merged_total += 1;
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
    }

    if merged_total > 0 {
        func.recompute_uses();
    }
    merged_total
}

/// Trace a pointer value back to `(base_slot, constant_byte_offset)` if it is purely
/// derived from a `SlotAddr` via `Copy` / `PtrToPtr` / `FieldAddr`.
fn trace_slot_offset(func: &Function, mut v: ValueId) -> Option<(SlotId, u64)> {
    let mut off = 0u64;
    for _ in 0..8 {
        if !v.is_valid() || v.index() >= func.insts.len() {
            return None;
        }
        let rec = func.inst(v);
        match rec.op {
            Opcode::Copy => v = ValueId(rec.a),
            Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => v = ValueId(rec.a),
            Opcode::FieldAddr => {
                off = off.checked_add(u64::from(rec.aux))?;
                v = ValueId(rec.a);
            }
            Opcode::SlotAddr => return Some((SlotId(rec.aux), off)),
            _ => return None,
        }
    }
    None
}

fn const_copy_bytes(func: &Function, rec: InstRec) -> Option<u64> {
    if rec.op != Opcode::CopyBytes {
        return None;
    }
    let args = func.extra_slice(rec.a, rec.b);
    if args.len() < 3 {
        return None;
    }
    let cnt_v = ValueId(args[2]);
    let cnt = match func.fact(cnt_v) {
        ValueFact::Const(c) => c,
        _ => {
            let crec = func.inst(cnt_v);
            if crec.op == Opcode::Const
                && let ConstData::Scalar(c) = func.consts[crec.aux as usize]
            {
                c as u64
            } else {
                return None;
            }
        }
    };
    cnt.checked_mul(u64::from(rec.aux))
}

/// Pass 1: Intra-block Copy Forwarding (`CopyBytes(mid, src, N)` -> `CopyBytes(dst, mid, N)`
/// and `SimdWide(..., mid, ...)` rewritten to use `src` directly when neither `mid` nor `src`
/// is clobbered in between). Uses an unlimited per-`StackSlot` `Vec<bool>` escape table so
/// functions with >64 inlined slots (`memchr`, `crc32fast`, `httparse`) never overflow to
/// `LOCAL_OVERFLOW`!
fn run_copy_forwarding(func: &mut Function, stats: &mut MemcpyOptStats) {
    #[derive(Clone, Copy)]
    struct ActiveCopy {
        src_ptr: ValueId,
        src_slot: Option<SlotId>,
        src_dom: AliasDomain,
        total_bytes: u64,
    }

    // Use the conservative function-wide escape state for non-slot `Unique`/`Shared` domains,
    // PLUS an exact unlimited per-slot `slot_escaped: Vec<bool>` for ALL local `StackSlot`s.
    func.analyze_cfg_and_escapes();
    let mut global_esc = crate::alias::EscapeState::EMPTY;
    for b in &func.blocks {
        global_esc = global_esc.merge(b.escape_in).merge(b.escape_out);
    }

    let n_slots = func.slots.len();
    let rpo = func.compute_rpo();
    let mut val_slot: Vec<Option<SlotId>> = vec![None; func.insts.len()];
    let mut slot_escaped: Vec<bool> = func.slots.iter().map(|s| s.is_indirect_ret).collect();
    for &bb in &rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => val_slot[v.index()] = Some(SlotId(rec.aux)),
                Opcode::Copy | Opcode::FieldAddr => {
                    if (rec.a as usize) < val_slot.len() {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {
                    if (rec.a as usize) < val_slot.len() {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                _ => {}
            }
        }
    }
    let mark_esc = |v: ValueId, val_slot: &[Option<SlotId>], esc: &mut [bool]| {
        if v.is_valid()
            && v.index() < val_slot.len()
            && let Some(sid) = val_slot[v.index()]
            && sid.index() < esc.len()
        {
            esc[sid.index()] = true;
        }
    };
    for block in &func.blocks {
        match &block.term {
            Terminator::Return(Some(rv)) => mark_esc(*rv, &val_slot, &mut slot_escaped),
            Terminator::Branch { cond, .. } => mark_esc(*cond, &val_slot, &mut slot_escaped),
            Terminator::Switch { discriminant, .. } => {
                mark_esc(*discriminant, &val_slot, &mut slot_escaped);
            }
            _ => {}
        }
        block.term.for_each_target(|t| {
            for &a in func.edge_arg_slice(t.args) {
                mark_esc(a, &val_slot, &mut slot_escaped);
            }
        });
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr | Opcode::Copy | Opcode::FieldAddr | Opcode::Load => {}
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {}
                Opcode::Store => {
                    mark_esc(ValueId(rec.b), &val_slot, &mut slot_escaped);
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    for &raw in args.iter().skip(2) {
                        mark_esc(ValueId(raw), &val_slot, &mut slot_escaped);
                    }
                }
                Opcode::SimdWide => {}
                _ => {
                    func.for_each_operand(v, |op| mark_esc(op, &val_slot, &mut slot_escaped));
                }
            }
        }
    }

    let eff_dom = |f: &Function, rec_alias: AliasDomain, ptr_v: ValueId| -> (AliasDomain, AliasDomain) {
        let d1 = if rec_alias.is_none() {
            AliasDomain::SHARED_UNKNOWN
        } else {
            rec_alias
        };
        let d2 = if ptr_v.is_valid() && ptr_v.index() < f.insts.len() {
            let pd = f.inst(ptr_v).alias;
            if pd.is_none() {
                AliasDomain::SHARED_UNKNOWN
            } else {
                pd
            }
        } else {
            AliasDomain::SHARED_UNKNOWN
        };
        (d1, d2)
    };

    let write_clobbers_slot = |sid: SlotId,
                               dst_sid: Option<SlotId>,
                               w1: AliasDomain,
                               w2: AliasDomain,
                               f: &Function,
                               slot_escaped: &[bool]|
     -> bool {
        if dst_sid == Some(sid) {
            return true;
        }
        if !slot_escaped[sid.index()] {
            // Unescaped local slot: only a direct write to `sid` itself can clobber it!
            return false;
        }
        let dom = f.slots[sid.index()].alias;
        write_may_clobber_read(w1, dom, global_esc) || write_may_clobber_read(w2, dom, global_esc)
    };

    for bi in 0..func.blocks.len() {
        let insts = func.blocks[bi].insts.clone();
        let mut new_insts: Vec<ValueId> = Vec::with_capacity(insts.len());
        // Map `(mid_slot, mid_off)` -> active copy source.
        let mut active: HashMap<(SlotId, u64), ActiveCopy> = HashMap::default();
        // Track the latest unread full-slot write to each unescaped local slot so an immediately
        // superseding full-slot write (e.g. `MaybeUninit::zeroed()` before `_mm256_loadu_si256`
        // in `memchr`!) kills the dead prior write!
        let mut last_full_write: HashMap<SlotId, ValueId> = HashMap::default();

        // Lookup any active copy into `sid` covering `[op_off, op_off + req_bytes)`.
        let lookup_subslice = |active: &HashMap<(SlotId, u64), ActiveCopy>,
                               sid: SlotId,
                               op_off: u64,
                               req_bytes: u64|
         -> Option<(ActiveCopy, u64)> {
            if let Some(&ac) = active.get(&(sid, op_off))
                && ac.total_bytes >= req_bytes
            {
                return Some((ac, 0));
            }
            for (&(mid_sid, mid_off), &ac) in active {
                if mid_sid == sid
                    && op_off >= mid_off
                    && let Some(delta) = op_off.checked_sub(mid_off)
                    && let Some(end) = delta.checked_add(req_bytes)
                    && end <= ac.total_bytes
                    && u32::try_from(delta).is_ok()
                {
                    return Some((ac, delta));
                }
            }
            None
        };

        for v in insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                new_insts.push(v);
                continue;
            }
            match rec.op {
                Opcode::Load => {
                    if let Some((sid, _)) = trace_slot_offset(func, ValueId(rec.a)) {
                        last_full_write.remove(&sid);
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        let dst_v = ValueId(args[0]);
                        let src_v = ValueId(args[1]);
                        let bytes_opt = const_copy_bytes(func, rec);
                        let src_slot = trace_slot_offset(func, src_v);
                        let dst_slot = trace_slot_offset(func, dst_v);

                        // Can we forward `src_v` (exact or sub-slice!) through an active copy?
                        let mut effective_src = src_v;
                        if let (Some(total), Some((ss_sid, ss_off))) = (bytes_opt, src_slot)
                            && let Some((ac, delta)) = lookup_subslice(&active, ss_sid, ss_off, total)
                            && dst_v != ac.src_ptr
                            && dst_slot.is_none_or(|ds| ac.src_slot != Some(ds.0))
                        {
                            let new_src = if delta == 0 {
                                ac.src_ptr
                            } else {
                                let src_ty = func.ty(src_v);
                                let fa_id = ValueId(func.insts.len() as u32);
                                func.insts.push(InstRec::new(
                                    Opcode::FieldAddr,
                                    ac.src_dom,
                                    delta as u32,
                                    ac.src_ptr.0,
                                    0,
                                ));
                                func.tys.push(src_ty);
                                func.facts.push(ValueFact::Unknown);
                                new_insts.push(fa_id);
                                fa_id
                            };
                            let src_slot_extra_idx = rec.a as usize + 1;
                            func.extra[src_slot_extra_idx] = new_src.0;
                            effective_src = new_src;
                            stats.copies_forwarded += 1;
                        }

                        // Mark effective source slot as read (cancels overwrite DSE on it).
                        let eff_src_slot = trace_slot_offset(func, effective_src).map(|(s, _)| s);
                        if let Some(ss) = eff_src_slot {
                            last_full_write.remove(&ss);
                        }
                        // If writing the entire unescaped destination slot without reading it,
                        // kill any prior unread full write to the same slot!
                        if let (Some(total), Some((dsid, 0))) = (bytes_opt, dst_slot)
                            && dsid.index() < n_slots
                            && !slot_escaped[dsid.index()]
                            && total >= u64::from(func.slots[dsid.index()].size)
                            && eff_src_slot != Some(dsid)
                        {
                            if let Some(prev_w) = last_full_write.insert(dsid, v) {
                                func.insts[prev_w.index()].mark_dead();
                                stats.dead_slot_writes_removed += 1;
                            }
                        } else if let Some((dsid, _)) = dst_slot {
                            last_full_write.remove(&dsid);
                        }

                        // Invalidate active entries whose `mid` or `src` may be clobbered by `dst_v`.
                        let (w1, w2) = eff_dom(func, rec.alias, dst_v);
                        let dst_sid = dst_slot.map(|(s, _)| s);
                        let dst_is_unescaped_local = dst_sid
                            .is_some_and(|ds| ds.index() < n_slots && !slot_escaped[ds.index()]);
                        active.retain(|&(mid_slot, _), ac| {
                            if dst_v == ac.src_ptr
                                || write_clobbers_slot(mid_slot, dst_sid, w1, w2, func, &slot_escaped)
                            {
                                return false;
                            }
                            if let Some(src_sid) = ac.src_slot {
                                !write_clobbers_slot(src_sid, dst_sid, w1, w2, func, &slot_escaped)
                            } else if dst_is_unescaped_local {
                                // Writing an unescaped local stack slot cannot clobber any non-slot pointer!
                                true
                            } else {
                                !write_may_clobber_read(w1, ac.src_dom, global_esc)
                                    && !write_may_clobber_read(w2, ac.src_dom, global_esc)
                            }
                        });

                        // Record this copy if `dst` is an unescaped local slot with known byte size.
                        if let (Some(total), Some(ds)) = (bytes_opt, dst_slot)
                            && total > 0
                            && ds.0.index() < n_slots
                            && !slot_escaped[ds.0.index()]
                        {
                            let eff_src_slot = trace_slot_offset(func, effective_src).map(|(s, _)| s);
                            let src_dom = if let Some(sid) = eff_src_slot {
                                func.slots[sid.index()].alias
                            } else {
                                let sd = func.inst(effective_src).alias;
                                if sd.is_none() {
                                    AliasDomain::SHARED_UNKNOWN
                                } else {
                                    sd
                                }
                            };
                            active.insert(
                                ds,
                                ActiveCopy {
                                    src_ptr: effective_src,
                                    src_slot: eff_src_slot,
                                    src_dom,
                                    total_bytes: total,
                                },
                            );
                        }
                    } else {
                        active.clear();
                    }
                }
                Opcode::Store => {
                    let dst_v = ValueId(rec.a);
                    let (w1, w2) = eff_dom(func, rec.alias, dst_v);
                    let dst_sid = trace_slot_offset(func, dst_v).map(|(s, _)| s);
                    let dst_is_unescaped_local = dst_sid
                        .is_some_and(|ds| ds.index() < n_slots && !slot_escaped[ds.index()]);
                    if let Some(ds) = dst_sid {
                        last_full_write.remove(&ds);
                    }
                    active.retain(|&(mid_slot, _), ac| {
                        if dst_v == ac.src_ptr
                            || write_clobbers_slot(mid_slot, dst_sid, w1, w2, func, &slot_escaped)
                        {
                            return false;
                        }
                        if let Some(src_sid) = ac.src_slot {
                            !write_clobbers_slot(src_sid, dst_sid, w1, w2, func, &slot_escaped)
                        } else if dst_is_unescaped_local {
                            true
                        } else {
                            !write_may_clobber_read(w1, ac.src_dom, global_esc)
                                && !write_may_clobber_read(w2, ac.src_dom, global_esc)
                        }
                    });
                }
                Opcode::SimdWide => {
                    let (is_512, sop) = crate::ir::decode_simd_wide(rec.aux);
                    let expected_bytes = if is_512 { 64u64 } else { 32u64 };
                    if sop.is_bitmask() {
                        if rec.b >= 1 {
                            let src_v = ValueId(func.extra[rec.a as usize]);
                            if let Some((ss_sid, ss_off)) = trace_slot_offset(func, src_v)
                                && let Some((ac, delta)) =
                                    lookup_subslice(&active, ss_sid, ss_off, expected_bytes)
                            {
                                let new_src = if delta == 0 {
                                    ac.src_ptr
                                } else {
                                    let src_ty = func.ty(src_v);
                                    let fa_id = ValueId(func.insts.len() as u32);
                                    func.insts.push(InstRec::new(
                                        Opcode::FieldAddr,
                                        ac.src_dom,
                                        delta as u32,
                                        ac.src_ptr.0,
                                        0,
                                    ));
                                    func.tys.push(src_ty);
                                    func.facts.push(ValueFact::Unknown);
                                    new_insts.push(fa_id);
                                    fa_id
                                };
                                func.extra[rec.a as usize] = new_src.0;
                                stats.copies_forwarded += 1;
                            }
                            if let Some((ss, _)) =
                                trace_slot_offset(func, ValueId(func.extra[rec.a as usize]))
                            {
                                last_full_write.remove(&ss);
                            }
                        }
                    } else if rec.b >= 2 {
                        // Forward `lhs` and `rhs` memory inputs (exact or sub-slice, e.g.
                        // `Mask<__m256i>` array copy in `aho_corasick::SlimAVX2`) BEFORE invalidating `dst`!
                        if sop.splat_bits().is_none() && rec.b >= 3 {
                            for arg_idx in 1..=2usize {
                                let op_v = ValueId(func.extra[rec.a as usize + arg_idx]);
                                if let Some((ss_sid, ss_off)) = trace_slot_offset(func, op_v)
                                    && let Some((ac, delta)) =
                                        lookup_subslice(&active, ss_sid, ss_off, expected_bytes)
                                {
                                    let new_src = if delta == 0 {
                                        ac.src_ptr
                                    } else {
                                        let op_ty = func.ty(op_v);
                                        let fa_id = ValueId(func.insts.len() as u32);
                                        func.insts.push(InstRec::new(
                                            Opcode::FieldAddr,
                                            ac.src_dom,
                                            delta as u32,
                                            ac.src_ptr.0,
                                            0,
                                        ));
                                        func.tys.push(op_ty);
                                        func.facts.push(ValueFact::Unknown);
                                        new_insts.push(fa_id);
                                        fa_id
                                    };
                                    func.extra[rec.a as usize + arg_idx] = new_src.0;
                                    stats.copies_forwarded += 1;
                                }
                                if let Some((ss, _)) = trace_slot_offset(
                                    func,
                                    ValueId(func.extra[rec.a as usize + arg_idx]),
                                ) {
                                    last_full_write.remove(&ss);
                                }
                            }
                        }
                        let dst_v = ValueId(func.extra[rec.a as usize]);
                        let dst_slot_off = trace_slot_offset(func, dst_v);
                        if let Some((dsid, 0)) = dst_slot_off
                            && dsid.index() < n_slots
                            && !slot_escaped[dsid.index()]
                            && expected_bytes >= u64::from(func.slots[dsid.index()].size)
                        {
                            if let Some(prev_w) = last_full_write.insert(dsid, v) {
                                func.insts[prev_w.index()].mark_dead();
                                stats.dead_slot_writes_removed += 1;
                            }
                        } else if let Some((dsid, _)) = dst_slot_off {
                            last_full_write.remove(&dsid);
                        }
                        let (w1, w2) = eff_dom(func, rec.alias, dst_v);
                        let dst_sid = trace_slot_offset(func, dst_v).map(|(s, _)| s);
                        let dst_is_unescaped_local = dst_sid
                            .is_some_and(|ds| ds.index() < n_slots && !slot_escaped[ds.index()]);
                        active.retain(|&(mid_slot, _), ac| {
                            if dst_v == ac.src_ptr
                                || write_clobbers_slot(mid_slot, dst_sid, w1, w2, func, &slot_escaped)
                            {
                                return false;
                            }
                            if let Some(src_sid) = ac.src_slot {
                                !write_clobbers_slot(src_sid, dst_sid, w1, w2, func, &slot_escaped)
                            } else if dst_is_unescaped_local {
                                true
                            } else {
                                !write_may_clobber_read(w1, ac.src_dom, global_esc)
                                    && !write_may_clobber_read(w2, ac.src_dom, global_esc)
                            }
                        });
                    }
                }
                Opcode::Call | Opcode::CallIndirect | Opcode::Fence => {
                    active.retain(|&(mid_slot, _), ac| {
                        let mid_clobbered = write_clobbers_slot(
                            mid_slot,
                            None,
                            AliasDomain::SHARED_UNKNOWN,
                            AliasDomain::SHARED_UNKNOWN,
                            func,
                            &slot_escaped,
                        );
                        if mid_clobbered {
                            return false;
                        }
                        if let Some(src_sid) = ac.src_slot {
                            !write_clobbers_slot(
                                src_sid,
                                None,
                                AliasDomain::SHARED_UNKNOWN,
                                AliasDomain::SHARED_UNKNOWN,
                                func,
                                &slot_escaped,
                            )
                        } else {
                            !write_may_clobber_read(
                                AliasDomain::SHARED_UNKNOWN,
                                ac.src_dom,
                                global_esc,
                            )
                        }
                    });
                }
                _ => {}
            }
            new_insts.push(v);
        }
        func.blocks[bi].insts = new_insts;
    }
}

/// Pass 1.25 / Pass 3: Fixpoint Dead-Slot Write Elimination (DSE).
/// Eliminates `CopyBytes(dead_slot, ...)`, `Store(dead_slot, ...)`, and non-bitmask
/// `SimdWide(dead_slot, ...)` when `dead_slot` is an unescaped local `StackSlot` that is
/// NEVER read, passed to a call, returned, edge-passed, or dynamically indexed anywhere
/// in the function. Runs to a fixpoint (up to 6 rounds) so entire dead copy chains collapse!
fn run_dead_slot_write_dse(func: &mut Function, stats: &mut MemcpyOptStats) {
    let n_slots = func.slots.len();
    if n_slots == 0 {
        return;
    }
    let rpo = func.compute_rpo();
    let mut val_slot: Vec<Option<SlotId>> = vec![None; func.insts.len()];
    for &bb in &rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => val_slot[v.index()] = Some(SlotId(rec.aux)),
                Opcode::Copy | Opcode::FieldAddr => {
                    if (rec.a as usize) < val_slot.len() {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {
                    if (rec.a as usize) < val_slot.len() {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                _ => {}
            }
        }
    }

    for _iter in 0..6 {
        let mut slot_used: Vec<bool> = func.slots.iter().map(|s| s.is_indirect_ret).collect();
        let mark = |v: ValueId, val_slot: &[Option<SlotId>], used: &mut [bool]| {
            if v.is_valid()
                && v.index() < val_slot.len()
                && let Some(sid) = val_slot[v.index()]
                && sid.index() < used.len()
            {
                used[sid.index()] = true;
            }
        };

        for block in &func.blocks {
            match &block.term {
                Terminator::Return(Some(rv)) => mark(*rv, &val_slot, &mut slot_used),
                Terminator::Branch { cond, .. } => mark(*cond, &val_slot, &mut slot_used),
                Terminator::Switch { discriminant, .. } => {
                    mark(*discriminant, &val_slot, &mut slot_used);
                }
                _ => {}
            }
            block.term.for_each_target(|t| {
                for &a in func.edge_arg_slice(t.args) {
                    mark(a, &val_slot, &mut slot_used);
                }
            });
            for &v in &block.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::SlotAddr | Opcode::Copy | Opcode::FieldAddr => {}
                    Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {}
                    Opcode::Store => {
                        // Writing to `rec.a` does not read it; storing the address `rec.b` escapes it.
                        mark(ValueId(rec.b), &val_slot, &mut slot_used);
                    }
                    Opcode::CopyBytes => {
                        let args = func.extra_slice(rec.a, rec.b);
                        if args.len() >= 3 {
                            // `args[0]` is dst (write-only); `args[1]` (src) and `args[2]` (cnt) are read.
                            mark(ValueId(args[1]), &val_slot, &mut slot_used);
                            mark(ValueId(args[2]), &val_slot, &mut slot_used);
                        } else {
                            for &raw in args {
                                mark(ValueId(raw), &val_slot, &mut slot_used);
                            }
                        }
                    }
                    Opcode::SimdWide => {
                        let (_, sop) = crate::ir::decode_simd_wide(rec.aux);
                        let args = func.extra_slice(rec.a, rec.b);
                        if !sop.is_bitmask() && args.len() >= 2 {
                            // `args[0]` is dst (write-only); remaining args are read.
                            for &raw in &args[1..] {
                                mark(ValueId(raw), &val_slot, &mut slot_used);
                            }
                        } else {
                            for &raw in args {
                                mark(ValueId(raw), &val_slot, &mut slot_used);
                            }
                        }
                    }
                    _ => {
                        func.for_each_operand(v, |op| mark(op, &val_slot, &mut slot_used));
                    }
                }
            }
        }

        let mut removed_this_round = 0u32;
        for bi in 0..func.blocks.len() {
            for &v in &func.blocks[bi].insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                let dead_dst = match rec.op {
                    Opcode::Store => {
                        let dst = ValueId(rec.a);
                        dst.index() < val_slot.len()
                            && val_slot[dst.index()]
                                .is_some_and(|sid| !slot_used[sid.index()])
                    }
                    Opcode::CopyBytes => {
                        let args = func.extra_slice(rec.a, rec.b);
                        args.len() >= 3
                            && (args[0] as usize) < val_slot.len()
                            && val_slot[args[0] as usize]
                                .is_some_and(|sid| !slot_used[sid.index()])
                    }
                    Opcode::SimdWide => {
                        let (_, sop) = crate::ir::decode_simd_wide(rec.aux);
                        let args = func.extra_slice(rec.a, rec.b);
                        !sop.is_bitmask()
                            && args.len() == 3
                            && (args[0] as usize) < val_slot.len()
                            && val_slot[args[0] as usize]
                                .is_some_and(|sid| !slot_used[sid.index()])
                    }
                    _ => false,
                };
                if dead_dst {
                    func.insts[v.index()].mark_dead();
                    removed_this_round += 1;
                }
            }
        }
        stats.dead_slot_writes_removed += removed_this_round;
        if removed_this_round == 0 {
            break;
        }
    }
}

/// Pass 1.5: Build-in-Place for `Opcode::SimdWide`:
/// If `SimdWide(dst = tmp_slot, lhs, rhs)` is immediately followed (with no intervening
/// memory/side-effecting instructions) by `CopyBytes(final_dst, tmp_slot, 32 | 64)`, and
/// `tmp_slot` is an unescaped local slot with NO other uses anywhere in the function, and
/// `final_dst` is defined before `SimdWide`, rewrite `SimdWide`'s `dst` directly to `final_dst`
/// and eliminate `CopyBytes`! (Safe even if `final_dst == lhs || final_dst == rhs` because
/// VEX/EVEX 3-operand ops read both inputs before writing `dst`!)
fn run_simd_wide_build_in_place(func: &mut Function, stats: &mut MemcpyOptStats) {
    if !func.compute_flags().has(FuncFlags::HAS_SIMD) || func.slots.is_empty() {
        return;
    }
    let n_slots = func.slots.len();
    let mut slot_use_count = vec![0u32; n_slots];
    let mut slot_bad = vec![false; n_slots];
    let mut val_slot: Vec<Option<(SlotId, u64)>> = vec![None; func.insts.len()];
    for block in &func.blocks {
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => val_slot[v.index()] = Some((SlotId(rec.aux), 0)),
                Opcode::Copy => {
                    if (rec.a as usize) < val_slot.len() {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {
                    if (rec.a as usize) < val_slot.len() {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                Opcode::FieldAddr => {
                    if (rec.a as usize) < val_slot.len()
                        && let Some((sid, off)) = val_slot[rec.a as usize]
                        && let Some(no) = off.checked_add(u64::from(rec.aux))
                    {
                        val_slot[v.index()] = Some((sid, no));
                    }
                }
                _ => {}
            }
        }
    }
    let touch = |v: ValueId,
                 val_slot: &[Option<(SlotId, u64)>],
                 counts: &mut [u32],
                 bad: &mut [bool],
                 is_bad: bool| {
        if v.is_valid()
            && v.index() < val_slot.len()
            && let Some((sid, off)) = val_slot[v.index()]
        {
            counts[sid.index()] = counts[sid.index()].saturating_add(1);
            if is_bad || off != 0 {
                bad[sid.index()] = true;
            }
        }
    };
    for block in &func.blocks {
        match &block.term {
            Terminator::Return(Some(rv)) => touch(*rv, &val_slot, &mut slot_use_count, &mut slot_bad, true),
            Terminator::Branch { cond, .. } => touch(*cond, &val_slot, &mut slot_use_count, &mut slot_bad, true),
            Terminator::Switch { discriminant, .. } => touch(*discriminant, &val_slot, &mut slot_use_count, &mut slot_bad, true),
            _ => {}
        }
        block.term.for_each_target(|t| {
            for &a in func.edge_arg_slice(t.args) {
                touch(a, &val_slot, &mut slot_use_count, &mut slot_bad, true);
            }
        });
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr | Opcode::Copy | Opcode::FieldAddr => {}
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {}
                Opcode::SimdWide => {
                    let (_, sop) = crate::ir::decode_simd_wide(rec.aux);
                    let args = func.extra_slice(rec.a, rec.b);
                    if !sop.is_bitmask() && args.len() == 3 {
                        touch(ValueId(args[0]), &val_slot, &mut slot_use_count, &mut slot_bad, false);
                        touch(ValueId(args[1]), &val_slot, &mut slot_use_count, &mut slot_bad, true);
                        touch(ValueId(args[2]), &val_slot, &mut slot_use_count, &mut slot_bad, true);
                    } else {
                        for &raw in args {
                            touch(ValueId(raw), &val_slot, &mut slot_use_count, &mut slot_bad, true);
                        }
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        touch(ValueId(args[0]), &val_slot, &mut slot_use_count, &mut slot_bad, true);
                        touch(ValueId(args[1]), &val_slot, &mut slot_use_count, &mut slot_bad, false);
                        touch(ValueId(args[2]), &val_slot, &mut slot_use_count, &mut slot_bad, true);
                    }
                }
                _ => {
                    func.for_each_operand(v, |op| {
                        touch(op, &val_slot, &mut slot_use_count, &mut slot_bad, true);
                    });
                }
            }
        }
    }

    // Track instruction positions within each block to verify `final_dst` dominates `SimdWide`.
    let mut def_in_block: HashMap<ValueId, (BlockId, usize)> = HashMap::default();
    for (bi, block) in func.blocks.iter().enumerate() {
        for (ii, &v) in block.insts.iter().enumerate() {
            def_in_block.insert(v, (BlockId(bi as u32), ii));
        }
    }

    for bi in 0..func.blocks.len() {
        let bb = BlockId(bi as u32);
        let insts = func.blocks[bi].insts.clone();
        for i in 0..insts.len() {
            let sv = insts[i];
            let srec = func.inst(sv);
            if srec.is_dead() || srec.op != Opcode::SimdWide {
                continue;
            }
            let (is_512, sop) = crate::ir::decode_simd_wide(srec.aux);
            if sop.is_bitmask() || srec.b != 3 {
                continue;
            }
            let expected_bytes = if is_512 { 64u64 } else { 32u64 };
            let tmp_v = ValueId(func.extra[srec.a as usize]);
            let Some((tmp_sid, 0)) = val_slot[tmp_v.index()] else {
                continue;
            };
            if slot_bad[tmp_sid.index()] || slot_use_count[tmp_sid.index()] != 2 {
                continue;
            }
            // Scan forward in the same block until the matching `CopyBytes` (only skipping pure
            // non-side-effecting instructions like `Const` / `SlotAddr` / `FieldAddr`).
            for j in (i + 1)..insts.len() {
                let cv = insts[j];
                let crec = func.inst(cv);
                if crec.is_dead() {
                    continue;
                }
                if crec.op == Opcode::CopyBytes {
                    let cargs = func.extra_slice(crec.a, crec.b);
                    if cargs.len() >= 3
                        && const_copy_bytes(func, crec) == Some(expected_bytes)
                        && val_slot[cargs[1] as usize] == Some((tmp_sid, 0))
                    {
                        let final_dst = ValueId(cargs[0]);
                        let defined_after = matches!(
                            def_in_block.get(&final_dst),
                            Some(&(dbb, dpos)) if dbb == bb && dpos >= i
                        );
                        if !defined_after && val_slot[final_dst.index()] != Some((tmp_sid, 0)) {
                            // Rewrite `SimdWide` destination directly to `final_dst`!
                            func.extra[srec.a as usize] = final_dst.0;
                            let new_alias = if !crec.alias.is_none() {
                                crec.alias
                            } else {
                                let da = func.inst(final_dst).alias;
                                if da.is_none() {
                                    AliasDomain::SHARED_UNKNOWN
                                } else {
                                    da
                                }
                            };
                            func.insts[sv.index()].alias = new_alias;
                            func.insts[cv.index()].mark_dead();
                            stats.narrow_or_inplace_copies += 1;
                        }
                    }
                    break;
                }
                if crec.op.has_side_effects() || crec.op == Opcode::Load {
                    break;
                }
            }
        }
    }
}

/// Pass 2: Unified Build-in-Place + Slot Merging + Narrow Copies.
///
/// Tracks every local `StackSlot` across the entire function. If a slot `s`:
/// - Never escapes (no `Escape`, never stored as a value, never passed to calls/edges/returns,
///   never dynamically indexed via `IndexAddr`, never read by any `Load`),
/// - Is written ONLY by constant-offset `Store`s in ONE single block `bb`,
/// - Is read ONLY by ONE `CopyBytes(dst, s + 0, N)` in that SAME block `bb` AFTER all its `Store`s,
/// - And `dst` is NOT derived from `s`,
/// - And there are `<= 8` `Store`s to `s` (or total written bytes `< N` and `<= 16` stores),
/// then replaces `CopyBytes(dst, s, N)` right in place with direct `Store(dst + off, val)`
/// for each store whose byte range lies within `[0, N)`, and marks the original `Store`s to `s`
/// and `CopyBytes` dead!
fn run_narrow_and_inplace_copies(func: &mut Function, stats: &mut MemcpyOptStats) {
    let n_slots = func.slots.len();
    if n_slots == 0 {
        return;
    }

    #[derive(Clone, Debug)]
    struct SlotStore {
        inst: ValueId,
        offset: u64,
        size: u64,
        val: ValueId,
    }

    #[derive(Clone, Default)]
    struct SlotSummary {
        ineligible: bool,
        write_block: Option<BlockId>,
        stores: Vec<SlotStore>,
        copy_read: Option<(BlockId, usize, ValueId, ValueId, u64)>, // (bb, inst_pos, copy_v, dst_v, bytes)
        seen_copy_read: bool,
    }

    // 1. Identify all ValueIds derived purely from each SlotId (plus constant offset).
    let mut val_slot: Vec<Option<(SlotId, u64)>> = vec![None; func.insts.len()];
    for block in &func.blocks {
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => {
                    val_slot[v.index()] = Some((SlotId(rec.aux), 0));
                }
                Opcode::Copy => {
                    if (rec.a as usize) < val_slot.len() {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {
                    if (rec.a as usize) < val_slot.len() {
                        val_slot[v.index()] = val_slot[rec.a as usize];
                    }
                }
                Opcode::FieldAddr => {
                    if (rec.a as usize) < val_slot.len()
                        && let Some((sid, base_off)) = val_slot[rec.a as usize]
                        && let Some(new_off) = base_off.checked_add(u64::from(rec.aux))
                    {
                        val_slot[v.index()] = Some((sid, new_off));
                    }
                }
                _ => {}
            }
        }
    }

    let mut info = vec![SlotSummary::default(); n_slots];
    let mark_inelig = |v: ValueId, val_slot: &[Option<(SlotId, u64)>], info: &mut [SlotSummary]| {
        if v.is_valid()
            && v.index() < val_slot.len()
            && let Some((sid, _)) = val_slot[v.index()]
        {
            info[sid.index()].ineligible = true;
        }
    };

    // 2. Scan every block & terminator globally to enforce airtight soundness invariants.
    for (bi, block) in func.blocks.iter().enumerate() {
        let bb = BlockId(bi as u32);
        // Any slot pointer flowing into a terminator (Return / edge args) is ineligible.
        match &block.term {
            Terminator::Return(Some(rv)) => mark_inelig(*rv, &val_slot, &mut info),
            Terminator::Branch { cond, .. } => mark_inelig(*cond, &val_slot, &mut info),
            Terminator::Switch { discriminant, .. } => {
                mark_inelig(*discriminant, &val_slot, &mut info)
            }
            _ => {}
        }
        block.term.for_each_target(|t| {
            for &a in func.edge_arg_slice(t.args) {
                mark_inelig(a, &val_slot, &mut info);
            }
        });

        for (ii, &v) in block.insts.iter().enumerate() {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr | Opcode::Copy | Opcode::FieldAddr => {}
                Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {}
                Opcode::Store => {
                    // Storing the slot's ADDRESS as a value escapes it!
                    mark_inelig(ValueId(rec.b), &val_slot, &mut info);
                    if let Some((sid, base_off)) = val_slot[rec.a as usize] {
                        let ss = &mut info[sid.index()];
                        if ss.seen_copy_read {
                            // Write AFTER the CopyBytes in the same block -> ineligible!
                            ss.ineligible = true;
                        } else if ss.write_block.is_some_and(|wb| wb != bb) {
                            // Written in multiple blocks -> ineligible!
                            ss.ineligible = true;
                        } else if let (Some(off), Some(sz)) = (
                            base_off.checked_add(u64::from(rec.aux)),
                            func.types.size_align(func.ty(ValueId(rec.b))).map(|sa| sa.size),
                        ) && matches!(sz, 1 | 2 | 4 | 8)
                        {
                            ss.write_block = Some(bb);
                            ss.stores.push(SlotStore {
                                inst: v,
                                offset: off,
                                size: sz,
                                val: ValueId(rec.b),
                            });
                        } else {
                            ss.ineligible = true;
                        }
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        let dst_v = ValueId(args[0]);
                        let src_v = ValueId(args[1]);
                        // Writing to a slot via CopyBytes makes it ineligible for pure-store replay.
                        mark_inelig(dst_v, &val_slot, &mut info);
                        mark_inelig(ValueId(args[2]), &val_slot, &mut info);
                        if let Some((sid, src_off)) = val_slot[src_v.index()] {
                            let ss = &mut info[sid.index()];
                            let dst_same_slot = val_slot[dst_v.index()]
                                .is_some_and(|(dsid, _)| dsid == sid);
                            if src_off != 0
                                || ss.seen_copy_read
                                || dst_same_slot
                                || ss.write_block != Some(bb)
                            {
                                ss.ineligible = true;
                            } else if let Some(total_bytes) = const_copy_bytes(func, rec)
                                && total_bytes > 0
                            {
                                ss.seen_copy_read = true;
                                ss.copy_read = Some((bb, ii, v, dst_v, total_bytes));
                            } else {
                                ss.ineligible = true;
                            }
                        }
                    } else {
                        for &raw in args {
                            mark_inelig(ValueId(raw), &val_slot, &mut info);
                        }
                    }
                }
                _ => {
                    // Any Load, IndexAddr, Call, Escape, BinOp, MakeAggregate, etc. using a slot
                    // pointer makes that slot ineligible.
                    func.for_each_operand(v, |op| {
                        mark_inelig(op, &val_slot, &mut info);
                    });
                }
            }
        }
    }

    // 3. Collect eligible transformations grouped by block.
    let mut rewrites_by_block: HashMap<BlockId, Vec<(ValueId, ValueId, Vec<SlotStore>)>> =
        HashMap::default();
    let mut dead_stores: HashSet<ValueId> = HashSet::default();

    for ss in &info {
        if ss.ineligible || ss.stores.is_empty() {
            continue;
        }
        let Some((bb, _pos, copy_v, dst_v, total_bytes)) = ss.copy_read else {
            continue;
        };
        // Reject any store that partially straddles the copy boundary `total_bytes`.
        let straddles = ss
            .stores
            .iter()
            .any(|st| st.offset < total_bytes && st.offset + st.size > total_bytes);
        if straddles {
            continue;
        }
        let in_range: Vec<SlotStore> = ss
            .stores
            .iter()
            .filter(|st| st.offset + st.size <= total_bytes)
            .cloned()
            .collect();
        let written_bytes: u64 = in_range.iter().map(|s| s.size).sum();
        // Profitability: always rewrite if <= 8 scalar stores (eliminates tmp slot + memcpy!),
        // or if narrow copy saves substantial bytes (`written_bytes < total_bytes` and <= 16 stores).
        let profitable = in_range.len() <= 8
            || (written_bytes < total_bytes && in_range.len() <= 16 && total_bytes >= 32);
        if !profitable {
            continue;
        }
        for st in &ss.stores {
            dead_stores.insert(st.inst);
        }
        rewrites_by_block
            .entry(bb)
            .or_default()
            .push((copy_v, dst_v, in_range));
    }

    if rewrites_by_block.is_empty() {
        return;
    }

    let unit_ty = func
        .types
        .intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
    let u8_ty = func.types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );
    let ptr_u8_ty = func.types.intern(
        TypeShape::PlaceAddress { pointee: u8_ty },
        Some(SizeAlign { size: 8, align: 8 }),
    );

    // 4. Apply rewrites in place per block: replace `CopyBytes` with direct `Store(dst + off, val)`
    //    at the exact `CopyBytes` position, and delete the dead writes to the temporary slot.
    for (bb, rewrites) in rewrites_by_block {
        let mut by_copy: HashMap<ValueId, (ValueId, Vec<SlotStore>)> = HashMap::default();
        for (cv, dv, stores) in rewrites {
            by_copy.insert(cv, (dv, stores));
        }
        let old_insts = func.blocks[bb.index()].insts.clone();
        let mut new_insts = Vec::with_capacity(old_insts.len() + 8);
        for v in old_insts {
            if dead_stores.contains(&v) {
                func.insts[v.index()].mark_dead();
                stats.dead_slot_writes_removed += 1;
                continue;
            }
            if let Some((dst_v, stores)) = by_copy.remove(&v) {
                let copy_alias = {
                    let ca = func.inst(v).alias;
                    if !ca.is_none() {
                        ca
                    } else {
                        let da = func.inst(dst_v).alias;
                        if da.is_none() {
                            AliasDomain::SHARED_UNKNOWN
                        } else {
                            da
                        }
                    }
                };
                func.insts[v.index()].mark_dead();
                for st in stores {
                    let off_u32 = match u32::try_from(st.offset) {
                        Ok(o) => o,
                        Err(_) => continue,
                    };
                    // Store directly at `dst_v + off_u32` (no FieldAddr needed for small offsets,
                    // or use `Store`'s built-in `aux` byte offset!).
                    let _ = ptr_u8_ty;
                    let sv = func.alloc_inst(
                        InstRec::new(Opcode::Store, copy_alias, off_u32, dst_v.0, st.val.0),
                        unit_ty,
                        ValueFact::Unknown,
                    );
                    new_insts.push(sv);
                }
                stats.narrow_or_inplace_copies += 1;
                continue;
            }
            new_insts.push(v);
        }
        func.blocks[bb.index()].insts = new_insts;
    }
}

/// Pass 3: `sret` NRVO (Multi-Block Return-Slot Copy Elision).
///
/// When a function returns indirectly via `sret` (`param_values[0]`, `PassMode::Indirect`)
/// and constructs the return value in a local stack slot `tmp` (across 1 or more blocks,
/// even via helper calls writing `&mut tmp`) followed by the function's ONLY write to `sret`:
/// `CopyBytes(sret + 0, tmp + 0, N)` (`N == tmp.size`), redirect every `SlotAddr(tmp)` directly
/// to `Copy(sret)` (updating `AliasDomain::local(tmp)` -> `AliasDomain::unique(0)`), kill the
/// `CopyBytes`, and zero `func.slots[tmp].size`!
fn run_sret_nrvo(func: &mut Function, stats: &mut MemcpyOptStats) {
    if func.abi.ret != kfrc_body::PassMode::Indirect || func.param_values.is_empty() {
        return;
    }
    let sret_p = func.param_values[0];
    let n_slots = func.slots.len();
    if n_slots == 0 {
        return;
    }

    let mut sret_off: Vec<Option<u64>> = vec![None; func.insts.len()];
    let mut slot_off: Vec<Option<(usize, u64)>> = vec![None; func.insts.len()];
    sret_off[sret_p.index()] = Some(0);
    for block in &func.blocks {
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        slot_off[v.index()] = Some((si, 0));
                    }
                }
                Opcode::Copy => {
                    if (rec.a as usize) < sret_off.len() {
                        sret_off[v.index()] = sret_off[rec.a as usize];
                        slot_off[v.index()] = slot_off[rec.a as usize];
                    }
                }
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    if (rec.a as usize) < sret_off.len() {
                        sret_off[v.index()] = sret_off[rec.a as usize];
                        slot_off[v.index()] = slot_off[rec.a as usize];
                    }
                }
                Opcode::FieldAddr => {
                    if (rec.a as usize) < sret_off.len() {
                        if let Some(o) = sret_off[rec.a as usize] {
                            sret_off[v.index()] = o.checked_add(u64::from(rec.aux));
                        }
                        if let Some((si, o)) = slot_off[rec.a as usize]
                            && let Some(no) = o.checked_add(u64::from(rec.aux))
                        {
                            slot_off[v.index()] = Some((si, no));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut sret_other_use = false;
    let mut nrvo_cand: Option<(usize, ValueId, BlockId)> = None;
    for (bi, block) in func.blocks.iter().enumerate() {
        let bb = BlockId(bi as u32);
        block.term.for_each_target(|t| {
            for &a in func.edge_arg_slice(t.args) {
                if a.index() < sret_off.len() && sret_off[a.index()].is_some() {
                    sret_other_use = true;
                }
            }
        });
        for &v in &block.insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Copy | Opcode::FieldAddr | Opcode::Escape => {}
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) => {}
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    if args.len() >= 3 {
                        let dst_v = ValueId(args[0]);
                        let src_v = ValueId(args[1]);
                        if sret_off[src_v.index()].is_some() {
                            sret_other_use = true;
                        }
                        if let Some(doff) = sret_off[dst_v.index()] {
                            if doff == 0
                                && nrvo_cand.is_none()
                                && let Some((si, soff)) = slot_off[src_v.index()]
                                && soff == 0
                                && !func.slots[si].is_indirect_ret
                                && func.slots[si].size >= 16
                                && const_copy_bytes(func, rec)
                                    == Some(u64::from(func.slots[si].size))
                            {
                                nrvo_cand = Some((si, v, bb));
                            } else {
                                sret_other_use = true;
                            }
                        }
                    }
                }
                _ => {
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < sret_off.len()
                            && sret_off[op.index()].is_some()
                        {
                            sret_other_use = true;
                        }
                    });
                }
            }
        }
    }
    if sret_other_use {
        return;
    }
    let Some((target_si, copy_v, copy_bb)) = nrvo_cand else {
        return;
    };
    if !matches!(func.blocks[copy_bb.index()].term, Terminator::Return(_)) {
        return;
    }
    let copy_pos = func.blocks[copy_bb.index()]
        .insts
        .iter()
        .position(|&x| x == copy_v)
        .unwrap_or(0);
    for &v in &func.blocks[copy_bb.index()].insts[copy_pos + 1..] {
        let rec = func.inst(v);
        if rec.is_dead() {
            continue;
        }
        let mut touches_si = false;
        func.for_each_operand(v, |op| {
            if op.is_valid()
                && op.index() < slot_off.len()
                && slot_off[op.index()].is_some_and(|(s, _)| s == target_si)
            {
                touches_si = true;
            }
        });
        if touches_si {
            return;
        }
    }

    let old_dom = func.slots[target_si].alias;
    let new_dom = AliasDomain::unique(0);
    func.insts[copy_v.index()].mark_dead();
    for block in &func.blocks {
        for &v in &block.insts {
            let rec = &mut func.insts[v.index()];
            if rec.is_dead() {
                continue;
            }
            if rec.op == Opcode::SlotAddr && rec.aux as usize == target_si {
                *rec = InstRec::new(Opcode::Copy, new_dom, 0, sret_p.0, 0);
                func.facts[v.index()] = ValueFact::NonNull;
            } else if rec.alias == old_dom {
                rec.alias = new_dom;
            }
        }
    }
    func.slots[target_si].size = 0;
    stats.narrow_or_inplace_copies += 1;
}

/// Stage 1/2 (Blueprint §4.3 ②): Straight-line full-overwrite Dead Store Elimination (DSE).
///
/// Within each basic block, removes an earlier `Store` to `(base_ptr, [off1, off1 + len1))`
/// when a subsequent `Store` to the exact same `base_ptr` completely covers `[off1, off1 + len1)`
/// with no intervening aliasing `Load`, `Call`, `Fence`, atomic, or trapping observation point
/// (unescaped `Local` slots remain safe across traps/bounds checks).
pub fn run_straight_line_overwrite_dse(func: &mut Function) -> u32 {
    use crate::alias::write_may_clobber_read;

    struct PendingStore {
        inst_v: ValueId,
        base_ptr: ValueId,
        off: u64,
        len: u64,
        alias: AliasDomain,
    }

    let trace_base_off = |f: &Function, mut v: ValueId| -> Option<(ValueId, u64)> {
        let mut off = 0u64;
        for _ in 0..8 {
            if !v.is_valid() || v.index() >= f.insts.len() {
                break;
            }
            let r = f.inst(v);
            match r.op {
                Opcode::Copy => v = ValueId(r.a),
                Opcode::Cast
                    if matches!(
                        decode_cast(r.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    v = ValueId(r.a);
                }
                Opcode::FieldAddr => {
                    off = off.checked_add(u64::from(r.aux))?;
                    v = ValueId(r.a);
                }
                Opcode::IndexAddr => {
                    let idx_v = ValueId(r.b);
                    let k = match f.fact(idx_v) {
                        ValueFact::Const(c) => c,
                        _ => {
                            let ir = f.inst(idx_v);
                            if ir.op == Opcode::Const
                                && let ConstData::Scalar(c) = f.consts[ir.aux as usize]
                            {
                                c as u64
                            } else {
                                break;
                            }
                        }
                    };
                    let delta = k.checked_mul(u64::from(r.aux))?;
                    off = off.checked_add(delta)?;
                    v = ValueId(r.a);
                }
                _ => break,
            }
        }
        Some((v, off))
    };

    let mut removed = 0u32;
    let mut pending: Vec<PendingStore> = Vec::with_capacity(16);

    for bi in 0..func.blocks.len() {
        let insts = &func.blocks[bi].insts;
        let mut store_cnt = 0u32;
        for &v in insts {
            let r = func.inst(v);
            if !r.is_dead() && r.op == Opcode::Store {
                store_cnt += 1;
                if store_cnt >= 2 {
                    break;
                }
            }
        }
        if store_cnt < 2 {
            continue;
        }
        let escape_out = func.blocks[bi].escape_out;
        pending.clear();
        let mut dead_stores: Vec<ValueId> = Vec::new();

        for &v in insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Store => {
                    let val_v = ValueId(rec.b);
                    let w = u64::from(crate::summary::mem_access_bytes(func, func.ty(val_v)));
                    if w > 0
                        && let Some((base_ptr, base_off)) = trace_base_off(func, ValueId(rec.a))
                        && let Some(total_off) = base_off.checked_add(u64::from(rec.aux))
                        && let Some(end_off) = total_off.checked_add(w)
                    {
                        pending.retain(|ps| {
                            if ps.base_ptr == base_ptr
                                && total_off <= ps.off
                                && end_off >= ps.off.saturating_add(ps.len)
                            {
                                dead_stores.push(ps.inst_v);
                                false
                            } else {
                                true
                            }
                        });
                        if pending.len() >= 32 {
                            pending.remove(0);
                        }
                        pending.push(PendingStore {
                            inst_v: v,
                            base_ptr,
                            off: total_off,
                            len: w,
                            alias: rec.alias,
                        });
                    }
                }
                Opcode::Load => {
                    if pending.is_empty() {
                        continue;
                    }
                    let ld_w = u64::from(crate::summary::mem_access_bytes(func, func.ty(v)));
                    let ld_loc = trace_base_off(func, ValueId(rec.a))
                        .and_then(|(bp, bo)| bo.checked_add(u64::from(rec.aux)).map(|o| (bp, o)));
                    pending.retain(|ps| {
                        if !write_may_clobber_read(ps.alias, rec.alias, escape_out) {
                            return true;
                        }
                        if ld_w > 0
                            && let Some((ld_bp, ld_off)) = ld_loc
                            && ld_bp == ps.base_ptr
                        {
                            let ps_end = ps.off.saturating_add(ps.len);
                            let ld_end = ld_off.saturating_add(ld_w);
                            if ps_end <= ld_off || ld_end <= ps.off {
                                return true;
                            }
                        }
                        false
                    });
                }
                Opcode::BoundsCheck => {
                    // Traps may unwind: only unescaped local stack slots are unobserved on unwind.
                    pending.retain(|ps| ps.alias.is_local() && !ps.alias.is_escaped(escape_out));
                }
                Opcode::BinOp
                    if matches!(
                        decode_binop(rec.aux),
                        kfrc_body::BinaryOp::Div | kfrc_body::BinaryOp::Rem
                    ) =>
                {
                    pending.retain(|ps| ps.alias.is_local() && !ps.alias.is_escaped(escape_out));
                }
                Opcode::Const
                | Opcode::Copy
                | Opcode::SymbolAddr
                | Opcode::TlsAddr
                | Opcode::SlotAddr
                | Opcode::FieldAddr
                | Opcode::IndexAddr
                | Opcode::BinOp
                | Opcode::UnaryOp
                | Opcode::CheckedBinOp
                | Opcode::IntIntrinsic
                | Opcode::Cast
                | Opcode::Select
                | Opcode::MakeAggregate
                | Opcode::MakeVariant
                | Opcode::Field
                | Opcode::Discriminant
                | Opcode::SliceLen
                | Opcode::PackWords
                | Opcode::ExtractWord
                | Opcode::Simd128
                | Opcode::Assume
                | Opcode::Escape => {}
                _ => {
                    // `Call`, `CallIndirect`, `CopyBytes`, `Fence`, `Atomic*`, `HeapFree`, `SimdWide`
                    pending.clear();
                }
            }
        }
        for dv in dead_stores {
            func.insts[dv.index()].mark_dead();
            removed += 1;
        }
    }

    if removed > 0 {
        func.recompute_uses();
    }
    removed
}
