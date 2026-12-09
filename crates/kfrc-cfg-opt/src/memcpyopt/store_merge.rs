use super::*;

/// Pass 0: Coalesce runs of 8/16/32 contiguous 1-byte stores of the same scalar value
/// into 64-bit broadcast-multiply stores (`(v & 0xff) * 0x0101_0101_0101_0101`).
/// Directly eliminates `_mm_set1_epi8` / `_mm256_set1_epi8` byte-store STLF storms
/// exposed after `_mm_set_epi8` inlining!
pub(super) fn run_splat_store_coalesce(func: &mut Function, stats: &mut MemcpyOptStats) {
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
                    let bytes = kfrc_cfg_ir::summary::mem_access_bytes(func, func.ty(val));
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
                | Opcode::UnaryOp
                | Opcode::SymbolAddr
                | Opcode::VecUnary
                | Opcode::VecBinOp
                | Opcode::VecOp3
                | Opcode::Assume => {}
                Opcode::BinOp
                    if !kfrc_cfg_ir::ir::decode_binop(rec.aux).may_trap() && !rec.is_pinned() => {}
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
        let u8_ty = func.types.intern(
            TypeShape::Int {
                width: IntegerWidth::W8,
                signed: false,
            },
            Some(SizeAlign { size: 1, align: 1 }),
        );
        let unit_ty = func
            .types
            .intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
        let has_avx2 = func.target_features.has_avx2();
        let mut insert_at: HashMap<usize, Vec<ValueId>> = HashMap::default();
        for (last_pos, base_ptr, val, alias, chunks, dead_stores) in plans {
            for dv in dead_stores {
                func.insts_mut()[dv.index()].mark_dead();
                stats.dead_slot_writes_removed += 1;
            }
            let entry = insert_at.entry(last_pos).or_default();
            // Emit a native Bank-1 `VecUnary(Splat8)` + single vector `Store` when coalescing
            // 16B (SSE2) or 32B (AVX2) contiguous byte splats (e.g. `_mm_set1_epi8` /
            // `_mm256_set1_epi8`). This eliminates 20-cycle Zen 4 STLF stalls from 4x 8-byte
            // stores followed by a 32-byte `vmovdqu` load AND enables direct `forward` load
            // forwarding + LICM hoisting!
            let is_contig_32 = has_avx2
                && chunks.len() == 4
                && chunks[1] == chunks[0].saturating_add(8)
                && chunks[2] == chunks[0].saturating_add(16)
                && chunks[3] == chunks[0].saturating_add(24);
            let is_contig_16 = chunks.len() == 2 && chunks[1] == chunks[0].saturating_add(8);
            if (is_contig_32 || is_contig_16)
                && func.scalar_int_info(func.ty(val)).is_some()
            {
                let vec_ty = func.intern_simd_ty(u8_ty, if is_contig_32 { 32 } else { 16 });
                let splat = func.alloc_inst(
                    InstRec::new(
                        Opcode::VecUnary,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_simd_op(kfrc_body::Simd128Op::Splat8),
                        val.0,
                        0,
                    ),
                    vec_ty,
                    ValueFact::Unknown,
                );
                let st = func.alloc_inst(
                    InstRec::new(Opcode::Store, alias, chunks[0], base_ptr.0, splat.0),
                    unit_ty,
                    ValueFact::Unknown,
                );
                entry.extend([splat, st]);
                stats.narrow_or_inplace_copies += 1;
                continue;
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
                        let bytes = kfrc_cfg_ir::summary::mem_access_bytes(func, val_ty);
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
                    | Opcode::UnaryOp
                    | Opcode::Select
                    | Opcode::VecUnary
                    | Opcode::VecBinOp
                    | Opcode::VecOp3 => {}
                    Opcode::BinOp
                        if !kfrc_cfg_ir::ir::decode_binop(rec.aux).may_trap()
                            && !rec.is_pinned() => {}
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
                        func.insts_mut()[dv.index()].mark_dead();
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
                        // L28: If this Load may read any pending Copy-Pair destination store
                        // (e.g. `dst[0]=src[0]; x=dst[0]; dst[1]=src[1]`), flush the Copy-Pair
                        // window IMMEDIATELY before the Load executes so `x` sees `dst[0]`!
                        if let Some((_, _, _, dst_alias, _)) = active_key
                            && write_may_clobber_read(dst_alias, rec.alias, block_escape)
                        {
                            flush_copy(&mut active_key, &mut run, &mut plans);
                        }
                        let bytes = kfrc_cfg_ir::summary::mem_access_bytes(func, func.ty(v));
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
                        let st_bytes = kfrc_cfg_ir::summary::mem_access_bytes(func, func.ty(val_id));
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
                    | Opcode::UnaryOp
                    | Opcode::Select
                    | Opcode::VecUnary
                    | Opcode::VecBinOp
                    | Opcode::VecOp3
                    | Opcode::Assume
                    | Opcode::Escape => {}
                    Opcode::BinOp
                        if !kfrc_cfg_ir::ir::decode_binop(rec.aux).may_trap()
                            && !rec.is_pinned() => {}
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
                        func.insts_mut()[dv.index()].mark_dead();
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

