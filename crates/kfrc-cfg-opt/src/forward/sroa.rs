use super::*;
use kfrc_cfg_ir::ir::SlotId;

mod subword;

/// Return the byte size, signedness and register bank of a promotable scalar, pair or vector.
/// `bank_tag`: `0` = GPR / 16B scalar pair, `1` = Float (Bank 1), `2` = SIMD Vector (Bank 1, 16/32/64B).
/// L6 + Stage 2b: Separates `bank_tag` so `u64`/`f64`/`Vec128`/`Vec256`/`Vec512` NEVER cross-alias!
pub(super) fn single_reg_layout(func: &Function, ty: TyId) -> Option<(u32, bool, u8)> {
    if let Some(bits) = func.vec_width_bits(ty) {
        return Some((u32::from(bits / 8), false, 2));
    }
    if let TypeShape::Float { bits } = func.types.shape(ty) {
        return match *bits {
            32 => Some((4, false, 1)),
            64 => Some((8, false, 1)),
            _ => None,
        };
    }
    if let Some((bits, signed)) = func.scalar_int_info(ty) {
        return Some((u32::from(bits.div_ceil(8)), signed, 0));
    }
    if matches!(
        func.types.shape(ty),
        TypeShape::Reference { .. }
            | TypeShape::RawPointer { .. }
            | TypeShape::PlaceAddress { .. }
    ) && let Some(sa) = func.types.size_align(ty)
        && sa.size <= 8
    {
        return Some((sa.size.max(1) as u32, false, 0));
    }
    // Single-register transparent wrappers (`MaybeUninit<usize>`, `ManuallyDrop<T>`,
    // `NonZero<usize>`, `NonNull<T>`) AND 2-word register-pair values (`&[T]`, `&str`,
    // `Option<usize>`, `Result<usize, E>`, `ControlFlow<B, C>`): size `<= 16` bytes!
    if let Some(sa) = func.types.size_align(ty)
        && (matches!(sa.size, 1 | 2 | 4 | 8) || (sa.size > 8 && sa.size <= 16))
    {
        return Some((sa.size as u32, false, 0));
    }
    None
}

/// The pair splitter handles aggregate and fat-pointer words. A 128-bit integer
/// is a typed scalar even though its value occupies two GPRs.
fn is_aggregate_word_pair(func: &Function, ty: TyId) -> bool {
    single_reg_layout(func, ty) == Some((16, false, 0)) && func.scalar_int_info(ty).is_none()
}

/// Returns `true` iff `ty` is a `TypeShape::Simd` or a pure aggregate (struct/tuple/array)
/// composed exclusively of `TypeShape::Simd` (16/32/64B) elements — e.g. `SlimAVX2<3>`'s
/// 192B `[Mask<__m256i>; 3]` or 96B `(__m256i, __m256i, __m256i)`!
fn is_pure_simd_agg(func: &Function, ty: TyId, depth: u8) -> bool {
    if depth > 6 {
        return false;
    }
    if func.vec_width_bits(ty).is_some() {
        return true;
    }
    match func.types.shape(ty) {
        TypeShape::Array { element, length } => {
            *length > 0 && *length <= 16 && is_pure_simd_agg(func, *element, depth + 1)
        }
        TypeShape::Tuple(elems) => {
            !elems.is_empty()
                && elems.len() <= 16
                && elems.iter().all(|&e| is_pure_simd_agg(func, e, depth + 1))
        }
        TypeShape::Adt { .. } => {
            if func.types.semantic().is_enum(ty) || func.types.semantic().is_union(ty) {
                return false;
            }
            func.types.aggregate(ty).is_some_and(|agg| {
                !agg.fields.is_empty()
                    && agg.fields.len() <= 16
                    && agg
                        .fields
                        .iter()
                        .all(|f| is_pure_simd_agg(func, f.ty, depth + 1))
            })
        }
        _ => false,
    }
}

