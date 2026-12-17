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

mod copy_fwd;
mod dead_slots;
mod discarded;
pub(crate) use discarded::sink_discarded_copies;
mod inplace_nrvo;
mod return_place;
mod return_relay;
mod slot_tag_thread;
mod sret_call_slot;
pub(crate) use self::return_place::forward_final_return;
mod uninit_splat;
mod store_merge;
mod variant_trim;
mod word_prefix;
pub(crate) use word_prefix::forward_word_prefixes;

pub use self::dead_slots::run_dead_slot_dse;
pub(crate) use self::dead_slots::run_dead_slot_dse_in;
pub use self::inplace_nrvo::run_straight_line_overwrite_dse;
pub use self::store_merge::run_store_merge;
use self::copy_fwd::run_copy_forwarding;
use self::dead_slots::run_dead_slot_write_dse;
use self::inplace_nrvo::{run_narrow_and_inplace_copies, run_sret_nrvo};
use self::store_merge::run_splat_store_coalesce;

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{BinaryOp, CastKind, IntegerWidth, SizeAlign, TypeOracle, TypeShape};

use kfrc_cfg_ir::alias::{AliasDomain, write_may_clobber_read};
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, FuncFlags, Function, InstRec, Opcode, SlotId, Terminator, ValueFact,
    ValueId, decode_binop, decode_cast, encode_cast,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemcpyOptStats {
    pub copies_forwarded: u32,
    pub narrow_or_inplace_copies: u32,
    pub dead_slot_writes_removed: u32,
    pub tags_threaded: u32,
}

impl std::ops::AddAssign for MemcpyOptStats {
    fn add_assign(&mut self, rhs: Self) {
        self.copies_forwarded += rhs.copies_forwarded;
        self.narrow_or_inplace_copies += rhs.narrow_or_inplace_copies;
        self.dead_slot_writes_removed += rhs.dead_slot_writes_removed;
        self.tags_threaded += rhs.tags_threaded;
    }
}

#[inline]
fn ranges_overlap(a_off: u64, a_len: u64, b_off: u64, b_len: u64) -> bool {
    let a_end = a_off.saturating_add(a_len);
    let b_end = b_off.saturating_add(b_len);
    a_off < b_end && b_off < a_end
}

/// A pointer used only as a memory address does not escape. When requested,
/// also record escapes that can mutate the slot: a direct call taking a
/// frozen shared reference may still read it but cannot write through it.
fn slot_escapes(
    func: &Function,
    blocks: impl IntoIterator<Item = BlockId>,
    offsets: &[Option<(SlotId, u64)>],
    mut writable: Option<&mut [bool]>,
) -> Vec<bool> {
    let mut escaped: Vec<_> = func.slots.iter().map(|s| s.is_indirect_ret).collect();
    if let Some(bits) = writable.as_deref_mut() {
        bits.copy_from_slice(&escaped);
    }
    let mut mark = |op: ValueId, direct_call: bool| {
        if let Some(Some((slot, _))) = offsets.get(op.index())
            && let Some(flag) = escaped.get_mut(slot.index())
        {
            *flag = true;
            if let Some(bits) = writable.as_deref_mut()
                && !(direct_call && func.is_freeze_shared_ref_val(op))
            {
                bits[slot.index()] = true;
            }
        }
    };
    for bb in blocks {
        let block = &func.blocks[bb.index()];
        func.for_each_term_operand(&block.term, |v| mark(v, false));
        for &v in &block.insts {
            let r = func.inst(v);
            if r.is_dead() {
                continue;
            }
            match r.op {
                Opcode::SlotAddr | Opcode::Copy | Opcode::FieldAddr | Opcode::Load
                | Opcode::StorageLive | Opcode::StorageDead => {}
                Opcode::Cast if decode_cast(r.aux) == CastKind::PtrToPtr => {}
                Opcode::Store => mark(ValueId(r.b), false),
                Opcode::CopyBytes => {
                    for &raw in func.extra_slice(r.a, r.b).iter().skip(2) {
                        mark(ValueId(raw), false);
                    }
                }
                _ => func.for_each_operand(v, |op| mark(op, r.op == Opcode::Call)),
            }
        }
    }
    escaped
}

