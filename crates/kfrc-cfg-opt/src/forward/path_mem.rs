use super::*;

/// Dominator-scoped path-sensitive facts inherited down the dominator tree and refined on
/// single-predecessor `Branch` / `Switch` edges and `Assume` instructions.
///
/// Enables sound deduplication of dominated comparisons, edge constant substitution, and
/// offset-implied bounds-check elimination (BCE) for Rust slice splits and chunked loops.
#[derive(Clone, Default)]
pub(super) struct PathFacts {
    eq_const: Vec<(ValueId, u64)>,
    /// Variable equalities `Eq(from, to)` for `eqprop` canonicalization (`from` -> dominating `to`).
    eq_var: Vec<(ValueId, ValueId)>,
    not_eq_const: Vec<(ValueId, u64)>,
    known_bool: Vec<(ValueId, bool)>,
    /// Canonical true comparisons `(op, is_signed, lhs, rhs)`.
    known_cmps: Vec<(BinaryOp, bool, ValueId, ValueId)>,
    /// Unsigned `<` pairs proved by `Opcode::Assume` or an earlier `BoundsCheck` (used for
    /// loop-free `assume_dom_bce` in `reduce.rs` without bypassing loop `licm_bce` telemetry).
    assume_lt_u: Vec<(ValueId, ValueId)>,
}

impl PathFacts {
    pub(super) fn known_const_of(&self, v: ValueId) -> Option<u64> {
        self.eq_const.iter().rev().find(|&&(k, _)| k == v).map(|&(_, c)| c)
    }

    pub(super) fn is_not_eq_const(&self, v: ValueId, c: u64) -> bool {
        self.not_eq_const.iter().any(|&(k, val)| k == v && val == c)
    }

    pub(super) fn known_bool_of(&self, v: ValueId) -> Option<bool> {
        self.known_bool.iter().rev().find(|&&(k, _)| k == v).map(|&(_, b)| b)
    }

    pub(super) fn subst_const(
        &self,
        out: &mut Function,
        bb: BlockId,
        v: ValueId,
        gvn: &mut HashMap<GvnKey, ValueId>,
    ) -> ValueId {
        let mut cur = v;
        if !self.eq_var.is_empty() && !kfrc_cfg_ir::PassEnv::get().is_disabled("eqprop") {
            for _ in 0..4 {
                if let Some(&(_, target)) = self.eq_var.iter().rev().find(|&&(k, _)| k == cur)
                    && target.is_valid()
                    && target.index() < out.num_insts()
                    && !out.inst(target).is_dead()
                    && out.ty(target) == out.ty(cur)
                {
                    cur = target;
                } else {
                    break;
                }
            }
        }
        if let Some(c) = self.known_const_of(cur) {
            let ty = out.ty(cur);
            if out.scalar_int_info(ty).is_some() {
                return emit_const_scalar(out, bb, c, ty, gvn);
            }
        }
        cur
    }

    pub(super) fn record_eq_var(&mut self, out: &Function, a: ValueId, b: ValueId) {
        if a == b || self.eq_var.len() >= 24 || out.ty(a) != out.ty(b) {
            return;
        }
        // Canonicalize the higher ValueId to the lower (earlier RPO) ValueId; both dominate the
        // `Eq(a, b)` condition and therefore dominate every block inheriting these `PathFacts`.
        let (from, to) = if a.0 > b.0 { (a, b) } else { (b, a) };
        if !self.eq_var.iter().any(|&(k, _)| k == from) {
            self.eq_var.push((from, to));
        }
    }

    pub(super) fn record_assume_true(&mut self, out: &Function, cond: ValueId) {
        self.record_true(out, cond);
        let rec = out.inst(cond);
        if rec.op == Opcode::BinOp && !rec.is_signed() {
            let a = ValueId(rec.a);
            let b = ValueId(rec.b);
            if !matches!(out.types.shape(out.ty(a)), TypeShape::Float { .. })
                && !matches!(out.types.shape(out.ty(b)), TypeShape::Float { .. })
            {
                match decode_binop(rec.aux) {
                    BinaryOp::Lt if self.assume_lt_u.len() < 32 && !self.assume_lt_u.contains(&(a, b)) => {
                        self.assume_lt_u.push((a, b));
                    }
                    BinaryOp::Gt if self.assume_lt_u.len() < 32 && !self.assume_lt_u.contains(&(b, a)) => {
                        self.assume_lt_u.push((b, a));
                    }
                    _ => {}
                }
            }
        }
    }

    pub(super) fn record_bounds_check(&mut self, _out: &Function, idx: ValueId, len: ValueId) {
        if self.assume_lt_u.len() < 32 && !self.assume_lt_u.contains(&(idx, len)) {
            self.assume_lt_u.push((idx, len));
        }
        if self.known_cmps.len() < 32
            && !self
                .known_cmps
                .contains(&(BinaryOp::Lt, false, idx, len))
        {
            self.known_cmps.push((BinaryOp::Lt, false, idx, len));
        }
    }

    /// True if `idx <u len` is proven by an earlier dominating `Assume` or `BoundsCheck`.
    pub(super) fn proves_u_lt_from_assume(&self, idx: ValueId, len: ValueId) -> bool {
        self.assume_lt_u.contains(&(idx, len))
    }

    pub(super) fn record_const(&mut self, v: ValueId, c: u64) {
        if self.eq_const.len() < 32 && !self.eq_const.iter().any(|&(k, _)| k == v) {
            self.eq_const.push((v, c));
        }
    }

    pub(super) fn record_not_const(&mut self, v: ValueId, c: u64) {
        if self.not_eq_const.len() < 32
            && !self.not_eq_const.iter().any(|&(k, val)| k == v && val == c)
        {
            self.not_eq_const.push((v, c));
        }
    }

    pub(super) fn record_true(&mut self, out: &Function, cond: ValueId) {
        if self.known_bool.len() < 32 && !self.known_bool.iter().any(|&(k, _)| k == cond) {
            self.known_bool.push((cond, true));
        }
        let rec = out.inst(cond);
        if rec.op == Opcode::BinOp {
            let op = decode_binop(rec.aux);
            let a = ValueId(rec.a);
            let b = ValueId(rec.b);
            // L2: IEEE-754 float comparisons have NaN and -0.0 == +0.0 semantics; never record integer bit facts.
            if matches!(out.types.shape(out.ty(a)), TypeShape::Float { .. })
                || matches!(out.types.shape(out.ty(b)), TypeShape::Float { .. })
            {
                return;
            }
            let signed = rec.is_signed();
            if matches!(
                op,
                BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
            ) {
                if op == BinaryOp::Eq {
                    if let Some(c) = const_scalar_of(out, b) {
                        self.record_const(a, c);
                    } else if let Some(c) = const_scalar_of(out, a) {
                        self.record_const(b, c);
                    } else if !kfrc_cfg_ir::PassEnv::get().is_disabled("eqprop") {
                        self.record_eq_var(out, a, b);
                    }
                } else if op == BinaryOp::Ne {
                    if let Some(c) = const_scalar_of(out, b) {
                        self.record_not_const(a, c);
                    } else if let Some(c) = const_scalar_of(out, a) {
                        self.record_not_const(b, c);
                    }
                }
                if self.known_cmps.len() < 32 {
                    self.known_cmps.push((op, signed, a, b));
                }
            }
        }
    }

