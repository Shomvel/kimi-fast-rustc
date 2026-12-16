//! L1 Semantic IR → L2 Layout-Explicit Machine-SSA lowering (`abi_lower`).
//!
//! Lowers all S-IR-only opcodes directly against `&RecordedTypes` with zero
//! `TrackedQueryOracle` / `RefCell<QueryDeps>` overhead:
//! - `MakeVariant`, `Discriminant`, `VariantPayload` (L15 16B Niche & real field offsets)
//! - `Field`, `UpdateField`, `MakeAggregate` (layout-exact; handles compact `{ u32, u32 }`,
//!   reordered structs, leading ZSTs, `>= 3` fields, and `TypeShape::Simd` subfields)
//! - `MakeSlice`, `SlicePtr`, `SliceLen`
//! - `BoundsCheck` (mid-block unsigned `BinOp(Lt)` + `Branch` to shared cold `Trap`)
//! - `HeapAlloc` / 3-arg `HeapFree` (L46 nullable `__rust_alloc` / `__rust_alloc_zeroed` /
//!   `__rust_dealloc(ptr, size, align)`)
//! - `Assume` / `Escape` (erased)

use kfrc_body::{
    BinaryOp, CastKind, FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, TagEncoding,
    TyId, TypeOracle, TypeShape,
};
use kfrc_cfg_ir::abi::{
    emit_niche_discriminant, encode_niche_tag, encode_variant_tag, field_byte_offset_in,
    niche_tag_mask, normalize_disc_for_ty_in,
};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, CalleeDecl, ConstData, Function, InstRec, JumpTarget, Opcode,
    StackSlotDecl, Terminator, TrapKind, ValueFact, ValueId, encode_cast,
};

/// True if `ty` is a scalar integer, bool, char, pointer, or reference (Bank-0 GPR value).
fn is_gpr_scalar_or_ptr(types: &RecordedTypes, ty: TyId) -> bool {
    matches!(
        types.shape(ty),
        TypeShape::Int { .. }
            | TypeShape::Bool
            | TypeShape::Char
            | TypeShape::RawPointer { .. }
            | TypeShape::Reference { .. }
            | TypeShape::PlaceAddress { .. }
    )
}

/// Emit a value-copy or explicit bitcast (`Cast(Transmute)`) if `src` and `dst_ty` cross
/// register banks (`Int <-> Float` or `ScalarPair <-> Vec`) or differ in scalar integer width (L41).
fn copy_or_bitcast_rec(
    func: &Function,
    types: &RecordedTypes,
    src: ValueId,
    dst_ty: TyId,
) -> InstRec {
    let src_ty = func.ty(src);
    let alias = func.value_ptr_alias(src);
    if src_ty == dst_ty {
        return InstRec::new(Opcode::Copy, alias, 0, src.0, 0);
    }
    let d_vec = Function::vec_width_bits_in(types, dst_ty);
    let s_vec = Function::vec_width_bits_in(types, src_ty);
    if d_vec.is_some() || s_vec.is_some() {
        if d_vec == s_vec {
            return InstRec::new(Opcode::Copy, alias, 0, src.0, 0);
        }
        return InstRec::new(
            Opcode::Cast,
            alias,
            encode_cast(CastKind::Transmute),
            src.0,
            0,
        );
    }
    let d = types.shape(dst_ty);
    let s = types.shape(src_ty);
    let needs_cast = match (d, s) {
        (TypeShape::Float { bits: db }, TypeShape::Float { bits: sb }) => db != sb,
        (TypeShape::Float { .. }, _) | (_, TypeShape::Float { .. }) => true,
        (TypeShape::Int { width: dw, .. }, TypeShape::Int { width: sw, .. }) => {
            dw.bits(64) != sw.bits(64)
        }
        (TypeShape::Bool, TypeShape::Int { width, .. })
        | (TypeShape::Int { width, .. }, TypeShape::Bool) => width.bits(64) != 8,
        (TypeShape::Char, TypeShape::Int { width, .. })
        | (TypeShape::Int { width, .. }, TypeShape::Char) => width.bits(64) != 32,
        (TypeShape::Bool, TypeShape::Char) | (TypeShape::Char, TypeShape::Bool) => true,
        _ => false,
    };
    if needs_cast {
        InstRec::new(
            Opcode::Cast,
            alias,
            encode_cast(CastKind::Transmute),
            src.0,
            0,
        )
    } else {
        InstRec::new(Opcode::Copy, alias, 0, src.0, 0)
    }
}

