//! Heap allocation optimizations (`heapfwd`, Loop-Carried Perceus + 128B Stack Scratch,
//! plus intra-block Perceus/heap2stack in `loops/mod.rs`).

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{BinaryOp, CastKind, IntegerWidth, SizeAlign, TypeOracle, TypeShape};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, CompileTier, ConstData, DomTree, Function, HeapAllocKind, InstRec, JumpTarget, Opcode,
    RangeU32, StackSlotDecl, Terminator, ValueFact, ValueId, decode_cast, encode_binop,
    encode_cast,
};

use crate::forward::CalleeProvider;

/// Check if `ptr` transitively derives from an entry parameter marked in `mask`.
fn ptr_from_param_mask(func: &Function, mut ptr: ValueId, mask: u64) -> bool {
    if mask == 0 {
        return false;
    }
    for _ in 0..8 {
        if !ptr.is_valid() || ptr.index() >= func.num_insts() {
            return false;
        }
        let rec = func.inst(ptr);
        match rec.op {
            Opcode::Param => {
                let pi = rec.aux as usize;
                return pi < 64 && (mask & (1u64 << pi)) != 0;
            }
            Opcode::Copy | Opcode::SlicePtr | Opcode::FieldAddr | Opcode::IndexAddr => {
                ptr = ValueId(rec.a);
            }
            Opcode::Cast
                if matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ) =>
            {
                ptr = ValueId(rec.a);
            }
            Opcode::Field
                if func
                    .types
                    .size_align(func.ty(ptr))
                    .is_some_and(|sa| sa.size == 8)
                    && func
                        .types
                        .aggregate(func.ty(ValueId(rec.a)))
                        .and_then(|agg| agg.fields.get(rec.aux as usize))
                        .is_some_and(|f| f.offset == 0) =>
            {
                ptr = ValueId(rec.a);
            }
            _ => return false,
        }
    }
    false
}

