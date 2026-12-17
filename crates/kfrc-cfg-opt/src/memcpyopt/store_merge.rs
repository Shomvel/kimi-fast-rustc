use super::*;

mod splat;
use splat::{ByteSplatSrc, splat_runs, word_splat};

/// Coalesce groups of eight identical byte stores, retaining one shared
/// broadcast for all the complete groups in a run.
pub(super) fn run_splat_store_coalesce(func: &mut Function, stats: &mut MemcpyOptStats) {
    let mut u64_ty_cache = None;
    for bi in 0..func.blocks.len() {
        let insts = &func.blocks[bi].insts;
        let mut plans = Vec::new();
        let byte = |f: &Function, v| f.scalar_int_info(f.ty(v)).map(|_| v);
        splat_runs(func, insts, 1, byte, |base, val, alias, run| {
            let mut offsets = Vec::new();
            let mut dead = Vec::new();
            let mut last = 0;
            for chunk in run.chunks(8, 8) {
                offsets.push(chunk.offset);
                last = last.max(chunk.last);
                dead.extend(chunk.stores);
            }
            if !offsets.is_empty() {
                plans.push((last, base, val, alias, offsets, dead));
            }
        });
        if plans.is_empty() {
            continue;
        }

        let u64_ty =
            *u64_ty_cache.get_or_insert_with(|| func.types.intern_int(IntegerWidth::W64, false));
        let u8_ty = func.types.intern_int(IntegerWidth::W8, false);
        let unit_ty = func.types.intern_unit();
        let has_avx2 = func.target_features.has_avx2();
        rewrite(
            func,
            bi,
            plans,
            |func, (last_pos, base_ptr, val, alias, chunks, dead_stores)| {
                for dv in dead_stores {
                    func.insts_mut()[dv.index()].mark_dead();
                    stats.dead_slot_writes_removed += 1;
                }
                // Avoid a sequence of narrow stores before a vector reload.
                let is_contig_32 = has_avx2
                    && chunks.len() == 4
                    && chunks[1] == chunks[0].saturating_add(8)
                    && chunks[2] == chunks[0].saturating_add(16)
                    && chunks[3] == chunks[0].saturating_add(24);
                let is_contig_16 = chunks.len() == 2 && chunks[1] == chunks[0].saturating_add(8);
                if is_contig_32 || is_contig_16 {
                    let vec_ty = func.intern_simd_ty(u8_ty, if is_contig_32 { 32 } else { 16 });
                    let src = if kfrc_cfg_ir::pointer::scalar_const_u64(func, val) == Some(0) {
                        ByteSplatSrc::Zero
                    } else {
                        ByteSplatSrc::DynamicByte(val)
                    };
                    let vec_val = splat(func, u8_ty, vec_ty, src);
                    func.alloc_value(InstRec::store(alias, base_ptr, chunks[0], vec_val), unit_ty);
                    stats.narrow_or_inplace_copies += 1;
                    return last_pos;
                }
                let widened = func.alloc_value(InstRec::cast(CastKind::IntToInt, val), u64_ty);
                let mask_c = func.alloc_scalar(0xff, u64_ty);
                let masked = func.alloc_value(
                    InstRec::binop(BinaryOp::BitAnd, false, widened.0, mask_c.0),
                    u64_ty,
                );
                let mult_c = func.alloc_scalar(0x0101_0101_0101_0101, u64_ty);
                let word = func.alloc_value(
                    InstRec::binop(BinaryOp::Mul, false, masked.0, mult_c.0),
                    u64_ty,
                );
                for off in chunks {
                    func.alloc_value(InstRec::store(alias, base_ptr, off, word), unit_ty);
                    stats.narrow_or_inplace_copies += 1;
                }
                last_pos
            },
        );
    }
}

mod adjacent;
use adjacent::{Mode, Types, merge, transparent};
use kfrc_body::TyId;