/// Run the `memcpyopt` suite on `func`.
pub fn run_memcpyopt(func: &mut Function) -> MemcpyOptStats {
    run_memcpyopt_stage(func, true)
}

/// Run the `memcpyopt` suite on `func`.
///
/// `post_inline` is `false` during Stage 1 `pre_opt_fast` callee preparation (before
/// `result_forward` and round-0 inlining), where `sret_call_slot_elision` and `run_sret_nrvo`
/// stay off so they never destroy `producer(&mut tmp); CopyBytes(&mut arg, &tmp); Try::branch`
/// patterns before `result_forward`, nor alter callee `sret` layouts / inline costs before
/// Stage 2 inlining + SROA.
pub fn run_memcpyopt_stage(func: &mut Function, post_inline: bool) -> MemcpyOptStats {
    let mut cache = crate::OptCache::new(func);
    let has_copies = func.has_opcode_flag(FuncFlags::HAS_COPY_BYTES);
    run_memcpyopt_stage_cached(func, post_inline, &mut cache, has_copies)
}

/// Query the current graph, never a snapshot indexed by pre-forward ValueIds.
pub(crate) fn run_memcpyopt_stage_cached(
    func: &mut Function,
    post_inline: bool,
    cache: &mut crate::OptCache,
    has_copies: bool,
) -> MemcpyOptStats {
    let mut stats = MemcpyOptStats::default();

    // Consume the analysis before any store/slot rewrites can invalidate it.
    if has_copies {
        variant_trim::run_variant_copy_trim(func, cache, &mut stats);
    }
    run_splat_store_coalesce(func, &mut stats);
    stats.narrow_or_inplace_copies += run_store_merge(func);

    if has_copies {
        if !kfrc_cfg_ir::PassEnv::get().is_disabled("uninit_splat") {
            stats.dead_slot_writes_removed += uninit_splat::elide_uninit_splats(func);
        }
        if return_place::forward_return_stores(func) {
            stats.narrow_or_inplace_copies += 1;
        }
        run_copy_forwarding(func, &mut stats);
        let rpo = cache.ir.rpo(func);
        run_dead_slot_write_dse(func, &mut stats, rpo);
        if slot_tag_thread::run_slot_tag_threading(func, &mut stats) {
            run_copy_forwarding(func, &mut stats);
            let rpo = cache.ir.rpo(func);
            run_dead_slot_write_dse(func, &mut stats, rpo);
        }
        // Threading can change the CFG. The remaining passes only rewrite
        // instructions, so one fresh order covers all their provenance scans.
        let rpo = cache.ir.rpo(func);
        run_narrow_and_inplace_copies(func, &mut stats, rpo);
        if post_inline {
            if sret_call_slot::run_sret_call_slot_elision(func, &mut stats, rpo) {
                run_copy_forwarding(func, &mut stats);
            }
            run_sret_nrvo(func, &mut stats, rpo);
        }
        run_dead_slot_write_dse(func, &mut stats, rpo);
    } else if !func.slots.is_empty() {
        let rpo = cache.ir.rpo(func);
        run_dead_slot_write_dse(func, &mut stats, rpo);
    }

    if stats.copies_forwarded > 0
        || stats.narrow_or_inplace_copies > 0
        || stats.dead_slot_writes_removed > 0
        || stats.tags_threaded > 0
    {
        func.recompute_uses_in(cache.ir.rpo(func));
    }
    stats
}

/// Missing offsets do not imply a non-local pointer. In particular, an
/// indexed projection can still name the exact domain being written.
fn touches_slot(
    f: &Function,
    slot: SlotId,
    source: Option<(SlotId, u64)>,
    domain: AliasDomain,
    escape: kfrc_cfg_ir::alias::EscapeState,
) -> bool {
    match source {
        Some((id, _)) => id == slot,
        None => {
            let local = f.slots[slot.index()].alias;
            local.is_none() || domain.is_none() || kfrc_cfg_ir::alias::may_alias(local, domain, escape)
        }
    }
}