/// 4. `heapfwd`: Forward read-only heap clones (`HeapAlloc` + `CopyBytes` + read-only uses + `HeapFree`)
///    directly to the source pointer and eliminate the temporary allocation + copy + free.
pub fn run_heapfwd(func: &mut Function) -> u32 {
    let mut forwarded = 0u32;
    let dom = DomTree::build(func);

    // Map each ValueId to its owning block and position.
    let mut val_loc: Vec<(BlockId, usize)> = vec![(BlockId::NONE, 0); func.num_insts()];
    for (bi, blk) in func.blocks.iter().enumerate() {
        for &p in &blk.params {
            val_loc[p.index()] = (BlockId(bi as u32), 0);
        }
        for (ii, &v) in blk.insts.iter().enumerate() {
            val_loc[v.index()] = (BlockId(bi as u32), ii);
        }
    }

    // Collect candidate `HeapAlloc` instructions.
    let mut allocs: Vec<(BlockId, usize, ValueId)> = Vec::new();
    for (bi, blk) in func.blocks.iter().enumerate() {
        for (ii, &v) in blk.insts.iter().enumerate() {
            let r = func.inst(v);
            if !r.is_dead() && r.op == Opcode::HeapAlloc {
                allocs.push((BlockId(bi as u32), ii, v));
            }
        }
    }

    for (alloc_bb, alloc_pos, alloc_v) in allocs {
        // Restrict to intra-block patterns (covers the dominant short-lived `String`/`Box<str>` clone
        // compared and dropped in the same block, with exact zero-aliasing proof).
        let blk_insts = &func.blocks[alloc_bb.index()].insts;
        let mut derived: HashSet<ValueId> = HashSet::default();
        derived.insert(alloc_v);

        let mut copy_idx: Option<(usize, ValueId, ValueId)> = None; // (idx, copy_v, src_v)
        let mut free_idx: Option<(usize, ValueId)> = None;
        let mut read_users: Vec<(usize, ValueId)> = Vec::new();
        let mut safe = true;

        let mut src_modified_after_copy = false;
        for (ii, &v) in blk_insts.iter().enumerate().skip(alloc_pos + 1) {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            let mut uses_derived = false;
            func.for_each_operand(v, |op| {
                if derived.contains(&op) {
                    uses_derived = true;
                }
            });

            if uses_derived {
                match rec.op {
                    Opcode::Copy | Opcode::Cast => {
                        if derived.contains(&ValueId(rec.a)) {
                            derived.insert(v);
                        } else {
                            safe = false;
                            break;
                        }
                    }
                    Opcode::CopyBytes if rec.b >= 3 => {
                        let args = func.extra_slice(rec.a, rec.b);
                        let (dst, src) = (ValueId(args[0]), ValueId(args[1]));
                        if derived.contains(&dst) && !derived.contains(&src) && copy_idx.is_none() {
                            // Verify `src` dominates `alloc_bb` (or is earlier in `alloc_bb`).
                            let (src_bb, src_pos) = val_loc[src.index()];
                            if src_bb.is_valid()
                                && (src_bb == alloc_bb && src_pos < ii
                                    || (src_bb != alloc_bb && dom.dominates(src_bb, alloc_bb)))
                            {
                                copy_idx = Some((ii, v, src));
                            } else {
                                safe = false;
                                break;
                            }
                        } else {
                            safe = false;
                            break;
                        }
                    }
                    Opcode::Load => {
                        if copy_idx.is_some()
                            && !src_modified_after_copy
                            && derived.contains(&ValueId(rec.a))
                        {
                            read_users.push((ii, v));
                        } else {
                            safe = false;
                            break;
                        }
                    }
                    Opcode::Call => {
                        let sym = &func.callees[rec.aux as usize].symbol;
                        if (sym == "memcmp" || sym == "bcmp")
                            && copy_idx.is_some()
                            && !src_modified_after_copy
                        {
                            read_users.push((ii, v));
                        } else {
                            safe = false;
                            break;
                        }
                    }
                    Opcode::HeapFree => {
                        let args = func.extra_slice(rec.a, rec.b);
                        if !args.is_empty()
                            && derived.contains(&ValueId(args[0]))
                            && free_idx.is_none()
                        {
                            free_idx = Some((ii, v));
                        } else {
                            safe = false;
                            break;
                        }
                    }
                    _ => {
                        safe = false;
                        break;
                    }
                }
            } else if let Some((_, _, src_v)) = copy_idx
                && free_idx.is_none()
                && matches!(
                    rec.op,
                    Opcode::Store
                        | Opcode::CopyBytes
                        | Opcode::Call
                        | Opcode::CallIndirect
                        | Opcode::InlineAsm
                        | Opcode::HeapFree
                )
            {
                // Pillar 3 (`frozen_ref_params` / `AliasDomain::Frozen`): an immutable `&T`
                // (`T: Freeze`) cannot be mutated by intervening writes or calls!
                let src_frozen = func.ptr_access_alias(src_v).is_frozen_or_const()
                    || ptr_from_param_mask(func, src_v, func.frozen_ref_params);
                if !src_frozen {
                    src_modified_after_copy = true;
                }
            }
        }

        if !safe || copy_idx.is_none() || free_idx.is_none() {
            continue;
        }
        // Soundness fix: verify NO value in the complete `derived` set (not just `alloc_v`)
        // is used in any other block or in `alloc_bb`'s terminator!
        let mut escapes_cross_block = false;
        for (bi, blk) in func.blocks.iter().enumerate() {
            if bi != alloc_bb.index() {
                for &v in &blk.insts {
                    if func.inst(v).is_dead() {
                        continue;
                    }
                    func.for_each_operand(v, |op| {
                        if derived.contains(&op) {
                            escapes_cross_block = true;
                        }
                    });
                }
            }
            blk.term.for_each_target(|t| {
                for &a in func.edge_arg_slice(t.args) {
                    if derived.contains(&a) {
                        escapes_cross_block = true;
                    }
                }
            });
            match blk.term {
                Terminator::Return(Some(rv)) if derived.contains(&rv) => {
                    escapes_cross_block = true;
                }
                Terminator::Branch { cond, .. } if derived.contains(&cond) => {
                    escapes_cross_block = true;
                }
                Terminator::Switch { discriminant, .. } if derived.contains(&discriminant) => {
                    escapes_cross_block = true;
                }
                _ => {}
            }
            if escapes_cross_block {
                break;
            }
        }
        if escapes_cross_block {
            continue;
        }

        let (_, copy_v, src_v) = copy_idx.unwrap();
        let (_, free_v) = free_idx.unwrap();
        let src_alias = func.ptr_access_alias(src_v);
        // Rewrite all read users of `derived` to `src_v`, then kill `copy_v`, `free_v`, `alloc_v`.
        for (_, rv) in read_users {
            let mut rec = func.inst(rv);
            match rec.op {
                Opcode::Load => {
                    if derived.contains(&ValueId(rec.a)) {
                        rec.a = src_v.0;
                        rec.alias = src_alias;
                        *func.inst_mut(rv) = rec;
                    }
                }
                Opcode::Call => {
                    let s = rec.a as usize;
                    let e = s + rec.b as usize;
                    for slot in &mut func.extra[s..e] {
                        if derived.contains(&ValueId(*slot)) {
                            *slot = src_v.0;
                        }
                    }
                }
                _ => {}
            }
        }
        func.inst_mut(copy_v).mark_dead();
        func.inst_mut(free_v).mark_dead();
        func.inst_mut(alloc_v).mark_dead();
        for &dv in &derived {
            if dv != alloc_v {
                func.inst_mut(dv).mark_dead();
            }
        }
        forwarded += 1;
    }

    if forwarded > 0 {
        func.recompute_uses();
    }
    forwarded
}

/// Inline stack scratch buffer size (bytes) for Tier 2 Loop-Carried Perceus (`mir-heap-pea.md` §4.2).
const LOOP_PERCEUS_SCRATCH_BYTES: u32 = 128;

#[inline]
fn lp_const_u64(func: &Function, v: ValueId) -> Option<u64> {
    if let ValueFact::Const(c) = func.fact(v) {
        return Some(c);
    }
    let rec = func.inst(v);
    if !rec.is_dead() && rec.op == Opcode::Const {
        if let ConstData::Scalar(c) = func.consts[rec.aux as usize] {
            return Some(c as u64);
        }
    }
    None
}

