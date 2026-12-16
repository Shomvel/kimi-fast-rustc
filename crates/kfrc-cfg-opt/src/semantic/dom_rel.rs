//! Dominator-scoped relation table (`DomRelationTable`) and unified `SemanticQuery`.
//!
//! Aggregates facts from `Branch(cond)` edges, `Switch(disc)` arms (including multi-case ranges
//! and `otherwise` small-niche exclusions), `Opcode::Assume(cond)`, and executed
//! `BoundsCheck(idx, len)` instructions in a single preorder dominator-tree walk, exposing a
//! uniform read-only query interface for `reduce`, `cfg_simplify`, `licm_bce`, `loops`, `scev`,
//! and `memcpyopt`.

use kfrc_body::{BinaryOp, CastKind, Mutability, TypeShape};
use kfrc_cfg_ir::ir::{
    BlockId, DomTree, Function, JumpTarget, Opcode, SlotId, Terminator, ValueId, decode_binop,
    decode_cast,
};

use super::facts::{SemanticFacts, SemanticVal};
use super::{const_u64_with_vals, value_facts};

#[cfg(test)]
mod tests;

/// Mode governing speculative `Load` safety in [`SemanticQuery::is_speculatable_load`].
#[derive(Clone, Copy, Debug)]
pub enum SpecLoadMode<'a> {
    /// Diamond branch -> `Select`: strictly forbids escaped slots, `SHARED_UNKNOWN`,
    /// and slots initialized by `StorageLive` in `live_slots_in_arm`.
    BranchSelect { live_slots_in_arm: &'a [SlotId] },
    /// Loop LICM preheader hoisting: always accepts strictly race-free loads, and when
    /// `loop_is_read_only == true` (read-only, call-free, atomic-free loop), also accepts
    /// in-bounds `is_freeze_or_primitive` local `SlotAddr` / `Param(&T/&mut T)` loads while
    /// still strictly rejecting `!Freeze` / `UnsafeCell` / raw pointers.
    ReadOnlyLoop { loop_is_read_only: bool },
}

/// Scoped relational facts valid at a dominator-tree node (or streamed within a block).
#[derive(Clone, Default, Debug)]
pub struct BlockRelations {
    /// Variable equalities `Eq(from, to)` where `from` canonicalizes to dominating `to` (`from.0 > to.0`).
    pub eq_vars: Vec<(ValueId, ValueId)>,
    /// Variable-to-constant equalities `Eq(v, c)`.
    pub eq_consts: Vec<(ValueId, u64)>,
    /// Variable-to-constant disequalities `Ne(v, c)` (for general constants including `c >= 8`).
    pub not_eq_consts: Vec<(ValueId, u64)>,
    /// Unsigned strict less-than pairs `LtU(idx, len)` from `Branch`, `Assume`, and `BoundsCheck`.
    pub lt_u: Vec<(ValueId, ValueId)>,
    /// Unsigned strict less-than pairs proved ONLY by `Assume` or an earlier `BoundsCheck`
    /// (keeps loop `Branch` BCE telemetry owned by `licm_bce.rs`).
    pub assume_lt_u: Vec<(ValueId, ValueId)>,
    /// Unsigned lower bounds `v >= k`.
    pub u_ge_const: Vec<(ValueId, u64)>,
    /// Per-value refined `SemanticFacts` on this dominated path.
    pub refined: Vec<(ValueId, SemanticFacts)>,
    /// Canonical true comparisons `(op, is_signed, lhs, rhs)` for relational implication & offset BCE.
    pub known_cmps: Vec<(BinaryOp, bool, ValueId, ValueId)>,
}

impl BlockRelations {
    pub fn record_eq_const(&mut self, v: ValueId, c: u64) {
        if self.eq_consts.len() < 32 && !self.eq_consts.iter().any(|&(k, _)| k == v) {
            self.eq_consts.push((v, c));
        }
        self.refine(v, SemanticFacts::constant(c));
    }

    pub fn record_not_eq_const(&mut self, v: ValueId, c: u64) {
        if self.not_eq_consts.len() < 32 && !self.not_eq_consts.contains(&(v, c)) {
            self.not_eq_consts.push((v, c));
        }
        if c < 8 {
            let mut f = SemanticFacts::UNCONSTRAINED;
            f.excluded_small = 1u8 << (c as u8);
            self.refine(v, f.normalize());
        }
    }

    pub fn record_eq_var(&mut self, func: &Function, a: ValueId, b: ValueId) {
        if a == b || self.eq_vars.len() >= 24 {
            return;
        }
        if !a.is_valid()
            || !b.is_valid()
            || a.index() >= func.num_insts()
            || b.index() >= func.num_insts()
            || func.ty(a) != func.ty(b)
        {
            return;
        }
        // Canonicalize the higher ValueId to the lower (earlier RPO / dominating) ValueId.
        let (from, to) = if a.0 > b.0 { (a, b) } else { (b, a) };
        if !self.eq_vars.iter().any(|&(x, _)| x == from) {
            self.eq_vars.push((from, to));
        }
    }

    /// Return the earliest dominating equivalent `ValueId` for `v` via `eq_vars` (up to 4 hops).
    #[inline]
    pub fn canonical_var(&self, func: &Function, mut v: ValueId) -> ValueId {
        if self.eq_vars.is_empty() {
            return v;
        }
        for _ in 0..4 {
            if let Some(&(_, target)) = self.eq_vars.iter().rev().find(|&&(k, _)| k == v)
                && target.is_valid()
                && target.index() < func.num_insts()
                && !func.inst(target).is_dead()
                && func.ty(target) == func.ty(v)
            {
                v = target;
            } else {
                break;
            }
        }
        v
    }

    #[inline]
    pub fn known_const_of(&self, v: ValueId) -> Option<u64> {
        self.eq_consts
            .iter()
            .rev()
            .find(|&&(k, _)| k == v)
            .map(|&(_, c)| c)
    }

    #[inline]
    pub fn is_not_eq_const(&self, v: ValueId, c: u64) -> bool {
        self.not_eq_consts.contains(&(v, c))
            || (c < 8
                && self
                    .refined
                    .iter()
                    .find(|&&(k, _)| k == v)
                    .is_some_and(|(_, f)| (f.excluded_small & (1u8 << (c as u8))) != 0))
    }

    pub fn record_lt_u(&mut self, idx: ValueId, len: ValueId) {
        if self.lt_u.len() < 32 && !self.lt_u.contains(&(idx, len)) {
            self.lt_u.push((idx, len));
        }
    }

    pub fn record_assume_lt_u(&mut self, idx: ValueId, len: ValueId) {
        self.record_lt_u(idx, len);
        if self.assume_lt_u.len() < 32 && !self.assume_lt_u.contains(&(idx, len)) {
            self.assume_lt_u.push((idx, len));
        }
    }

    pub fn record_u_ge_const(&mut self, v: ValueId, k: u64) {
        if k == 0 {
            return;
        }
        if let Some(entry) = self.u_ge_const.iter_mut().find(|(x, _)| *x == v) {
            if k > entry.1 {
                entry.1 = k;
            }
        } else if self.u_ge_const.len() < 32 {
            self.u_ge_const.push((v, k));
        }
        self.refine(v, SemanticFacts::unsigned_range(k, u64::MAX));
    }

    pub fn refine(&mut self, v: ValueId, f: SemanticFacts) {
        if let Some(entry) = self.refined.iter_mut().find(|(x, _)| *x == v) {
            if let Some(m) = entry.1.meet(f) {
                entry.1 = m;
            }
        } else if self.refined.len() < 32 {
            self.refined.push((v, f));
        }
    }

    /// Record facts on a `Switch(disc)` non-`otherwise` target matching `matching_cases`.
    pub fn record_switch_arm(&mut self, disc: ValueId, matching_cases: &[u64]) {
        if matching_cases.len() == 1 {
            self.record_eq_const(disc, matching_cases[0]);
        } else if matching_cases.len() > 1 {
            let mut lo = u64::MAX;
            let mut hi = 0u64;
            for &k in matching_cases {
                if k < lo {
                    lo = k;
                }
                if k > hi {
                    hi = k;
                }
            }
            if lo <= hi {
                self.refine(disc, SemanticFacts::unsigned_range(lo, hi));
            }
        }
    }

    /// Record facts on the `otherwise` arm of a `Switch(disc, cases, otherwise)` when no
    /// explicit case also targets the same block: excludes all small cases `< 8` via
    /// `excluded_small` and records `not_eq_consts` for all covered case keys.
    pub fn record_switch_otherwise(&mut self, disc: ValueId, cases: &[(u64, JumpTarget)]) {
        let mut small_mask = 0u8;
        for &(k, _) in cases {
            if k < 8 {
                small_mask |= 1u8 << (k as u8);
            }
            if self.not_eq_consts.len() < 32 && !self.not_eq_consts.contains(&(disc, k)) {
                self.not_eq_consts.push((disc, k));
            }
        }
        if small_mask != 0 {
            let mut f = SemanticFacts::UNCONSTRAINED;
            f.excluded_small = small_mask;
            self.refine(disc, f.normalize());
        }
    }