mod layout;

/// Erase `StorageLive`/`StorageDead` markers for slots that are NOT single-block paired
/// candidates before `cleanup_layout_cfg` runs, so cross-block `StorageDead` markers never
/// block empty-block threading while preserving single-block markers until post-`fsched`
/// lifetime extraction (C3).
pub(crate) fn erase_non_single_block_storage_markers(func: &mut Function) {
    let n_slots = func.slots.len();
    if n_slots == 0 {
        return;
    }
    let mut live_blk: Vec<Option<usize>> = vec![None; n_slots];
    let mut dead_blk: Vec<Option<usize>> = vec![None; n_slots];
    let mut invalid = vec![false; n_slots];
    let mut any_marker = false;
    for (bi, blk) in func.blocks.iter().enumerate() {
        for &v in &blk.insts {
            let r = func.inst(v);
            if r.is_dead() {
                continue;
            }
            match r.op {
                Opcode::StorageLive => {
                    any_marker = true;
                    let si = r.aux as usize;
                    if si < n_slots {
                        if live_blk[si].is_some() {
                            invalid[si] = true;
                        } else {
                            live_blk[si] = Some(bi);
                        }
                    }
                }
                Opcode::StorageDead => {
                    any_marker = true;
                    let si = r.aux as usize;
                    if si < n_slots {
                        if dead_blk[si].is_some() {
                            invalid[si] = true;
                        } else {
                            dead_blk[si] = Some(bi);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if !any_marker {
        return;
    }
    let keep_slot: Vec<bool> = (0..n_slots)
        .map(|si| {
            !invalid[si]
                && !func.slots[si].is_indirect_ret
                && !func.is_slot_retired(kfrc_cfg_ir::ir::SlotId(si as u32))
                && matches!((live_blk[si], dead_blk[si]), (Some(lb), Some(db)) if lb == db)
        })
        .collect();
    for blk in &func.blocks {
        for &v in &blk.insts {
            let r = func.inst_table.get_mut(v);
            if r.is_dead() || !matches!(r.op, Opcode::StorageLive | Opcode::StorageDead) {
                continue;
            }
            let si = r.aux as usize;
            if si >= n_slots || !keep_slot[si] {
                r.mark_dead();
            }
        }
    }
}

/// Extract verified cross-block, call-aware slot conflict bit-matrix from MIR
/// `StorageLive`/`StorageDead` markers via forward may-be-live CFG dataflow (Wave 1.1).
///
/// Soundness invariants (fail-closed to conservatively unbounded on any violation):
/// 1. Candidate slots must be live, non-`is_indirect_ret`, and have >= 1 reachable
///    `StorageLive` and >= 1 reachable `StorageDead`.
/// 2. Pointer provenance is traced through `SlotAddr`, `Copy`, `FieldAddr`, `IndexAddr`,
///    `Cast(PtrToPtr | Transmute)`, and `BlockParam` joins; merging distinct slots or
///    non-slot pointers disqualifies the slot.
/// 3. Storing a slot pointer as a value, returning it, passing it to `InlineAsm`, `PtrToInt`,
///    pointer comparisons, or unknown opcodes disqualifies the slot. Direct `Call` /
///    `CallIndirect` arguments (`sret`, `&T`, `&mut T`) ARE permitted because `StorageDead`
///    terminates allocation lifetime in Rust operational semantics.
/// 4. Every memory/call access (`Load`, `Store`, `CopyBytes`, `Call`, `CallIndirect`) to a
///    candidate slot MUST observe the slot as live in the forward may-be-live state; any
///    access outside `[StorageLive, StorageDead]` immediately disqualifies the slot.
pub(crate) fn extract_cross_block_slot_conflicts(func: &mut Function) {
    func.slot_liveness_verified.clear();
    func.slot_conflict_bits.clear();
    let n_slots = func.slots.len();
    if n_slots == 0
        || n_slots > 512
        || func.blocks.len() > 2048
        || kfrc_cfg_ir::PassEnv::get().is_disabled("cross_block_slot_color")
    {
        return;
    }

    let rpo = func.compute_rpo();
    let n_blocks = func.blocks.len();
    let mut reachable = vec![false; n_blocks];
    for &bb in &rpo {
        reachable[bb.index()] = true;
    }

    let mut has_live = vec![false; n_slots];
    let mut has_dead = vec![false; n_slots];
    let mut cand: Vec<bool> = (0..n_slots)
        .map(|si| {
            !func.slots[si].is_indirect_ret
                && !func.is_slot_retired(kfrc_cfg_ir::ir::SlotId(si as u32))
        })
        .collect();

    for &bb in &rpo {
        for &v in &func.blocks[bb.index()].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::StorageLive => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        has_live[si] = true;
                    }
                }
                Opcode::StorageDead => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        has_dead[si] = true;
                    }
                }
                _ => {}
            }
        }
    }
    let mut any_cand = false;
    for si in 0..n_slots {
        if cand[si] && !(has_live[si] && has_dead[si]) {
            cand[si] = false;
        }
        any_cand |= cand[si];
    }
    if !any_cand {
        return;
    }

    // Trace slot provenance through address ops and BlockParam joins (bounded fixpoint).
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Prov {
        None,
        Slot(usize),
        Mixed,
    }
    let mut prov = vec![Prov::None; func.num_insts()];
    for _round in 0..8 {
        let mut changed = false;
        for &bb in &rpo {
            let blk = &func.blocks[bb.index()];
            for &v in &blk.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                let next = match rec.op {
                    Opcode::SlotAddr => {
                        let si = rec.aux as usize;
                        if si < n_slots {
                            Prov::Slot(si)
                        } else {
                            Prov::None
                        }
                    }
                    Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr => prov[rec.a as usize],
                    Opcode::Cast
                        if matches!(
                            kfrc_cfg_ir::ir::decode_cast(rec.aux),
                            CastKind::PtrToPtr | CastKind::Transmute
                        ) =>
                    {
                        prov[rec.a as usize]
                    }
                    _ => continue,
                };
                if next != prov[v.index()] {
                    prov[v.index()] = next;
                    changed = true;
                }
            }
            blk.term.for_each_target(|t| {
                let dst_params = &func.blocks[t.block.index()].params;
                let args = func.edge_arg_slice(t.args);
                for (&arg, &param) in args.iter().zip(dst_params.iter()) {
                    if !arg.is_valid()
                        || arg.index() >= prov.len()
                        || !param.is_valid()
                        || param.index() >= prov.len()
                    {
                        continue;
                    }
                    let ap = prov[arg.index()];
                    let pp = prov[param.index()];
                    let merged = match (pp, ap) {
                        (Prov::Mixed, _) | (_, Prov::Mixed) => Prov::Mixed,
                        (Prov::None, x) => x,
                        (x, Prov::None) => x,
                        (Prov::Slot(a), Prov::Slot(b)) if a == b => Prov::Slot(a),
                        (Prov::Slot(a), Prov::Slot(b)) => {
                            cand[a] = false;
                            cand[b] = false;
                            Prov::Mixed
                        }
                    };
                    if merged != pp {
                        prov[param.index()] = merged;
                        changed = true;
                    }
                }
            });
        }
        if !changed {
            break;
        }
    }

    // If a BlockParam receives a slot pointer from one predecessor and a non-slot pointer from
    // another, conservatively disqualify that slot.
    for &bb in &rpo {
        func.blocks[bb.index()].term.for_each_target(|t| {
            let dst_params = &func.blocks[t.block.index()].params;
            let args = func.edge_arg_slice(t.args);
            for (&arg, &param) in args.iter().zip(dst_params.iter()) {
                if arg.is_valid()
                    && arg.index() < prov.len()
                    && param.is_valid()
                    && param.index() < prov.len()
                    && let Prov::Slot(si) = prov[param.index()]
                    && prov[arg.index()] != Prov::Slot(si)
                {
                    cand[si] = false;
                }
            }
        });
    }

    // Escape disqualification: any use other than address derivation, Load, Store-address,
    // CopyBytes dst/src, or Call/CallIndirect argument disqualifies the slot.
    for &bb in &rpo {
        let blk = &func.blocks[bb.index()];
        for &v in &blk.insts {
            let rec = func.inst(v);
            if rec.is_dead() || matches!(rec.op, Opcode::StorageLive | Opcode::StorageDead) {
                continue;
            }
            match rec.op {
                Opcode::SlotAddr
                | Opcode::Copy
                | Opcode::FieldAddr
                | Opcode::IndexAddr
                | Opcode::Load
                | Opcode::Call => {}
                Opcode::Cast
                    if matches!(
                        kfrc_cfg_ir::ir::decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) => {}
                Opcode::CallIndirect => {
                    // Callee pointer (args[0]) must not be a stack slot; remaining args are fine.
                    let args = func.extra_slice(rec.a, rec.b);
                    if let Some(&callee_raw) = args.first()
                        && (callee_raw as usize) < prov.len()
                        && let Prov::Slot(si) = prov[callee_raw as usize]
                    {
                        cand[si] = false;
                    }
                }
                Opcode::Store => {
                    if let Prov::Slot(si) = prov[rec.b as usize] {
                        cand[si] = false;
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    for &raw in args.iter().skip(2) {
                        if (raw as usize) < prov.len()
                            && let Prov::Slot(si) = prov[raw as usize]
                        {
                            cand[si] = false;
                        }
                    }
                }
                _ => {
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < prov.len()
                            && let Prov::Slot(si) = prov[op.index()]
                        {
                            cand[si] = false;
                        }
                    });
                }
            }
        }
        if let Terminator::Return(Some(rv)) = blk.term
            && rv.is_valid()
            && rv.index() < prov.len()
            && let Prov::Slot(si) = prov[rv.index()]
        {
            cand[si] = false;
        }
    }

    if !cand.iter().any(|&c| c) {
        return;
    }

    // Forward may-be-live dataflow over reachable blocks.
    let words = n_slots.div_ceil(64);
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n_blocks];
    for &bb in &rpo {
        let bi = bb.index();
        func.blocks[bi].term.for_each_target(|t| {
            let ti = t.block.index();
            if reachable[ti] {
                preds[ti].push(bi);
            }
        });
    }
    let mut live_in: Vec<Vec<u64>> = vec![vec![0u64; words]; n_blocks];
    let mut live_out: Vec<Vec<u64>> = vec![vec![0u64; words]; n_blocks];
    let mut cur = vec![0u64; words];

    let mut converged = false;
    for _iter in 0..32 {
        let mut changed = false;
        for &bb in &rpo {
            let bi = bb.index();
            cur.fill(0);
            if bi != 0 {
                for &p in &preds[bi] {
                    for w in 0..words {
                        cur[w] |= live_out[p][w];
                    }
                }
            }
            if cur != live_in[bi] {
                live_in[bi].copy_from_slice(&cur);
            }
            for &v in &func.blocks[bi].insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::StorageLive => {
                        let si = rec.aux as usize;
                        if si < n_slots && cand[si] {
                            cur[si / 64] |= 1u64 << (si % 64);
                        }
                    }
                    Opcode::StorageDead => {
                        let si = rec.aux as usize;
                        if si < n_slots && cand[si] {
                            cur[si / 64] &= !(1u64 << (si % 64));
                        }
                    }
                    _ => {}
                }
            }
            if cur != live_out[bi] {
                live_out[bi].copy_from_slice(&cur);
                changed = true;
            }
        }
        if !changed {
            converged = true;
            break;
        }
    }
    if !converged {
        return;
    }

    // Final validation & symmetric conflict bit-matrix construction.
    let mut conflicts: Vec<Vec<u64>> = vec![vec![0u64; words]; n_slots];
    for si in 0..n_slots {
        conflicts[si][si / 64] |= 1u64 << (si % 64);
    }
    let record_live_set = |conflicts: &mut [Vec<u64>], set: &[u64]| {
        for (w, &bits) in set.iter().enumerate() {
            let mut m = bits;
            while m != 0 {
                let b = m.trailing_zeros() as usize;
                let si = w * 64 + b;
                for cw in 0..words {
                    conflicts[si][cw] |= set[cw];
                }
                m &= m - 1;
            }
        }
    };

    for &bb in &rpo {
        let bi = bb.index();
        cur.copy_from_slice(&live_in[bi]);
        record_live_set(&mut conflicts, &cur);
        for &v in &func.blocks[bi].insts {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::StorageLive => {
                    let si = rec.aux as usize;
                    if si < n_slots && cand[si] {
                        cur[si / 64] |= 1u64 << (si % 64);
                        for cw in 0..words {
                            conflicts[si][cw] |= cur[cw];
                        }
                        for (w, &bits) in cur.iter().enumerate() {
                            let mut m = bits;
                            while m != 0 {
                                let sj = w * 64 + m.trailing_zeros() as usize;
                                conflicts[sj][si / 64] |= 1u64 << (si % 64);
                                m &= m - 1;
                            }
                        }
                    }
                }
                Opcode::StorageDead => {
                    let si = rec.aux as usize;
                    if si < n_slots && cand[si] {
                        cur[si / 64] &= !(1u64 << (si % 64));
                    }
                }
                Opcode::Load
                | Opcode::Store
                | Opcode::CopyBytes
                | Opcode::Call
                | Opcode::CallIndirect => {
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < prov.len()
                            && let Prov::Slot(si) = prov[op.index()]
                            && cand[si]
                            && (cur[si / 64] & (1u64 << (si % 64))) == 0
                        {
                            // Memory or call access occurred while slot was NOT live -> fail closed!
                            cand[si] = false;
                        }
                    });
                }
                _ => {}
            }
        }
    }

    if cand.iter().any(|&c| c) {
        func.slot_liveness_verified = cand;
        func.slot_conflict_bits = conflicts;
    }
}