/// Backend v3 Milestone 4: Tier 2 Loop-Carried Perceus Buffer Reuse + 128B Inline Stack Scratch
/// (`mir-heap-pea.md` §4, Soundness Guard S3).
///
/// For a hot natural loop `L` with a single preheader `P` and single back-edge latch `B` inside a
/// `nounwind` `Tier2Hot` function: if an iteration-scoped `HeapAlloc` (`elidable_std_alloc &&
/// !elem_needs_drop && elem_size > 0 && !zeroed`, constant power-of-two align `<= 64`) never
/// escapes `L` and is unconditionally matched by `HeapFree(ptr, sz, al)` on every iteration before
/// the back-edge (with no early exit between alloc and free), hoists a reusable `(buf_ptr, buf_cap)`
/// pair seeded with a 128-byte local `StackSlot` in `P` and frees any heap-grown buffer on every
/// exit edge `E` (`if buf_ptr != scratch_slot`).
pub fn run_loop_carried_perceus(
    func: &mut Function,
    callees: &dyn CalleeProvider,
) -> u32 {
    // S3 Gate: Tier 2 Hot + Pillar 6 `nounwind` required.
    if func.compile_tier != CompileTier::Tier2Hot || !func.is_nounwind || !func.has_loops {
        return 0;
    }

    let mut hoisted = 0u32;
    // Bounded pass over candidate natural loops (recomputing DomTree after each transform).
    for _attempt in 0..8 {
        let dom = DomTree::build(func);
        let preds = func.predecessors();
        let n_blks = func.blocks.len();

        // Find a natural loop `(header, preheader, latch, loop_blocks)` with a valid candidate.
        let mut found = None;
        for h_idx in 0..n_blks {
            let header = BlockId(h_idx as u32);
            let mut back_preds = Vec::new();
            let mut out_preds = Vec::new();
            for &p in &preds[h_idx] {
                if dom.dominates(header, p) {
                    back_preds.push(p);
                } else {
                    out_preds.push(p);
                }
            }
            if back_preds.len() != 1 || out_preds.len() != 1 {
                continue;
            }
            let latch = back_preds[0];
            let preheader = out_preds[0];
            if preheader == header {
                continue;
            }
            // Preheader must cleanly branch/goto `header` with a single target edge to `header`.
            let mut ph_edges_to_h = 0usize;
            func.blocks[preheader.index()].term.for_each_target(|t| {
                if t.block == header {
                    ph_edges_to_h += 1;
                }
            });
            if ph_edges_to_h != 1 {
                continue;
            }

            // Collect natural loop body `loop_blocks`.
            let mut loop_blocks: HashSet<BlockId> = HashSet::default();
            loop_blocks.insert(header);
            let mut work = vec![latch];
            loop_blocks.insert(latch);
            while let Some(cur) = work.pop() {
                if cur == header {
                    continue;
                }
                for &p in &preds[cur.index()] {
                    if dom.dominates(header, p) && loop_blocks.insert(p) {
                        work.push(p);
                    }
                }
            }

            // Find a qualifying `(alloc_bb, alloc_pos, alloc_v, free_bb, free_v, align)` in `loop_blocks`.
            'blk_search: for &abb in &loop_blocks {
                // Allocation block must dominate latch so every iteration executes it once cleanly.
                if !dom.dominates(abb, latch) {
                    continue;
                }
                let insts_len = func.blocks[abb.index()].insts.len();
                for pos in 0..insts_len {
                    let alloc_v = func.blocks[abb.index()].insts[pos];
                    let rec = func.inst(alloc_v);
                    if rec.is_dead() || rec.op != Opcode::HeapAlloc {
                        continue;
                    }
                    let decl = func.heap_alloc_decl(rec.aux);
                    // S3 Preconditions:
                    if !decl.elidable_std_alloc
                        || decl.elem_needs_drop
                        || decl.zeroed
                        || !matches!(
                            decl.kind,
                            HeapAllocKind::GrowableBuf | HeapAllocKind::RawBytes
                        )
                    {
                        continue;
                    }
                    if let Some(et) = decl.elem_ty
                        && func.types.size_align(et).is_none_or(|sa| sa.size == 0)
                    {
                        continue;
                    }
                    let sz_v = ValueId(rec.a);
                    let al_v = ValueId(rec.b);
                    let Some(al) = lp_const_u64(func, al_v) else {
                        continue;
                    };
                    if al == 0 || al > 64 || !al.is_power_of_two() {
                        continue;
                    }

                    // Collect all derived pointers of `alloc_v`.
                    let mut derived: HashSet<ValueId> = HashSet::default();
                    derived.insert(alloc_v);
                    let mut grew = true;
                    while grew {
                        grew = false;
                        for (bi, blk) in func.blocks.iter().enumerate() {
                            for &v in &blk.insts {
                                if derived.contains(&v) {
                                    continue;
                                }
                                let r = func.inst(v);
                                if r.is_dead() {
                                    continue;
                                }
                                let is_deriv = matches!(
                                    r.op,
                                    Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr
                                ) || (r.op == Opcode::Cast
                                    && decode_cast(r.aux) == CastKind::PtrToPtr);
                                if is_deriv && derived.contains(&ValueId(r.a)) {
                                    if !loop_blocks.contains(&BlockId(bi as u32)) {
                                        // Escapes outside loop!
                                        derived.clear();
                                        grew = false;
                                        break;
                                    }
                                    derived.insert(v);
                                    grew = true;
                                }
                            }
                            if derived.is_empty() {
                                break;
                            }
                        }
                    }
                    if derived.is_empty() {
                        continue;
                    }

                    // Verify non-escape & single matching `HeapFree([ptr, sz_v, al_v])` in `abb` or `latch`.
                    let mut valid = true;
                    let mut matched_free: Option<(BlockId, ValueId)> = None;
                    for (bi, blk) in func.blocks.iter().enumerate() {
                        let bb = BlockId(bi as u32);
                        let in_loop = loop_blocks.contains(&bb);
                        // Check terminator uses.
                        if let Terminator::Return(Some(rv)) = blk.term
                            && derived.contains(&rv)
                        {
                            valid = false;
                            break;
                        }
                        if let Terminator::Branch { cond, .. } = blk.term
                            && derived.contains(&cond)
                        {
                            valid = false;
                            break;
                        }
                        if let Terminator::Switch { discriminant, .. } = blk.term
                            && derived.contains(&discriminant)
                        {
                            valid = false;
                            break;
                        }
                        blk.term.for_each_target(|t| {
                            if func
                                .edge_arg_slice(t.args)
                                .iter()
                                .any(|a| derived.contains(a))
                            {
                                valid = false;
                            }
                        });
                        if !valid {
                            break;
                        }

                        for &v in &blk.insts {
                            let r = func.inst(v);
                            if r.is_dead() || derived.contains(&v) {
                                continue;
                            }
                            let mut uses_d = false;
                            func.for_each_operand(v, |op| {
                                if derived.contains(&op) {
                                    uses_d = true;
                                }
                            });
                            if !uses_d {
                                continue;
                            }
                            if !in_loop {
                                valid = false;
                                break;
                            }
                            match r.op {
                                Opcode::Load if derived.contains(&ValueId(r.a)) => {}
                                Opcode::Store
                                    if derived.contains(&ValueId(r.a))
                                        && !derived.contains(&ValueId(r.b)) => {}
                                Opcode::CopyBytes => {
                                    let ops = func.extra_slice(r.a, r.b);
                                    if ops.get(2).is_some_and(|&raw| derived.contains(&ValueId(raw)))
                                    {
                                        valid = false;
                                        break;
                                    }
                                }
                                Opcode::Call => {
                                    let sym = &func.callees[r.aux as usize].symbol;
                                    let nc = callees
                                        .get_summary(sym)
                                        .map_or(0, |s| s.nocapture_mask);
                                    for (ai, &raw) in
                                        func.extra_slice(r.a, r.b).iter().enumerate()
                                    {
                                        if derived.contains(&ValueId(raw))
                                            && (ai >= 64 || (nc & (1u64 << ai)) == 0)
                                        {
                                            valid = false;
                                            break;
                                        }
                                    }
                                    if !valid {
                                        break;
                                    }
                                }
                                Opcode::HeapFree => {
                                    let ops = func.extra_slice(r.a, r.b);
                                    let matches_size = ops.get(1).is_some_and(|&fsz| {
                                        ValueId(fsz) == sz_v
                                            || (lp_const_u64(func, ValueId(fsz)).is_some()
                                                && lp_const_u64(func, ValueId(fsz))
                                                    == lp_const_u64(func, sz_v))
                                    });
                                    let matches_align = ops
                                        .get(2)
                                        .and_then(|&fal| lp_const_u64(func, ValueId(fal)))
                                        == Some(al);
                                    if ops.len() >= 3
                                        && ValueId(ops[0]) == alloc_v
                                        && matches_size
                                        && matches_align
                                        && matched_free.is_none()
                                        && (bb == abb || (bb == latch && dom.dominates(abb, latch)))
                                    {
                                        matched_free = Some((bb, v));
                                    } else {
                                        valid = false;
                                        break;
                                    }
                                }
                                _ => {
                                    valid = false;
                                    break;
                                }
                            }
                        }
                        if !valid {
                            break;
                        }
                    }

                    let Some((free_bb, free_v)) = matched_free else {
                        continue;
                    };
                    if !valid {
                        continue;
                    }
                    // Ensure no early exit edge can leave the loop strictly between `abb` and `free_bb`
                    // if `abb != free_bb` (if `abb == free_bb`, `free_v` runs in the same block).
                    if abb != free_bb {
                        let mut early_exit_after_alloc = false;
                        for &lbb in &loop_blocks {
                            if lbb != free_bb && dom.dominates(abb, lbb) {
                                func.blocks[lbb.index()].term.for_each_target(|t| {
                                    if !loop_blocks.contains(&t.block) {
                                        early_exit_after_alloc = true;
                                    }
                                });
                            }
                        }
                        if early_exit_after_alloc {
                            continue;
                        }
                    }
                    // Also ensure `free_v` comes AFTER `alloc_v` when in the same block, and `alloc_v`
                    // is not referenced after `free_v` in `abb`.
                    if abb == free_bb {
                        let free_pos = func.blocks[abb.index()]
                            .insts
                            .iter()
                            .position(|&x| x == free_v)
                            .unwrap_or(0);
                        if free_pos <= pos {
                            continue;
                        }
                    }

                    found = Some((
                        header,
                        preheader,
                        latch,
                        loop_blocks,
                        abb,
                        pos,
                        alloc_v,
                        free_v,
                        sz_v,
                        al_v,
                        al as u32,
                    ));
                    break 'blk_search;
                }
            }
            if found.is_some() {
                break;
            }
        }

        let Some((
            header,
            preheader,
            latch,
            loop_blocks,
            alloc_bb,
            alloc_pos,
            alloc_v,
            free_v,
            sz_v,
            al_v,
            al,
        )) = found
        else {
            break;
        };

        // --- Transform: Hoist `(buf_ptr, buf_cap)` seeded either from a preheader-freed
        //     `owned_move_params` heap buffer (zero preheader free + zero stack scratch!) or
        //     from a 128B local `StackSlot` ---
        let alloc_rec = func.inst(alloc_v);
        let free_rec = func.inst(free_v);
        let dealloc_aux = free_rec.aux;
        let alloc_ty = func.ty(alloc_v);
        let usize_ty = func.ty(sz_v);
        let bool_ty = func.types.intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
        let al_cid = func.add_const(ConstData::Scalar(u128::from(al)));
        let al_const = func.append_inst(
            preheader,
            InstRec::new(Opcode::Const, AliasDomain::NONE, al_cid.0, 0, 0),
            usize_ty,
            ValueFact::Const(u64::from(al)),
        );

        // Pillar 3 (`owned_move_params`): check if `preheader` frees an exclusively-owned
        // incoming heap buffer (`HeapFree([owned_ptr, owned_sz, owned_al])`) with matching
        // alignment and dealloc symbol that is dead after the free; if so, recycle it directly
        // as the initial loop-carried `(buf_ptr, buf_cap)` instead of freeing & re-allocating!
        let mut owned_seed: Option<(ValueId, ValueId, ValueId)> = None;
        if func.owned_move_params != 0 {
            let ph_insts = &func.blocks[preheader.index()].insts;
            for (pos, &pv) in ph_insts.iter().enumerate() {
                let pr = func.inst(pv);
                if pr.is_dead() || pr.op != Opcode::HeapFree || pr.aux != dealloc_aux {
                    continue;
                }
                let args = func.extra_slice(pr.a, pr.b);
                if args.len() < 3 {
                    continue;
                }
                let f_ptr = ValueId(args[0]);
                let f_sz = ValueId(args[1]);
                let f_al = ValueId(args[2]);
                if lp_const_u64(func, f_al) != Some(u64::from(al))
                    || !lp_const_u64(func, f_sz).is_some_and(|s| s > 0)
                    || !ptr_from_param_mask(func, f_ptr, func.owned_move_params)
                {
                    continue;
                }
                // Verify `f_ptr` is not used anywhere after `pv` (neither in `preheader` tail
                // nor in any other block).
                let mut used_elsewhere = false;
                for &later in &ph_insts[pos + 1..] {
                    if func.inst(later).is_dead() {
                        continue;
                    }
                    func.for_each_operand(later, |op| {
                        if op == f_ptr {
                            used_elsewhere = true;
                        }
                    });
                }
                if !used_elsewhere {
                    for (bi, blk) in func.blocks.iter().enumerate() {
                        if bi != preheader.index() {
                            for &iv in &blk.insts {
                                if func.inst(iv).is_dead() {
                                    continue;
                                }
                                func.for_each_operand(iv, |op| {
                                    if op == f_ptr {
                                        used_elsewhere = true;
                                    }
                                });
                            }
                        }
                        if let Terminator::Return(Some(rv)) = blk.term
                            && rv == f_ptr
                        {
                            used_elsewhere = true;
                        }
                        blk.term.for_each_target(|t| {
                            if func.edge_arg_slice(t.args).contains(&f_ptr) {
                                used_elsewhere = true;
                            }
                        });
                        if used_elsewhere {
                            break;
                        }
                    }
                }
                if !used_elsewhere {
                    owned_seed = Some((pv, f_ptr, f_sz));
                    break;
                }
            }
        }

        // 1. Preheader initialization: either recycled owned heap seed (`sentinel = null`)
        //    or 128B local `StackSlot` (`sentinel = raw_slot_ptr`).
        let (init_ptr, init_cap, raw_slot_ptr) = if let Some((free_pre_v, owned_ptr, owned_sz)) =
            owned_seed
        {
            func.mark_dead(free_pre_v);
            let seeded_ptr = if func.ty(owned_ptr) == alloc_ty {
                owned_ptr
            } else {
                func.append_inst(
                    preheader,
                    InstRec::new(
                        Opcode::Cast,
                        AliasDomain::SHARED_UNKNOWN,
                        encode_cast(CastKind::PtrToPtr),
                        owned_ptr.0,
                        0,
                    ),
                    alloc_ty,
                    ValueFact::NonNull,
                )
            };
            let null_cid = func.add_const(ConstData::Scalar(0));
            let null_sentinel = func.append_inst(
                preheader,
                InstRec::new(Opcode::Const, AliasDomain::NONE, null_cid.0, 0, 0),
                alloc_ty,
                ValueFact::Const(0),
            );
            (seeded_ptr, owned_sz, null_sentinel)
        } else {
            let u8_ty = func.types.intern(
                TypeShape::Int {
                    width: IntegerWidth::W8,
                    signed: false,
                },
                Some(SizeAlign { size: 1, align: 1 }),
            );
            let scratch_arr_ty = func.types.intern(
                TypeShape::Array {
                    element: u8_ty,
                    length: u64::from(LOOP_PERCEUS_SCRATCH_BYTES),
                },
                Some(SizeAlign {
                    size: u64::from(LOOP_PERCEUS_SCRATCH_BYTES),
                    align: u64::from(al.max(16)),
                }),
            );
            let slot_idx = func.slots.len() as u32;
            let slot_alias = AliasDomain::local(slot_idx);
            let scratch_slot = func.add_slot(StackSlotDecl {
                ty: scratch_arr_ty,
                size: LOOP_PERCEUS_SCRATCH_BYTES,
                align: al.max(16),
                alias: slot_alias,
                is_indirect_ret: false,
            });
            let slot_ptr = func.append_inst(
                preheader,
                InstRec::new(Opcode::SlotAddr, slot_alias, scratch_slot.0, 0, 0),
                alloc_ty,
                ValueFact::NonNull,
            );
            let cap_cid = func.add_const(ConstData::Scalar(u128::from(LOOP_PERCEUS_SCRATCH_BYTES)));
            let cap_val = func.append_inst(
                preheader,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cap_cid.0, 0, 0),
                usize_ty,
                ValueFact::Const(u64::from(LOOP_PERCEUS_SCRATCH_BYTES)),
            );
            (slot_ptr, cap_val, slot_ptr)
        };

        // 2. Add loop-carried BlockParams `(bp_ptr, bp_cap)` to `header`, and append
        //    `(init_ptr, init_cap)` to `preheader -> header` edge args.
        let bp_ptr = func.add_block_param(header, alloc_ty);
        let bp_cap = func.add_block_param(header, usize_ty);
        append_edge_args_to_target(func, preheader, header, &[init_ptr, init_cap]);

        // 3. Split `alloc_bb` at `alloc_pos`:
        //    - `alloc_bb` computes `fits = sz_v <= bp_cap` and branches to `bb_reuse` / `bb_grow`.
        //    - `bb_reuse`: `Goto(bb_cont, [bp_ptr, bp_cap])`.
        //    - `bb_grow` (cold): `is_heap = bp_ptr != raw_slot_ptr` -> `bb_free_old` / `bb_do_alloc`.
        //    - `bb_free_old` (cold): `HeapFree([bp_ptr, bp_cap, al_const])` -> `Goto(bb_do_alloc)`.
        //    - `bb_do_alloc` (cold): `new_ptr = HeapAlloc(sz_v, al_v)` -> `Goto(bb_cont, [new_ptr, sz_v])`.
        //    - `bb_cont(cur_ptr, cur_cap)`: holds `Copy(cur_ptr)` in place of `alloc_v` + remaining insts & term!
        let orig_depth = func.blocks[alloc_bb.index()].loop_depth;
        let orig_term =
            std::mem::replace(&mut func.blocks[alloc_bb.index()].term, Terminator::Unreachable);
        let tail_insts: Vec<ValueId> = func.blocks[alloc_bb.index()]
            .insts
            .drain((alloc_pos + 1)..)
            .collect();
        // Remove `alloc_v` from `alloc_bb` (we will place it as `Copy(cur_ptr)` at top of `bb_cont`).
        let popped = func.blocks[alloc_bb.index()].insts.pop();
        debug_assert_eq!(popped, Some(alloc_v));

        let bb_reuse = func.new_block();
        let bb_grow = func.new_block();
        let bb_free_old = func.new_block();
        let bb_do_alloc = func.new_block();
        let bb_cont = func.new_block();

        func.blocks[bb_reuse.index()].loop_depth = orig_depth;
        func.blocks[bb_grow.index()].loop_depth = orig_depth;
        func.blocks[bb_grow.index()].is_cold = true;
        func.blocks[bb_free_old.index()].loop_depth = orig_depth;
        func.blocks[bb_free_old.index()].is_cold = true;
        func.blocks[bb_do_alloc.index()].loop_depth = orig_depth;
        func.blocks[bb_do_alloc.index()].is_cold = true;
        func.blocks[bb_cont.index()].loop_depth = orig_depth;

        let cur_ptr = func.add_block_param(bb_cont, alloc_ty);
        let cur_cap = func.add_block_param(bb_cont, usize_ty);

        let fits = func.append_inst(
            alloc_bb,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Le),
                sz_v.0,
                bp_cap.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        func.blocks[alloc_bb.index()].term = Terminator::Branch {
            cond: fits,
            then_target: JumpTarget {
                block: bb_reuse,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: bb_grow,
                args: RangeU32::EMPTY,
            },
        };

        let reuse_args = func.push_edge_args(&[bp_ptr, bp_cap]);
        func.blocks[bb_reuse.index()].term = Terminator::Goto(JumpTarget {
            block: bb_cont,
            args: reuse_args,
        });

        let is_heap = func.append_inst(
            bb_grow,
            InstRec::new(
                Opcode::BinOp,
                AliasDomain::NONE,
                encode_binop(BinaryOp::Ne),
                bp_ptr.0,
                raw_slot_ptr.0,
            ),
            bool_ty,
            ValueFact::Unknown,
        );
        func.blocks[bb_grow.index()].term = Terminator::Branch {
            cond: is_heap,
            then_target: JumpTarget {
                block: bb_free_old,
                args: RangeU32::EMPTY,
            },
            else_target: JumpTarget {
                block: bb_do_alloc,
                args: RangeU32::EMPTY,
            },
        };

        let (fo_s, fo_l) = func.push_extra(&[bp_ptr.0, bp_cap.0, al_const.0]);
        let unit_ty_pre = func
            .types
            .intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
        func.append_inst(
            bb_free_old,
            InstRec::new(
                Opcode::HeapFree,
                AliasDomain::SHARED_UNKNOWN,
                dealloc_aux,
                fo_s,
                fo_l,
            ),
            unit_ty_pre,
            ValueFact::Unknown,
        );
        func.blocks[bb_free_old.index()].term = Terminator::Goto(JumpTarget {
            block: bb_do_alloc,
            args: RangeU32::EMPTY,
        });

        let new_ptr = func.append_inst(
            bb_do_alloc,
            InstRec::new(
                Opcode::HeapAlloc,
                AliasDomain::SHARED_UNKNOWN,
                alloc_rec.aux,
                sz_v.0,
                al_v.0,
            ),
            alloc_ty,
            ValueFact::Unknown,
        );
        let grow_args = func.push_edge_args(&[new_ptr, sz_v]);
        func.blocks[bb_do_alloc.index()].term = Terminator::Goto(JumpTarget {
            block: bb_cont,
            args: grow_args,
        });

        // Rewrite `alloc_v` in-place to `Copy(cur_ptr)` at the start of `bb_cont`, followed by `tail_insts`.
        *func.inst_mut(alloc_v) = InstRec::new(
            Opcode::Copy,
            AliasDomain::SHARED_UNKNOWN,
            0,
            cur_ptr.0,
            0,
        );
        func.set_fact(alloc_v, ValueFact::Unknown);
        func.blocks[bb_cont.index()].insts.push(alloc_v);
        func.blocks[bb_cont.index()].insts.extend(tail_insts);
        func.blocks[bb_cont.index()].term = orig_term;

        // Delete the in-loop `HeapFree`.
        func.mark_dead(free_v);

        // If `latch == alloc_bb`, the back-edge now lives in `bb_cont`!
        let effective_latch = if latch == alloc_bb { bb_cont } else { latch };
        append_edge_args_to_target(func, effective_latch, header, &[cur_ptr, cur_cap]);

        // 4. Redirect every exit edge out of `loop_blocks` (including `bb_cont` if `alloc_bb` had exits)
        //    through an exit cleanup block checking `if exit_ptr != raw_slot_ptr { HeapFree(...) }`!
        let mut exit_sources: Vec<BlockId> = loop_blocks.iter().copied().collect();
        exit_sources.push(bb_cont);
        exit_sources.sort_by_key(|b| b.0);
        exit_sources.dedup();
        let mut full_loop_set = loop_blocks;
        full_loop_set.insert(bb_reuse);
        full_loop_set.insert(bb_grow);
        full_loop_set.insert(bb_free_old);
        full_loop_set.insert(bb_do_alloc);
        full_loop_set.insert(bb_cont);

        let unit_ty = func
            .types
            .intern(TypeShape::Unit, Some(SizeAlign { size: 0, align: 1 }));
        let _ = encode_cast(CastKind::PtrToPtr);

        for src_bb in exit_sources {
            // Determine whether `src_bb` is after `bb_cont` (`cur_ptr/cur_cap`) or before (`bp_ptr/bp_cap`).
            let (exit_ptr, exit_cap) = if src_bb == bb_cont
                || (src_bb != alloc_bb && dom.dominates(alloc_bb, src_bb))
            {
                (cur_ptr, cur_cap)
            } else {
                (bp_ptr, bp_cap)
            };

            let mut exits_here: Vec<JumpTarget> = Vec::new();
            func.blocks[src_bb.index()].term.for_each_target(|t| {
                if !full_loop_set.contains(&t.block) {
                    exits_here.push(t);
                }
            });
            if exits_here.is_empty() {
                continue;
            }
            let mut target_remap: HashMap<BlockId, BlockId> = HashMap::default();
            for jt in exits_here {
                if target_remap.contains_key(&jt.block) {
                    continue;
                }
                let orig_args: Vec<ValueId> = func.edge_arg_slice(jt.args).to_vec();
                let bb_clean = func.new_block();
                let bb_clean_free = func.new_block();
                func.blocks[bb_clean_free.index()].is_cold = true;

                let need_free = func.append_inst(
                    bb_clean,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        encode_binop(BinaryOp::Ne),
                        exit_ptr.0,
                        raw_slot_ptr.0,
                    ),
                    bool_ty,
                    ValueFact::Unknown,
                );
                let else_args = func.push_edge_args(&orig_args);
                func.blocks[bb_clean.index()].term = Terminator::Branch {
                    cond: need_free,
                    then_target: JumpTarget {
                        block: bb_clean_free,
                        args: RangeU32::EMPTY,
                    },
                    else_target: JumpTarget {
                        block: jt.block,
                        args: else_args,
                    },
                };

                let (ef_s, ef_l) = func.push_extra(&[exit_ptr.0, exit_cap.0, al_const.0]);
                func.append_inst(
                    bb_clean_free,
                    InstRec::new(
                        Opcode::HeapFree,
                        AliasDomain::SHARED_UNKNOWN,
                        dealloc_aux,
                        ef_s,
                        ef_l,
                    ),
                    unit_ty,
                    ValueFact::Unknown,
                );
                let free_goto_args = func.push_edge_args(&orig_args);
                func.blocks[bb_clean_free.index()].term = Terminator::Goto(JumpTarget {
                    block: jt.block,
                    args: free_goto_args,
                });

                target_remap.insert(jt.block, bb_clean);
            }
            // Retarget `src_bb`'s exit edges to `bb_clean` with empty args (`bb_clean` forwards `orig_args`).
            retarget_exit_edges(func, src_bb, &target_remap);
        }

        // Update alias domains on any surviving derived pointers and their memory ops to
        // `SHARED_UNKNOWN` since the reused buffer may now alias either `scratch_slot` or heap!
        let mut derived_after: HashSet<ValueId> = HashSet::default();
        derived_after.insert(alloc_v);
        let mut grew = true;
        while grew {
            grew = false;
            for blk in &func.blocks {
                for &v in &blk.insts {
                    if derived_after.contains(&v) {
                        continue;
                    }
                    let r = func.inst(v);
                    if r.is_dead() {
                        continue;
                    }
                    let is_d = matches!(
                        r.op,
                        Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr
                    ) || (r.op == Opcode::Cast && decode_cast(r.aux) == CastKind::PtrToPtr);
                    if is_d && derived_after.contains(&ValueId(r.a)) {
                        derived_after.insert(v);
                        grew = true;
                    }
                }
            }
        }
        for &dv in &derived_after {
            if !func.inst(dv).is_dead() {
                func.inst_mut(dv).alias = AliasDomain::SHARED_UNKNOWN;
            }
        }
        let all_blks_len = func.blocks.len();
        for bi in 0..all_blks_len {
            let insts_len = func.blocks[bi].insts.len();
            for ii in 0..insts_len {
                let v = func.blocks[bi].insts[ii];
                let r = func.inst(v);
                if !r.is_dead()
                    && matches!(r.op, Opcode::Load | Opcode::Store)
                    && derived_after.contains(&ValueId(r.a))
                {
                    func.inst_mut(v).alias = AliasDomain::SHARED_UNKNOWN;
                }
            }
        }
        func.recompute_uses();
        func.analyze_cfg_and_escapes();
        func.bump_cfg_epoch();
        func.bump_def_epoch();
        func.bump_mem_epoch();
        func.bump_slot_epoch();
        func.bump_heap_epoch();
        hoisted += 1;
    }

    hoisted
}

