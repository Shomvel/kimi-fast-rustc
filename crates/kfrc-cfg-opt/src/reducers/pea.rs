//! Backend v3 Milestone 4: Two-Phase Partial Escape Analysis (PEA) & Allocation Sinking
//! (`mir-heap-pea.md` §3, Soundness Guards S1 & S2).
//!
//! Operates on S-IR right after Phase 1 round-0 inlining (when `Box::new` / `alloc` wrappers
//! expose `Opcode::HeapAlloc` + `Store`/`Load` + `HeapFree`) and BEFORE follow-up forward/SROA
//! rounds so eliminated or stack-promoted allocations immediately collapse into pure SSA registers.
//!
//! Supported transformations (all strictly gated by S1 `elidable_std_alloc` & S2 loop-depth/rewalk):
//! 1. **Full Scalar Replacement**: non-escaping constant-offset `HeapAlloc` (`<= 256B`) -> 0 `malloc`,
//!    0 `free`, 0 stack slot bytes; all `Load`s replaced directly with SSA field values.
//! 2. **Stack Promotion with `nocapture_mask`**: non-escaping `HeapAlloc` with dynamic indexing or
//!    passed to `nocapture` callees -> local `StackSlot` (with explicit zero-init if `decl.zeroed`)
//!    and matching `HeapFree`s eliminated.
//! 3. **Cold-Branch Allocation Sinking (Partial Escape)**: `HeapAlloc` that stays virtual on hot
//!    paths and escapes only on strictly dominated cold/exit branches (`sink_bb.loop_depth <=
//!    alloc_bb.loop_depth`) -> delete allocation & stores on hot path, materialize `HeapAlloc` +
//!    field writebacks at the start of the escaping branch.

use kfrc_body::fx_hash::{HashMap, HashSet};
use kfrc_body::{
    BinaryOp, CastKind, IntegerWidth, Mutability, TyId, TypeOracle,
};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, DomTree, Function, HeapAllocDecl, InstRec, JumpTarget, Opcode,
    StackSlotDecl, Terminator, ValueFact, ValueId,
};

use crate::forward::CalleeProvider;

/// Maximum single object size (bytes) eligible for PEA scalarization / stack promotion (S1).
const MAX_PEA_OBJECT_BYTES: u32 = 256;
/// Maximum alignment (bytes) eligible for stack promotion (S1).
const MAX_PEA_ALIGN_BYTES: u32 = 64;
/// Per-function total promoted stack budget so PEA never risks stack overflow (S1).
const MAX_FUNC_PROMOTED_STACK_BYTES: u32 = 1024;
/// Bounded loop re-walk cap for loop headers (S2: `<= 2` rounds).
const MAX_LOOP_REWALK_ROUNDS: usize = 2;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeaStats {
    pub scalarized: u32,
    pub stack_promoted: u32,
    pub sunk_allocs: u32,
    pub frees_eliminated: u32,
    pub loads_forwarded: u32,
    pub loop_rewalk_aborts: u32,
    pub owned_param_loads_forwarded: u32,
    pub owned_param_dead_stores: u32,
}