    pub fn record_bounds_check_with_vals(
        &mut self,
        func: &Function,
        vals: &[SemanticVal],
        idx: ValueId,
        len: ValueId,
    ) {
        let c_idx = self.canonical_var(func, idx);
        let c_len = self.canonical_var(func, len);
        self.record_assume_lt_u(idx, len);
        if (c_idx, c_len) != (idx, len) {
            self.record_assume_lt_u(c_idx, c_len);
        }
        if let Some(c) = const_u64_with_vals(func, vals, c_idx)
            && let Some(k) = c.checked_add(1)
        {
            self.record_u_ge_const(len, k);
            if c_len != len {
                self.record_u_ge_const(c_len, k);
            }
        }
        if self.known_cmps.len() < 32
            && !self.known_cmps.contains(&(BinaryOp::Lt, false, idx, len))
        {
            self.known_cmps.push((BinaryOp::Lt, false, idx, len));
        }
    }

    /// True if `idx <u len` is proven by an earlier dominating `Assume` or `BoundsCheck`
    /// (with `eq_vars` canonicalization).
    #[inline]
    pub fn proves_u_lt_from_assume(&self, func: &Function, idx: ValueId, len: ValueId) -> bool {
        if self.assume_lt_u.is_empty() {
            return false;
        }
        if self.assume_lt_u.contains(&(idx, len)) {
            return true;
        }
        let ci = self.canonical_var(func, idx);
        let cl = self.canonical_var(func, len);
        (ci, cl) != (idx, len) && self.assume_lt_u.contains(&(ci, cl))
    }

    pub fn ingest_true_cond(&mut self, func: &Function, cond: ValueId) {
        self.ingest_true_cond_with_vals(func, &[], cond, false);
    }

    pub fn ingest_true_cond_with_vals(
        &mut self,
        func: &Function,
        vals: &[SemanticVal],
        cond: ValueId,
        is_assume: bool,
    ) {
        if !cond.is_valid() || cond.index() >= func.num_insts() {
            return;
        }
        let rec = func.inst(cond);
        if rec.is_dead() || rec.op != Opcode::BinOp {
            return;
        }
        let a = ValueId(rec.a);
        let b = ValueId(rec.b);
        if matches!(func.types.shape(func.ty(a)), TypeShape::Float { .. })
            || matches!(func.types.shape(func.ty(b)), TypeShape::Float { .. })
        {
            return;
        }
        let op = decode_binop(rec.aux);
        let signed = rec.is_signed();
        if matches!(
            op,
            BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
        ) && self.known_cmps.len() < 32
            && !self.known_cmps.contains(&(op, signed, a, b))
        {
            self.known_cmps.push((op, signed, a, b));
        }
        let ac = const_u64_with_vals(func, vals, a);
        let bc = const_u64_with_vals(func, vals, b);
        match op {
            BinaryOp::Eq => {
                if let Some(c) = bc {
                    self.record_eq_const(a, c);
                } else if let Some(c) = ac {
                    self.record_eq_const(b, c);
                } else {
                    self.record_eq_var(func, a, b);
                }
            }
            BinaryOp::Ne => {
                if let Some(c) = bc {
                    self.record_not_eq_const(a, c);
                } else if let Some(c) = ac {
                    self.record_not_eq_const(b, c);
                }
            }
            BinaryOp::Lt if !signed => {
                if is_assume {
                    self.record_assume_lt_u(a, b);
                } else {
                    self.record_lt_u(a, b);
                }
                if let Some(c) = ac
                    && let Some(k) = c.checked_add(1)
                {
                    self.record_u_ge_const(b, k);
                }
                if let Some(c) = bc
                    && c > 0
                {
                    self.refine(a, SemanticFacts::unsigned_range(0, c - 1));
                }
            }
            BinaryOp::Gt if !signed => {
                if is_assume {
                    self.record_assume_lt_u(b, a);
                } else {
                    self.record_lt_u(b, a);
                }
                if let Some(c) = bc
                    && let Some(k) = c.checked_add(1)
                {
                    self.record_u_ge_const(a, k);
                }
                if let Some(c) = ac
                    && c > 0
                {
                    self.refine(b, SemanticFacts::unsigned_range(0, c - 1));
                }
            }
            BinaryOp::Ge if !signed => {
                if let Some(c) = bc {
                    self.record_u_ge_const(a, c);
                }
                if let Some(c) = ac {
                    self.refine(b, SemanticFacts::unsigned_range(0, c));
                }
            }
            BinaryOp::Le if !signed => {
                if let Some(c) = ac {
                    self.record_u_ge_const(b, c);
                }
                if let Some(c) = bc {
                    self.refine(a, SemanticFacts::unsigned_range(0, c));
                }
            }
            _ => {}
        }
    }

    pub fn ingest_false_cond(&mut self, func: &Function, cond: ValueId) {
        self.ingest_false_cond_with_vals(func, &[], cond);
    }

    pub fn ingest_false_cond_with_vals(
        &mut self,
        func: &Function,
        vals: &[SemanticVal],
        cond: ValueId,
    ) {
        if !cond.is_valid() || cond.index() >= func.num_insts() {
            return;
        }
        let rec = func.inst(cond);
        if rec.is_dead() || rec.op != Opcode::BinOp {
            return;
        }
        let a = ValueId(rec.a);
        let b = ValueId(rec.b);
        if matches!(func.types.shape(func.ty(a)), TypeShape::Float { .. })
            || matches!(func.types.shape(func.ty(b)), TypeShape::Float { .. })
        {
            return;
        }
        let op = decode_binop(rec.aux);
        let signed = rec.is_signed();
        if let Some(neg_op) = invert_cmp_op(op)
            && self.known_cmps.len() < 32
            && !self.known_cmps.contains(&(neg_op, signed, a, b))
        {
            self.known_cmps.push((neg_op, signed, a, b));
        }
        let ac = const_u64_with_vals(func, vals, a);
        let bc = const_u64_with_vals(func, vals, b);
        match op {
            BinaryOp::Ne => {
                if let Some(c) = bc {
                    self.record_eq_const(a, c);
                } else if let Some(c) = ac {
                    self.record_eq_const(b, c);
                } else {
                    self.record_eq_var(func, a, b);
                }
            }
            BinaryOp::Eq => {
                if let Some(c) = bc {
                    self.record_not_eq_const(a, c);
                } else if let Some(c) = ac {
                    self.record_not_eq_const(b, c);
                }
            }
            BinaryOp::Ge if !signed => {
                self.record_lt_u(a, b);
                if let Some(c) = ac
                    && let Some(k) = c.checked_add(1)
                {
                    self.record_u_ge_const(b, k);
                }
                if let Some(c) = bc
                    && c > 0
                {
                    self.refine(a, SemanticFacts::unsigned_range(0, c - 1));
                }
            }
            BinaryOp::Le if !signed => {
                self.record_lt_u(b, a);
                if let Some(c) = bc
                    && let Some(k) = c.checked_add(1)
                {
                    self.record_u_ge_const(a, k);
                }
                if let Some(c) = ac
                    && c > 0
                {
                    self.refine(b, SemanticFacts::unsigned_range(0, c - 1));
                }
            }
            BinaryOp::Lt if !signed => {
                if let Some(c) = bc {
                    self.record_u_ge_const(a, c);
                }
                if let Some(c) = ac {
                    self.refine(b, SemanticFacts::unsigned_range(0, c));
                }
            }
            BinaryOp::Gt if !signed => {
                if let Some(c) = ac {
                    self.record_u_ge_const(b, c);
                }
                if let Some(c) = bc {
                    self.refine(a, SemanticFacts::unsigned_range(0, c));
                }
            }
            _ => {}
        }
    }

    /// Incrementally absorb one block-internal instruction (`Assume` / `BoundsCheck`) during
    /// forward scanning within a block.
    #[inline]
    pub fn step_inst(&mut self, func: &Function, vals: &[SemanticVal], inst_v: ValueId) {
        if !inst_v.is_valid() || inst_v.index() >= func.num_insts() {
            return;
        }
        let rec = func.inst(inst_v);
        if rec.is_dead() {
            return;
        }
        match rec.op {
            Opcode::Assume if !kfrc_cfg_ir::PassEnv::get().is_disabled("assume_dom_bce") => {
                self.ingest_true_cond_with_vals(func, vals, ValueId(rec.a), true);
            }
            Opcode::BoundsCheck => {
                self.record_bounds_check_with_vals(func, vals, ValueId(rec.a), ValueId(rec.b));
            }
            _ => {}
        }
    }
}

/// Dominator-tree relational table built in one O(B) preorder pass.
#[derive(Clone, Debug)]
pub struct DomRelationTable {
    /// Entry-of-block relational facts indexed by `BlockId`.
    pub entry: Vec<BlockRelations>,
    /// Exit-of-block relational facts (includes `Assume` and `BoundsCheck` within the block).
    pub exit: Vec<BlockRelations>,
}

impl DomRelationTable {
    /// Fast-path skip heuristic: single-block tiny functions have no dominating branch/switch edges.
    #[inline]
    pub fn should_skip(func: &Function) -> bool {
        func.blocks.len() <= 1 && func.num_insts() <= 24
    }

