//! V8 Reverse-RPO Block-Local DAG Pattern-Matching Instruction Selector (`Backend v3` M2).
//!
//! Runs in strict O(N) time over a basic block (Tier 1 / Tier 2; bypassed for Tier 0):
//! 1. **Forward Pre-Scan**: computes block-local instruction positions `inst_pos[v]` and
//!    monotonically increasing memory-effect epochs `effect_epoch[pi]`, paired with the
//!    1-byte `AliasDomain` of each `Store` writer (Backend v3 S4 Memory Alias Epoch guard).
//! 2. **Reverse Block Traversal (`pi = len-1 .. 0`)**: matches multi-node x86-64 idioms
//!    with depth <= 4 and marks single-use absorbed producers as `covered` so they emit zero
//!    redundant machine instructions:
//!    - In-place RMW updates (`Store(addr, BinOp(Load(addr), imm/reg))` → `AluMI`/`AluMR`)
//!    - Narrow extending loads (`Cast(IntToInt)(Load8/16/32(addr))` → `Load`/`LoadSx`)
//!    - Memory-source ALU (`BinOp(lhs, Load(addr))` → `AluRM` with `TiedDef(1)`)
//!    - 3-op compound `lea` (`Add(Add(a, b), imm32)`, `Add(a, Shl(b, 1..=3))`,
//!      `Add(Add(a, Shl(b, 1..=3)), imm32)`, `Add(a, Mul(b, 2|4|8))`)
//!    - Complex SIB address folding (`resolve_mem_addr`) with dead single-use producer absorption.

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{BinaryOp, CastKind, TypeOracle, TypeShape};
use kfrc_cfg_ir::alias::{AliasDomain, EscapeState, write_may_clobber_read};
use kfrc_cfg_ir::ir::{BlockData, ConstData, Function, Opcode, ValueId, decode_binop, decode_cast};

use crate::mir::{AluOp, MInst, MemOp, PReg, Reg};

use super::IselCtx;

/// Base of a folded x86-64 memory operand (single source of truth shared between
/// `select_mem_op` and `match_block_dag`).
#[derive(Clone, Copy, Debug)]
pub(super) enum ResolvedMemBase {
    RbpSlot(i32),
    VReg(ValueId),
}

/// Result of folding an address expression into `[base + idx*scale + disp]`.
#[derive(Clone, Debug)]
pub(super) struct ResolvedMemAddr {
    pub base: ResolvedMemBase,
    pub index: Option<(ValueId, u8)>,
    pub disp: i32,
    /// Ordered consumer-to-producer list of intermediate address nodes traversed
    /// during folding. Only a contiguous prefix of single-use same-block nodes may
    /// be marked `covered` (Soundness: if a node has `uses > 1`, its inner inputs
    /// are still required when that node itself is emitted).
    pub absorbed: Vec<ValueId>,
}

/// Extract an `i32` scalar constant from `v` if `v` is an `Opcode::Const(Scalar)`.
#[inline]
fn const_i32_of(func: &Function, v: ValueId) -> Option<i32> {
    let rec = func.inst(v);
    if rec.op == Opcode::Const
        && let ConstData::Scalar(c) = func.consts[rec.aux as usize]
    {
        return i32::try_from(c as i64).ok();
    }
    None
}