/// A5 (`rust-semantics.md`) + C3 soundness fix + Wave 1.1 cross-block `StackColoring`:
/// Extract verified single-block slot lifetimes AFTER all L-IR lowering, `legalize_i128`,
/// `cleanup_layout_cfg`, and `fsched` reordering, then erase every remaining
/// `StorageLive`/`StorageDead` marker before `LirFunction::try_seal`.
/// Preserves cross-block `slot_liveness_verified`/`slot_conflict_bits` extracted earlier in
/// `post_lir` before non-single-block marker erasure.
pub(crate) fn extract_and_erase_storage_lifetimes(func: &mut Function) -> bool {
    let n_slots = func.slots.len();
    func.slot_single_block_lifetime = vec![None; n_slots];
    if n_slots == 0 {
        return false;
    }
    let mut has_any_marker = false;
    for blk in &func.blocks {
        for &v in &blk.insts {
            let r = func.inst(v);
            if !r.is_dead() && matches!(r.op, Opcode::StorageLive | Opcode::StorageDead) {
                has_any_marker = true;
                break;
            }
        }
        if has_any_marker {
            break;
        }
    }
    if !has_any_marker {
        return false;
    }

    // Track `SlotAddr`-derived values (including `Cast(PtrToPtr | Transmute)`) so we verify
    // every use stays inside `[live_pos, dead_pos]` and no address escapes in final L-IR.
    let mut val_slot: Vec<Option<usize>> = vec![None; func.num_insts()];
    let mut live_loc: Vec<Option<(usize, u32)>> = vec![None; n_slots];
    let mut dead_loc: Vec<Option<(usize, u32)>> = vec![None; n_slots];
    let mut invalid = vec![false; n_slots];

    for (si, slot) in func.slots.iter().enumerate() {
        if slot.is_indirect_ret || func.is_slot_retired(kfrc_cfg_ir::ir::SlotId(si as u32)) {
            invalid[si] = true;
        }
    }

    for bb in func.compute_rpo() {
        let bi = bb.index();
        let blk = &func.blocks[bi];
        for (pos, &v) in blk.insts.iter().enumerate() {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::StorageLive => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        if live_loc[si].is_some() {
                            invalid[si] = true;
                        } else {
                            live_loc[si] = Some((bi, pos as u32));
                        }
                    }
                }
                Opcode::StorageDead => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        if dead_loc[si].is_some() {
                            invalid[si] = true;
                        } else {
                            dead_loc[si] = Some((bi, pos as u32));
                        }
                    }
                }
                Opcode::SlotAddr => {
                    let si = rec.aux as usize;
                    if si < n_slots {
                        val_slot[v.index()] = Some(si);
                    }
                }
                Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr => {
                    if let Some(si) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some(si);
                    }
                }
                Opcode::Cast
                    if matches!(
                        kfrc_cfg_ir::ir::decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    if let Some(si) = val_slot[rec.a as usize] {
                        val_slot[v.index()] = Some(si);
                    }
                }
                _ => {}
            }
        }
    }

    // Validate that every reference to a candidate slot stays strictly within `(bi, live..=dead)`
    // AND does not escape via store-value, call, inline asm, terminator, or unknown op.
    for (bi, blk) in func.blocks.iter().enumerate() {
        for (pos, &v) in blk.insts.iter().enumerate() {
            let rec = func.inst(v);
            if rec.is_dead() || matches!(rec.op, Opcode::StorageLive | Opcode::StorageDead) {
                continue;
            }
            let pos = pos as u32;
            // Any non-Load/Store-addr/CopyBytes-dst-src/addr-derivation use escapes the slot.
            match rec.op {
                Opcode::SlotAddr | Opcode::Copy | Opcode::FieldAddr => {}
                Opcode::Cast
                    if matches!(
                        kfrc_cfg_ir::ir::decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) => {}
                Opcode::Load => {}
                Opcode::Store => {
                    if let Some(si) = val_slot[rec.b as usize] {
                        invalid[si] = true;
                    }
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    for &raw in args.iter().skip(2) {
                        if (raw as usize) < val_slot.len()
                            && let Some(si) = val_slot[raw as usize]
                        {
                            invalid[si] = true;
                        }
                    }
                }
                _ => {
                    func.for_each_operand(v, |op| {
                        if op.is_valid()
                            && op.index() < val_slot.len()
                            && let Some(si) = val_slot[op.index()]
                        {
                            invalid[si] = true;
                        }
                    });
                }
            }
            let mut check_si = |si: usize| {
                if invalid[si] {
                    return;
                }
                match (live_loc[si], dead_loc[si]) {
                    (Some((lb, lp)), Some((db, dp)))
                        if lb == db && lb == bi && lp < dp && pos >= lp && pos <= dp => {}
                    _ => invalid[si] = true,
                }
            };
            if rec.op == Opcode::SlotAddr && (rec.aux as usize) < n_slots {
                check_si(rec.aux as usize);
            }
            func.for_each_operand(v, |op| {
                if op.is_valid()
                    && op.index() < val_slot.len()
                    && let Some(si) = val_slot[op.index()]
                {
                    check_si(si);
                }
            });
        }
        if let Terminator::Return(Some(rv)) = blk.term
            && rv.is_valid()
            && rv.index() < val_slot.len()
            && let Some(si) = val_slot[rv.index()]
        {
            invalid[si] = true;
        }
        blk.term.for_each_target(|t| {
            for &arg in func.edge_arg_slice(t.args) {
                if arg.is_valid()
                    && arg.index() < val_slot.len()
                    && let Some(si) = val_slot[arg.index()]
                {
                    invalid[si] = true;
                }
            }
        });
    }

    for si in 0..n_slots {
        if !invalid[si]
            && let (Some((lb, lp)), Some((db, dp))) = (live_loc[si], dead_loc[si])
            && lb == db
            && lp < dp
        {
            func.slot_single_block_lifetime[si] = Some((lb as u32, lp, dp));
        }
    }

    // Finally erase all `StorageLive`/`StorageDead` markers before `LirFunction::try_seal`.
    for blk in &func.blocks {
        for &v in &blk.insts {
            let r = func.inst_table.get_mut(v);
            if !r.is_dead() && matches!(r.op, Opcode::StorageLive | Opcode::StorageDead) {
                r.mark_dead();
            }
        }
    }
    true
}