    pub fn build(func: &Function, dom: &DomTree) -> Self {
        Self::build_with_vals(func, dom, &[])
    }

    pub fn build_with_vals(func: &Function, dom: &DomTree, vals: &[SemanticVal]) -> Self {
        let nb = func.blocks.len();
        let preds = func.predecessors();
        let mut entry = vec![BlockRelations::default(); nb];
        let mut exit = vec![BlockRelations::default(); nb];

        for &bb in &dom.rpo {
            let bi = bb.index();
            let mut rel = if bi == 0 {
                BlockRelations::default()
            } else {
                let idom = dom.idom[bi];
                if idom.is_valid() {
                    exit[idom.index()].clone()
                } else {
                    BlockRelations::default()
                }
            };
            // Edge refinement when `bb` has a single unique reachable predecessor `p`
            // (deduplicating parallel edges from multi-case `Switch` arms targeting `bb`).
            let mut single_pred: Option<BlockId> = None;
            let mut pred_count = 0usize;
            for &p in &preds[bi] {
                if dom.rpo_pos[p.index()] != u32::MAX && single_pred != Some(p) {
                    single_pred = Some(p);
                    pred_count += 1;
                    if pred_count > 1 {
                        break;
                    }
                }
            }
            if pred_count == 1
                && let Some(p) = single_pred
            {
                match &func.blocks[p.index()].term {
                    Terminator::Branch {
                        cond,
                        then_target,
                        else_target,
                    } if then_target.block != else_target.block => {
                        if then_target.block == bb {
                            rel.ingest_true_cond_with_vals(func, vals, *cond, false);
                        } else if else_target.block == bb {
                            rel.ingest_false_cond_with_vals(func, vals, *cond);
                        }
                    }
                    Terminator::Switch {
                        discriminant,
                        cases,
                        otherwise,
                    } => {
                        let matching: Vec<u64> = cases
                            .iter()
                            .filter(|(_, t)| t.block == bb)
                            .map(|(v, _)| *v)
                            .collect();
                        if otherwise.block != bb {
                            rel.record_switch_arm(*discriminant, &matching);
                        } else if matching.is_empty() {
                            rel.record_switch_otherwise(*discriminant, cases);
                        }
                    }
                    _ => {}
                }
            }
            entry[bi] = rel.clone();

            // Ingest block-internal `Assume(cond)` and `BoundsCheck(idx, len)` for dominated children.
            for &v in &func.blocks[bi].insts {
                rel.step_inst(func, vals, v);
            }
            exit[bi] = rel;
        }

        Self { entry, exit }
    }
}

/// Unified read-only query view combining global `SemanticVal` facts and `DomRelationTable`
/// (or a block-local streaming `BlockRelations`).
pub struct SemanticQuery<'a> {
    pub func: &'a Function,
    pub vals: &'a [SemanticVal],
    pub dom_rel: Option<&'a DomRelationTable>,
    pub active_rel: Option<&'a BlockRelations>,
}

impl<'a> SemanticQuery<'a> {
    #[inline]
    pub const fn new(
        func: &'a Function,
        vals: &'a [SemanticVal],
        dom_rel: Option<&'a DomRelationTable>,
    ) -> Self {
        Self {
            func,
            vals,
            dom_rel,
            active_rel: None,
        }
    }

    #[inline]
    pub const fn with_block_rel(
        func: &'a Function,
        vals: &'a [SemanticVal],
        active_rel: Option<&'a BlockRelations>,
    ) -> Self {
        Self {
            func,
            vals,
            dom_rel: None,
            active_rel,
        }
    }