fn append_edge_args_to_target(
    func: &mut Function,
    src_bb: BlockId,
    dst_bb: BlockId,
    extra_args: &[ValueId],
) {
    let mut term = std::mem::replace(&mut func.blocks[src_bb.index()].term, Terminator::Unreachable);
    let mut patch = |t: &mut JumpTarget| {
        if t.block == dst_bb {
            let mut vals: Vec<ValueId> = func.edge_arg_slice(t.args).to_vec();
            vals.extend_from_slice(extra_args);
            t.args = func.push_edge_args(&vals);
        }
    };
    match &mut term {
        Terminator::Goto(t) => patch(t),
        Terminator::Branch {
            then_target,
            else_target,
            ..
        } => {
            patch(then_target);
            patch(else_target);
        }
        Terminator::Switch {
            cases, otherwise, ..
        } => {
            for (_, t) in cases {
                patch(t);
            }
            patch(otherwise);
        }
        Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
    }
    func.blocks[src_bb.index()].term = term;
}

fn retarget_exit_edges(
    func: &mut Function,
    src_bb: BlockId,
    remap: &HashMap<BlockId, BlockId>,
) {
    let mut term = std::mem::replace(&mut func.blocks[src_bb.index()].term, Terminator::Unreachable);
    let patch = |t: &mut JumpTarget| {
        if let Some(&clean_bb) = remap.get(&t.block) {
            t.block = clean_bb;
            t.args = RangeU32::EMPTY;
        }
    };
    match &mut term {
        Terminator::Goto(t) => patch(t),
        Terminator::Branch {
            then_target,
            else_target,
            ..
        } => {
            patch(then_target);
            patch(else_target);
        }
        Terminator::Switch {
            cases, otherwise, ..
        } => {
            for (_, t) in cases {
                patch(t);
            }
            patch(otherwise);
        }
        Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
    }
    func.blocks[src_bb.index()].term = term;
}


