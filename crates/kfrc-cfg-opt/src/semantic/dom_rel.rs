//! Dominator-scoped relation table (`DomRelationTable`) and unified `SemanticQuery`.
//!
//! Aggregates facts from `Branch(cond)` edges, `Switch(disc)` arms, `Opcode::Assume(cond)`,
//! and executed `BoundsCheck(idx, len)` instructions in a single preorder dominator-tree walk,
//! exposing a uniform read-only query interface for `reduce`, `cfg_simplify`, `licm_bce`, and
//! `memcpyopt`.

use kfrc_body::{BinaryOp, TypeShape};
use kfrc_cfg_ir::ir::{
    BlockId, DomTree, Function, Opcode, Terminator, ValueFact, ValueId, decode_binop,
};

use super::facts::{SemanticFacts, SemanticVal};

/// Scoped relational facts valid at a dominator-tree node.
#[derive(Clone, Default, Debug)]
pub struct BlockRelations {
    /// Variable equalities `Eq(a, b)` where `a` can be canonicalized to dominating `b`.
    pub eq_vars: Vec<(ValueId, ValueId)>,
    /// Variable-to-constant equalities `Eq(v, c)`.
    pub eq_consts: Vec<(ValueId, u64)>,
    /// Unsigned strict less-than pairs `LtU(idx, len)` from `Branch`, `Assume`, and `BoundsCheck`.
    pub lt_u: Vec<(ValueId, ValueId)>,
    /// Unsigned lower bounds `v >= k`.
    pub u_ge_const: Vec<(ValueId, u64)>,
    /// Per-value refined `SemanticFacts` on this dominated path.
    pub refined: Vec<(ValueId, SemanticFacts)>,
}

impl BlockRelations {
    fn record_eq_const(&mut self, v: ValueId, c: u64) {
        if self.eq_consts.len() < 32 && !self.eq_consts.iter().any(|&(k, _)| k == v) {
            self.eq_consts.push((v, c));
        }
        self.refine(v, SemanticFacts::constant(c));
    }

    fn record_eq_var(&mut self, a: ValueId, b: ValueId) {
        if a != b && self.eq_vars.len() < 24 && !self.eq_vars.iter().any(|&(x, _)| x == a) {
            self.eq_vars.push((a, b));
        }
    }

    fn record_lt_u(&mut self, idx: ValueId, len: ValueId) {
        if self.lt_u.len() < 32 && !self.lt_u.contains(&(idx, len)) {
            self.lt_u.push((idx, len));
        }
    }