/// Extract a power-of-two SIB scale `(idx_val, scale_in_2_4_8)` from `Shl(idx, 1..=3)` or `Mul(idx, 2|4|8)`.
/// Returns `(idx_val, scale, Some(scale_node_v))` when matched on a 64-bit integer op.
#[inline]
fn match_scaled_index(func: &Function, v: ValueId) -> Option<(ValueId, u8)> {
    let rec = func.inst(v);
    if rec.is_dead() || rec.is_pinned() || rec.op != Opcode::BinOp {
        return None;
    }
    let (bits, _) = func.scalar_int_info(func.ty(v))?;
    if bits != 64 {
        return None;
    }
    match decode_binop(rec.aux) {
        BinaryOp::Shl => {
            let sh = const_i32_of(func, ValueId(rec.b))?;
            if (1..=3).contains(&sh) {
                Some((ValueId(rec.a), 1u8 << (sh as u8)))
            } else {
                None
            }
        }
        BinaryOp::Mul | BinaryOp::MulUnchecked => {
            if let Some(k) = const_i32_of(func, ValueId(rec.b))
                && matches!(k, 2 | 4 | 8)
            {
                Some((ValueId(rec.a), k as u8))
            } else if let Some(k) = const_i32_of(func, ValueId(rec.a))
                && matches!(k, 2 | 4 | 8)
            {
                Some((ValueId(rec.b), k as u8))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Unwrap loop-invariant / constant-offset pointer chains (`FieldAddr`, `Add`/`Sub`/`Offset`,
/// constant-index `IndexAddr`, `Copy`, `PtrToPtr`/`Transmute`, and negative-offset `SlotAddr`)
/// out of a SIB base pointer `base_v` so `t = p + C` folds directly into `[p + idx*scale + C]`
/// (Wave 7C `x64_rebase`), freeing the GPR holding `t` across hot loops.
fn rebase_const_base(
    func: &Function,
    slot_offsets: &[i32],
    mut base: ValueId,
    mut disp: i32,
    absorbed: &mut Vec<ValueId>,
) -> (ResolvedMemBase, i32) {
    if kfrc_cfg_ir::PassEnv::get().is_disabled("x64_rebase") {
        return (ResolvedMemBase::VReg(base), disp);
    }
    for _ in 0..6 {
        let rec = func.inst(base);
        if rec.is_pinned() {
            break;
        }
        match rec.op {
            Opcode::Copy => {
                absorbed.push(base);
                base = ValueId(rec.a);
            }
            Opcode::Cast
                if matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ) =>
            {
                absorbed.push(base);
                base = ValueId(rec.a);
            }
            Opcode::FieldAddr => {
                if let Ok(aux_i32) = i32::try_from(rec.aux)
                    && let Some(next_disp) = disp.checked_add(aux_i32)
                {
                    absorbed.push(base);
                    disp = next_disp;
                    base = ValueId(rec.a);
                } else {
                    break;
                }
            }
            Opcode::IndexAddr => {
                let stride = rec.aux;
                if let Some(k) = const_i32_of(func, ValueId(rec.b))
                    && let Some(scaled64) = i64::from(k).checked_mul(i64::from(stride))
                    && let Ok(scaled) = i32::try_from(scaled64)
                    && let Some(next_disp) = disp.checked_add(scaled)
                {
                    absorbed.push(base);
                    disp = next_disp;
                    base = ValueId(rec.a);
                } else {
                    break;
                }
            }
            Opcode::BinOp => {
                let bop = decode_binop(rec.aux);
                let delta_and_base = match bop {
                    BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset => {
                        if let Some(k) = const_i32_of(func, ValueId(rec.b)) {
                            Some((k, ValueId(rec.a)))
                        } else if matches!(bop, BinaryOp::Add | BinaryOp::AddUnchecked)
                            && let Some(k) = const_i32_of(func, ValueId(rec.a))
                        {
                            Some((k, ValueId(rec.b)))
                        } else {
                            None
                        }
                    }
                    BinaryOp::Sub | BinaryOp::SubUnchecked => const_i32_of(func, ValueId(rec.b))
                        .and_then(|k| k.checked_neg().map(|nk| (nk, ValueId(rec.a)))),
                    _ => None,
                };
                if let Some((d, inner)) = delta_and_base
                    && let Some(next_disp) = disp.checked_add(d)
                {
                    absorbed.push(base);
                    disp = next_disp;
                    base = inner;
                } else {
                    break;
                }
            }
            Opcode::SlotAddr => {
                // Keep `slot_disp < 0` so `rewrite_neg_rbp_to_rsp` recognizes it as a local slot.
                let off = slot_offsets[rec.aux as usize];
                if let Some(slot_disp) = off.checked_add(disp)
                    && slot_disp < 0
                {
                    absorbed.push(base);
                    return (ResolvedMemBase::RbpSlot(slot_disp), 0);
                }
                break;
            }
            _ => break,
        }
    }
    (ResolvedMemBase::VReg(base), disp)
}

/// Single source of truth for folding an address `ValueId` + `extra_disp` into native
/// x86-64 `[base + idx*scale + disp]` SIB form, recording the exact traversed chain in
/// `absorbed` (outermost-first).
pub(super) fn resolve_mem_addr(
    func: &Function,
    slot_offsets: &[i32],
    mut addr: ValueId,
    mut extra_disp: i32,
) -> ResolvedMemAddr {
    let mut absorbed: Vec<ValueId> = Vec::new();
    for _ in 0..8 {
        let arec = func.inst(addr);
        if arec.is_pinned() {
            break;
        }
        match arec.op {
            Opcode::Copy => {
                absorbed.push(addr);
                addr = ValueId(arec.a);
            }
            Opcode::Cast
                if matches!(
                    decode_cast(arec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ) =>
            {
                absorbed.push(addr);
                addr = ValueId(arec.a);
            }
            Opcode::FieldAddr => {
                if let Ok(aux_i32) = i32::try_from(arec.aux)
                    && let Some(next_disp) = extra_disp.checked_add(aux_i32)
                {
                    absorbed.push(addr);
                    extra_disp = next_disp;
                    addr = ValueId(arec.a);
                } else {
                    break;
                }
            }
            Opcode::BinOp => {
                let bop = decode_binop(arec.aux);
                let delta_and_base = match bop {
                    BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset => {
                        if let Some(k) = const_i32_of(func, ValueId(arec.b)) {
                            Some((k, ValueId(arec.a)))
                        } else if matches!(bop, BinaryOp::Add | BinaryOp::AddUnchecked)
                            && let Some(k) = const_i32_of(func, ValueId(arec.a))
                        {
                            Some((k, ValueId(arec.b)))
                        } else {
                            None
                        }
                    }
                    BinaryOp::Sub | BinaryOp::SubUnchecked => {
                        const_i32_of(func, ValueId(arec.b))
                            .and_then(|k| k.checked_neg().map(|nk| (nk, ValueId(arec.a))))
                    }
                    _ => None,
                };
                if let Some((d, base_v)) = delta_and_base
                    && let Some(next_disp) = extra_disp.checked_add(d)
                {
                    absorbed.push(addr);
                    extra_disp = next_disp;
                    addr = base_v;
                    continue;
                }
                // Complex SIB: `Add(base, Shl(idx, 1..=3))` / `Add(base, Mul(idx, 2|4|8))` / `Add(base, idx)`.
                if matches!(bop, BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset)
                    && func
                        .types
                        .size_align(func.ty(addr))
                        .is_some_and(|sa| sa.size == 8)
                {
                    let a_id = ValueId(arec.a);
                    let b_id = ValueId(arec.b);
                    if let Some((idx_v, scale)) = match_scaled_index(func, b_id) {
                        absorbed.push(addr);
                        absorbed.push(b_id);
                        let (base, disp) =
                            rebase_const_base(func, slot_offsets, a_id, extra_disp, &mut absorbed);
                        return ResolvedMemAddr {
                            base,
                            index: Some((idx_v, scale)),
                            disp,
                            absorbed,
                        };
                    }
                    if matches!(bop, BinaryOp::Add | BinaryOp::AddUnchecked)
                        && let Some((idx_v, scale)) = match_scaled_index(func, a_id)
                    {
                        absorbed.push(addr);
                        absorbed.push(a_id);
                        let (base, disp) =
                            rebase_const_base(func, slot_offsets, b_id, extra_disp, &mut absorbed);
                        return ResolvedMemAddr {
                            base,
                            index: Some((idx_v, scale)),
                            disp,
                            absorbed,
                        };
                    }
                    // Plain `Add(base, idx)` -> `[base + idx*1 + disp]` when both are 64-bit non-const.
                    if const_i32_of(func, a_id).is_none()
                        && const_i32_of(func, b_id).is_none()
                        && func
                            .types
                            .size_align(func.ty(a_id))
                            .is_some_and(|sa| sa.size == 8)
                        && func
                            .types
                            .size_align(func.ty(b_id))
                            .is_some_and(|sa| sa.size == 8)
                    {
                        absorbed.push(addr);
                        let (base, disp) =
                            rebase_const_base(func, slot_offsets, a_id, extra_disp, &mut absorbed);
                        return ResolvedMemAddr {
                            base,
                            index: Some((b_id, 1)),
                            disp,
                            absorbed,
                        };
                    }
                }
                break;
            }
            Opcode::SlotAddr => {
                let off = slot_offsets[arec.aux as usize];
                if let Some(disp) = off.checked_add(extra_disp) {
                    absorbed.push(addr);
                    return ResolvedMemAddr {
                        base: ResolvedMemBase::RbpSlot(disp),
                        index: None,
                        disp: 0,
                        absorbed,
                    };
                }
                break;
            }
            Opcode::IndexAddr => {
                let stride = arec.aux;
                let idx_id = ValueId(arec.b);
                // Wave 6C (`wave6_algebra`): Fold ANY constant-index `IndexAddr` (including
                // negative offsets like `hashbrown::Bucket::as_ptr` `idx = -1, stride = 16`)
                // directly into `[base + disp]` whenever `idx * stride` fits in `i32`!
                if !kfrc_cfg_ir::PassEnv::get().is_disabled("wave6_algebra")
                    && let Some(k) = const_i32_of(func, idx_id)
                    && let Some(scaled64) = i64::from(k).checked_mul(i64::from(stride))
                    && let Ok(scaled) = i32::try_from(scaled64)
                    && let Some(next_disp) = extra_disp.checked_add(scaled)
                {
                    absorbed.push(addr);
                    extra_disp = next_disp;
                    addr = ValueId(arec.a);
                    continue;
                }
                if !matches!(stride, 1 | 2 | 4 | 8) {
                    break;
                }
                let stride = stride as i32;
                if let Some(k) = const_i32_of(func, idx_id)
                    && let Some(scaled) = k.checked_mul(stride)
                    && let Some(next_disp) = extra_disp.checked_add(scaled)
                {
                    absorbed.push(addr);
                    extra_disp = next_disp;
                    addr = ValueId(arec.a);
                    continue;
                }
                absorbed.push(addr);
                let irec = func.inst(idx_id);
                let mut final_idx = idx_id;
                if irec.op == Opcode::BinOp
                    && matches!(func.scalar_int_info(func.ty(idx_id)), Some((64, _)))
                    && let Some(k) = const_i32_of(func, ValueId(irec.b))
                {
                    let op = decode_binop(irec.aux);
                    let delta = match op {
                        BinaryOp::Add | BinaryOp::AddUnchecked => k.checked_mul(stride),
                        BinaryOp::Sub | BinaryOp::SubUnchecked => {
                            k.checked_neg().and_then(|nk| nk.checked_mul(stride))
                        }
                        _ => None,
                    };
                    if let Some(d) = delta
                        && let Some(next_disp) = extra_disp.checked_add(d)
                    {
                        extra_disp = next_disp;
                        final_idx = ValueId(irec.a);
                        absorbed.push(idx_id);
                    }
                }
                // The displacement above is in bytes already. Combine only
                // the remaining variable scale with the element stride.
                let mut scale = arec.aux as u8;
                if func.inst(final_idx).uses == 1
                    && let Some((index, factor)) = match_scaled_index(func, final_idx)
                    && scale * factor <= 8
                {
                    absorbed.push(final_idx);
                    final_idx = index;
                    scale *= factor;
                }
                let (base, disp) = rebase_const_base(
                    func,
                    slot_offsets,
                    ValueId(arec.a),
                    extra_disp,
                    &mut absorbed,
                );
                return ResolvedMemAddr {
                    base,
                    index: Some((final_idx, scale)),
                    disp,
                    absorbed,
                };
            }
            _ => break,
        }
    }
    ResolvedMemAddr {
        base: ResolvedMemBase::VReg(addr),
        index: None,
        disp: extra_disp,
        absorbed,
    }
}

/// Block-local memory effect epoch and 1B `AliasDomain` writer table (Backend v3 S4).
pub(super) struct BlockEffectMap<'a> {
    insts: &'a [ValueId],
    shared_offsets: &'a [i32],
    pub inst_pos: HashMap<ValueId, usize>,
    /// Monotonically non-decreasing effect epoch at each instruction index (length = `block.insts.len() + 1`).
    epoch: Vec<u32>,
    /// Memory writers in block order: `(pos, writer_alias, is_hard_barrier)`.
    writers: Vec<(usize, AliasDomain, bool)>,
    escape_out: EscapeState,
}

impl<'a> BlockEffectMap<'a> {
    pub(super) fn build(func: &Function, block: &'a BlockData, shared_offsets: &'a [i32]) -> Self {
        let n = block.insts.len();
        let mut inst_pos: HashMap<ValueId, usize> =
            HashMap::with_capacity_and_hasher(n, Default::default());
        let mut epoch = Vec::with_capacity(n + 1);
        let mut writers = Vec::new();
        let mut cur_epoch = 0u32;

        for (pi, &iv) in block.insts.iter().enumerate() {
            inst_pos.insert(iv, pi);
            epoch.push(cur_epoch);
            let rec = func.inst(iv);
            if rec.is_dead() {
                continue;
            }
            match rec.op {
                Opcode::Store => {
                    cur_epoch += 1;
                    writers.push((pi, func.memory_access_alias(rec), false));
                }
                _ if rec.blocks_load_motion() => {
                    cur_epoch += 1;
                    writers.push((pi, AliasDomain::SHARED_UNKNOWN, true));
                }
                _ => {}
            }
        }
        epoch.push(cur_epoch);

        Self {
            insts: &block.insts,
            shared_offsets,
            inst_pos,
            epoch,
            writers,
            escape_out: block.escape_out,
        }
    }

    /// S4 Memory Alias Epoch guard: returns `true` iff sinking a `Load` with `load_alias`
    /// from `load_pos` to `consumer_pos` (`load_pos < consumer_pos`) is 100% sound.
    ///
    /// Fast path O(1): if `epoch[load_pos + 1] == epoch[consumer_pos]`, zero writers exist
    /// between them. Otherwise checks each intervening writer; hard barriers (`Call`, `Asm`,
    /// `CopyBytes`, `Atomic*`, `Fence`) always reject, while `Store` writers are checked via
    /// the 1B `AliasDomain` flow-sensitive `write_may_clobber_read`.
    #[inline]
    pub(super) fn mem_safe_between(
        &self,
        func: &Function,
        load_pos: usize,
        consumer_pos: usize,
        load: kfrc_cfg_ir::ir::InstRec,
    ) -> bool {
        debug_assert!(load_pos < consumer_pos);
        if load.is_pinned() {
            return false;
        }
        if self.epoch[load_pos + 1] == self.epoch[consumer_pos] {
            return true;
        }
        let load_alias = func.memory_access_alias(load);
        // Binary search first writer with `w_pos > load_pos`.
        let start = self.writers.partition_point(|&(wp, _, _)| wp <= load_pos);
        for &(wp, w_alias, hard_barrier) in &self.writers[start..] {
            if wp >= consumer_pos {
                break;
            }
            if hard_barrier {
                return false;
            }
            if write_may_clobber_read(w_alias, load_alias, self.escape_out)
                || (!self.shared_offsets.is_empty()
                    && frame_overlap(func, self.shared_offsets, load.a, func.inst(self.insts[wp]).a))
            {
                return false;
            }
        }
        true
    }
}

/// After coloring, non-aliasing locals may occupy overlapping frame bytes
/// at different times. The lifetime markers have already been erased. A
/// folded load must stay on its side of any write to that same storage.
fn frame_overlap(f: &Function, offsets: &[i32], a: u32, b: u32) -> bool {
    let region = |raw| {
        let (root, _) = kfrc_cfg_ir::pointer::trace_base_offset_signed(f, ValueId(raw), 0);
        let r = f.inst(root);
        match r.op {
            Opcode::SlotAddr => {
                let i = r.aux as usize;
                let lo = i64::from(offsets[i]);
                Some(lo..lo + i64::from(f.slots[i].size))
            }
            // Cannot denote a local assigned to this frame by the allocator.
            Opcode::Param | Opcode::SymbolAddr | Opcode::TlsAddr | Opcode::HeapAlloc => None,
            // A phi, a dynamic index or a long address chain may hide a slot.
            _ => Some(i64::MIN..i64::MAX),
        }
    };
    matches!((region(a), region(b)), (Some(x), Some(y)) if x.start < y.end && y.start < x.end)
}

/// Fused DAG pattern selected for a root instruction in a basic block.
#[derive(Clone, Copy, Debug)]
pub(super) enum DagMatch {
    /// A narrow store already discards all high bits of its source register.
    StoreLow { src: ValueId, bytes: u8 },
    /// Only the low bytes of this operation reach its sole consumer.
    LowBinOp { lhs: ValueId, rhs: ValueId },
    XmmLoad { load: ValueId, kind: crate::mir::XmmIntLoad },
    /// `Store(addr, BinOp(Load(addr), imm32))` -> `MInst::AluMI`
    RmwImm {
        op: AluOp,
        mem_ptr: ValueId,
        mem_off: i32,
        imm: i32,
        bytes: u8,
    },
    /// `Store(addr, BinOp(Load(addr), src_val))` -> `MInst::AluMR`
    RmwReg {
        op: AluOp,
        mem_ptr: ValueId,
        mem_off: i32,
        src_val: ValueId,
        bytes: u8,
    },
    /// `Cast(IntToInt)(Load8/16/32(addr))` -> `MInst::Load` (zext) or `MInst::LoadSx` (sext)
    LoadExt {
        mem_ptr: ValueId,
        mem_off: i32,
        src_bytes: u8,
        signed: bool,
    },
    /// `BinOp(lhs_val, Load(addr))` -> `MInst::AluRM` (`TiedDef(1)`)
    AluMem {
        op: AluOp,
        lhs_val: ValueId,
        mem_ptr: ValueId,
        mem_off: i32,
        bytes: u8,
    },
    /// 3-op compound `lea dst, [base + idx*scale + disp]`
    Lea3Op {
        base_val: ValueId,
        idx_val: ValueId,
        scale: u8,
        disp: i32,
    },
}

/// Output of the V8 reverse-RPO block-local DAG matcher.
#[derive(Default)]
pub(super) struct BlockDagPlan {
    /// Single-use producer values completely absorbed into a later consumer (skip emitting!).
    pub covered: HashSet<ValueId>,
    /// Root instructions overridden by a multi-node DAG match.
    pub matches: HashMap<ValueId, DagMatch>,
}

#[inline]
fn binop_to_rmw_alu(bop: BinaryOp) -> Option<(AluOp, bool /* commutative */)> {
    match bop {
        BinaryOp::Add | BinaryOp::AddUnchecked => Some((AluOp::Add, true)),
        BinaryOp::Sub | BinaryOp::SubUnchecked => Some((AluOp::Sub, false)),
        BinaryOp::BitAnd => Some((AluOp::And, true)),
        BinaryOp::BitOr => Some((AluOp::Or, true)),
        BinaryOp::BitXor => Some((AluOp::Xor, true)),
        _ => None,
    }
}

/// Mark the maximal contiguous prefix of single-use same-block nodes in `absorbed` as `covered`.
#[inline]
fn cover_absorbed_chain(
    func: &Function,
    effects: &BlockEffectMap,
    absorbed: &[ValueId],
    covered: &mut HashSet<ValueId>,
) {
    for &node in absorbed {
        let rec = func.inst(node);
        if effects.inst_pos.contains_key(&node) && rec.uses == 1 && !rec.is_pinned() {
            covered.insert(node);
        } else {
            // Stop at the first multi-use or cross-block node: its inputs are still needed
            // when that node itself is lowered.
            break;
        }
    }
}

// Removing a narrowing conversion is valid only when the consumer
// discards the same high bits. Never bypass a signed widening cast.
fn truncation_source(func: &Function, v: ValueId, bits: u8) -> Option<ValueId> {
    let r = func.inst(v);
    if r.op != Opcode::Cast || r.is_dead() || r.is_pinned() || r.uses != 1
        || decode_cast(r.aux) != CastKind::IntToInt
    {
        return None;
    }
    let src = ValueId(r.a);
    let TypeShape::Int { width: to, .. } = func.types.shape(func.ty(v)) else { return None };
    let TypeShape::Int { width: from, .. } = func.types.shape(func.ty(src)) else { return None };
    (to.bits(64) == bits && from.bits(64) > bits && from.bits(64) <= 64
        && func.inst(src).op != Opcode::Const).then_some(src)
}

mod xmm;

/// Run the V8 reverse-RPO block-local DAG pattern matcher on `block`.
pub(super) fn match_block_dag(
    func: &Function,
    slot_offsets: &[i32],
    block: &BlockData,
    effects: &BlockEffectMap,
    pre_skipped: &HashSet<ValueId>,
    fused_cmp_loads: &HashMap<ValueId, (ValueId, bool)>,
    fused_vec_loads: &HashMap<ValueId, (ValueId, bool)>,
) -> BlockDagPlan {
    let mut plan = BlockDagPlan::default();

    // First, absorb single-use address chains of loads already fused into `CmpRM`/`CmpMI` or `VecBinOp`.
    for &(load_v, _) in fused_cmp_loads.values().chain(fused_vec_loads.values()) {
        let lrec = func.inst(load_v);
        let res = resolve_mem_addr(func, slot_offsets, ValueId(lrec.a), lrec.aux as i32);
        cover_absorbed_chain(func, effects, &res.absorbed, &mut plan.covered);
    }

    // Reverse traversal: visit consumers BEFORE their single-use producers.
    for pi in (0..block.insts.len()).rev() {
        let v = block.insts[pi];
        let rec = func.inst(v);
        if rec.is_dead() || pre_skipped.contains(&v) || plan.covered.contains(&v) {
            continue;
        }

        match rec.op {
            Opcode::VecUnary | Opcode::VecBinOp => {
                if let Some((kind, load, unpack)) = xmm::match_load(func, v, effects)
                    && std::iter::once(&load).chain(unpack.iter().flatten())
                        .all(|n| !pre_skipped.contains(n) && !plan.covered.contains(n))
                {
                    plan.covered.insert(load);
                    plan.covered.extend(unpack.into_iter().flatten());
                    plan.matches.insert(v, DagMatch::XmmLoad { load, kind });
                    let lr = func.inst(load);
                    let addr = resolve_mem_addr(func, slot_offsets, ValueId(lr.a), lr.aux as i32);
                    cover_absorbed_chain(func, effects, &addr.absorbed, &mut plan.covered);
                }
            }
            // 1. In-place Memory RMW: `Store(addr, BinOp(Load(addr), imm/reg))`
            Opcode::Store => {
                let mut matched_rmw = false;
                let store_ptr = ValueId(rec.a);
                let store_off = rec.aux as i32;
                let val_id = ValueId(rec.b);
                if let Some((bits, _)) = func.scalar_int_info(func.ty(val_id))
                    && matches!(bits, 8 | 16 | 32 | 64)
                    && let Some(&bpos) = effects.inst_pos.get(&val_id)
                    && bpos < pi
                {
                    let brec = func.inst(val_id);
                    if matches!(bits, 8 | 16 | 32)
                        && !pre_skipped.contains(&val_id) && !plan.covered.contains(&val_id)
                        && let Some(src) = truncation_source(func, val_id, bits)
                        && !kfrc_cfg_ir::PassEnv::get().is_disabled("store_low")
                    {
                        plan.covered.insert(val_id);
                        plan.matches.insert(v, DagMatch::StoreLow { src, bytes: bits / 8 });
                    }
                    if !brec.is_dead() && !brec.is_pinned()
                        && brec.op == Opcode::BinOp
                        && brec.uses == 1
                        && !pre_skipped.contains(&val_id)
                        && !plan.covered.contains(&val_id)
                        && let Some((alu_op, comm)) = binop_to_rmw_alu(decode_binop(brec.aux))
                    {
                        let req_bytes = (bits / 8) as u8;
                        let blhs = ValueId(brec.a);
                        let brhs = ValueId(brec.b);
                        let check_load = |cand: ValueId| -> Option<usize> {
                            let lpos = *effects.inst_pos.get(&cand)?;
                            if lpos >= bpos || pre_skipped.contains(&cand) || plan.covered.contains(&cand) {
                                return None;
                            }
                            let lrec = func.inst(cand);
                            if lrec.is_dead()
                                || lrec.op != Opcode::Load
                                || lrec.uses != 1
                                || ValueId(lrec.a) != store_ptr
                                || (lrec.aux as i32) != store_off
                            {
                                return None;
                            }
                            let (lbits, _) = func.scalar_int_info(func.ty(cand))?;
                            if lbits != bits {
                                return None;
                            }
                            if effects.mem_safe_between(func, lpos, pi, lrec) {
                                Some(lpos)
                            } else {
                                None
                            }
                        };
                        let found = if check_load(blhs).is_some() {
                            Some((blhs, brhs))
                        } else if comm && check_load(brhs).is_some() {
                            Some((brhs, blhs))
                        } else {
                            None
                        };
                        if let Some((load_v, other_v)) = found {
                            plan.covered.insert(val_id);
                            plan.covered.insert(load_v);
                            if let Some(imm) = const_i32_of(func, other_v) {
                                plan.matches.insert(
                                    v,
                                    DagMatch::RmwImm {
                                        op: alu_op,
                                        mem_ptr: store_ptr,
                                        mem_off: store_off,
                                        imm,
                                        bytes: req_bytes,
                                    },
                                );
                            } else {
                                plan.matches.insert(
                                    v,
                                    DagMatch::RmwReg {
                                        op: alu_op,
                                        mem_ptr: store_ptr,
                                        mem_off: store_off,
                                        src_val: other_v,
                                        bytes: req_bytes,
                                    },
                                );
                            }
                            // Note: `store_ptr` was used by BOTH `load_v` and `Store`, so its
                            // `uses >= 2` (or if it was used ONLY by those 2, `cover_absorbed_chain`
                            // conservatively leaves it unless uses == 1).
                            let res = resolve_mem_addr(func, slot_offsets, store_ptr, store_off);
                            cover_absorbed_chain(func, effects, &res.absorbed, &mut plan.covered);
                            matched_rmw = true;
                        }
                    }
                    // Prefer RMW and memory-source operations. Otherwise do the
                    // arithmetic modulo the store width. The selected ALU ops
                    // cannot move an input high bit into the low result.
                    if !matched_rmw && matches!(bits, 8 | 16)
                        && brec.op == Opcode::BinOp && brec.uses == 1
                        && !brec.is_dead() && !brec.is_pinned()
                        && !pre_skipped.contains(&val_id) && !plan.covered.contains(&val_id)
                        && matches!(func.types.shape(func.ty(val_id)), TypeShape::Int { .. })
                        && matches!(super::binop_to_alu(decode_binop(brec.aux), brec.is_signed()),
                            Some(AluOp::Add | AluOp::Sub | AluOp::Imul | AluOp::And | AluOp::Or | AluOp::Xor))
                        && [brec.a,brec.b].iter().all(|&x| func.inst(ValueId(x)).op != Opcode::Load)
                        && !kfrc_cfg_ir::PassEnv::get().is_disabled("store_low")
                    {
                        let [lhs, rhs] = [brec.a, brec.b].map(|raw| {
                            let arg = ValueId(raw);
                            if let Some(src) = truncation_source(func, arg, bits)
                                && effects.inst_pos.contains_key(&arg)
                                && !pre_skipped.contains(&arg) && plan.covered.insert(arg)
                            { src } else { arg }
                        });
                        plan.matches.insert(val_id, DagMatch::LowBinOp { lhs, rhs });
                    }
                }
                if !matched_rmw {
                    let res = resolve_mem_addr(func, slot_offsets, store_ptr, store_off);
                    cover_absorbed_chain(func, effects, &res.absorbed, &mut plan.covered);
                }
            }

            // 2. Narrow Extending Load: `Cast(IntToInt)(Load8/16/32(addr))`
            Opcode::Cast if decode_cast(rec.aux) == CastKind::IntToInt => {
                let src_id = ValueId(rec.a);
                if let Some((src_bits, src_signed)) = func.scalar_int_info(func.ty(src_id))
                    && let Some((dst_bits, dst_signed)) = func.scalar_int_info(func.ty(v))
                    && matches!(src_bits, 8 | 16 | 32)
                    && dst_bits > src_bits
                    && dst_bits <= 64
                    // Soundness: signed widening to unsigned <64-bit (e.g. `i8 as u32`) needs a
                    // 32-bit zero-mask, whereas `LoadSx` sign-extends to 64 bits.
                    && (!src_signed || dst_bits == 64 || dst_signed)
                    && let Some(&lpos) = effects.inst_pos.get(&src_id)
                    && lpos < pi
                    && !pre_skipped.contains(&src_id)
                    && !plan.covered.contains(&src_id)
                {
                    let lrec = func.inst(src_id);
                    if !lrec.is_dead()
                        && lrec.op == Opcode::Load
                        && lrec.uses == 1
                        && effects.mem_safe_between(func, lpos, pi, lrec)
                    {
                        let mem_ptr = ValueId(lrec.a);
                        let mem_off = lrec.aux as i32;
                        plan.covered.insert(src_id);
                        plan.matches.insert(
                            v,
                            DagMatch::LoadExt {
                                mem_ptr,
                                mem_off,
                                src_bytes: (src_bits / 8) as u8,
                                signed: src_signed,
                            },
                        );
                        let res = resolve_mem_addr(func, slot_offsets, mem_ptr, mem_off);
                        cover_absorbed_chain(func, effects, &res.absorbed, &mut plan.covered);
                    }
                }
            }

            // 3. Memory-Source ALU (`BinOp(lhs, Load(addr))` -> `AluRM`) & 3-Op Compound LEA
            Opcode::BinOp => {
                let bop = decode_binop(rec.aux);
                let mut matched = false;
                if let Some((bits, _)) = func.scalar_int_info(func.ty(v))
                    && matches!(bits, 8 | 16 | 32 | 64)
                    && let Some((alu_op, comm)) = binop_to_rmw_alu(bop)
                {
                    let lhs_id = ValueId(rec.a);
                    let rhs_id = ValueId(rec.b);
                    let check_mem_src = |load_cand: ValueId, other_val: ValueId| -> bool {
                        if const_i32_of(func, other_val).is_some() {
                            // `Load + AluRI` is already compact when the other operand is imm32.
                            return false;
                        }
                        let Some(&lpos) = effects.inst_pos.get(&load_cand) else {
                            return false;
                        };
                        if lpos >= pi
                            || pre_skipped.contains(&load_cand)
                            || plan.covered.contains(&load_cand)
                        {
                            return false;
                        }
                        let lrec = func.inst(load_cand);
                        if lrec.is_dead() || lrec.op != Opcode::Load || lrec.uses != 1 {
                            return false;
                        }
                        let Some((lbits, _)) = func.scalar_int_info(func.ty(load_cand)) else {
                            return false;
                        };
                        if lbits != bits {
                            return false;
                        }
                        effects.mem_safe_between(func, lpos, pi, lrec)
                    };
                    let alu_mem = if check_mem_src(rhs_id, lhs_id) {
                        Some((lhs_id, rhs_id))
                    } else if comm && check_mem_src(lhs_id, rhs_id) {
                        Some((rhs_id, lhs_id))
                    } else {
                        None
                    };
                    if let Some((other_v, load_v)) = alu_mem {
                        let lrec = func.inst(load_v);
                        let mem_ptr = ValueId(lrec.a);
                        let mem_off = lrec.aux as i32;
                        plan.covered.insert(load_v);
                        plan.matches.insert(
                            v,
                            DagMatch::AluMem {
                                op: alu_op,
                                lhs_val: other_v,
                                mem_ptr,
                                mem_off,
                                bytes: bits / 8,
                            },
                        );
                        let res = resolve_mem_addr(func, slot_offsets, mem_ptr, mem_off);
                        cover_absorbed_chain(func, effects, &res.absorbed, &mut plan.covered);
                        matched = true;
                    }
                }

                // 3-Op Compound LEA for 64-bit `Add`:
                //   - `Add(Add(a, b), imm32)` / `Add(Add(a, imm32), b)` -> `lea [a + b*1 + imm32]`
                //   - `Add(a, Shl(b, 1..=3))` / `Add(a, Mul(b, 2|4|8))` -> `lea [a + b*scale]`
                //   - `Add(Add(a, Shl(b, 1..=3)), imm32)` -> `lea [a + b*scale + imm32]`
                if !matched
                    && matches!(bop, BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset)
                    && func
                        .types
                        .size_align(func.ty(v))
                        .is_some_and(|sa| sa.size == 8)
                    && func.scalar_int_info(func.ty(v)).is_some_and(|(bits, _)| bits == 64)
                {
                    let a_id = ValueId(rec.a);
                    let b_id = ValueId(rec.b);
                    if let Some(lea) = try_match_lea_3op(func, effects, pre_skipped, &mut plan.covered, pi, a_id, b_id) {
                        plan.matches.insert(v, lea);
                    }
                }
            }

            // 4. Plain `Load`: absorb single-use complex SIB address chain!
            Opcode::Load => {
                let res = resolve_mem_addr(func, slot_offsets, ValueId(rec.a), rec.aux as i32);
                cover_absorbed_chain(func, effects, &res.absorbed, &mut plan.covered);
            }

            _ => {}
        }
    }

    plan
}

fn try_match_lea_3op(
    func: &Function,
    effects: &BlockEffectMap,
    pre_skipped: &HashSet<ValueId>,
    covered: &mut HashSet<ValueId>,
    outer_pos: usize,
    a_id: ValueId,
    b_id: ValueId,
) -> Option<DagMatch> {
    let can_absorb = |cand: ValueId, covered: &HashSet<ValueId>| -> bool {
        effects
            .inst_pos
            .get(&cand)
            .is_some_and(|&pos| pos < outer_pos)
            && !func.inst(cand).is_pinned()
            && func.inst(cand).uses == 1
            && !pre_skipped.contains(&cand)
            && !covered.contains(&cand)
    };

    // Case A: `Add(inner_add, imm32)` or `Add(imm32, inner_add)`
    let (inner_v, imm_v) = if let Some(k) = const_i32_of(func, b_id) {
        (Some(a_id), Some(k))
    } else if let Some(k) = const_i32_of(func, a_id) {
        (Some(b_id), Some(k))
    } else {
        (None, None)
    };
    if let (Some(iv), Some(disp)) = (inner_v, imm_v)
        && disp != 0
        && can_absorb(iv, covered)
    {
        let irec = func.inst(iv);
        if !irec.is_dead()
            && irec.op == Opcode::BinOp
            && matches!(
                decode_binop(irec.aux),
                BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset
            )
            && func.scalar_int_info(func.ty(iv)).is_some_and(|(bits, _)| bits == 64)
        {
            let ia = ValueId(irec.a);
            let ib = ValueId(irec.b);
            // `Add(Add(base, scaled(idx)), disp)` -> `lea [base + idx*scale + disp]`
            if can_absorb(ib, covered)
                && let Some((idx_v, scale)) = match_scaled_index(func, ib)
                && const_i32_of(func, ia).is_none()
            {
                covered.insert(iv);
                covered.insert(ib);
                return Some(DagMatch::Lea3Op {
                    base_val: ia,
                    idx_val: idx_v,
                    scale,
                    disp,
                });
            }
            if can_absorb(ia, covered)
                && let Some((idx_v, scale)) = match_scaled_index(func, ia)
                && const_i32_of(func, ib).is_none()
            {
                covered.insert(iv);
                covered.insert(ia);
                return Some(DagMatch::Lea3Op {
                    base_val: ib,
                    idx_val: idx_v,
                    scale,
                    disp,
                });
            }
            // `Add(Add(a, b), disp)` -> `lea [a + b*1 + disp]`
            if const_i32_of(func, ia).is_none() && const_i32_of(func, ib).is_none() {
                covered.insert(iv);
                return Some(DagMatch::Lea3Op {
                    base_val: ia,
                    idx_val: ib,
                    scale: 1,
                    disp,
                });
            }
        }
    }

    // Case B: `Add(base, scaled(idx))` or `Add(scaled(idx), base)` -> `lea [base + idx*scale]`
    if can_absorb(b_id, covered)
        && let Some((idx_v, scale)) = match_scaled_index(func, b_id)
        && const_i32_of(func, a_id).is_none()
    {
        covered.insert(b_id);
        return Some(DagMatch::Lea3Op {
            base_val: a_id,
            idx_val: idx_v,
            scale,
            disp: 0,
        });
    }
    if can_absorb(a_id, covered)
        && let Some((idx_v, scale)) = match_scaled_index(func, a_id)
        && const_i32_of(func, b_id).is_none()
    {
        covered.insert(a_id);
        return Some(DagMatch::Lea3Op {
            base_val: b_id,
            idx_val: idx_v,
            scale,
            disp: 0,
        });
    }

    // Case C: `Add(Add(a, disp), b)` or `Add(b, Add(a, disp))` -> `lea [a + b*1 + disp]`
    for (cand, other) in [(a_id, b_id), (b_id, a_id)] {
        if can_absorb(cand, covered) && const_i32_of(func, other).is_none() {
            let crec = func.inst(cand);
            if !crec.is_dead()
                && crec.op == Opcode::BinOp
                && func.scalar_int_info(func.ty(cand)).is_some_and(|(bits, _)| bits == 64)
            {
                let cbop = decode_binop(crec.aux);
                let base_and_disp = match cbop {
                    BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset => {
                        if let Some(k) = const_i32_of(func, ValueId(crec.b)) {
                            Some((ValueId(crec.a), k))
                        } else if let Some(k) = const_i32_of(func, ValueId(crec.a)) {
                            Some((ValueId(crec.b), k))
                        } else {
                            None
                        }
                    }
                    BinaryOp::Sub | BinaryOp::SubUnchecked => {
                        const_i32_of(func, ValueId(crec.b))
                            .and_then(|k| k.checked_neg().map(|nk| (ValueId(crec.a), nk)))
                    }
                    _ => None,
                };
                if let Some((base_v, disp)) = base_and_disp
                    && disp != 0
                    && const_i32_of(func, base_v).is_none()
                {
                    covered.insert(cand);
                    return Some(DagMatch::Lea3Op {
                        base_val: base_v,
                        idx_val: other,
                        scale: 1,
                        disp,
                    });
                }
            }
        }
    }

    None
}

impl<'a> IselCtx<'a> {
    /// Emit machine instruction(s) for a matched `DagMatch` root.
    pub(super) fn lower_dag_match(&mut self, v: ValueId, m: DagMatch, out: &mut Vec<MInst>) {
        match m {
            DagMatch::LowBinOp { lhs, rhs } => {
                self.lower_inst(v, None, None, Some((lhs,rhs)), out);
            }
            DagMatch::StoreLow { src, bytes } => {
                let store = self.func.inst(v);
                let mem = self.select_mem_op(ValueId(store.a), store.aux as i32);
                let src = Reg::Virt(self.ensure_gpr_vreg(src, out));
                out.push(MInst::Store { mem, src, bytes });
            }
            DagMatch::RmwImm {
                op,
                mem_ptr,
                mem_off,
                imm,
                bytes,
            } => {
                let mem = self.select_mem_op(mem_ptr, mem_off);
                out.push(MInst::AluMI {
                    op,
                    mem,
                    imm,
                    bytes,
                });
            }
            DagMatch::RmwReg {
                op,
                mem_ptr,
                mem_off,
                src_val,
                bytes,
            } => {
                let mem = self.select_mem_op(mem_ptr, mem_off);
                let src = self.ensure_gpr_vreg(src_val, out);
                out.push(MInst::AluMR {
                    op,
                    mem,
                    src: Reg::Virt(src),
                    bytes,
                });
            }
            DagMatch::XmmLoad { load, kind } => {
                let lr = self.func.inst(load);
                let mem = self.select_mem_op(ValueId(lr.a), lr.aux as i32);
                let xmm = crate::mir::XmmOperand::Virt(self.vreg_of(v));
                out.push(MInst::LoadXmmInt { xmm, mem, kind });
            }
            DagMatch::LoadExt {
                mem_ptr,
                mem_off,
                src_bytes,
                signed,
            } => {
                let mem = self.select_mem_op(mem_ptr, mem_off);
                let dst = self.vreg_of(v);
                if signed {
                    out.push(MInst::LoadSx {
                        dst: Reg::Virt(dst),
                        mem,
                        src_bytes,
                    });
                } else {
                    out.push(MInst::Load {
                        dst: Reg::Virt(dst),
                        mem,
                        bytes: src_bytes,
                    });
                }
            }
            DagMatch::AluMem {
                op,
                lhs_val,
                mem_ptr,
                mem_off,
                bytes,
            } => {
                let mem = self.select_mem_op(mem_ptr, mem_off);
                let lhs = self.ensure_gpr_vreg(lhs_val, out);
                let dst = self.vreg_of(v);
                out.push(MInst::AluRM {
                    op,
                    dst: Reg::Virt(dst),
                    lhs: Reg::Virt(lhs),
                    mem,
                    bytes,
                });
                if bytes < 4 { self.emit_canonicalize_narrow_in_place(dst, self.func.ty(v), out); }
            }
            DagMatch::Lea3Op {
                base_val,
                idx_val,
                scale,
                disp,
            } => {
                let base = self.ensure_gpr_vreg(base_val, out);
                let idx = self.ensure_gpr_vreg(idx_val, out);
                let dst = self.vreg_of(v);
                out.push(MInst::Lea {
                    dst: Reg::Virt(dst),
                    mem: MemOp {
                        base: Reg::Virt(base),
                        index: Some((Reg::Virt(idx), scale)),
                        disp,
                    },
                });
            }
        }
    }

    /// Convert a [`ResolvedMemAddr`] into an x86-64 [`MemOp`].
    #[inline]
    pub(super) fn materialize_mem_addr(&mut self, resolved: ResolvedMemAddr) -> MemOp {
        let (base, disp) = match resolved.base {
            ResolvedMemBase::RbpSlot(slot_disp) => (Reg::Phys(PReg::Rbp), slot_disp),
            ResolvedMemBase::VReg(v) => (Reg::Virt(self.vreg_of(v)), resolved.disp),
        };
        let index = resolved.index.map(|(iv, sc)| (Reg::Virt(self.vreg_of(iv)), sc));
        MemOp { base, index, disp }
    }
}