/// Allocate replacement instructions in plan order, then splice each
/// contiguous range at its last store. Sorting positions after allocation
/// keeps ValueIds stable when address order differs from execution order.
fn rewrite<P>(
    f: &mut Function,
    bi: usize,
    plans: Vec<P>,
    mut emit: impl FnMut(&mut Function, P) -> usize,
) -> u32 {
    let count = plans.len() as u32;
    let mut edits = Vec::with_capacity(plans.len());
    for plan in plans {
        let start = f.num_insts() as u32;
        let pos = emit(f, plan);
        edits.push((pos, start..f.num_insts() as u32));
    }
    edits.sort_by_key(|e| e.0);
    let mut edits = edits.into_iter().peekable();
    let old = std::mem::take(&mut f.blocks[bi].insts);
    let mut insts = Vec::with_capacity(old.len() + 8);
    for (pos, id) in old.into_iter().enumerate() {
        if !f.inst(id).is_dead() {
            insts.push(id);
        }
        while let Some((_, range)) = edits.next_if(|e| e.0 == pos) {
            insts.extend(range.map(ValueId));
        }
    }
    f.blocks[bi].insts = insts;
    count
}

fn vector_constant(f: &mut Function, ty: TyId, bits: u128) -> ValueId {
    let data = if bits == 0 {
        ConstData::VecZero
    } else {
        ConstData::Scalar(bits)
    };
    let id = f.add_const(data);
    f.alloc_value(
        InstRec::new(Opcode::Const, AliasDomain::NONE, id.0, 0, 0),
        ty,
    )
}

fn splat(f: &mut Function, byte: TyId, ty: TyId, src: ByteSplatSrc) -> ValueId {
    let b = match src {
        ByteSplatSrc::Zero => return vector_constant(f, ty, 0),
        ByteSplatSrc::ConstByte(b) => f.alloc_scalar(u128::from(b), byte),
        ByteSplatSrc::DynamicByte(v) => v,
    };
    f.alloc_value(InstRec::vec_unary(kfrc_body::Simd128Op::Splat8, b), ty)
}

/// Merge narrow integers and contiguous load/store pairs before considering
/// vector stores. Pair matching must see any wider stores produced in the
/// first pass. A vector needs all 16 bytes known or a zero tail after lane 0.
pub fn run_store_merge(f: &mut Function) -> u32 {
    let mut total = 0;
    let mut types = Types::default();
    for bi in 0..f.blocks.len() {
        let (mut loads, mut stores) = (0, 0);
        for &v in &f.blocks[bi].insts {
            let r = f.inst(v);
            if r.is_dead() {
                continue;
            }
            match r.op {
                Opcode::Store => stores += 1,
                Opcode::Load => loads += 1,
                _ => {}
            }
            if stores >= 2 && loads >= 2 {
                break;
            }
        }
        if stores >= 2 {
            total += merge(f, bi, Mode::Constant, &mut types);
            if loads >= 2 {
                total += merge(f, bi, Mode::Copy, &mut types);
            }
        }
    }
    if f.target_features.has_avx2() || f.has_opcode_flag(FuncFlags::HAS_SIMD) {
        total += run_u64_splat_to_vec_promote(f);
        for bi in 0..f.blocks.len() {
            if f.blocks[bi]
                .insts
                .iter()
                .filter(|&&v| {
                    let r = f.inst(v);
                    r.op == Opcode::Store && !r.is_dead()
                })
                .nth(1)
                .is_some()
            {
                total += merge(f, bi, Mode::Vector, &mut types);
            }
        }
    }
    if f.target_features.has_avx2()
        && !kfrc_cfg_ir::PassEnv::get().is_disabled("simd_const_broadcast")
    {
        total += broadcast_repeated_halves(f);
    }
    if total > 0 {
        f.recompute_uses();
    }
    total
}