    pub(super) fn record_false(&mut self, out: &Function, cond: ValueId) {
        if self.known_bool.len() < 32 && !self.known_bool.iter().any(|&(k, _)| k == cond) {
            self.known_bool.push((cond, false));
        }
        let rec = out.inst(cond);
        if rec.op == Opcode::BinOp {
            let op = decode_binop(rec.aux);
            let a = ValueId(rec.a);
            let b = ValueId(rec.b);
            // L2: `!(a < b)` does NOT imply `a >= b` for IEEE-754 floats (NaN)!
            if matches!(out.types.shape(out.ty(a)), TypeShape::Float { .. })
                || matches!(out.types.shape(out.ty(b)), TypeShape::Float { .. })
            {
                return;
            }
            let signed = rec.is_signed();
            if let Some(neg_op) = invert_cmp_op(op) {
                if neg_op == BinaryOp::Eq {
                    if let Some(c) = const_scalar_of(out, b) {
                        self.record_const(a, c);
                    } else if let Some(c) = const_scalar_of(out, a) {
                        self.record_const(b, c);
                    } else if !kfrc_cfg_ir::PassEnv::get().is_disabled("eqprop") {
                        self.record_eq_var(out, a, b);
                    }
                } else if neg_op == BinaryOp::Ne {
                    if let Some(c) = const_scalar_of(out, b) {
                        self.record_not_const(a, c);
                    } else if let Some(c) = const_scalar_of(out, a) {
                        self.record_not_const(b, c);
                    }
                }
                if self.known_cmps.len() < 32 {
                    self.known_cmps.push((neg_op, signed, a, b));
                }
            }
        }
    }

    pub(super) fn proves_u_ge_const(&self, out: &Function, v: ValueId, k: u64) -> bool {
        if k == 0 {
            return true;
        }
        if k == 1 && self.is_not_eq_const(v, 0) {
            return true;
        }
        if let Some(c) = const_scalar_of(out, v) {
            return c >= k;
        }
        if let ValueFact::UnsignedRange { min, .. } = out.fact(v)
            && min >= k
        {
            return true;
        }
        for &(kop, ks, ka, kb) in &self.known_cmps {
            if ks {
                continue;
            }
            if ka == v && let Some(c) = const_scalar_of(out, kb) {
                match kop {
                    BinaryOp::Ge if c >= k => return true,
                    BinaryOp::Gt if c.saturating_add(1) >= k => return true,
                    BinaryOp::Eq if c >= k => return true,
                    BinaryOp::Ne if c == 0 && k == 1 => return true,
                    _ => {}
                }
            }
            if kb == v && let Some(c) = const_scalar_of(out, ka) {
                match kop {
                    BinaryOp::Le if c >= k => return true,
                    BinaryOp::Lt if c.saturating_add(1) >= k => return true,
                    BinaryOp::Eq if c >= k => return true,
                    BinaryOp::Ne if c == 0 && k == 1 => return true,
                    _ => {}
                }
            }
        }
        false
    }

    /// Bound a new unsigned subtraction under a dominating guard. Check the
    /// total offset against the original base, including a shared earlier
    /// subtraction, without changing facts on either of those definitions.
    pub(super) fn sub_range(&self, f: &Function, lhs: ValueId, rhs: ValueId) -> Option<ValueFact> {
        let mut offset = const_scalar_of(f, rhs)?;
        let mut base = lhs;
        let r = f.inst(lhs);
        if r.op == Opcode::BinOp && !r.is_signed()
            && matches!(decode_binop(r.aux), BinaryOp::Sub | BinaryOp::SubUnchecked)
        {
            offset = offset.checked_add(const_scalar_of(f, ValueId(r.b))?)?;
            base = ValueId(r.a);
        }
        let ValueFact::UnsignedRange { min, max } = f.fact(base) else { return None };
        if max == u64::MAX || !self.proves_u_ge_const(f, base, offset) {
            return None;
        }
        Some(ValueFact::UnsignedRange {
            min: min.saturating_sub(offset),
            max: max.checked_sub(offset)?,
        })
    }