impl std::ops::AddAssign for PeaStats {
    fn add_assign(&mut self, rhs: Self) {
        self.scalarized += rhs.scalarized;
        self.stack_promoted += rhs.stack_promoted;
        self.sunk_allocs += rhs.sunk_allocs;
        self.frees_eliminated += rhs.frees_eliminated;
        self.loads_forwarded += rhs.loads_forwarded;
        self.loop_rewalk_aborts += rhs.loop_rewalk_aborts;
        self.owned_param_loads_forwarded += rhs.owned_param_loads_forwarded;
        self.owned_param_dead_stores += rhs.owned_param_dead_stores;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FieldEntry {
    off: u32,
    len: u32,
    val: ValueId,
    ty: TyId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ObjState {
    /// Virtual object: live scalar field values by `(byte_off, byte_len)`.
    /// A join that dropped writes cannot supply implicit zeros or a
    /// complete object snapshot. Overlapping writes require program order.
    Virtual {
        fields: Vec<FieldEntry>,
        dirty_lost: bool,
        ordered: bool,
    },
    /// Escaped or un-analyzable merge state.
    Escaped,
}

#[derive(Clone, Copy)]
enum Forwarded {
    Value(ValueId),
    Cast(ValueId),
    Constant(u64),
}

impl FieldEntry {
    fn overlaps(&self, off: u32, len: u32) -> bool {
        self.off < off + len && off < self.off + self.len
    }
}

impl ObjState {
    fn write_field(&mut self, off: u32, len: u32, val: ValueId, ty: TyId) {
        if let Self::Virtual { fields, ordered, .. } = self {
            // An older store may still supply bytes on either side of the write.
            fields.retain(|field| {
                if off <= field.off && field.off + field.len <= off + len {
                    return false;
                }
                *ordered |= field.overlaps(off, len);
                true
            });
            fields.push(FieldEntry { off, len, val, ty });
        }
    }

    fn load(&self, f: &Function, ty: TyId, off: u32, n: u32, zeroed: bool) -> Option<Forwarded> {
        let Self::Virtual { fields, dirty_lost, ordered } = self else { return None };
        let last = |pos, len| fields.iter().rev().find(|field| field.overlaps(pos, len));
        let Some(field) = last(off, n) else {
            return (zeroed && !dirty_lost).then_some(Forwarded::Constant(0));
        };
        if field.off == off && field.len == n {
            if f.same_bank_and_scalar_width(ty, field.ty) {
                return Some(Forwarded::Value(field.val));
            }
            if f.needs_integer_extension_cast(ty, field.ty) {
                return Some(Forwarded::Cast(field.val));
            }
        }
        // A partial overwrite can leave the result spread across multiple
        // literals. Reassemble only initialized integer bytes, little-endian.
        if !ordered || *dirty_lost {
            return None;
        }
        let kfrc_body::TypeShape::Int { signed, .. } = f.types.shape(ty) else { return None };
        let mut bytes = [0; 8];
        for i in 0..n {
            if let Some(src) = last(off + i, 1) {
                if !matches!(f.types.shape(src.ty), kfrc_body::TypeShape::Int { .. }) {
                    return None;
                }
                bytes[i as usize] = f.scalar_literal(src.val)?.to_le_bytes()[(off + i - src.off) as usize];
            } else if !zeroed {
                return None;
            }
        }
        let bits = kfrc_cfg_ir::eval::mask_or_sext(u64::from_le_bytes(bytes), (n * 8) as u8, *signed);
        Some(Forwarded::Constant(bits))
    }
}

#[derive(Clone, Copy, Debug)]
struct DerivedPtr {
    /// Constant byte offset from `alloc_v`, or `None` for dynamic `IndexAddr`.
    offset: Option<u32>,
    /// Derived pointer type in `func.types`.
    ty: TyId,
    /// Defining block of this derived value.
    def_bb: BlockId,
}

#[derive(Clone, Copy, Debug)]
struct AllocCandidate {
    alloc_bb: BlockId,
    alloc_v: ValueId,
    decl: HeapAllocDecl,
    size: u32,
    align: u32,
}

#[inline]
fn const_u64(func: &Function, v: ValueId) -> Option<u64> {
    if let ValueFact::Const(c) = func.fact(v) {
        return Some(c);
    }
    func.scalar_literal(v).map(|n| n as u64)
}

impl DerivedPtr {
    // The addressing mode can split the displacement between a pointer
    // projection and the memory instruction. Compare absolute byte ranges.
    fn access(self, f: &Function, r: InstRec, ty: TyId) -> Option<(u32, u32)> {
        let off = self.offset?.checked_add(r.aux)?;
        let n = u32::try_from(f.types.size_of(ty)?).ok()?;
        off.checked_add(n)?;
        matches!(n, 1 | 2 | 4 | 8).then_some((off, n))
    }
}

// An owned argument can wrap its pointer in a larger type. A fresh
// allocation has a known bound and only admits transparent word wrappers.
fn collect_derived_ptrs(
    f: &Function, block: BlockId, root: ValueId, size: Option<u32>,
) -> HashMap<ValueId, DerivedPtr> {
    let mut map = HashMap::default();
    map.insert(root, DerivedPtr { offset: Some(0), ty: f.ty(root), def_bb: block });
    let word = |v| f.types.size_of(f.ty(v)) == Some(8);
    // A single pass over block IDs is insufficient after inlining.
    loop {
        let before = map.len();
        for (i, b) in f.blocks.iter().enumerate() {
            for (v, r) in f.live_insts(&b.insts) {
                if map.contains_key(&v) {
                    continue;
                }
                let base = ValueId(r.a);
                let arg = match r.op {
                    Opcode::Copy => base,
                    Opcode::Cast if r.cast_kind() == Some(CastKind::PtrToPtr) => base,
                    Opcode::Cast if r.cast_kind() == Some(CastKind::Transmute)
                        && word(v) && (size.is_none() || word(base)) => base,
                    Opcode::MakeAggregate if size.is_some() && word(v) => {
                        // A pointer field plus zero-sized fields, in any order.
                        let mut fields = f.extra_slice(r.a, r.b).iter().copied().map(ValueId)
                            .filter(|&arg| f.types.size_of(f.ty(arg)) != Some(0));
                        let Some(arg) = fields.next() else { continue };
                        if fields.next().is_some() || f.types.size_of(f.ty(arg)).unwrap_or(8) != 8 {
                            continue;
                        }
                        arg
                    }
                    Opcode::Field if word(v) => {
                        let transparent = if size.is_some() {
                            word(base)
                        } else {
                            f.types.aggregate(f.ty(base)).and_then(|a| a.fields.get(r.aux as usize))
                                .is_some_and(|field| field.offset == 0)
                        };
                        if !transparent { continue; }
                        base
                    }
                    Opcode::FieldAddr | Opcode::IndexAddr => base,
                    _ => continue,
                };
                let Some(ptr) = map.get(&arg) else { continue };
                let mut offset = ptr.offset;
                if matches!(r.op, Opcode::FieldAddr | Opcode::IndexAddr) {
                    let delta = if r.op == Opcode::FieldAddr {
                        Some(r.aux)
                    } else {
                        const_u64(f, ValueId(r.b)).and_then(|n| n.checked_mul(u64::from(r.aux)))
                            .and_then(|n| u32::try_from(n).ok())
                    };
                    offset = offset.zip(delta).and_then(|(o, d)| o.checked_add(d))
                        .filter(|&o| size.is_none_or(|limit| o <= limit));
                }
                map.insert(v, DerivedPtr { offset, ty: f.ty(v), def_bb: BlockId(i as u32) });
            }
        }
        if map.len() == before {
            return map;
        }
    }
}

fn merge_states<'a>(mut states: impl Iterator<Item = &'a ObjState>) -> ObjState {
    let Some(first) = states.next() else {
        return ObjState::Virtual { fields: Vec::new(), dirty_lost: false, ordered: false };
    };
    let ObjState::Virtual { mut fields, mut dirty_lost, mut ordered } = first.clone() else {
        return ObjState::Escaped;
    };
    // Keep the first predecessor's order. A missing write on either
    // path blocks sinking, including when that path has extra fields.
    for state in states {
        let ObjState::Virtual { fields: next, dirty_lost: lost, ordered: order } = state else {
            return ObjState::Escaped;
        };
        ordered |= *order;
        if ordered && fields != *next {
            // Equal sets can yield different bytes when writes overlap.
            fields.clear();
            dirty_lost = true;
            continue;
        }
        let n = fields.len();
        fields.retain(|entry| next.contains(entry));
        dirty_lost |= *lost || fields.len() != n || fields.len() != next.len();
    }
    ObjState::Virtual { fields, dirty_lost, ordered }
}

fn classify_null_check(f: &Function, v: ValueId, derived: &HashMap<ValueId, DerivedPtr>) -> Option<bool> {
    let r = f.inst(v);
    let op @ (BinaryOp::Eq | BinaryOp::Ne) = r.binary_op()? else { return None };
    let (a, b) = (ValueId(r.a), ValueId(r.b));
    let other = match (derived.contains_key(&a), derived.contains_key(&b)) {
        (true, false) => b,
        (false, true) => a,
        _ => return None,
    };
    (const_u64(f, other) == Some(0)).then_some(op == BinaryOp::Ne)
}

fn field_ptr(alias: AliasDomain, addr: ValueId, off: u32) -> InstRec {
    if off == 0 {
        InstRec { alias, ..InstRec::cast(CastKind::PtrToPtr, addr) }
    } else {
        InstRec::field_addr(alias, addr, off)
    }
}

fn replace_constant(f: &mut Function, v: ValueId, n: u64) {
    let c = f.add_const(ConstData::Scalar(n.into()));
    *f.inst_mut(v) = InstRec::new(Opcode::Const, AliasDomain::NONE, c.0, 0, 0);
    f.set_fact(v, ValueFact::Const(n));
}

fn replace_load(f: &mut Function, v: ValueId, stored: Forwarded) {
    match stored {
        Forwarded::Value(src) => {
            *f.inst_mut(v) = InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, src.0, 0);
            f.set_fact(v, f.fact(src));
        }
        Forwarded::Cast(src) => {
            *f.inst_mut(v) = InstRec::cast(CastKind::IntToInt, src);
            f.set_fact(v, ValueFact::Unknown);
        }
        Forwarded::Constant(n) => replace_constant(f, v, n),
    }
}

fn call_captures<C: CalleeProvider + ?Sized>(
    f: &Function, r: InstRec, callees: &C, derived: &HashMap<ValueId, DerivedPtr>,
) -> bool {
    let symbol = &f.callees[r.aux as usize].symbol;
    let nocapture = callees.get_summary(symbol).map_or(0, |s| s.nocapture_mask);
    f.extra_slice(r.a, r.b).iter().enumerate().any(|(i, &raw)| {
        derived.contains_key(&ValueId(raw)) && (i >= 64 || nocapture & (1 << i) == 0)
    })
}

// This value may be reconstructed later only if every use lies strictly
// below its original definition. Include each outgoing argument and return.
fn used_below(f: &Function, dom: &DomTree, bb: BlockId, v: ValueId) -> bool {
    let mut used = false;
    for (i, b) in f.blocks.iter().enumerate() {
        let block = BlockId(i as u32);
        if f.live_insts(&b.insts).any(|(_, r)| f.any_operand(r, |op| op == v))
            || f.exit_values(&b.term).any(|op| op == v)
        {
            if block == bb || !dom.dominates(bb, block) { return false; }
            used = true;
        }
    }
    used
}

fn oom_target(f: &Function, check: ValueId, nonnull: bool) -> Option<BlockId> {
    let mut oom = None;
    for b in &f.blocks {
        if f.live_insts(&b.insts).any(|(_, r)| f.any_operand(r, |op| op == check)) {
            return None;
        }
        if let Some((cond, yes, no)) = b.term.as_branch() && cond == check {
            let target = if nonnull { no.block } else { yes.block };
            let exit = &f.blocks[target.index()];
            if !exit.params.is_empty() || !matches!(exit.term, Terminator::Unreachable | Terminator::Trap { .. }) {
                return None;
            }
            oom = Some(target);
        }
    }
    oom
}


/// Emit inline zero-initialization stores for a promoted stack slot when `decl.zeroed == true`.
fn emit_slot_zero_init(
    func: &mut Function,
    bb: BlockId,
    insert_after_pos: usize,
    slot_addr: ValueId,
    slot_alias: AliasDomain,
    size: u32,
) {
    use IntegerWidth::*;
    let words = [W64, W32, W16, W8].map(|w| func.types.intern_int(w, false));
    let mut added = Vec::new();
    let mut off = 0;
    while off < size {
        let shift = (size - off).ilog2().min(3);
        let ty = words[3 - shift as usize];
        let ptr = func.types.intern_thin_ptr(ty, Mutability::Mut);
        let addr = func.alloc_inst(field_ptr(slot_alias, slot_addr, off), ptr, ValueFact::NonNull);
        let zero = func.alloc_scalar(0, ty);
        let store = func.alloc_value(InstRec::store(slot_alias, addr, 0, zero), ty);
        added.extend([addr, zero, store]);
        off += 1 << shift;
    }
    let insts = &mut func.blocks[bb.index()].insts;
    let pos = (insert_after_pos + 1).min(insts.len());
    insts.splice(pos..pos, added);
}

/// Run Two-Phase Partial Escape Analysis (PEA) + Allocation Sinking on `func`.
pub fn run_partial_escape_analysis<C: CalleeProvider + ?Sized>(
    func: &mut Function,
    callees: &C,
) -> PeaStats {
    let mut stats = PeaStats::default();
    let mut any_changed = run_owned_move_param_opt(func, callees, &mut stats);

    // 1. Collect S1-eligible `HeapAlloc` candidates.
    let mut candidates = Vec::new();
    for (bi, blk) in func.blocks.iter().enumerate() {
        for (v, rec) in func.live_insts(&blk.insts) {
            if rec.op != Opcode::HeapAlloc {
                continue;
            }
            let decl = func.heap_alloc_decl(rec.aux);
            if !decl.elidable_std_alloc {
                continue;
            }
            let (Some(sz), Some(al)) = (
                const_u64(func, ValueId(rec.a)),
                const_u64(func, ValueId(rec.b)),
            ) else {
                continue;
            };
            if sz == 0
                || sz > u64::from(MAX_PEA_OBJECT_BYTES)
                || al == 0
                || al > u64::from(MAX_PEA_ALIGN_BYTES)
                || !al.is_power_of_two()
            {
                continue;
            }
            candidates.push(AllocCandidate {
                alloc_bb: BlockId(bi as u32),
                alloc_v: v,
                decl,
                size: sz as u32,
                align: al as u32,
            });
        }
    }
    let has_heap = !candidates.is_empty();
    if has_heap {
        func.recompute_uses();
    }

    let mut promoted_stack_bytes = 0u32;

    for cand in candidates {
        // Re-check candidate liveness (earlier transformation could have touched the block).
        if func.inst(cand.alloc_v).is_dead() || func.inst(cand.alloc_v).op != Opcode::HeapAlloc {
            continue;
        }
        let (dom, preds) = DomTree::build_with_predecessors(func);
        let n_blks = func.blocks.len();
        let alloc_depth = func.blocks[cand.alloc_bb.index()].loop_depth;

        let derived = collect_derived_ptrs(func, cand.alloc_bb, cand.alloc_v, Some(cand.size));
        // SSA definitions precede uses in RPO. This also gives a replay
        // order for nested aggregate wrappers on the paths that escape.
        let mut deferred_wrappers = HashMap::default();
        let mut deferred_order = Vec::new();
        for &bb in &dom.rpo {
            if !dom.dominates(cand.alloc_bb, bb) {
                continue;
            }
            for (v, r) in func.live_insts(&func.blocks[bb.index()].insts) {
                if r.uses != 0 && matches!(r.op, Opcode::MakeVariant | Opcode::MakeAggregate | Opcode::PackWords)
                    && !derived.contains_key(&v)
                    && func.any_operand(r, |op| derived.contains_key(&op) || deferred_wrappers.contains_key(&op))
                    && used_below(func, &dom, bb, v)
                {
                    deferred_wrappers.insert(v, bb);
                    deferred_order.push(v);
                }
            }
        }
        let is_loop_header: Vec<_> = preds.iter().enumerate().map(|(i, ps)| {
            ps.iter().any(|&p| dom.dominates(BlockId(i as u32), p))
        }).collect();
        let alias_of = |op: ValueId| derived.contains_key(&op);
        let carries_ptr = |op: ValueId| alias_of(op) || deferred_wrappers.contains_key(&op);

        // Phase A: Bounded-rewalk flow-sensitive PEA over RPO (`<= MAX_LOOP_REWALK_ROUNDS` rounds).
        let mut in_state: Vec<Option<ObjState>> = vec![None; n_blks];
        let mut out_state: Vec<Option<ObjState>> = vec![None; n_blks];
        let mut load_forwards: HashMap<ValueId, Forwarded> = HashMap::default();
        let mut null_checks: HashMap<ValueId, bool> = HashMap::default();
        let mut frees: Vec<(BlockId, ValueId)> = Vec::new();
        let mut stores_to_obj: Vec<(BlockId, ValueId)> = Vec::new();
        let mut dead_pure_users: Vec<ValueId> = Vec::new();
        let mut escape_blocks: HashSet<BlockId> = HashSet::default();
        let mut has_mem_access = false;
        let mut any_ptr_in_edge_args = false;
        let mut loop_escape_abort = false;

        for round in 0..=MAX_LOOP_REWALK_ROUNDS {
            load_forwards.clear();
            null_checks.clear();
            frees.clear();
            stores_to_obj.clear();
            dead_pure_users.clear();
            escape_blocks.clear();
            has_mem_access = false;
            any_ptr_in_edge_args = false;
            let mut backedge_changed = false;

            for &bb in &dom.rpo {
                let bi = bb.index();
                if !dom.dominates(cand.alloc_bb, bb) {
                    continue;
                }
                let mut state = merge_states(preds[bi].iter().filter_map(|&p| {
                    if bb == cand.alloc_bb || (round == 0 && is_loop_header[bi] && dom.dominates(bb, p)) {
                        None
                    } else {
                        out_state[p.index()].as_ref()
                    }
                }));
                in_state[bi] = Some(state.clone());

                let mut seen_alloc = bb != cand.alloc_bb;
                for (v, rec) in func.live_insts(&func.blocks[bi].insts) {
                    if !seen_alloc {
                        seen_alloc = v == cand.alloc_v;
                        continue;
                    }
                    if !rec.is_pinned() && rec.uses == 0 {
                        if func.any_operand(rec, alias_of) {
                            dead_pure_users.push(v);
                        }
                        continue;
                    }
                    // Derived pointer projection instructions and deferred pure escape wrappers
                    // do not escape on their own.
                    if carries_ptr(v) {
                        continue;
                    }

                    // Check OOM null check (`ptr == 0` / `ptr != 0`).
                    if let Some(res_bool) = classify_null_check(func, v, &derived) {
                        null_checks.insert(v, res_bool);
                        continue;
                    }

                    let args = || func.extra_slice(rec.a, rec.b);
                    let escapes = match rec.op {
                        Opcode::Load if alias_of(ValueId(rec.a)) => {
                            let dp = derived[&ValueId(rec.a)];
                            let ty = func.ty(v);
                            if let Some((off, n)) = dp.access(func, rec, ty)
                                && let Some(value) = state.load(func, ty, off, n, cand.decl.zeroed)
                            {
                                load_forwards.insert(v, value);
                            } else {
                                has_mem_access = true;
                            }
                            false
                        }
                        Opcode::Store if alias_of(ValueId(rec.a)) && !alias_of(ValueId(rec.b)) => {
                            stores_to_obj.push((bb, v));
                            let dp = derived[&ValueId(rec.a)];
                            let val = ValueId(rec.b);
                            let ty = func.ty(val);
                            if let Some((off, n)) = dp.access(func, rec, ty) && off + n <= cand.size {
                                state.write_field(off, n, val, ty);
                            } else {
                                has_mem_access = true;
                            }
                            false
                        }
                        Opcode::HeapFree => {
                            let ops = args();
                            if let Some((&p, rest)) = ops.split_first()
                                && derived.get(&ValueId(p)).is_some_and(|d| d.offset == Some(0))
                                && !rest.iter().any(|&raw| alias_of(ValueId(raw)))
                            {
                                frees.push((bb, v));
                                false
                            } else {
                                ops.iter().any(|&raw| alias_of(ValueId(raw)))
                            }
                        }
                        Opcode::CopyBytes => {
                            let ops = args();
                            let escapes = ops.get(2).is_some_and(|&raw| alias_of(ValueId(raw)));
                            if !escapes {
                                has_mem_access |= ops.iter().take(2).any(|&raw| alias_of(ValueId(raw)));
                            }
                            escapes
                        }
                        Opcode::Call => {
                            let escapes = call_captures(func, rec, callees, &derived);
                            has_mem_access |= !escapes && func.any_operand(rec, alias_of);
                            escapes
                        }
                        _ => func.any_operand(rec, carries_ptr),
                    };
                    if escapes {
                        state = ObjState::Escaped;
                        escape_blocks.insert(bb);
                    }
                }
                let term = &func.blocks[bi].term;
                if let Terminator::Return(Some(rv)) = *term && carries_ptr(rv) {
                    state = ObjState::Escaped;
                    escape_blocks.insert(bb);
                }
                for t in term.targets() {
                    if func.edge_arg_slice(t.args).iter().copied().any(carries_ptr) {
                        any_ptr_in_edge_args |= is_loop_header[t.block.index()] || dom.dominates(bb, t.block);
                        state = ObjState::Escaped;
                        escape_blocks.insert(bb);
                    }
                }
                // S2: Check back-edge convergence into any strictly dominated loop header.
                // Wave 3-A: When `t.block == cand.alloc_bb` (or dominates `alloc_bb`), the
                // allocation is created fresh on every iteration (same-loop-depth sinking),
                // so a cold escape inside the loop does NOT contaminate the next iteration!
                func.blocks[bi].term.for_each_target(|t| {
                    let tbi = t.block.index();
                    if is_loop_header[tbi]
                        && dom.dominates(t.block, bb)
                        && t.block != cand.alloc_bb
                        && dom.dominates(cand.alloc_bb, t.block)
                    {
                        if matches!(state, ObjState::Escaped) {
                            loop_escape_abort = true;
                        } else if in_state[tbi].as_ref() != Some(&state) {
                            backedge_changed = true;
                        }
                    }
                });

                out_state[bi] = Some(state);
            }

            if loop_escape_abort {
                stats.loop_rewalk_aborts += 1;
                break;
            }
            if !backedge_changed {
                break;
            }
            if round == MAX_LOOP_REWALK_ROUNDS {
                // Did not converge within 2 loop re-walks -> fall back to stack/preheader (S2).
                has_mem_access = true;
                stats.loop_rewalk_aborts += 1;
            }
        }

        // Case 1: Full Scalar Replacement (zero escapes, zero memory-address uses, all loads forwarded).
        if escape_blocks.is_empty() && !any_ptr_in_edge_args && !has_mem_access {
            for (&load, &value) in &load_forwards {
                replace_load(func, load, value);
                stats.loads_forwarded += 1;
            }
            for (&check, &result) in &null_checks {
                replace_constant(func, check, result.into());
            }
            for &(_, st_v) in &stores_to_obj {
                func.mark_dead(st_v);
            }
            for &(_, fr_v) in &frees {
                func.mark_dead(fr_v);
                stats.frees_eliminated += 1;
            }
            for &dv in &dead_pure_users {
                func.mark_dead(dv);
            }
            for &dv in derived.keys() {
                func.mark_dead(dv);
            }
            stats.scalarized += 1;
            any_changed = true;
            continue;
        }

        // Case 2: Full Stack Promotion (zero true heap escapes, e.g., `nocapture` call or dynamic index).
        if escape_blocks.is_empty()
            && !any_ptr_in_edge_args
            && promoted_stack_bytes.saturating_add(cand.size) <= MAX_FUNC_PROMOTED_STACK_BYTES
        {
            let ty = func.ty(cand.alloc_v);
            let slot_idx = func.slots.len() as u32;
            let alias = AliasDomain::local(slot_idx);
            let slot = func.add_slot(StackSlotDecl::new(ty, cand.size, cand.align, alias));
            *func.inst_mut(cand.alloc_v) = InstRec::new(Opcode::SlotAddr, alias, slot.0, 0, 0);
            func.set_fact(cand.alloc_v, ValueFact::NonNull);

            if cand.decl.zeroed {
                if let Some(pos) = func.blocks[cand.alloc_bb.index()]
                    .insts
                    .iter()
                    .position(|&x| x == cand.alloc_v)
                {
                    emit_slot_zero_init(func, cand.alloc_bb, pos, cand.alloc_v, alias, cand.size);
                }
            }

            // Update alias domains on derived pointers & their loads/stores.
            for &dv in derived.keys() {
                if dv != cand.alloc_v && !func.inst(dv).is_dead() {
                    func.inst_mut(dv).alias = alias;
                }
            }
            for bi in 0..func.blocks.len() {
                let ilen = func.blocks[bi].insts.len();
                for ii in 0..ilen {
                    let v = func.blocks[bi].insts[ii];
                    let rec = func.inst(v);
                    if !rec.is_dead()
                        && matches!(rec.op, Opcode::Load | Opcode::Store)
                        && derived.contains_key(&ValueId(rec.a))
                    {
                        func.inst_mut(v).alias = alias;
                    }
                }
            }
            for (&check, &result) in &null_checks {
                replace_constant(func, check, result.into());
            }
            for &(_, fr_v) in &frees {
                func.mark_dead(fr_v);
                stats.frees_eliminated += 1;
            }

            promoted_stack_bytes += cand.size;
            stats.stack_promoted += 1;
            any_changed = true;
            continue;
        }

        // Case 3: Cold-Branch Allocation Sinking (Partial Escape, S1 + S2).
        // Eligible when:
        // - No loop-body escape abort (`!loop_escape_abort`),
        // - No pointer passed via block-edge arguments (`!any_ptr_in_edge_args`),
        // - Every escape block `eb` is strictly dominated by `alloc_bb`, is NOT `alloc_bb` itself,
        //   has `eb.loop_depth <= alloc_depth` (S2: NEVER sink into a deeper loop!), and has a
        //   `Virtual` incoming state whose field SSA values all dominate `eb`,
        // - No escape block dominates another escape block (no double materialization),
        // - There is at least one non-escaping path (a hot `HeapFree` or return outside escape subtrees),
        // - No non-scalarized memory access (`!has_mem_access`) and no load in an escape block relies
        //   on un-materialized state.
        if loop_escape_abort
            || any_ptr_in_edge_args
            || has_mem_access
            || escape_blocks.is_empty()
        {
            continue;
        }
        // If the allocation has OOM null-checks (as emitted by `Box::new`), verify every null-check
        // is strictly an OOM guard leading to a cold diverging OOM block (`oom_bb`) that never
        // returns; when we sink `HeapAlloc` to `eb`, we fold the pre-branch OOM check on the hot
        // path AND re-emit `if new_alloc == 0 { goto oom_bb }` inside `eb` before field writebacks!
        let mut oom_guard_target = None;
        if !null_checks.iter().all(|(&v, &nonnull)| {
            let Some(target) = oom_target(func, v, nonnull) else { return false };
            *oom_guard_target.get_or_insert(target) == target
        }) {
            continue;
        }
        let mut sink_bbs: Vec<BlockId> = escape_blocks.iter().copied().collect();
        sink_bbs.sort_by_key(|b| b.0);

        let all_sinks_valid = sink_bbs.iter().all(|&eb| {
            eb != cand.alloc_bb
                && dom.dominates(cand.alloc_bb, eb)
                && func.blocks[eb.index()].loop_depth <= alloc_depth
                && matches!(
                    in_state[eb.index()],
                    Some(ObjState::Virtual {
                        dirty_lost: false,
                        ..
                    })
                )
                && !sink_bbs
                    .iter()
                    .any(|&other| other != eb && dom.dominates(other, eb))
        });
        if !all_sinks_valid {
            continue;
        }

        let in_any_sink_subtree = |bb: BlockId| sink_bbs.iter().any(|&eb| dom.dominates(eb, bb));

        // Require at least one block reachable from `alloc_bb` that is NOT in any sink subtree
        // (either a hot return or a hot `HeapFree`) so sinking actually saves allocations on a path!
        let has_hot_non_escape_path = frees.iter().any(|&(fbb, _)| !in_any_sink_subtree(fbb))
            || dom.rpo.iter().any(|&bb| {
                dom.dominates(cand.alloc_bb, bb)
                    && !in_any_sink_subtree(bb)
                    && matches!(func.blocks[bb.index()].term, Terminator::Return(_))
            });
        if !has_hot_non_escape_path {
            continue;
        }

        // Verify all field values needed at each sink block are defined in blocks dominating `eb`,
        // and no load inside a sink subtree was missed.
        // A dynamic address cannot be reconstructed from a displacement.
        // Defer its original projection chain alongside the aggregate wrappers,
        // in definition order, so only the paths that escape pay for it.
        let mut replay = false;
        for (&v, dp) in &derived {
            if dp.offset.is_none() && !in_any_sink_subtree(dp.def_bb) {
                deferred_wrappers.insert(v, dp.def_bb);
                replay = true;
            }
        }
        if replay {
            deferred_order.clear();
            for &bb in &dom.rpo {
                deferred_order.extend(func.blocks[bb.index()].insts.iter().copied()
                    .filter(|v| deferred_wrappers.contains_key(v)));
            }
        }
        let def_block = func.definition_blocks(func.block_ids());
        let orig = func.inst(cand.alloc_v);
        let orig_alias = orig.alias;
        let orig_ty = func.ty(cand.alloc_v);
        if !sink_bbs.iter().all(|&eb| {
            let available = |v: ValueId| def_block[v.index()].is_some_and(|db| dom.dominates(db, eb));
            let Some(ObjState::Virtual { fields, .. }) = &in_state[eb.index()] else { return false };
            available(ValueId(orig.a)) && available(ValueId(orig.b)) && fields.iter().all(|f| available(f.val))
                && deferred_order.iter().all(|&wv| !func.any_operand(func.inst(wv), |op| {
                    !derived.contains_key(&op) && !deferred_wrappers.contains_key(&op) && !available(op)
                }))
        }) {
            continue;
        }
        // Fold OOM checks before forwarding loads so constant order is stable.
        for (&check, &result) in &null_checks {
            replace_constant(func, check, result.into());
        }
        for (&load, &value) in &load_forwards {
            if def_block[load.index()].is_some_and(|bb| !in_any_sink_subtree(bb)) {
                replace_load(func, load, value);
                stats.loads_forwarded += 1;
            }
        }

        // 2. Materialize `HeapAlloc` + live field `Store`s at the top of each sink block `eb`,
        //    and rewrite all uses of `alloc_v` and pre-sink derived pointers inside `eb`'s subtree.
        for &eb in &sink_bbs {
            let Some(ObjState::Virtual { mut fields, ordered, .. }) = in_state[eb.index()].take() else {
                continue;
            };
            let mut prefix_insts = Vec::new();
            let new_alloc = func.alloc_value(
                InstRec::new(Opcode::HeapAlloc, orig_alias, orig.aux, orig.a, orig.b),
                orig_ty,
            );
            prefix_insts.push(new_alloc);

            // Keep the established layout order only for disjoint fields.
            if !ordered {
                fields.sort_by_key(|field| field.off);
            }
            for f in fields {
                let ptr_ty = func.types.intern_thin_ptr(f.ty, Mutability::Mut);
                let dst_ptr = func.alloc_value(field_ptr(orig_alias, new_alloc, f.off), ptr_ty);
                prefix_insts.push(dst_ptr);
                let st = func.alloc_value(InstRec::store(orig_alias, dst_ptr, 0, f.val), f.ty);
                prefix_insts.push(st);
            }

            // Build local remap for `alloc_v` and any pre-sink derived pointers used in `eb`'s subtree.
            let mut remap: HashMap<ValueId, ValueId> = HashMap::default();
            remap.insert(cand.alloc_v, new_alloc);

            let mut used_pre_derived: Vec<(ValueId, DerivedPtr)> = Vec::new();
            let mut used_pre_wrappers: HashSet<ValueId> = HashSet::default();
            let mut note = |op, wrappers: &mut HashSet<ValueId>| {
                if op != cand.alloc_v
                    && let Some(&dp) = derived.get(&op)
                    && dp.offset.is_some()
                    && !dom.dominates(eb, dp.def_bb)
                    && !used_pre_derived.iter().any(|&(id, _)| id == op)
                {
                    used_pre_derived.push((op, dp));
                } else if deferred_wrappers.get(&op).is_some_and(|&bb| !dom.dominates(eb, bb)) {
                    wrappers.insert(op);
                }
            };
            // `dom` describes the original CFG. Earlier sibling sinks may
            // append continuation blocks while preserving those block IDs.
            for (bi, blk) in func.blocks.iter().take(n_blks).enumerate() {
                if !dom.dominates(eb, BlockId(bi as u32)) {
                    continue;
                }
                let mut record = |op| note(op, &mut used_pre_wrappers);
                for &v in &blk.insts {
                    func.for_each_operand(v, &mut record);
                }
                func.exit_values(&blk.term).for_each(record);
            }
            // Pull transitive derived/wrapper operands of any used deferred wrapper.
            for &wv in deferred_order.iter().rev() {
                if used_pre_wrappers.contains(&wv) {
                    func.for_each_operand(wv, |op| note(op, &mut used_pre_wrappers));
                }
            }
            for (old_dv, dp) in used_pre_derived {
                let offset = dp.offset.expect("dynamic projections replay separately");
                let rec = if func.types.shape(dp.ty).is_address() {
                    field_ptr(orig_alias, new_alloc, offset)
                } else {
                    let mut addr = new_alloc;
                    if offset != 0 {
                        addr = func.alloc_value(InstRec::field_addr(orig_alias, addr, offset), orig_ty);
                        prefix_insts.push(addr);
                    }
                    InstRec { alias: orig_alias, ..InstRec::cast(CastKind::Transmute, addr) }
                };
                let new_dv = func.alloc_value(rec, dp.ty);
                prefix_insts.push(new_dv);
                remap.insert(old_dv, new_dv);
            }
            for &wv in &deferred_order {
                if !used_pre_wrappers.contains(&wv) {
                    continue;
                }
                let r = func.clone_record(wv, |op| remap.get(&op).copied().unwrap_or(op));
                let rec = InstRec::new(r.op, r.alias, r.aux, r.a, r.b);
                let new_wv = func.alloc_inst(rec, func.ty(wv), func.fact(wv));
                prefix_insts.push(new_wv);
                remap.insert(wv, new_wv);
            }

            // Rewrite uses inside `eb`'s dominated subtree.
            for bi in 0..n_blks {
                if !dom.dominates(eb, BlockId(bi as u32)) {
                    continue;
                }
                func.remap_block_operands(BlockId(bi as u32), |v| remap.get(&v).copied().unwrap_or(v));
            }

            // Prepend materialization sequence at the start of `eb`.
            // If an OOM trap block existed on the original allocation, split `eb` right after
            // `new_alloc` so `if new_alloc == 0 { goto oom_bb }` preserves exact OOM semantics!
            if let Some(oom_bb) = oom_guard_target {
                let bool_ty = func.types.intern_bool();
                let zero_ptr = func.alloc_scalar(0, orig_ty);
                let is_null = func.alloc_value(
                    InstRec::binop(BinaryOp::Eq, false, new_alloc.0, zero_ptr.0),
                    bool_ty,
                );
                let bb_after_oom = func.new_block();
                func.blocks[bb_after_oom.index()].loop_depth = func.blocks[eb.index()].loop_depth;
                func.blocks[bb_after_oom.index()].is_cold = func.blocks[eb.index()].is_cold;
                let orig_eb_insts = std::mem::take(&mut func.blocks[eb.index()].insts);
                let orig_eb_term = std::mem::replace(
                    &mut func.blocks[eb.index()].term,
                    Terminator::branch(
                        is_null,
                        JumpTarget::empty(oom_bb),
                        JumpTarget::empty(bb_after_oom),
                    ),
                );
                // `prefix_insts[0]` is `new_alloc`; emit `[new_alloc, zero_ptr, is_null]` in `eb`,
                // and the field writebacks + original `eb` body in `bb_after_oom`.
                func.blocks[eb.index()].insts = vec![new_alloc, zero_ptr, is_null];
                let mut cont_insts = Vec::with_capacity(prefix_insts.len() + orig_eb_insts.len());
                cont_insts.extend_from_slice(&prefix_insts[1..]);
                cont_insts.extend(orig_eb_insts);
                func.blocks[bb_after_oom.index()].insts = cont_insts;
                func.blocks[bb_after_oom.index()].term = orig_eb_term;
            } else {
                func.blocks[eb.index()].insts.splice(0..0, prefix_insts);
            }
        }

        // 3. Delete hot-path stores, hot-path frees, hot-path derived ptrs, and original `HeapAlloc`.
        for &(sbb, st_v) in &stores_to_obj {
            if !in_any_sink_subtree(sbb) {
                func.mark_dead(st_v);
            }
        }
        for &(fbb, fr_v) in &frees {
            if !in_any_sink_subtree(fbb) {
                func.mark_dead(fr_v);
                stats.frees_eliminated += 1;
            }
        }
        for &dv in &dead_pure_users {
            func.mark_dead(dv);
        }
        for (&dv, dp) in &derived {
            if !in_any_sink_subtree(dp.def_bb) {
                func.mark_dead(dv);
            }
        }
        for (&wv, &wbb) in &deferred_wrappers {
            if !in_any_sink_subtree(wbb) {
                func.mark_dead(wv);
            }
        }
        stats.sunk_allocs += 1;
        any_changed = true;
    }

    if any_changed {
        func.recompute_uses();
        func.analyze_cfg_and_escapes();
        func.bump_def_epoch();
        func.bump_mem_epoch();
        if has_heap {
            func.bump_heap_epoch();
        }
        if stats.stack_promoted > 0 {
            func.bump_slot_epoch();
        }
    }

    stats
}

/// Active Pillar 3 consumer for `Function::owned_move_params`:
/// Since an `owned_move_params` entry parameter (`Box<T>`) is exclusively owned upon entry
/// with zero external aliases until its first escape point:
/// 1. Forward `Store(param + off, val)` -> `Load(param + off)` even across unrelated
///    `SHARED_UNKNOWN` stores and non-touching external calls while unescaped.
/// 2. Eliminate dead/overwritten stores to `param + off` that precede `HeapFree(param, ...)`
///    with no intervening observation or escape.
fn run_owned_move_param_opt<C: CalleeProvider + ?Sized>(
    func: &mut Function,
    callees: &C,
    stats: &mut PeaStats,
) -> bool {
    if func.owned_move_params == 0 || func.blocks.is_empty() {
        return false;
    }

    let rpo = func.compute_rpo();
    let preds = func.predecessors();
    let mut rpo_pos = vec![u32::MAX; func.blocks.len()];
    for (pos, &bb) in rpo.iter().enumerate() {
        rpo_pos[bb.index()] = pos as u32;
    }

    let mut any_changed = false;
    let param_count = func.param_values.len().min(64);

    for pi in 0..param_count {
        if (func.owned_move_params & (1u64 << pi)) == 0 {
            continue;
        }
        let param_v = func.param_values[pi];
        if func.types.size_of(func.ty(param_v)) != Some(8)
        {
            continue;
        }
        let derived = collect_derived_ptrs(func, BlockId(0), param_v, None);

        let inst_escapes = |func: &Function, v: ValueId| -> bool {
            let rec = func.inst(v);
            if rec.is_dead() || derived.contains_key(&v) {
                return false;
            }
            if !func.any_operand(rec, |op| derived.contains_key(&op)) {
                return false;
            }
            match rec.op {
                Opcode::Load => false,
                Opcode::Store => derived.contains_key(&ValueId(rec.b)),
                Opcode::HeapFree => {
                    let args = func.extra_slice(rec.a, rec.b);
                    args.is_empty() || !derived.contains_key(&ValueId(args[0]))
                }
                Opcode::CopyBytes => {
                    let args = func.extra_slice(rec.a, rec.b);
                    args.get(2)
                        .is_some_and(|&raw| derived.contains_key(&ValueId(raw)))
                }
                Opcode::Call => call_captures(func, rec, callees, &derived),
                Opcode::BinOp if classify_null_check(func, v, &derived).is_some() => false,
                _ => true,
            }
        };

        // An escape reaches every successor. Seed direct escapes once,
        // then walk edges to a fixed point, including backedges.
        let n_blks = func.blocks.len();
        let mut esc_in = vec![false; n_blks];
        let mut work = Vec::new();
        for &bb in &rpo {
            let b = &func.blocks[bb.index()];
            if b.insts.iter().any(|&v| inst_escapes(func, v))
                || func.exit_values(&b.term).any(|v| derived.contains_key(&v))
            {
                work.push(bb);
            }
        }
        while let Some(bb) = work.pop() {
            for t in func.blocks[bb.index()].term.targets() {
                if !std::mem::replace(&mut esc_in[t.block.index()], true) {
                    work.push(t.block);
                }
            }
        }

        // Pass 2: Forward unescaped stores to loads across `SHARED_UNKNOWN` writes / calls,
        // and eliminate dead stores strictly overwritten or followed by `HeapFree(param_v)`.
        let mut out_fields: Vec<Option<Vec<FieldEntry>>> = vec![None; n_blks];
        for &bb in &rpo {
            if esc_in[bb.index()] {
                continue;
            }
            let mut incoming = preds[bb.index()].iter().copied().filter(|p| rpo_pos[p.index()] != u32::MAX);
            let mut fields = incoming.next().filter(|_| incoming.next().is_none())
                .and_then(|p| out_fields[p.index()].clone()).unwrap_or_default();
            let mut pending_stores: Vec<(ValueId, u32, u32)> = Vec::new();
            let mut escaped = false;
            for i in 0..func.blocks[bb.index()].insts.len() {
                let v = func.blocks[bb.index()].insts[i];
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                if inst_escapes(func, v) {
                    escaped = true;
                    fields.clear();
                    pending_stores.clear();
                    break;
                }
                match rec.op {
                    Opcode::Store => {
                        if let Some(dp) = derived.get(&ValueId(rec.a)).copied() {
                            let val = ValueId(rec.b);
                            let val_ty = func.ty(val);
                            if let Some((off, len)) = dp.access(func, rec, val_ty) {
                                let end = off.saturating_add(len);
                                pending_stores.retain(|&(store, start, n)| {
                                    if start >= off && start + n <= end {
                                        func.mark_dead(store);
                                        stats.owned_param_dead_stores += 1;
                                        any_changed = true;
                                    }
                                    start + n <= off || start >= end
                                });
                                pending_stores.push((v, off, len));
                                fields.retain(|f| !f.overlaps(off, len));
                                fields.push(FieldEntry { off, len, val, ty: val_ty });
                            } else {
                                fields.clear();
                                pending_stores.clear();
                            }
                        }
                        // Unrelated `Store` (even `SHARED_UNKNOWN`) cannot alias unescaped
                        // `owned_move_params` -> keep `fields` and `pending_stores` intact!
                    }
                    Opcode::Load => {
                        if let Some(dp) = derived.get(&ValueId(rec.a)).copied() {
                            let load_ty = func.ty(v);
                            if let Some((off, len)) = dp.access(func, rec, load_ty) {
                                if let Some(fe) = fields
                                    .iter()
                                    .find(|f| f.off == off && f.len == len && f.ty == load_ty)
                                    .copied()
                                {
                                    replace_load(func, v, Forwarded::Value(fe.val));
                                    stats.owned_param_loads_forwarded += 1;
                                    any_changed = true;
                                } else {
                                    let end = off.saturating_add(len);
                                    pending_stores.retain(|&(_, p_off, p_len)| {
                                        p_off.saturating_add(p_len) <= off || p_off >= end
                                    });
                                }
                            } else {
                                pending_stores.clear();
                            }
                        }
                    }
                    Opcode::HeapFree => {
                        let args = func.extra_slice(rec.a, rec.b);
                        if !args.is_empty() && derived.contains_key(&ValueId(args[0])) {
                            for (st_v, _, _) in pending_stores.drain(..) {
                                func.mark_dead(st_v);
                                stats.owned_param_dead_stores += 1;
                                any_changed = true;
                            }
                            fields.clear();
                            escaped = true;
                            break;
                        }
                    }
                    Opcode::CopyBytes => {
                        let args = func.extra_slice(rec.a, rec.b);
                        if args.len() >= 2 {
                            if derived.contains_key(&ValueId(args[0])) {
                                fields.clear();
                                pending_stores.clear();
                            } else if derived.contains_key(&ValueId(args[1])) {
                                pending_stores.clear();
                            }
                        }
                    }
                    Opcode::Call => {
                        let args = func.extra_slice(rec.a, rec.b);
                        let touches_d = args
                            .iter()
                            .any(|&raw| derived.contains_key(&ValueId(raw)));
                        if touches_d {
                            // `nocapture` callee may read or mutate `derived`.
                            fields.clear();
                            pending_stores.clear();
                        } else if !func.is_nounwind {
                            // Unwind landing pad could drop `param_v` if this call panics.
                            pending_stores.clear();
                        }
                    }
                    Opcode::BoundsCheck => {
                        if !func.is_nounwind {
                            pending_stores.clear();
                        }
                    }
                    _ => {}
                }
            }

            if !escaped {
                out_fields[bb.index()] = Some(fields);
            }
        }
    }

    any_changed
}

#[test]
fn overlapping_paths_must_agree_on_store_order() {
    let mut types = kfrc_body::RecordedTypes::new();
    let ty = types.intern_int(IntegerWidth::W32, false);
    let signed = types.intern_int(IntegerWidth::W16, true);
    let mut f = Function::new("overlap", kfrc_body::FunctionAbi::direct(0), ty, types);
    let [a, b] = [0x0102_0304, 0x8081_8283].map(|n| f.alloc_scalar(n, ty));
    let state = |order: [(u32, ValueId); 2]| {
        let mut state = merge_states(std::iter::empty());
        for (off, v) in order {
            state.write_field(off, 4, v, ty);
        }
        state
    };
    let left = state([(0, a), (2, b)]);
    let right = state([(2, b), (0, a)]);
    let load = |s: &ObjState| s.load(&f, signed, 2, 2, true);
    assert!(matches!(load(&left), Some(Forwarded::Constant(v)) if v == 0x8283u16 as i16 as u64));
    assert!(matches!(load(&right), Some(Forwarded::Constant(0x0102))));
    assert!(load(&merge_states([&left, &right].into_iter())).is_none());
}
