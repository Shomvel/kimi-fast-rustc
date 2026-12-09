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
    BinaryOp, CastKind, IntegerWidth, Mutability, SizeAlign, TyId, TypeOracle, TypeShape,
};
use kfrc_cfg_ir::alias::AliasDomain;
use kfrc_cfg_ir::ir::{
    BlockId, ConstData, DomTree, Function, HeapAllocDecl, InstRec, JumpTarget, Opcode, RangeU32,
    StackSlotDecl, Terminator, ValueFact, ValueId, decode_binop, decode_cast,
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
    /// `dirty_lost` is set if any predecessor write was dropped during a join merge (so sinking
    /// will never omit a field writeback!).
    Virtual {
        fields: Vec<FieldEntry>,
        dirty_lost: bool,
    },
    /// Escaped or un-analyzable merge state.
    Escaped,
}

impl ObjState {
    fn write_field(&mut self, off: u32, len: u32, val: ValueId, ty: TyId) {
        if let Self::Virtual { fields, .. } = self {
            let end = off.saturating_add(len);
            fields.retain(|f| f.off.saturating_add(f.len) <= off || f.off >= end);
            fields.push(FieldEntry { off, len, val, ty });
        }
    }

    fn read_field(&self, off: u32, len: u32) -> Option<(ValueId, TyId)> {
        if let Self::Virtual { fields, .. } = self {
            fields
                .iter()
                .find(|f| f.off == off && f.len == len)
                .map(|f| (f.val, f.ty))
        } else {
            None
        }
    }