/// Extract flat `(byte_offset, byte_size, simd_ty)` leaves of a pure-SIMD aggregate type.
fn collect_pure_simd_leaves(
    func: &Function,
    ty: TyId,
    base_off: u32,
    depth: u8,
    out: &mut Vec<(u32, u32, TyId)>,
) -> bool {
    if depth > 6 || out.len() > 16 {
        return false;
    }
    if let Some(bits) = func.vec_width_bits(ty) {
        out.push((base_off, u32::from(bits / 8), ty));
        return true;
    }
    match func.types.shape(ty) {
        TypeShape::Array { element, length } => {
            let Some(esa) = func.types.size_align(*element) else {
                return false;
            };
            if *length == 0 || *length > 16 || esa.size == 0 {
                return false;
            }
            for i in 0..*length {
                let Some(off) = base_off.checked_add((i * esa.size) as u32) else {
                    return false;
                };
                if !collect_pure_simd_leaves(func, *element, off, depth + 1, out) {
                    return false;
                }
            }
            true
        }
        TypeShape::Tuple(elems) => {
            let Some(agg) = func.types.aggregate(ty) else {
                return false;
            };
            if agg.fields.len() != elems.len() || elems.is_empty() || elems.len() > 16 {
                return false;
            }
            for fl in &agg.fields {
                let Some(off) = base_off.checked_add(fl.offset as u32) else {
                    return false;
                };
                if !collect_pure_simd_leaves(func, fl.ty, off, depth + 1, out) {
                    return false;
                }
            }
            true
        }
        TypeShape::Adt { .. } => {
            if func.types.semantic().is_enum(ty) || func.types.semantic().is_union(ty) {
                return false;
            }
            let Some(agg) = func.types.aggregate(ty) else {
                return false;
            };
            if agg.fields.is_empty() || agg.fields.len() > 16 {
                return false;
            }
            for fl in &agg.fields {
                let Some(off) = base_off.checked_add(fl.offset as u32) else {
                    return false;
                };
                if !collect_pure_simd_leaves(func, fl.ty, off, depth + 1, out) {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

/// MIR can write a fieldless enum through its signed integer tag but read it as
/// the enum followed by an integer cast. Give mem2reg the same access type on
/// both sides. Only change the load when its entire representation is the tag
/// and the cast is the only observer of that representation.
fn normalize_tag_reads(func: &mut Function) {
    let mut candidates = Vec::new();
    for block in &func.blocks {
        for &v in &block.insts {
            let cast = func.inst(v);
            if cast.is_dead()
                || cast.op != Opcode::Cast
                || decode_cast(cast.aux) != CastKind::IntToInt
            {
                continue;
            }
            let src = ValueId(cast.a);
            let load = func.inst(src);
            if load.op != Opcode::Load || load.is_pinned() || !load.alias.is_local() {
                continue;
            }
            let enum_ty = func.ty(src);
            if let Some(layout) = func.types.enum_layout(enum_ty)
                && matches!(layout.encoding, kfrc_body::TagEncoding::Direct { .. })
                && let Some(tag) = layout.tag
                && tag.offset == 0
                && tag.ty == func.ty(v)
                && matches!(func.types.shape(tag.ty), TypeShape::Int { .. })
                && let (Some(a), Some(b)) = (
                    func.types.size_align(enum_ty),
                    func.types.size_align(tag.ty),
                )
                && a.size == b.size
                && a.size <= 8
            {
                candidates.push((v, src, tag.ty));
            }
        }
    }
    if !candidates.is_empty() {
        func.recompute_uses();
        for (cast, load, tag_ty) in candidates {
            if func.inst(load).uses == 1 {
                func.set_ty(load, tag_ty);
                func.set_fact(load, ValueFact::Unknown);
                *func.inst_mut(cast) = InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, load.0, 0);
            }
        }
    }
}

/// Full Field-Level SROA + CopyBytes/Pair Splitting + Multi-Store SSA Mem2Reg + Dead-Slot DSE
/// for unescaped `Local` slots!
/// Promotes both whole scalar slots (`char`/`u32`, pointers, loop vars) AND disjoint constant-offset
/// struct/tuple/Option/Result fields accessed via `FieldAddr` or copied via `CopyBytes` chains,
/// zeroing any fully-promoted stack slot.
pub fn promote_local_slots(func: &mut Function, stats: &mut ForwardStats) {
    if func.slots.is_empty() {
        return;
    }
    super::byte_demand::narrow_private_copies(func);
    normalize_tag_reads(func);
    for _pass in 0..5 {
        let split = sroa_split_slot_copies_and_pairs(func, stats);
        let promoted = promote_local_slots_once(func, stats);
        if !split && !promoted {
            break;
        }
    }
}

/// Return the stored operands in memory order only when they cover both words
/// exactly. Source field order can differ from rustc's physical layout.
fn aggregate_store_words(func: &Function, value: ValueId, offset: u32,
                         accesses: &[(u32, u32, TyId)]) -> Option<[ValueId; 2]> {
    let make = func.inst(value);
    if make.op != Opcode::MakeAggregate || make.b != 2 {
        return None;
    }
    let ty = func.ty(value);
    if func.types.size_align(ty)?.size != 16 || func.types.semantic().is_opaque_union(ty) {
        return None;
    }
    let fields = &func.types.aggregate(ty)?.fields;
    let [first, second] = fields.as_slice() else { return None };
    // For a plain pair keep its packed representation unless there is a scalar
    // consumer of each physical word. Width alone does not prove field layout.
    if !fields.iter().any(|f| matches!(func.types.shape(f.ty), TypeShape::Reference { .. }))
        && !fields.iter().all(|f| {
            u32::try_from(f.offset).ok().and_then(|delta| offset.checked_add(delta))
                .is_some_and(|address| accesses.iter().any(|&(o, size, ty)|
                    o == address && size == 8 && ty == f.ty))
        })
    {
        return None;
    }
    let args = func.extra_slice(make.a, make.b);
    let (a, b) = (ValueId(args[0]), ValueId(args[1]));
    for (field, arg) in [(first, a), (second, b)] {
        if func.types.size_align(field.ty)?.size != 8
            || func.types.size_align(func.ty(arg))?.size != 8
            || single_reg_layout(func, func.ty(arg))?.2 != 0
        {
            return None;
        }
    }
    match (first.offset, second.offset) {
        (0, 8) => Some([a, b]),
        (8, 0) => Some([b, a]),
        _ => None,
    }
}

/// Split a packed initializer only when the recorded layout and scalar accesses
/// agree on both words. This excludes padding, unions and vector storage.
fn packed_i32_initializer(
    func: &mut Function, slot: usize, value: ValueId,
    accesses: &[(u32, u32, TyId)], insts: &mut Vec<ValueId>,
) -> Option<[ValueId; 2]> {
    let decl = &func.slots[slot];
    if decl.size != 8 || func.types.is_union(decl.ty)
        || func.types.semantic().maybe_uninit_inner(decl.ty).is_some()
        || !matches!(func.types.shape(decl.ty), TypeShape::Adt { .. } | TypeShape::Tuple(_))
        || !matches!(func.types.shape(func.ty(value)), TypeShape::Int { .. })
        || func.types.size_align(func.ty(value))?.size != 8
    {
        return None;
    }
    let fields = &func.types.aggregate(decl.ty)?.fields;
    if fields.len() != 2 { return None; }
    let mut halves = [decl.ty; 2];
    for (i, ty) in halves.iter_mut().enumerate() {
        let off = i as u32 * 4;
        let field = fields.iter().find(|f| f.offset == u64::from(off))?;
        if !matches!(func.types.shape(field.ty), TypeShape::Int { .. })
            || func.types.size_align(field.ty)?.size != 4 { return None; }
        *ty = accesses.iter().find_map(|&(o, size, ty)|
            (o == off && size == 4 && matches!(func.types.shape(ty), TypeShape::Int { .. })).then_some(ty))?;
    }
    let bits = const_scalar_of(func, value)?;
    Some(std::array::from_fn(|i| {
        let word = (bits >> (32 * i)) & 0xffff_ffff;
        let id = func.add_const(ConstData::Scalar(word.into()));
        let v = func.alloc_inst(InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0),
                                halves[i], ValueFact::Const(word));
        insts.push(v);
        v
    }))
}

/// Find short-lived raw snapshots without any field accesses to guide SROA.
/// Keep the carrier opaque: even a copy through *const u64 may read uninitialized
/// bytes. Only the producer-certified MaybeUninit wrapper admits those bytes.
fn private_word_snapshots(
    func: &Function,
    rpo: &[BlockId],
    exact: &[Option<(usize, u32)>],
    blocked: &[bool],
) -> HashMap<usize, TyId> {
    use kfrc_cfg_ir::ir::inst_flags;

    enum State {
        Empty,
        Saved(BlockId, usize),
        Restored,
    }
    let mut slots = HashMap::default();
    for (si, slot) in func.slots.iter().enumerate() {
        if !blocked[si] && slot.alias.is_local() && matches!(slot.size, 1 | 2 | 4 | 8)
            && let Some(inner) = func.types.semantic().maybe_uninit_inner(slot.ty)
            && matches!(func.types.shape(inner), TypeShape::Int { .. })
            && let Some(layout) = func.types.size_align(inner)
            && layout.size == u64::from(slot.size)
            && layout.align <= u64::from(slot.align)
            && func.types.size_align(slot.ty) == Some(layout)
        {
            slots.insert(si, (inner, State::Empty));
        }
    }
    if slots.is_empty() {
        return HashMap::default();
    }
    for &bb in rpo {
        let block = &func.blocks[bb.index()];
        for (pos, &v) in block.insts.iter().enumerate() {
            let r = func.inst(v);
            if r.is_dead() || r.op == Opcode::Escape
                || (r.op == Opcode::Cast && decode_cast(r.aux) == CastKind::PtrToPtr)
            {
                continue;
            }
            // Escape is a marker on raw pointer formation. Reject actual address
            // uses other than the two copies, including any further projections.
            if r.op == Opcode::CopyBytes && !block.is_cold && r.b == 3
                && r.flags == inst_flags::PINNED
            {
                let args = func.extra_slice(r.a, r.b);
                let (dst, src) = (exact[args[0] as usize], exact[args[1] as usize]);
                if let (Some((si, 0)), None) | (None, Some((si, 0))) = (dst, src)
                    && let Some((inner, state)) = slots.get_mut(&si)
                    && r.aux == func.slots[si].size
                    && const_scalar_of(func, ValueId(args[2])) == Some(1)
                    && exact[args[2] as usize].is_none()
                    && args[..2].iter().all(|&a| matches!(
                        func.types.shape(func.ty(ValueId(a))),
                        TypeShape::RawPointer { pointee, .. } | TypeShape::PlaceAddress { pointee }
                            if *pointee == *inner
                    ))
                {
                    match (&*state, dst.is_some()) {
                        (State::Empty, true) => {
                            *state = State::Saved(bb, pos);
                            continue;
                        }
                        (State::Saved(b, start), false) if *b == bb && pos - start <= 16
                            && block.insts[start + 1..pos].iter().all(|&mid| {
                                let m = func.inst(mid);
                                m.is_dead() || !m.op.has_side_effects()
                                    || matches!(m.op, Opcode::Escape | Opcode::Store)
                            }) =>
                        {
                            *state = State::Restored;
                            continue;
                        }
                        _ => {}
                    }
                }
            }
            func.for_each_operand(v, |op| {
                if let Some(Some((si, _))) = exact.get(op.index()) {
                    slots.remove(si);
                }
            });
        }
        crate::module_opt::for_each_term_operand(func, &block.term, |op| {
            if let Some(Some((si, _))) = exact.get(op.index()) {
                slots.remove(si);
            }
        });
    }
    slots.into_iter().filter_map(|(si, (_, state))| {
        matches!(state, State::Restored).then_some((si, func.slots[si].ty))
    }).collect()
}

struct SplitAccess {
    exact_slot_off: Vec<Option<(usize, u32)>>,
    slot_acc: Vec<Vec<(u32, u32, TyId)>>,
    slot_non_promotable: Vec<bool>,
    slot_has_unsplittable_copy: Vec<bool>,
    slot_has_non_pow2_access: Vec<bool>,
    copy_blocks: Vec<BlockId>,
    gate_subword: bool,
}

impl SplitAccess {
    fn collect(func: &Function, rpo: &[BlockId], slot_is_pure_simd_agg: &[bool]) -> Self {
        let n_slots = func.slots.len();
        let mut copy_blocks = Vec::new();
        let n_insts = func.num_insts();
        let mut exact_slot_off: Vec<Option<(usize, u32)>> = vec![None; n_insts];
        for &bb in rpo {
            for &v in &func.blocks[bb.index()].insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::SlotAddr => {
                        let si = rec.aux as usize;
                        if si < n_slots {
                            exact_slot_off[v.index()] = Some((si, 0));
                        }
                    }
                    Opcode::Copy => {
                        exact_slot_off[v.index()] = exact_slot_off[rec.a as usize];
                    }
                    Opcode::Cast
                        if matches!(
                            decode_cast(rec.aux),
                            CastKind::PtrToPtr | CastKind::Transmute
                        ) =>
                    {
                        exact_slot_off[v.index()] = exact_slot_off[rec.a as usize];
                    }
                    Opcode::MakeAggregate if rec.b == 1 => {
                        let f0 = ValueId(func.extra_slice(rec.a, rec.b)[0]);
                        if func.types.size_align(func.ty(v)).map(|s| s.size)
                            == func.types.size_align(func.ty(f0)).map(|s| s.size)
                        {
                            exact_slot_off[v.index()] = exact_slot_off[f0.index()];
                        }
                    }
                    Opcode::Field if rec.aux == 0 => {
                        let base = ValueId(rec.a);
                        if func.types.size_align(func.ty(v)).map(|s| s.size)
                            == func.types.size_align(func.ty(base)).map(|s| s.size)
                        {
                            exact_slot_off[v.index()] = exact_slot_off[base.index()];
                        }
                    }
                    Opcode::FieldAddr => {
                        if let Some((si, base_off)) = exact_slot_off[rec.a as usize]
                            && let Some(off) = base_off.checked_add(rec.aux)
                        {
                            exact_slot_off[v.index()] = Some((si, off));
                        }
                    }
                    Opcode::IndexAddr => {
                        if let Some((si, base_off)) = exact_slot_off[rec.a as usize]
                            && let Some(idx) = const_scalar_of(func, ValueId(rec.b))
                            && let Some(delta) = idx.checked_mul(u64::from(rec.aux))
                            && let Ok(delta32) = u32::try_from(delta)
                            && let Some(off) = base_off.checked_add(delta32)
                        {
                            exact_slot_off[v.index()] = Some((si, off));
                        }
                    }
                    _ => {}
                }
            }
        }

        // Collect observed `(off, sz, ty)` scalar/pair/vector accesses per slot AND track which slots
        // are escaped / `is_indirect_ret` / oversized so we NEVER wastefully split
        // `CopyBytes` between two non-promotable slots (which only bloats `.text` on large structs!).
        // Stage 2b #5: Allow pure-SIMD aggregate slots up to 256B (e.g. `SlimAVX2<3>` 192B/96B)!
        let mut slot_acc: Vec<Vec<(u32, u32, TyId)>> = vec![Vec::new(); n_slots];
        let mut slot_non_promotable: Vec<bool> = func
            .slots
            .iter()
            .enumerate()
            .map(|(si, s)| {
                s.is_indirect_ret
                    || func.is_slot_retired(SlotId(si as u32))
                    || s.size == 0
                    || (s.size > 64 && !slot_is_pure_simd_agg[si])
            })
            .collect();
        let gate_subword = !kfrc_cfg_ir::PassEnv::get().is_disabled("sroa_subword_gate");
        let mut slot_has_unsplittable_copy = vec![false; n_slots];
        let mut slot_has_non_pow2_access = vec![false; n_slots];
        for &bb in rpo {
            let blk = &func.blocks[bb.index()];
            if let Terminator::Return(Some(rv)) = blk.term
                && let Some((si, _)) = exact_slot_off[rv.index()]
            {
                slot_non_promotable[si] = true;
            }
            blk.term.for_each_target(|t| {
                for &arg in func.edge_arg_slice(t.args) {
                    if let Some((si, _)) = exact_slot_off[arg.index()] {
                        slot_non_promotable[si] = true;
                    }
                }
            });
            for &v in &blk.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::SlotAddr | Opcode::Copy | Opcode::FieldAddr | Opcode::Escape => {}
                    Opcode::IndexAddr if exact_slot_off[v.index()].is_some() => {}
                    Opcode::Cast
                        if matches!(
                            decode_cast(rec.aux),
                            CastKind::PtrToPtr | CastKind::Transmute
                        ) => {}
                    Opcode::MakeAggregate if rec.b == 1 => {}
                    Opcode::Field if rec.aux == 0 => {}
                    Opcode::CopyBytes => {
                        if rec.b >= 3 && !blk.is_cold && copy_blocks.last() != Some(&bb) {
                            copy_blocks.push(bb);
                        }
                        if gate_subword {
                            let sl = func.extra_slice(rec.a, rec.b);
                            if sl.len() >= 3 {
                                let dst_s = exact_slot_off[sl[0] as usize];
                                let src_s = exact_slot_off[sl[1] as usize];
                                let total_opt = const_scalar_of(func, ValueId(sl[2]))
                                    .and_then(|c| c.checked_mul(u64::from(rec.aux)))
                                    .and_then(|t| u32::try_from(t).ok())
                                    .filter(|&t| t > 0);
                                let mark_if_unsplittable = |si: usize, other: Option<(usize, u32)>| {
                                    match total_opt {
                                        None => true,
                                        Some(t) if t > 64 => !slot_is_pure_simd_agg[si],
                                        Some(t) if t > 32 => {
                                            !slot_is_pure_simd_agg[si] && other.is_none()
                                        }
                                        Some(_) => false,
                                    }
                                };
                                if let Some((dsi, _)) = dst_s
                                    && mark_if_unsplittable(dsi, src_s)
                                {
                                    slot_has_unsplittable_copy[dsi] = true;
                                }
                                if let Some((ssi, _)) = src_s
                                    && mark_if_unsplittable(ssi, dst_s)
                                {
                                    slot_has_unsplittable_copy[ssi] = true;
                                }
                            }
                        }
                    }
                    Opcode::Load => {
                        if let Some((si, base_off)) = exact_slot_off[rec.a as usize] {
                            if let Some(off) = base_off.checked_add(rec.aux) {
                                let ty = func.ty(v);
                                let sz = kfrc_cfg_ir::summary::mem_access_bytes(func, ty);
                                if matches!(sz, 1 | 2 | 4 | 8 | 16 | 32 | 64) {
                                    if !slot_acc[si].iter().any(|&(o, s, _)| o == off && s == sz) {
                                        slot_acc[si].push((off, sz, ty));
                                    }
                                } else {
                                    slot_has_non_pow2_access[si] = true;
                                }
                            } else {
                                slot_has_non_pow2_access[si] = true;
                            }
                        }
                    }
                    Opcode::Store => {
                        if let Some((si, _)) = exact_slot_off[rec.b as usize] {
                            slot_non_promotable[si] = true;
                        }
                        if let Some((si, base_off)) = exact_slot_off[rec.a as usize] {
                            if let Some(off) = base_off.checked_add(rec.aux) {
                                let ty = func.ty(ValueId(rec.b));
                                let sz = kfrc_cfg_ir::summary::mem_access_bytes(func, ty);
                                if matches!(sz, 1 | 2 | 4 | 8 | 16 | 32 | 64) {
                                    if !slot_acc[si].iter().any(|&(o, s, _)| o == off && s == sz) {
                                        slot_acc[si].push((off, sz, ty));
                                    }
                                } else {
                                    slot_has_non_pow2_access[si] = true;
                                }
                            } else {
                                slot_has_non_pow2_access[si] = true;
                            }
                        }
                    }
                    _ => {
                        func.for_each_rec_operand(rec, |op| {
                            if op.is_valid()
                                && op.index() < exact_slot_off.len()
                                && let Some((si, _)) = exact_slot_off[op.index()]
                            {
                                slot_non_promotable[si] = true;
                            }
                        });
                    }
                }
            }
        }

        Self {
            exact_slot_off, slot_acc, slot_non_promotable, slot_has_unsplittable_copy,
            slot_has_non_pow2_access, copy_blocks, gate_subword,
        }
    }
}