/// Two independent non-overlapping copies through a temporary do not prove
/// that the endpoints themselves are disjoint. In particular, two distinct
/// raw parameters can point into overlapping ranges of the same allocation.
fn disjoint_copy_endpoints(
    dst: (Option<(SlotId, u64)>, AliasDomain),
    src: (Option<(SlotId, u64)>, AliasDomain),
    escape: kfrc_cfg_ir::alias::EscapeState,
) -> bool {
    match (dst, src) {
        ((Some((d, _)), _), (Some((s, _)), _)) => d != s,
        ((ds, d), (ss, s)) => {
            (ds.is_some() || ss.is_some() || (!d.is_shared_unknown() && !s.is_shared_unknown()))
                && !kfrc_cfg_ir::alias::may_alias(d, s, escape)
        }
    }
}

fn projection_offset(r: InstRec) -> Option<u64> {
    match r.op {
        Opcode::Copy => Some(0),
        Opcode::FieldAddr => Some(u64::from(r.aux)),
        Opcode::Cast if matches!(decode_cast(r.aux), CastKind::PtrToPtr | CastKind::Transmute) => {
            Some(0)
        }
        _ => None,
    }
}

/// Trace in definition order: inlining can place a dominating SlotAddr in a
/// higher-numbered block than the FieldAddr. A missed projection can turn
/// a whole copy into a partial write. Record live SSA uses on request.
fn projections<T: Copy>(
    f: &Function,
    rpo: &[BlockId],
    local: impl Fn(SlotId) -> T,
    returned: Option<(ValueId, T)>,
    mut used: Option<&mut [bool]>,
) -> Vec<Option<(T, u64)>> {
    let mut offsets = vec![None; f.num_insts()];
    if let Some((ptr, root)) = returned {
        offsets[ptr.index()] = Some((root, 0u64));
    }
    let note = |bits: &mut [bool], v: ValueId| {
        if let Some(bit) = bits.get_mut(v.index()) {
            *bit = true;
        }
    };
    for &bb in rpo {
        let block = &f.blocks[bb.index()];
        if let Some(bits) = used.as_deref_mut() {
            f.for_each_term_operand(&block.term, |v| note(bits, v));
        }
        for &v in &block.insts {
            let r = f.inst(v);
            if r.is_dead() {
                continue;
            }
            if let Some(bits) = used.as_deref_mut() {
                f.for_each_rec_operand(r, |op| note(bits, op));
            }
            if r.op == Opcode::SlotAddr && (r.aux as usize) < f.slots.len() {
                offsets[v.index()] = Some((local(SlotId(r.aux)), 0));
            } else if let Some(add) = projection_offset(r)
                && let Some(&Some((root, off))) = offsets.get(r.a as usize)
            {
                offsets[v.index()] = off.checked_add(add).map(|o| (root, o));
            }
        }
    }
    offsets
}

fn slot_offsets(f: &Function, rpo: &[BlockId]) -> Vec<Option<(SlotId, u64)>> {
    projections(f, rpo, |s| s, None, None)
}

#[derive(Clone, Copy)]
enum Root {
    Slot(SlotId),
    Caller,
}

struct ReturnOffsets(Vec<Option<(Root, u64)>>);

impl ReturnOffsets {
    fn trace(
        f: &Function,
        rpo: &[BlockId],
        caller: Option<ValueId>,
        used: Option<&mut [bool]>,
    ) -> Self {
        Self(projections(
            f,
            rpo,
            Root::Slot,
            caller.map(|v| (v, Root::Caller)),
            used,
        ))
    }

    fn slot(&self, v: ValueId) -> Option<(SlotId, u64)> {
        match *self.0.get(v.index())? {
            Some((Root::Slot(id), off)) => Some((id, off)),
            _ => None,
        }
    }

