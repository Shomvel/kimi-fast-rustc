//! Dominator-scoped relation table (`DomRelationTable`) and unified `SemanticQuery`.
//!
//! Aggregates facts from `Branch(cond)` edges, `Switch(disc)` arms (including multi-case ranges
//! and `otherwise` small-niche exclusions), `Opcode::Assume(cond)`, and executed
//! `BoundsCheck(idx, len)` instructions in a single preorder dominator-tree walk, exposing a
//! uniform read-only query interface for `reduce`, `cfg_simplify`, `licm_bce`, `loops`, `scev`,
//! and `memcpyopt`.

use kfrc_body::{BinaryOp, CastKind, Mutability, TypeOracle, TypeShape};
use kfrc_cfg_ir::ir::{
    BlockId, DomTree, Function, JumpTarget, Opcode, SlotId, Terminator, ValueFact, ValueId,
    decode_binop, decode_cast,
};

use super::facts::{SemanticFacts, SemanticVal};
use super::seed_value_facts;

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
            Opcode::Assume => {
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

    /// Derive base `SemanticFacts` for `v` from `self.vals` if present, or fall back to
    /// `seed_value_facts` + `Function::fact` + `Opcode::Const` when `self.vals` is empty/unpopulated.
    fn base_facts(&self, v: ValueId) -> SemanticFacts {
        if !v.is_valid() || v.index() >= self.func.num_insts() {
            return SemanticFacts::UNCONSTRAINED;
        }
        if v.index() < self.vals.len() {
            return self.vals[v.index()].facts();
        }
        let width_mask = self
            .func
            .scalar_int_info(self.func.ty(v))
            .filter(|&(b, _)| b > 0 && b < 64)
            .map_or(u64::MAX, |(b, _)| (1u64 << b) - 1);
        let mut f = seed_value_facts(self.func, v).unwrap_or(SemanticFacts::UNCONSTRAINED);
        let ir_fact = match self.func.fact(v) {
            ValueFact::Const(c) => Some(SemanticFacts::constant(c & width_mask)),
            ValueFact::UnsignedRange { min, max } => Some(SemanticFacts::unsigned_range(min, max)),
            ValueFact::NonNull => Some(SemanticFacts::non_null_ref(1, 0)),
            ValueFact::KnownVariant(idx) => Some(SemanticFacts::variant(idx)),
            ValueFact::Unknown => None,
        };
        if let Some(irf) = ir_fact
            && let Some(m) = f.meet(irf)
        {
            f = m;
        }
        let rec = self.func.inst(v);
        if !rec.is_dead()
            && rec.op == Opcode::Const
            && let Some(kfrc_cfg_ir::ir::ConstData::Scalar(s)) =
                self.func.consts.get(rec.aux as usize)
        {
            let c = (*s as u64) & width_mask;
            let cf = SemanticFacts::constant(c);
            if let Some(m) = f.meet(cf) {
                f = m;
            } else {
                f = cf;
            }
        }
        f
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
        }
        !self.val_facts(v, at_block).excludes_const(k)
    }

    /// Evaluate a scalar integer comparison (`Eq`/`Ne`/`Lt`/`Le`/`Gt`/`Ge`) using unified 5D
    /// `SemanticFacts` + dominator-path relations. Never folds floating-point or >64-bit types.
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
        {
            return None;
        }
        let (bits, _ty_signed) = self
            .func
            .scalar_int_info(self.func.ty(lhs))
            .filter(|&(b, _)| b > 0 && b <= 64)?;
        let is_signed = signed;

        let rel = self.rel_at(at_block);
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
                            }) {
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
                            }) {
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
        false
    }

    /// Single source of truth for speculative load safety (`cfg_simplify` diamond Select &
    /// `loops` LICM): true ONLY if `load_v` in `bb` is both provably in-bounds (non-faulting)
    /// AND provably data-race-free (`Frozen`/`ReadOnlyConst`, unescaped local `StackSlot`,
    /// unescaped `Unique` / `protected_unique_mask` / `protected_frozen_mask`, or read-only
    /// `SymbolAddr` data object). NEVER speculates on `!Freeze`/`UnsafeCell` (`SHARED_UNKNOWN`)
    /// or `infrequent()` cold blocks or slots initialized by `StorageLive` in `live_slots_in_arm`.
    pub fn is_race_free_speculatable_load(
        &self,
        bb: BlockId,
        load_v: ValueId,
        live_slots_in_arm: &[SlotId],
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
                    {
                        return false;
                    }
                    let slot = &self.func.slots[sid.index()];
                    let in_bounds = off
                        .checked_add(load_sz)
                        .is_some_and(|end| end <= u64::from(slot.size));
                    let race_free =
                        alias_race_free || !slot.alias.is_escaped(block.escape_out);
                    return in_bounds && race_free;
                }
                Opcode::Param => {
                    let pi = pr.aux as usize;
                    let race_free = alias_race_free
                        || (pi < 63
                            && ((self.func.protected_unique_mask
                                | self.func.protected_frozen_mask)
                                & (1u64 << pi))
                                != 0);
                    if !race_free {
                        return false;
                    }
                    let Some(end) = off.checked_add(load_sz) else {
                        return false;
                    };
                    let deref_arg = self.func.deref_args.get(pi).copied().unwrap_or(0);
                    if end <= u64::from(deref_arg) {
                        return true;
                    }
                    let f = self.val_facts(cur, Some(bb));
                    if f.non_null && end <= u64::from(f.deref_bytes) {
                        return true;
                    }
                    if let TypeShape::Reference {
                        pointee,
                        mutability: Mutability::Not,
                    } = self.func.types.shape(self.func.ty(cur))
                        && let Some(sa) = self.func.types.size_align(*pointee)
                        && end <= sa.size
                    {
                        return true;
                    }
                    return false;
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
                    // References projected out of structs / fat pointers (`ExtractWord` / `Field`):
                    // require proven race-free alias domain (`Frozen`/`ReadOnlyConst`/unescaped `Unique`)
                    // AND `SemanticFacts::deref_bytes` (or immutable `&T` pointee size) covering
                    // `[off, off + load_sz)`.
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
                    if rec.alias.is_frozen_or_const()
                        && let TypeShape::Reference {
                            pointee,
                            mutability: Mutability::Not,
                        } = self.func.types.shape(self.func.ty(cur))
                        && let Some(sa) = self.func.types.size_align(*pointee)
                        && end <= sa.size
                    {
                        return true;
                    }
                    return false;
                }
            }
        }
        false
    }

    /// LICM speculative load gate: always accepts [`Self::is_race_free_speculatable_load`],
    /// and inside a strictly read-only, call-free, atomic-free loop (`loop_is_read_only == true`),
    /// also accepts in-bounds `SlotAddr` or deref-safe `Param` loads whose underlying Rust type
    /// is proven `Freeze` (or a leaf call-free function's local stack slot), since Rust's memory
    /// model prohibits concurrent unsynchronized mutation of `Freeze` data without `UnsafeCell`.
    pub fn is_licm_speculatable_load(
        &self,
        bb: BlockId,
        load_v: ValueId,
        loop_is_read_only: bool,
    ) -> bool {
        if self.is_race_free_speculatable_load(bb, load_v, &[]) {
            return true;
        }
        if !loop_is_read_only
            || !load_v.is_valid()
            || load_v.index() >= self.func.num_insts()
            || bb.index() >= self.func.blocks.len()
        {
            return false;
        }
        if self.func.blocks[bb.index()].infrequent() {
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
                    if sid.index() >= self.func.slots.len() || self.func.is_slot_retired(sid) {
                        return false;
                    }
                    let slot = &self.func.slots[sid.index()];
                    let in_bounds = off
                        .checked_add(load_sz)
                        .is_some_and(|end| end <= u64::from(slot.size));
                    if !in_bounds {
                        return false;
                    }
                    if self.func.types.is_unsafe_cell(slot.ty) {
                        return false;
                    }
                    if is_type_freeze_or_primitive(self.func, slot.ty) {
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
                    let deref_ok = end <= u64::from(self.func.deref_args.get(pi).copied().unwrap_or(0))
                        || {
                            let f = self.val_facts(cur, Some(bb));
                            f.non_null && end <= u64::from(f.deref_bytes)
                        };
                    if !deref_ok {
                        return false;
                    }
                    let pty = self.func.ty(cur);
                    match self.func.types.shape(pty) {
                        TypeShape::Reference { pointee, .. } => {
                            return !self.func.types.is_unsafe_cell(*pointee)
                                && is_type_freeze_or_primitive(self.func, *pointee);
                        }
                        _ => {
                            // `PassMode::Indirect` by-value parameter is owned by the callee frame.
                            return matches!(
                                self.func.abi.args.get(pi),
                                Some(kfrc_body::PassMode::Indirect { .. })
                            ) && !self.func.types.is_unsafe_cell(pty);
                        }
                    }
                }
                _ => return false,
            }
        }
        false
    }

    /// True if loading `[ptr + off, ptr + off + size)` cannot fault (`deref_args`, local
    /// `SlotAddr`, read-only `SymbolAddr`, or `SemanticFacts::deref_bytes`).
    pub fn is_speculatable_load(&self, mut ptr: ValueId, mut off: u64, size: u64) -> bool {
        let Some(end) = off.checked_add(size) else {
            return false;
        };
        for _ in 0..8 {
            if !ptr.is_valid() || ptr.index() >= self.func.num_insts() {
                return false;
            }
            let rec = self.func.inst(ptr);
            match rec.op {
                Opcode::Copy => ptr = ValueId(rec.a),
                Opcode::Cast
                    if matches!(
                        decode_cast(rec.aux),
                        CastKind::PtrToPtr | CastKind::Transmute
                    ) =>
                {
                    ptr = ValueId(rec.a);
                }
                Opcode::FieldAddr => {
                    let Some(no) = off.checked_add(u64::from(rec.aux)) else {
                        return false;
                    };
                    off = no;
                    ptr = ValueId(rec.a);
                }
                Opcode::SlotAddr => {
                    let si = rec.aux as usize;
                    return si < self.func.slots.len()
                        && !self.func.is_slot_retired(SlotId(rec.aux))
                        && off
                            .checked_add(size)
                            .is_some_and(|e| e <= u64::from(self.func.slots[si].size));
                }
                Opcode::Param => {
                    let pi = rec.aux as usize;
                    if let Some(&db) = self.func.deref_args.get(pi)
                        && end <= u64::from(db)
                    {
                        return true;
                    }
                    let f = self.val_facts(ptr, None);
                    return f.non_null && end <= u64::from(f.deref_bytes);
                }
                Opcode::SymbolAddr => {
                    if let Some(sym) = self.func.symbols.get(rec.aux as usize)
                        && let Some(obj) = self
                            .func
                            .data_objects
                            .iter()
                            .find(|o| o.symbol == *sym && !o.writable && !o.thread_local)
                    {
                        return end <= obj.bytes.len() as u64;
                    }
                    return false;
                }
                _ => {
                    let f = self.val_facts(ptr, None);
                    return f.non_null && end <= u64::from(f.deref_bytes);
                }
            }
        }
        false
    }
}