    fn record_u_ge_const(&mut self, v: ValueId, k: u64) {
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

    fn refine(&mut self, v: ValueId, f: SemanticFacts) {
        if let Some(entry) = self.refined.iter_mut().find(|(x, _)| *x == v) {
            if let Some(m) = entry.1.meet(f) {
                entry.1 = m;
            }
        } else if self.refined.len() < 32 {
            self.refined.push((v, f));
        }
    }

    pub fn ingest_true_cond(&mut self, func: &Function, cond: ValueId) {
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
        let ac = const_u64(func, a);
        let bc = const_u64(func, b);
        match op {
            BinaryOp::Eq => {
                if let Some(c) = bc {
                    self.record_eq_const(a, c);
                } else if let Some(c) = ac {
                    self.record_eq_const(b, c);
                } else {
                    self.record_eq_var(a, b);
                }
            }
            BinaryOp::Ne => {
                if let Some(c) = bc
                    && c < 8
                {
                    let mut f = SemanticFacts::UNCONSTRAINED;
                    f.excluded_small = 1u8 << (c as u8);
                    self.refine(a, f.normalize());
                } else if let Some(c) = ac
                    && c < 8
                {
                    let mut f = SemanticFacts::UNCONSTRAINED;
                    f.excluded_small = 1u8 << (c as u8);
                    self.refine(b, f.normalize());
                }
            }
            BinaryOp::Lt if !signed => {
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
            BinaryOp::Gt if !signed => {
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
        let ac = const_u64(func, a);
        let bc = const_u64(func, b);
        match op {
            BinaryOp::Ne => {
                if let Some(c) = bc {
                    self.record_eq_const(a, c);
                } else if let Some(c) = ac {
                    self.record_eq_const(b, c);
                } else {
                    self.record_eq_var(a, b);
                }
            }
            BinaryOp::Eq => {
                if let Some(c) = bc
                    && c < 8
                {
                    let mut f = SemanticFacts::UNCONSTRAINED;
                    f.excluded_small = 1u8 << (c as u8);
                    self.refine(a, f.normalize());
                } else if let Some(c) = ac
                    && c < 8
                {
                    let mut f = SemanticFacts::UNCONSTRAINED;
                    f.excluded_small = 1u8 << (c as u8);
                    self.refine(b, f.normalize());
                }
            }
            BinaryOp::Ge if !signed => {
                self.record_lt_u(a, b);
                if let Some(c) = ac
                    && let Some(k) = c.checked_add(1)
                {
                    self.record_u_ge_const(b, k);
                }
            }
            BinaryOp::Le if !signed => {
                self.record_lt_u(b, a);
                if let Some(c) = bc
                    && let Some(k) = c.checked_add(1)
                {
                    self.record_u_ge_const(a, k);
                }
            }
            BinaryOp::Lt if !signed => {
                if let Some(c) = bc {
                    self.record_u_ge_const(a, c);
                }
            }
            BinaryOp::Gt if !signed => {
                if let Some(c) = ac {
                    self.record_u_ge_const(b, c);
                }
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
    pub fn build(func: &Function, dom: &DomTree) -> Self {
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
            // Edge refinement when `bb` has a single reachable predecessor `p`.
            let reachable_preds: Vec<BlockId> = preds[bi]
                .iter()
                .copied()
                .filter(|p| dom.rpo_pos[p.index()] != u32::MAX)
                .collect();
            if reachable_preds.len() == 1 {
                let p = reachable_preds[0];
                match &func.blocks[p.index()].term {
                    Terminator::Branch {
                        cond,
                        then_target,
                        else_target,
                    } if then_target.block != else_target.block => {
                        if then_target.block == bb {
                            rel.ingest_true_cond(func, *cond);
                        } else if else_target.block == bb {
                            rel.ingest_false_cond(func, *cond);
                        }
                    }
                    Terminator::Switch {
                        discriminant,
                        cases,
                        otherwise,
                    } => {
                        if otherwise.block != bb {
                            let matching: Vec<u64> = cases
                                .iter()
                                .filter(|(_, t)| t.block == bb)
                                .map(|(v, _)| *v)
                                .collect();
                            if matching.len() == 1 {
                                rel.record_eq_const(*discriminant, matching[0]);
                            }
                        }
                    }
                    _ => {}
                }
            }
            entry[bi] = rel.clone();

            // Ingest block-internal `Assume(cond)` and `BoundsCheck(idx, len)` for dominated children.
            for &v in &func.blocks[bi].insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                match rec.op {
                    Opcode::Assume => {
                        rel.ingest_true_cond(func, ValueId(rec.a));
                    }
                    Opcode::BoundsCheck => {
                        let idx = ValueId(rec.a);
                        let len = ValueId(rec.b);
                        rel.record_lt_u(idx, len);
                        if let Some(c) = const_u64(func, idx)
                            && let Some(k) = c.checked_add(1)
                        {
                            rel.record_u_ge_const(len, k);
                        }
                    }
                    _ => {}
                }
            }
            exit[bi] = rel;
        }

        Self { entry, exit }
    }
}

/// Unified read-only query view combining global `SemanticVal` facts and `DomRelationTable`.
pub struct SemanticQuery<'a> {
    pub func: &'a Function,
    pub vals: &'a [SemanticVal],
    pub dom_rel: Option<&'a DomRelationTable>,
}

impl<'a> SemanticQuery<'a> {
    /// Combined `SemanticFacts` for `v` at `at_block` (merging global lattice + dominator path facts).
    pub fn val_facts(&self, v: ValueId, at_block: Option<BlockId>) -> SemanticFacts {
        let mut base = if v.is_valid() && v.index() < self.vals.len() {
            self.vals[v.index()].facts()
        } else {
            SemanticFacts::UNCONSTRAINED
        };
        if let (Some(bb), Some(dr)) = (at_block, self.dom_rel)
            && bb.index() < dr.entry.len()
            && let Some((_, rf)) = dr.entry[bb.index()].refined.iter().find(|&&(k, _)| k == v)
            && let Some(m) = base.meet(*rf)
        {
            base = m;
        }
        base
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
        !self.val_facts(v, at_block).excludes_const(k)
    }

    pub fn provably_lt_u(&self, idx: ValueId, len: ValueId, at_block: BlockId) -> bool {
        let fi = self.val_facts(idx, Some(at_block));
        let fl = self.val_facts(len, Some(at_block));
        if fi.umax < fl.umin {
            return true;
        }
        if let Some(dr) = self.dom_rel
            && at_block.index() < dr.entry.len()
        {
            let rel = &dr.entry[at_block.index()];
            if rel.lt_u.contains(&(idx, len)) {
                return true;
            }
            if let Some(c) = fi.as_const()
                && rel.u_ge_const.iter().any(|&(lv, k)| lv == len && k > c)
            {
                return true;
            }
        }
        false
    }

    /// True if loading `[ptr + off, ptr + off + size)` cannot fault (`deref_args` or local `SlotAddr`).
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
                        kfrc_cfg_ir::ir::decode_cast(rec.aux),
                        kfrc_body::CastKind::PtrToPtr | kfrc_body::CastKind::Transmute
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
                        && !self.func.is_slot_retired(kfrc_cfg_ir::ir::SlotId(rec.aux))
                        && off.checked_add(size).is_some_and(|e| e <= u64::from(self.func.slots[si].size));
                }
                Opcode::Param => {
                    if let Some(pi) = self.func.param_values.iter().position(|&p| p == ptr)
                        && let Some(&db) = self.func.deref_args.get(pi)
                        && end <= u64::from(db)
                    {
                        return true;
                    }
                    let f = self.val_facts(ptr, None);
                    return f.non_null && end <= u64::from(f.deref_bytes);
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
fn const_u64(func: &Function, v: ValueId) -> Option<u64> {
    if !v.is_valid() || v.index() >= func.num_insts() {
        return None;
    }
    if let ValueFact::Const(c) = func.fact(v) {
        return Some(c);
    }
    let rec = func.inst(v);
    if rec.op == Opcode::Const
        && let Some(kfrc_cfg_ir::ir::ConstData::Scalar(s)) = func.consts.get(rec.aux as usize)
    {
        return u64::try_from(*s).ok();
    }
    None
}