/// LLVM-style `CopyBytes`-Splitting & 16B-Pair-Splitting SROA pre-pass:
/// 1. Splits 16-byte `Load`/`Store` on a local slot into two 8-byte word accesses whenever
///    that slot also has overlapping `<= 8`-byte field accesses (e.g. `&[u8]` / `Range` / `Option`).
/// 2. Splits constant-size `CopyBytes(dst, src, N)` (`1 <= N <= 64`) touching at least one local
///    slot into exact per-field `Load`s followed by `Store`s (filling any padding gaps with
///    aligned `{8,4,2,1}` integer chunks so every byte is preserved), eliminating the `CopyBytes`
///    blocker so `promote_local_slots_once` can promote the entire temporary copy chain into SSA!
pub(super) fn sroa_split_slot_copies_and_pairs(func: &mut Function, stats: &mut ForwardStats) -> bool {
    let n_slots = func.slots.len();
    if n_slots == 0 {
        return false;
    }
    let mut changed_any = false;
    let u8_ty = func.types.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W8,
            signed: false,
        },
        Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
    );
    let u16_ty = func.types.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W16,
            signed: false,
        },
        Some(kfrc_body::SizeAlign { size: 2, align: 2 }),
    );
    let u32_ty = func.types.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W32,
            signed: false,
        },
        Some(kfrc_body::SizeAlign { size: 4, align: 4 }),
    );
    let u64_ty = func.types.intern(
        TypeShape::Int {
            width: kfrc_body::IntegerWidth::W64,
            signed: false,
        },
        Some(kfrc_body::SizeAlign { size: 8, align: 8 }),
    );

    // Run up to 3 guided passes so multi-hop copy chains (`A -> B -> C`) propagate exact
    // field layouts hop-by-hop before any unguided fallback runs.
    // Splitting changes instructions, never the CFG or slot declarations.
    let rpo = func.compute_rpo();
    let slot_is_pure_simd_agg: Vec<bool> = func
        .slots
        .iter()
        .map(|s| s.size > 0 && s.size <= 256 && is_pure_simd_agg(func, s.ty, 0))
        .collect();
    let mut new_insts = Vec::new();
    let mut guided_left = 3;
    let mut unchanged = None;
    loop {
        let guided_only = guided_left != 0;
        let fallback = unchanged.is_some();
        let analysis = unchanged.take().unwrap_or_else(|| SplitAccess::collect(func, &rpo, &slot_is_pure_simd_agg));
        let SplitAccess {
            exact_slot_off, slot_acc, slot_non_promotable, slot_has_unsplittable_copy,
            slot_has_non_pow2_access, copy_blocks, gate_subword,
        } = &analysis;
        let gate_subword = *gate_subword;
        let snapshots = if !guided_only && !PassEnv::get().is_disabled("sroa_word_snapshot") {
            private_word_snapshots(func, &rpo, exact_slot_off, slot_non_promotable)
        } else {
            HashMap::default()
        };
        let is_disjoint = |slices: &[(u32, u32, TyId)]| -> bool {
            let mut tmp: Vec<(u32, u32)> = slices.iter().map(|&(o, s, _)| (o, s)).collect();
            tmp.sort_by_key(|&(o, _)| o);
            for w in tmp.windows(2) {
                if w[0].0.saturating_add(w[0].1) > w[1].0 {
                    return false;
                }
            }
            true
        };

        let allow_aligned_gaps = !kfrc_cfg_ir::PassEnv::get().is_disabled("sroa_aligned_gaps");
        let allow_copy_field_align =
            !kfrc_cfg_ir::PassEnv::get().is_disabled("sroa_copy_field_align");
        let fill_gaps = |mut slices: Vec<(u32, u32, TyId)>,
                         total: u32,
                         align_pad_target: u32|
         -> Vec<(u32, u32, TyId)> {
            slices.sort_by_key(|&(o, _, _)| o);
            let mut full = Vec::with_capacity(slices.len() + 4);
            let mut cursor = 0u32;
            let push_gap = |full: &mut Vec<(u32, u32, TyId)>, mut from: u32, to: u32| {
                // Step up through 2/4/8B alignment after a leading enum discriminant
                // (`from in 1..align_pad_target, to >= align_pad_target`) on a 4B/8B-aligned
                // compound struct/enum slot so payload words at +4/+8/+16 are never straddled,
                // while leaving byte-array `[u8; N]` copies and offset-0 gaps on full 8B chunks.
                let align_this_gap = allow_aligned_gaps
                    && align_pad_target >= 4
                    && from > 0
                    && from < align_pad_target
                    && to >= align_pad_target;
                while from < to {
                    let rem = to - from;
                    let (sz, ty) = if align_this_gap {
                        if rem >= 8 && (from & 7) == 0 {
                            (8, u64_ty)
                        } else if rem >= 4 && (from & 3) == 0 {
                            (4, u32_ty)
                        } else if rem >= 2 && (from & 1) == 0 {
                            (2, u16_ty)
                        } else {
                            (1, u8_ty)
                        }
                    } else if rem >= 8 {
                        (8, u64_ty)
                    } else if rem >= 4 {
                        (4, u32_ty)
                    } else if rem >= 2 {
                        (2, u16_ty)
                    } else {
                        (1, u8_ty)
                    };
                    full.push((from, sz, ty));
                    from += sz;
                }
            };
            for (o, s, ty) in slices {
                if o > cursor {
                    push_gap(&mut full, cursor, o);
                }
                full.push((o, s, ty));
                cursor = o + s;
            }
            if cursor < total {
                push_gap(&mut full, cursor, total);
            }
            full
        };

        let allow_subword_4_8 = !kfrc_cfg_ir::PassEnv::get().is_disabled("sroa_subword_4_8");
        let subword_split_params =
            |func: &Function, si: usize, off: u32, acc_ty: TyId, aux: u32| -> Option<(u32, TyId, TyId, u128)> {
                let is_ptr_ty = |ty: TyId| -> bool {
                    matches!(
                        func.types.shape(ty),
                        TypeShape::Reference { .. }
                            | TypeShape::RawPointer { .. }
                            | TypeShape::PlaceAddress { .. }
                    )
                };
                if slot_non_promotable[si]
                    || is_ptr_ty(acc_ty)
                    || (gate_subword
                        && (slot_has_unsplittable_copy[si] || slot_has_non_pow2_access[si]))
                {
                    return None;
                }
                let Some((width, _, 0)) = single_reg_layout(func, acc_ty) else {
                    return None;
                };
                if !matches!(width, 2 | 4 | 8) {
                    return None;
                }
                if width > 2 {
                    if !allow_subword_4_8 {
                        return None;
                    }
                    // Split compound 4B/8B aggregate/enum slots (`Adt`/`Tuple`), leaving
                    // arrays/SIMD (`[u32; 4]`) intact and pure `Int` slots to `subword.rs`.
                    if matches!(
                        func.types.shape(func.slots[si].ty),
                        TypeShape::Int { .. } | TypeShape::Array { .. } | TypeShape::Simd { .. }
                    ) || matches!(
                        func.types.shape(acc_ty),
                        TypeShape::Array { .. } | TypeShape::Simd { .. }
                    ) || off
                        .checked_add(width)
                        .is_none_or(|end| end > func.slots[si].size)
                    {
                        return None;
                    }
                    if slot_acc[si].iter().any(|&(o, s, t)| {
                        o < off + width
                            && o + s > off
                            && ((s == 8 && is_ptr_ty(t))
                                || (s < width
                                    && func.scalar_int_info(t).is_some_and(|(_, signed)| signed)))
                    }) {
                        return None;
                    }
                }
                if gate_subword
                    && slot_acc[si].iter().any(|&(o, s, t)| {
                        o < off + width
                            && o + s > off
                            && (s > width
                                || (s == width
                                    && (is_ptr_ty(t)
                                        || single_reg_layout(func, t)
                                            .is_none_or(|(w, _, d)| w != s || d != 0))))
                    })
                {
                    return None;
                }
                let half_sz = width / 2;
                aux.checked_add(half_sz)?;
                let has_narrower = slot_acc[si]
                    .iter()
                    .any(|&(o, s, _)| s < width && o < off + width && o + s > off);
                if !has_narrower {
                    return None;
                }
                // Refuse to split if any narrower access is misaligned or straddles `off + half_sz`.
                let mid = off + half_sz;
                if slot_acc[si].iter().any(|&(o, s, _)| {
                    s < width
                        && o < off + width
                        && o + s > off
                        && ((o < mid && o + s > mid) || o < off || (o - off) % s != 0)
                }) {
                    return None;
                }
                match width {
                    2 => Some((1, u16_ty, u8_ty, 8)),
                    4 => Some((2, u32_ty, u16_ty, 16)),
                    8 => Some((4, u64_ty, u32_ty, 32)),
                    _ => None,
                }
            };

        let mut iter_changed = false;
        for &bb in if fallback { copy_blocks } else { &rpo } {
            let len = func.blocks[bb.index()].insts.len();
            new_insts.clear();
            new_insts.reserve(len);
            let mut block_modified = false;

            for pos in 0..len {
                let v = func.blocks[bb.index()].insts[pos];
                let rec = func.inst(v);
                if rec.is_dead() {
                    new_insts.push(v);
                    continue;
                }

                // 1) 16-byte Pair-Splitting SROA when a local slot has overlapping <=8B accesses!
                if rec.op == Opcode::Store
                    && let Some((si, base_off)) = exact_slot_off[rec.a as usize]
                    && let Some(off) = base_off.checked_add(rec.aux)
                {
                    let val_id = ValueId(rec.b);
                    let val_ty = func.ty(val_id);
                    let val_op = func.inst(val_id).op;
                    let split = if slot_non_promotable[si] || !rec.alias.is_local() {
                        None
                    } else if val_op == Opcode::MakeAggregate
                        && off.checked_add(16).is_some_and(|end| end <= func.slots[si].size)
                        && slot_acc[si].iter().any(|&(o, s, _)| s <= 8 && o >= off && o < off + 16)
                    {
                        aggregate_store_words(func, val_id, off, &slot_acc[si]).map(|words| (8, words))
                    } else if off == 0 && val_op == Opcode::Const {
                        packed_i32_initializer(func, si, val_id, &slot_acc[si], &mut new_insts)
                            .map(|words| (4, words))
                    } else { None };
                    if let Some((stride, words)) = split {
                        let store_ty = func.ty(v);
                        for (delta, word) in [0, stride].into_iter().zip(words) {
                            let store = InstRec::new(Opcode::Store, rec.alias, rec.aux + delta, rec.a, word.0);
                            new_insts.push(func.alloc_inst(store, store_ty, ValueFact::Unknown));
                        }
                        func.inst_table.get_mut(v).mark_dead();
                        block_modified = true;
                        iter_changed = true;
                        continue;
                    }
                    if is_aggregate_word_pair(func, val_ty)
                        && !matches!(val_op, Opcode::MakeVariant | Opcode::MakeAggregate)
                        && slot_acc[si]
                            .iter()
                            .any(|&(o, s, _)| s <= 8 && o < off + 16 && o + s > off)
                    {
                        let w0 = func.alloc_inst(
                            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 0, val_id.0, 0),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        let w1 = func.alloc_inst(
                            InstRec::new(Opcode::ExtractWord, AliasDomain::NONE, 1, val_id.0, 0),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        let s0 = func.alloc_inst(
                            InstRec::new(Opcode::Store, rec.alias, rec.aux, rec.a, w0.0),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        let s1 = func.alloc_inst(
                            InstRec::new(Opcode::Store, rec.alias, rec.aux + 8, rec.a, w1.0),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        func.inst_table.get_mut(v).mark_dead();
                        new_insts.push(w0);
                        new_insts.push(w1);
                        new_insts.push(s0);
                        new_insts.push(s1);
                        block_modified = true;
                        iter_changed = true;
                        continue;
                    }
                    // 1b) Sub-word (`2`/`4`/`8`-byte) Pair-Splitting SROA when a promotable local
                    //     slot has overlapping narrower field accesses (e.g. `Option<u8>` 2B,
                    //     `Option<u16>` 4B, `Result<u32, Error>` / `ControlFlow<Error, u32>` 8B).
                    if !matches!(
                        val_op,
                        Opcode::MakeVariant | Opcode::MakeAggregate | Opcode::CheckedBinOp
                    )
                        && let Some((half_sz, full_int_ty, half_int_ty, shift_bits)) =
                            subword_split_params(func, si, off, val_ty, rec.aux)
                    {
                        let full_v = if val_ty == full_int_ty {
                            val_id
                        } else {
                            let ckind = if func.scalar_int_info(val_ty).is_some() {
                                CastKind::IntToInt
                            } else {
                                CastKind::Transmute
                            };
                            let fv = func.alloc_inst(
                                InstRec::new(
                                    Opcode::Cast,
                                    AliasDomain::NONE,
                                    kfrc_cfg_ir::ir::encode_cast(ckind),
                                    val_id.0,
                                    0,
                                ),
                                full_int_ty,
                                ValueFact::Unknown,
                            );
                            new_insts.push(fv);
                            fv
                        };
                        let lo = func.alloc_inst(
                            InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                full_v.0,
                                0,
                            ),
                            half_int_ty,
                            ValueFact::Unknown,
                        );
                        let scid = func.add_const(ConstData::Scalar(shift_bits));
                        let sh_c = func.alloc_inst(
                            InstRec::new(Opcode::Const, AliasDomain::NONE, scid.0, 0, 0),
                            full_int_ty,
                            ValueFact::Const(shift_bits as u64),
                        );
                        let hi_full = func.alloc_inst(
                            InstRec::new(
                                Opcode::BinOp,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_binop(BinaryOp::Shr),
                                full_v.0,
                                sh_c.0,
                            ),
                            full_int_ty,
                            ValueFact::Unknown,
                        );
                        let hi = func.alloc_inst(
                            InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                hi_full.0,
                                0,
                            ),
                            half_int_ty,
                            ValueFact::Unknown,
                        );
                        let s0 = func.alloc_inst(
                            InstRec::new(Opcode::Store, rec.alias, rec.aux, rec.a, lo.0),
                            half_int_ty,
                            ValueFact::Unknown,
                        );
                        let s1 = func.alloc_inst(
                            InstRec::new(Opcode::Store, rec.alias, rec.aux + half_sz, rec.a, hi.0),
                            half_int_ty,
                            ValueFact::Unknown,
                        );
                        func.inst_table.get_mut(v).mark_dead();
                        new_insts.extend([lo, sh_c, hi_full, hi, s0, s1]);
                        block_modified = true;
                        iter_changed = true;
                        continue;
                    }
                }
                if rec.op == Opcode::Load
                    && let Some((si, base_off)) = exact_slot_off[rec.a as usize]
                    && let Some(off) = base_off.checked_add(rec.aux)
                {
                    let load_ty = func.ty(v);
                    if is_aggregate_word_pair(func, load_ty)
                        && slot_acc[si]
                            .iter()
                            .any(|&(o, s, _)| s <= 8 && o < off + 16 && o + s > off)
                    {
                        let w0 = func.alloc_inst(
                            InstRec::new(Opcode::Load, rec.alias, rec.aux, rec.a, 0),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        let w1 = func.alloc_inst(
                            InstRec::new(Opcode::Load, rec.alias, rec.aux + 8, rec.a, 0),
                            u64_ty,
                            ValueFact::Unknown,
                        );
                        func.insts_mut()[v.index()] =
                            InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, w0.0, w1.0);
                        new_insts.push(w0);
                        new_insts.push(w1);
                        new_insts.push(v);
                        block_modified = true;
                        iter_changed = true;
                        continue;
                    }
                    if !rec.is_pinned()
                        && let Some((half_sz, full_int_ty, half_int_ty, shift_bits)) =
                            subword_split_params(func, si, off, load_ty, rec.aux)
                    {
                        let b0 = func.alloc_inst(
                            InstRec::new(Opcode::Load, rec.alias, rec.aux, rec.a, 0),
                            half_int_ty,
                            ValueFact::Unknown,
                        );
                        let b1 = func.alloc_inst(
                            InstRec::new(Opcode::Load, rec.alias, rec.aux + half_sz, rec.a, 0),
                            half_int_ty,
                            ValueFact::Unknown,
                        );
                        let lo = func.alloc_inst(
                            InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                b0.0,
                                0,
                            ),
                            full_int_ty,
                            ValueFact::Unknown,
                        );
                        let hi0 = func.alloc_inst(
                            InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                b1.0,
                                0,
                            ),
                            full_int_ty,
                            ValueFact::Unknown,
                        );
                        let scid = func.add_const(ConstData::Scalar(shift_bits));
                        let sh_c = func.alloc_inst(
                            InstRec::new(Opcode::Const, AliasDomain::NONE, scid.0, 0, 0),
                            full_int_ty,
                            ValueFact::Const(shift_bits as u64),
                        );
                        let hi = func.alloc_inst(
                            InstRec::new(
                                Opcode::BinOp,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_binop(BinaryOp::Shl),
                                hi0.0,
                                sh_c.0,
                            ),
                            full_int_ty,
                            ValueFact::Unknown,
                        );
                        new_insts.extend([b0, b1, lo, hi0, sh_c, hi]);
                        if load_ty == full_int_ty {
                            func.insts_mut()[v.index()] = InstRec::new(
                                Opcode::BinOp,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_binop(BinaryOp::BitOr),
                                lo.0,
                                hi.0,
                            );
                        } else {
                            let packed = func.alloc_inst(
                                InstRec::new(
                                    Opcode::BinOp,
                                    AliasDomain::NONE,
                                    kfrc_cfg_ir::ir::encode_binop(BinaryOp::BitOr),
                                    lo.0,
                                    hi.0,
                                ),
                                full_int_ty,
                                ValueFact::Unknown,
                            );
                            let ckind = if func.scalar_int_info(load_ty).is_some() {
                                CastKind::IntToInt
                            } else {
                                CastKind::Transmute
                            };
                            new_insts.push(packed);
                            func.insts_mut()[v.index()] = InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(ckind),
                                packed.0,
                                0,
                            );
                        }
                        new_insts.push(v);
                        block_modified = true;
                        iter_changed = true;
                        continue;
                    }
                }

                // 2) Constant-size `CopyBytes` Splitting SROA (only on non-cold blocks, <= 32B,
                //    when at least one side is a promotable local slot — avoiding `.text` bloat
                //    on large escaped/sret error structs!).
                if rec.op == Opcode::CopyBytes && rec.b >= 3 && !func.blocks[bb.index()].is_cold {
                    let args = func.extra_slice(rec.a, rec.b);
                    let dst = ValueId(args[0]);
                    let src = ValueId(args[1]);
                    let count = ValueId(args[2]);
                    let total_opt = const_scalar_of(func, count)
                        .and_then(|c| c.checked_mul(u64::from(rec.aux)));
                    if let Some(total_u64) = total_opt
                        && total_u64 >= 1
                        && total_u64 <= 256
                    {
                        let total = total_u64 as u32;
                        let dst_slot = exact_slot_off[dst.index()];
                        let src_slot = exact_slot_off[src.index()];
                        let dst_promotable =
                            dst_slot.is_some_and(|(si, _)| !slot_non_promotable[si]);
                        let src_promotable =
                            src_slot.is_some_and(|(si, _)| !slot_non_promotable[si]);
                        // Preserve the original read and write points. The external
                        // addresses may overlap or change contents between copies.
                        let snapshot = dst_slot.or(src_slot).and_then(|(si, _)| snapshots.get(&si));
                        let gather = |slot_opt: Option<(usize, u32)>| -> Vec<(u32, u32, TyId)> {
                            let mut out = Vec::new();
                            if let Some((si, base)) = slot_opt {
                                if let Some(&ty) = snapshot {
                                    return vec![(0, total, ty)];
                                }
                                for &(o, s, ty) in &slot_acc[si] {
                                    if o >= base && o.saturating_add(s) <= base + total {
                                        let rel = o - base;
                                        if !out.iter().any(|&(ro, rs, _)| ro == rel && rs == s) {
                                            out.push((rel, s, ty));
                                        }
                                    }
                                }
                                if out.is_empty() && base == 0 && slot_is_pure_simd_agg[si] {
                                    let mut leaves = Vec::new();
                                    if collect_pure_simd_leaves(func, func.slots[si].ty, 0, 0, &mut leaves)
                                        && leaves.iter().all(|&(o, s, _)| o.saturating_add(s) <= total)
                                    {
                                        out = leaves;
                                    }
                                }
                                if out.is_empty()
                                    && base == 0
                                    && allow_copy_field_align
                                    && matches!(total, 3 | 5 | 6 | 7)
                                    && !matches!(
                                        func.types.shape(func.slots[si].ty),
                                        TypeShape::Array { .. }
                                            | TypeShape::Int { .. }
                                            | TypeShape::Simd { .. }
                                    )
                                {
                                    let sty = func.slots[si].ty;
                                    if let Some(el) = func.types.enum_layout(sty)
                                        && let Some(tag) = el.tag
                                        && let Some(tsa) = func.types.size_align(tag.ty)
                                        && let Ok(toff) = u32::try_from(tag.offset)
                                        && let Ok(tsz) = u32::try_from(tsa.size)
                                        && matches!(tsz, 1 | 2 | 4 | 8)
                                        && toff.checked_add(tsz).is_some_and(|e| e <= total)
                                    {
                                        out.push((toff, tsz, tag.ty));
                                    } else if !func.types.is_union(sty)
                                        && let Some(agg) = func.types.aggregate(sty)
                                        && (2..=8).contains(&agg.fields.len())
                                    {
                                        let mut field_seeds = Vec::with_capacity(agg.fields.len());
                                        for f in &agg.fields {
                                            if let Some(fsa) = func.types.size_align(f.ty)
                                                && let Ok(foff) = u32::try_from(f.offset)
                                                && let Ok(fsz) = u32::try_from(fsa.size)
                                                && matches!(fsz, 1 | 2 | 4 | 8)
                                                && foff.checked_add(fsz).is_some_and(|e| e <= total)
                                            {
                                                field_seeds.push((foff, fsz, f.ty));
                                            }
                                        }
                                        if !field_seeds.is_empty() && is_disjoint(&field_seeds) {
                                            out = field_seeds;
                                        }
                                    }
                                }
                            }
                            out
                        };
                        let src_rel = gather(src_slot);
                        let dst_rel = gather(dst_slot);
                        let pure_simd_only = |v: &[(u32, u32, TyId)]| -> bool {
                            !v.is_empty()
                                && v.len() <= 16
                                && v.iter().all(|&(_, s, ty)| {
                                    func.vec_width_bits(ty).is_some() && matches!(s, 16 | 32 | 64)
                                })
                                && v.iter().map(|&(_, s, _)| s).sum::<u32>() == total
                        };
                        let is_pure_simd_copy = (dst_promotable || src_promotable)
                            && (pure_simd_only(&src_rel) || pure_simd_only(&dst_rel));
                        let any_promotable = if is_pure_simd_copy {
                            true
                        } else if total <= 32 {
                            dst_promotable || src_promotable
                        } else if total <= 64 {
                            // For 33..=64B structs (e.g. `ChunksExact` = 40B, `Split` = 40B,
                            // `Version` = 48B), split when BOTH sides are unescaped promotable
                            // local slots and either `<= 48B` or multi-field (`>= 2` accessed
                            // fields on `src`), leaving sparse 64B narrow-copy structs to `memcpyopt`.
                            dst_promotable
                                && src_promotable
                                && (total <= 48
                                    || src_slot.is_some_and(|(si, _)| slot_acc[si].len() >= 2))
                        } else {
                            false
                        };
                        if any_promotable {
                            let plan_seeds: Option<Vec<(u32, u32, TyId)>> = match (!src_rel.is_empty(), !dst_rel.is_empty()) {
                                (true, true) => {
                                    let mut union = src_rel.clone();
                                    for &(ro, rs, ty) in &dst_rel {
                                        if !union
                                            .iter()
                                            .any(|&(uo, us, _)| uo == ro && us == rs)
                                        {
                                            union.push((ro, rs, ty));
                                        }
                                    }
                                    if is_disjoint(&union) {
                                        Some(union)
                                    } else if is_disjoint(&src_rel) && is_disjoint(&dst_rel) {
                                        if dst_rel.len() > src_rel.len() {
                                            Some(dst_rel)
                                        } else {
                                            Some(src_rel)
                                        }
                                    } else if is_disjoint(&src_rel) {
                                        Some(src_rel)
                                    } else if is_disjoint(&dst_rel) {
                                        Some(dst_rel)
                                    } else {
                                        None
                                    }
                                }
                                (true, false) if is_disjoint(&src_rel) => Some(src_rel),
                                (false, true) if is_disjoint(&dst_rel) => Some(dst_rel),
                                (false, false)
                                    if !guided_only
                                        && src_slot.is_some()
                                        && dst_slot.is_some()
                                        && total <= 32 =>
                                {
                                    Some(Vec::new())
                                }
                                _ => None,
                            };

                            if let Some(seeds) = plan_seeds {
                                // Split raw copies to expose fields that can actually be
                                // promoted. When most bytes have no field uses, filling a
                                // tag-adjacent gap with misaligned words can cost more than
                                // moving the whole aggregate in two or more 16-byte chunks.
                                // Keep small returns and densely used field layouts eligible.
                                let field_bytes: u32 = seeds.iter().map(|&(_, width, _)| width).sum();
                                let compound_align_target = |slot_opt: Option<(usize, u32)>,
                                                             promotable: bool|
                                 -> u32 {
                                    if !promotable {
                                        return 0;
                                    }
                                    let Some((si, base)) = slot_opt else {
                                        return 0;
                                    };
                                    if base != 0
                                        || matches!(
                                            func.types.shape(func.slots[si].ty),
                                            TypeShape::Array { .. }
                                                | TypeShape::Int { .. }
                                                | TypeShape::Simd { .. }
                                        )
                                    {
                                        return 0;
                                    }
                                    if func.slots[si].align >= 8 {
                                        8
                                    } else if allow_copy_field_align
                                        && func.slots[si].align >= 4
                                        && !seeds.is_empty()
                                        && total.is_multiple_of(4)
                                    {
                                        4
                                    } else {
                                        0
                                    }
                                };
                                let align_pad_target = compound_align_target(dst_slot, dst_promotable)
                                    .max(compound_align_target(src_slot, src_promotable));
                                let plan = fill_gaps(seeds, total, align_pad_target);
                                if total >= 2 * 16
                                    && field_bytes <= total / 2
                                    && (plan.len() > (total / 8) as usize + 1
                                        || plan.iter().any(|&(off, width, _)| {
                                            width >= 4 && !off.is_multiple_of(width)
                                        }))
                                {
                                    new_insts.push(v);
                                    continue;
                                }
                                let src_alias = src_slot.map_or(AliasDomain::SHARED_UNKNOWN, |(si, _)| {
                                    func.slots[si].alias
                                });
                                let dst_alias = dst_slot.map_or(AliasDomain::SHARED_UNKNOWN, |(si, _)| {
                                    func.slots[si].alias
                                });
                                // `CopyBytes` is an untyped byte-for-byte copy (often copying
                                // enums/unions such as `FlagValue { Switch(bool), Value(OsString) }`
                                // where one variant has `bool`/`&T` at the same offset another
                                // variant has a raw pointer or integer!). Always copy chunks using
                                // raw validity-free types (`u8`/`u16`/`u32`/`u64`, preserving only
                                // `f32`/`f64` and Bank-1 `TypeShape::Simd`) so sub-word forwarding
                                // NEVER masks `ptr & 1` via `bool` or splits SIMD vectors!
                                let mut raw_plan: Vec<(u32, u32, TyId)> =
                                    Vec::with_capacity(plan.len() + 2);
                                for &(rel_o, sz, chunk_ty) in &plan {
                                    if snapshot.is_some() || func.vec_width_bits(chunk_ty).is_some() {
                                        raw_plan.push((rel_o, sz, chunk_ty));
                                        continue;
                                    }
                                    let is_f32 = matches!(
                                        func.types.shape(chunk_ty),
                                        TypeShape::Float { bits: 32 }
                                    );
                                    let is_f64 = matches!(
                                        func.types.shape(chunk_ty),
                                        TypeShape::Float { bits: 64 }
                                    );
                                    match sz {
                                        1 => raw_plan.push((rel_o, 1, u8_ty)),
                                        2 => raw_plan.push((rel_o, 2, u16_ty)),
                                        4 => raw_plan.push((
                                            rel_o,
                                            4,
                                            if is_f32 { chunk_ty } else { u32_ty },
                                        )),
                                        8 => raw_plan.push((
                                            rel_o,
                                            8,
                                            if is_f64 { chunk_ty } else { u64_ty },
                                        )),
                                        16 if !func.types.vector_layout(chunk_ty).is_some()
                                            && (matches!(
                                                func.types.shape(chunk_ty),
                                                TypeShape::Reference { .. }
                                            ) || func.types.enum_layout(chunk_ty).is_some()) =>
                                        {
                                            raw_plan.push((rel_o, 8, u64_ty));
                                            raw_plan.push((rel_o + 8, 8, u64_ty));
                                        }
                                        _ => raw_plan.push((rel_o, sz, chunk_ty)),
                                    }
                                }
                                // Emit ALL loads before ALL stores (safe even if src/dst ever alias!).
                                let mut loaded: Vec<(u32, ValueId, TyId)> =
                                    Vec::with_capacity(raw_plan.len());
                                for &(rel_o, _, chunk_ty) in &raw_plan {
                                    let lv = func.alloc_inst(
                                        InstRec::new(Opcode::Load, src_alias, rel_o, src.0, 0),
                                        chunk_ty,
                                        ValueFact::Unknown,
                                    );
                                    new_insts.push(lv);
                                    loaded.push((rel_o, lv, chunk_ty));
                                }
                                for (rel_o, lv, chunk_ty) in loaded {
                                    let sv = func.alloc_inst(
                                        InstRec::new(Opcode::Store, dst_alias, rel_o, dst.0, lv.0),
                                        chunk_ty,
                                        ValueFact::Unknown,
                                    );
                                    new_insts.push(sv);
                                }
                                func.inst_table.get_mut(v).mark_dead();
                                stats.dead_insts_removed += 1;
                                block_modified = true;
                                iter_changed = true;
                                continue;
                            }
                        }
                    }
                }

                new_insts.push(v);
            }

            if block_modified {
                std::mem::swap(&mut func.blocks[bb.index()].insts, &mut new_insts);
            }
        }

        changed_any |= iter_changed;
        // At a fixed point only the unguided CopyBytes fallback can differ.
        if !guided_only || (!iter_changed && copy_blocks.is_empty()) {
            break;
        }
        if iter_changed {
            guided_left -= 1;
        } else {
            // No instruction changed, so all slot facts still hold. Only
            // blocks with a potential fallback copy need a final visit.
            unchanged = Some(analysis);
            guided_left = 0;
        }
    }
    changed_any
}