    #[inline]
    fn rel_at(&self, at_block: Option<BlockId>) -> Option<&'a BlockRelations> {
        if let Some(r) = self.active_rel {
            return Some(r);
        }
        if let (Some(bb), Some(dr)) = (at_block, self.dom_rel)
            && bb.index() < dr.entry.len()
        {
            return Some(&dr.entry[bb.index()]);
        }
        None
    }

    /// Derive base `SemanticFacts` for `v` via the single-point [`value_facts`] helper.
    #[inline]
    fn base_facts(&self, v: ValueId) -> SemanticFacts {
        value_facts(self.func, self.vals, v)
    }

    /// Combined `SemanticFacts` for `v` at `at_block` (merging global lattice + dominator path facts).
    pub fn val_facts(&self, v: ValueId, at_block: Option<BlockId>) -> SemanticFacts {
        let mut base = self.base_facts(v);
        if let Some(rel) = self.rel_at(at_block) {
            if let Some((_, rf)) = rel.refined.iter().find(|&&(k, _)| k == v)
                && let Some(m) = base.meet(*rf)
            {
                base = m;
            }
            let cv = rel.canonical_var(self.func, v);
            if cv != v {
                let cf = self.base_facts(cv);
                if let Some(m) = base.meet(cf) {
                    base = m;
                }
                if let Some((_, rf)) = rel.refined.iter().find(|&&(k, _)| k == cv)
                    && let Some(m) = base.meet(*rf)
                {
                    base = m;
                }
            }
        }
        base
    }

    #[inline]
    pub fn active_variant_mask(&self, v: ValueId, at_block: Option<BlockId>) -> u64 {
        self.val_facts(v, at_block).variant_mask
    }

    #[inline]
    pub fn known_single_variant(&self, v: ValueId, at_block: Option<BlockId>) -> Option<u32> {
        self.val_facts(v, at_block).as_single_variant()
    }

    #[inline]
    pub fn is_mask_redundant(&self, v: ValueId, mask: u64, at_block: Option<BlockId>) -> bool {
        self.val_facts(v, at_block).is_mask_redundant(mask)
    }

    #[inline]
    pub fn known_ordering_non_none(&self, v: ValueId, at_block: Option<BlockId>) -> bool {
        self.val_facts(v, at_block).is_ordering_non_none()
    }

    #[inline]
    pub fn may_equal_const(&self, v: ValueId, k: u64, at_block: Option<BlockId>) -> bool {
        if let Some(rel) = self.rel_at(at_block) {
            if rel.is_not_eq_const(v, k) {
                return false;
            }
            let cv = rel.canonical_var(self.func, v);
            if cv != v && rel.is_not_eq_const(cv, k) {
                return false;
            }
            // A strict unsigned bound excludes both endpoints even if
            // neither operand is constant: x < y implies x != MAX, y != 0.
            if !rel.lt_u.is_empty()
                && k & k.wrapping_add(1) == 0
                && let TypeShape::Int { width, signed: false } = self.func.types.shape(self.func.ty(v))
                && width.bits(64) <= 64
            {
                let bits = width.bits(64);
                let max = u64::MAX >> (64 - bits);
                let same_width = |other| matches!(self.func.types.shape(self.func.ty(other)),
                    TypeShape::Int { width, signed: false } if width.bits(64) == bits);
                if rel.lt_u.iter().any(|&(x, y)| {
                    (k == max && x == v && same_width(y)) || (k == 0 && y == v && same_width(x))
                }) {
                    return false;
                }
            }
        }
        !self.val_facts(v, at_block).excludes_const(k)
    }

    /// True if unsigned `v >= k` is provable at `at_block` via 5D facts, `u_ge_const`,
    /// `not_eq_consts(v, 0)`, dominating `known_cmps`, or unsigned `Sub(a, C)` chains.
    pub fn proves_u_ge_const(&self, v: ValueId, k: u64, at_block: Option<BlockId>) -> bool {
        self.proves_u_ge_const_depth(v, k, at_block, 6)
    }

    fn proves_u_ge_const_depth(
        &self,
        v: ValueId,
        k: u64,
        at_block: Option<BlockId>,
        depth: u8,
    ) -> bool {
        if k == 0 {
            return true;
        }
        if k == 1 && !self.may_equal_const(v, 0, at_block) {
            return true;
        }
        let vf = self.val_facts(v, at_block);
        if vf.umin >= k {
            return true;
        }
        if let Some(rel) = self.rel_at(at_block) {
            let cv = rel.canonical_var(self.func, v);
            if rel
                .u_ge_const
                .iter()
                .any(|&(lv, m)| (lv == v || lv == cv) && m >= k)
            {
                return true;
            }
            for &(kop, ks, ka, kb) in &rel.known_cmps {
                if ks {
                    continue;
                }
                if ka == v
                    && let Some(c) = const_u64_with_vals(self.func, self.vals, kb)
                {
                    match kop {
                        BinaryOp::Ge | BinaryOp::Eq if c >= k => return true,
                        BinaryOp::Gt if c.saturating_add(1) >= k => return true,
                        BinaryOp::Ne if c == 0 && k == 1 => return true,
                        _ => {}
                    }
                }
                if kb == v
                    && let Some(c) = const_u64_with_vals(self.func, self.vals, ka)
                {
                    match kop {
                        BinaryOp::Le | BinaryOp::Eq if c >= k => return true,
                        BinaryOp::Lt if c.saturating_add(1) >= k => return true,
                        BinaryOp::Ne if c == 0 && k == 1 => return true,
                        _ => {}
                    }
                }
            }
        }
        if depth > 0
            && !kfrc_cfg_ir::PassEnv::get().is_disabled("sub_const_dom_range")
            && v.is_valid()
            && v.index() < self.func.num_insts()
        {
            let rec = self.func.inst(v);
            match rec.op {
                Opcode::Copy => {
                    return self.proves_u_ge_const_depth(ValueId(rec.a), k, at_block, depth - 1);
                }
                Opcode::BinOp
                    if !rec.is_signed()
                        && matches!(
                            decode_binop(rec.aux),
                            BinaryOp::Sub | BinaryOp::SubUnchecked
                        ) =>
                {
                    if let Some((bits, false)) = self.func.scalar_int_info(self.func.ty(v))
                        && let Some(c) = const_u64_with_vals(self.func, self.vals, ValueId(rec.b))
                        && let Some(need) = k.checked_add(c)
                    {
                        let type_max = if bits >= 64 {
                            u64::MAX
                        } else {
                            (1u64 << bits) - 1
                        };
                        if need <= type_max
                            && self.proves_u_ge_const_depth(
                                ValueId(rec.a),
                                need,
                                at_block,
                                depth - 1,
                            )
                        {
                            return true;
                        }
                    }
                }
                _ => {}
            }
        }
        false
    }

    /// Derive a tight unsigned upper bound for `v` at `at_block`, walking through `Shr`, `Rem`,
    /// `BitAnd`, zero-extending `Cast(IntToInt)`, and `Copy` up to `depth` levels.
    pub fn max_u_of(&self, v: ValueId, at_block: Option<BlockId>, depth: u8) -> Option<u64> {
        if !v.is_valid()
            || v.index() >= self.func.num_insts()
            || matches!(self.func.types.shape(self.func.ty(v)), TypeShape::Float { .. })
        {
            return None;
        }
        if let Some(c) = const_u64_with_vals(self.func, self.vals, v) {
            return Some(c);
        }
        let vf = self.val_facts(v, at_block);
        let mut best = (vf.umax < u64::MAX).then_some(vf.umax);
        if let Some((bits, false)) = self.func.scalar_int_info(self.func.ty(v))
            && bits < 64
        {
            let type_max = (1u64 << bits) - 1;
            best = Some(best.map_or(type_max, |b| b.min(type_max)));
        }
        if let Some(rel) = self.rel_at(at_block) {
            for &(kop, ks, ka, kb) in &rel.known_cmps {
                if ks {
                    continue;
                }
                if ka == v
                    && let Some(c) = const_u64_with_vals(self.func, self.vals, kb)
                {
                    let bound = match kop {
                        BinaryOp::Lt => c.checked_sub(1),
                        BinaryOp::Le | BinaryOp::Eq => Some(c),
                        _ => None,
                    };
                    if let Some(b) = bound {
                        best = Some(best.map_or(b, |prev| prev.min(b)));
                    }
                } else if kb == v
                    && let Some(c) = const_u64_with_vals(self.func, self.vals, ka)
                {
                    let bound = match kop {
                        BinaryOp::Gt => c.checked_sub(1),
                        BinaryOp::Ge | BinaryOp::Eq => Some(c),
                        _ => None,
                    };
                    if let Some(b) = bound {
                        best = Some(best.map_or(b, |prev| prev.min(b)));
                    }
                }
            }
        }
        if depth > 0 {
            let rec = self.func.inst(v);
            match rec.op {
                Opcode::BinOp => {
                    let op = decode_binop(rec.aux);
                    if matches!(op, BinaryOp::Shr | BinaryOp::ShrUnchecked)
                        && !rec.is_signed()
                        && let Some(sh) = const_u64_with_vals(self.func, self.vals, ValueId(rec.b))
                        && let Some(sh) = crate::util::scalar_shift_count(self.func, ValueId(rec.a), sh)
                        && let Some(am) = self.max_u_of(ValueId(rec.a), at_block, depth - 1)
                    {
                        let shifted = am >> (sh as u32);
                        best = Some(best.map_or(shifted, |prev| prev.min(shifted)));
                    } else if op == BinaryOp::Rem
                        && !rec.is_signed()
                        && let Some(k) = const_u64_with_vals(self.func, self.vals, ValueId(rec.b))
                        && k > 0
                    {
                        let rmax = k - 1;
                        best = Some(best.map_or(rmax, |prev| prev.min(rmax)));
                    } else if op == BinaryOp::BitAnd {
                        if let Some(m) = const_u64_with_vals(self.func, self.vals, ValueId(rec.b)) {
                            let am = self
                                .max_u_of(ValueId(rec.a), at_block, depth - 1)
                                .unwrap_or(u64::MAX);
                            let b = am.min(m);
                            best = Some(best.map_or(b, |prev| prev.min(b)));
                        } else if let Some(m) =
                            const_u64_with_vals(self.func, self.vals, ValueId(rec.a))
                        {
                            let bm = self
                                .max_u_of(ValueId(rec.b), at_block, depth - 1)
                                .unwrap_or(u64::MAX);
                            let b = bm.min(m);
                            best = Some(best.map_or(b, |prev| prev.min(b)));
                        }
                    }
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::IntToInt => {
                    let src = ValueId(rec.a);
                    if let (Some((sb, false)), Some((db, false))) = (
                        self.func.scalar_int_info(self.func.ty(src)),
                        self.func.scalar_int_info(self.func.ty(v)),
                    ) && sb <= db
                        && let Some(sm) = self.max_u_of(src, at_block, depth - 1)
                    {
                        best = Some(best.map_or(sm, |prev| prev.min(sm)));
                    }
                }
                Opcode::Copy => {
                    if let Some(sm) = self.max_u_of(ValueId(rec.a), at_block, depth - 1) {
                        best = Some(best.map_or(sm, |prev| prev.min(sm)));
                    }
                }
                _ => {}
            }
        }
        best
    }

    /// Single comparison-folding engine combining 5D `SemanticFacts`, dominator-path `known_cmps`
    /// (`difference_zero_test`, direct/swapped implication, constant bound tightening, 64-bit
    /// unsigned offset-implied BCE), `not_eq_consts`, and `max_u_of`. Never folds floats.
    pub fn eval_cmp(
        &self,
        op: BinaryOp,
        signed: bool,
        lhs: ValueId,
        rhs: ValueId,
        at_block: Option<BlockId>,
    ) -> Option<bool> {
        if !lhs.is_valid()
            || !rhs.is_valid()
            || lhs.index() >= self.func.num_insts()
            || rhs.index() >= self.func.num_insts()
            || matches!(self.func.types.shape(self.func.ty(lhs)), TypeShape::Float { .. })
            || matches!(self.func.types.shape(self.func.ty(rhs)), TypeShape::Float { .. })
        {
            return None;
        }
        let is_signed = signed;
        let rel = self.rel_at(at_block);
        let a_const = const_u64_with_vals(self.func, self.vals, lhs);
        let b_const = const_u64_with_vals(self.func, self.vals, rhs);

        // 1. Direct `not_eq_const` checks (including `x != 0 => x >= 1, x > 0` for unsigned).
        if let Some(r) = rel
            && !r.not_eq_consts.is_empty()
        {
            if let Some(d) = b_const {
                if r.is_not_eq_const(lhs, d)
                    && let Some(res) = cmp_implies(BinaryOp::Ne, op)
                {
                    return Some(res);
                }
                if !is_signed && r.is_not_eq_const(lhs, 0) {
                    if d == 1
                        && let Some(res) = cmp_implies(BinaryOp::Ge, op)
                    {
                        return Some(res);
                    }
                    if d == 0
                        && let Some(res) = cmp_implies(BinaryOp::Gt, op)
                    {
                        return Some(res);
                    }
                }
            } else if let Some(d) = a_const {
                let swapped = swap_cmp_op(op);
                if r.is_not_eq_const(rhs, d)
                    && let Some(res) = cmp_implies(BinaryOp::Ne, swapped)
                {
                    return Some(res);
                }
                if !is_signed && r.is_not_eq_const(rhs, 0) {
                    if d == 1
                        && let Some(res) = cmp_implies(BinaryOp::Ge, swapped)
                    {
                        return Some(res);
                    }
                    if d == 0
                        && let Some(res) = cmp_implies(BinaryOp::Gt, swapped)
                    {
                        return Some(res);
                    }
                }
            }
        }

        // 2. Unsigned upper-bound propagation through `Shr`, `BitAnd`, `Rem`, `Cast(IntToInt)`.
        if !is_signed {
            if let Some(d) = b_const
                && let Some(a_max) = self.max_u_of(lhs, at_block, 3)
            {
                if a_max < d
                    && let Some(res) = cmp_implies(BinaryOp::Lt, op)
                {
                    return Some(res);
                }
                if a_max == d
                    && let Some(res) = cmp_implies(BinaryOp::Le, op)
                {
                    return Some(res);
                }
            } else if let Some(d) = a_const
                && let Some(b_max) = self.max_u_of(rhs, at_block, 3)
            {
                let swapped = swap_cmp_op(op);
                if b_max < d
                    && let Some(res) = cmp_implies(BinaryOp::Lt, swapped)
                {
                    return Some(res);
                }
                if b_max == d
                    && let Some(res) = cmp_implies(BinaryOp::Le, swapped)
                {
                    return Some(res);
                }
            }
            // 2b. Unsigned lower-bound propagation (including through `Sub(x, C)` chains).
            if !kfrc_cfg_ir::PassEnv::get().is_disabled("sub_const_dom_range")
                && self
                    .func
                    .scalar_int_info(self.func.ty(lhs))
                    .is_some_and(|(_, s)| !s)
            {
                if let Some(d) = b_const {
                    if d < u64::MAX
                        && self.proves_u_ge_const(lhs, d + 1, at_block)
                        && let Some(res) = cmp_implies(BinaryOp::Gt, op)
                    {
                        return Some(res);
                    }
                    if d > 0
                        && self.proves_u_ge_const(lhs, d, at_block)
                        && let Some(res) = cmp_implies(BinaryOp::Ge, op)
                    {
                        return Some(res);
                    }
                } else if let Some(d) = a_const {
                    let swapped = swap_cmp_op(op);
                    if d < u64::MAX
                        && self.proves_u_ge_const(rhs, d + 1, at_block)
                        && let Some(res) = cmp_implies(BinaryOp::Gt, swapped)
                    {
                        return Some(res);
                    }
                    if d > 0
                        && self.proves_u_ge_const(rhs, d, at_block)
                        && let Some(res) = cmp_implies(BinaryOp::Ge, swapped)
                    {
                        return Some(res);
                    }
                }
            }
        }

        // 3. Dominating `known_cmps` (difference-zero test, direct/swapped implication,
        //    constant bound tightening, and 64-bit unsigned offset-implied BCE).
        if let Some(r) = rel
            && !r.known_cmps.is_empty()
        {
            if let Some(c) = b_const
                && let Some((x, y, want_equal)) =
                    difference_zero_test(self.func, lhs, op, is_signed, c)
            {
                for &(known, _, kl, kr) in &r.known_cmps {
                    if ((kl == x && kr == y) || (kl == y && kr == x))
                        && let Some(equal) = cmp_implies(known, BinaryOp::Eq)
                    {
                        return Some(equal == want_equal);
                    }
                }
            }

            for &(kop, ks, ka, kb) in &r.known_cmps {
                if ks != is_signed {
                    continue;
                }
                if ka == lhs && kb == rhs {
                    if let Some(res) = cmp_implies(kop, op) {
                        return Some(res);
                    }
                } else if ka == rhs && kb == lhs {
                    if let Some(res) = cmp_implies(swap_cmp_op(kop), op) {
                        return Some(res);
                    }
                } else if !is_signed
                    && ka == lhs
                    && let (Some(c), Some(d)) =
                        (const_u64_with_vals(self.func, self.vals, kb), b_const)
                {
                    if let Some(res) = unsigned_const_bound_implies(kop, c, op, d) {
                        return Some(res);
                    }
                } else if !is_signed
                    && kb == lhs
                    && let (Some(c), Some(d)) =
                        (const_u64_with_vals(self.func, self.vals, ka), b_const)
                    && let Some(res) = unsigned_const_bound_implies(swap_cmp_op(kop), c, op, d)
                {
                    return Some(res);
                }
            }

            if !is_signed && self.func.scalar_int_info(self.func.ty(lhs)) == Some((64, false)) {
                let (a_base, a_off) = split_add_const(self.func, self.vals, lhs);
                let (b_base, b_off) = split_add_const(self.func, self.vals, rhs);

                for &(kop, ks, ka, kb) in &r.known_cmps {
                    if ks {
                        continue;
                    }
                    let (norm_op, lo_v, hi_v) = match kop {
                        BinaryOp::Lt | BinaryOp::Le => (kop, ka, kb),
                        BinaryOp::Gt => (BinaryOp::Lt, kb, ka),
                        BinaryOp::Ge => (BinaryOp::Le, kb, ka),
                        _ => continue,
                    };

                    // Case A: `i < len` => `i + 1 <= len` and `i + 1 > i`.
                    if norm_op == BinaryOp::Lt {
                        if a_base == lo_v && a_off == 1 && rhs == hi_v {
                            if let Some(res) = cmp_implies(BinaryOp::Le, op) {
                                return Some(res);
                            }
                        } else if b_base == lo_v && b_off == 1 && lhs == hi_v {
                            if let Some(res) = cmp_implies(BinaryOp::Ge, op) {
                                return Some(res);
                            }
                        } else if a_base == lo_v && a_off == 1 && rhs == lo_v {
                            if let Some(res) = cmp_implies(BinaryOp::Gt, op) {
                                return Some(res);
                            }
                        } else if b_base == lo_v
                            && b_off == 1
                            && lhs == lo_v
                            && let Some(res) = cmp_implies(BinaryOp::Lt, op)
                        {
                            return Some(res);
                        }
                    }

                    // Case B: `i < len - K` (or `<=`) with `len >= K` => `i + k < len` (`k <= K`).
                    if let Some((len_v, big_k)) = split_sub_const(self.func, self.vals, hi_v)
                        && self.proves_u_ge_const(len_v, big_k, at_block)
                    {
                        let strict_max = if norm_op == BinaryOp::Lt {
                            big_k
                        } else {
                            big_k.saturating_sub(1)
                        };
                        let le_max = if norm_op == BinaryOp::Lt {
                            big_k.saturating_add(1)
                        } else {
                            big_k
                        };
                        if a_base == lo_v && rhs == len_v {
                            if a_off <= strict_max && (norm_op == BinaryOp::Lt || big_k > 0) {
                                if let Some(res) = cmp_implies(BinaryOp::Lt, op) {
                                    return Some(res);
                                }
                            } else if a_off <= le_max
                                && let Some(res) = cmp_implies(BinaryOp::Le, op)
                            {
                                return Some(res);
                            }
                        } else if b_base == lo_v && lhs == len_v {
                            if b_off <= strict_max && (norm_op == BinaryOp::Lt || big_k > 0) {
                                if let Some(res) = cmp_implies(BinaryOp::Gt, op) {
                                    return Some(res);
                                }
                            } else if b_off <= le_max
                                && let Some(res) = cmp_implies(BinaryOp::Ge, op)
                            {
                                return Some(res);
                            }
                        }
                    }

                    // Case C: `i + K < len` (or `<=`) without wrap => `i + k < len` (`0 <= k <= K`).
                    let (lo_base, lo_off) = split_add_const(self.func, self.vals, lo_v);
                    if lo_off > 0 && lo_off <= (i64::MAX as u64) {
                        let lo_rec = self.func.inst(lo_v);
                        let no_wrap = (lo_rec.op == Opcode::BinOp
                            && decode_binop(lo_rec.aux) == BinaryOp::AddUnchecked)
                            || (self.val_facts(hi_v, at_block).umax <= i64::MAX as u64
                                && r.known_cmps.iter().any(|&(k2, s2, a2, b2)| {
                                    !s2 && ((k2 == BinaryOp::Lt && a2 == lo_base && b2 == hi_v)
                                        || (k2 == BinaryOp::Gt && a2 == hi_v && b2 == lo_base))
                                }));
                        if no_wrap {
                            if a_base == lo_base && rhs == hi_v && a_off <= lo_off {
                                let implied = if norm_op == BinaryOp::Lt || a_off < lo_off {
                                    BinaryOp::Lt
                                } else {
                                    BinaryOp::Le
                                };
                                if let Some(res) = cmp_implies(implied, op) {
                                    return Some(res);
                                }
                            } else if b_base == lo_base && lhs == hi_v && b_off <= lo_off {
                                let implied = if norm_op == BinaryOp::Lt || b_off < lo_off {
                                    BinaryOp::Gt
                                } else {
                                    BinaryOp::Ge
                                };
                                if let Some(res) = cmp_implies(implied, op) {
                                    return Some(res);
                                }
                            }
                        }
                    }
                }
            }
        }

        // 4. Unified 5D `SemanticFacts` & canonical-var scalar integer comparison folding.
        let (bits, _ty_signed) = self
            .func
            .scalar_int_info(self.func.ty(lhs))
            .filter(|&(b, _)| b > 0 && b <= 64)?;
        let cl = rel.map_or(lhs, |r| r.canonical_var(self.func, lhs));
        let cr = rel.map_or(rhs, |r| r.canonical_var(self.func, rhs));
        if cl == cr {
            return match op {
                BinaryOp::Eq | BinaryOp::Le | BinaryOp::Ge => Some(true),
                BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Gt => Some(false),
                _ => None,
            };
        }

        let fa = self.val_facts(lhs, at_block);
        let fb = self.val_facts(rhs, at_block);
        let mask = if bits == 64 {
            u64::MAX
        } else {
            (1u64 << bits) - 1
        };

        match op {
            BinaryOp::Eq | BinaryOp::Ne => {
                let is_eq = op == BinaryOp::Eq;
                if let (Some(a), Some(b)) = (fa.as_const(), fb.as_const()) {
                    return Some(((a & mask) == (b & mask)) == is_eq);
                }
                if let Some(rc) = fb.as_const()
                    && !self.may_equal_const(lhs, rc & mask, at_block)
                {
                    return Some(!is_eq);
                }
                if let Some(lc) = fa.as_const()
                    && !self.may_equal_const(rhs, lc & mask, at_block)
                {
                    return Some(!is_eq);
                }
                if ((fa.known_zero & fb.known_one) | (fa.known_one & fb.known_zero)) & mask != 0 {
                    return Some(!is_eq);
                }
                if fa.umax <= mask && fb.umax <= mask && (fa.umax < fb.umin || fb.umax < fa.umin) {
                    return Some(!is_eq);
                }
                if is_signed {
                    let (a_lo, a_hi) = fa.signed_bounds(bits);
                    let (b_lo, b_hi) = fb.signed_bounds(bits);
                    if a_hi < b_lo || b_hi < a_lo {
                        return Some(!is_eq);
                    }
                }
                None
            }
            BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
                if !is_signed {
                    let u_in_width = fa.umax <= mask && fb.umax <= mask;
                    match op {
                        BinaryOp::Lt => {
                            if u_in_width && fa.umax < fb.umin {
                                Some(true)
                            } else if u_in_width && fa.umin >= fb.umax {
                                Some(false)
                            } else if rel.is_some_and(|r| {
                                r.lt_u.contains(&(lhs, rhs)) || r.lt_u.contains(&(cl, cr))
                            }) || self.provably_lt_u_mulhi(lhs, rhs, at_block, Some(bits))
                            {
                                Some(true)
                            } else {
                                None
                            }
                        }
                        BinaryOp::Le => {
                            if u_in_width && fa.umax <= fb.umin {
                                Some(true)
                            } else if u_in_width && fa.umin > fb.umax {
                                Some(false)
                            } else if self.provably_lt_u_mulhi(rhs, lhs, at_block, Some(bits)) {
                                Some(false)
                            } else {
                                None
                            }
                        }
                        BinaryOp::Gt => {
                            if u_in_width && fa.umin > fb.umax {
                                Some(true)
                            } else if u_in_width && fa.umax <= fb.umin {
                                Some(false)
                            } else if rel.is_some_and(|r| {
                                r.lt_u.contains(&(rhs, lhs)) || r.lt_u.contains(&(cr, cl))
                            }) || self.provably_lt_u_mulhi(rhs, lhs, at_block, Some(bits))
                            {
                                Some(true)
                            } else {
                                None
                            }
                        }
                        BinaryOp::Ge => {
                            if u_in_width && fa.umin >= fb.umax {
                                Some(true)
                            } else if u_in_width && fa.umax < fb.umin {
                                Some(false)
                            } else if self.provably_lt_u_mulhi(lhs, rhs, at_block, Some(bits)) {
                                Some(false)
                            } else {
                                None
                            }
                        }
                        _ => None,
                    }
                } else {
                    let (a_lo, a_hi) = fa.signed_bounds(bits);
                    let (b_lo, b_hi) = fb.signed_bounds(bits);
                    match op {
                        BinaryOp::Lt => {
                            if a_hi < b_lo {
                                Some(true)
                            } else if a_lo >= b_hi {
                                Some(false)
                            } else {
                                None
                            }
                        }
                        BinaryOp::Le => {
                            if a_hi <= b_lo {
                                Some(true)
                            } else if a_lo > b_hi {
                                Some(false)
                            } else {
                                None
                            }
                        }
                        BinaryOp::Gt => {
                            if a_lo > b_hi {
                                Some(true)
                            } else if a_hi <= b_lo {
                                Some(false)
                            } else {
                                None
                            }
                        }
                        BinaryOp::Ge => {
                            if a_lo >= b_hi {
                                Some(true)
                            } else if a_hi < b_lo {
                                Some(false)
                            } else {
                                None
                            }
                        }
                        _ => None,
                    }
                }
            }
            _ => None,
        }
    }

    /// True if `idx <u len` is provable at `at_block` via 5D ranges, `DomRelationTable`
    /// (`lt_u`, `u_ge_const`, `eq_vars` canonicalization), or `AddUnchecked` constant offsets.
    pub fn provably_lt_u(&self, idx: ValueId, len: ValueId, at_block: BlockId) -> bool {
        let fi = self.val_facts(idx, Some(at_block));
        let fl = self.val_facts(len, Some(at_block));
        if fi.umax < fl.umin {
            return true;
        }
        let Some(rel) = self.rel_at(Some(at_block)) else {
            return false;
        };
        let ci = rel.canonical_var(self.func, idx);
        let cl = rel.canonical_var(self.func, len);
        if rel.lt_u.contains(&(idx, len)) || rel.lt_u.contains(&(ci, cl)) {
            return true;
        }
        if rel
            .u_ge_const
            .iter()
            .any(|&(lv, k)| (lv == len || lv == cl) && fi.umax < k)
        {
            return true;
        }
        // If `AddUnchecked(base, Const(c))` (`nuw`) has `base_max + c < len_min`, or if `lt_u`
        // proves `AddUnchecked(idx, Const(c)) < len` (`c >= 1`, `nuw`), then `idx < len`!
        if idx.is_valid() && idx.index() < self.func.num_insts() {
            let irec = self.func.inst(idx);
            if !irec.is_dead()
                && irec.op == Opcode::BinOp
                && !irec.is_signed()
                && decode_binop(irec.aux) == BinaryOp::AddUnchecked
            {
                let a = ValueId(irec.a);
                let b = ValueId(irec.b);
                if let Some(c) = const_u64_with_vals(self.func, self.vals, b) {
                    let fa = self.val_facts(a, Some(at_block));
                    if let Some(sum_max) = fa.umax.checked_add(c)
                        && (sum_max < fl.umin
                            || rel
                                .u_ge_const
                                .iter()
                                .any(|&(lv, k)| (lv == len || lv == cl) && sum_max < k))
                    {
                        return true;
                    }
                }
            }
        }
        // Reverse `AddUnchecked`: if `lt_u` already proves `AddUnchecked(idx, c) <u len` (nuw),
        // then `idx <= AddUnchecked(idx, c) <u len`.
        for &(lt_lhs, lt_rhs) in &rel.lt_u {
            if (lt_rhs == len || lt_rhs == cl)
                && lt_lhs.is_valid()
                && lt_lhs.index() < self.func.num_insts()
            {
                let lrec = self.func.inst(lt_lhs);
                if !lrec.is_dead()
                    && lrec.op == Opcode::BinOp
                    && !lrec.is_signed()
                    && decode_binop(lrec.aux) == BinaryOp::AddUnchecked
                {
                    let la = ValueId(lrec.a);
                    let lb = ValueId(lrec.b);
                    let cla = rel.canonical_var(self.func, la);
                    let clb = rel.canonical_var(self.func, lb);
                    if la == idx || cla == ci || lb == idx || clb == ci {
                        return true;
                    }
                }
            }
        }
        if self.provably_lt_u_mulhi(idx, len, Some(at_block), None) {
            return true;
        }
        false
    }

    /// Wave 21 (`sem_mulhi_lt`): prove `((zext(x) * zext(b)) >> N) as uN <u len` (Lemire's
    /// fast bounded-random reduction `mulhi_u(x, b) < b <= len`).
    ///
    /// Soundness: for unsigned `x, b` of width `N` (`32` or `64`), widening zero-extended
    /// multiplication into `2N` bits cannot overflow (`(2^N - 1)^2 < 2^{2N}`). Thus
    /// `floor(x * b / 2^N) == 0` when `b == 0` and `floor(x * b / 2^N) <= b - 1 < b` when
    /// `b >= 1`. Therefore `mulhi_u(x, b) <u len` whenever:
    ///   - `b <u len` (holds even if `b == 0`, since `0 = b <u len`), OR
    ///   - `b == len` and `len >= 1`, OR
    ///   - `b == i + 1` (wrapping or unchecked) and `i <u len` (since `i <u len <= uN::MAX`
    ///     guarantees `1 <= i + 1 <= len` without wrap).
    fn provably_lt_u_mulhi(
        &self,
        idx: ValueId,
        len: ValueId,
        at_block: Option<BlockId>,
        cmp_bits: Option<u8>,
    ) -> bool {
        if kfrc_cfg_ir::PassEnv::get().is_disabled("sem_mulhi_lt") {
            return false;
        }
        let n_insts = self.func.num_insts();
        let unwrap_copy = |mut v: ValueId| -> ValueId {
            for _ in 0..4 {
                if !v.is_valid() || v.index() >= n_insts {
                    break;
                }
                let r = self.func.inst(v);
                if r.is_dead() {
                    break;
                }
                if r.op == Opcode::Copy {
                    v = ValueId(r.a);
                } else {
                    break;
                }
            }
            v
        };
        let idx = unwrap_copy(idx);
        if !idx.is_valid() || idx.index() >= n_insts {
            return false;
        }
        let Some((idx_bits, false)) = self.func.scalar_int_info(self.func.ty(idx)) else {
            return false;
        };
        if !matches!(idx_bits, 32 | 64) || cmp_bits.is_some_and(|b| b != idx_bits) {
            return false;
        }
        let wide_bits = idx_bits * 2;
        let irec = self.func.inst(idx);
        if irec.is_dead()
            || irec.op != Opcode::Cast
            || decode_cast(irec.aux) != CastKind::IntToInt
        {
            return false;
        }
        let shr_v = unwrap_copy(ValueId(irec.a));
        if !shr_v.is_valid() || shr_v.index() >= n_insts {
            return false;
        }
        let srec = self.func.inst(shr_v);
        if srec.is_dead()
            || srec.op != Opcode::BinOp
            || srec.is_signed()
            || !matches!(decode_binop(srec.aux), BinaryOp::Shr | BinaryOp::ShrUnchecked)
            || const_u64_with_vals(self.func, self.vals, ValueId(srec.b))
                != Some(u64::from(idx_bits))
        {
            return false;
        }
        let mul_root = unwrap_copy(ValueId(srec.a));
        let factor_bounded_by_len = |b: ValueId| -> bool {
            let b = unwrap_copy(b);
            if !b.is_valid() || b.index() >= n_insts {
                return false;
            }
            let fb = self.val_facts(b, at_block);
            let fl = self.val_facts(len, at_block);
            let rel = self.rel_at(at_block);
            let cb = rel.map_or(b, |r| r.canonical_var(self.func, b));
            let cl = rel.map_or(len, |r| r.canonical_var(self.func, len));
            // (1) `b <u len`
            if fb.umax < fl.umin
                || rel.is_some_and(|r| r.lt_u.contains(&(b, len)) || r.lt_u.contains(&(cb, cl)))
            {
                return true;
            }
            // (2) `b == len` and `len >= 1`
            if b == len || cb == cl {
                let len_nonzero = fl.umin >= 1
                    || rel.is_some_and(|r| {
                        r.u_ge_const
                            .iter()
                            .any(|&(lv, k)| (lv == len || lv == cl) && k >= 1)
                            || r.lt_u.iter().any(|&(_, lr)| lr == len || lr == cl)
                    });
                if len_nonzero {
                    return true;
                }
            }
            // (3) `b == i + 1` (Add / AddUnchecked) where `i <u len`
            let brec = self.func.inst(b);
            if !brec.is_dead()
                && brec.op == Opcode::BinOp
                && matches!(
                    decode_binop(brec.aux),
                    BinaryOp::Add | BinaryOp::AddUnchecked
                )
            {
                for (lhs_a, rhs_a) in [
                    (ValueId(brec.a), ValueId(brec.b)),
                    (ValueId(brec.b), ValueId(brec.a)),
                ] {
                    if const_u64_with_vals(self.func, self.vals, rhs_a) == Some(1) {
                        let i = unwrap_copy(lhs_a);
                        let fi = self.val_facts(i, at_block);
                        let ci = rel.map_or(i, |r| r.canonical_var(self.func, i));
                        if fi.umax < fl.umin
                            || rel.is_some_and(|r| {
                                r.lt_u.contains(&(i, len)) || r.lt_u.contains(&(ci, cl))
                            })
                        {
                            return true;
                        }
                    }
                }
            }
            false
        };
        let zext_u_operand = |v: ValueId| -> Option<ValueId> {
            let v = unwrap_copy(v);
            if !v.is_valid() || v.index() >= n_insts {
                return None;
            }
            let r = self.func.inst(v);
            if r.is_dead() || r.op != Opcode::Cast || decode_cast(r.aux) != CastKind::IntToInt {
                return None;
            }
            let src = unwrap_copy(ValueId(r.a));
            let (src_bits, false) = self.func.scalar_int_info(self.func.ty(src))? else {
                return None;
            };
            (src_bits <= idx_bits).then_some(src)
        };
        let mul_is_bounded = |mv: ValueId| -> bool {
            let mv = unwrap_copy(mv);
            if !mv.is_valid() || mv.index() >= n_insts {
                return false;
            }
            let mrec = self.func.inst(mv);
            if mrec.is_dead()
                || mrec.op != Opcode::BinOp
                || decode_binop(mrec.aux) != BinaryOp::Mul
            {
                return false;
            }
            let Some((mbits, _)) = self.func.scalar_int_info(self.func.ty(mv)) else {
                return false;
            };
            if mbits != wide_bits {
                return false;
            }
            let (Some(fa), Some(fb)) = (
                zext_u_operand(ValueId(mrec.a)),
                zext_u_operand(ValueId(mrec.b)),
            ) else {
                return false;
            };
            factor_bounded_by_len(fa) || factor_bounded_by_len(fb)
        };
        if mul_is_bounded(mul_root) {
            return true;
        }
        // Handle 1-2 level BlockParam phis from rejection-sampling loops (e.g. `fastrand::Rng::usize`):
        // every incoming non-self value must itself be a bounded widening `mul`.
        if mul_root.is_valid()
            && mul_root.index() < n_insts
            && self.func.inst(mul_root).op == Opcode::BlockParam
            && self.func.blocks.len() <= 128
        {
            let mut work = vec![mul_root];
            let mut seen = vec![mul_root];
            let mut checked_any_mul = false;
            while let Some(cur) = work.pop() {
                if seen.len() > 8 {
                    return false;
                }
                let crec = self.func.inst(cur);
                if crec.op == Opcode::BlockParam {
                    let target_bb = BlockId(crec.a);
                    let param_idx = crec.aux as usize;
                    let mut incoming_count = 0usize;
                    let mut bad = false;
                    for blk in &self.func.blocks {
                        blk.term.for_each_target(|t| {
                            if t.block == target_bb {
                                incoming_count += 1;
                                let args = self.func.edge_arg_slice(t.args);
                                if let Some(&arg) = args.get(param_idx) {
                                    let arg = unwrap_copy(arg);
                                    if !seen.contains(&arg) {
                                        seen.push(arg);
                                        work.push(arg);
                                    }
                                } else {
                                    bad = true;
                                }
                            }
                        });
                    }
                    if bad || incoming_count == 0 {
                        return false;
                    }
                } else if mul_is_bounded(cur) {
                    checked_any_mul = true;
                } else {
                    return false;
                }
            }
            return checked_any_mul;
        }
        false
    }

    /// Single source of truth for speculative load safety (`cfg_simplify` diamond `Select` and
    /// `loops` LICM): true ONLY if `load_v` in `bb` is both provably in-bounds (non-faulting)
    /// AND provably data-race-free under [`SpecLoadMode`]. NEVER speculates on `!Freeze` /
    /// `UnsafeCell` (`SHARED_UNKNOWN`), `infrequent()` cold blocks, retired slots, or slots
    /// initialized by `StorageLive` in `live_slots_in_arm`.
    pub fn is_speculatable_load(
        &self,
        bb: BlockId,
        load_v: ValueId,
        mode: SpecLoadMode<'_>,
    ) -> bool {
        self.can_move_load(bb, load_v, mode, &[])
    }

    pub(crate) fn can_move_load(
        &self,
        bb: BlockId,
        load_v: ValueId,
        mode: SpecLoadMode<'_>,
        marked_slots: &[bool],
    ) -> bool {
        if !load_v.is_valid()
            || load_v.index() >= self.func.num_insts()
            || bb.index() >= self.func.blocks.len()
        {
            return false;
        }
        let block = &self.func.blocks[bb.index()];
        if block.infrequent() {
            return false;
        }
        let rec = self.func.inst(load_v);
        if rec.is_dead() || rec.is_pinned() || rec.op != Opcode::Load {
            return false;
        }
        let load_sz = u64::from(kfrc_cfg_ir::summary::mem_access_bytes(
            self.func,
            self.func.ty(load_v),
        ));
        if load_sz == 0 {
            return true;
        }
        let (live_slots_in_arm, read_only_loop) = match mode {
            SpecLoadMode::BranchSelect { live_slots_in_arm } => (live_slots_in_arm, false),
            SpecLoadMode::ReadOnlyLoop { loop_is_read_only } => (&[][..], loop_is_read_only),
        };
        let alias_race_free = rec.alias.is_frozen_or_const()
            || (rec.alias.unique_index().is_some() && !rec.alias.is_escaped(block.escape_out));

        let mut cur = ValueId(rec.a);
        let mut off = u64::from(rec.aux);
        for _ in 0..8 {
            if !cur.is_valid() || cur.index() >= self.func.num_insts() {
                return false;
            }
            let pr = self.func.inst(cur);
            match pr.op {
                Opcode::Copy => cur = ValueId(pr.a),
                Opcode::Cast
                    if matches!(
                        decode_cast(pr.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    cur = ValueId(pr.a);
                }
                Opcode::FieldAddr => {
                    let Some(next_off) = off.checked_add(u64::from(pr.aux)) else {
                        return false;
                    };
                    off = next_off;
                    cur = ValueId(pr.a);
                }
                Opcode::SlotAddr => {
                    let sid = SlotId(pr.aux);
                    if sid.index() >= self.func.slots.len()
                        || self.func.is_slot_retired(sid)
                        || live_slots_in_arm.contains(&sid)
                        // A slot's size proves bounds, not that it is live at
                        // the preheader. Require an available read instead.
                        || marked_slots.get(sid.index()).copied().unwrap_or(false)
                    {
                        return false;
                    }
                    let slot = &self.func.slots[sid.index()];
                    let in_bounds = off
                        .checked_add(load_sz)
                        .is_some_and(|end| end <= u64::from(slot.size));
                    if !in_bounds {
                        return false;
                    }
                    if alias_race_free || !slot.alias.is_escaped(block.escape_out) {
                        return true;
                    }
                    if !read_only_loop || self.func.types.is_unsafe_cell(slot.ty) {
                        return false;
                    }
                    if self.func.types.is_freeze_or_primitive(slot.ty) {
                        return true;
                    }
                    // A leaf function with zero external calls/asm can never share its local stack
                    // slot with another thread.
                    return !self.func.blocks.iter().any(|b| {
                        b.insts.iter().any(|&iv| {
                            let r = self.func.inst(iv);
                            !r.is_dead()
                                && matches!(
                                    r.op,
                                    Opcode::Call | Opcode::CallIndirect | Opcode::InlineAsm
                                )
                        })
                    });
                }
                Opcode::Param => {
                    let pi = pr.aux as usize;
                    let Some(end) = off.checked_add(load_sz) else {
                        return false;
                    };
                    let pty = self.func.ty(cur);
                    let deref_arg = self.func.deref_args.get(pi).copied().unwrap_or(0);
                    let deref_ok = end <= u64::from(deref_arg)
                        || {
                            let f = self.val_facts(cur, Some(bb));
                            f.non_null && end <= u64::from(f.deref_bytes)
                        }
                        || (matches!(
                            self.func.types.shape(pty),
                            TypeShape::Reference {
                                mutability: Mutability::Not,
                                ..
                            }
                        ) && end <= u64::from(self.func.types.ref_deref_bytes(pty)));
                    if !deref_ok {
                        return false;
                    }
                    let race_free = alias_race_free
                        || (pi < 63
                            && ((self.func.protected_unique_mask
                                | self.func.protected_frozen_mask)
                                & (1u64 << pi))
                                != 0);
                    if race_free {
                        return true;
                    }
                    if !read_only_loop {
                        return false;
                    }
                    return match self.func.types.shape(pty) {
                        TypeShape::Reference { pointee, .. } => {
                            !self.func.types.is_unsafe_cell(*pointee)
                                && self.func.types.is_freeze_or_primitive(*pointee)
                        }
                        _ => {
                            matches!(
                                self.func.abi.args.get(pi),
                                Some(kfrc_body::PassMode::Indirect { .. })
                            ) && !self.func.types.is_unsafe_cell(pty)
                        }
                    };
                }
                Opcode::SymbolAddr => {
                    if let Some(sym) = self.func.symbols.get(pr.aux as usize)
                        && let Some(obj) = self
                            .func
                            .data_objects
                            .iter()
                            .find(|o| o.symbol == *sym && !o.writable && !o.thread_local)
                    {
                        return off
                            .checked_add(load_sz)
                            .is_some_and(|end| end <= obj.bytes.len() as u64);
                    }
                    return false;
                }
                _ => {
                    if !alias_race_free {
                        return false;
                    }
                    let Some(end) = off.checked_add(load_sz) else {
                        return false;
                    };
                    let f = self.val_facts(cur, Some(bb));
                    if f.non_null && end <= u64::from(f.deref_bytes) {
                        return true;
                    }
                    let cty = self.func.ty(cur);
                    if rec.alias.is_frozen_or_const()
                        && matches!(
                            self.func.types.shape(cty),
                            TypeShape::Reference {
                                mutability: Mutability::Not,
                                ..
                            }
                        )
                        && end <= u64::from(self.func.types.ref_deref_bytes(cty))
                    {
                        return true;
                    }
                    return false;
                }
            }
        }
        false
    }
}