    fn overlaps_any(&self, off: u32, len: u32) -> bool {
        if let Self::Virtual { fields, dirty_lost } = self {
            if *dirty_lost {
                return true;
            }
            let end = off.saturating_add(len);
            fields
                .iter()
                .any(|f| !(f.off.saturating_add(f.len) <= off || f.off >= end))
        } else {
            true
        }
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
    let rec = func.inst(v);
    if !rec.is_dead() && rec.op == Opcode::Const {
        if let ConstData::Scalar(c) = func.consts[rec.aux as usize] {
            return Some(c as u64);
        }
    }
    None
}

fn scalar_byte_size(func: &Function, ty: TyId) -> Option<u32> {
    let sa = func.types.size_align(ty)?;
    if matches!(sa.size, 1 | 2 | 4 | 8) {
        Some(sa.size as u32)
    } else {
        None
    }
}

/// Collect `alloc_v` and all transitive derived pointers (`Copy`, `Cast(PtrToPtr)`,
/// `FieldAddr`, `IndexAddr`) together with their constant byte offsets (if statically known).
fn collect_derived_ptrs(
    func: &Function,
    alloc_bb: BlockId,
    alloc_v: ValueId,
    alloc_size: u32,
) -> HashMap<ValueId, DerivedPtr> {
    let mut map: HashMap<ValueId, DerivedPtr> = HashMap::default();
    map.insert(
        alloc_v,
        DerivedPtr {
            offset: Some(0),
            ty: func.ty(alloc_v),
            def_bb: alloc_bb,
        },
    );

    let mut grew = true;
    while grew {
        grew = false;
        for (bi, blk) in func.blocks.iter().enumerate() {
            let bb = BlockId(bi as u32);
            for &v in &blk.insts {
                if map.contains_key(&v) {
                    continue;
                }
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                let base_info = match rec.op {
                    Opcode::Copy => map.get(&ValueId(rec.a)).copied().map(|d| d.offset),
                    Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => {
                        map.get(&ValueId(rec.a)).copied().map(|d| d.offset)
                    }
                    Opcode::Cast
                        if decode_cast(rec.aux) == CastKind::Transmute
                            && func.types.size_align(func.ty(v)).is_some_and(|sa| sa.size == 8)
                            && func
                                .types
                                .size_align(func.ty(ValueId(rec.a)))
                                .is_some_and(|sa| sa.size == 8) =>
                    {
                        map.get(&ValueId(rec.a)).copied().map(|d| d.offset)
                    }
                    // Wave 3-A: Transparent single-pointer newtype wrappers such as `NonNull<T>`,
                    // `Unique<T>(NonNull<T>, PhantomData<T>)`, and `Box<T, Global>(Unique<T>, Global)`:
                    // 8-byte aggregate with exactly one non-ZST 8-byte pointer field + ZSTs.
                    Opcode::MakeAggregate
                        if func.types.size_align(func.ty(v)).is_some_and(|sa| sa.size == 8) =>
                    {
                        let fields = func.extra_slice(rec.a, rec.b);
                        let mut ptr_off: Option<Option<u32>> = None;
                        let mut valid_wrapper = true;
                        for &raw in fields {
                            let fv = ValueId(raw);
                            let sz = func.types.size_align(func.ty(fv)).map_or(8, |sa| sa.size);
                            if sz == 0 {
                                continue;
                            }
                            if sz == 8 && ptr_off.is_none() && let Some(d) = map.get(&fv) {
                                ptr_off = Some(d.offset);
                            } else {
                                valid_wrapper = false;
                                break;
                            }
                        }
                        if valid_wrapper { ptr_off } else { None }
                    }
                    Opcode::Field
                        if func.types.size_align(func.ty(v)).is_some_and(|sa| sa.size == 8)
                            && func
                                .types
                                .size_align(func.ty(ValueId(rec.a)))
                                .is_some_and(|sa| sa.size == 8) =>
                    {
                        map.get(&ValueId(rec.a)).copied().map(|d| d.offset)
                    }
                    Opcode::FieldAddr => map.get(&ValueId(rec.a)).copied().map(|d| {
                        d.offset
                            .and_then(|o| o.checked_add(rec.aux))
                            .filter(|&o| o <= alloc_size)
                    }),
                    Opcode::IndexAddr => map.get(&ValueId(rec.a)).copied().map(|d| {
                        let idx_off = const_u64(func, ValueId(rec.b))
                            .and_then(|idx| idx.checked_mul(u64::from(rec.aux)))
                            .and_then(|o| u32::try_from(o).ok());
                        d.offset
                            .zip(idx_off)
                            .and_then(|(b, i)| b.checked_add(i))
                            .filter(|&o| o <= alloc_size)
                    }),
                    _ => None,
                };
                if let Some(off) = base_info {
                    map.insert(
                        v,
                        DerivedPtr {
                            offset: off,
                            ty: func.ty(v),
                            def_bb: bb,
                        },
                    );
                    grew = true;
                }
            }
        }
    }
    map
}

/// Merge predecessor `ObjState`s at a join block.
fn merge_states(preds_states: &[&ObjState]) -> ObjState {
    if preds_states.is_empty() {
        return ObjState::Virtual {
            fields: Vec::new(),
            dirty_lost: false,
        };
    }
    if preds_states
        .iter()
        .any(|s| matches!(s, ObjState::Escaped))
    {
        return ObjState::Escaped;
    }
    let ObjState::Virtual {
        fields: first,
        dirty_lost: first_lost,
    } = preds_states[0]
    else {
        return ObjState::Escaped;
    };
    let mut dirty_lost = *first_lost
        || preds_states[1..]
            .iter()
            .any(|s| matches!(s, ObjState::Virtual { dirty_lost: true, .. }));
    // Keep fields that agree identically across every predecessor; mark `dirty_lost` if any
    // predecessor had a differing or extra field write.
    let mut common = Vec::new();
    for f in first {
        let all_match = preds_states[1..].iter().all(|s| {
            matches!(s, ObjState::Virtual { fields, .. } if fields.contains(f))
        });
        if all_match {
            common.push(*f);
        } else {
            dirty_lost = true;
        }
    }
    if !dirty_lost
        && preds_states[1..]
            .iter()
            .any(|s| matches!(s, ObjState::Virtual { fields, .. } if fields.len() != common.len()))
    {
        dirty_lost = true;
    }
    ObjState::Virtual {
        fields: common,
        dirty_lost,
    }
}

/// Check if an instruction is an OOM null check `ptr == 0` / `ptr != 0` (S1: allowed without
/// exposing pointer identity, unlike `ptr::eq` with a non-null pointer).
fn classify_null_check(
    func: &Function,
    v: ValueId,
    derived: &HashMap<ValueId, DerivedPtr>,
) -> Option<bool> {
    let rec = func.inst(v);
    if rec.op != Opcode::BinOp {
        return None;
    }
    let op = decode_binop(rec.aux);
    if !matches!(op, BinaryOp::Eq | BinaryOp::Ne) {
        return None;
    }
    let a = ValueId(rec.a);
    let b = ValueId(rec.b);
    let a_is_ptr = derived.contains_key(&a);
    let b_is_ptr = derived.contains_key(&b);
    if a_is_ptr && !b_is_ptr && const_u64(func, b) == Some(0) {
        // NonNull pointer: `ptr == 0` is false (0), `ptr != 0` is true (1).
        return Some(op == BinaryOp::Ne);
    }
    if b_is_ptr && !a_is_ptr && const_u64(func, a) == Some(0) {
        return Some(op == BinaryOp::Ne);
    }
    None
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
    let u64_ty = func.types.intern(
        TypeShape::Int {
            width: IntegerWidth::W64,
            signed: false,
        },
        Some(SizeAlign { size: 8, align: 8 }),
    );
    let u32_ty = func.types.intern(
        TypeShape::Int {
            width: IntegerWidth::W32,
            signed: false,
        },
        Some(SizeAlign { size: 4, align: 4 }),
    );
    let u16_ty = func.types.intern(
        TypeShape::Int {
            width: IntegerWidth::W16,
            signed: false,
        },
        Some(SizeAlign { size: 2, align: 2 }),
    );
    let u8_ty = func.types.intern(
        TypeShape::Int {
            width: IntegerWidth::W8,
            signed: false,
        },
        Some(SizeAlign { size: 1, align: 1 }),
    );

    let mut added = Vec::new();
    let mut off = 0u32;
    while off < size {
        let rem = size - off;
        let (chunk, chunk_ty) = if rem >= 8 {
            (8u32, u64_ty)
        } else if rem >= 4 {
            (4u32, u32_ty)
        } else if rem >= 2 {
            (2u32, u16_ty)
        } else {
            (1u32, u8_ty)
        };
        let ptr_ty = func.types.intern(
            TypeShape::RawPointer {
                pointee: chunk_ty,
                mutability: Mutability::Mut,
            },
            Some(SizeAlign { size: 8, align: 8 }),
        );
        let addr_v = if off == 0 {
            let v = func.alloc_inst(
                InstRec::new(
                    Opcode::Cast,
                    slot_alias,
                    kfrc_cfg_ir::ir::encode_cast(CastKind::PtrToPtr),
                    slot_addr.0,
                    0,
                ),
                ptr_ty,
                ValueFact::NonNull,
            );
            added.push(v);
            v
        } else {
            let v = func.alloc_inst(
                InstRec::new(Opcode::FieldAddr, slot_alias, off, slot_addr.0, 0),
                ptr_ty,
                ValueFact::NonNull,
            );
            added.push(v);
            v
        };
        let cid = func.add_const(ConstData::Scalar(0));
        let zero_v = func.alloc_inst(
            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
            chunk_ty,
            ValueFact::Const(0),
        );
        added.push(zero_v);
        let st_v = func.alloc_inst(
            InstRec::new(Opcode::Store, slot_alias, 0, addr_v.0, zero_v.0),
            chunk_ty,
            ValueFact::Unknown,
        );
        added.push(st_v);
        off += chunk;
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
        for &v in &blk.insts {
            let rec = func.inst(v);
            if rec.is_dead() || rec.op != Opcode::HeapAlloc {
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
    if candidates.is_empty() {
        if any_changed {
            func.recompute_uses();
            func.analyze_cfg_and_escapes();
            func.bump_def_epoch();
            func.bump_mem_epoch();
        }
        return stats;
    }
    func.recompute_uses();

    let mut promoted_stack_bytes = 0u32;

    for cand in candidates {
        // Re-check candidate liveness (earlier transformation could have touched the block).
        if func.inst(cand.alloc_v).is_dead() || func.inst(cand.alloc_v).op != Opcode::HeapAlloc {
            continue;
        }
        let dom = DomTree::build(func);
        let rpo = func.compute_rpo();
        let preds = func.predecessors();
        let n_blks = func.blocks.len();
        let alloc_depth = func.blocks[cand.alloc_bb.index()].loop_depth;

        let derived = collect_derived_ptrs(func, cand.alloc_bb, cand.alloc_v, cand.size);
        // Wave 3-A: Identify pure escape wrappers (`MakeVariant` / `MakeAggregate` / `PackWords`)
        // defined eagerly (e.g. in `alloc_bb` before the branch) whose operands include a derived
        // pointer or another deferred wrapper, so sinking penetrates through `Err(Box::new(...))`
        // into strictly dominated cold escape blocks instead of escaping at `alloc_bb`!
        let mut deferred_wrappers: HashMap<ValueId, BlockId> = HashMap::default();
        let mut deferred_order: Vec<ValueId> = Vec::new();
        {
            let mut grew = true;
            while grew {
                grew = false;
                for &bb in &rpo {
                    if !dom.dominates(cand.alloc_bb, bb) {
                        continue;
                    }
                    for &v in &func.blocks[bb.index()].insts {
                        if derived.contains_key(&v) || deferred_wrappers.contains_key(&v) {
                            continue;
                        }
                        let rec = func.inst(v);
                        if rec.is_dead()
                            || rec.uses == 0
                            || !matches!(
                                rec.op,
                                Opcode::MakeVariant | Opcode::MakeAggregate | Opcode::PackWords
                            )
                        {
                            continue;
                        }
                        let mut touches = false;
                        func.for_each_operand(v, |op| {
                            if derived.contains_key(&op) || deferred_wrappers.contains_key(&op) {
                                touches = true;
                            }
                        });
                        if !touches {
                            continue;
                        }
                        // Only defer `v` if EVERY use of `v` is in a strictly dominated block
                        // `u_bb != bb` (so deferring `v` moves the escape down into cold children).
                        let mut all_uses_strictly_below = true;
                        let mut saw_use = false;
                        for (ubi, ublk) in func.blocks.iter().enumerate() {
                            let ubb = BlockId(ubi as u32);
                            for &uv in &ublk.insts {
                                let urec = func.inst(uv);
                                if urec.is_dead() {
                                    continue;
                                }
                                let mut uses_v = false;
                                func.for_each_operand(uv, |op| {
                                    if op == v {
                                        uses_v = true;
                                    }
                                });
                                if uses_v {
                                    saw_use = true;
                                    if ubb == bb || !dom.dominates(bb, ubb) {
                                        all_uses_strictly_below = false;
                                        break;
                                    }
                                }
                            }
                            if !all_uses_strictly_below {
                                break;
                            }
                            if let Terminator::Return(Some(rv)) = ublk.term
                                && rv == v
                            {
                                saw_use = true;
                                if ubb == bb || !dom.dominates(bb, ubb) {
                                    all_uses_strictly_below = false;
                                    break;
                                }
                            }
                            ublk.term.for_each_target(|t| {
                                if func.edge_arg_slice(t.args).contains(&v) {
                                    saw_use = true;
                                    if ubb == bb || !dom.dominates(bb, ubb) {
                                        all_uses_strictly_below = false;
                                    }
                                }
                            });
                            if !all_uses_strictly_below {
                                break;
                            }
                        }
                        if saw_use && all_uses_strictly_below {
                            deferred_wrappers.insert(v, bb);
                            deferred_order.push(v);
                            grew = true;
                        }
                    }
                }
            }
        }

        // Identify loop headers (`bb` with a back-edge predecessor dominated by `bb`).
        let mut is_loop_header = vec![false; n_blks];
        for bi in 0..n_blks {
            let bb = BlockId(bi as u32);
            if preds[bi].iter().any(|&p| dom.dominates(bb, p)) {
                is_loop_header[bi] = true;
            }
        }

        // Phase A: Bounded-rewalk flow-sensitive PEA over RPO (`<= MAX_LOOP_REWALK_ROUNDS` rounds).
        let mut in_state: Vec<Option<ObjState>> = vec![None; n_blks];
        let mut out_state: Vec<Option<ObjState>> = vec![None; n_blks];
        let mut load_forwards: HashMap<ValueId, Option<(ValueId, TyId)>> = HashMap::default();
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

            for &bb in &rpo {
                let bi = bb.index();
                if !dom.dominates(cand.alloc_bb, bb) {
                    continue;
                }
                let mut state = if bb == cand.alloc_bb {
                    ObjState::Virtual {
                        fields: Vec::new(),
                        dirty_lost: false,
                    }
                } else {
                    let mut p_states = Vec::new();
                    for &p in &preds[bi] {
                        let is_back = is_loop_header[bi] && dom.dominates(bb, p);
                        if is_back && round == 0 {
                            continue;
                        }
                        if let Some(ref ps) = out_state[p.index()] {
                            p_states.push(ps);
                        }
                    }
                    merge_states(&p_states)
                };
                in_state[bi] = Some(state.clone());

                let mut seen_alloc = bb != cand.alloc_bb;
                for &v in &func.blocks[bi].insts {
                    if v == cand.alloc_v {
                        seen_alloc = true;
                        continue;
                    }
                    if !seen_alloc {
                        continue;
                    }
                    let rec = func.inst(v);
                    if rec.is_dead() {
                        continue;
                    }
                    if !rec.is_pinned() && rec.uses == 0 {
                        let mut touches_d = false;
                        func.for_each_operand(v, |op| {
                            if derived.contains_key(&op) {
                                touches_d = true;
                            }
                        });
                        if touches_d {
                            dead_pure_users.push(v);
                        }
                        continue;
                    }
                    // Derived pointer projection instructions and deferred pure escape wrappers
                    // do not escape on their own.
                    if derived.contains_key(&v) || deferred_wrappers.contains_key(&v) {
                        continue;
                    }

                    // Check OOM null check (`ptr == 0` / `ptr != 0`).
                    if let Some(res_bool) = classify_null_check(func, v, &derived) {
                        null_checks.insert(v, res_bool);
                        continue;
                    }

                    match rec.op {
                        Opcode::Load if derived.contains_key(&ValueId(rec.a)) => {
                            let dp = derived[&ValueId(rec.a)];
                            let load_ty = func.ty(v);
                            let full_off = dp.offset.and_then(|o| o.checked_add(rec.aux));
                            if let (Some(off), Some(len)) = (full_off, scalar_byte_size(func, load_ty)) {
                                if let Some((fv, fty)) = state.read_field(off, len) {
                                    if func.same_bank_and_scalar_width(load_ty, fty) {
                                        load_forwards.insert(v, Some((fv, fty)));
                                    } else {
                                        has_mem_access = true;
                                    }
                                } else if cand.decl.zeroed && !state.overlaps_any(off, len) {
                                    load_forwards.insert(v, None); // zero-initialized
                                } else {
                                    has_mem_access = true;
                                }
                            } else {
                                has_mem_access = true;
                            }
                        }
                        Opcode::Store if derived.contains_key(&ValueId(rec.a)) => {
                            if derived.contains_key(&ValueId(rec.b)) {
                                // Self-referential store leaks pointer address.
                                state = ObjState::Escaped;
                                escape_blocks.insert(bb);
                            } else {
                                stores_to_obj.push((bb, v));
                                let dp = derived[&ValueId(rec.a)];
                                let val = ValueId(rec.b);
                                let val_ty = func.ty(val);
                                let full_off = dp.offset.and_then(|o| o.checked_add(rec.aux));
                                if let (Some(off), Some(len)) =
                                    (full_off, scalar_byte_size(func, val_ty))
                                    && off.saturating_add(len) <= cand.size
                                {
                                    state.write_field(off, len, val, val_ty);
                                } else {
                                    has_mem_access = true;
                                }
                            }
                        }
                        Opcode::HeapFree => {
                            let ops = func.extra_slice(rec.a, rec.b);
                            if !ops.is_empty()
                                && derived
                                    .get(&ValueId(ops[0]))
                                    .is_some_and(|d| d.offset == Some(0))
                                && !ops[1..].iter().any(|&raw| derived.contains_key(&ValueId(raw)))
                            {
                                frees.push((bb, v));
                            } else if ops.iter().any(|&raw| derived.contains_key(&ValueId(raw))) {
                                state = ObjState::Escaped;
                                escape_blocks.insert(bb);
                            }
                        }
                        Opcode::CopyBytes => {
                            let ops = func.extra_slice(rec.a, rec.b);
                            let touches_dst =
                                ops.first().is_some_and(|&r| derived.contains_key(&ValueId(r)));
                            let touches_src =
                                ops.get(1).is_some_and(|&r| derived.contains_key(&ValueId(r)));
                            let touches_len =
                                ops.get(2).is_some_and(|&r| derived.contains_key(&ValueId(r)));
                            if touches_len {
                                state = ObjState::Escaped;
                                escape_blocks.insert(bb);
                            } else if touches_dst || touches_src {
                                has_mem_access = true;
                            }
                        }
                        Opcode::Call => {
                            let callee_sym = &func.callees[rec.aux as usize].symbol;
                            let nocapture_mask =
                                callees.get_summary(callee_sym).map_or(0, |s| s.nocapture_mask);
                            let mut touches = false;
                            let mut captures = false;
                            for (ai, &raw) in func.extra_slice(rec.a, rec.b).iter().enumerate() {
                                if derived.contains_key(&ValueId(raw)) {
                                    touches = true;
                                    if ai >= 64 || (nocapture_mask & (1u64 << ai)) == 0 {
                                        captures = true;
                                    }
                                }
                            }
                            if captures {
                                state = ObjState::Escaped;
                                escape_blocks.insert(bb);
                            } else if touches {
                                // Proven `nocapture` argument: safe for stack promotion, cannot scalarize.
                                has_mem_access = true;
                            }
                        }
                        _ => {
                            let mut uses_ptr = false;
                            func.for_each_operand(v, |op| {
                                if derived.contains_key(&op) || deferred_wrappers.contains_key(&op) {
                                    uses_ptr = true;
                                }
                            });
                            if uses_ptr {
                                state = ObjState::Escaped;
                                escape_blocks.insert(bb);
                            }
                        }
                    }
                }

                // Check terminator uses of derived pointers or deferred escape wrappers.
                match &func.blocks[bi].term {
                    Terminator::Return(Some(rv))
                        if derived.contains_key(rv) || deferred_wrappers.contains_key(rv) =>
                    {
                        state = ObjState::Escaped;
                        escape_blocks.insert(bb);
                    }
                    _ => {}
                }
                func.blocks[bi].term.for_each_target(|t| {
                    if func
                        .edge_arg_slice(t.args)
                        .iter()
                        .any(|a| derived.contains_key(a) || deferred_wrappers.contains_key(a))
                    {
                        // Passing a derived pointer via edge-arg into a loop header or a block
                        // dominated by `bb` (so the target block could still access it as a virtual
                        // pointer) blocks sinking; passing into an external join/return block
                        // (e.g. `Err(box_ptr)` merging into `bb_ret(val, tag)`) is a clean
                        // escape point in `bb`!
                        if is_loop_header[t.block.index()] || dom.dominates(bb, t.block) {
                            any_ptr_in_edge_args = true;
                        }
                        state = ObjState::Escaped;
                        escape_blocks.insert(bb);
                    }
                });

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
            // Rewrite forwarded loads to `Copy(fv)` or `Const(0)`.
            for (&load_v, &fwd) in &load_forwards {
                let load_ty = func.ty(load_v);
                match fwd {
                    Some((fv, _)) => {
                        *func.inst_mut(load_v) =
                            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, fv.0, 0);
                        func.set_fact(load_v, func.fact(fv));
                    }
                    None => {
                        let cid = func.add_const(ConstData::Scalar(0));
                        *func.inst_mut(load_v) =
                            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
                        func.set_fact(load_v, ValueFact::Const(0));
                        let _ = load_ty;
                    }
                }
                stats.loads_forwarded += 1;
            }
            // Fold OOM null checks.
            for (&nc_v, &res_bool) in &null_checks {
                let cval = u64::from(res_bool);
                let cid = func.add_const(ConstData::Scalar(u128::from(cval)));
                *func.inst_mut(nc_v) =
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
                func.set_fact(nc_v, ValueFact::Const(cval));
            }
            // Kill stores, frees, derived ptr projections, and `HeapAlloc` itself.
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
            let slot = func.add_slot(StackSlotDecl {
                ty,
                size: cand.size,
                align: cand.align,
                alias,
                is_indirect_ret: false,
            });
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
            for (&nc_v, &res_bool) in &null_checks {
                let cval = u64::from(res_bool);
                let cid = func.add_const(ConstData::Scalar(u128::from(cval)));
                *func.inst_mut(nc_v) =
                    InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
                func.set_fact(nc_v, ValueFact::Const(cval));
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
        let mut oom_guard_target: Option<BlockId> = None;
        if !null_checks.is_empty() {
            let mut oom_ok = true;
            for (&nc_v, &res_bool) in &null_checks {
                // Verify `nc_v` is ONLY used as the condition of a `Branch` whose OOM arm ends
                // in a diverging block (no `Return`, empty block params).
                let mut found_oom: Option<BlockId> = None;
                for blk in &func.blocks {
                    for &iv in &blk.insts {
                        if func.inst(iv).is_dead() {
                            continue;
                        }
                        func.for_each_operand(iv, |op| {
                            if op == nc_v {
                                oom_ok = false;
                            }
                        });
                    }
                    if let Terminator::Branch {
                        cond,
                        then_target,
                        else_target,
                    } = blk.term
                        && cond == nc_v
                    {
                        // `res_bool == true` (`ptr != 0`): else_target is OOM.
                        // `res_bool == false` (`ptr == 0`): then_target is OOM.
                        let oom_jt = if res_bool { else_target } else { then_target };
                        let obb = oom_jt.block;
                        let is_diverging_oom = func.blocks[obb.index()].params.is_empty()
                            && matches!(
                                func.blocks[obb.index()].term,
                                Terminator::Unreachable | Terminator::Trap { .. }
                            );
                        if is_diverging_oom {
                            found_oom = Some(obb);
                        } else {
                            oom_ok = false;
                        }
                    }
                }
                if let Some(obb) = found_oom {
                    if oom_guard_target.is_none() {
                        oom_guard_target = Some(obb);
                    } else if oom_guard_target != Some(obb) {
                        oom_ok = false;
                    }
                } else {
                    oom_ok = false;
                }
                if !oom_ok {
                    break;
                }
            }
            if !oom_ok {
                continue;
            }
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

        // Verify no store to `alloc_v` occurs in a non-dominating intermediate block that is neither
        // dominating all sinks nor inside a sink subtree, and verify every hot path is clean.
        let in_any_sink_subtree = |bb: BlockId| sink_bbs.iter().any(|&eb| dom.dominates(eb, bb));

        // Require at least one block reachable from `alloc_bb` that is NOT in any sink subtree
        // (either a hot return or a hot `HeapFree`) so sinking actually saves allocations on a path!
        let has_hot_non_escape_path = frees.iter().any(|&(fbb, _)| !in_any_sink_subtree(fbb))
            || rpo.iter().any(|&bb| {
                dom.dominates(cand.alloc_bb, bb)
                    && !in_any_sink_subtree(bb)
                    && matches!(func.blocks[bb.index()].term, Terminator::Return(_))
            });
        if !has_hot_non_escape_path {
            continue;
        }

        // Verify all field values needed at each sink block are defined in blocks dominating `eb`,
        // and no load inside a sink subtree was missed.
        let mut fields_valid = true;
        let mut def_block: Vec<Option<BlockId>> = vec![None; func.num_insts()];
        for (bi, blk) in func.blocks.iter().enumerate() {
            for &v in &blk.insts {
                def_block[v.index()] = Some(BlockId(bi as u32));
            }
        }
        for &pv in &func.param_values {
            def_block[pv.index()] = Some(BlockId(0));
        }
        for (bi, blk) in func.blocks.iter().enumerate() {
            for &bp in &blk.params {
                def_block[bp.index()] = Some(BlockId(bi as u32));
            }
        }
        let orig_sz_val = ValueId(func.inst(cand.alloc_v).a);
        let orig_al_val = ValueId(func.inst(cand.alloc_v).b);
        let orig_aux = func.inst(cand.alloc_v).aux;
        let orig_alias = func.inst(cand.alloc_v).alias;
        let orig_ty = func.ty(cand.alloc_v);

        for &eb in &sink_bbs {
            let Some(ObjState::Virtual { ref fields, .. }) = in_state[eb.index()] else {
                fields_valid = false;
                break;
            };
            if def_block[orig_sz_val.index()].is_none_or(|db| !dom.dominates(db, eb))
                || def_block[orig_al_val.index()].is_none_or(|db| !dom.dominates(db, eb))
            {
                fields_valid = false;
                break;
            }
            for f in fields {
                if def_block[f.val.index()].is_none_or(|db| !dom.dominates(db, eb)) {
                    fields_valid = false;
                    break;
                }
            }
            for &wv in &deferred_order {
                let mut ok = true;
                func.for_each_operand(wv, |op| {
                    if !derived.contains_key(&op)
                        && !deferred_wrappers.contains_key(&op)
                        && def_block[op.index()].is_none_or(|db| !dom.dominates(db, eb))
                    {
                        ok = false;
                    }
                });
                if !ok {
                    fields_valid = false;
                    break;
                }
            }
            if !fields_valid {
                break;
            }
        }
        if !fields_valid {
            continue;
        }

        // Perform Cold-Branch Allocation Sinking!
        // 1. Forward hot-path loads outside sink subtrees and fold pre-branch OOM null checks.
        for (&nc_v, &res_bool) in &null_checks {
            let cval = u64::from(res_bool);
            let cid = func.add_const(ConstData::Scalar(u128::from(cval)));
            *func.inst_mut(nc_v) = InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
            func.set_fact(nc_v, ValueFact::Const(cval));
        }
        for (&load_v, &fwd) in &load_forwards {
            if let Some(lbb) = def_block[load_v.index()]
                && !in_any_sink_subtree(lbb)
            {
                match fwd {
                    Some((fv, _)) => {
                        *func.inst_mut(load_v) =
                            InstRec::new(Opcode::Copy, AliasDomain::NONE, 0, fv.0, 0);
                        func.set_fact(load_v, func.fact(fv));
                    }
                    None => {
                        let cid = func.add_const(ConstData::Scalar(0));
                        *func.inst_mut(load_v) =
                            InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0);
                        func.set_fact(load_v, ValueFact::Const(0));
                    }
                }
                stats.loads_forwarded += 1;
            }
        }

        // 2. Materialize `HeapAlloc` + live field `Store`s at the top of each sink block `eb`,
        //    and rewrite all uses of `alloc_v` and pre-sink derived pointers inside `eb`'s subtree.
        for &eb in &sink_bbs {
            let Some(ObjState::Virtual { fields, .. }) = in_state[eb.index()].clone() else {
                continue;
            };
            let mut prefix_insts = Vec::new();
            let new_alloc = func.alloc_inst(
                InstRec::new(
                    Opcode::HeapAlloc,
                    orig_alias,
                    orig_aux,
                    orig_sz_val.0,
                    orig_al_val.0,
                ),
                orig_ty,
                ValueFact::Unknown,
            );
            prefix_insts.push(new_alloc);

            // Write back live fields in deterministic offset order.
            let mut sorted_fields = fields;
            sorted_fields.sort_by_key(|f| f.off);
            for f in sorted_fields {
                let ptr_ty = func.types.intern(
                    TypeShape::RawPointer {
                        pointee: f.ty,
                        mutability: Mutability::Mut,
                    },
                    Some(SizeAlign { size: 8, align: 8 }),
                );
                let dst_ptr = if f.off == 0 {
                    let v = func.alloc_inst(
                        InstRec::new(
                            Opcode::Cast,
                            orig_alias,
                            kfrc_cfg_ir::ir::encode_cast(CastKind::PtrToPtr),
                            new_alloc.0,
                            0,
                        ),
                        ptr_ty,
                        ValueFact::Unknown,
                    );
                    prefix_insts.push(v);
                    v
                } else {
                    let v = func.alloc_inst(
                        InstRec::new(Opcode::FieldAddr, orig_alias, f.off, new_alloc.0, 0),
                        ptr_ty,
                        ValueFact::Unknown,
                    );
                    prefix_insts.push(v);
                    v
                };
                let st = func.alloc_inst(
                    InstRec::new(Opcode::Store, orig_alias, 0, dst_ptr.0, f.val.0),
                    f.ty,
                    ValueFact::Unknown,
                );
                prefix_insts.push(st);
            }

            // Build local remap for `alloc_v` and any pre-sink derived pointers used in `eb`'s subtree.
            let mut remap: HashMap<ValueId, ValueId> = HashMap::default();
            remap.insert(cand.alloc_v, new_alloc);

            let mut used_pre_derived: Vec<(ValueId, DerivedPtr)> = Vec::new();
            let mut used_pre_wrappers: HashSet<ValueId> = HashSet::default();
            for (bi, blk) in func.blocks.iter().enumerate() {
                if !dom.dominates(eb, BlockId(bi as u32)) {
                    continue;
                }
                for &v in &blk.insts {
                    func.for_each_operand(v, |op| {
                        if op != cand.alloc_v
                            && let Some(&dp) = derived.get(&op)
                            && !dom.dominates(eb, dp.def_bb)
                            && !used_pre_derived.iter().any(|&(id, _)| id == op)
                        {
                            used_pre_derived.push((op, dp));
                        } else if deferred_wrappers.get(&op).is_some_and(|&wbb| !dom.dominates(eb, wbb)) {
                            used_pre_wrappers.insert(op);
                        }
                    });
                }
                if let Terminator::Return(Some(rv)) = blk.term {
                    if rv != cand.alloc_v
                        && let Some(&dp) = derived.get(&rv)
                        && !dom.dominates(eb, dp.def_bb)
                        && !used_pre_derived.iter().any(|&(id, _)| id == rv)
                    {
                        used_pre_derived.push((rv, dp));
                    } else if deferred_wrappers.get(&rv).is_some_and(|&wbb| !dom.dominates(eb, wbb)) {
                        used_pre_wrappers.insert(rv);
                    }
                }
                blk.term.for_each_target(|t| {
                    for &arg in func.edge_arg_slice(t.args) {
                        if arg != cand.alloc_v
                            && let Some(&dp) = derived.get(&arg)
                            && !dom.dominates(eb, dp.def_bb)
                            && !used_pre_derived.iter().any(|&(id, _)| id == arg)
                        {
                            used_pre_derived.push((arg, dp));
                        } else if deferred_wrappers.get(&arg).is_some_and(|&wbb| !dom.dominates(eb, wbb)) {
                            used_pre_wrappers.insert(arg);
                        }
                    }
                });
            }
            // Pull transitive derived/wrapper operands of any used deferred wrapper.
            for &wv in deferred_order.iter().rev() {
                if !used_pre_wrappers.contains(&wv) {
                    continue;
                }
                func.for_each_operand(wv, |op| {
                    if op != cand.alloc_v
                        && let Some(&dp) = derived.get(&op)
                        && !dom.dominates(eb, dp.def_bb)
                        && !used_pre_derived.iter().any(|&(id, _)| id == op)
                    {
                        used_pre_derived.push((op, dp));
                    } else if deferred_wrappers.get(&op).is_some_and(|&wbb| !dom.dominates(eb, wbb)) {
                        used_pre_wrappers.insert(op);
                    }
                });
            }
            for (old_dv, dp) in used_pre_derived {
                let is_ptr_ty = matches!(
                    func.types.shape(dp.ty),
                    TypeShape::RawPointer { .. }
                        | TypeShape::Reference { .. }
                        | TypeShape::PlaceAddress { .. }
                );
                let cast_kind = if is_ptr_ty {
                    CastKind::PtrToPtr
                } else {
                    CastKind::Transmute
                };
                let new_dv = if dp.offset == Some(0) || dp.offset.is_none() {
                    func.alloc_inst(
                        InstRec::new(
                            Opcode::Cast,
                            orig_alias,
                            kfrc_cfg_ir::ir::encode_cast(cast_kind),
                            new_alloc.0,
                            0,
                        ),
                        dp.ty,
                        ValueFact::Unknown,
                    )
                } else if is_ptr_ty {
                    func.alloc_inst(
                        InstRec::new(
                            Opcode::FieldAddr,
                            orig_alias,
                            dp.offset.unwrap_or(0),
                            new_alloc.0,
                            0,
                        ),
                        dp.ty,
                        ValueFact::Unknown,
                    )
                } else {
                    let fa = func.alloc_inst(
                        InstRec::new(
                            Opcode::FieldAddr,
                            orig_alias,
                            dp.offset.unwrap_or(0),
                            new_alloc.0,
                            0,
                        ),
                        orig_ty,
                        ValueFact::Unknown,
                    );
                    prefix_insts.push(fa);
                    func.alloc_inst(
                        InstRec::new(
                            Opcode::Cast,
                            orig_alias,
                            kfrc_cfg_ir::ir::encode_cast(CastKind::Transmute),
                            fa.0,
                            0,
                        ),
                        dp.ty,
                        ValueFact::Unknown,
                    )
                };
                prefix_insts.push(new_dv);
                remap.insert(old_dv, new_dv);
            }
            // Re-materialize any deferred pure escape wrappers (`MakeVariant`/`MakeAggregate`/`PackWords`)
            // in topological def order inside `eb`.
            for &wv in &deferred_order {
                if !used_pre_wrappers.contains(&wv) {
                    continue;
                }
                let wrec = func.inst(wv);
                let wty = func.ty(wv);
                let wfact = func.fact(wv);
                let new_wv = match wrec.op {
                    Opcode::MakeVariant | Opcode::MakeAggregate => {
                        let ops: Vec<u32> = func
                            .extra_slice(wrec.a, wrec.b)
                            .iter()
                            .map(|&raw| remap.get(&ValueId(raw)).map_or(raw, |nv| nv.0))
                            .collect();
                        let (s, l) = func.push_extra(&ops);
                        func.alloc_inst(
                            InstRec::new(wrec.op, wrec.alias, wrec.aux, s, l),
                            wty,
                            wfact,
                        )
                    }
                    Opcode::PackWords => {
                        let a = remap.get(&ValueId(wrec.a)).map_or(wrec.a, |nv| nv.0);
                        let b = remap.get(&ValueId(wrec.b)).map_or(wrec.b, |nv| nv.0);
                        func.alloc_inst(
                            InstRec::new(Opcode::PackWords, wrec.alias, wrec.aux, a, b),
                            wty,
                            wfact,
                        )
                    }
                    _ => continue,
                };
                prefix_insts.push(new_wv);
                remap.insert(wv, new_wv);
            }

            // Rewrite uses inside `eb`'s dominated subtree.
            for bi in 0..n_blks {
                if !dom.dominates(eb, BlockId(bi as u32)) {
                    continue;
                }
                let blk_insts = func.blocks[bi].insts.clone();
                for v in blk_insts {
                    remap_inst_operands(func, v, &remap);
                }
                remap_term_operands(func, BlockId(bi as u32), &remap);
            }

            // Prepend materialization sequence at the start of `eb`.
            // If an OOM trap block existed on the original allocation, split `eb` right after
            // `new_alloc` so `if new_alloc == 0 { goto oom_bb }` preserves exact OOM semantics!
            if let Some(oom_bb) = oom_guard_target {
                let bool_ty = func
                    .types
                    .intern(TypeShape::Bool, Some(SizeAlign { size: 1, align: 1 }));
                let c0_id = func.add_const(ConstData::Scalar(0));
                let zero_ptr = func.alloc_inst(
                    InstRec::new(Opcode::Const, AliasDomain::NONE, c0_id.0, 0, 0),
                    orig_ty,
                    ValueFact::Const(0),
                );
                let is_null = func.alloc_inst(
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        kfrc_cfg_ir::ir::encode_binop(BinaryOp::Eq),
                        new_alloc.0,
                        zero_ptr.0,
                    ),
                    bool_ty,
                    ValueFact::Unknown,
                );
                let bb_after_oom = func.new_block();
                func.blocks[bb_after_oom.index()].loop_depth = func.blocks[eb.index()].loop_depth;
                func.blocks[bb_after_oom.index()].is_cold = func.blocks[eb.index()].is_cold;
                let orig_eb_insts = std::mem::take(&mut func.blocks[eb.index()].insts);
                let orig_eb_term = std::mem::replace(
                    &mut func.blocks[eb.index()].term,
                    Terminator::Branch {
                        cond: is_null,
                        then_target: JumpTarget {
                            block: oom_bb,
                            args: RangeU32::EMPTY,
                        },
                        else_target: JumpTarget {
                            block: bb_after_oom,
                            args: RangeU32::EMPTY,
                        },
                    },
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
        func.bump_heap_epoch();
        if stats.stack_promoted > 0 {
            func.bump_slot_epoch();
        }
    }

    stats
}

fn remap_inst_operands(func: &mut Function, v: ValueId, remap: &HashMap<ValueId, ValueId>) {
    let rec = func.inst(v);
    if rec.is_dead() {
        return;
    }
    let map = |raw: u32| remap.get(&ValueId(raw)).map_or(raw, |nv| nv.0);
    match rec.op {
        Opcode::Call
        | Opcode::CallIndirect
        | Opcode::MakeAggregate
        | Opcode::MakeVariant
        | Opcode::IntIntrinsic
        | Opcode::FloatIntrinsic
        | Opcode::VecOp3
        | Opcode::CopyBytes
        | Opcode::InlineAsm
        | Opcode::HeapFree => {
            let start = rec.a as usize;
            let end = start + rec.b as usize;
            for slot in &mut func.extra[start..end] {
                *slot = map(*slot);
            }
        }
        Opcode::BinOp
        | Opcode::CheckedBinOp
        | Opcode::MakeSlice
        | Opcode::PackWords
        | Opcode::IndexAddr
        | Opcode::Store
        | Opcode::BoundsCheck
        | Opcode::HeapAlloc
        | Opcode::VecBinOp
        | Opcode::UpdateField => {
            let mut r = rec;
            r.a = map(r.a);
            r.b = map(r.b);
            *func.inst_mut(v) = r;
        }
        Opcode::Select => {
            let mut r = rec;
            r.aux = map(r.aux);
            r.a = map(r.a);
            r.b = map(r.b);
            *func.inst_mut(v) = r;
        }
        Opcode::Copy
        | Opcode::Opaque
        | Opcode::Cast
        | Opcode::UnaryOp
        | Opcode::FieldAddr
        | Opcode::Load
        | Opcode::ExtractWord
        | Opcode::Field
        | Opcode::Discriminant
        | Opcode::VariantPayload
        | Opcode::SlicePtr
        | Opcode::SliceLen
        | Opcode::Assume
        | Opcode::Escape
        | Opcode::VecUnary => {
            let mut r = rec;
            r.a = map(r.a);
            *func.inst_mut(v) = r;
        }
        Opcode::Param
        | Opcode::BlockParam
        | Opcode::Const
        | Opcode::SlotAddr
        | Opcode::SymbolAddr
        | Opcode::TlsAddr
        | Opcode::StorageLive
        | Opcode::StorageDead => {}
    }
}

fn remap_term_operands(func: &mut Function, bb: BlockId, remap: &HashMap<ValueId, ValueId>) {
    let map_val = |v: ValueId| remap.get(&v).copied().unwrap_or(v);
    let mut term = std::mem::replace(&mut func.blocks[bb.index()].term, Terminator::Unreachable);
    match &mut term {
        Terminator::Return(Some(rv)) => *rv = map_val(*rv),
        Terminator::Branch { cond, .. } => *cond = map_val(*cond),
        Terminator::Switch { discriminant, .. } => *discriminant = map_val(*discriminant),
        _ => {}
    }
    let mut ranges = Vec::new();
    term.for_each_target(|t| ranges.push(t.args));
    for r in ranges {
        let start = r.start as usize;
        let end = start + r.len as usize;
        for arg in &mut func.edge_args[start..end] {
            *arg = map_val(*arg);
        }
    }
    func.blocks[bb.index()].term = term;
}

/// Collect pointers transitively derived from an exclusively-owned `owned_move_params`
/// entry parameter (`Box<T>` / `PassMode::Indirect` unique pointer), unwrapping zero-offset
/// 8-byte wrapper aggregates (`Box` -> `Unique` -> `NonNull` -> `*const T`).
fn collect_owned_param_derived(
    func: &Function,
    param_v: ValueId,
) -> HashMap<ValueId, DerivedPtr> {
    let mut map: HashMap<ValueId, DerivedPtr> = HashMap::default();
    map.insert(
        param_v,
        DerivedPtr {
            offset: Some(0),
            ty: func.ty(param_v),
            def_bb: BlockId(0),
        },
    );

    let mut grew = true;
    while grew {
        grew = false;
        for (bi, blk) in func.blocks.iter().enumerate() {
            let bb = BlockId(bi as u32);
            for &v in &blk.insts {
                if map.contains_key(&v) {
                    continue;
                }
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                let base_info = match rec.op {
                    Opcode::Copy => map.get(&ValueId(rec.a)).copied().map(|d| d.offset),
                    Opcode::Cast => {
                        let ck = decode_cast(rec.aux);
                        if ck == CastKind::PtrToPtr
                            || (ck == CastKind::Transmute
                                && func
                                    .types
                                    .size_align(func.ty(v))
                                    .is_some_and(|sa| sa.size == 8))
                        {
                            map.get(&ValueId(rec.a)).copied().map(|d| d.offset)
                        } else {
                            None
                        }
                    }
                    Opcode::Field
                        if func
                            .types
                            .size_align(func.ty(v))
                            .is_some_and(|sa| sa.size == 8)
                            && func
                                .types
                                .aggregate(func.ty(ValueId(rec.a)))
                                .and_then(|agg| agg.fields.get(rec.aux as usize))
                                .is_some_and(|f| f.offset == 0) =>
                    {
                        map.get(&ValueId(rec.a)).copied().map(|d| d.offset)
                    }
                    Opcode::FieldAddr => map
                        .get(&ValueId(rec.a))
                        .copied()
                        .map(|d| d.offset.and_then(|o| o.checked_add(rec.aux))),
                    Opcode::IndexAddr => map.get(&ValueId(rec.a)).copied().map(|d| {
                        let idx_off = const_u64(func, ValueId(rec.b))
                            .and_then(|idx| idx.checked_mul(u64::from(rec.aux)))
                            .and_then(|o| u32::try_from(o).ok());
                        d.offset.zip(idx_off).and_then(|(b, i)| b.checked_add(i))
                    }),
                    _ => None,
                };
                if let Some(off) = base_info {
                    map.insert(
                        v,
                        DerivedPtr {
                            offset: off,
                            ty: func.ty(v),
                            def_bb: bb,
                        },
                    );
                    grew = true;
                }
            }
        }
    }
    map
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
        if !func
            .types
            .size_align(func.ty(param_v))
            .is_some_and(|sa| sa.size == 8)
        {
            continue;
        }
        let derived = collect_owned_param_derived(func, param_v);

        let inst_escapes = |func: &Function, v: ValueId| -> bool {
            let rec = func.inst(v);
            if rec.is_dead() || derived.contains_key(&v) {
                return false;
            }
            let mut uses_d = false;
            func.for_each_operand(v, |op| {
                if derived.contains_key(&op) {
                    uses_d = true;
                }
            });
            if !uses_d {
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
                Opcode::Call => {
                    let sym = &func.callees[rec.aux as usize].symbol;
                    let nocap = callees
                        .get_summary(sym)
                        .map_or(0, |s| s.nocapture_mask);
                    let args = func.extra_slice(rec.a, rec.b);
                    args.iter().enumerate().any(|(i, &raw)| {
                        derived.contains_key(&ValueId(raw))
                            && (i >= 64 || (nocap & (1u64 << i)) == 0)
                    })
                }
                Opcode::BinOp if classify_null_check(func, v, &derived).is_some() => false,
                _ => true,
            }
        };

        // Pass 1: Flow-sensitive monotone escape fixpoint (`bool`) over RPO.
        let n_blks = func.blocks.len();
        let mut esc_in = vec![false; n_blks];
        let mut esc_out = vec![false; n_blks];
        let mut fp_changed = true;
        while fp_changed {
            fp_changed = false;
            for &bb in &rpo {
                let mut ein = false;
                for &p in &preds[bb.index()] {
                    if rpo_pos[p.index()] != u32::MAX && esc_out[p.index()] {
                        ein = true;
                        break;
                    }
                }
                let mut eout = ein;
                if !eout {
                    for &v in &func.blocks[bb.index()].insts {
                        if inst_escapes(func, v) {
                            eout = true;
                            break;
                        }
                    }
                }
                if !eout {
                    let term = &func.blocks[bb.index()].term;
                    if let Terminator::Return(Some(rv)) = term
                        && derived.contains_key(rv)
                    {
                        eout = true;
                    }
                    term.for_each_target(|t| {
                        if func
                            .edge_arg_slice(t.args)
                            .iter()
                            .any(|a| derived.contains_key(a))
                        {
                            eout = true;
                        }
                    });
                }
                if esc_in[bb.index()] != ein || esc_out[bb.index()] != eout {
                    esc_in[bb.index()] = ein;
                    esc_out[bb.index()] = eout;
                    fp_changed = true;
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
            let valid_preds: Vec<BlockId> = preds[bb.index()]
                .iter()
                .copied()
                .filter(|p| rpo_pos[p.index()] != u32::MAX)
                .collect();
            let mut fields = if valid_preds.len() == 1
                && let Some(prev) = &out_fields[valid_preds[0].index()]
            {
                prev.clone()
            } else {
                Vec::new()
            };

            let mut pending_stores: Vec<(ValueId, u32, u32)> = Vec::new();
            let mut escaped = false;
            let insts_snapshot = func.blocks[bb.index()].insts.clone();

            for v in insts_snapshot {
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
                            if let (Some(off), Some(len)) =
                                (dp.offset, scalar_byte_size(func, val_ty))
                            {
                                let end = off.saturating_add(len);
                                let mut kept = Vec::with_capacity(pending_stores.len() + 1);
                                for (st_v, p_off, p_len) in pending_stores.drain(..) {
                                    let p_end = p_off.saturating_add(p_len);
                                    if p_off >= off && p_end <= end {
                                        func.mark_dead(st_v);
                                        stats.owned_param_dead_stores += 1;
                                        any_changed = true;
                                    } else if p_end <= off || p_off >= end {
                                        kept.push((st_v, p_off, p_len));
                                    }
                                }
                                kept.push((v, off, len));
                                pending_stores = kept;
                                fields.retain(|f| {
                                    f.off.saturating_add(f.len) <= off || f.off >= end
                                });
                                fields.push(FieldEntry {
                                    off,
                                    len,
                                    val,
                                    ty: val_ty,
                                });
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
                            if let (Some(off), Some(len)) =
                                (dp.offset, scalar_byte_size(func, load_ty))
                            {
                                if let Some(fe) = fields
                                    .iter()
                                    .find(|f| f.off == off && f.len == len && f.ty == load_ty)
                                    .copied()
                                {
                                    *func.inst_mut(v) = InstRec::new(
                                        Opcode::Copy,
                                        AliasDomain::NONE,
                                        0,
                                        fe.val.0,
                                        0,
                                    );
                                    func.set_fact(v, func.fact(fe.val));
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