// A raw pointer formation emits an Escape even when the only use is
// the following full-width store into the same local. All pointer users
// are also checked by the slot walk. Never ignore a standalone marker.
fn private_raw_store(f: &Function, addr: u32, tail: &[ValueId]) -> bool {
    let [cast, store, ..] = *tail else { return false };
    let ptr = f.inst(cast);
    let st = f.inst(store);
    ptr.op == Opcode::Cast && decode_cast(ptr.aux) == CastKind::PtrToPtr
        && ptr.a == addr && !ptr.is_dead() && !ptr.is_pinned() && ptr.uses == 1
        && matches!(f.types.shape(f.ty(cast)), TypeShape::RawPointer { .. })
        && st.op == Opcode::Store && st.a == cast.0 && st.aux == 0 && !st.is_dead()
}

/// The publishing block must be outside every cycle. A branch may also
/// reach earlier accesses without a backedge to this block, so loop depth
/// or layout order alone cannot prove that the memory version is final.
fn is_last_slot_use(
    func: &Function,
    si: usize,
    publish: BlockId,
    inst: ValueId,
    origins: &[Option<usize>],
    mut accesses: impl Iterator<Item = BlockId>,
) -> bool {
    let mut seen = vec![false; func.blocks.len()];
    let mut work = vec![publish];
    while let Some(bb) = work.pop() {
        if seen[bb.index()] {
            if bb == publish {
                return false;
            }
            continue;
        }
        seen[bb.index()] = true;
        func.blocks[bb.index()].term.for_each_target(|t| work.push(t.block));
    }
    if accesses.any(|b| seen[b.index()]) {
        return false;
    }
    // Keep a single, uninterrupted lifetime through the new store. Explicit
    // escape markers may describe uses not visible in the ordinary def-use graph.
    for (bi, block) in func.blocks.iter().enumerate() {
        let mut published = seen[bi] && bi != publish.index();
        for (pos, &v) in block.insts.iter().enumerate() {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            if (rec.op == Opcode::Escape && origins.get(rec.a as usize) == Some(&Some(si))
                && !(func.inst(inst).op == Opcode::Call && !published
                    && private_raw_store(func, rec.a, &block.insts[pos + 1..])))
                || (rec.op == Opcode::StorageDead && rec.aux == si as u32 && !published)
                || (rec.op == Opcode::StorageLive && rec.aux == si as u32 && bi == publish.index())
            {
                return false;
            }
            published |= v == inst;
        }
    }
    true
}