pub fn lower_abi_and_semantics(func: &mut Function) {
    super::checked_tuple::materialize_compact_results(func);
    // Clear any stale lifetime snapshot; exact post-lowering/post-fsched coordinates are
    // extracted at the end of `post_lir::run_post_lir` right before `LirFunction::try_seal`.
    func.clear_slot_lifetimes();
    let u64_ty = func.types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W64,
        signed: false,
    });
    let usize_ty = func.types.intern_shape(TypeShape::Int {
        width: IntegerWidth::Pointer,
        signed: false,
    });
    let bool_ty = func.types.intern_shape(TypeShape::Bool);
    let unit_ty = func.types.intern_shape(TypeShape::Unit);
    let u8_ty = func.types.intern_shape(TypeShape::Int {
        width: IntegerWidth::W8,
        signed: false,
    });
    let raw_ptr_u8_ty = func.types.intern_shape(TypeShape::RawPointer {
        pointee: u8_ty,
        mutability: Mutability::Mut,
    });

    // Move `func.types` out (O(1), zero clone) so we can read layouts while mutating `func`.
    let types = std::mem::take(&mut func.types);
    let layout = layout::Layout { types: &types, word: u64_ty, unit: unit_ty, ptr: raw_ptr_u8_ty };

    // Lazily created shared cold Trap block for `BoundsCheck` mid-block splits (ir-and-simd.md §2.3).
    let mut shared_bounds_trap_bb: Option<BlockId> = None;
    let mut did_split_block = false;

    // Worklist-style index loop: `BoundsCheck` mid-block splits append `cont_bb` to `func.blocks`,
    // so `while bi < func.blocks.len()` guarantees every newly created continuation block is lowered!
    let mut bi = 0usize;
    while bi < func.blocks.len() {
        let insts = std::mem::take(&mut func.blocks[bi].insts);
        let mut new_insts = Vec::with_capacity(insts.len());
        let mut iter = insts.into_iter();

        while let Some(v) = iter.next() {
            let rec = func.inst(v);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::MakeVariant
                | Opcode::Discriminant
                | Opcode::VariantPayload
                | Opcode::Field
                | Opcode::MakeAggregate
                | Opcode::UpdateField => layout.lower(func, v, rec, &mut new_insts),

                Opcode::MakeSlice => {
                    *func.inst_mut(v) =
                        InstRec::new(Opcode::PackWords, rec.alias, 0, rec.a, rec.b);
                    new_insts.push(v);
                }

                Opcode::SlicePtr => {
                    *func.inst_mut(v) =
                        InstRec::new(Opcode::ExtractWord, rec.alias, 0, rec.a, 0);
                    new_insts.push(v);
                }

                Opcode::SliceLen => {
                    *func.inst_mut(v) =
                        InstRec::extract_word(ValueId(rec.a), 1);
                    new_insts.push(v);
                }

                Opcode::BoundsCheck => {
                    // Stage 3 §2.3: Mid-block CFG split into unsigned `BinOp(Lt, idx, len)`
                    // (`flags = NONE`, strictly unsigned!) + `Branch(cont_bb, shared_trap_bb)`.
                    let idx = ValueId(rec.a);
                    let len = ValueId(rec.b);
                    let trap_bb = match shared_bounds_trap_bb {
                        Some(tb) => tb,
                        None => {
                            let tb = func.new_block();
                            func.blocks[tb.index()].is_cold = true;
                            func.blocks[tb.index()].loop_depth = 0;
                            func.blocks[tb.index()].term = Terminator::Trap {
                                reason: TrapKind::BoundsCheck,
                            };
                            shared_bounds_trap_bb = Some(tb);
                            tb
                        }
                    };
                    let cont_bb = func.new_block();
                    let cur_depth = func.blocks[bi].loop_depth;
                    let cur_cold = func.blocks[bi].is_cold;
                    let orig_term = std::mem::replace(
                        &mut func.blocks[bi].term,
                        Terminator::Unreachable,
                    );
                    let remaining: Vec<ValueId> = iter.collect();
                    func.blocks[cont_bb.index()].insts = remaining;
                    func.blocks[cont_bb.index()].term = orig_term;
                    func.blocks[cont_bb.index()].loop_depth = cur_depth;
                    func.blocks[cont_bb.index()].is_cold = cur_cold;
                    func.blocks[cont_bb.index()].returns_err = func.blocks[bi].returns_err;

                    // Rewrite `v` dead and emit unsigned `cond = Lt(idx, len)` in `bi`.
                    func.inst_mut(v).mark_dead();
                    let cond = func.alloc_inst(
                        InstRec::binop(BinaryOp::Lt, false, idx.0, len.0),
                        bool_ty,
                        ValueFact::UnsignedRange { min: 0, max: 1 },
                    );
                    new_insts.push(cond);
                    func.blocks[bi].term = Terminator::branch(
                        cond,
                        JumpTarget::empty(cont_bb),
                        JumpTarget::empty(trap_bb),
                    );
                    did_split_block = true;
                    break;
                }

                Opcode::HeapAlloc => {
                    // L46 + Backend v3 M4: Read `HeapAllocDecl` from `Function::heap_allocs`
                    // (preserving exact v0-mangled Rust 1.94+ allocator shim symbols when present)
                    // and fallible nullable contract (`ValueFact::Unknown`).
                    let decl = func.heap_alloc_decl(rec.aux);
                    let symbol = if let Some(sid) = decl.alloc_sym {
                        func.symbols
                            .get(sid as usize)
                            .cloned()
                            .unwrap_or_else(|| {
                                if decl.zeroed {
                                    "__rust_alloc_zeroed".to_owned()
                                } else {
                                    "__rust_alloc".to_owned()
                                }
                            })
                    } else if decl.zeroed {
                        "__rust_alloc_zeroed".to_owned()
                    } else {
                        "__rust_alloc".to_owned()
                    };
                    let callee_id = func.add_callee(CalleeDecl::sysv(symbol, FunctionAbi::direct(2)));
                    let (start, len) = func.push_extra(&[rec.a, rec.b]);
                    *func.inst_mut(v) = InstRec::new(
                        Opcode::Call,
                        AliasDomain::SHARED_UNKNOWN,
                        callee_id.0,
                        start,
                        len,
                    );
                    func.set_fact(v, ValueFact::Unknown);
                    new_insts.push(v);
                }

                Opcode::HeapFree => {
                    // L46: Losslessly lower 3-arg `HeapFree([ptr, size, align])` to
                    // `Call(__rust_dealloc(ptr, size, align))`.
                    let ops: Vec<u32> = func.extra_slice(rec.a, rec.b).to_vec();
                    let (ptr_raw, size_raw, align_raw) = if ops.len() >= 3 {
                        (ops[0], ops[1], ops[2])
                    } else {
                        let align_v = func.alloc_scalar(1, usize_ty);
                        new_insts.push(align_v);
                        (
                            ops.first().copied().unwrap_or(0),
                            ops.get(1).copied().unwrap_or(0),
                            align_v.0,
                        )
                    };
                    let dealloc_symbol = if rec.aux >= 1 {
                        func.symbols
                            .get((rec.aux - 1) as usize)
                            .cloned()
                            .unwrap_or_else(|| "__rust_dealloc".to_owned())
                    } else {
                        "__rust_dealloc".to_owned()
                    };
                    let callee_id = func.add_callee(
                        CalleeDecl::sysv(dealloc_symbol, FunctionAbi::fixed(vec![PassMode::Direct; 3], PassMode::Ignore)),
                    );
                    let (start, len) = func.push_extra(&[ptr_raw, size_raw, align_raw]);
                    *func.inst_mut(v) = InstRec::new(
                        Opcode::Call,
                        AliasDomain::SHARED_UNKNOWN,
                        callee_id.0,
                        start,
                        len,
                    );
                    new_insts.push(v);
                }

                Opcode::Assume | Opcode::Escape => {
                    // Semantic proof / escape markers already consumed by S-IR passes; erase.
                    func.inst_mut(v).mark_dead();
                }

                Opcode::StorageLive | Opcode::StorageDead => {
                    // C3: Keep `StorageLive`/`StorageDead` markers alive through `legalize_i128`,
                    // `cleanup_layout_cfg`, and `fsched` so exact final L-IR single-block slot
                    // lifetimes are extracted and erased right before `LirFunction::try_seal`.
                    new_insts.push(v);
                }

                _ => new_insts.push(v),
            }
        }
        func.blocks[bi].insts = new_insts;
        bi += 1;
    }

    func.types = types;
    if did_split_block {
        func.analyze_cfg_and_escapes();
    }
}