/// Recognize predicates equivalent to equality (or inequality) of a subtraction's operands.
fn difference_zero_test(
    func: &Function,
    diff: ValueId,
    op: BinaryOp,
    signed: bool,
    rhs: u64,
) -> Option<(ValueId, ValueId, bool)> {
    let rec = func.inst(diff);
    if rec.op != Opcode::BinOp
        || !matches!(decode_binop(rec.aux), BinaryOp::Sub | BinaryOp::SubUnchecked)
    {
        return None;
    }
    let ty = func.ty(diff);
    let x = ValueId(rec.a);
    let y = ValueId(rec.b);
    let TypeShape::Int {
        width,
        signed: ty_signed,
    } = func.types.shape(ty)
    else {
        return None;
    };
    // Stack promotion can expose a word-sized capacity (u64) alongside
    // a usize length. Equality requires identical bits, not identical TyIds.
    let compatible = |v| matches!(func.types.shape(func.ty(v)),
        TypeShape::Int { width: w, signed: s } if s == ty_signed && w.bits(64) == width.bits(64));
    if width.bits(64) > 64 || !compatible(x) || !compatible(y) {
        return None;
    }
    let unsigned = !signed && !ty_signed;
    let want_equal = match (op, rhs) {
        (BinaryOp::Eq, 0) => true,
        (BinaryOp::Ne, 0) => false,
        (BinaryOp::Le, 0) | (BinaryOp::Lt, 1) if unsigned => true,
        (BinaryOp::Gt, 0) | (BinaryOp::Ge, 1) if unsigned => false,
        _ => return None,
    };
    Some((x, y, want_equal))
}