pub(super) fn promote_local_slots_once(func: &mut Function, stats: &mut ForwardStats) -> bool {
    let n_slots = func.slots.len();
    let (dom, preds) = DomTree::build_with_predecessors(func);
    let mut in_rpo = vec![false; func.blocks.len()];
    // A freshly rebuilt forward graph inherits block depths but does not
    // refresh the function-level loop flag until after this pass.
    let mut has_loop = false;
    for &bb in &dom.rpo {
        in_rpo[bb.index()] = true;
        has_loop |= func.blocks[bb.index()].loop_depth != 0;
    }
    let mut promoted_any = false;

    // Track exact `(slot_idx, const_byte_off)` through `SlotAddr`, `Copy`, `PtrToPtr`, and `FieldAddr`!
    // C7: Also track `strict_field_ref` (true ONLY for clean `&s.field` chains that never crossed
    // `Cast(Transmute)` or non-`Reference` `Cast(PtrToPtr)`) so Field-Level Partial SROA never
    // trusts provenance across raw/transmuted pointers!
    let mut exact_slot_off: Vec<Option<(usize, u32)>> = vec![None; func.num_insts()];
    let mut any_slot_ptr: Vec<Option<usize>> = vec![None; func.num_insts()];
    let mut strict_field_ref: Vec<bool> = vec![false; func.num_insts()];
    for &bb in &dom.rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        exact_slot_off[v.index()] = Some((si, 0));
                        any_slot_ptr[v.index()] = Some(si);
                        strict_field_ref[v.index()] = true;
                    }
                }
                Opcode::Copy => {
                    exact_slot_off[v.index()] = exact_slot_off[rec.a as usize];
                    any_slot_ptr[v.index()] = any_slot_ptr[rec.a as usize];
                    strict_field_ref[v.index()] = strict_field_ref[rec.a as usize];
                }
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    exact_slot_off[v.index()] = exact_slot_off[rec.a as usize];
                    any_slot_ptr[v.index()] = any_slot_ptr[rec.a as usize];
                    // C7: Never propagate `strict_field_ref` through `Cast(Transmute)` or raw
                    // pointer casts; only preserve across pure `&mut T -> &T` reference reborrows.
                    if decode_cast(rec.aux) == CastKind::PtrToPtr
                        && strict_field_ref[rec.a as usize]
                        && matches!(
                            func.types.shape(func.ty(ValueId(rec.a))),
                            TypeShape::Reference { .. }
                        )
                        && matches!(func.types.shape(func.ty(v)), TypeShape::Reference { .. })
                    {
                        strict_field_ref[v.index()] = true;
                    }
                }
                Opcode::MakeAggregate if rec.b == 1 => {
                    let f0 = ValueId(func.extra_slice(rec.a, rec.b)[0]);
                    if func.types.size_align(func.ty(v)).map(|s| s.size)
                        == func.types.size_align(func.ty(f0)).map(|s| s.size)
                    {
                        exact_slot_off[v.index()] = exact_slot_off[f0.index()];
                        any_slot_ptr[v.index()] = any_slot_ptr[f0.index()];
                    }
                }
                Opcode::Field if rec.aux == 0 => {
                    let base = ValueId(rec.a);
                    if func.types.size_align(func.ty(v)).map(|s| s.size)
                        == func.types.size_align(func.ty(base)).map(|s| s.size)
                    {
                        exact_slot_off[v.index()] = exact_slot_off[base.index()];
                        any_slot_ptr[v.index()] = any_slot_ptr[base.index()];
                    }
                }
                Opcode::FieldAddr => {
                    any_slot_ptr[v.index()] = any_slot_ptr[rec.a as usize];
                    if let Some((si, base_off)) = exact_slot_off[rec.a as usize]
                        && let Some(off) = base_off.checked_add(rec.aux)
                    {
                        exact_slot_off[v.index()] = Some((si, off));
                        strict_field_ref[v.index()] = strict_field_ref[rec.a as usize];
                    }
                }
                Opcode::IndexAddr => {
                    any_slot_ptr[v.index()] = any_slot_ptr[rec.a as usize];
                    if let Some((si, base_off)) = exact_slot_off[rec.a as usize]
                        && let Some(idx) = const_scalar_of(func, ValueId(rec.b))
                        && let Some(delta) = idx.checked_mul(u64::from(rec.aux))
                        && let Ok(delta32) = u32::try_from(delta)
                        && let Some(off) = base_off.checked_add(delta32)
                    {
                        exact_slot_off[v.index()] = Some((si, off));
                        strict_field_ref[v.index()] = strict_field_ref[rec.a as usize];
                    }
                }
                _ => {}
            }
        }
    }

    let mut ineligible = vec![false; n_slots];
    // Wave E2 Field-Level Partial SROA: tracks escaped typed sub-field `(off, size)` intervals
    // (from `&s.field` / `&mut s.field` at `off > 0`) so unescaped disjoint sibling fields
    // still promote to SSA registers!
    let mut escaped_ranges: Vec<Vec<(u32, u32)>> = vec![Vec::new(); n_slots];
    // Wave E2 Cold-Branch Materialization (Lightweight PEA): tracks cold-only escape blocks
    // where a slot escapes ONLY on cold error/panic branches so hot paths stay register-resident!
    let mut cold_escape_blocks: Vec<Vec<BlockId>> = vec![Vec::new(); n_slots];
    // A final store of &slot or a call taking &slot can consume an SSA value:
    // keep the original slot addressable, but materialize it only at publication.
    let allow_late = !PassEnv::get().is_disabled("sroa_late_escape");
    let late_call = allow_late && has_loop && !PassEnv::get().is_disabled("sroa_final_call");
    let mut publish = HashMap::default();
    for (si, s) in func.slots.iter().enumerate() {
        if s.is_indirect_ret || func.is_slot_retired(SlotId(si as u32)) || s.size == 0 {
            ineligible[si] = true;
        }
    }
    let typed_ref_pointee_size = |func: &Function, ty: TyId| -> Option<u32> {
        if let TypeShape::Reference { pointee, .. } = func.types.shape(ty)
            && let Some(sa) = func.types.size_align(*pointee)
            && sa.size > 0
            && sa.size <= u32::MAX as u64
        {
            Some(sa.size as u32)
        } else {
            None
        }
    };
    // `(bb, inst, val, pos, byte_off, byte_size)`
    let mut stores_of_slot: Vec<Vec<(BlockId, ValueId, ValueId, usize, u32, u32)>> =
        vec![Vec::new(); n_slots];
    // `(bb, inst, pos, byte_off, byte_size)`
    let mut loads_of_slot: Vec<Vec<(BlockId, ValueId, usize, u32, u32)>> =
        vec![Vec::new(); n_slots];
    // Wave 1-B: Track `StorageLive(si)` positions per slot so undef-safe field SROA
    // stops backward `live_in` propagation at fresh loop-iteration lifetimes (e.g.
    // `Option<u8>` in `for j in 0..32u8`) without injecting phantom loop-header phis!
    let mut storage_lives_of_slot: Vec<Vec<(BlockId, usize)>> = vec![Vec::new(); n_slots];

    for &bb in &dom.rpo {
        let block = &func.blocks[bb.index()];
        if let Terminator::Return(Some(rv)) = block.term
            && let Some(si) = any_slot_ptr[rv.index()]
        {
            ineligible[si] = true;
        }
        block.term.for_each_target(|t| {
            for &arg in func.edge_arg_slice(t.args) {
                if let Some(si) = any_slot_ptr[arg.index()] {
                    ineligible[si] = true;
                }
            }
        });
        for (pos, &v) in block.insts.iter().enumerate() {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr | Opcode::Copy | Opcode::FieldAddr | Opcode::Escape => {}
                Opcode::StorageLive => {
                    if (rec.aux as usize) < n_slots {
                        storage_lives_of_slot[rec.aux as usize].push((bb, pos));
                    }
                }
                Opcode::StorageDead => {}
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) => {}
                Opcode::MakeAggregate
                    if rec.b == 1 && {
                        let f0 = ValueId(func.extra_slice(rec.a, rec.b)[0]);
                        func.types.size_align(func.ty(v)).map(|s| s.size)
                            == func.types.size_align(func.ty(f0)).map(|s| s.size)
                    } => {}
                Opcode::Field
                    if rec.aux == 0
                        && func.types.size_align(func.ty(v)).map(|s| s.size)
                            == func.types.size_align(func.ty(ValueId(rec.a))).map(|s| s.size) => {}
                Opcode::IndexAddr => {
                    if exact_slot_off[v.index()].is_none()
                        && let Some(si) = any_slot_ptr[rec.a as usize]
                    {
                        ineligible[si] = true;
                    }
                }
                Opcode::Store => {
                    if let Some(si) = any_slot_ptr[rec.b as usize] {
                        if !allow_late
                            || exact_slot_off[rec.b as usize] != Some((si, 0))
                            || !matches!(func.types.shape(func.slots[si].ty), TypeShape::Int { .. })
                            || publish.insert(si, (bb, v)).is_some()
                        {
                            ineligible[si] = true;
                        }
                    }
                    if let Some((si, base_off)) = exact_slot_off[rec.a as usize] {
                        // `exact_slot_off[rec.a]` already proves the store targets unescaped local
                        // slot `si` at a constant offset; even if an inlined `&mut self` method
                        // left `rec.alias == AliasDomain::SHARED_UNKNOWN`, slot `si` can still be
                        // promoted whenever no pointer to `si` escaped anywhere in the function.
                        if let Some(off) = base_off.checked_add(rec.aux) {
                            let sz = func
                                .types
                                .size_align(func.ty(ValueId(rec.b)))
                                .map_or(8, |sa| sa.size.max(1) as u32);
                            stores_of_slot[si].push((bb, v, ValueId(rec.b), pos, off, sz));
                        } else {
                            ineligible[si] = true;
                        }
                    } else if let Some(si) = any_slot_ptr[rec.a as usize] {
                        ineligible[si] = true;
                    }
                }
                Opcode::Load => {
                    if let Some((si, base_off)) = exact_slot_off[rec.a as usize] {
                        if let Some(off) = base_off.checked_add(rec.aux) {
                            let sz = func
                                .types
                                .size_align(func.ty(v))
                                .map_or(8, |sa| sa.size.max(1) as u32);
                            loads_of_slot[si].push((bb, v, pos, off, sz));
                        } else {
                            ineligible[si] = true;
                        }
                    } else if let Some(si) = any_slot_ptr[rec.a as usize] {
                        ineligible[si] = true;
                    }
                }
                _ => {
                    let is_cold_blk = block.is_cold;
                    let is_call = rec.op == Opcode::Call;
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < any_slot_ptr.len()
                            && let Some(si) = any_slot_ptr[op.index()]
                        {
                            if is_call
                                && strict_field_ref[op.index()]
                                && func.types.is_freeze(func.slots[si].ty)
                                && let Some((esi, off)) = exact_slot_off[op.index()]
                                && esi == si
                                && off > 0
                                && let Some(psz) = typed_ref_pointee_size(func, func.ty(op))
                                && off.saturating_add(psz) <= func.slots[si].size
                            {
                                // Rust `&s.field` / `&mut s.field` provenance covers only `[off, off+psz)`:
                                // keep sibling fields eligible for Field-Level Partial SROA!
                                if !escaped_ranges[si].contains(&(off, psz)) {
                                    escaped_ranges[si].push((off, psz));
                                }
                            } else if late_call && is_call && !is_cold_blk
                                && !ineligible[si] && block.loop_depth == 0
                                && matches!(func.slots[si].size, 1 | 2 | 4 | 8)
                                && func.inst(op).op == Opcode::SlotAddr
                            {
                                if publish.insert(si, (bb, v)).is_some() {
                                    ineligible[si] = true;
                                }
                            } else if is_cold_blk {
                                if !cold_escape_blocks[si].contains(&bb) {
                                    cold_escape_blocks[si].push(bb);
                                }
                            } else {
                                ineligible[si] = true;
                            }
                        }
                    });
                }
            }
        }
    }

    let mut subword_plans = HashMap::default();
    for si in 0..n_slots {
        if ineligible[si] {
            continue;
        }
        let has_field_escapes = !escaped_ranges[si].is_empty();
        let has_cold_escapes = !cold_escape_blocks[si].is_empty();
        let publication = publish.get(&si).copied();
        if let Some((bb, inst)) = publication {
            let slot = &func.slots[si];
            let stores = &stores_of_slot[si];
            let loads = &loads_of_slot[si];
            // The object may be a newtype. Preserve its address and use
            // the actual integral access type throughout the SSA chain.
            let Some(&(_, _, first, ..)) = stores.first() else { continue };
            let word = func.ty(first);
            if func.inst(inst).op == Opcode::Call {
                if !matches!(func.types.shape(word), TypeShape::Int { .. })
                    || !func.types.size_align(word).is_some_and(|sa| sa.size == u64::from(slot.size))
                    || func.types.semantic().is_union(slot.ty)
                    || func.types.semantic().is_enum(slot.ty)
                {
                    continue;
                }
            } else if word != slot.ty {
                continue;
            }
            // Only whole, initialized integer words. Partial writes, another
            // escape, or an access reachable after publication would need
            // additional memory state. Require a loop to pay for the rewrite.
            if has_field_escapes || has_cold_escapes || !slot.alias.is_local()
                || !matches!(slot.size, 1 | 2 | 4 | 8)
                || stores.len() < 2 || loads.is_empty()
                || !stores.iter().any(|&(b, ..)| func.blocks[b.index()].loop_depth > 0)
                || stores.iter().any(|&(_, _, val, _, off, sz)| {
                    off != 0 || sz != slot.size || func.ty(val) != word
                })
                || loads.iter().any(|&(_, v, _, off, sz)| {
                    off != 0 || sz != slot.size || func.ty(v) != word || func.inst(v).is_pinned()
                })
                || !is_last_slot_use(func, si, bb, inst, &any_slot_ptr,
                    stores.iter().map(|s| s.0).chain(loads.iter().map(|l| l.0)))
            {
                continue;
            }
        }
        // Case 0: Unescaped dead slot (0 loads across all offsets!) -> kill all stores & zero slot!
        if loads_of_slot[si].is_empty() && !has_field_escapes && !has_cold_escapes {
            for &(_, s_inst, _, _, _, _) in &stores_of_slot[si] {
                func.insts_mut()[s_inst.index()].mark_dead();
                stats.dead_insts_removed += 1;
            }
            func.retire_slot(SlotId(si as u32));
            promoted_any = true;
            continue;
        }
        if stores_of_slot[si].is_empty() {
            continue;
        }

        // Collect all accessed `(offset, size)` sub-fields and verify pairwise disjointness!
        let mut fields: Vec<(u32, u32)> = Vec::new();
        for &(_, _, _, _, off, sz) in &stores_of_slot[si] {
            if !fields.contains(&(off, sz)) {
                fields.push((off, sz));
            }
        }
        for &(_, _, _, off, sz) in &loads_of_slot[si] {
            if !fields.contains(&(off, sz)) {
                fields.push((off, sz));
            }
        }
        let mut overlaps = false;
        for i in 0..fields.len() {
            for j in (i + 1)..fields.len() {
                let (o1, s1) = fields[i];
                let (o2, s2) = fields[j];
                if o1 < o2.saturating_add(s2) && o2 < o1.saturating_add(s1) {
                    overlaps = true;
                    break;
                }
            }
            if overlaps {
                break;
            }
        }
        if overlaps {
            if !has_field_escapes && !has_cold_escapes {
                subword::plan(func, &dom, si, &mut fields, &stores_of_slot[si], &loads_of_slot[si],
                              &storage_lives_of_slot[si], &mut subword_plans);
            }
            continue;
        }

        // For Cold-Branch Materialization (Lightweight PEA): verify every cold block touching
        // or escaping `si` is a direct cold-entry block (all reachable preds are non-cold) and
        // no store to `si` occurs inside any cold block!
        let cold_pea_entries: Option<Vec<BlockId>> = if has_cold_escapes {
            let mut cold_blks = cold_escape_blocks[si].clone();
            let mut cold_store = false;
            for &(s_bb, _, _, _, _, _) in &stores_of_slot[si] {
                if func.blocks[s_bb.index()].is_cold {
                    cold_store = true;
                    break;
                }
            }
            for &(l_bb, _, _, _, _) in &loads_of_slot[si] {
                if func.blocks[l_bb.index()].is_cold && !cold_blks.contains(&l_bb) {
                    cold_blks.push(l_bb);
                }
            }
            let all_direct_entries = !cold_store
                && cold_blks.iter().all(|&cb| {
                    let rpreds: Vec<BlockId> = preds[cb.index()]
                        .iter()
                        .copied()
                        .filter(|p| in_rpo[p.index()])
                        .collect();
                    !rpreds.is_empty() && rpreds.iter().all(|p| !func.blocks[p.index()].is_cold)
                });
            if all_direct_entries {
                Some(cold_blks)
            } else {
                continue;
            }
        } else {
            None
        };

        // Promote each disjoint `(off, sz)` field independently!
        let mut all_fields_promoted = !has_field_escapes && !has_cold_escapes && publication.is_none();
        for &(foff, fsz) in &fields {
            if escaped_ranges[si]
                .iter()
                .any(|&(eo, es)| foff < eo.saturating_add(es) && eo < foff.saturating_add(fsz))
            {
                all_fields_promoted = false;
                continue;
            }
            let fstores: Vec<(BlockId, ValueId, ValueId, usize)> = stores_of_slot[si]
                .iter()
                .filter(|x| x.4 == foff && x.5 == fsz)
                .map(|&(b, inst, sv, pos, _, _)| (b, inst, sv, pos))
                .collect();
            let floads: Vec<(BlockId, ValueId, usize)> = loads_of_slot[si]
                .iter()
                .filter(|x| x.3 == foff && x.4 == fsz)
                .map(|&(b, inst, pos, _, _)| (b, inst, pos))
                .collect();

            // A dominating store may supply the same bits viewed through a
            // different enum type. Keep that bitcast explicit; a Copy would
            // reuse the source enum's discriminant when the value is reduced.
            let mixed_enum = floads.iter().map(|&(_, l, _)| func.ty(l)).find(|&ty| func.types.semantic().is_enum(ty))
                .is_some_and(|ty| fstores.iter().any(|&(_, _, v, _)| func.ty(v) != ty)
                    || floads.iter().any(|&(_, l, _)| func.ty(l) != ty));
            // A nullable pointer can arrive as two different *scalar*
            // types, zero and a pointer. Carry a neutral word through SSA
            // and reinterpret it only at the original enum read. Never copy
            // a source enum's discriminant, or synthesize a missing word.
            let nullable_word = mixed_enum && fstores.len() > 1 && floads.len() == 1
                && !has_field_escapes && !has_cold_escapes && foff == 0 && fsz == 8
                && !PassEnv::get().is_disabled("sroa_niche_word")
                && {
                    let (join, load, _) = floads[0];
                    let ty = func.ty(load);
                    let slot = &func.slots[si];
                    let is_zero = |v: ValueId| {
                        matches!(func.types.shape(func.ty(v)), TypeShape::Int { signed: false, .. })
                            && func.inst(v).op == Opcode::Const && const_scalar_of(func, v) == Some(0)
                    };
                    slot.ty == ty && slot.size == 8 && !func.inst(load).is_pinned()
                        && func.types.enum_layout(ty).is_some_and(|layout| {
                            matches!(&layout.encoding, kfrc_body::TagEncoding::Niche {
                                untagged_variant, niche_variants, ..
                            } if niche_variants.start() == niche_variants.end()
                                && cfg_simplify::excludes_zero_word(func, ty, *untagged_variant))
                        })
                        && fstores.iter().any(|&(_, _, v, _)| is_zero(v))
                        && fstores.iter().all(|&(b, _, v, _)| {
                            matches!(func.blocks[b.index()].term, Terminator::Goto(t) if t.block == join)
                                && (is_zero(v) || matches!(func.types.shape(func.ty(v)),
                                    TypeShape::RawPointer { .. } | TypeShape::Reference { .. }))
                        })
                };
            if mixed_enum && !nullable_word && (cold_pea_entries.is_some() || fstores.len() != 1) {
                all_fields_promoted = false;
                continue;
            }

            if let Some(ref c_entries) = cold_pea_entries {
                // Lightweight Cold-Branch PEA: sink single dominating hot store into each
                // direct cold-entry block and forward all hot loads directly to `stored_val`!
                if fstores.len() == 1 {
                    let (s_bb, s_inst, stored_val, s_pos) = fstores[0];
                    let slot_ty = func.ty(stored_val);
                    let slot_layout = single_reg_layout(func, slot_ty);
                    let is_fat_ptr_16 = |ty: TyId| -> bool {
                        matches!(
                            func.types.shape(ty),
                            TypeShape::Reference { .. } | TypeShape::RawPointer { .. }
                        ) && func.types.size_align(ty).is_some_and(|sa| sa.size == 16)
                    };
                    let hot_loads: Vec<(BlockId, ValueId, usize)> = floads
                        .iter()
                        .copied()
                        .filter(|&(lb, _, _)| !func.blocks[lb.index()].is_cold)
                        .collect();
                    let compat = hot_loads.iter().all(|&(_, li, _)| {
                        let ty = func.ty(li);
                        ty == slot_ty
                            || (is_fat_ptr_16(slot_ty) && is_fat_ptr_16(ty))
                            || matches!(
                                (slot_layout, single_reg_layout(func, ty)),
                                (Some(l1), Some(l2)) if (l1.0 <= 8 || l1.2 == 2) && l1 == l2
                            )
                    });
                    let dom_all = compat
                        && hot_loads.iter().all(|&(l_bb, _, l_pos)| {
                            (l_bb == s_bb && s_pos < l_pos)
                                || (l_bb != s_bb && dom.dominates(s_bb, l_bb))
                        })
                        && c_entries.iter().all(|&cb| cb != s_bb && dom.dominates(s_bb, cb));
                    if dom_all {
                        let slot_ty_ptr = func.types.intern(
                            TypeShape::PlaceAddress {
                                pointee: func.slots[si].ty,
                            },
                            Some(kfrc_body::SizeAlign { size: 8, align: 8 }),
                        );
                        let unit_ty = func.types.intern(
                            TypeShape::Unit,
                            Some(kfrc_body::SizeAlign { size: 0, align: 1 }),
                        );
                        let s_alias = func.slots[si].alias;
                        for &(_, l_inst, _) in &hot_loads {
                            let alias = func.value_ptr_alias(stored_val);
                            func.insts_mut()[l_inst.index()] =
                                InstRec::new(Opcode::Copy, alias, 0, stored_val.0, 0);
                            func.facts_mut()[l_inst.index()] = func.fact(stored_val);
                            stats.loads_forwarded += 1;
                        }
                        for &cb in c_entries {
                            let sa_v = func.alloc_inst(
                                InstRec::new(Opcode::SlotAddr, s_alias, si as u32, 0, 0),
                                slot_ty_ptr,
                                ValueFact::NonNull,
                            );
                            let st_v = func.alloc_inst(
                                InstRec::new(Opcode::Store, s_alias, foff, sa_v.0, stored_val.0),
                                unit_ty,
                                ValueFact::Unknown,
                            );
                            let mut new_insts = Vec::with_capacity(func.blocks[cb.index()].insts.len() + 2);
                            new_insts.push(sa_v);
                            new_insts.push(st_v);
                            new_insts.extend_from_slice(&func.blocks[cb.index()].insts);
                            func.blocks[cb.index()].insts = new_insts;
                        }
                        func.insts_mut()[s_inst.index()].mark_dead();
                        promoted_any = true;
                    }
                }
                continue;
            }

            if floads.is_empty() {
                for &(_, s_inst, _, _) in &fstores {
                    func.insts_mut()[s_inst.index()].mark_dead();
                    stats.dead_insts_removed += 1;
                }
                continue;
            }
            if fstores.is_empty() {
                // Unescaped local slot field with zero writes anywhere in the function
                // (e.g. enum padding bytes exposed by 4B/8B sub-word SROA): raw integer
                // reads observe uninitialized stack bytes and legally fold to `0`.
                let can_zero_undef_int = !has_field_escapes
                    && !has_cold_escapes
                    && floads.iter().all(|&(_, l_inst, _)| {
                        !func.inst(l_inst).is_pinned()
                            && matches!(func.types.shape(func.ty(l_inst)), TypeShape::Int { .. })
                    });
                if can_zero_undef_int {
                    let c0 = func.add_const(ConstData::Scalar(0));
                    for &(_, l_inst, _) in &floads {
                        func.insts_mut()[l_inst.index()] =
                            InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0);
                        func.facts_mut()[l_inst.index()] = ValueFact::Const(0);
                        stats.loads_forwarded += 1;
                    }
                    promoted_any = true;
                } else {
                    all_fields_promoted = false;
                }
                continue;
            }

            let slot_ty = func.ty(fstores[0].2);
            let slot_layout = single_reg_layout(func, slot_ty);
            let is_fat_ptr_16 = |ty: TyId| -> bool {
                matches!(
                    func.types.shape(ty),
                    TypeShape::Reference { .. } | TypeShape::RawPointer { .. }
                ) && func.types.size_align(ty).is_some_and(|sa| sa.size == 16)
            };
            let allow_signedness_cast =
                !kfrc_cfg_ir::PassEnv::get().is_disabled("phi_three_way_cmp");
            let types_compatible = |ty: TyId| -> bool {
                if ty == slot_ty {
                    return true;
                }
                if is_fat_ptr_16(slot_ty) && is_fat_ptr_16(ty) {
                    // `*const [T]` / `*mut [T]` <-> `&[T]` / `&mut [T]` share identical
                    // 2-word `(data_ptr, metadata)` register-pair layout!
                    return true;
                }
                if let (Some(l1), Some(l2)) = (slot_layout, single_reg_layout(func, ty)) {
                    // Same-width Bank-1 `TypeShape::Simd` vectors (`l1.2 == 2`) are bit-compatible;
                    // for 2-word (> 8B) non-vector non-fat-ptr types require exact `ty == slot_ty`;
                    // for 1-word (<= 8B) types require exact `(size, signed, bank_tag)`.
                    (l1.0 <= 8 || l1.2 == 2) && l1 == l2
                } else {
                    false
                }
            };
            let load_compatible = |ty: TyId| -> bool {
                if types_compatible(ty) {
                    return true;
                }
                if allow_signedness_cast
                    && let (Some(l1), Some(l2)) = (slot_layout, single_reg_layout(func, ty))
                    && l1.2 == 0
                    && l2.2 == 0
                    && l1.0 == 1
                    && l2.0 == 1
                {
                    return true;
                }
                false
            };
            let all_compat = fstores.iter().all(|&(_, _, sv, _)| types_compatible(func.ty(sv)))
                && floads.iter().all(|&(_, li, _)| load_compatible(func.ty(li)));
            if !all_compat {
                all_fields_promoted = false;
                continue;
            }

            // Fast path: single dominating store -> direct `Copy(stored_val)`!
            if fstores.len() == 1 {
                let (s_bb, s_inst, stored_val, s_pos) = fstores[0];
                let all_dominated = floads.iter().all(|&(l_bb, _, l_pos)| {
                    (l_bb == s_bb && s_pos < l_pos) || (l_bb != s_bb && dom.dominates(s_bb, l_bb))
                });
                if all_dominated {
                    for &(_, l_inst, _) in &floads {
                        let needs_transmute = (mixed_enum && func.ty(l_inst) != func.ty(stored_val))
                            || (allow_signedness_cast
                                && single_reg_layout(func, func.ty(l_inst))
                                    != single_reg_layout(func, func.ty(stored_val)));
                        if needs_transmute {
                            func.insts_mut()[l_inst.index()] = InstRec::new(Opcode::Cast, AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::Transmute), stored_val.0, 0);
                            func.facts_mut()[l_inst.index()] = ValueFact::Unknown;
                        } else {
                            let alias = func.value_ptr_alias(stored_val);
                            func.insts_mut()[l_inst.index()] =
                                InstRec::new(Opcode::Copy, alias, 0, stored_val.0, 0);
                            func.facts_mut()[l_inst.index()] = func.fact(stored_val);
                        }
                        stats.loads_forwarded += 1;
                    }
                    func.insts_mut()[s_inst.index()].mark_dead();
                    promoted_any = true;
                    continue;
                }
            }

            if mixed_enum && !nullable_word {
                all_fields_promoted = false;
                continue;
            }

            // General path: multi-store single-register scalar/pointer field -> SSA BlockParams!
            if slot_layout.is_none() {
                all_fields_promoted = false;
                continue;
            }

            let n_blocks = func.blocks.len();
            let mut block_last_store: Vec<Option<ValueId>> = vec![None; n_blocks];
            let mut block_first_store_pos: Vec<Option<usize>> = vec![None; n_blocks];
            let mut block_last_store_pos: Vec<Option<usize>> = vec![None; n_blocks];
            for &(s_bb, _, sv, s_pos) in &fstores {
                block_last_store[s_bb.index()] = Some(sv);
                if block_first_store_pos[s_bb.index()].is_none() {
                    block_first_store_pos[s_bb.index()] = Some(s_pos);
                }
                block_last_store_pos[s_bb.index()] = Some(s_pos);
            }
            // Wave 1-B: For unescaped single-register scalar/vector local slots, `StorageLive(si)`
            // begins a fresh uninitialized lifetime (all fields become `undef`, soundly refined
            // to `Const(0)` of neutral raw integer type). Stopping backward `live_in` at
            // `StorageLive(si)` promotes loop-local `Option<u8>` / `Option<T>` payloads cleanly
            // without injecting loop-carried phis!
            let use_sl_kills = !has_field_escapes
                && !has_cold_escapes
                && !storage_lives_of_slot[si].is_empty()
                && matches!(
                    slot_layout,
                    Some((1 | 2 | 4 | 8, _, _) | (16 | 32 | 64, _, 2))
                );
            let mut block_last_sl_pos: Vec<Option<usize>> = vec![None; n_blocks];
            if use_sl_kills {
                for &(sl_bb, sl_pos) in &storage_lives_of_slot[si] {
                    block_last_sl_pos[sl_bb.index()] = Some(sl_pos);
                }
            }
            let block_exit_is_sl_undef: Vec<bool> = (0..n_blocks)
                .map(|bi| {
                    use_sl_kills
                        && match (block_last_sl_pos[bi], block_last_store_pos[bi]) {
                            (Some(sl), Some(st)) => sl > st,
                            (Some(_), None) => true,
                            _ => false,
                        }
                })
                .collect();
            let block_defines_exit = |bi: usize| -> bool {
                block_last_store[bi].is_some() || block_exit_is_sl_undef[bi]
            };

            let mut live_in = vec![false; n_blocks];
            let mut work = Vec::new();
            let mut used_sl_undef = false;
            if let Some((bb, _)) = publication {
                // Virtual load at block entry. is_last_slot_use excludes any
                // local writes in the publishing block itself.
                live_in[bb.index()] = true;
                work.push(bb);
            }
            for &(l_bb, _, l_pos) in &floads {
                let latest_store_before = fstores
                    .iter()
                    .filter(|&&(sb, _, _, sp)| sb == l_bb && sp < l_pos)
                    .map(|&(_, _, _, sp)| sp)
                    .max();
                let latest_sl_before = if use_sl_kills {
                    storage_lives_of_slot[si]
                        .iter()
                        .filter(|&&(slb, slp)| slb == l_bb && slp < l_pos)
                        .map(|&(_, slp)| slp)
                        .max()
                } else {
                    None
                };
                let dominated_in_bb = match (latest_store_before, latest_sl_before) {
                    (Some(_), None) => true,
                    (Some(st), Some(sl)) => {
                        if sl > st {
                            used_sl_undef = true;
                        }
                        true
                    }
                    (None, Some(_)) => {
                        used_sl_undef = true;
                        true
                    }
                    (None, None) => false,
                };
                if !dominated_in_bb && !live_in[l_bb.index()] {
                    live_in[l_bb.index()] = true;
                    work.push(l_bb);
                }
            }
            let mut uninit_risk = false;
            while let Some(bb) = work.pop() {
                if bb == BlockId(0) {
                    uninit_risk = true;
                    break;
                }
                for &p in &preds[bb.index()] {
                    if !in_rpo[p.index()] {
                        continue;
                    }
                    if block_exit_is_sl_undef[p.index()] {
                        used_sl_undef = true;
                    } else if !block_defines_exit(p.index()) && !live_in[p.index()] {
                        live_in[p.index()] = true;
                        work.push(p);
                    }
                }
            }

            let mut def_available = vec![true; n_blocks];
            def_available[0] = block_defines_exit(0);
            loop {
                let mut changed = false;
                for &bb in &dom.rpo {
                    if bb == BlockId(0) {
                        continue;
                    }
                    let avail = if block_defines_exit(bb.index()) {
                        true
                    } else {
                        let rpreds: Vec<BlockId> = preds[bb.index()]
                            .iter()
                            .copied()
                            .filter(|p| in_rpo[p.index()])
                            .collect();
                        !rpreds.is_empty() && rpreds.iter().all(|p| def_available[p.index()])
                    };
                    if def_available[bb.index()] != avail {
                        def_available[bb.index()] = avail;
                        changed = true;
                    }
                }
                if !changed {
                    break;
                }
            }
            let all_live_defined = !uninit_risk
                && (0..n_blocks).all(|b| {
                    if !live_in[b] {
                        return true;
                    }
                    let rpreds: Vec<BlockId> = preds[b]
                        .iter()
                        .copied()
                        .filter(|p| in_rpo[p.index()])
                        .collect();
                    !rpreds.is_empty() && rpreds.iter().all(|p| def_available[p.index()])
                });
            let live_in_count = live_in.iter().filter(|&&b| b).count();
            let live_in_hits_loop_header = (0..n_blocks).any(|bi| {
                live_in[bi]
                    && in_rpo[bi]
                    && preds[bi]
                        .iter()
                        .any(|&p| in_rpo[p.index()] && dom.rpo_pos[p.index()] >= dom.rpo_pos[bi])
            });
            let is_small_gpr_scalar = func.slots[si].size <= 16
                && matches!(slot_layout, Some((1 | 2 | 4 | 8, _, 0)));
            let sl_bounded_ok = all_live_defined
                && (!used_sl_undef
                    || is_small_gpr_scalar
                    || (live_in_count <= 3 && !live_in_hits_loop_header && !live_in[0]));
            if (publication.is_some() || nullable_word) && (!all_live_defined || used_sl_undef) {
                all_fields_promoted = false;
                continue;
            }
            let can_fill_undef = !has_field_escapes
                && !has_cold_escapes
                && (if is_small_gpr_scalar {
                    live_in_count <= 6
                } else {
                    matches!(
                        slot_layout,
                        Some((1 | 2 | 4 | 8, _, _) | (16 | 32 | 64, _, 2))
                    ) && live_in_count <= 3
                        && !live_in_hits_loop_header
                        && !live_in[0]
                });
            if !sl_bounded_ok && !can_fill_undef {
                all_fields_promoted = false;
                continue;
            }
            let needs_undef_zero = !all_live_defined || used_sl_undef;

            let uniform_stores = !needs_undef_zero
                && fstores.iter().all(|&(_, _, sv, _)| func.ty(sv) == slot_ty);
            let uniform_reads = floads.iter().all(|&(_, li, _)| func.ty(li) == slot_ty);
            // A raw word *read* does not invalidate the provenance of the values
            // stored on every incoming edge. Mixed writes or an undef predecessor
            // still require a neutral representation (e.g. the null niche of None).
            let written_nonzero = uniform_stores
                && !uniform_reads
                && slot_layout.is_some_and(|(size, _, bank)| size <= 8 && bank == 0)
                && !func.types.semantic().is_union(slot_ty)
                && (matches!(func.types.shape(slot_ty), TypeShape::Reference { .. })
                    || func.types.scalar_valid_range(slot_ty).is_some_and(|r| {
                        r.bits() <= 64 && r.start() > 0 && r.start() <= r.end()
                    }));
            let (phi_ty, bp_fact) = if written_nonzero {
                (slot_ty, ValueFact::NonNull)
            } else if uniform_stores && uniform_reads {
                (slot_ty, type_value_fact(func, slot_ty))
            } else if let Some((_, _, 1 | 2)) = slot_layout {
                (slot_ty, ValueFact::Unknown)
            } else if let Some((sz, signed, 0)) = slot_layout {
                let signed = if needs_undef_zero { false } else { signed };
                let neutral = match sz {
                    1 => func.types.intern(
                        TypeShape::Int {
                            width: kfrc_body::IntegerWidth::W8,
                            signed,
                        },
                        Some(kfrc_body::SizeAlign { size: 1, align: 1 }),
                    ),
                    2 => func.types.intern(
                        TypeShape::Int {
                            width: kfrc_body::IntegerWidth::W16,
                            signed,
                        },
                        Some(kfrc_body::SizeAlign { size: 2, align: 2 }),
                    ),
                    4 => func.types.intern(
                        TypeShape::Int {
                            width: kfrc_body::IntegerWidth::W32,
                            signed,
                        },
                        Some(kfrc_body::SizeAlign { size: 4, align: 4 }),
                    ),
                    8 => func.types.intern(
                        TypeShape::Int {
                            width: kfrc_body::IntegerWidth::W64,
                            signed,
                        },
                        Some(kfrc_body::SizeAlign { size: 8, align: 8 }),
                    ),
                    _ => slot_ty,
                };
                (neutral, ValueFact::Unknown)
            } else {
                // 16B fat pointer mixing `&[T]` and `*const [T]`: prefer raw pointer if present.
                let raw_fat = fstores
                    .iter()
                    .map(|&(_, _, sv, _)| func.ty(sv))
                    .chain(floads.iter().map(|&(_, li, _)| func.ty(li)))
                    .find(|&t| matches!(func.types.shape(t), TypeShape::RawPointer { .. }))
                    .unwrap_or(slot_ty);
                (raw_fat, ValueFact::Unknown)
            };
            let undef_zero: Option<ValueId> = if needs_undef_zero {
                let cid = func.consts.len() as u32;
                let (cdata, cfact) = if func.vec_width_bits(phi_ty).is_some() {
                    (ConstData::VecZero, ValueFact::Unknown)
                } else {
                    (ConstData::Scalar(0), ValueFact::Const(0))
                };
                func.consts.push(cdata);
                let zv = func.alloc_inst(
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid, 0, 0),
                    phi_ty,
                    cfact,
                );
                func.blocks[0].insts.insert(0, zv);
                Some(zv)
            } else {
                None
            };
            let mut entry_val: Vec<Option<ValueId>> = vec![None; n_blocks];
            if live_in[0] {
                entry_val[0] = undef_zero;
            }
            for &bb in &dom.rpo {
                if bb != BlockId(0) && live_in[bb.index()] {
                    let bp = func.add_block_param(bb, phi_ty);
                    if bp_fact != ValueFact::Unknown {
                        func.facts_mut()[bp.index()] = bp_fact;
                    }
                    entry_val[bb.index()] = Some(bp);
                }
            }
            let mut exit_val: Vec<Option<ValueId>> = vec![None; n_blocks];
            for &bb in &dom.rpo {
                exit_val[bb.index()] = if block_exit_is_sl_undef[bb.index()] {
                    undef_zero
                } else {
                    block_last_store[bb.index()].or(entry_val[bb.index()])
                };
            }
            for &bb in &dom.rpo {
                let mut term = std::mem::replace(
                    &mut func.blocks[bb.index()].term,
                    Terminator::Unreachable,
                );
                let out_v = exit_val[bb.index()];
                let mut wire = |t: &mut JumpTarget| {
                    if t.block != BlockId(0) && live_in[t.block.index()] {
                        let v = out_v
                            .or(undef_zero)
                            .expect("verified live_in predecessor has exit_val");
                        let mut args = func.edge_arg_slice(t.args).to_vec();
                        args.push(v);
                        t.args = func.push_edge_args(&args);
                    }
                };
                match &mut term {
                    Terminator::Goto(t) => wire(t),
                    Terminator::Branch {
                        then_target,
                        else_target,
                        ..
                    } => {
                        wire(then_target);
                        wire(else_target);
                    }
                    Terminator::Switch {
                        cases, otherwise, ..
                    } => {
                        for (_, t) in cases {
                            wire(t);
                        }
                        wire(otherwise);
                    }
                    Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
                }
                func.blocks[bb.index()].term = term;
            }

            if let Some((bb, inst)) = publication {
                let value = entry_val[bb.index()].expect("defined at publication");
                // The escaped address may have been cast to a different pointer
                // type. Reuse the original slot with its own pointee and alias.
                let alias = func.slots[si].alias;
                let ptr_ty = func.types.intern(
                    TypeShape::PlaceAddress { pointee: func.slots[si].ty },
                    Some(kfrc_body::SizeAlign { size: 8, align: 8 }),
                );
                let addr = func.alloc_inst(
                    InstRec::new(Opcode::SlotAddr, alias, si as u32, 0, 0),
                    ptr_ty,
                    ValueFact::NonNull,
                );
                let write = func.alloc_inst(
                    InstRec::new(Opcode::Store, alias, 0, addr.0, value.0),
                    func.ty(fstores[0].1),
                    ValueFact::Unknown,
                );
                let block = &mut func.blocks[bb.index()];
                let pos = block.insts.iter().position(|&v| v == inst).unwrap();
                block.insts.splice(pos..pos, [addr, write]);
            }
            let mut store_set: HashMap<ValueId, ValueId> = HashMap::default();
            for &(_, s_inst, sv, _) in &fstores {
                store_set.insert(s_inst, sv);
            }
            let mut load_set: HashMap<ValueId, ()> = HashMap::default();
            for &(_, l_inst, _) in &floads {
                load_set.insert(l_inst, ());
            }
            for &bb in &dom.rpo {
                let mut cur = entry_val[bb.index()];
                let insts = func.blocks[bb.index()].insts.clone();
                for v in insts {
                    if let Some(&sv) = store_set.get(&v) {
                        cur = Some(sv);
                        func.inst_table.get_mut(v).mark_dead();
                    } else if use_sl_kills
                        && func.inst(v).op == Opcode::StorageLive
                        && func.inst(v).aux == si as u32
                    {
                        cur = undef_zero;
                    } else if load_set.contains_key(&v) {
                        let src = cur.or(undef_zero).expect("verified load has reaching def");
                        let needs_transmute = nullable_word || (allow_signedness_cast
                            && single_reg_layout(func, func.ty(v))
                                != single_reg_layout(func, func.ty(src)));
                        if needs_transmute {
                            func.insts_mut()[v.index()] = InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::Transmute),
                                src.0,
                                0,
                            );
                            func.facts_mut()[v.index()] = ValueFact::Unknown;
                        } else {
                            let alias = func.value_ptr_alias(src);
                            func.insts_mut()[v.index()] =
                                InstRec::new(Opcode::Copy, alias, 0, src.0, 0);
                            func.facts_mut()[v.index()] = func.fact(src);
                        }
                        stats.loads_forwarded += 1;
                        promoted_any = true;
                    }
                }
            }
        }
        if all_fields_promoted {
            func.retire_slot(SlotId(si as u32));
            promoted_any = true;
        }
    }
    // Erase stale `Escape` and `StorageLive`/`StorageDead` markers targeting slots that were
    // just fully promoted/zeroed so their `SlotAddr` chains also vanish cleanly (C5).
    for &bb in &dom.rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            if rec.op == Opcode::Escape
                && (rec.a as usize) < any_slot_ptr.len()
                && let Some(si) = any_slot_ptr[rec.a as usize]
                && func.is_slot_retired(SlotId(si as u32))
            {
                func.inst_table.get_mut(v).mark_dead();
            } else if matches!(rec.op, Opcode::StorageLive | Opcode::StorageDead)
                && (rec.aux as usize) < n_slots
                && func.is_slot_retired(SlotId(rec.aux))
            {
                func.inst_table.get_mut(v).mark_dead();
            }
        }
    }
    if !subword_plans.is_empty() {
        subword::rewrite(func, &dom.rpo, &subword_plans);
        promoted_any = true;
    }
    promoted_any
}

#[cfg(test)]
#[path = "sroa_copy_tests.rs"]
mod copy_tests;