#[inline]
fn is_type_freeze_or_primitive(func: &Function, ty: kfrc_body::TyId) -> bool {
    if func.types.is_unsafe_cell(ty) || func.types.is_union(ty) {
        return false;
    }
    if func.types.is_freeze(ty) {
        return true;
    }
    match func.types.shape(ty) {
        TypeShape::Unit
        | TypeShape::Never
        | TypeShape::Bool
        | TypeShape::Char
        | TypeShape::Int { .. }
        | TypeShape::Float { .. }
        | TypeShape::RawPointer { .. }
        | TypeShape::Reference { .. }
        | TypeShape::Str => true,
        TypeShape::Array { element, .. } | TypeShape::Slice { element } => {
            is_type_freeze_or_primitive(func, *element)
        }
        _ => false,
    }
}

#[inline]
fn const_u64_with_vals(func: &Function, vals: &[SemanticVal], v: ValueId) -> Option<u64> {
    if !v.is_valid() || v.index() >= func.num_insts() {
        return None;
    }
    let width_mask = func
        .scalar_int_info(func.ty(v))
        .filter(|&(b, _)| b > 0 && b < 64)
        .map_or(u64::MAX, |(b, _)| (1u64 << b) - 1);
    if v.index() < vals.len()
        && let Some(c) = vals[v.index()].as_const()
    {
        return Some(c & width_mask);
    }
    if let ValueFact::Const(c) = func.fact(v) {
        return Some(c & width_mask);
    }
    let rec = func.inst(v);
    if rec.op == Opcode::Const
        && let Some(kfrc_cfg_ir::ir::ConstData::Scalar(s)) = func.consts.get(rec.aux as usize)
    {
        return Some((*s as u64) & width_mask);
    }
    None
}