    fn caller(&self, v: ValueId) -> Option<u64> {
        match *self.0.get(v.index())? {
            Some((Root::Caller, off)) => Some(off),
            _ => None,
        }
    }
}

fn caller_sret_layout(f: &Function) -> Option<(ValueId, u64, u64)> {
    let size = kfrc_cfg_ir::abi::sret_return_size(f)?;
    let ty = match f.types.shape(f.return_ty) {
        TypeShape::PlaceAddress { pointee } => *pointee,
        _ => f.return_ty,
    };
    Some((
        f.param_values[0],
        size,
        f.types.size_align(ty).map_or(1, |sa| sa.align),
    ))
}

fn sret_alias(f: &Function, p: ValueId) -> AliasDomain {
    let alias = f.inst(p).alias;
    if alias.is_none() {
        AliasDomain::unique(0)
    } else {
        alias
    }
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
/// `PtrToPtr`/`Transmute`, `FieldAddr`, and `IndexAddr`. Offsets are comparison keys;
/// the merged access still uses the original lowest-address pointer.
fn trace_indexed_offset(func: &Function, mut v: ValueId) -> Option<(PtrBase, i64)> {
    let mut off = 0i64;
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
                // IndexAddr computes base + index * stride modulo 2^64. Thus
                // (i + k) * stride and i * stride + k * stride agree even when
                // i + k wraps, but only for address-width integer arithmetic.
                let mut dyn_idx = idx_v;
                if irec.op == Opcode::BinOp
                    && matches!(func.scalar_int_info(func.ty(idx_v)), Some((64, _)))
                {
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
                        let signed_k: Option<i64> = match bop {
                            BinaryOp::Add | BinaryOp::AddUnchecked => Some(k as i64),
                            BinaryOp::Sub | BinaryOp::SubUnchecked => Some(-(k as i64)),
                            BinaryOp::BitOr => {
                                let lrec = func.inst(lhs);
                                (lrec.op == Opcode::BinOp
                                    && matches!(
                                        decode_binop(lrec.aux),
                                        BinaryOp::Shl | BinaryOp::ShlUnchecked
                                    )
                                    && matches!(
                                        func.fact(ValueId(lrec.b)),
                                        ValueFact::Const(s) if s >= 1 && s < 64 && k < (1u64 << s)
                                    ))
                                .then_some(k as i64)
                            }
                            _ => None,
                        };
                        if let Some(sk) = signed_k {
                            let delta = sk.checked_mul(stride)?;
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
    if !root.is_valid() || root.index() >= func.num_insts() {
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
        && let TypeShape::Reference { mutability: kfrc_body::Mutability::Not, pointee } = func.types.shape(func.ty(root))
        && func.types.is_freeze(*pointee)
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
fn trace_base_offset(func: &Function, v: ValueId) -> (ValueId, u64) {
    field_base(func, v, 8)
}

/// Only trace copies and pointer casts here. Transmutes and indexing
/// are admitted by other analyses with different alias proofs.
fn field_base(f: &Function, mut v: ValueId, depth: usize) -> (ValueId, u64) {
    let mut off = 0;
    for _ in 0..depth {
        let Some(&r) = f.insts().get(v.index()) else { break };
        match r.op {
            Opcode::Copy => {}
            Opcode::Cast if decode_cast(r.aux) == CastKind::PtrToPtr => {}
            Opcode::FieldAddr => off += u64::from(r.aux),
            _ => break,
        }
        v = ValueId(r.a);
    }
    (v, off)
}

fn trace_slot_offset(f: &Function, v: ValueId) -> Option<(SlotId, u64)> {
    // The eight-record budget includes the SlotAddr.
    let (base, off) = field_base(f, v, 7);
    let r = f.insts().get(base.index())?;
    (r.op == Opcode::SlotAddr).then_some((SlotId(r.aux), off))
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


#[cfg(test)]
mod contiguous_tests;
#[cfg(test)]
mod snapshot_tests;