    pub(super) fn max_u_of(&self, out: &Function, v: ValueId, depth: u8) -> Option<u64> {
        if matches!(out.types.shape(out.ty(v)), TypeShape::Float { .. }) {
            return None;
        }
        if let Some(c) = const_scalar_of(out, v) {
            return Some(c);
        }
        let mut best = match out.fact(v) {
            ValueFact::Const(c) => Some(c),
            ValueFact::UnsignedRange { max, .. } => Some(max),
            _ => None,
        };
        if let Some((bits, false)) = out.scalar_int_info(out.ty(v))
            && bits < 64
        {
            let type_max = (1u64 << bits) - 1;
            best = Some(best.map_or(type_max, |b| b.min(type_max)));
        }
        for &(kop, ks, ka, kb) in &self.known_cmps {
            if ks {
                continue;
            }
            if ka == v && let Some(c) = const_scalar_of(out, kb) {
                let bound = match kop {
                    BinaryOp::Lt => c.checked_sub(1),
                    BinaryOp::Le | BinaryOp::Eq => Some(c),
                    _ => None,
                };
                if let Some(b) = bound {
                    best = Some(best.map_or(b, |prev| prev.min(b)));
                }
            } else if kb == v && let Some(c) = const_scalar_of(out, ka) {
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
        if depth > 0 {
            let rec = out.inst(v);
            match rec.op {
                Opcode::BinOp => {
                    let op = decode_binop(rec.aux);
                    if op == BinaryOp::Shr && !rec.is_signed()
                        && let Some(sh) = const_scalar_of(out, ValueId(rec.b))
                        && sh < 64
                        && let Some(am) = self.max_u_of(out, ValueId(rec.a), depth - 1)
                    {
                        let shifted = am >> (sh as u32);
                        best = Some(best.map_or(shifted, |prev| prev.min(shifted)));
                    } else if op == BinaryOp::Rem && !rec.is_signed()
                        && let Some(k) = const_scalar_of(out, ValueId(rec.b))
                        && k > 0
                    {
                        let rmax = k - 1;
                        best = Some(best.map_or(rmax, |prev| prev.min(rmax)));
                    } else if op == BinaryOp::BitAnd {
                        if let Some(m) = const_scalar_of(out, ValueId(rec.b)) {
                            let am = self
                                .max_u_of(out, ValueId(rec.a), depth - 1)
                                .unwrap_or(u64::MAX);
                            let b = am.min(m);
                            best = Some(best.map_or(b, |prev| prev.min(b)));
                        } else if let Some(m) = const_scalar_of(out, ValueId(rec.a)) {
                            let bm = self
                                .max_u_of(out, ValueId(rec.b), depth - 1)
                                .unwrap_or(u64::MAX);
                            let b = bm.min(m);
                            best = Some(best.map_or(b, |prev| prev.min(b)));
                        }
                    }
                }
                Opcode::Cast if decode_cast(rec.aux) == CastKind::IntToInt => {
                    let src = ValueId(rec.a);
                    if let (Some((sb, false)), Some((db, false))) = (
                        out.scalar_int_info(out.ty(src)),
                        out.scalar_int_info(out.ty(v)),
                    ) && sb <= db
                        && let Some(sm) = self.max_u_of(out, src, depth - 1)
                    {
                        best = Some(best.map_or(sm, |prev| prev.min(sm)));
                    }
                }
                Opcode::Copy => {
                    if let Some(sm) = self.max_u_of(out, ValueId(rec.a), depth - 1) {
                        best = Some(best.map_or(sm, |prev| prev.min(sm)));
                    }
                }
                _ => {}
            }
        }
        best
    }

    pub(super) fn eval_cmp(
        &self,
        out: &Function,
        op: BinaryOp,
        is_signed: bool,
        a: ValueId,
        b: ValueId,
    ) -> Option<bool> {
        // L2: Never fold IEEE-754 float comparisons via integer path facts.
        if matches!(out.types.shape(out.ty(a)), TypeShape::Float { .. })
            || matches!(out.types.shape(out.ty(b)), TypeShape::Float { .. })
        {
            return None;
        }
        let a_const = const_scalar_of(out, a);
        let b_const = const_scalar_of(out, b);

        // 0. Direct `not_eq_const` checks (from `Branch(x != K)` and `Switch` `otherwise` edges!):
        //    proves `x == K -> false`, `x != K -> true`, and unsigned `x != 0 => x >= 1`!
        if !self.not_eq_const.is_empty() {
            if let Some(d) = b_const {
                if self.is_not_eq_const(a, d) {
                    if let Some(res) = cmp_implies(BinaryOp::Ne, op) {
                        return Some(res);
                    }
                }
                if !is_signed && self.is_not_eq_const(a, 0) {
                    if d == 1 && let Some(res) = cmp_implies(BinaryOp::Ge, op) {
                        return Some(res);
                    }
                    if d == 0 && let Some(res) = cmp_implies(BinaryOp::Gt, op) {
                        return Some(res);
                    }
                }
            } else if let Some(d) = a_const {
                let swapped = swap_cmp_op(op);
                if self.is_not_eq_const(b, d) {
                    if let Some(res) = cmp_implies(BinaryOp::Ne, swapped) {
                        return Some(res);
                    }
                }
                if !is_signed && self.is_not_eq_const(b, 0) {
                    if d == 1 && let Some(res) = cmp_implies(BinaryOp::Ge, swapped) {
                        return Some(res);
                    }
                    if d == 0 && let Some(res) = cmp_implies(BinaryOp::Gt, swapped) {
                        return Some(res);
                    }
                }
            }
        }

        // 0.5. Unsigned upper-bound propagation through `Shr`, `BitAnd`, `Cast(IntToInt)`
        //      (e.g. `b <= 0x7f` => `(b as usize) >> 5 <= 3 < 4` -> eliminates array BCE!).
        if !is_signed {
            if let Some(d) = b_const
                && let Some(a_max) = self.max_u_of(out, a, 3)
            {
                if a_max < d {
                    if let Some(res) = cmp_implies(BinaryOp::Lt, op) {
                        return Some(res);
                    }
                } else if a_max == d {
                    if let Some(res) = cmp_implies(BinaryOp::Le, op) {
                        return Some(res);
                    }
                }
            } else if let Some(d) = a_const
                && let Some(b_max) = self.max_u_of(out, b, 3)
            {
                let swapped = swap_cmp_op(op);
                if b_max < d {
                    if let Some(res) = cmp_implies(BinaryOp::Lt, swapped) {
                        return Some(res);
                    }
                } else if b_max == d {
                    if let Some(res) = cmp_implies(BinaryOp::Le, swapped) {
                        return Some(res);
                    }
                }
            }
        }

        if self.known_cmps.is_empty() {
            return None;
        }

        // In N-bit arithmetic, x - y is zero exactly when x == y, even if the
        // subtraction wraps. A dominating strict comparison also proves x != y.
        if let Some(c) = b_const
            && let Some((x, y, want_equal)) = difference_zero_test(out, a, op, is_signed, c)
        {
            for &(known, _, lhs, rhs) in &self.known_cmps {
                if ((lhs == x && rhs == y) || (lhs == y && rhs == x))
                    && let Some(equal) = cmp_implies(known, BinaryOp::Eq)
                {
                    return Some(equal == want_equal);
                }
            }
        }

        // 1. Direct & swapped comparison implication + constant bound tightening.
        for &(kop, ks, ka, kb) in &self.known_cmps {
            if ks != is_signed {
                continue;
            }
            if ka == a && kb == b {
                if let Some(res) = cmp_implies(kop, op) {
                    return Some(res);
                }
            } else if ka == b && kb == a {
                if let Some(res) = cmp_implies(swap_cmp_op(kop), op) {
                    return Some(res);
                }
            } else if !is_signed && ka == a && let (Some(c), Some(d)) = (const_scalar_of(out, kb), b_const) {
                if let Some(res) = unsigned_const_bound_implies(kop, c, op, d) {
                    return Some(res);
                }
            } else if !is_signed && kb == a && let (Some(c), Some(d)) = (const_scalar_of(out, ka), b_const) {
                if let Some(res) = unsigned_const_bound_implies(swap_cmp_op(kop), c, op, d) {
                    return Some(res);
                }
            }
        }

        // 2. Unsigned 64-bit Offset-Implied BCE (slice splits & chunked buffer windows)!
        if !is_signed && out.scalar_int_info(out.ty(a)) == Some((64, false)) {
            let (a_base, a_off) = split_add_const(out, a);
            let (b_base, b_off) = split_add_const(out, b);

            for &(kop, ks, ka, kb) in &self.known_cmps {
                if ks {
                    continue;
                }
                // Normalize `kop` so we test `lo_v < hi_v` or `lo_v <= hi_v`.
                let (norm_op, lo_v, hi_v) = match kop {
                    BinaryOp::Lt | BinaryOp::Le => (kop, ka, kb),
                    BinaryOp::Gt => (BinaryOp::Lt, kb, ka),
                    BinaryOp::Ge => (BinaryOp::Le, kb, ka),
                    _ => continue,
                };

                // Case A: Known `i < len` => `i + 1 <= len` (no overflow since `i < len <= u64::MAX`)
                // and `i + 1 > i`! Eliminates redundant slice-split checks (`&s[..i]`, `&s[i..i+1]`, `&s[i+1..]`).
                if norm_op == BinaryOp::Lt {
                    if a_base == lo_v && a_off == 1 && b == hi_v {
                        if let Some(res) = cmp_implies(BinaryOp::Le, op) {
                            return Some(res);
                        }
                    } else if b_base == lo_v && b_off == 1 && a == hi_v {
                        if let Some(res) = cmp_implies(BinaryOp::Ge, op) {
                            return Some(res);
                        }
                    } else if a_base == lo_v && a_off == 1 && b == lo_v {
                        if let Some(res) = cmp_implies(BinaryOp::Gt, op) {
                            return Some(res);
                        }
                    } else if b_base == lo_v && b_off == 1 && a == lo_v {
                        if let Some(res) = cmp_implies(BinaryOp::Lt, op) {
                            return Some(res);
                        }
                    }
                }

                // Case B: Known `i < len - K` (or `i <= len - K`) with `len >= K` (no underflow!)
                // => for all `0 <= k <= K`: `i + k < len` (and `i + K + 1 <= len`)!
                if let Some((len_v, big_k)) = split_sub_const(out, hi_v)
                    && self.proves_u_ge_const(out, len_v, big_k)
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
                    if a_base == lo_v && b == len_v {
                        if a_off <= strict_max && (norm_op == BinaryOp::Lt || big_k > 0) {
                            if let Some(res) = cmp_implies(BinaryOp::Lt, op) {
                                return Some(res);
                            }
                        } else if a_off <= le_max {
                            if let Some(res) = cmp_implies(BinaryOp::Le, op) {
                                return Some(res);
                            }
                        }
                    } else if b_base == lo_v && a == len_v {
                        if b_off <= strict_max && (norm_op == BinaryOp::Lt || big_k > 0) {
                            if let Some(res) = cmp_implies(BinaryOp::Gt, op) {
                                return Some(res);
                            }
                        } else if b_off <= le_max {
                            if let Some(res) = cmp_implies(BinaryOp::Ge, op) {
                                return Some(res);
                            }
                        }
                    }
                }

                // Case C: Known `i + K < len` (or `i + K <= len`) where `i + K` cannot overflow
                // (e.g. `AddUnchecked` OR `len <= isize::MAX` from Rust slice invariant with `i < len`)
                // => for all `0 <= k <= K`, `i + k < len` (or `<= len`)!
                let (lo_base, lo_off) = split_add_const(out, lo_v);
                if lo_off > 0 && lo_off <= (i64::MAX as u64) {
                    let lo_rec = out.inst(lo_v);
                    let no_wrap = (lo_rec.op == Opcode::BinOp
                        && decode_binop(lo_rec.aux) == BinaryOp::AddUnchecked)
                        || (matches!(out.fact(hi_v), ValueFact::UnsignedRange { max, .. } if max <= i64::MAX as u64)
                            && self.known_cmps.iter().any(|&(k2, s2, a2, b2)| {
                                !s2 && ((k2 == BinaryOp::Lt && a2 == lo_base && b2 == hi_v)
                                    || (k2 == BinaryOp::Gt && a2 == hi_v && b2 == lo_base))
                            }));
                    if no_wrap {
                        if a_base == lo_base && b == hi_v && a_off <= lo_off {
                            let implied = if norm_op == BinaryOp::Lt || a_off < lo_off {
                                BinaryOp::Lt
                            } else {
                                BinaryOp::Le
                            };
                            if let Some(res) = cmp_implies(implied, op) {
                                return Some(res);
                            }
                        } else if b_base == lo_base && a == hi_v && b_off <= lo_off {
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
        None
    }
}

/// Recognize predicates equivalent to equality (or inequality) of a subtraction's operands.
fn difference_zero_test(
    out: &Function,
    diff: ValueId,
    op: BinaryOp,
    signed: bool,
    rhs: u64,
) -> Option<(ValueId, ValueId, bool)> {
    let rec = out.inst(diff);
    if rec.op != Opcode::BinOp
        || !matches!(decode_binop(rec.aux), BinaryOp::Sub | BinaryOp::SubUnchecked)
    {
        return None;
    }
    let ty = out.ty(diff);
    let x = ValueId(rec.a);
    let y = ValueId(rec.b);
    let TypeShape::Int { width, signed: ty_signed } = out.types.shape(ty) else {
        return None;
    };
    if width.bits(64) > 64 || out.ty(x) != ty || out.ty(y) != ty {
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

pub(super) fn invert_cmp_op(op: BinaryOp) -> Option<BinaryOp> {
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

pub(super) fn swap_cmp_op(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::Le => BinaryOp::Ge,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::Ge => BinaryOp::Le,
        other => other,
    }
}

pub(super) fn cmp_implies(known: BinaryOp, query: BinaryOp) -> Option<bool> {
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

pub(super) fn unsigned_const_bound_implies(known: BinaryOp, c: u64, query: BinaryOp, d: u64) -> Option<bool> {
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

pub(super) fn split_add_const(out: &Function, v: ValueId) -> (ValueId, u64) {
    let rec = out.inst(v);
    if rec.op == Opcode::BinOp
        && matches!(decode_binop(rec.aux), BinaryOp::Add | BinaryOp::AddUnchecked)
    {
        if let Some(c) = const_scalar_of(out, ValueId(rec.b)) {
            return (ValueId(rec.a), c);
        }
        if let Some(c) = const_scalar_of(out, ValueId(rec.a)) {
            return (ValueId(rec.b), c);
        }
    }
    (v, 0)
}

pub(super) fn split_sub_const(out: &Function, v: ValueId) -> Option<(ValueId, u64)> {
    let rec = out.inst(v);
    if rec.op == Opcode::BinOp
        && matches!(decode_binop(rec.aux), BinaryOp::Sub | BinaryOp::SubUnchecked)
        && let Some(c) = const_scalar_of(out, ValueId(rec.b))
    {
        return Some((ValueId(rec.a), c));
    }
    None
}

pub(super) fn refine_path_facts_from_edge(
    input: &Function,
    out: &Function,
    val_map: &[ValueId],
    pred_old: BlockId,
    dst_old: BlockId,
    facts: &mut PathFacts,
) {
    match &input.blocks[pred_old.index()].term {
        Terminator::Branch {
            cond,
            then_target,
            else_target,
        } => {
            if then_target.block == dst_old && else_target.block != dst_old {
                let c = resolve_val(val_map, *cond);
                if c.is_valid() && c.index() < out.num_insts() {
                    facts.record_true(out, c);
                }
            } else if else_target.block == dst_old && then_target.block != dst_old {
                let c = resolve_val(val_map, *cond);
                if c.is_valid() && c.index() < out.num_insts() {
                    facts.record_false(out, c);
                }
            }
        }
        Terminator::Switch {
            discriminant,
            cases,
            otherwise,
        } => {
            let matching: Vec<u64> = cases
                .iter()
                .filter(|&&(_, t)| t.block == dst_old)
                .map(|&(k, _)| k)
                .collect();
            if matching.len() == 1 && otherwise.block != dst_old {
                let d = resolve_val(val_map, *discriminant);
                if d.is_valid() && d.index() < out.num_insts() {
                    facts.record_const(d, matching[0]);
                }
            } else if matching.is_empty() && otherwise.block == dst_old {
                // On the `otherwise` edge of a `Switch`, `d` is provably NOT equal to any case key!
                let d = resolve_val(val_map, *discriminant);
                if d.is_valid() && d.index() < out.num_insts() {
                    for &(k, _) in cases {
                        facts.record_not_const(d, k);
                    }
                }
            }
        }
        _ => {}
    }
}


/// A slice data projection through a change of slice view still addresses
/// the original allocation. Keep the typed casts in IR; only canonicalize
/// the memory-cache key, so the normal overlap and alias checks still apply.
fn slice_data(f: &Function, mut v: ValueId) -> Option<ValueId> {
    for _ in 0..6 {
        let ty = f.ty(v);
        let (TypeShape::Reference { pointee, .. } | TypeShape::RawPointer { pointee, .. })
            = f.types.shape(ty) else { return None };
        if !matches!(f.types.shape(*pointee), TypeShape::Slice { .. } | TypeShape::Str)
            || f.types.size_align(ty)?.size != 16
        {
            return None;
        }
        let r = f.inst(v);
        match r.op {
            Opcode::Cast if matches!(decode_cast(r.aux), CastKind::Transmute | CastKind::PtrToPtr) => {
                v = ValueId(r.a);
            }
            Opcode::MakeSlice => return Some(ValueId(r.a)),
            _ => return None,
        }
    }
    None
}

pub(super) fn normalize_mem_base_off(out: &Function, mut addr: ValueId, mut off: u32) -> (ValueId, u32) {
    for _ in 0..8 {
        if !addr.is_valid() || addr.index() >= out.num_insts() {
            break;
        }
        let rec = out.inst(addr);
        match rec.op {
            Opcode::Copy => addr = ValueId(rec.a),
            Opcode::Cast if decode_cast(rec.aux) == CastKind::PtrToPtr => addr = ValueId(rec.a),
            Opcode::Field if rec.aux == 0 => {
                let Some(data) = slice_data(out, ValueId(rec.a)) else { break };
                addr = data;
            }
            Opcode::FieldAddr => {
                if let Some(next_off) = off.checked_add(rec.aux) {
                    off = next_off;
                    addr = ValueId(rec.a);
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    (addr, off)
}

/// A dynamic index changes the offset, not the allocation. Stop at loads:
/// a pointer fetched from a constant table can point at writable storage.
pub(super) fn reads_literal_storage(f: &Function, mut base: ValueId) -> bool {
    if f.data_objects.is_empty() { return false; }
    for _ in 0..8 {
        let r = f.inst(base);
        let sym = match r.op {
            Opcode::SymbolAddr => f.symbols.get(r.aux as usize),
            Opcode::Const => match f.consts.get(r.aux as usize) {
                Some(ConstData::SymbolAddress { symbol, .. }) => f.symbols.get(symbol.index()),
                _ => return false,
            },
            Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr => { base = ValueId(r.a); continue; }
            Opcode::Cast if matches!(decode_cast(r.aux), CastKind::PtrToPtr | CastKind::Transmute)
                && f.types.size_align(f.ty(base)).is_some_and(|l| l.size == 8)
                && f.types.size_align(f.ty(ValueId(r.a))).is_some_and(|l| l.size == 8) =>
            {
                base = ValueId(r.a);
                continue;
            }
            _ => return false,
        };
        return sym.is_some_and(|name| f.data_objects.iter().any(|obj| obj.symbol == *name
            && obj.binding == kfrc_body::DataBinding::Local && !obj.writable && !obj.thread_local));
    }
    false
}

pub(super) fn try_fold_rodata_load(
    out: &mut Function,
    bb: BlockId,
    addr: ValueId,
    load_off: u32,
    ty: TyId,
    gvn: &mut HashMap<GvnKey, ValueId>,
    stats: &mut ForwardStats,
) -> Option<ValueId> {
    if out.data_objects.is_empty() {
        return None;
    }
    let mut cur = addr;
    let mut total_off = i64::from(load_off);
    for _ in 0..8 {
        let rec = out.inst(cur);
        match rec.op {
            Opcode::Copy => cur = ValueId(rec.a),
            Opcode::Cast
                if matches!(
                    decode_cast(rec.aux),
                    CastKind::PtrToPtr | CastKind::Transmute
                ) =>
            {
                cur = ValueId(rec.a);
            }
            Opcode::FieldAddr => {
                total_off = total_off.checked_add(i64::from(rec.aux))?;
                cur = ValueId(rec.a);
            }
            Opcode::IndexAddr => {
                let idx_rec = out.inst(ValueId(rec.b));
                if idx_rec.op != Opcode::Const {
                    return None;
                }
                let ConstData::Scalar(c) = out.consts.get(idx_rec.aux as usize)? else {
                    return None;
                };
                let step = (*c as i64).checked_mul(i64::from(rec.aux))?;
                total_off = total_off.checked_add(step)?;
                cur = ValueId(rec.a);
            }
            Opcode::BinOp => {
                let bop = decode_binop(rec.aux);
                let const_i64 = |vid: ValueId| -> Option<i64> {
                    let r = out.inst(vid);
                    if r.op == Opcode::Const {
                        if let Some(ConstData::Scalar(c)) = out.consts.get(r.aux as usize) {
                            return Some(*c as i64);
                        }
                    }
                    None
                };
                match bop {
                    BinaryOp::Add | BinaryOp::AddUnchecked | BinaryOp::Offset => {
                        if let Some(k) = const_i64(ValueId(rec.b)) {
                            total_off = total_off.checked_add(k)?;
                            cur = ValueId(rec.a);
                        } else if matches!(bop, BinaryOp::Add | BinaryOp::AddUnchecked)
                            && let Some(k) = const_i64(ValueId(rec.a))
                        {
                            total_off = total_off.checked_add(k)?;
                            cur = ValueId(rec.b);
                        } else {
                            return None;
                        }
                    }
                    BinaryOp::Sub | BinaryOp::SubUnchecked => {
                        let k = const_i64(ValueId(rec.b))?;
                        total_off = total_off.checked_sub(k)?;
                        cur = ValueId(rec.a);
                    }
                    _ => return None,
                }
            }
            Opcode::SymbolAddr => {
                let sym = out.symbols.get(rec.aux as usize)?.clone();
                return fold_rodata_bytes(out, bb, &sym, total_off, ty, gvn, stats);
            }
            Opcode::Const => {
                if let ConstData::SymbolAddress { symbol, addend } =
                    out.consts.get(rec.aux as usize)?
                {
                    let sym = out.symbols.get(symbol.index())?.clone();
                    let off = total_off.checked_add(*addend)?;
                    return fold_rodata_bytes(out, bb, &sym, off, ty, gvn, stats);
                }
                return None;
            }
            _ => return None,
        }
    }
    None
}

pub(super) fn fold_rodata_bytes(
    out: &mut Function,
    bb: BlockId,
    sym: &str,
    byte_off: i64,
    ty: TyId,
    gvn: &mut HashMap<GvnKey, ValueId>,
    stats: &mut ForwardStats,
) -> Option<ValueId> {
    if byte_off < 0 {
        return None;
    }
    // L16 + Stage 2b: Never fold Bank-1 SIMD vectors into scalar PackWords; keep vector
    // `.rodata` loads as `Load(SymbolAddr)` (`AliasDomain::ReadOnlyConst` -> LICM hoists them).
    if out.vec_width_bits(ty).is_some() || out.types.semantic().is_vector(ty) {
        return None;
    }
    let off = byte_off as usize;

    enum RodataFold {
        Scalar(u64),
        SymPtr { target: String, addend: i64 },
        FatPtr { target: String, addend: i64, len: u64 },
        TwoWords(u64, u64),
    }

    // Borrow `out.data_objects` immutably to inspect bytes/relocations with zero `Vec` clones.
    let plan = {
        let obj = out
            .data_objects
            .iter()
            .find(|o| o.symbol == sym && !o.writable && !o.thread_local)?;
        let bytes = &obj.bytes;
        let relocs = &obj.relocations;

        let overlaps_reloc = |start: usize, len: usize| -> bool {
            let end = start.saturating_add(len);
            relocs.iter().any(|r| {
                let rs = r.offset as usize;
                let re = rs.saturating_add(8);
                rs < end && re > start
            })
        };

        let read_le = |start: usize, len: usize| -> Option<u64> {
            if start.checked_add(len)? > bytes.len() || len == 0 || len > 8 {
                return None;
            }
            if overlaps_reloc(start, len) {
                return None;
            }
            let mut buf = [0u8; 8];
            buf[..len].copy_from_slice(&bytes[start..start + len]);
            Some(u64::from_le_bytes(buf))
        };

        // 1. Scalar / 1-word load (`1..=8` bytes) with no overlapping relocation.
        if let Some((bits, _)) = out.scalar_int_info(ty) {
            let n = bits.div_ceil(8) as usize;
            if let Some(val) = read_le(off, n) {
                Some(RodataFold::Scalar(val))
            } else {
                None
            }
        } else {
            None
        }
        .or_else(|| {
            let sa = out.types.size_align(ty)?;
            if sa.size >= 1 && sa.size <= 8 {
                if let Some(val) = read_le(off, sa.size as usize) {
                    return Some(RodataFold::Scalar(val));
                }
                if sa.size == 8
                    && let Some(r) = relocs.iter().find(|r| r.offset as usize == off)
                    && matches!(
                        out.types.shape(ty),
                        TypeShape::Reference { .. }
                            | TypeShape::RawPointer { .. }
                            | TypeShape::Int {
                                width: kfrc_body::IntegerWidth::W64,
                                ..
                            }
                            | TypeShape::Adt { .. }
                            | TypeShape::Tuple(_)
                            | TypeShape::Other { .. }
                    )
                {
                    return Some(RodataFold::SymPtr {
                        target: r.target.clone(),
                        addend: r.addend,
                    });
                }
                return None;
            }
            // 2. 2-word (`9..=16` byte) immutable `.rodata` fat pointer / struct / tuple / enum.
            if sa.size == 16
                && matches!(
                    out.types.shape(ty),
                    TypeShape::Reference { .. }
                        | TypeShape::RawPointer { .. }
                        | TypeShape::Adt { .. }
                        | TypeShape::Tuple(_)
                )
                && let Some(r) = relocs.iter().find(|r| r.offset as usize == off)
                && let Some(len_val) = read_le(off + 8, 8)
            {
                return Some(RodataFold::FatPtr {
                    target: r.target.clone(),
                    addend: r.addend,
                    len: len_val,
                });
            }
            if sa.size > 8 && sa.size <= 16 {
                // L16: Always read the full 8-byte low word (`w0`) for 9..=16B enums so payload
                // bytes packed in bytes `1..8` alongside a 1/2/4-byte tag are never zeroed!
                let w0 = if (out.types.enum_layout(ty).is_some()
                    || matches!(
                        out.types.shape(ty),
                        TypeShape::Adt { .. } | TypeShape::Tuple(_)
                    ))
                    && !matches!(out.types.shape(ty), TypeShape::Simd { .. })
                {
                    read_le(off, 8)?
                } else {
                    return None;
                };
                let rem = (sa.size as usize).saturating_sub(8);
                let w1 = if rem > 0 { read_le(off + 8, rem)? } else { 0 };
                return Some(RodataFold::TwoWords(w0, w1));
            }
            None
        })
    }?;

    match plan {
        RodataFold::Scalar(val) => {
            stats.constants_folded += 1;
            Some(emit_const_scalar(out, bb, val, ty, gvn))
        }
        RodataFold::SymPtr { target, addend } => {
            let sym_id = out.intern_symbol(&target);
            let cid = out.add_const(ConstData::SymbolAddress {
                symbol: sym_id,
                addend,
            });
            stats.constants_folded += 1;
            Some(out.append_inst(
                bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                ty,
                ValueFact::NonNull,
            ))
        }
        RodataFold::FatPtr {
            target,
            addend,
            len,
        } => {
            let u64_ty = out.types.intern_shape(kfrc_body::TypeShape::Int {
                width: kfrc_body::IntegerWidth::W64,
                signed: false,
            });
            let sym_id = out.intern_symbol(&target);
            let cid = out.add_const(ConstData::SymbolAddress {
                symbol: sym_id,
                addend,
            });
            let ptr_v = out.append_inst(
                bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                u64_ty,
                ValueFact::NonNull,
            );
            let len_v = emit_const_scalar(out, bb, len, u64_ty, gvn);
            let nrec = InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, ptr_v.0, len_v.0);
            stats.constants_folded += 1;
            Some(emit_gvn_inst(out, bb, nrec, ty, ValueFact::Unknown, gvn, stats))
        }
        RodataFold::TwoWords(w0, w1) => {
            let u64_ty = out.types.intern_shape(kfrc_body::TypeShape::Int {
                width: kfrc_body::IntegerWidth::W64,
                signed: false,
            });
            let c0 = emit_const_scalar(out, bb, w0, u64_ty, gvn);
            let c1 = emit_const_scalar(out, bb, w1, u64_ty, gvn);
            let nrec = InstRec::new(Opcode::PackWords, AliasDomain::NONE, 0, c0.0, c1.0);
            stats.constants_folded += 1;
            Some(emit_gvn_inst(out, bb, nrec, ty, ValueFact::Unknown, gvn, stats))
        }
    }
}


/// Inline small constant-length `memcpy`, `memmove`, and `memset` calls directly into
/// scalar `Load`/`Store` sequences (or `CopyBytes` for 33..=64B `memcpy`).
///
/// For `memmove` (and `memcpy` <= 32B), ALL chunk `Load`s are emitted BEFORE any `Store`,
/// making the transformation 100% overlap-safe while exposing the accesses to Mem2Reg/SROA,
/// load-store forwarding, and avoiding `crosses_call` register clobbering in hot loops!
#[allow(clippy::too_many_arguments)]
pub(super) fn try_inline_mem_intrinsic_call(
    out: &mut Function,
    bb: BlockId,
    symbol: &str,
    dst: ValueId,
    arg1: ValueId,
    len_v: ValueId,
    ret_ty: TyId,
    gvn: &mut HashMap<GvnKey, ValueId>,
    mem_cache: &mut HashMap<MemLocKey, CachedMemVal>,
    cur_escape: EscapeState,
    stats: &mut ForwardStats,
) -> Option<ValueId> {
    let n = const_scalar_of(out, len_v)?;
    let is_cold = out.blocks[bb.index()].is_cold;
    let ret_val = |out: &mut Function, dst: ValueId, ret_ty: TyId| -> ValueId {
        if out.types.size_align(ret_ty).is_some_and(|sa| sa.size == 0) {
            let cid = out.add_const(ConstData::ZeroSized);
            out.append_inst(
                bb,
                InstRec::new(Opcode::Const, AliasDomain::NONE, cid.0, 0, 0),
                ret_ty,
                ValueFact::Unknown,
            )
        } else if out.ty(dst) == ret_ty {
            dst
        } else {
            out.append_inst(
                bb,
                InstRec::new(
                    Opcode::Cast,
                    out.value_ptr_alias(dst),
                    kfrc_cfg_ir::ir::encode_cast(CastKind::Transmute),
                    dst.0,
                    0,
                ),
                ret_ty,
                out.fact(dst),
            )
        }
    };

    if n == 0 {
        stats.loads_forwarded += 1;
        return Some(ret_val(out, dst, ret_ty));
    }

    let dst_dom = {
        let d = out.value_ptr_alias(dst);
        if d.is_none() {
            AliasDomain::SHARED_UNKNOWN
        } else {
            d
        }
    };
    let unit_ty = out.types.intern(
        TypeShape::Unit,
        Some(kfrc_body::SizeAlign { size: 0, align: 1 }),
    );
    let intern_uint = |out: &mut Function, w: u32| -> TyId {
        let width = match w {
            1 => kfrc_body::IntegerWidth::W8,
            2 => kfrc_body::IntegerWidth::W16,
            4 => kfrc_body::IntegerWidth::W32,
            _ => kfrc_body::IntegerWidth::W64,
        };
        out.types.intern(
            TypeShape::Int {
                width,
                signed: false,
            },
            Some(kfrc_body::SizeAlign {
                size: u64::from(w),
                align: u64::from(w),
            }),
        )
    };

    match symbol {
        "memcpy" | "memmove" => {
            let max_inline = if is_cold { 16 } else { 32 };
            if n <= max_inline {
                let src = arg1;
                let src_dom = {
                    let d = out.value_ptr_alias(src);
                    if d.is_none() {
                        AliasDomain::SHARED_UNKNOWN
                    } else {
                        d
                    }
                };
                // Decompose `[0, n)` into greedy non-overlapping 8/4/2/1-byte chunks.
                let mut chunks: Vec<(u32, u32)> = Vec::with_capacity(6);
                let mut off = 0u32;
                let mut rem = n as u32;
                while rem > 0 {
                    let w = if rem >= 8 {
                        8
                    } else if rem >= 4 {
                        4
                    } else if rem >= 2 {
                        2
                    } else {
                        1
                    };
                    chunks.push((off, w));
                    off += w;
                    rem -= w;
                }
                // Phase 1: emit ALL Loads before any Store (100% overlap-safe for `memmove`!).
                let mut loaded: Vec<(u32, ValueId)> = Vec::with_capacity(chunks.len());
                for &(co, cw) in &chunks {
                    let cty = intern_uint(out, cw);
                    let lv = out.append_inst(
                        bb,
                        InstRec::new(Opcode::Load, src_dom, co, src.0, 0),
                        cty,
                        ValueFact::Unknown,
                    );
                    loaded.push((co, lv));
                }
                // Invalidate clobbered `mem_cache` entries for `dst_dom`.
                mem_cache.retain(|_, cached| {
                    !write_may_clobber_read(dst_dom, cached.domain, cur_escape)
                });
                // Phase 2: emit ALL Stores.
                for &(co, lv) in &loaded {
                    out.append_inst(
                        bb,
                        InstRec::new(Opcode::Store, dst_dom, co, dst.0, lv.0),
                        unit_ty,
                        ValueFact::Unknown,
                    );
                }
                stats.loads_forwarded += 1;
                return Some(ret_val(out, dst, ret_ty));
            }
            if symbol == "memcpy" && !is_cold && n <= 64 {
                let (start, len) = out.push_extra(&[dst.0, arg1.0, len_v.0]);
                mem_cache.retain(|_, cached| {
                    !write_may_clobber_read(dst_dom, cached.domain, cur_escape)
                });
                out.append_inst(
                    bb,
                    InstRec::new(Opcode::CopyBytes, dst_dom, 1, start, len),
                    unit_ty,
                    ValueFact::Unknown,
                );
                stats.loads_forwarded += 1;
                return Some(ret_val(out, dst, ret_ty));
            }
            None
        }
        "memset" => {
            let const_byte = const_scalar_of(out, arg1).map(|v| (v & 0xff) as u64);
            let max_inline = if is_cold {
                16
            } else if const_byte.is_some() {
                64
            } else {
                32
            };
            if n > max_inline {
                return None;
            }
            let mut chunks: Vec<(u32, u32)> = Vec::with_capacity(8);
            let mut off = 0u32;
            let mut rem = n as u32;
            while rem > 0 {
                let w = if rem >= 8 {
                    8
                } else if rem >= 4 {
                    4
                } else if rem >= 2 {
                    2
                } else {
                    1
                };
                chunks.push((off, w));
                off += w;
                rem -= w;
            }
            mem_cache.retain(|_, cached| {
                !write_may_clobber_read(dst_dom, cached.domain, cur_escape)
            });
            if let Some(byte) = const_byte {
                let splat64 = byte.wrapping_mul(0x0101_0101_0101_0101u64);
                for &(co, cw) in &chunks {
                    let cty = intern_uint(out, cw);
                    let mask = if cw == 8 {
                        u64::MAX
                    } else {
                        (1u64 << (cw * 8)) - 1
                    };
                    let sv = emit_const_scalar(out, bb, splat64 & mask, cty, gvn);
                    out.append_inst(
                        bb,
                        InstRec::new(Opcode::Store, dst_dom, co, dst.0, sv.0),
                        unit_ty,
                        ValueFact::Unknown,
                    );
                }
            } else {
                // Runtime byte value: compute `splat64 = (val & 0xff) * 0x0101_0101_0101_0101` once.
                let u64_ty = intern_uint(out, 8);
                let val64 = if out.ty(arg1) == u64_ty {
                    arg1
                } else {
                    out.append_inst(
                        bb,
                        InstRec::new(
                            Opcode::Cast,
                            AliasDomain::NONE,
                            kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                            arg1.0,
                            0,
                        ),
                        u64_ty,
                        ValueFact::Unknown,
                    )
                };
                let c_ff = emit_const_scalar(out, bb, 0xff, u64_ty, gvn);
                let byte64 = emit_gvn_inst(
                    out,
                    bb,
                    InstRec::new(
                        Opcode::BinOp,
                        AliasDomain::NONE,
                        encode_binop(BinaryOp::BitAnd),
                        val64.0,
                        c_ff.0,
                    ),
                    u64_ty,
                    ValueFact::UnsignedRange { min: 0, max: 255 },
                    gvn,
                    stats,
                );
                let splat64 = if n >= 2 {
                    let c_rep = emit_const_scalar(out, bb, 0x0101_0101_0101_0101, u64_ty, gvn);
                    emit_gvn_inst(
                        out,
                        bb,
                        InstRec::new(
                            Opcode::BinOp,
                            AliasDomain::NONE,
                            encode_binop(BinaryOp::Mul),
                            byte64.0,
                            c_rep.0,
                        ),
                        u64_ty,
                        ValueFact::Unknown,
                        gvn,
                        stats,
                    )
                } else {
                    byte64
                };
                for &(co, cw) in &chunks {
                    let cty = intern_uint(out, cw);
                    let sv = if cw == 8 {
                        splat64
                    } else {
                        out.append_inst(
                            bb,
                            InstRec::new(
                                Opcode::Cast,
                                AliasDomain::NONE,
                                kfrc_cfg_ir::ir::encode_cast(CastKind::IntToInt),
                                splat64.0,
                                0,
                            ),
                            cty,
                            ValueFact::Unknown,
                        )
                    };
                    out.append_inst(
                        bb,
                        InstRec::new(Opcode::Store, dst_dom, co, dst.0, sv.0),
                        unit_ty,
                        ValueFact::Unknown,
                    );
                }
            }
            stats.loads_forwarded += 1;
            Some(ret_val(out, dst, ret_ty))
        }
        _ => None,
    }
}

#[test]
fn slice_view_observes_the_last_overlapping_store() {
    use kfrc_body::{FunctionAbi, IntegerWidth, Mutability, PassMode, RecordedTypes, SizeAlign};
    let mut t = RecordedTypes::new();
    let byte = t.intern(TypeShape::Int { width: IntegerWidth::W8, signed: false },
        Some(SizeAlign { size: 1, align: 1 }));
    let word = t.intern(TypeShape::Int { width: IntegerWidth::Pointer, signed: false },
        Some(SizeAlign { size: 8, align: 8 }));
    let text = t.intern_shape(TypeShape::Str);
    let bytes = t.intern_shape(TypeShape::Slice { element: byte });
    let [ptr, slice, view] = [(byte, 8), (bytes, 16), (text, 16)].map(|(pointee, size)| {
        t.intern(TypeShape::RawPointer { pointee, mutability: Mutability::Mut },
            Some(SizeAlign { size, align: 8 }))
    });
    let mut f = Function::new("slice_view", FunctionAbi {
        args: vec![PassMode::Direct; 3], ret: PassMode::Direct, c_variadic: false,
    }, byte, t);
    let p = f.add_param(ptr, ValueFact::Unknown, 2);
    let a = f.add_param(byte, ValueFact::Unknown, 0);
    let b = f.add_param(byte, ValueFact::Unknown, 0);
    let bb = f.new_block();
    let len = crate::reducers::emit_scalar_const(&mut f, bb, 2, word);
    let alias = AliasDomain::SHARED_UNKNOWN;
    let store = |offset, v| InstRec::new(Opcode::Store, alias, offset, p.0, v);
    f.append_inst(bb, store(0, a.0), byte, ValueFact::Unknown);
    let s = f.append_inst(bb, InstRec::new(Opcode::MakeSlice, alias, 0, p.0, len.0),
        slice, ValueFact::Unknown);
    let cast = kfrc_cfg_ir::ir::encode_cast(CastKind::Transmute);
    let v = f.append_inst(bb, InstRec::new(Opcode::Cast, alias, cast, s.0, 0), view, ValueFact::Unknown);
    let data = f.append_inst(bb, InstRec::new(Opcode::Field, alias, 0, v.0, 0), ptr, ValueFact::Unknown);
    for (offset, expected) in [(0, 2), (1, 1)] {
        let mut f = f.clone();
        f.append_inst(bb, store(offset, b.0), byte, ValueFact::Unknown);
        let value = f.append_inst(bb, InstRec::new(Opcode::Load, alias, 0, data.0, 0),
            byte, ValueFact::Unknown);
        f.set_term(bb, Terminator::Return(Some(value)));
        f.analyze_cfg_and_escapes();
        f.recompute_uses();
        let (out, _) = fused_forward_reduce(f, None, &NoCallees, false);
        assert_eq!(out.blocks[0].term, Terminator::Return(Some(out.param_values[expected])));
    }
}

