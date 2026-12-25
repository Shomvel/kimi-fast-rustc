use super::*;
use kfrc_cfg_ir::ir::SlotId;

mod reaching;
mod slot_join;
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
    if func.types.shape(ty).is_address()
        && let Some(sa) = func.types.size_align(ty)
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
    if depth > 6 { return false; }
    if func.vec_width_bits(ty).is_some() { return true; }
    match func.types.shape(ty) {
        TypeShape::Array { element, length } => {
            *length > 0 && *length <= 16 && is_pure_simd_agg(func, *element, depth + 1)
        }
        TypeShape::Tuple(elems) => {
            !elems.is_empty() && elems.len() <= 16 && elems.iter().all(|&e| is_pure_simd_agg(func, e, depth + 1))
        }
        TypeShape::Adt { .. } => {
            if func.types.semantic().is_enum(ty) || func.types.semantic().is_union(ty) { return false; }
            func.types.aggregate(ty).is_some_and(|agg| {
                !agg.fields.is_empty()
                    && agg.fields.len() <= 16
                    && agg.fields.iter().all(|f| is_pure_simd_agg(func, f.ty, depth + 1))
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
    if depth > 6 || out.len() > 16 { return false; }
    if let Some(bits) = func.vec_width_bits(ty) {
        out.push((base_off, u32::from(bits / 8), ty));
        return true;
    }
    match func.types.shape(ty) {
        TypeShape::Array { element, length } => {
            let Some(esa) = func.types.size_align(*element) else { return false; };
            if *length == 0 || *length > 16 || esa.size == 0 { return false; }
            for i in 0..*length {
                let Some(off) = base_off.checked_add((i * esa.size) as u32) else { return false; };
                if !collect_pure_simd_leaves(func, *element, off, depth + 1, out) { return false; }
            }
            true
        }
        TypeShape::Tuple(_) | TypeShape::Adt { .. } => {
            let Some(agg) = func.types.aggregate(ty) else { return false };
            let count = agg.fields.len();
            if !(1..=16).contains(&count)
                || match func.types.shape(ty) {
                    TypeShape::Tuple(elems) => count != elems.len(),
                    _ => func.types.semantic().is_enum(ty) || func.types.semantic().is_union(ty),
                }
            {
                return false;
            }
            for fl in &agg.fields {
                let Some(off) = base_off.checked_add(fl.offset as u32) else { return false; };
                if !collect_pure_simd_leaves(func, fl.ty, off, depth + 1, out) { return false; }
            }
            true
        }
        _ => false,
    }
}

pub(super) fn integer_word(f: &Function, ty: TyId, bytes: u64) -> bool {
    matches!(f.types.shape(ty), TypeShape::Int { width, .. } if u64::from(width.bits(64)) == 8 * bytes)
        && f.types.size_of(ty).is_some_and(|size| size == bytes)
}

// No payload, padding, or offset between the integer and the whole object.
pub(super) fn whole_integer_tag(f: &Function, ty: TyId) -> Option<(TyId, &kfrc_body::TagEncoding)> {
    let layout = f.types.enum_layout(ty)?;
    let tag = layout.tag?;
    let bytes = f.types.size_of(ty)?;
    (tag.offset == 0 && bytes <= 8 && integer_word(f, tag.ty, bytes)).then_some((tag.ty, &layout.encoding))
}

/// MIR can write a fieldless enum through its signed integer tag but read it as
/// the enum followed by an integer cast. Give mem2reg the same access type on
/// both sides. Only change the load when its entire representation is the tag
/// and the cast is the only observer of that representation.
fn normalize_tag_reads(func: &mut Function, rpo: &[BlockId]) {
    let mut candidates = Vec::new();
    for block in &func.blocks {
        for (v, cast) in func.live_insts(&block.insts) {
            if cast.cast_kind() != Some(CastKind::IntToInt) { continue; }
            let src = ValueId(cast.a);
            let load = func.inst(src);
            if load.op != Opcode::Load || load.is_pinned() || !load.alias.is_local() { continue; }
            let enum_ty = func.ty(src);
            if let Some((tag, kfrc_body::TagEncoding::Direct { .. })) = whole_integer_tag(func, enum_ty)
                && tag == func.ty(v)
            {
                candidates.push((v, src, tag));
            }
        }
    }
    if !candidates.is_empty() {
        func.recompute_uses_in(rpo);
        for (cast, load, tag_ty) in candidates {
            if func.inst(load).uses == 1 {
                func.set_ty(load, tag_ty);
                func.set_fact(load, ValueFact::Unknown);
                *func.inst_mut(cast) = InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, load.0, 0);
            }
        }
    }
}

// Splits and promotions change instructions, block parameters and edge
// arguments, but never targets or their order. Keep the graph across rounds;
// slot lifetime and access facts still have to be collected each time.
struct SlotGraph {
    dom: DomTree,
    preds: Vec<Vec<BlockId>>,
    reachable: Vec<bool>,
    has_loop: bool,
}

impl SlotGraph {
    fn new(func: &Function) -> Self {
        let (dom, preds) = DomTree::build_with_predecessors(func);
        let reachable = dom.rpo_pos.iter().map(|&pos| pos != u32::MAX).collect();
        // A rebuilt forward graph inherits block depths but does not refresh
        // the function-level loop flag until after this pass.
        let has_loop = dom.rpo.iter().any(|bb| func.blocks[bb.index()].loop_depth != 0);
        Self { dom, preds, reachable, has_loop }
    }
}

/// Full Field-Level SROA + CopyBytes/Pair Splitting + Multi-Store SSA Mem2Reg + Dead-Slot DSE
/// for unescaped `Local` slots!
/// Promotes both whole scalar slots (`char`/`u32`, pointers, loop vars) AND disjoint constant-offset
/// struct/tuple/Option/Result fields accessed via `FieldAddr` or copied via `CopyBytes` chains,
/// zeroing any fully-promoted stack slot.
pub fn promote_local_slots(func: &mut Function, stats: &mut ForwardStats) {
    if func.slots.is_empty() { return; }
    let mut graph = SlotGraph::new(func);
    if slot_join::split(func, &graph, stats) {
        graph = SlotGraph::new(func);
    }
    let rpo = &graph.dom.rpo;
    super::byte_demand::narrow_private_copies(func, rpo);
    normalize_tag_reads(func, rpo);
    for _pass in 0..5 {
        let split = sroa_split_slot_copies_and_pairs(func, stats, rpo);
        let promoted = promote_local_slots_once(func, stats, &graph);
        if !split && !promoted { break; }
    }
}

/// Recursively flatten a `MakeAggregate` tree (including nested `MakeAggregate`, `MakeSlice`,
/// and `PackWords`) into disjoint `(byte_offset, leaf_value)` stores up to `max_leaves` leaves.
#[allow(clippy::too_many_arguments)]
fn flatten_make_aggregate(
    func: &Function,
    value: ValueId,
    base_off: u32,
    agg_size: u32,
    disp: u32,
    max_leaves: usize,
    depth: u8,
    intervals: &mut Vec<(u32, u32)>,
    out: &mut Vec<(u32, ValueId)>,
) -> bool {
    if depth > 4 || out.len() >= max_leaves { return false; }
    let make = func.inst(value);
    if make.op != Opcode::MakeAggregate || !(1..=16).contains(&make.b) { return false; }
    let ty = func.ty(value);
    if func.types.is_union(ty) || func.types.semantic().is_opaque_union(ty) { return false; }
    let Some(agg) = func.types.aggregate(ty) else { return false; };
    let args = func.extra_slice(make.a, make.b);
    if agg.fields.len() != args.len() { return false; }

    for (field, &raw) in agg.fields.iter().zip(args) {
        let arg = ValueId(raw);
        let Some(fsz) = func.types.size_of(field.ty).and_then(|s| u32::try_from(s).ok()) else { return false; };
        if fsz == 0 { continue; }
        let Some(arg_sz) = func.types.size_of(func.ty(arg)).and_then(|s| u32::try_from(s).ok()) else { return false; };
        if arg_sz != fsz { return false; }
        let Some(rel) = u32::try_from(field.offset).ok() else { return false; };
        let Some(foff) = base_off.checked_add(rel) else { return false; };
        if foff.checked_add(fsz).is_none_or(|end| end > agg_size) || disp.checked_add(foff).is_none() {
            return false;
        }
        let arg_rec = func.inst(arg);
        match arg_rec.op {
            Opcode::MakeVariant => return false,
            Opcode::MakeAggregate => {
                if !flatten_make_aggregate(func, arg, foff, agg_size, disp, max_leaves, depth + 1, intervals, out) {
                    return false;
                }
            }
            Opcode::MakeSlice | Opcode::PackWords if fsz == 16 => {
                let lo = ValueId(arg_rec.a);
                let hi = ValueId(arg_rec.b);
                if out.len() + 2 > max_leaves
                    || func.types.size_of(func.ty(lo)) != Some(8)
                    || func.types.size_of(func.ty(hi)) != Some(8)
                    || disp.checked_add(foff + 8).is_none()
                {
                    return false;
                }
                intervals.push((foff, 8));
                intervals.push((foff + 8, 8));
                out.push((foff, lo));
                out.push((foff + 8, hi));
            }
            _ => {
                let ok_leaf = single_reg_layout(func, func.ty(arg)).is_some()
                    || is_aggregate_word_pair(func, func.ty(arg));
                if !ok_leaf || out.len() >= max_leaves { return false; }
                intervals.push((foff, fsz));
                out.push((foff, arg));
            }
        }
    }
    true
}

/// Decompose `Store(slot + off, MakeAggregate(f0, ..., fk))` into per-field stores
/// in memory layout order when the slot has narrower field accesses inside `[off, off + size)`
/// or when decomposing a multi-field `> 16B` aggregate (`<= 128B`) in an unescaped local slot.
/// Covers 16B pairs (`(&str, usize)`, `(usize, u8)`, `(usize, char)`) as well as nested
/// multi-field structs/tuples/iterators (`Zip`, `ChunksExactMut`, `<= 128B`), eliminating
/// mixed-width STLF stalls and unlocking slice-level SROA.
fn aggregate_store_fields(
    func: &Function,
    slot_size: u32,
    value: ValueId,
    offset: u32,
    disp: u32,
    max_agg_size: u32,
    accesses: &[(u32, u32, TyId)],
) -> Option<Vec<(u32, ValueId)>> {
    let make = func.inst(value);
    let max_fields = if max_agg_size > 64 { 16 } else { 8 };
    let min_fields = if max_agg_size > 64 { 1 } else { 2 };
    if make.op != Opcode::MakeAggregate || !(min_fields..=max_fields).contains(&make.b) { return None; }
    let ty = func.ty(value);
    let agg_size = u32::try_from(func.types.size_of(ty)?).ok()?;
    if agg_size == 0
        || agg_size > max_agg_size
        || offset.checked_add(agg_size).is_none_or(|end| end > slot_size)
        || func.types.is_union(ty)
        || func.types.semantic().is_opaque_union(ty)
    {
        return None;
    }
    let fields = &func.types.aggregate(ty)?.fields;
    let args = func.extra_slice(make.a, make.b);
    if fields.len() != args.len() { return None; }

    let has_narrow_or_sub = accesses
        .iter()
        .any(|&(o, n, _)| n < agg_size && o >= offset && o < offset + agg_size);
    let has_ref_pair = agg_size == 16
        && fields.len() == 2
        && fields.iter().any(|f| matches!(func.types.shape(f.ty), TypeShape::Reference { .. }))
        && accesses.iter().any(|&(o, n, _)| n <= 8 && o >= offset && o < offset + 16);
    let wide_private_agg = max_agg_size > 64 && agg_size > 16;
    if !has_narrow_or_sub && !has_ref_pair && !wide_private_agg {
        return None;
    }

    let max_leaves = if max_agg_size > 64 { 16 } else { 8 };
    let mut out = Vec::with_capacity(fields.len());
    let mut intervals = Vec::with_capacity(fields.len());
    if !flatten_make_aggregate(func, value, 0, agg_size, disp, max_leaves, 0, &mut intervals, &mut out) {
        return None;
    }
    if out.is_empty() || (make.b == 1 && out.len() == 1 && func.ty(out[0].1) == ty) {
        return None;
    }
    intervals.sort_by_key(|&(o, _)| o);
    if intervals.windows(2).any(|w| w[0].0 + w[0].1 > w[1].0) { return None; }
    out.sort_by_key(|&(o, _)| o);
    Some(out)
}

/// Split a packed initializer only when the recorded layout and scalar accesses
/// agree on both words. This excludes padding, unions and vector storage.
fn packed_i32_initializer(
    func: &mut Function,
    slot: usize,
    value: ValueId,
    accesses: &[(u32, u32, TyId)],
    insts: &mut Vec<ValueId>,
) -> Option<[ValueId; 2]> {
    let decl = &func.slots[slot];
    if decl.size != 8
        || func.types.is_union(decl.ty)
        || func.types.semantic().maybe_uninit_inner(decl.ty).is_some()
        || !matches!(func.types.shape(decl.ty), TypeShape::Adt { .. } | TypeShape::Tuple(_))
        || !matches!(func.types.shape(func.ty(value)), TypeShape::Int { .. })
        || func.types.size_of(func.ty(value))? != 8
    {
        return None;
    }
    let fields = &func.types.aggregate(decl.ty)?.fields;
    if fields.len() != 2 { return None; }
    let mut halves = [decl.ty; 2];
    for (i, ty) in halves.iter_mut().enumerate() {
        let off = i as u32 * 4;
        let field = fields.iter().find(|f| f.offset == u64::from(off))?;
        if !matches!(func.types.shape(field.ty), TypeShape::Int { .. }) || func.types.size_of(field.ty)? != 4 {
            return None;
        }
        *ty = accesses.iter().find_map(|&(o, size, ty)| {
            (o == off && size == 4 && matches!(func.types.shape(ty), TypeShape::Int { .. })).then_some(ty)
        })?;
    }
    let bits = const_scalar_of(func, value)?;
    Some(std::array::from_fn(|i| {
        let word = (bits >> (32 * i)) & 0xffff_ffff;
        let v = func.alloc_scalar(word.into(), halves[i]);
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
        if !blocked[si]
            && slot.alias.is_local()
            && matches!(slot.size, 1 | 2 | 4 | 8)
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
        for (pos, v, r) in func.live_positions(&block.insts) {
            if r.op == Opcode::Escape || r.cast_kind() == Some(CastKind::PtrToPtr) { continue; }
            // Escape is a marker on raw pointer formation. Reject actual address
            // uses other than the two copies, including any further projections.
            if r.op == Opcode::CopyBytes && !block.is_cold && r.b == 3 && r.flags == inst_flags::PINNED {
                let args = func.extra_slice(r.a, r.b);
                let (dst, src) = (exact[args[0] as usize], exact[args[1] as usize]);
                if let (Some((si, 0)), None) | (None, Some((si, 0))) = (dst, src)
                    && let Some((inner, state)) = slots.get_mut(&si)
                    && r.aux == func.slots[si].size
                    && const_scalar_of(func, ValueId(args[2])) == Some(1)
                    && exact[args[2] as usize].is_none()
                    && args[..2].iter().all(|&a| {
                        matches!(
                            func.types.shape(func.ty(ValueId(a))),
                            TypeShape::RawPointer { pointee, .. } | TypeShape::PlaceAddress { pointee }
                                if *pointee == *inner
                        )
                    })
                {
                    match (&*state, dst.is_some()) {
                        (State::Empty, true) => {
                            *state = State::Saved(bb, pos);
                            continue;
                        }
                        (State::Saved(b, start), false)
                            if *b == bb
                                && pos - start <= 16
                                && block.insts[start + 1..pos].iter().all(|&mid| {
                                    let m = func.inst(mid);
                                    m.is_dead()
                                        || !m.op.has_side_effects()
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
        func.for_each_term_operand(&block.term, |op| {
            if let Some(Some((si, _))) = exact.get(op.index()) {
                slots.remove(si);
            }
        });
    }
    slots
        .into_iter()
        .filter_map(|(si, (_, state))| matches!(state, State::Restored).then_some((si, func.slots[si].ty)))
        .collect()
}

// Both analyses propagate exact slot addresses in definition order. The
// promotion walk also tracks inexact pointers and typed reference chains.
fn projected_offset(f: &Function, rec: InstRec, base: SlotOffset) -> SlotOffset {
    let (si, off) = base?;
    let delta = if rec.op == Opcode::IndexAddr {
        let idx = const_scalar_of(f, ValueId(rec.b))?;
        u32::try_from(idx.checked_mul(u64::from(rec.aux))?).ok()?
    } else {
        rec.aux
    };
    Some((si, off.checked_add(delta)?))
}

fn wrapper_operand(f: &Function, r: InstRec) -> Option<ValueId> {
    match r.op {
        Opcode::MakeAggregate if r.b == 1 => Some(ValueId(f.extra_slice(r.a, 1)[0])),
        Opcode::Field if r.aux == 0 => Some(ValueId(r.a)),
        _ => None,
    }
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
    // Both pair and sub-word splitting require a narrower observation in
    // the same slot. A CopyBytes can create one in a later round, so this
    // predicate is local to the current access table.
    fn needs_pair_scan(&self, func: &Function, max_slice_sroa: u32) -> bool {
        self.slot_acc.iter().enumerate().any(|(i, accesses)| {
            self.slot_has_non_pow2_access[i]
                || accesses.split_first().is_some_and(|(first, rest)| rest.iter().any(|other| other.1 != first.1))
                || (max_slice_sroa > 64
                    && !self.slot_non_promotable[i]
                    && func.slots[i].size > 16
                    && accesses.iter().any(|&(_, n, ty)| {
                        (n == 16 && is_aggregate_word_pair(func, ty))
                            || (matches!(n, 32 | 64) && func.vec_width_bits(ty).is_none())
                    }))
        })
    }

    fn collect(func: &Function, rpo: &[BlockId], slot_is_pure_simd_agg: &[bool], max_slice_sroa: u32) -> Self {
        let n_slots = func.slots.len();
        let mut copy_blocks = Vec::new();
        let n_insts = func.num_insts();
        let mut exact_slot_off: Vec<Option<(usize, u32)>> = vec![None; n_insts];
        // Collect observed `(off, sz, ty)` scalar/pair/vector accesses per slot AND track which slots
        // are escaped / `is_indirect_ret` / oversized so we NEVER wastefully split
        // `CopyBytes` between two non-promotable slots (which only bloats `.text` on large structs!).
        // Stage 2b #5: Allow pure-SIMD aggregate slots up to 256B (e.g. `SlimAVX2<3>` 192B/96B)!
        // M2 Slice SROA: Allow general non-escaping aggregate slots up to 128B (`Zip`, `ChunksExactMut`,
        // wide `Option`/`Result` aggregates).
        let mut slot_acc: Vec<Vec<(u32, u32, TyId)>> = vec![Vec::new(); n_slots];
        let mut slot_non_promotable: Vec<bool> = func
            .slots
            .iter()
            .enumerate()
            .map(|(si, s)| {
                s.is_indirect_ret
                    || func.is_slot_retired(SlotId(si as u32))
                    || s.size == 0
                    || (s.size > max_slice_sroa && !slot_is_pure_simd_agg[si])
            })
            .collect();
        let gate_subword = !kfrc_cfg_ir::PassEnv::get().is_disabled("sroa_subword_gate");
        let max_ext_copy = 32;
        let mut slot_has_unsplittable_copy = vec![false; n_slots];
        let mut slot_has_non_pow2_access = vec![false; n_slots];
        let mark_escapes = |rec, offsets: &[Option<(usize, u32)>], escaped: &mut [bool]| {
            func.for_each_rec_operand(rec, |op| {
                if let Some(&Some((si, _))) = offsets.get(op.index()) {
                    escaped[si] = true;
                }
            });
        };
        // A reachable SSA operand is defined earlier in RPO. Resolve the
        // address at its definition and record consumers in the same walk;
        // edge arguments can refer to the last instruction in the block.
        for &bb in rpo {
            let blk = &func.blocks[bb.index()];
            for (v, rec) in func.live_insts(&blk.insts) {
                if let Some(arg) = wrapper_operand(func, rec) {
                    if func.types.size_of(func.ty(v)) == func.types.size_of(func.ty(arg)) {
                        exact_slot_off[v.index()] = exact_slot_off[arg.index()];
                    }
                    continue;
                }
                match rec.op {
                    Opcode::SlotAddr => {
                        let si = rec.aux as usize;
                        if si < n_slots {
                            exact_slot_off[v.index()] = Some((si, 0));
                        }
                    }
                    _ if rec.is_copy_or_pointer_cast() => {
                        exact_slot_off[v.index()] = exact_slot_off[rec.a as usize];
                    }
                    Opcode::FieldAddr | Opcode::IndexAddr => {
                        let addr = projected_offset(func, rec, exact_slot_off[rec.a as usize]);
                        if addr.is_none() && rec.op == Opcode::IndexAddr {
                            mark_escapes(rec, &exact_slot_off, &mut slot_non_promotable);
                        }
                        exact_slot_off[v.index()] = addr;
                    }
                    Opcode::Escape => {}
                    Opcode::CopyBytes => {
                        if rec.b >= 3 && !blk.is_cold && copy_blocks.last() != Some(&bb) {
                            copy_blocks.push(bb);
                        }
                        if gate_subword && rec.b >= 3 {
                            let (dst, src, total) = copy_operands(func, rec);
                            let [to, from] = [dst, src].map(|v| exact_slot_off[v.index()]);
                            for (slot, other) in [(to, from), (from, to)] {
                                if let Some((si, _)) = slot {
                                    slot_has_unsplittable_copy[si] |= total.is_none_or(|n| {
                                        !slot_is_pure_simd_agg[si]
                                            && (n > max_slice_sroa || (n > max_ext_copy && other.is_none()))
                                    });
                                }
                            }
                        }
                    }
                    Opcode::Load | Opcode::Store => {
                        let value = if rec.op == Opcode::Store {
                            if let Some((si, _)) = exact_slot_off[rec.b as usize] {
                                slot_non_promotable[si] = true;
                            }
                            ValueId(rec.b)
                        } else {
                            v
                        };
                        let Some((si, base_off)) = exact_slot_off[rec.a as usize] else { continue; };
                        let ty = func.ty(value);
                        let sz = kfrc_cfg_ir::summary::mem_access_bytes(func, ty);
                        if let Some(off) = base_off.checked_add(rec.aux)
                            && matches!(sz, 1 | 2 | 4 | 8 | 16 | 32 | 64)
                        {
                            insert_slice(&mut slot_acc[si], (off, sz, ty));
                        } else {
                            slot_has_non_pow2_access[si] = true;
                        }
                    }
                    _ => mark_escapes(rec, &exact_slot_off, &mut slot_non_promotable),
                }
            }
            for v in func.exit_values(&blk.term) {
                if let Some((si, _)) = exact_slot_off[v.index()] {
                    slot_non_promotable[si] = true;
                }
            }
        }

        Self {
            exact_slot_off,
            slot_acc,
            slot_non_promotable,
            slot_has_unsplittable_copy,
            slot_has_non_pow2_access,
            copy_blocks,
            gate_subword,
        }
    }
}

type Slice = (u32, u32, TyId);
type SlotOffset = Option<(usize, u32)>;

fn compound(f: &Function, ty: TyId) -> bool {
    !matches!(f.types.shape(ty), TypeShape::Array { .. } | TypeShape::Int { .. } | TypeShape::Simd { .. })
}

fn insert_slice(out: &mut Vec<Slice>, (off, n, ty): Slice) {
    if !out.iter().any(|&(o, size, _)| (o, size) == (off, n)) {
        out.push((off, n, ty));
    }
}

fn disjoint(fields: &mut [Slice]) -> bool {
    fields.sort_by_key(|x| x.0);
    fields.windows(2).all(|w| w[0].0.saturating_add(w[0].1) <= w[1].0)
}

// Prefer the union of both access patterns. Conflicting views fall back to
// the most detailed disjoint one, taking source types in case of a tie.
fn copy_fields(mut src: Vec<Slice>, mut dst: Vec<Slice>, allow_empty: bool) -> Option<Vec<Slice>> {
    if !src.is_empty() && !dst.is_empty() {
        let mut both = src.clone();
        for &field in &dst {
            insert_slice(&mut both, field);
        }
        if disjoint(&mut both) {
            return Some(both);
        }
        if dst.len() > src.len() {
            std::mem::swap(&mut src, &mut dst);
        }
    } else if allow_empty && src.is_empty() && dst.is_empty() {
        return Some(src);
    }
    for mut fields in [src, dst] {
        if !fields.is_empty() && disjoint(&mut fields) {
            return Some(fields);
        }
    }
    None
}

struct SplitPolicy {
    words: [TyId; 4],
    pure_simd: Vec<bool>,
    aligned_gaps: bool,
    field_align: bool,
    wide_subword: bool,
    max_slice_sroa: u32,
}

impl SplitPolicy {
    fn new(f: &mut Function) -> Self {
        let env = PassEnv::get();
        Self {
            words: [1, 2, 4, 8].map(|n| f.types.intern_word(n, false)),
            pure_simd: f.slots.iter().map(|s| (1..=256).contains(&s.size) && is_pure_simd_agg(f, s.ty, 0)).collect(),
            aligned_gaps: !env.is_disabled("sroa_aligned_gaps"),
            field_align: !env.is_disabled("sroa_copy_field_align"),
            wide_subword: !env.is_disabled("sroa_subword_4_8"),
            max_slice_sroa: if env.is_disabled("sroa_slice_128") { 64 } else { 80 },
        }
    }

    fn word(&self, n: u32) -> TyId {
        self.words[n.ilog2() as usize]
    }

    // Preserve the payload boundary after a leading discriminant. Gaps at
    // offset zero and byte arrays still use the widest possible chunks.
    fn fill_gaps(&self, fields: Vec<Slice>, total: u32, align: u32) -> Vec<Slice> {
        let mut full = Vec::with_capacity(fields.len() + 4);
        let mut cursor = 0;
        let gap = |out: &mut Vec<Slice>, mut from: u32, to: u32| {
            let pad = self.aligned_gaps && align >= 4 && (1..align).contains(&from) && to >= align;
            while from < to {
                let mut n = 8;
                while n > to - from || (pad && !from.is_multiple_of(n)) {
                    n /= 2;
                }
                out.push((from, n, self.word(n)));
                from += n;
            }
        };
        for (off, n, ty) in fields {
            gap(&mut full, cursor, off);
            full.push((off, n, ty));
            cursor = off + n;
        }
        gap(&mut full, cursor, total);
        full
    }

    fn gather(
        &self,
        f: &Function,
        a: &SplitAccess,
        slot: SlotOffset,
        total: u32,
        snapshot: Option<TyId>,
    ) -> Vec<Slice> {
        let Some((si, base)) = slot else { return Vec::new() };
        if let Some(ty) = snapshot {
            return vec![(0, total, ty)];
        }
        // The access table already has a unique entry per (offset, width).
        let mut out: Vec<_> = a.slot_acc[si]
            .iter()
            .filter_map(|&(o, n, ty)| (o >= base && o.saturating_add(n) <= base + total).then(|| (o - base, n, ty)))
            .collect();
        if !out.is_empty() || base != 0 {
            return out;
        }
        let ty = f.slots[si].ty;
        if self.pure_simd[si] {
            if collect_pure_simd_leaves(f, ty, 0, 0, &mut out)
                && out.iter().all(|&(o, n, _)| o.saturating_add(n) <= total)
            {
                return out;
            }
            out.clear();
        }
        if self.field_align && matches!(total, 3 | 5 | 6 | 7) && compound(f, ty) {
            let seed = |field: kfrc_body::FieldLayout| {
                let o = u32::try_from(field.offset).ok()?;
                let n = u32::try_from(f.types.size_of(field.ty)?).ok()?;
                (matches!(n, 1 | 2 | 4 | 8) && o.checked_add(n)? <= total).then_some((o, n, field.ty))
            };
            if let Some(tag) = f.types.enum_layout(ty).and_then(|e| e.tag).and_then(seed) {
                out.push(tag);
            } else if !f.types.is_union(ty)
                && let Some(agg) = f.types.aggregate(ty)
                && (2..=8).contains(&agg.fields.len())
            {
                out.extend(agg.fields.iter().copied().filter_map(seed));
                if !disjoint(&mut out) {
                    out.clear();
                }
            }
        }
        out
    }

    // Narrow integer-like loads and stores must agree on the split point.
    // Never partition a pointer, a signed subfield or a straddling access.
    fn half_width(&self, f: &Function, a: &SplitAccess, si: usize, off: u32, ty: TyId, disp: u32) -> Option<u32> {
        let (width @ (2 | 4 | 8), _, 0) = single_reg_layout(f, ty)? else { return None };
        let slot = &f.slots[si];
        if a.slot_non_promotable[si]
            || f.types.shape(ty).is_address()
            || (a.gate_subword && (a.slot_has_unsplittable_copy[si] || a.slot_has_non_pow2_access[si]))
            || (width > 2
                && (!self.wide_subword
                    || !compound(f, slot.ty)
                    || matches!(f.types.shape(ty), TypeShape::Array { .. } | TypeShape::Simd { .. })
                    || off.checked_add(width)? > slot.size))
        {
            return None;
        }
        let half = width / 2;
        disp.checked_add(half)?;
        let mid = off + half;
        let mut narrower = false;
        for &(o, n, field) in &a.slot_acc[si] {
            if o >= off + width || o + n <= off { continue; }
            let pointer = f.types.shape(field).is_address();
            if width > 2 && n == 8 && pointer { return None; }
            if n < width {
                if (width > 2 && f.scalar_int_info(field).is_some_and(|(_, signed)| signed))
                    || (o < mid && o + n > mid)
                    || o < off
                    || !(o - off).is_multiple_of(n)
                {
                    return None;
                }
                narrower = true;
            } else if a.gate_subword
                && (n > width || pointer || single_reg_layout(f, field).is_none_or(|(w, _, bank)| w != n || bank != 0))
            {
                return None;
            }
        }
        narrower.then_some(half)
    }
}

struct Builder<'a> {
    f: &'a mut Function,
    insts: &'a mut Vec<ValueId>,
}

impl Builder<'_> {
    fn emit(&mut self, rec: InstRec, ty: TyId) -> ValueId {
        let v = self.f.alloc_value(rec, ty);
        self.insts.push(v);
        v
    }

    fn cast(&mut self, v: ValueId, kind: CastKind, ty: TyId) -> ValueId {
        if self.f.ty(v) == ty { v } else { self.emit(InstRec::cast(kind, v), ty) }
    }

    fn repr_cast(&self, from: TyId, to: TyId) -> CastKind {
        if self.f.scalar_int_info(from).is_some() && self.f.scalar_int_info(to).is_some() {
            CastKind::IntToInt
        } else {
            CastKind::Transmute
        }
    }

    fn reinterpret(&mut self, v: ValueId, ty: TyId) -> ValueId {
        self.cast(v, self.repr_cast(self.f.ty(v), ty), ty)
    }

    fn bin(&mut self, op: BinaryOp, lhs: ValueId, rhs: ValueId, ty: TyId) -> ValueId {
        self.emit(InstRec::binop(op, false, lhs.0, rhs.0), ty)
    }

    fn shift(&mut self, op: BinaryOp, value: ValueId, bytes: u32, ty: TyId) -> ValueId {
        let bits = self.f.alloc_scalar(u128::from(bytes * 8), ty);
        self.insts.push(bits);
        self.bin(op, value, bits, ty)
    }

    fn store_pair(&mut self, r: InstRec, stride: u32, words: [ValueId; 2], ty: TyId) {
        for (delta, word) in [0, stride].into_iter().zip(words) {
            self.emit(InstRec::store(r.alias, ValueId(r.a), r.aux + delta, word), ty);
        }
    }

    fn split_access(&mut self, p: &SplitPolicy, a: &SplitAccess, v: ValueId, r: InstRec) -> Option<()> {
        let (si, base) = a.exact_slot_off[r.a as usize]?;
        let off = base.checked_add(r.aux)?;
        let store = r.op == Opcode::Store;
        let value = if store { ValueId(r.b) } else { v };
        let ty = self.f.ty(value);
        let op = self.f.inst(value).op;
        let fields = &a.slot_acc[si];
        if store && !a.slot_non_promotable[si] && r.alias.is_local() {
            match op {
                Opcode::MakeAggregate => {
                    if let Some(parts) = aggregate_store_fields(
                        self.f,
                        self.f.slots[si].size,
                        value,
                        off,
                        r.aux,
                        p.max_slice_sroa,
                        fields,
                    ) {
                        let store_ty = self.f.ty(v);
                        for (delta, field_val) in parts {
                            self.emit(InstRec::store(r.alias, ValueId(r.a), r.aux + delta, field_val), store_ty);
                        }
                        return Some(());
                    }
                }
                Opcode::Const if off == 0 => {
                    if let Some(words) = packed_i32_initializer(self.f, si, value, fields, self.insts) {
                        self.store_pair(r, 4, words, self.f.ty(v));
                        return Some(());
                    }
                }
                _ => {}
            }
        }
        if matches!(op, Opcode::MakeVariant | Opcode::MakeAggregate) { return None; }

        // Split whole-object loads/stores of non-power-of-2 small aggregates/enums
        // (3/5/6/7B, e.g. `Result<[u8; 4], TryFromSliceError>`) along their disjoint
        // field layout so mem2reg promotes both tag and payload without STLF stalls.
        let total = kfrc_cfg_ir::summary::mem_access_bytes(self.f, ty);
        if cfg!(target_endian = "little")
            && matches!(total, 3 | 5 | 6 | 7)
            && !a.slot_non_promotable[si]
            && r.alias.is_local()
            && op != Opcode::CheckedBinOp
            && (store || !r.is_pinned())
            && off.checked_add(total).is_some_and(|end| end <= self.f.slots[si].size)
            && !self.f.types.shape(ty).is_float()
            && self.f.vec_width_bits(ty).is_none()
        {
            let mut sub = p.gather(self.f, a, Some((si, off)), total, None);
            if disjoint(&mut sub) {
                let plan = p.fill_gaps(sub, total, 1);
                if plan.len() >= 2
                    && plan.iter().all(|&(d, n, _)| matches!(n, 1 | 2 | 4) && r.aux.checked_add(d).is_some())
                {
                    let full = p.word(8);
                    if store {
                        let bits = self.reinterpret(value, full);
                        for (delta, n, _) in plan {
                            let piece = p.word(n);
                            let shifted =
                                if delta == 0 { bits } else { self.shift(BinaryOp::Shr, bits, delta, full) };
                            let narrowed = self.cast(shifted, CastKind::IntToInt, piece);
                            self.emit(InstRec::store(r.alias, ValueId(r.a), r.aux + delta, narrowed), piece);
                        }
                    } else {
                        let mut acc: Option<ValueId> = None;
                        for (delta, n, _) in plan {
                            let piece = p.word(n);
                            let ld = self.emit(InstRec::load(r.alias, ValueId(r.a), r.aux + delta), piece);
                            let wide = self.cast(ld, CastKind::IntToInt, full);
                            let shifted =
                                if delta == 0 { wide } else { self.shift(BinaryOp::Shl, wide, delta, full) };
                            acc = Some(match acc {
                                None => shifted,
                                Some(prev) => self.bin(BinaryOp::BitOr, prev, shifted, full),
                            });
                        }
                        let combined = acc.unwrap();
                        *self.f.inst_mut(v) = InstRec::cast(self.repr_cast(full, ty), combined);
                        self.insts.push(v);
                    }
                    return Some(());
                }
            }
        }

        // A 16-byte pair already has two registers. Split into two 8-byte words when:
        // - there is an overlapping <=8B access in the slot, OR
        // - it sits inside an unescaped multi-field aggregate/enum slot (> 16B, <= 128B) so
        //   each word promotes independently (unlocking `StorageLive` resets and constant len
        //   propagation for `Option<(&mut T, &mut [u8])>` / `ChunksExactMut` / `Zip`).
        // Smaller values must pass the subword legality checks before any instructions are added.
        let wide_agg_pair = p.max_slice_sroa > 64
            && !a.slot_non_promotable[si]
            && self.f.slots[si].size > 16
            && r.aux.checked_add(8).is_some()
            && off.checked_add(16).is_some_and(|end| end <= self.f.slots[si].size);
        let pair = is_aggregate_word_pair(self.f, ty)
            && (store || !r.is_pinned())
            && (wide_agg_pair || fields.iter().any(|&(o, n, _)| n <= 8 && o < off + 16 && o + n > off));
        let stride = if pair {
            8
        } else {
            if op == Opcode::CheckedBinOp || (!store && r.is_pinned()) { return None; }
            p.half_width(self.f, a, si, off, ty, r.aux)?
        };
        let half = p.word(stride);
        if store {
            let words = if pair {
                let vrec = self.f.inst(value);
                if matches!(vrec.op, Opcode::MakeSlice | Opcode::PackWords) {
                    let lo = ValueId(vrec.a);
                    let hi = ValueId(vrec.b);
                    if single_reg_layout(self.f, self.f.ty(lo)) == Some((8, false, 0))
                        && single_reg_layout(self.f, self.f.ty(hi)) == Some((8, false, 0))
                    {
                        [lo, hi]
                    } else {
                        [0, 1].map(|i| self.emit(InstRec::extract_word(value, i), half))
                    }
                } else {
                    [0, 1].map(|i| self.emit(InstRec::extract_word(value, i), half))
                }
            } else {
                let full = p.word(2 * stride);
                let bits = self.reinterpret(value, full);
                let lo = self.cast(bits, CastKind::IntToInt, half);
                let hi = self.shift(BinaryOp::Shr, bits, stride, full);
                [lo, self.cast(hi, CastKind::IntToInt, half)]
            };
            self.store_pair(r, stride, words, half);
        } else {
            let [lo, hi] = [0, stride].map(|d| self.emit(InstRec::load(r.alias, ValueId(r.a), r.aux + d), half));
            let packed = if pair {
                InstRec::pack_words(lo, hi)
            } else {
                let full = p.word(2 * stride);
                let [lo, hi] = [lo, hi].map(|x| self.cast(x, CastKind::IntToInt, full));
                let hi = self.shift(BinaryOp::Shl, hi, stride, full);
                let bits = InstRec::binop(BinaryOp::BitOr, false, lo.0, hi.0);
                if ty == full {
                    bits
                } else {
                    let combined = self.emit(bits, full);
                    InstRec::cast(self.repr_cast(full, ty), combined)
                }
            };
            *self.f.inst_mut(v) = packed;
            self.insts.push(v);
        }
        Some(())
    }

    fn split_copy(
        &mut self,
        p: &SplitPolicy,
        a: &SplitAccess,
        r: InstRec,
        snapshots: &HashMap<usize, TyId>,
        guided: bool,
    ) -> Option<()> {
        let f = &*self.f;
        let (dst, src, total) = copy_operands(f, r);
        let total = total.filter(|&t| t <= 256)?;
        let [from, to] = [src, dst].map(|addr| a.exact_slot_off[addr.index()]);
        let [read, write] = [from, to].map(|s| s.is_some_and(|(si, _)| !a.slot_non_promotable[si]));
        if !read && !write { return None; }
        let snapshot = to.or(from).and_then(|(si, _)| snapshots.get(&si).copied());
        let [source, dest] = [from, to].map(|slot| p.gather(f, a, slot, total, snapshot));
        let vector_copy = |fields: &[Slice]| {
            fields.len() <= 16
                && fields.iter().all(|&(_, n, ty)| matches!(n, 16 | 32 | 64) && f.vec_width_bits(ty).is_some())
                && fields.iter().map(|s| s.1).sum::<u32>() == total
        };
        // Larger non-vector copies need two private slots (up to 80B / <=10 words
        // when guided by observed scalar fields, staying inside x86-64's GPR budget).
        // Leave >32B copies against external pointers to `memcpyopt`.
        let is_vec = vector_copy(&source) || vector_copy(&dest);
        let allow_wide_copy = total <= p.max_slice_sroa
            && read
            && write
            && (total <= 48
                || from.is_some_and(|(si, _)| a.slot_acc[si].len() >= 2)
                || to.is_some_and(|(si, _)| a.slot_acc[si].len() >= 2));
        if total > 32 && !is_vec && !allow_wide_copy {
            return None;
        }

        let fallback = !guided && from.is_some() && to.is_some() && total <= 32;
        let fields = copy_fields(source, dest, fallback)?;
        let used = fields.iter().map(|s| s.1).sum::<u32>();
        let alignment = |slot: SlotOffset, private: bool| {
            let Some((si, 0)) = slot else { return 0 };
            let decl = &f.slots[si];
            if !private || !compound(f, decl.ty) {
                0
            } else if decl.align >= 8 {
                8
            } else if p.field_align && decl.align >= 4 && !fields.is_empty() && total.is_multiple_of(4) {
                4
            } else {
                0
            }
        };
        let align = alignment(from, read).max(alignment(to, write));
        let plan = p.fill_gaps(fields, total, align);
        // Cap scalar copy expansion to 10 pieces so wide structs never bloat `.text` or spill.
        if !is_vec && total > 32 && plan.len() > 10 {
            return None;
        }
        // Avoid paying for many small or misaligned loads of unused padding.
        if total >= 32
            && used <= total / 2
            && (plan.len() > (total / 8) as usize + 1
                || plan.iter().any(|&(off, n, _)| n >= 4 && !off.is_multiple_of(n)))
        {
            return None;
        }

        let [src_alias, dst_alias] =
            [from, to].map(|s| s.map_or(AliasDomain::SHARED_UNKNOWN, |(si, _)| f.slots[si].alias));
        // A raw copy can overlay bool, pointer and integer fields in different
        // variants. Keep float/vector banks and opaque snapshots intact.
        let first = self.insts.len();
        for (off, n, ty) in plan {
            let shape = self.f.types.shape(ty);
            let preserve = snapshot.is_some()
                || self.f.vec_width_bits(ty).is_some()
                || matches!((n, shape), (4, TypeShape::Float { bits: 32 }) | (8, TypeShape::Float { bits: 64 }));
            let split = !preserve
                && n == 16
                && self.f.types.vector_layout(ty).is_none()
                && (matches!(shape, TypeShape::Reference { .. }) || self.f.types.enum_layout(ty).is_some());
            let raw = if split {
                p.word(8)
            } else if !preserve && matches!(n, 1 | 2 | 4 | 8) {
                p.word(n)
            } else {
                ty
            };
            self.emit(InstRec::load(src_alias, src, off), raw);
            if split {
                self.emit(InstRec::load(src_alias, src, off + 8), raw);
            }
        }
        // Preserve all reads before the first write, even for aliases.
        for i in first..self.insts.len() {
            let load = self.insts[i];
            let off = self.f.inst(load).aux;
            self.emit(InstRec::store(dst_alias, dst, off, load), self.f.ty(load));
        }
        Some(())
    }
}

fn copy_operands(f: &Function, rec: InstRec) -> (ValueId, ValueId, Option<u32>) {
    let args = f.extra_slice(rec.a, rec.b);
    let bytes = const_scalar_of(f, ValueId(args[2]))
        .and_then(|count| count.checked_mul(u64::from(rec.aux)))
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n > 0);
    (ValueId(args[0]), ValueId(args[1]), bytes)
}

/// Split overlapping word pairs and constant-size copies before slot promotion.
fn sroa_split_slot_copies_and_pairs(func: &mut Function, stats: &mut ForwardStats, rpo: &[BlockId]) -> bool {
    if func.slots.is_empty() { return false; }
    let mut changed_any = false;
    // Up to three guided rounds propagate layouts along copy chains.
    // Splitting changes instructions, never the CFG or slot declarations.
    let policy = SplitPolicy::new(func);
    let mut new_insts = Vec::new();
    let mut guided_left = 3;
    let mut unchanged = None;
    loop {
        let guided_only = guided_left != 0;
        let fallback = unchanged.is_some();
        let analysis =
            unchanged.take().unwrap_or_else(|| SplitAccess::collect(func, rpo, &policy.pure_simd, policy.max_slice_sroa));
        let copy_blocks = &analysis.copy_blocks;
        let scan_pairs = !fallback && analysis.needs_pair_scan(func, policy.max_slice_sroa);
        if !scan_pairs && copy_blocks.is_empty() { break; }
        let snapshots = if !guided_only && !PassEnv::get().is_disabled("sroa_word_snapshot") {
            private_word_snapshots(func, rpo, &analysis.exact_slot_off, &analysis.slot_non_promotable)
        } else {
            HashMap::default()
        };
        let mut iter_changed = false;
        for &bb in if scan_pairs { rpo } else { copy_blocks } {
            let len = func.blocks[bb.index()].insts.len();
            new_insts.clear();
            new_insts.reserve(len);
            let mut block_modified = false;

            let cold = func.blocks[bb.index()].is_cold;
            for pos in 0..len {
                let v = func.blocks[bb.index()].insts[pos];
                let rec = func.inst(v);
                let mut b = Builder { f: func, insts: &mut new_insts };
                let changed = !rec.is_dead()
                    && match rec.op {
                        Opcode::Store | Opcode::Load => b.split_access(&policy, &analysis, v, rec).is_some(),
                        Opcode::CopyBytes if rec.b >= 3 && !cold => {
                            b.split_copy(&policy, &analysis, rec, &snapshots, guided_only).is_some()
                        }
                        _ => false,
                    };
                if changed {
                    block_modified = true;
                    if rec.op != Opcode::Load {
                        func.inst_mut(v).mark_dead();
                        if rec.op == Opcode::CopyBytes {
                            stats.dead_insts_removed += 1;
                        }
                    }
                } else {
                    new_insts.push(v);
                }
            }
            if block_modified {
                std::mem::swap(&mut func.blocks[bb.index()].insts, &mut new_insts);
                iter_changed = true;
            }
        }

        changed_any |= iter_changed;
        // At a fixed point only the unguided CopyBytes fallback can differ.
        if !guided_only || (!iter_changed && copy_blocks.is_empty()) { break; }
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
fn private_raw_store(f: &Function, addr: u32, tail: &[ValueId], single_use: impl Fn(ValueId) -> bool) -> bool {
    let [cast, store, ..] = *tail else { return false };
    let ptr = f.inst(cast);
    let st = f.inst(store);
    ptr.cast_kind() == Some(CastKind::PtrToPtr)
        && ptr.a == addr
        && !ptr.is_dead()
        && !ptr.is_pinned()
        && matches!(f.types.shape(f.ty(cast)), TypeShape::RawPointer { .. })
        && st.op == Opcode::Store
        && st.a == cast.0
        && st.aux == 0
        && !st.is_dead()
        && single_use(cast)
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
    single_use: impl Fn(ValueId) -> bool,
) -> bool {
    let mut seen = vec![false; func.blocks.len()];
    let mut work = vec![publish];
    while let Some(bb) = work.pop() {
        if seen[bb.index()] {
            if bb == publish { return false; }
            continue;
        }
        seen[bb.index()] = true;
        func.blocks[bb.index()].term.for_each_target(|t| work.push(t.block));
    }
    if accesses.any(|b| seen[b.index()]) { return false; }
    // Keep a single, uninterrupted lifetime through the new store. Explicit
    // escape markers may describe uses not visible in the ordinary def-use graph.
    for (bi, block) in func.blocks.iter().enumerate() {
        let mut published = seen[bi] && bi != publish.index();
        for (pos, v, rec) in func.live_positions(&block.insts) {
            if (rec.op == Opcode::Escape
                && origins.get(rec.a as usize) == Some(&Some(si))
                && !(func.inst(inst).op == Opcode::Call
                    && !published
                    && private_raw_store(func, rec.a, &block.insts[pos + 1..], &single_use)))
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

// Mixed enum stores can share a neutral SSA word, never the semantic
// discriminant or validity facts of a different enum.
enum EnumWord {
    Nullable,
    Tags(Vec<u64>),
}

fn enum_word_join(
    f: &Function,
    stores: &[(BlockId, ValueId, ValueId, usize)],
    join: BlockId,
    load: ValueId,
    bytes: u32,
) -> Option<EnumWord> {
    use kfrc_body::TagEncoding;
    if f.inst(load).is_pinned()
        || !stores.iter().all(|&(b, _, _, _)| {
            b != join && matches!(f.blocks[b.index()].term, Terminator::Goto(t) if t.block == join)
        })
    {
        return None;
    }
    let ty = f.ty(load);
    let layout = f.types.enum_layout(ty)?;
    let is_zero = |v: ValueId| f.types.shape(f.ty(v)).is_unsigned_int() && f.scalar_literal(v) == Some(0);
    if bytes == 8
        && let TagEncoding::Niche { untagged_variant, niche_variants, .. } = &layout.encoding
        && niche_variants.start() == niche_variants.end()
        && cfg_simplify::excludes_zero_word(f, ty, *untagged_variant)
        && stores.iter().any(|&(_, _, v, _)| is_zero(v))
        && stores.iter().all(|&(_, _, v, _)| is_zero(v) || f.types.shape(f.ty(v)).is_rust_pointer())
    {
        return Some(EnumWord::Nullable);
    }

    // The entire stored object must be one integer tag. Do not invent
    // padding, extract a payload, or turn pointers into integer literals.
    if !matches!(whole_integer_tag(f, ty)?.1, TagEncoding::Direct { .. } | TagEncoding::Niche { .. }) { return None; }
    let mask = kfrc_cfg_ir::abi::niche_tag_mask(&f.types, ty);
    let mut tags = Vec::with_capacity(stores.len());
    for &(_, _, v, _) in stores {
        let r = f.inst(v);
        let bits = if integer_word(f, f.ty(v), u64::from(bytes)) {
            f.scalar_literal(v)?
        } else if r.op == Opcode::MakeVariant
            && r.b == 0
            && let (_, TagEncoding::Direct { discriminants }) = whole_integer_tag(f, f.ty(v))?
        {
            *discriminants.get(r.aux as usize)?
        } else {
            return None;
        };
        tags.push(bits as u64 & mask);
    }
    Some(EnumWord::Tags(tags))
}

fn forward_load(f: &mut Function, stats: &mut ForwardStats, load: ValueId, src: ValueId, bitcast: bool) {
    if bitcast {
        *f.inst_mut(load) = InstRec::cast(CastKind::Transmute, src);
        f.set_fact(load, ValueFact::Unknown);
    } else {
        *f.inst_mut(load) = InstRec::new(Opcode::Copy, f.value_ptr_alias(src), 0, src.0, 0);
        f.set_fact(load, f.fact(src));
    }
    stats.loads_forwarded += 1;
}

// The escaping address might already be cast. Materialize through the
// original slot's pointee type and alias at the publication point.
fn materialize_slot(
    f: &mut Function,
    si: usize,
    off: u32,
    value: ValueId,
    store_ty: Option<TyId>,
    sites: impl IntoIterator<Item = (BlockId, usize)>,
) {
    let slot = &f.slots[si];
    let alias = slot.alias;
    let ptr =
        f.types.intern(TypeShape::PlaceAddress { pointee: slot.ty }, Some(kfrc_body::SizeAlign { size: 8, align: 8 }));
    let ty = store_ty.unwrap_or_else(|| f.types.intern_unit());
    for (bb, pos) in sites {
        let rec = InstRec::new(Opcode::SlotAddr, alias, si as u32, 0, 0);
        let addr = f.alloc_inst(rec, ptr, ValueFact::NonNull);
        let write = f.alloc_value(InstRec::store(alias, addr, off, value), ty);
        f.blocks[bb.index()].insts.splice(pos..pos, [addr, write]);
    }
}

fn overlaps((a, n): (u32, u32), (b, m): (u32, u32)) -> bool {
    a < b.saturating_add(m) && b < a.saturating_add(n)
}

fn promote_local_slots_once(func: &mut Function, stats: &mut ForwardStats, graph: &SlotGraph) -> bool {
    let n_slots = func.slots.len();
    let SlotGraph { dom, preds, reachable: in_rpo, has_loop } = graph;
    let mut promoted_any = false;

    // Track exact `(slot_idx, const_byte_off)` through `SlotAddr`, `Copy`, `PtrToPtr`, and `FieldAddr`!
    // C7: Also track `strict_field_ref` (true ONLY for clean `&s.field` chains that never crossed
    // `Cast(Transmute)` or non-`Reference` `Cast(PtrToPtr)`) so Field-Level Partial SROA never
    // trusts provenance across raw/transmuted pointers!
    let mut exact_slot_off: Vec<Option<(usize, u32)>> = vec![None; func.num_insts()];
    let mut any_slot_ptr: Vec<Option<usize>> = vec![None; func.num_insts()];
    let mut strict_field_ref: Vec<bool> = vec![false; func.num_insts()];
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
    let late_call = allow_late && *has_loop && !PassEnv::get().is_disabled("sroa_final_call");
    let mut publish = HashMap::default();
    for (si, s) in func.slots.iter().enumerate() {
        if s.is_indirect_ret || func.is_slot_retired(SlotId(si as u32)) || s.size == 0 {
            ineligible[si] = true;
        }
    }
    let typed_ref_pointee_size = |ty: TyId| {
        let TypeShape::Reference { pointee, .. } = func.types.shape(ty) else { return None };
        u32::try_from(func.types.size_of(*pointee)?).ok().filter(|&n| n != 0)
    };
    // `(bb, inst, val, pos, byte_off, byte_size)`
    let mut stores_of_slot: Vec<Vec<(BlockId, ValueId, ValueId, usize, u32, u32)>> = vec![Vec::new(); n_slots];
    // `(bb, inst, pos, byte_off, byte_size)`
    let mut loads_of_slot: Vec<Vec<(BlockId, ValueId, usize, u32, u32)>> = vec![Vec::new(); n_slots];
    // Wave 1-B: Track `StorageLive(si)` positions per slot so undef-safe field SROA
    // stops backward `live_in` propagation at fresh loop-iteration lifetimes (e.g.
    // `Option<u8>` in `for j in 0..32u8`) without injecting phantom loop-header phis!
    let mut storage_lives_of_slot: Vec<Vec<(BlockId, usize)>> = vec![Vec::new(); n_slots];

    let wrapper = |v, rec| {
        let arg = wrapper_operand(func, rec)?;
        let size = func.types.size_of(func.ty(v))?;
        (size == func.types.size_of(func.ty(arg))?).then_some(arg)
    };
    let reference = |v| matches!(func.types.shape(func.ty(v)), TypeShape::Reference { .. });
    // SSA definitions dominate their uses. Propagate origins and classify
    // their consumers in one RPO walk, including each terminator last.
    for &bb in &dom.rpo {
        let block = &func.blocks[bb.index()];
        for (pos, v, rec) in func.live_positions(&block.insts) {
            if let Some(field) = wrapper(v, rec) {
                exact_slot_off[v.index()] = exact_slot_off[field.index()];
                any_slot_ptr[v.index()] = any_slot_ptr[field.index()];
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
                _ if rec.is_copy_or_pointer_cast() => {
                    let base = rec.a as usize;
                    exact_slot_off[v.index()] = exact_slot_off[base];
                    any_slot_ptr[v.index()] = any_slot_ptr[base];
                    strict_field_ref[v.index()] = strict_field_ref[base]
                        && (rec.op == Opcode::Copy
                            || (rec.cast_kind() == Some(CastKind::PtrToPtr)
                                && reference(ValueId(rec.a))
                                && reference(v)));
                }
                Opcode::FieldAddr | Opcode::IndexAddr => {
                    let base = rec.a as usize;
                    any_slot_ptr[v.index()] = any_slot_ptr[base];
                    if let Some((si, _)) = exact_slot_off[base] {
                        let addr = projected_offset(func, rec, exact_slot_off[base]);
                        exact_slot_off[v.index()] = addr;
                        strict_field_ref[v.index()] = addr.is_some() && strict_field_ref[base];
                        ineligible[si] |= addr.is_none();
                    }
                }
                Opcode::Escape => {}
                Opcode::StorageLive => {
                    if (rec.aux as usize) < n_slots {
                        storage_lives_of_slot[rec.aux as usize].push((bb, pos));
                    }
                }
                Opcode::StorageDead => {}
                Opcode::Store | Opcode::Load => {
                    let store = rec.op == Opcode::Store;
                    if store && let Some(si) = any_slot_ptr[rec.b as usize] {
                        ineligible[si] |= !allow_late
                            || exact_slot_off[rec.b as usize] != Some((si, 0))
                            || !matches!(func.types.shape(func.slots[si].ty), TypeShape::Int { .. })
                            || publish.insert(si, (bb, v)).is_some();
                    }
                    // An exact slot proof is sufficient even after inlining
                    // has weakened the recorded alias to SHARED_UNKNOWN.
                    let base = rec.a as usize;
                    if let Some((si, off)) = projected_offset(func, rec, exact_slot_off[base]) {
                        let val = if store { ValueId(rec.b) } else { v };
                        let sz = func.types.size_of(func.ty(val)).map_or(8, |size| size.max(1) as u32);
                        if store {
                            stores_of_slot[si].push((bb, v, val, pos, off, sz));
                        } else {
                            loads_of_slot[si].push((bb, v, pos, off, sz));
                        }
                    } else if let Some(si) = any_slot_ptr[base] {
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
                                && let Some(psz) = typed_ref_pointee_size(func.ty(op))
                                && off.saturating_add(psz) <= func.slots[si].size
                            {
                                // Rust `&s.field` / `&mut s.field` provenance covers only `[off, off+psz)`:
                                // keep sibling fields eligible for Field-Level Partial SROA!
                                if !escaped_ranges[si].contains(&(off, psz)) {
                                    escaped_ranges[si].push((off, psz));
                                }
                            } else if late_call
                                && is_call
                                && !is_cold_blk
                                && !ineligible[si]
                                && block.loop_depth == 0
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
        for v in func.exit_values(&block.term) {
            if let Some(si) = any_slot_ptr[v.index()] {
                ineligible[si] = true;
            }
        }
    }

    // Validate all publications on the same immutable IR. Only an Escape
    // followed by a candidate private raw store needs current use counts.
    if !publish.is_empty() {
        let counts = std::cell::OnceCell::new();
        let can_publish = |si: usize, bb: BlockId, inst: ValueId| {
            let slot = &func.slots[si];
            let stores = &stores_of_slot[si];
            let loads = &loads_of_slot[si];
            // The object may be a newtype. Preserve its address and use
            // the actual integral access type throughout the SSA chain.
            let Some(&(_, _, first, ..)) = stores.first() else { return false };
            let word = func.ty(first);
            if func.inst(inst).op == Opcode::Call {
                if !matches!(func.types.shape(word), TypeShape::Int { .. })
                    || !func.types.size_align(word).is_some_and(|sa| sa.size == u64::from(slot.size))
                    || func.types.semantic().is_union(slot.ty)
                    || func.types.semantic().is_enum(slot.ty)
                {
                    return false;
                }
            } else if word != slot.ty {
                return false;
            }
            // Only whole, initialized integer words. Partial writes, another
            // escape, or an access reachable after publication would need
            // additional memory state. Require a loop to pay for the rewrite.
            if !escaped_ranges[si].is_empty()
                || !cold_escape_blocks[si].is_empty()
                || !slot.alias.is_local()
                || !matches!(slot.size, 1 | 2 | 4 | 8)
                || stores.len() < 2
                || loads.is_empty()
                || !stores.iter().any(|&(b, ..)| func.blocks[b.index()].loop_depth > 0)
                || stores.iter().any(|&(_, _, val, _, off, sz)| off != 0 || sz != slot.size || func.ty(val) != word)
                || loads.iter().any(|&(_, v, _, off, sz)| {
                    off != 0 || sz != slot.size || func.ty(v) != word || func.inst(v).is_pinned()
                })
            {
                return false;
            }
            is_last_slot_use(
                func,
                si,
                bb,
                inst,
                &any_slot_ptr,
                stores.iter().map(|s| s.0).chain(loads.iter().map(|l| l.0)),
                |cast| counts.get_or_init(|| func.use_counts_and_visit(&dom.rpo, |_, _| {}))[cast.index()] == 1,
            )
        };
        for (&si, &(bb, inst)) in &publish {
            if !ineligible[si] && !can_publish(si, bb, inst) {
                ineligible[si] = true;
            }
        }
    }

    let mut subword_plans = HashMap::default();
    for si in 0..n_slots {
        if ineligible[si] { continue; }
        let has_field_escapes = !escaped_ranges[si].is_empty();
        let has_cold_escapes = !cold_escape_blocks[si].is_empty();
        let publication = publish.get(&si).copied();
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
        if stores_of_slot[si].is_empty() { continue; }

        // Preserve first-use order for block parameters (stores before loads).
        let stores = &stores_of_slot[si];
        let loads = &loads_of_slot[si];
        let mut fields = Vec::new();
        let mut has_overlap = false;
        for field in stores.iter().map(|s| (s.4, s.5)).chain(loads.iter().map(|l| (l.3, l.4))) {
            if !fields.contains(&field) {
                has_overlap |= fields.iter().any(|&prev| overlaps(prev, field));
                fields.push(field);
            }
        }

        if has_overlap {
            if !has_field_escapes && !has_cold_escapes {
                subword::plan(
                    func,
                    dom,
                    si,
                    &mut fields,
                    &stores_of_slot[si],
                    &loads_of_slot[si],
                    &storage_lives_of_slot[si],
                    &mut subword_plans,
                );
            }
            continue;
        }

        // For Cold-Branch Materialization (Lightweight PEA): verify every cold block touching
        // or escaping `si` is a direct cold-entry block (all reachable preds are non-cold) and
        // no store to `si` occurs inside any cold block!
        let entries = &mut cold_escape_blocks[si];
        if has_cold_escapes {
            let cold = |bb: BlockId| func.blocks[bb.index()].is_cold;
            if stores.iter().any(|s| cold(s.0)) { continue; }
            for &(bb, ..) in loads {
                if cold(bb) && !entries.contains(&bb) {
                    entries.push(bb);
                }
            }
            if !entries.iter().all(|bb| {
                let mut incoming = preds[bb.index()].iter().copied().filter(|p| in_rpo[p.index()]);
                incoming.clone().next().is_some() && incoming.all(|p| !cold(p))
            }) {
                continue;
            }
        }
        let private = !has_field_escapes && !has_cold_escapes;
        // Promote each disjoint `(off, sz)` field independently!
        let mut all_fields_promoted = private && publication.is_none();
        for &(foff, fsz) in &fields {
            if escaped_ranges[si].iter().any(|&range| overlaps((foff, fsz), range)) { continue; }
            let fstores: Vec<_> = stores
                .iter()
                .filter_map(|&(b, inst, sv, pos, off, sz)| ((off, sz) == (foff, fsz)).then_some((b, inst, sv, pos)))
                .collect();
            let mut floads: Vec<_> = loads
                .iter()
                .filter_map(|&(b, inst, pos, off, sz)| ((off, sz) == (foff, fsz)).then_some((b, inst, pos)))
                .collect();

            // A dominating store may supply the same bits viewed through a
            // different enum type. Keep that bitcast explicit; a Copy would
            // reuse the source enum's discriminant when the value is reduced.
            let mixed_enum =
                floads.iter().map(|&(_, l, _)| func.ty(l)).find(|&ty| func.types.semantic().is_enum(ty)).is_some_and(
                    |ty| {
                        fstores.iter().any(|&(_, _, v, _)| func.ty(v) != ty)
                            || floads.iter().any(|&(_, l, _)| func.ty(l) != ty)
                    },
                );
            let enum_word = if mixed_enum
                && fstores.len() > 1
                && let [(join, load, _)] = floads[..]
                && all_fields_promoted
                && foff == 0
                && matches!(fsz, 1 | 2 | 4 | 8)
                && func.slots[si].ty == func.ty(load)
                && func.slots[si].size == fsz
                && !PassEnv::get().is_disabled("sroa_niche_word")
            {
                enum_word_join(func, &fstores, join, load, fsz)
            } else {
                None
            };
            let mixed_scalar_enum = mixed_enum
                && enum_word.is_none()
                && !has_cold_escapes
                && fstores.len() > 1
                && matches!(fsz, 1 | 2 | 4 | 8)
                && fstores.iter().all(|&(_, _, sv, _)| {
                    !func.types.shape(func.ty(sv)).is_address()
                        && !matches!(func.inst(sv).op, Opcode::MakeVariant | Opcode::MakeAggregate)
                })
                && floads.iter().all(|&(_, lv, _)| {
                    !func.inst(lv).is_pinned() && !func.types.shape(func.ty(lv)).is_address()
                });
            if has_cold_escapes {
                // Retain loads in the cold blocks, where the original slot
                // must be materialized before any instruction can read it.
                if fstores.len() != 1 || mixed_enum { continue; }
                floads.retain(|l| !func.blocks[l.0.index()].is_cold);
            } else if mixed_enum && enum_word.is_none() && !mixed_scalar_enum && fstores.len() != 1 {
                all_fields_promoted = false;
                continue;
            } else if floads.is_empty() {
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
                let can_zero_undef_int = private
                    && floads.iter().all(|&(_, l_inst, _)| {
                        !func.inst(l_inst).is_pinned()
                            && matches!(func.types.shape(func.ty(l_inst)), TypeShape::Int { .. })
                    });
                if can_zero_undef_int {
                    let c0 = func.add_const(ConstData::Scalar(0));
                    for &(_, l_inst, _) in &floads {
                        func.insts_mut()[l_inst.index()] = InstRec::new(Opcode::Const, AliasDomain::NONE, c0.0, 0, 0);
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
            let fat_ptr = |ty| func.types.shape(ty).is_rust_pointer() && func.types.size_of(ty) == Some(16);
            let allow_signedness_cast = !has_cold_escapes && !PassEnv::get().is_disabled("phi_three_way_cmp");
            let compatible = |ty, read: bool| {
                if ty == slot_ty || (fat_ptr(slot_ty) && fat_ptr(ty)) { return true; }
                let Some(layout) = slot_layout else { return false };
                let Some(other) = single_reg_layout(func, ty) else { return false };
                // Two-word aggregates require identity. A byte load can
                // change signedness only via the explicit transmute below.
                ((layout.0 <= 8 || layout.2 == 2) && layout == other)
                    || (read && allow_signedness_cast && matches!((layout, other), ((1, _, 0), (1, _, 0))))
            };
            let all_compat = fstores.iter().all(|s| compatible(func.ty(s.2), false))
                && floads.iter().all(|l| compatible(func.ty(l.1), true));
            // Literal tags are rebuilt from complete physical bits, so
            // the signedness of the original operands is immaterial.
            if !all_compat && !matches!(enum_word, Some(EnumWord::Tags(_))) {
                all_fields_promoted = false;
                continue;
            }

            // A single dominating definition can replace every hot load.
            // An escaping cold path needs a store at each direct cold entry.
            if let [(bb, store, value, pos)] = fstores[..]
                && floads.iter().all(|&(lb, _, lp)| if lb == bb { pos < lp } else { dom.dominates(bb, lb) })
                && entries.iter().all(|&cb| cb != bb && dom.dominates(bb, cb))
            {
                for &(_, load, _) in &floads {
                    let ty = func.ty(load);
                    let cast = (mixed_enum && ty != slot_ty)
                        || (allow_signedness_cast && single_reg_layout(func, ty) != slot_layout);
                    forward_load(func, stats, load, value, cast);
                }
                if has_cold_escapes {
                    materialize_slot(func, si, foff, value, None, entries.iter().map(|&cb| (cb, 0)));
                }
                func.inst_mut(store).mark_dead();
                promoted_any = true;
                continue;
            }
            if has_cold_escapes || (mixed_enum && enum_word.is_none() && !mixed_scalar_enum) || slot_layout.is_none() {
                all_fields_promoted = false;
                continue;
            }

            let n_blocks = func.blocks.len();
            let mut block_last_store: Vec<Option<ValueId>> = vec![None; n_blocks];
            for &(s_bb, _, sv, _) in &fstores {
                block_last_store[s_bb.index()] = Some(sv);
            }
            // Wave 1-B: For unescaped single-register scalar/vector local slots, `StorageLive(si)`
            // begins a fresh uninitialized lifetime (all fields become `undef`, soundly refined
            // to `Const(0)` of neutral raw integer type). Stopping backward `live_in` at
            // `StorageLive(si)` promotes loop-local `Option<u8>` / `Option<T>` payloads cleanly
            // without injecting loop-carried phis!
            let can_reset = private && matches!(slot_layout, Some((1 | 2 | 4 | 8, _, _) | (16 | 32 | 64, _, 2)));
            let resets = if can_reset { &storage_lives_of_slot[si][..] } else { &[] };
            let mut block_exit_is_sl_undef = vec![false; n_blocks];
            if !resets.is_empty() {
                let mut last_store = vec![None; n_blocks];
                for &(bb, _, _, pos) in &fstores {
                    last_store[bb.index()] = Some(pos);
                }
                for &(bb, pos) in resets {
                    block_exit_is_sl_undef[bb.index()] = last_store[bb.index()].is_none_or(|st| pos > st);
                }
            }
            let mut live_in = vec![false; n_blocks];
            let mut work = Vec::new();
            let mut used_sl_undef = false;
            if let Some((bb, _)) = publication {
                // Virtual load at block entry. is_last_slot_use excludes any
                // local writes in the publishing block itself.
                live_in[bb.index()] = true;
                work.push(bb);
            }
            use reaching::Source;
            let sources = || reaching::sources(&dom.rpo_pos, &fstores, resets, &floads);
            for (bb, _, source) in sources() {
                match source {
                    Source::Input if !live_in[bb.index()] => {
                        live_in[bb.index()] = true;
                        work.push(bb);
                    }
                    Source::Reset => used_sl_undef = true,
                    _ => {}
                }
            }
            used_sl_undef |=
                reaching::trace(preds, in_rpo, &block_last_store, &block_exit_is_sl_undef, &mut live_in, work);
            let all_live_defined = !live_in[0];
            let live_in_count = live_in.iter().filter(|&&b| b).count();
            let live_in_hits_loop_header = (0..n_blocks).any(|bi| {
                live_in[bi]
                    && in_rpo[bi]
                    && preds[bi].iter().any(|&p| in_rpo[p.index()] && dom.rpo_pos[p.index()] >= dom.rpo_pos[bi])
            });
            let is_small_gpr_scalar = func.slots[si].size <= 16 && matches!(slot_layout, Some((1 | 2 | 4 | 8, _, 0)));
            // Entry undef needs the stricter fill budget. A lifetime reset
            // can also stop liveness at a small scalar or a short acyclic slice.
            let short = live_in_count <= 3 && !live_in_hits_loop_header && all_live_defined;
            let bounded = all_live_defined && (!used_sl_undef || is_small_gpr_scalar || short);
            let can_fill = if is_small_gpr_scalar { private && live_in_count <= 6 } else { can_reset && short };
            let needs_undef_zero = !all_live_defined || used_sl_undef;
            if (needs_undef_zero && (publication.is_some() || enum_word.is_some() || mixed_scalar_enum))
                || (!bounded && !can_fill)
            {
                all_fields_promoted = false;
                continue;
            }
            let uniform_stores = !needs_undef_zero && fstores.iter().all(|&(_, _, sv, _)| func.ty(sv) == slot_ty);
            let uniform_reads = floads.iter().all(|&(_, li, _)| func.ty(li) == slot_ty);
            // A raw word *read* does not invalidate the provenance of the values
            // stored on every incoming edge. Mixed writes or an undef predecessor
            // still require a neutral representation (e.g. the null niche of None).
            let written_nonzero = enum_word.is_none()
                && uniform_stores
                && !uniform_reads
                && slot_layout.is_some_and(|(size, _, bank)| size <= 8 && bank == 0)
                && !func.types.semantic().is_union(slot_ty)
                && (matches!(func.types.shape(slot_ty), TypeShape::Reference { .. })
                    || func
                        .types
                        .scalar_valid_range(slot_ty)
                        .is_some_and(|r| r.bits() <= 64 && r.start() > 0 && r.start() <= r.end()));
            let (phi_ty, bp_fact) = if written_nonzero && !mixed_scalar_enum {
                (slot_ty, ValueFact::NonNull)
            } else if uniform_stores && uniform_reads && !mixed_scalar_enum {
                (slot_ty, type_value_fact(func, slot_ty))
            } else if let Some((sz @ (1 | 2 | 4 | 8), signed, 0)) = slot_layout {
                let signed = signed && !needs_undef_zero && enum_word.is_none() && !mixed_scalar_enum;
                let ty = func.types.intern_word(sz, signed);
                (ty, ValueFact::Unknown)
            } else {
                (slot_ty, ValueFact::Unknown)
            };
            // Reaching definitions above proved a store on every path.
            // Only the last store on each edge is observable at the join.
            if let Some(EnumWord::Tags(tags)) = enum_word.as_ref() {
                for (&(b, _, v, _), &bits) in fstores.iter().zip(tags) {
                    if block_last_store[b.index()] == Some(v)
                        && (func.ty(v) != phi_ty || func.scalar_literal(v) != Some(u128::from(bits)))
                    {
                        block_last_store[b.index()] = Some(crate::reducers::emit_scalar_const(func, b, bits, phi_ty));
                    }
                }
            } else if mixed_scalar_enum {
                for &(b, _, v, _) in &fstores {
                    if block_last_store[b.index()] == Some(v) && func.ty(v) != phi_ty {
                        let cast = func.emit(b, InstRec::cast(CastKind::Transmute, v), phi_ty);
                        block_last_store[b.index()] = Some(cast);
                    }
                }
            }
            let undef_zero: Option<ValueId> = if needs_undef_zero {
                let cid = func.consts.len() as u32;
                let (cdata, cfact) = if func.vec_width_bits(phi_ty).is_some() {
                    (ConstData::VecZero, ValueFact::Unknown)
                } else {
                    (ConstData::Scalar(0), ValueFact::Const(0))
                };
                func.consts.push(cdata);
                let zv = func.alloc_inst(InstRec::new(Opcode::Const, AliasDomain::NONE, cid, 0, 0), phi_ty, cfact);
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
            for &bb in &dom.rpo {
                let out_v = if block_exit_is_sl_undef[bb.index()] {
                    undef_zero
                } else {
                    block_last_store[bb.index()].or(entry_val[bb.index()])
                };
                let mut term = std::mem::replace(&mut func.blocks[bb.index()].term, Terminator::Unreachable);
                term.for_each_target_mut(|t| {
                    if t.block != BlockId(0) && live_in[t.block.index()] {
                        let v = out_v.expect("verified live_in predecessor has exit_val");
                        t.args = func.append_edge_arg(t.args, v);
                    }
                });
                func.blocks[bb.index()].term = term;
            }

            if let Some((bb, inst)) = publication {
                let value = entry_val[bb.index()].expect("defined at publication");
                let pos = func.blocks[bb.index()].insts.iter().position(|&v| v == inst).unwrap();
                materialize_slot(func, si, 0, value, Some(func.ty(fstores[0].1)), [(bb, pos)]);
            }
            for &(_, inst, _, _) in &fstores {
                func.inst_table.get_mut(inst).mark_dead();
            }
            for (bb, v, source) in sources() {
                let src = match source {
                    Source::Input => entry_val[bb.index()],
                    Source::Written(value) => Some(value),
                    Source::Reset => undef_zero,
                }
                .expect("verified load has reaching def");
                let needs_transmute = enum_word.is_some()
                    || (mixed_scalar_enum && func.ty(v) != func.ty(src))
                    || (allow_signedness_cast
                        && single_reg_layout(func, func.ty(v)) != single_reg_layout(func, func.ty(src)));
                forward_load(func, stats, v, src, needs_transmute);
                promoted_any = true;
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
            if rec.is_dead() { continue; }
            let slot = match rec.op {
                Opcode::Escape => any_slot_ptr.get(rec.a as usize).copied().flatten(),
                Opcode::StorageLive | Opcode::StorageDead => Some(rec.aux as usize),
                _ => None,
            };
            if slot.is_some_and(|si| si < n_slots && func.is_slot_retired(SlotId(si as u32))) {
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