/// After constant store merging, a local 256-bit literal can be two identical
/// 128-bit constants stored to a temporary and immediately read back as a YMM.
/// Broadcast the first constant directly, without widening any memory access.
fn broadcast_repeated_halves(f: &mut Function) -> u32 {
    use kfrc_body::Simd128Op;

    if !f
        .slots
        .iter()
        .any(|s| s.size == 32 && s.align >= 32 && !s.is_indirect_ret)
    {
        return 0;
    }
    let half_bits = |v: ValueId| {
        let r = f.inst(v);
        if r.op == Opcode::Const && f.vec_width_bits(f.ty(v)) == Some(128) {
            match f.consts[r.aux as usize] {
                ConstData::Scalar(bits) => return Some(bits),
                ConstData::VecZero => return Some(0),
                _ => {}
            }
        }
        None
    };
    let mut candidates = Vec::new();
    for bb in f.compute_rpo() {
        let mut stores = [ValueId::NONE; 2];
        for &v in &f.blocks[bb.index()].insts {
            let r = f.inst(v);
            if r.is_dead() || r.op == Opcode::Const {
                continue;
            }
            if r.op == Opcode::Store {
                stores = [stores[1], v];
                continue;
            }
            let [lo, hi] = std::mem::replace(&mut stores, [ValueId::NONE; 2]);
            if r.op != Opcode::Load || r.is_pinned() || !lo.is_valid() || r.aux != 0 {
                continue;
            }
            let (a, b) = (f.inst(lo), f.inst(hi));
            let addr = ValueId(r.a);
            let base = f.inst(addr);
            if base.op != Opcode::SlotAddr
                || a.a != r.a
                || b.a != r.a
                || (a.aux, b.aux) != (0, 16)
                || !r.alias.is_local()
                || a.alias != r.alias
                || b.alias != r.alias
                || f.vec_width_bits(f.ty(v)) != Some(256)
            {
                continue;
            }
            let sid = SlotId(base.aux);
            let slot = &f.slots[sid.index()];
            if slot.size != 32
                || slot.align < 32
                || slot.ty != f.ty(v)
                || slot.is_indirect_ret
                || f.is_slot_retired(sid)
            {
                continue;
            }
            let half = ValueId(a.b);
            if let Some(bits) = half_bits(half)
                && half_bits(ValueId(b.b)) == Some(bits)
            {
                candidates.push((sid, addr, lo, hi, v, half));
            }
        }
    }
    if candidates.is_empty() {
        return 0;
    }

    // Count slot definitions by identity, not alias tags (local(*) can be
    // shared). Reject a second address or any lifetime marker. Fresh uses
    // include terminators, edge arguments and all derived pointers.
    let mut refs = vec![0u32; f.slots.len()];
    for r in f.insts() {
        if !r.is_dead()
            && matches!(
                r.op,
                Opcode::SlotAddr | Opcode::StorageLive | Opcode::StorageDead
            )
        {
            refs[r.aux as usize] += 1;
        }
    }
    f.recompute_uses();
    let mut changed = 0;
    for (sid, addr, lo, hi, load, half) in candidates {
        if refs[sid.index()] != 1
            || f.inst(addr).uses != 3
            || f.inst(lo).uses != 0
            || f.inst(hi).uses != 0
        {
            continue;
        }
        *f.inst_mut(load) = InstRec::vec_unary(Simd128Op::Broadcast128, half);
        f.set_fact(load, ValueFact::Unknown);
        f.mark_dead(lo);
        f.mark_dead(hi);
        f.mark_dead(addr);
        f.retire_slot(sid);
        changed += 1;
    }
    changed
}

/// Combine adjacent, proven repeated-byte words into one vector store.
fn run_u64_splat_to_vec_promote(func: &mut Function) -> u32 {
    let has_avx2 = func.target_features.has_avx2();
    let mut promoted = 0u32;
    let mut u8_ty_cache = None;
    let mut unit_ty_cache = None;

    for bi in 0..func.blocks.len() {
        let insts = &func.blocks[bi].insts;
        let mut plans = Vec::new();
        splat_runs(func, insts, 8, word_splat, |base, src, alias, run| {
            let min = if src == ByteSplatSrc::Zero { 4 } else { 2 };
            let max = if has_avx2 { 4 } else { 2 };
            plans.extend(run.chunks(min, max).map(|chunk| (base, src, alias, chunk)));
        });
        if plans.is_empty() {
            continue;
        }

        let u8_ty =
            *u8_ty_cache.get_or_insert_with(|| func.types.intern_int(IntegerWidth::W8, false));
        let unit_ty = *unit_ty_cache.get_or_insert_with(|| func.types.intern_unit());

        promoted += rewrite(func, bi, plans, |func, (base, src, alias, chunk)| {
            for v in chunk.stores {
                func.insts_mut()[v.index()].mark_dead();
            }
            let ty = func.intern_simd_ty(u8_ty, chunk.lanes * 8);
            let value = splat(func, u8_ty, ty, src);
            func.alloc_value(InstRec::store(alias, base, chunk.offset, value), unit_ty);
            chunk.last
        });
    }
    promoted
}