pub(crate) fn invert_cmp_op(op: BinaryOp) -> Option<BinaryOp> {
    Some(match op {
        BinaryOp::Eq => BinaryOp::Ne,
        BinaryOp::Ne => BinaryOp::Eq,
        BinaryOp::Lt => BinaryOp::Ge,
        BinaryOp::Le => BinaryOp::Gt,
        BinaryOp::Gt => BinaryOp::Le,
        BinaryOp::Ge => BinaryOp::Lt,
        _ => return None,
    })
}

pub(crate) fn swap_cmp_op(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::Le => BinaryOp::Ge,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::Ge => BinaryOp::Le,
        other => other,
    }
}

pub(crate) fn cmp_implies(known: BinaryOp, query: BinaryOp) -> Option<bool> {
    match known {
        BinaryOp::Eq => Some(matches!(query, BinaryOp::Eq | BinaryOp::Le | BinaryOp::Ge)),
        BinaryOp::Ne => match query {
            BinaryOp::Ne => Some(true),
            BinaryOp::Eq => Some(false),
            _ => None,
        },
        BinaryOp::Lt => Some(matches!(query, BinaryOp::Lt | BinaryOp::Le | BinaryOp::Ne)),
        BinaryOp::Le => match query {
            BinaryOp::Le => Some(true),
            BinaryOp::Gt => Some(false),
            _ => None,
        },
        BinaryOp::Gt => Some(matches!(query, BinaryOp::Gt | BinaryOp::Ge | BinaryOp::Ne)),
        BinaryOp::Ge => match query {
            BinaryOp::Ge => Some(true),
            BinaryOp::Lt => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn unsigned_const_bound_implies(known: BinaryOp, c: u64, query: BinaryOp, d: u64) -> Option<bool> {
    match known {
        BinaryOp::Eq => Some(match query {
            BinaryOp::Eq => c == d,
            BinaryOp::Ne => c != d,
            BinaryOp::Lt => c < d,
            BinaryOp::Le => c <= d,
            BinaryOp::Gt => c > d,
            BinaryOp::Ge => c >= d,
            _ => return None,
        }),
        BinaryOp::Ne if c == d => cmp_implies(BinaryOp::Ne, query),
        BinaryOp::Ne if c == 0 && d == 1 => cmp_implies(BinaryOp::Ge, query),
        BinaryOp::Ne if c == 0 && d == 0 => cmp_implies(BinaryOp::Gt, query),
        BinaryOp::Lt if d >= c => cmp_implies(BinaryOp::Lt, query),
        BinaryOp::Le if d > c => cmp_implies(BinaryOp::Lt, query),
        BinaryOp::Le if d == c => cmp_implies(BinaryOp::Le, query),
        BinaryOp::Gt if d <= c => cmp_implies(BinaryOp::Gt, query),
        BinaryOp::Ge if d < c => cmp_implies(BinaryOp::Gt, query),
        BinaryOp::Ge if d == c => cmp_implies(BinaryOp::Ge, query),
        _ => None,
    }
}

fn split_add_const(func: &Function, vals: &[SemanticVal], v: ValueId) -> (ValueId, u64) {
    let rec = func.inst(v);
    if rec.op == Opcode::BinOp
        && matches!(decode_binop(rec.aux), BinaryOp::Add | BinaryOp::AddUnchecked)
    {
        if let Some(c) = const_u64_with_vals(func, vals, ValueId(rec.b)) {
            return (ValueId(rec.a), c);
        }
        if let Some(c) = const_u64_with_vals(func, vals, ValueId(rec.a)) {
            return (ValueId(rec.b), c);
        }
    }
    (v, 0)
}

fn split_sub_const(func: &Function, vals: &[SemanticVal], v: ValueId) -> Option<(ValueId, u64)> {
    let rec = func.inst(v);
    if rec.op == Opcode::BinOp
        && matches!(decode_binop(rec.aux), BinaryOp::Sub | BinaryOp::SubUnchecked)
        && let Some(c) = const_u64_with_vals(func, vals, ValueId(rec.b))
    {
        return Some((ValueId(rec.a), c));
    }
    None
}
