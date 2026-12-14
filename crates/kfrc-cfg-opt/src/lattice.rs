//! Unified Combined Optimistic Lattice (Issue #24 P1.3).
//!
//! Solves SCCP (block reachability + exact constants), integer range analysis (`[min, max]`),
//! bitwise `KnownBits` (`known_zero` / `known_one`), and `enum` active variant bitmask in a
//! **single sparse optimistic fixpoint**, eliminating redundant multi-pass iteration while
//! discovering strictly stronger dead-branch and tag-check eliminations.

use kfrc_body::{BinaryOp, CastKind, TypeOracle, TypeShape, UnaryOp};

use kfrc_cfg_ir::ir::{
    BlockId, ConstData, Function, Opcode, Terminator, ValueFact, ValueId, decode_binop,
    decode_cast, decode_unop,
};

/// Joint abstract domain element for one SSA value.
///
/// Lattice order: `Top` (unvisited/optimistic) ⊑ `Fact(...)` ⊑ `Bottom` (overdefined).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LatticeVal {
    /// Optimistic unvisited value (executable paths not yet seen).
    Top,
    /// Abstract integer / scalar / enum fact combining exact value, range, known bits,
    /// and active enum variant mask simultaneously.
    Known {
        /// Bits proven to be 0 (`1` bit means "known 0").
        known_zero: u64,
        /// Bits proven to be 1 (`1` bit means "known 1").
        known_one: u64,
        /// Unsigned inclusive range `[umin, umax]`.
        umin: u64,
        umax: u64,
        /// Active enum variant bitmask (`0` = not an enum or unanalyzed; bit `v` = variant `v` possible).
        variant_mask: u64,
        /// Proven non-null pointer/reference.
        non_null: bool,
    },
    /// Overdefined (no useful constraint).
    Bottom,
}

impl LatticeVal {
    pub const fn constant(v: u64) -> Self {
        Self::Known {
            known_zero: !v,
            known_one: v,
            umin: v,
            umax: v,
            variant_mask: 0,
            non_null: v != 0,
        }
    }

    pub const fn variant(v: u32) -> Self {
        let mask = if v < 64 { 1u64 << v } else { u64::MAX };
        Self::Known {
            known_zero: 0,
            known_one: 0,
            umin: 0,
            umax: u64::MAX,
            variant_mask: mask,
            non_null: false,
        }
    }

    pub const fn range(umin: u64, umax: u64) -> Self {
        let mut known_zero = 0u64;
        if umax < u64::MAX {
            let highest_diff = (umin ^ umax).leading_zeros();
            if highest_diff > 0 {
                let prefix_mask = if highest_diff == 64 {
                    u64::MAX
                } else {
                    !((1u64 << (64 - highest_diff)) - 1)
                };
                known_zero = (!umax) & prefix_mask;
            }
        }
        let known_one = if umin == umax { umin } else { 0 };
        Self::Known {
            known_zero,
            known_one,
            umin,
            umax,
            variant_mask: 0,
            non_null: umin > 0,
        }
    }

    /// If all 64 bits are determined (or `umin == umax`), returns the exact constant.
    #[inline]
    pub const fn as_const(self) -> Option<u64> {
        match self {
            Self::Known {
                known_zero,
                known_one,
                umin,
                umax,
                ..
            } => {
                if umin == umax {
                    Some(umin)
                } else if (known_zero | known_one) == u64::MAX {
                    Some(known_one)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// If exactly one enum variant bit is set, returns that active variant index.
    #[inline]
    pub const fn as_single_variant(self) -> Option<u32> {
        match self {
            Self::Known { variant_mask, .. } if variant_mask.is_power_of_two() => {
                Some(variant_mask.trailing_zeros())
            }
            _ => None,
        }
    }

    /// Lattice join (`⊔`): monotone, commutative, associative, finite height.
    pub const fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Top, x) | (x, Self::Top) => x,
            (Self::Bottom, _) | (_, Self::Bottom) => Self::Bottom,
            (
                Self::Known {
                    known_zero: z1,
                    known_one: o1,
                    umin: min1,
                    umax: max1,
                    variant_mask: vm1,
                    non_null: nn1,
                },
                Self::Known {
                    known_zero: z2,
                    known_one: o2,
                    umin: min2,
                    umax: max2,
                    variant_mask: vm2,
                    non_null: nn2,
                },
            ) => {
                let known_zero = z1 & z2;
                let known_one = o1 & o2;
                let umin = if min1 < min2 { min1 } else { min2 };
                let umax = if max1 > max2 { max1 } else { max2 };
                let variant_mask = if vm1 == 0 || vm2 == 0 { 0 } else { vm1 | vm2 };
                let non_null = nn1 && nn2;
                if known_zero == 0
                    && known_one == 0
                    && umin == 0
                    && umax == u64::MAX
                    && (variant_mask == 0 || variant_mask == u64::MAX)
                    && !non_null
                {
                    Self::Bottom
                } else {
                    Self::Known {
                        known_zero,
                        known_one,
                        umin,
                        umax,
                        variant_mask,
                        non_null,
                    }
                }
            }
        }
    }

    pub fn to_value_fact(self) -> ValueFact {
        if let Some(c) = self.as_const() {
            return ValueFact::Const(c);
        }
        if let Some(v) = self.as_single_variant() {
            return ValueFact::KnownVariant(v);
        }
        match self {
            Self::Known {
                umin,
                umax,
                non_null,
                ..
            } => {
                if umin > 0 || umax < u64::MAX {
                    ValueFact::UnsignedRange {
                        min: umin,
                        max: umax,
                    }
                } else if non_null {
                    ValueFact::NonNull
                } else {
                    ValueFact::Unknown
                }
            }
            _ => ValueFact::Unknown,
        }
    }
}

/// Result of running the Unified Combined Optimistic Lattice pass.
#[derive(Clone, Debug)]
pub struct LatticeResult {
    pub values: Vec<LatticeVal>,
    pub semantic: Vec<crate::semantic::SemanticVal>,
    pub reachable_blocks: Vec<bool>,
    pub iterations: u32,
}

/// Solve SCCP + Range + KnownBits + Enum Active Variant Mask in one sparse optimistic fixpoint
/// and commit discovered facts back into `func.facts`.
pub fn solve_combined_lattice(func: &mut Function) -> LatticeResult {
    let n_blocks = func.blocks.len();
    let n_vals = func.num_insts();
    let mut vals = vec![LatticeVal::Top; n_vals];
    let mut reachable = vec![false; n_blocks];

    // Seed entry parameters from producer-certified Rust type validity (`ScalarValidRange`,
    // `char <= 0x10FFFF`, `bool <= 1`, `&T` non-null) and existing side-column facts!
    for &p in &func.param_values {
        let ty = func.ty(p);
        let type_lv = lattice_from_type(func, ty);
        let fact_lv = match func.fact(p) {
            ValueFact::Const(c) => LatticeVal::constant(c),
            ValueFact::KnownVariant(v) => LatticeVal::variant(v),
            ValueFact::UnsignedRange { min, max } => LatticeVal::range(min, max),
            ValueFact::NonNull => LatticeVal::Known {
                known_zero: 0,
                known_one: 0,
                umin: 1,
                umax: u64::MAX,
                variant_mask: 0,
                non_null: true,
            },
            _ => LatticeVal::Bottom,
        };
        vals[p.index()] = match (type_lv, fact_lv) {
            (t, LatticeVal::Bottom) => t,
            (LatticeVal::Bottom, f) => f,
            (
                LatticeVal::Known {
                    known_zero: tz,
                    known_one: to,
                    umin: tmin,
                    umax: tmax,
                    variant_mask: tvm,
                    non_null: tnn,
                },
                LatticeVal::Known {
                    known_zero: fz,
                    known_one: fo,
                    umin: fmin,
                    umax: fmax,
                    variant_mask: fvm,
                    non_null: fnn,
                },
            ) => {
                // Intersect (meet) producer type knowledge (e.g. alignment `known_zero` on `&u64`)
                // with side-column `ValueFact` without losing either!
                let kz = tz | fz;
                let ko = to | fo;
                if (kz & ko) != 0 {
                    fact_lv
                } else {
                    let umin = tmin.max(fmin);
                    let umax = tmax.min(fmax);
                    if umin <= umax {
                        LatticeVal::Known {
                            known_zero: kz,
                            known_one: ko,
                            umin,
                            umax,
                            variant_mask: if fvm != 0 { fvm } else { tvm },
                            non_null: tnn || fnn || umin > 0,
                        }
                    } else {
                        fact_lv
                    }
                }
            }
            (_, f) => f,
        };
    }

    let rpo = func.compute_rpo();
    if !rpo.is_empty() {
        reachable[rpo[0].index()] = true;
    }

    let mut iterations = 0u32;
    let mut changed = true;
    // Cap fixpoint rounds for worst-case O(N) compile time guarantee (widening to Bottom if needed).
    const MAX_ROUNDS: u32 = 8;

    let mut scoped_inputs = Vec::new();
    while changed && iterations < MAX_ROUNDS {
        changed = false;
        iterations += 1;

        for &bb in &rpo {
            if !reachable[bb.index()] {
                continue;
            }
            let block = &func.blocks[bb.index()];

            let mut assumed_false = false;
            for &v in &block.insts {
                let rec = func.inst(v);
                if rec.is_dead() {
                    continue;
                }
                if rec.op == Opcode::Assume {
                    let cond = ValueId(rec.a);
                    if vals[cond.index()].as_const() == Some(0) {
                        assumed_false = true;
                        break;
                    }
                    if let Some((x, narrower)) = assumed_integer_range(func, cond, &vals) {
                        scoped_inputs.push((x, std::mem::replace(&mut vals[x.index()], narrower)));
                    }
                }
                let next = eval_inst_lattice(func, v, &vals);
                let merged = if iterations >= MAX_ROUNDS - 1 && next != vals[v.index()] {
                    // Widen to Bottom on last round to guarantee fast convergence on loops.
                    LatticeVal::Bottom
                } else {
                    vals[v.index()].join(next)
                };
                if merged != vals[v.index()] {
                    vals[v.index()] = merged;
                    changed = true;
                }
            }
            if assumed_false {
                for (x, original) in scoped_inputs.drain(..).rev() {
                    vals[x.index()] = original.join(vals[x.index()]);
                }
                continue;
            }

            // Propagate reachability and block-argument values along feasible outgoing edges only!
            let propagate_edge = |target_bb: BlockId,
                                  args: &[ValueId],
                                  reachable: &mut [bool],
                                  vals: &mut [LatticeVal],
                                  changed: &mut bool| {
                if !reachable[target_bb.index()] {
                    reachable[target_bb.index()] = true;
                    *changed = true;
                }
                let dst_params = &func.blocks[target_bb.index()].params;
                for (&pid, &aid) in dst_params.iter().zip(args.iter()) {
                    let incoming = vals[aid.index()];
                    let merged = if iterations >= MAX_ROUNDS - 1 && incoming != vals[pid.index()] {
                        LatticeVal::Bottom
                    } else {
                        vals[pid.index()].join(incoming)
                    };
                    if merged != vals[pid.index()] {
                        vals[pid.index()] = merged;
                        *changed = true;
                    }
                }
            };

            match &block.term {
                Terminator::Goto(t) => {
                    propagate_edge(
                        t.block,
                        func.edge_arg_slice(t.args),
                        &mut reachable,
                        &mut vals,
                        &mut changed,
                    );
                }
                Terminator::Branch {
                    cond,
                    then_target,
                    else_target,
                } => {
                    let cv = vals[cond.index()];
                    match cv.as_const() {
                        Some(0) => propagate_edge(
                            else_target.block,
                            func.edge_arg_slice(else_target.args),
                            &mut reachable,
                            &mut vals,
                            &mut changed,
                        ),
                        Some(_) => propagate_edge(
                            then_target.block,
                            func.edge_arg_slice(then_target.args),
                            &mut reachable,
                            &mut vals,
                            &mut changed,
                        ),
                        None if cv != LatticeVal::Top => {
                            propagate_edge(
                                then_target.block,
                                func.edge_arg_slice(then_target.args),
                                &mut reachable,
                                &mut vals,
                                &mut changed,
                            );
                            propagate_edge(
                                else_target.block,
                                func.edge_arg_slice(else_target.args),
                                &mut reachable,
                                &mut vals,
                                &mut changed,
                            );
                        }
                        None => {}
                    }
                }
                Terminator::Switch {
                    discriminant,
                    cases,
                    otherwise,
                } => {
                    let dv = vals[discriminant.index()];
                    if let Some(d) = dv.as_const() {
                        if let Some(&(_, t)) = cases.iter().find(|&&(k, _)| k == d) {
                            propagate_edge(
                                t.block,
                                func.edge_arg_slice(t.args),
                                &mut reachable,
                                &mut vals,
                                &mut changed,
                            );
                        } else {
                            propagate_edge(
                                otherwise.block,
                                func.edge_arg_slice(otherwise.args),
                                &mut reachable,
                                &mut vals,
                                &mut changed,
                            );
                        }
                    } else if dv != LatticeVal::Top {
                        // A2 (`rust-semantics.md`): Prune unreachable enum `Switch` arms using
                        // producer-certified `inhabited_variants` (e.g. `Result<T, Infallible>`).
                        let inhabited_discs: Option<Vec<u64>> = {
                            let drec = func.inst(*discriminant);
                            if drec.op == Opcode::Discriminant {
                                let base_ty = func.ty(ValueId(drec.a));
                                let disc_ty = func.ty(*discriminant);
                                func.types.semantic().inhabited_variants(base_ty).map(|vs| {
                                    vs.iter()
                                        .map(|&vi| {
                                            let disc = func
                                                .types
                                                .semantic()
                                                .discriminant(base_ty, vi)
                                                .unwrap_or(u128::from(vi));
                                            kfrc_cfg_ir::abi::normalize_disc_for_ty(
                                                func, disc_ty, disc,
                                            )
                                        })
                                        .collect()
                                })
                            } else {
                                None
                            }
                        };
                        let disc_is_signed_int = matches!(
                            func.types.shape(func.ty(*discriminant)),
                            TypeShape::Int { signed: true, .. }
                        );
                        let key_feasible = |k: u64| -> bool {
                            if let Some(ref inh) = inhabited_discs
                                && !inh.contains(&k)
                            {
                                return false;
                            }
                            if disc_is_signed_int {
                                return true;
                            }
                            match dv {
                                LatticeVal::Known {
                                    known_zero,
                                    known_one,
                                    umin,
                                    umax,
                                    ..
                                } => {
                                    k >= umin
                                        && k <= umax
                                        && (k & known_zero) == 0
                                        && (k & known_one) == known_one
                                }
                                _ => true,
                            }
                        };
                        for &(k, t) in cases {
                            if !key_feasible(k) {
                                continue;
                            }
                            propagate_edge(
                                t.block,
                                func.edge_arg_slice(t.args),
                                &mut reachable,
                                &mut vals,
                                &mut changed,
                            );
                        }
                        let otherwise_reachable = match inhabited_discs {
                            Some(ref inh) => inh
                                .iter()
                                .any(|&d| key_feasible(d) && !cases.iter().any(|&(k, _)| k == d)),
                            None if !disc_is_signed_int => match dv {
                                LatticeVal::Known {
                                    known_zero,
                                    known_one,
                                    umin,
                                    umax,
                                    ..
                                } if umax >= umin && umax - umin <= 64 => (umin..=umax).any(|v| {
                                    (v & known_zero) == 0
                                        && (v & known_one) == known_one
                                        && !cases.iter().any(|&(k, _)| k == v)
                                }),
                                _ => true,
                            },
                            None => true,
                        };
                        if otherwise_reachable {
                            propagate_edge(
                                otherwise.block,
                                func.edge_arg_slice(otherwise.args),
                                &mut reachable,
                                &mut vals,
                                &mut changed,
                            );
                        }
                    }
                }
                Terminator::Return(_) | Terminator::Trap { .. } | Terminator::Unreachable => {}
            }
            // Restore block-local `Assume` narrowings after evaluating this block's
            // terminator and outgoing edge arguments, preserving any self-loop joins.
            for (x, original) in scoped_inputs.drain(..).rev() {
                vals[x.index()] = original.join(vals[x.index()]);
            }
        }
    }

    // Soundness guard: if fixpoint did not converge within `MAX_ROUNDS`, newly widened
    // values or edges on the final round were not propagated downstream. Fall back
    // conservatively so downstream dead-block elimination and const folding stay sound.
    if changed {
        vals.fill(LatticeVal::Bottom);
        reachable.fill(true);
    }

    // Write refined facts back to `func.facts` side column.
    for (i, &lv) in vals.iter().enumerate() {
        let fact = lv.to_value_fact();
        if fact != ValueFact::Unknown {
            func.facts_mut()[i] = fact;
        }
    }

    let semantic = if kfrc_cfg_ir::PassEnv::get().is_disabled("semantic_lattice_v2") {
        Vec::new()
    } else {
        let verify = kfrc_cfg_ir::PassEnv::get().verify;
        let mut sem = Vec::with_capacity(vals.len());
        for (vi, &lv) in vals.iter().enumerate() {
            let v = ValueId(vi as u32);
            let shape = func.types.shape(func.ty(v));
            let sv = if matches!(shape, TypeShape::Float { .. }) {
                crate::semantic::SemanticVal::Bottom
            } else {
                let mut facts = match lv {
                    LatticeVal::Top => {
                        sem.push(crate::semantic::SemanticVal::Top);
                        continue;
                    }
                    LatticeVal::Bottom => crate::semantic::SemanticFacts::UNCONSTRAINED,
                    LatticeVal::Known {
                        known_zero,
                        known_one,
                        umin,
                        umax,
                        variant_mask,
                        non_null,
                    } => {
                        let mut f = crate::semantic::SemanticFacts::UNCONSTRAINED;
                        f.known_zero = known_zero;
                        f.known_one = known_one;
                        f.umin = umin;
                        f.umax = umax;
                        f.variant_mask = variant_mask;
                        f.non_null = non_null;
                        f.normalize()
                    }
                };
                if let Some(seeded) = crate::semantic::seed_value_facts(func, v)
                    && let Some(m) = facts.meet(seeded)
                {
                    facts = m;
                }
                if verify {
                    debug_assert!(
                        facts.is_consistent_for_shape(shape),
                        "SemanticFacts inconsistent for {:?} ({:?}): {:?}",
                        v,
                        shape,
                        facts
                    );
                }
                crate::semantic::SemanticVal::Known(facts)
            };
            sem.push(sv);
        }
        sem
    };

    LatticeResult {
        values: vals,
        semantic,
        reachable_blocks: reachable,
        iterations,
    }
}

/// Intersect a scalar operand with an explicit unsigned comparison. Only a
/// literal RHS is accepted, so optimistic values from a partial loop iteration
/// cannot become a permanent restriction.
fn assumed_integer_range(func: &Function, cond: ValueId, vals: &[LatticeVal]) -> Option<(ValueId, LatticeVal)> {
    let cmp = func.inst(cond);
    if cmp.op != Opcode::BinOp || cmp.is_signed() { return None; }
    let (x, rhs) = (ValueId(cmp.a), ValueId(cmp.b));
    let (bits, signed) = func.scalar_int_info(func.ty(x))?;
    if signed || !(1..=64).contains(&bits) || func.ty(rhs) != func.ty(x) { return None; }
    let literal = func.inst(rhs);
    if literal.op != Opcode::Const { return None; }
    let ConstData::Scalar(c) = func.consts[literal.aux as usize] else { return None };
    let mask = u64::MAX >> (64 - bits);
    let bound = c as u64 & mask;
    let (lower, upper) = match decode_binop(cmp.aux) {
        BinaryOp::Lt => (0, bound.checked_sub(1)?),
        BinaryOp::Le => (0, bound),
        BinaryOp::Gt => (bound.checked_add(1)?, mask),
        BinaryOp::Ge => (bound, mask),
        BinaryOp::Eq => (bound, bound),
        BinaryOp::Ne if bound == 0 => (1, mask),
        _ => return None,
    };
    let old = vals[x.index()];
    if old == LatticeVal::Top { return None; }
    let (kz, ko, lo, hi) = unpack_bits_range(old);
    let (lo, hi) = (lo.max(lower), hi.min(upper));
    if lo > hi { return None; }
    let LatticeVal::Known { known_zero, known_one, .. } = LatticeVal::range(lo, hi) else { unreachable!() };
    let new = LatticeVal::Known {
        known_zero: kz | known_zero, known_one: ko | known_one, umin: lo, umax: hi,
        variant_mask: 0, non_null: lo != 0,
    };
    (new != old).then_some((x, new))
}

fn eval_inst_lattice(func: &Function, v: ValueId, vals: &[LatticeVal]) -> LatticeVal {
    let rec = func.inst(v);
    match rec.op {
        Opcode::Const => match &func.consts[rec.aux as usize] {
            ConstData::Scalar(c) => {
                // L13: Never attach integer Const/UnsignedRange/NonNull lattice facts to IEEE-754 floats.
                if matches!(func.types.shape(func.ty(v)), TypeShape::Float { .. })
                    || func
                        .types
                        .size_align(func.ty(v))
                        .is_some_and(|sa| sa.size > 8)
                {
                    LatticeVal::Bottom
                } else {
                    LatticeVal::constant(*c as u64)
                }
            }
            ConstData::ZeroSized => LatticeVal::constant(0),
            ConstData::VecZero => LatticeVal::Bottom,
            ConstData::SymbolAddress { symbol, addend } => {
                // L51: An unresolved weak extern symbol with zero addend may be null!
                if *addend == 0 && func.is_weak_extern_symbol(*symbol) {
                    LatticeVal::Bottom
                } else {
                    LatticeVal::Known {
                        known_zero: 0,
                        known_one: 0,
                        umin: 1,
                        umax: u64::MAX,
                        variant_mask: 0,
                        non_null: true,
                    }
                }
            }
        },
        Opcode::Copy => vals[rec.a as usize],
        Opcode::MakeVariant => LatticeVal::variant(rec.aux),
        Opcode::Discriminant => {
            // A2 (`rust-semantics.md`): Fold `Discriminant` immediately when `inhabited_variants`
            // has <= 1 inhabited variant (e.g. `Result<T, Infallible>`, `Option<Infallible>`).
            let base_ty = func.ty(ValueId(rec.a));
            let dst_ty = func.ty(v);
            if let Some(inh) = func.types.semantic().inhabited_variants(base_ty) {
                if inh.is_empty() {
                    return LatticeVal::Top;
                }
                if inh.len() == 1 {
                    let only_v = inh[0];
                    let disc = func
                        .types
                        .semantic()
                        .discriminant(base_ty, only_v)
                        .unwrap_or(u128::from(only_v));
                    return LatticeVal::constant(kfrc_cfg_ir::abi::normalize_disc_for_ty(
                        func, dst_ty, disc,
                    ));
                }
            }
            let src = vals[rec.a as usize];
            if let Some(var) = src.as_single_variant() {
                let disc = func
                    .types
                    .semantic()
                    .discriminant(func.ty(ValueId(rec.a)), var)
                    .unwrap_or(u128::from(var));
                LatticeVal::constant(kfrc_cfg_ir::abi::normalize_disc_for_ty(func, func.ty(v), disc))
            } else if let Some(c) = src.as_const() {
                let base_ty = func.ty(ValueId(rec.a));
                let dst_ty = func.ty(v);
                if let Some(el) = func.types.enum_layout(base_ty) {
                    match &el.encoding {
                        kfrc_body::TagEncoding::Single { discriminant, .. } => {
                            LatticeVal::constant(kfrc_cfg_ir::abi::normalize_disc_for_ty(
                                func,
                                dst_ty,
                                *discriminant,
                            ))
                        }
                        kfrc_body::TagEncoding::Direct { .. } => {
                            LatticeVal::constant(kfrc_cfg_ir::abi::normalize_disc_for_ty(
                                func,
                                dst_ty,
                                u128::from(c),
                            ))
                        }
                        kfrc_body::TagEncoding::Niche { .. } => {
                            if let Some((_, disc)) =
                                kfrc_cfg_ir::abi::decode_niche_variant(&func.types, base_ty, u128::from(c))
                            {
                                LatticeVal::constant(kfrc_cfg_ir::abi::normalize_disc_for_ty(
                                    func,
                                    dst_ty,
                                    u128::from(disc),
                                ))
                            } else {
                                LatticeVal::Bottom
                            }
                        }
                        kfrc_body::TagEncoding::Empty => LatticeVal::Bottom,
                    }
                } else {
                    LatticeVal::constant(c)
                }
            } else if matches!(
                src,
                LatticeVal::Known {
                    non_null: true,
                    ..
                } | LatticeVal::Known { umin: 1.., .. }
            ) {
                let base_ty = func.ty(ValueId(rec.a));
                let dst_ty = func.ty(v);
                if func.types.size_align(base_ty).is_some_and(|sa| sa.size == 8)
                    && let Some(el) = func.types.enum_layout(base_ty)
                    && el.tag.is_some_and(|t| t.offset == 0)
                    && let kfrc_body::TagEncoding::Niche {
                        untagged_variant,
                        niche_variants,
                        niche_start,
                    } = &el.encoding
                    && *niche_start == 0
                    && niche_variants.start() == niche_variants.end()
                {
                    let disc = func
                        .types
                        .semantic()
                        .discriminant(base_ty, *untagged_variant)
                        .unwrap_or(u128::from(*untagged_variant));
                    LatticeVal::constant(kfrc_cfg_ir::abi::normalize_disc_for_ty(func, dst_ty, disc))
                } else {
                    lattice_from_type(func, dst_ty)
                }
            } else if !kfrc_cfg_ir::PassEnv::get().is_disabled("rust_validity_facts") {
                let base_v = ValueId(rec.a);
                let base_ty = func.ty(base_v);
                let dst_ty = func.ty(v);
                if kfrc_cfg_ir::summary::mem_access_bytes(func, base_ty) == 1
                    && let Some(el) = func.types.enum_layout(base_ty)
                    && let kfrc_body::TagEncoding::Niche {
                        untagged_variant,
                        niche_variants,
                        niche_start,
                    } = &el.encoding
                {
                    let inner_vr = func.types.scalar_valid_range(base_ty).or_else(|| {
                        let br = func.inst(base_v);
                        if br.op == Opcode::Cast
                            && decode_cast(br.aux) == CastKind::Transmute
                            && kfrc_cfg_ir::summary::mem_access_bytes(
                                func,
                                func.ty(ValueId(br.a)),
                            ) == 1
                        {
                            func.types.scalar_valid_range(func.ty(ValueId(br.a)))
                        } else {
                            None
                        }
                    });
                    if let Some(vr) = inner_vr
                        && vr.bits() == 8
                        && !vr.is_full()
                    {
                        let n_niches = (*niche_variants.end() - *niche_variants.start()) as u128;
                        let all_niches_excluded = (0..=n_niches).all(|i| {
                            let niche_byte = niche_start.wrapping_add(i) & 0xff;
                            !vr.contains(niche_byte)
                        });
                        if all_niches_excluded {
                            let disc = func
                                .types
                                .semantic()
                                .discriminant(base_ty, *untagged_variant)
                                .unwrap_or(u128::from(*untagged_variant));
                            return LatticeVal::constant(kfrc_cfg_ir::abi::normalize_disc_for_ty(
                                func, dst_ty, disc,
                            ));
                        }
                    }
                }
                lattice_from_type(func, dst_ty)
            } else {
                lattice_from_type(func, func.ty(v))
            }
        }
        Opcode::SliceLen => {
            let mut base = ValueId(rec.a);
            for _ in 0..6 {
                let brec = func.inst(base);
                if brec.op == Opcode::Copy
                    || (brec.op == Opcode::Cast
                        && matches!(
                            kfrc_cfg_ir::ir::decode_cast(brec.aux),
                            CastKind::PtrToPtr | CastKind::Transmute
                        ))
                {
                    base = ValueId(brec.a);
                } else {
                    break;
                }
            }
            let brec = func.inst(base);
            if brec.op == Opcode::MakeSlice || brec.op == Opcode::PackWords {
                vals[brec.b as usize]
            } else if brec.op == Opcode::MakeAggregate && brec.b >= 2 {
                let fields = func.extra_slice(brec.a, brec.b);
                vals[fields[1] as usize]
            } else {
                // Static array length from type shape (`[T; N]` or `&[T; N]`), or A3 non-ZST
                // Rust slice upper bound `0..=isize::MAX / elem_size` (STRICTLY excluding ZST `&[()]`!).
                let slice_shape = match func.types.shape(func.ty(ValueId(rec.a))) {
                    TypeShape::Array { length, .. } => return LatticeVal::constant(*length),
                    TypeShape::Reference { pointee, .. }
                    | TypeShape::RawPointer { pointee, .. } => func.types.shape(*pointee),
                    other => other,
                };
                match slice_shape {
                    TypeShape::Array { length, .. } => LatticeVal::constant(*length),
                    TypeShape::Str => LatticeVal::range(0, i64::MAX as u64),
                    TypeShape::Slice { element } => {
                        if let Some(sa) = func.types.size_align(*element)
                            && sa.size > 0
                        {
                            LatticeVal::range(0, (i64::MAX as u64) / sa.size)
                        } else {
                            // ZST slice (`elem_size == 0`, e.g. `&[()]`) may legally have length up to `usize::MAX`!
                            LatticeVal::Bottom
                        }
                    }
                    _ => LatticeVal::Bottom,
                }
            }
        }
        Opcode::SlicePtr => {
            let src_ty = func.ty(ValueId(rec.a));
            if matches!(func.types.shape(src_ty), TypeShape::Reference { .. }) {
                let align_mask = guaranteed_ref_align_mask(func, src_ty);
                LatticeVal::Known {
                    known_zero: align_mask,
                    known_one: 0,
                    umin: (align_mask + 1).max(1),
                    umax: !align_mask,
                    variant_mask: 0,
                    non_null: true,
                }
            } else {
                LatticeVal::Bottom
            }
        }
        Opcode::BinOp => {
            let l = vals[rec.a as usize];
            let r = vals[rec.b as usize];
            if l == LatticeVal::Top || r == LatticeVal::Top {
                return LatticeVal::Top;
            }
            let op = decode_binop(rec.aux);
            // A4 (`rust-semantics.md`): Rust `BinaryOp::Offset` (`inbounds` ptr::add/sub)
            // preserves `NonNull` when its base pointer is `NonNull`.
            if op == BinaryOp::Offset {
                if matches!(
                    l,
                    LatticeVal::Known {
                        non_null: true,
                        ..
                    } | LatticeVal::Known { umin: 1.., .. }
                ) {
                    return LatticeVal::Known {
                        known_zero: 0,
                        known_one: 0,
                        umin: 1,
                        umax: u64::MAX,
                        variant_mask: 0,
                        non_null: true,
                    };
                }
                return LatticeVal::Bottom;
            }
            let lhs_ty = func.ty(ValueId(rec.a));
            let Some((bits, ty_signed)) = func.scalar_int_info(lhs_ty) else {
                return LatticeVal::Bottom;
            };
            if bits == 0 || bits > 64 {
                return LatticeVal::Bottom;
            }
            let signed = rec.is_signed() || ty_signed;
            if let (Some(lc), Some(rc)) = (l.as_const(), r.as_const())
                && let Ok(res) = kfrc_cfg_ir::eval::eval_binop_typed(op, lc, rc, bits, signed)
            {
                return LatticeVal::constant(res);
            }
            if matches!(op, BinaryOp::Eq | BinaryOp::Ne)
                && !kfrc_cfg_ir::PassEnv::get().is_disabled("rust_validity_facts")
            {
                let check_vr = |val_v: ValueId, c: u64| -> Option<LatticeVal> {
                    let vr = func.types.scalar_valid_range(func.ty(val_v))?;
                    if vr.bits() == bits && !vr.is_full() {
                        let mask = if bits == 64 {
                            u64::MAX
                        } else {
                            (1u64 << bits) - 1
                        };
                        if !vr.contains(u128::from(c & mask)) {
                            return Some(LatticeVal::constant(u64::from(op == BinaryOp::Ne)));
                        }
                    }
                    None
                };
                if let Some(rc) = r.as_const()
                    && let Some(res) = check_vr(ValueId(rec.a), rc)
                {
                    return res;
                }
                if let Some(lc) = l.as_const()
                    && let Some(res) = check_vr(ValueId(rec.b), lc)
                {
                    return res;
                }
            }
            // x - x % k is floor(x / k) * k. Independent intervals lose
            // the correlation near zero and treat the subtraction as wrapping.
            if op == BinaryOp::Sub && !signed {
                let rem = func.inst(ValueId(rec.b));
                if rem.op == Opcode::BinOp && decode_binop(rem.aux) == BinaryOp::Rem
                    && rem.a == rec.a && !rem.is_signed()
                    && func.ty(ValueId(rec.b)) == lhs_ty
                    && let Some(k) = vals[rem.b as usize].as_const().filter(|&k| k != 0)
                {
                    let (_, _, lo, hi) = unpack_bits_range(l);
                    let hi = hi.min(u64::MAX >> (64 - bits));
                    return LatticeVal::range(lo - lo % k, hi - hi % k);
                }
            }
            eval_binop_abstract(op, l, r, bits, signed)
        }
        Opcode::UnaryOp => {
            let x = vals[rec.a as usize];
            if x == LatticeVal::Top {
                return LatticeVal::Top;
            }
            let dst_ty = func.ty(v);
            let shape = func.types.shape(dst_ty);
            if let Some(xc) = x.as_const() {
                return match kfrc_cfg_ir::eval::eval_unop_typed(decode_unop(rec.aux), xc, shape) {
                    Some(res) => LatticeVal::constant(res),
                    None => LatticeVal::Bottom,
                };
            }
            if decode_unop(rec.aux) == UnaryOp::Not {
                if matches!(shape, TypeShape::Bool) {
                    return LatticeVal::range(0, 1);
                }
                if let Some((bits, false)) = func.scalar_int_info(dst_ty)
                    && bits <= 64
                    && let LatticeVal::Known {
                        known_zero,
                        known_one,
                        ..
                    } = x
                {
                    let mask = if bits == 64 {
                        u64::MAX
                    } else {
                        (1u64 << bits) - 1
                    };
                    let kz = (known_one & mask) | !mask;
                    let ko = known_zero & mask;
                    return LatticeVal::Known {
                        known_zero: kz,
                        known_one: ko,
                        umin: ko,
                        umax: (!kz) & mask,
                        variant_mask: 0,
                        non_null: ko != 0,
                    };
                }
            }
            lattice_from_type(func, dst_ty)
        }
        Opcode::Cast => {
            let x = vals[rec.a as usize];
            if x == LatticeVal::Top {
                return LatticeVal::Top;
            }
            if decode_cast(rec.aux) == CastKind::IntToInt
                && let Some((bits, false)) = func.scalar_int_info(func.ty(v))
            {
                let src_info = func.scalar_int_info(func.ty(ValueId(rec.a)));
                let is_signed_widen = src_info.is_some_and(|(sb, ss)| ss && bits > sb);
                if !is_signed_widen {
                    let mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
                    if let Some(xc) = x.as_const() {
                        return LatticeVal::constant(xc & mask);
                    }
                    let (xz, xo, xmin, xmax) = unpack_bits_range(x);
                    let kz = (xz & mask) | !mask;
                    let ko = xo & mask;
                    if xmax <= mask {
                        // Widening or lossless unsigned cast (e.g. `char as usize`, `u8 as usize`,
                        // `&u64 as usize`) preserves both `[xmin, xmax]` AND `known_zero`/`known_one`!
                        let LatticeVal::Known {
                            known_zero: rz,
                            known_one: ro,
                            non_null,
                            ..
                        } = LatticeVal::range(xmin, xmax)
                        else {
                            unreachable!()
                        };
                        return LatticeVal::Known {
                            known_zero: kz | rz,
                            known_one: ko | ro,
                            umin: xmin.max(ko),
                            umax: xmax.min(!kz),
                            variant_mask: 0,
                            non_null: non_null || xmin > 0 || ko != 0,
                        };
                    }
                    return LatticeVal::Known {
                        known_zero: kz,
                        known_one: ko,
                        umin: ko,
                        umax: mask & !kz,
                        variant_mask: 0,
                        non_null: ko != 0,
                    };
                }
            }
            let ckind = decode_cast(rec.aux);
            if matches!(ckind, CastKind::PtrToPtr | CastKind::Transmute)
                && !matches!(func.types.shape(func.ty(v)), TypeShape::Float { .. })
                && func.types.size_align(func.ty(ValueId(rec.a))).map(|s| s.size)
                    == func.types.size_align(func.ty(v)).map(|s| s.size)
            {
                let ty_lv = lattice_from_type(func, func.ty(v));
                if !matches!(ty_lv, LatticeVal::Bottom) {
                    return ty_lv;
                }
                let is_unsigned_dst = is_unsigned_valid_range_ty(func, func.ty(v), 4);
                let (xz, xo, _, _) = unpack_bits_range(x);
                let src_non_null = matches!(
                    x,
                    LatticeVal::Known {
                        non_null: true,
                        ..
                    } | LatticeVal::Known { umin: 1.., .. }
                );
                if src_non_null || (is_unsigned_dst && (xz != 0 || xo != 0)) {
                    let umin = if is_unsigned_dst && src_non_null {
                        1u64.max(xo)
                    } else if is_unsigned_dst {
                        xo
                    } else {
                        0
                    };
                    return LatticeVal::Known {
                        known_zero: if is_unsigned_dst { xz } else { 0 },
                        known_one: if is_unsigned_dst { xo } else { 0 },
                        umin,
                        umax: if is_unsigned_dst { !xz } else { u64::MAX },
                        variant_mask: 0,
                        non_null: src_non_null,
                    };
                }
            }
            lattice_from_type(func, func.ty(v))
        }
        Opcode::MakeAggregate if rec.b == 1 => {
            let f0 = ValueId(func.extra_slice(rec.a, rec.b)[0]);
            if func.types.size_align(func.ty(v)).map(|s| s.size)
                == func.types.size_align(func.ty(f0)).map(|s| s.size)
            {
                let ty_lv = lattice_from_type(func, func.ty(v));
                if !matches!(ty_lv, LatticeVal::Bottom) {
                    ty_lv
                } else {
                    vals[f0.index()]
                }
            } else {
                lattice_from_type(func, func.ty(v))
            }
        }
        Opcode::FieldAddr | Opcode::IndexAddr => {
            let base = vals[rec.a as usize];
            if matches!(
                base,
                LatticeVal::Known {
                    non_null: true,
                    ..
                } | LatticeVal::Known { umin: 1.., .. }
            ) {
                LatticeVal::Known {
                    known_zero: 0,
                    known_one: 0,
                    umin: 1,
                    umax: u64::MAX,
                    variant_mask: 0,
                    non_null: true,
                }
            } else {
                LatticeVal::Bottom
            }
        }
        Opcode::Field => {
            let brec = func.inst(ValueId(rec.a));
            let base_lv = if brec.op == Opcode::CheckedBinOp && rec.aux <= 1 {
                eval_checked_binop_field_lattice(func, brec, rec.aux, vals)
                    .unwrap_or_else(|| lattice_from_type(func, func.ty(v)))
            } else if (brec.op == Opcode::PackWords || brec.op == Opcode::MakeSlice)
                && rec.aux <= 1
            {
                vals[if rec.aux == 0 { brec.a } else { brec.b } as usize]
            } else if brec.op == Opcode::MakeAggregate {
                let fields = func.extra_slice(brec.a, brec.b);
                if let Some(&raw) = fields.get(rec.aux as usize) {
                    vals[raw as usize]
                } else {
                    lattice_from_type(func, func.ty(v))
                }
            } else {
                lattice_from_type(func, func.ty(v))
            };
            let agg_ty = func.ty(ValueId(rec.a));
            let base_lv = if !kfrc_cfg_ir::PassEnv::get().is_disabled("rust_validity_facts")
                && let Some(agg) = func.types.aggregate(agg_ty)
                && let Some(field) = agg.fields.get(rec.aux as usize)
                && let Some(pair_lv) =
                    pair_lane_lattice(func, agg_ty, field.offset, func.ty(v), false)
            {
                meet_lattice(base_lv, pair_lv)
            } else {
                base_lv
            };
            if rec.aux == 0
                && matches!(
                    func.types.shape(agg_ty),
                    TypeShape::Reference { .. }
                )
            {
                let align_mask = if !kfrc_cfg_ir::PassEnv::get().is_disabled("rust_validity_facts") {
                    guaranteed_ref_align_mask(func, agg_ty)
                } else {
                    0
                };
                meet_lattice(
                    base_lv,
                    LatticeVal::Known {
                        known_zero: align_mask,
                        known_one: 0,
                        umin: (align_mask + 1).max(1),
                        umax: !align_mask,
                        variant_mask: 0,
                        non_null: true,
                    },
                )
            } else {
                base_lv
            }
        }
        Opcode::VecUnary => {
            // L13 + Stage 2b: Derive exact Bitmask upper bound from source vector width
            // (`128/256/512 / lane_bits`) rather than hardcoding 128-bit!
            let src_bits = func
                .vec_width_bits(func.ty(ValueId(rec.a)))
                .unwrap_or(128);
            let mask_max = |lane_bits: u16| -> u64 {
                let lanes = src_bits / lane_bits;
                if lanes >= 64 {
                    u64::MAX
                } else {
                    (1u64 << lanes) - 1
                }
            };
            match kfrc_cfg_ir::ir::decode_simd_op(rec.aux) {
                kfrc_body::Simd128Op::Bitmask8 => LatticeVal::range(0, mask_max(8)),
                kfrc_body::Simd128Op::Bitmask16 => LatticeVal::range(0, mask_max(16)),
                kfrc_body::Simd128Op::Bitmask32 => LatticeVal::range(0, mask_max(32)),
                kfrc_body::Simd128Op::Bitmask64 => LatticeVal::range(0, mask_max(64)),
                _ => LatticeVal::Bottom,
            }
        }
        Opcode::ExtractWord => {
            let brec = func.inst(ValueId(rec.a));
            if brec.op == Opcode::CheckedBinOp
                && rec.aux <= 1
                && let Some(lv) = eval_checked_binop_field_lattice(func, brec, rec.aux, vals)
            {
                return lv;
            }
            let agg_ty = func.ty(ValueId(rec.a));
            let mut lv = lattice_from_type(func, func.ty(v));
            if !kfrc_cfg_ir::PassEnv::get().is_disabled("rust_validity_facts")
                && rec.aux <= 1
                && let Some(pair_lv) =
                    pair_lane_lattice(func, agg_ty, u64::from(rec.aux) * 8, func.ty(v), true)
            {
                lv = meet_lattice(lv, pair_lv);
            }
            if rec.aux == 0 && matches!(func.types.shape(agg_ty), TypeShape::Reference { .. }) {
                let align_mask = if !kfrc_cfg_ir::PassEnv::get().is_disabled("rust_validity_facts") {
                    guaranteed_ref_align_mask(func, agg_ty)
                } else {
                    0
                };
                meet_lattice(
                    lv,
                    LatticeVal::Known {
                        known_zero: align_mask,
                        known_one: 0,
                        umin: (align_mask + 1).max(1),
                        umax: !align_mask,
                        variant_mask: 0,
                        non_null: true,
                    },
                )
            } else {
                lv
            }
        }
        Opcode::Load
        | Opcode::Call
        | Opcode::CallIndirect
        | Opcode::InlineAsm
        | Opcode::HeapAlloc
        | Opcode::VariantPayload => {
            // Typed Rust values inherit producer-certified scalar validity (`bool`, `char`, `u8`, `u16`, `u32`, niches)!
            // L46: `HeapAlloc` (`GlobalAlloc`) is fallible and may return null; never assume `NonNull`!
            lattice_from_type(func, func.ty(v))
        }
        Opcode::Select => {
            let c = vals[rec.aux as usize];
            if let Some(0) = c.as_const() {
                vals[rec.b as usize]
            } else if c.as_const().is_some() {
                vals[rec.a as usize]
            } else if matches!(func.types.shape(func.ty(v)), TypeShape::Int { signed: false, .. })
                && let Some((x, bounded)) = assumed_integer_range(func, ValueId(rec.aux), vals)
                && x.0 == rec.a
            {
                // select(x < limit, x, fallback): only this use of x is
                // constrained by the comparison. The fallback still joins.
                bounded.join(vals[rec.b as usize])
            } else {
                vals[rec.a as usize].join(vals[rec.b as usize])
            }
        }
        Opcode::SlotAddr => {
            // A2 (`rust-semantics.md`): Stack slot alignment (`>= 2`, power of two) guarantees
            // low `align - 1` bits are known zero!
            let align = func
                .slots
                .get(rec.aux as usize)
                .map_or(1u64, |s| u64::from(s.align));
            let align_mask = if align >= 2 && align.is_power_of_two() {
                align - 1
            } else {
                0
            };
            LatticeVal::Known {
                known_zero: align_mask,
                known_one: 0,
                umin: (align_mask + 1).max(1),
                umax: !align_mask,
                variant_mask: 0,
                non_null: true,
            }
        }
        Opcode::TlsAddr => LatticeVal::Known {
            known_zero: 0,
            known_one: 0,
            umin: 1,
            umax: u64::MAX,
            variant_mask: 0,
            non_null: true,
        },
        Opcode::SymbolAddr => {
            // L51: Weak undefined extern symbols may resolve to 0 (null)!
            if func.is_weak_extern_symbol(kfrc_cfg_ir::ir::SymbolId(rec.aux)) {
                LatticeVal::Bottom
            } else {
                LatticeVal::Known {
                    known_zero: 0,
                    known_one: 0,
                    umin: 1,
                    umax: u64::MAX,
                    variant_mask: 0,
                    non_null: true,
                }
            }
        }
        _ => LatticeVal::Bottom,
    }
}

fn unpack_bits_range(v: LatticeVal) -> (u64, u64, u64, u64) {
    match v {
        LatticeVal::Known {
            known_zero,
            known_one,
            umin,
            umax,
            ..
        } => (known_zero, known_one, umin, umax),
        _ => (0, 0, 0, u64::MAX),
    }
}

fn eval_binop_abstract(
    op: BinaryOp,
    l: LatticeVal,
    r: LatticeVal,
    bits: u8,
    signed: bool,
) -> LatticeVal {
    if matches!(l, LatticeVal::Bottom) && matches!(r, LatticeVal::Bottom) {
        return LatticeVal::Bottom;
    }
    let type_max = if bits >= 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    let narrow_default = || {
        if !signed && bits < 64 {
            LatticeVal::range(0, type_max)
        } else {
            LatticeVal::Bottom
        }
    };
    let (lz, lo, lmin, lmax) = unpack_bits_range(l);
    let (rz, ro, rmin, rmax) = unpack_bits_range(r);

    match op {
        BinaryOp::BitAnd => {
            let known_zero = lz | rz | (!type_max & if !signed { u64::MAX } else { 0 });
            let known_one = lo & ro;
            let umax = lmax.min(rmax).min(!known_zero);
            LatticeVal::Known {
                known_zero,
                known_one,
                umin: known_one,
                umax,
                variant_mask: 0,
                non_null: known_one != 0,
            }
        }
        BinaryOp::BitOr | BinaryOp::BitOrDisjoint => {
            let known_zero = lz & rz;
            let known_one = lo | ro;
            LatticeVal::Known {
                known_zero,
                known_one,
                umin: lmin.max(rmin).max(known_one),
                umax: !known_zero,
                variant_mask: 0,
                non_null: known_one != 0,
            }
        }
        BinaryOp::BitXor => {
            let known_zero = (lz & rz) | (lo & ro);
            let known_one = (lz & ro) | (lo & rz);
            LatticeVal::Known {
                known_zero,
                known_one,
                umin: known_one,
                umax: !known_zero,
                variant_mask: 0,
                non_null: known_one != 0,
            }
        }
        BinaryOp::Add if !signed => {
            if let (Some(min), Some(max)) = (lmin.checked_add(rmin), lmax.checked_add(rmax))
                && max <= type_max
            {
                LatticeVal::range(min, max)
            } else {
                narrow_default()
            }
        }
        BinaryOp::AddUnchecked if !signed => {
            // A4 (`rust-semantics.md`): `AddUnchecked` guarantees no unsigned overflow (`nuw`):
            // `result >= lmin + rmin` and `result <= min(type_max, lmax + rmax)`.
            let min = lmin.saturating_add(rmin).min(type_max);
            let max = lmax.saturating_add(rmax).min(type_max);
            if min <= max {
                LatticeVal::range(min, max)
            } else {
                narrow_default()
            }
        }
        BinaryOp::Sub if !signed && lmin >= rmax && lmax <= type_max => {
            LatticeVal::range(lmin - rmax, lmax - rmin)
        }
        BinaryOp::SubUnchecked if !signed => {
            // A4 (`rust-semantics.md`): `SubUnchecked` guarantees no unsigned underflow (`l >= r`):
            // `result <= min(type_max, lmax) - rmin`.
            let max = lmax.min(type_max).saturating_sub(rmin);
            let min = lmin.saturating_sub(rmax).min(max);
            LatticeVal::range(min, max)
        }
        BinaryOp::Mul if !signed => {
            if let (Some(min), Some(max)) = (lmin.checked_mul(rmin), lmax.checked_mul(rmax))
                && max <= type_max
            {
                LatticeVal::range(min, max)
            } else {
                narrow_default()
            }
        }
        BinaryOp::MulUnchecked if !signed => {
            // A4 (`rust-semantics.md`): `MulUnchecked` guarantees no unsigned overflow (`nuw`).
            let min = lmin.saturating_mul(rmin).min(type_max);
            let max = lmax.saturating_mul(rmax).min(type_max);
            if min <= max {
                LatticeVal::range(min, max)
            } else {
                narrow_default()
            }
        }
        BinaryOp::Shr if !signed && rmax < u64::from(bits) && lmax <= type_max => {
            // Unsigned right shift: `[lmin >> rmax, lmax >> rmin]`!
            // Proves `(c as usize) >> 13 <= 135` for `char`, eliminating table bounds checks!
            LatticeVal::range(lmin >> rmax, lmax >> rmin)
        }
        BinaryOp::ShrUnchecked if !signed => {
            // A4 (`rust-semantics.md`): `ShrUnchecked` guarantees shift amount `< bits`.
            let max_shift = u64::from(bits).saturating_sub(1);
            let eff_rmax = rmax.min(max_shift);
            let eff_rmin = rmin.min(eff_rmax);
            LatticeVal::range(
                lmin.min(type_max) >> eff_rmax,
                lmax.min(type_max) >> eff_rmin,
            )
        }
        BinaryOp::Shl if !signed && rmax < u64::from(bits) => {
            if rmin == rmax && lmax <= (type_max >> rmin) {
                LatticeVal::range(lmin << rmin, lmax << rmin)
            } else {
                narrow_default()
            }
        }
        BinaryOp::ShlUnchecked if !signed => {
            // A4 (`rust-semantics.md`): `ShlUnchecked` guarantees shift amount `< bits` (`low bits == 0`).
            let max_shift = u64::from(bits).saturating_sub(1);
            if rmin == rmax && rmin <= max_shift {
                let shift = rmin as u32;
                let low_zero = if shift == 0 { 0 } else { (1u64 << shift) - 1 };
                let known_zero = low_zero | (!type_max);
                let umin = if lmin <= (type_max >> shift) {
                    lmin << shift
                } else {
                    0
                };
                let umax = if lmax <= (type_max >> shift) {
                    (lmax << shift) & type_max
                } else {
                    type_max & !low_zero
                };
                LatticeVal::Known {
                    known_zero,
                    known_one: if umin == umax { umin } else { 0 },
                    umin: umin.min(umax),
                    umax,
                    variant_mask: 0,
                    non_null: umin > 0 && umin <= umax,
                }
            } else {
                narrow_default()
            }
        }
        BinaryOp::Div | BinaryOp::DivExact if !signed && rmin > 0 && lmax <= type_max => {
            LatticeVal::range(lmin / rmax, lmax / rmin)
        }
        BinaryOp::Rem if !signed && rmin > 0 && lmax <= type_max => {
            // Unsigned `x % d` is always in `[0, min(lmax, rmax - 1)]`!
            LatticeVal::range(0, lmax.min(rmax - 1))
        }
        BinaryOp::Lt if !signed => {
            if lmax < rmin {
                LatticeVal::constant(1)
            } else if lmin >= rmax {
                LatticeVal::constant(0)
            } else {
                LatticeVal::range(0, 1)
            }
        }
        BinaryOp::Le if !signed => {
            if lmax <= rmin {
                LatticeVal::constant(1)
            } else if lmin > rmax {
                LatticeVal::constant(0)
            } else {
                LatticeVal::range(0, 1)
            }
        }
        BinaryOp::Gt if !signed => {
            if lmin > rmax {
                LatticeVal::constant(1)
            } else if lmax <= rmin {
                LatticeVal::constant(0)
            } else {
                LatticeVal::range(0, 1)
            }
        }
        BinaryOp::Ge if !signed => {
            if lmin >= rmax {
                LatticeVal::constant(1)
            } else if lmax < rmin {
                LatticeVal::constant(0)
            } else {
                LatticeVal::range(0, 1)
            }
        }
        BinaryOp::Eq if !signed || bits == 64 => {
            // KnownBits disjointness proves inequality immediately!
            if ((lo & rz) | (lz & ro)) != 0 || lmax < rmin || rmax < lmin {
                LatticeVal::constant(0)
            } else {
                LatticeVal::range(0, 1)
            }
        }
        BinaryOp::Ne if !signed || bits == 64 => {
            if ((lo & rz) | (lz & ro)) != 0 || lmax < rmin || rmax < lmin {
                LatticeVal::constant(1)
            } else {
                LatticeVal::range(0, 1)
            }
        }
        _ => LatticeVal::Bottom,
    }
}

/// L19: Returns `true` only when `ty` (or a transparent single-field wrapper around it)
/// has an unsigned scalar representation so `ScalarValidRange` can soundly become `UnsignedRange`.
fn is_unsigned_valid_range_ty(func: &Function, ty: kfrc_body::TyId, depth: u8) -> bool {
    match func.types.shape(ty) {
        TypeShape::Int { signed: false, .. }
        | TypeShape::Bool
        | TypeShape::Char
        | TypeShape::Reference { .. }
        | TypeShape::RawPointer { .. } => true,
        TypeShape::Int { signed: true, .. } | TypeShape::Float { .. } => false,
        _ if depth > 0 => {
            if let Some(layout) = func.types.aggregate(ty)
                && let Some(sa) = func.types.size_align(ty)
            {
                let mut non_zst = layout.fields.iter().filter(|f| {
                    func.types
                        .size_align(f.ty)
                        .is_some_and(|fsa| fsa.size > 0)
                });
                if let (Some(f0), None) = (non_zst.next(), non_zst.next())
                    && f0.offset == 0
                    && func.types.size_align(f0.ty).map(|s| s.size) == Some(sa.size)
                {
                    return is_unsigned_valid_range_ty(func, f0.ty, depth - 1);
                }
            }
            false
        }
        _ => false,
    }
}

/// A2 (`rust-semantics.md`): Guaranteed alignment low-bit zero mask (`align - 1`) for safe
/// Rust references `&T` / `&mut T` (and `&[T]` element alignment).
/// NEVER emitted for raw pointers (`*const T` / `*mut T`) or packed fields!
fn guaranteed_ref_align_mask(func: &Function, ty: kfrc_body::TyId) -> u64 {
    let TypeShape::Reference { pointee, .. } = func.types.shape(ty) else {
        return 0;
    };
    let align = match func.types.shape(*pointee) {
        TypeShape::Slice { element } => func.types.size_align(*element).map_or(1, |sa| sa.align),
        TypeShape::Str => 1,
        _ => func.types.size_align(*pointee).map_or(1, |sa| sa.align),
    };
    if align >= 2 && align.is_power_of_two() {
        align - 1
    } else {
        0
    }
}

fn meet_lattice(a: LatticeVal, b: LatticeVal) -> LatticeVal {
    match (a, b) {
        (LatticeVal::Top, x) | (x, LatticeVal::Top) => x,
        (LatticeVal::Bottom, x) | (x, LatticeVal::Bottom) => x,
        (
            LatticeVal::Known {
                known_zero: az,
                known_one: ao,
                umin: amin,
                umax: amax,
                variant_mask: avm,
                non_null: ann,
            },
            LatticeVal::Known {
                known_zero: bz,
                known_one: bo,
                umin: bmin,
                umax: bmax,
                variant_mask: bvm,
                non_null: bnn,
            },
        ) => {
            let kz = az | bz;
            let ko = ao | bo;
            if (kz & ko) != 0 {
                return a;
            }
            let umin = amin.max(bmin);
            let umax = amax.min(bmax);
            if umin > umax {
                return a;
            }
            LatticeVal::Known {
                known_zero: kz,
                known_one: ko,
                umin,
                umax,
                variant_mask: if avm != 0 && bvm != 0 {
                    avm & bvm
                } else if avm != 0 {
                    avm
                } else {
                    bvm
                },
                non_null: ann || bnn || umin > 0,
            }
        }
    }
}

fn lattice_from_valid_range(
    func: &Function,
    val_ty: kfrc_body::TyId,
    vr: kfrc_body::ScalarValidRange,
) -> Option<LatticeVal> {
    if vr.bits() == 0 || vr.bits() > 64 || vr.is_full() {
        return None;
    }
    if vr.start() <= vr.end() {
        if is_unsigned_valid_range_ty(func, val_ty, 4) {
            return Some(LatticeVal::range(vr.start() as u64, vr.end() as u64));
        }
        if vr.start() >= 1 {
            return Some(LatticeVal::Known {
                known_zero: 0,
                known_one: 0,
                umin: 0,
                umax: u64::MAX,
                variant_mask: 0,
                non_null: true,
            });
        }
    }
    None
}

fn pair_lane_lattice(
    func: &Function,
    agg_ty: kfrc_body::TyId,
    byte_offset: u64,
    lane_ty: kfrc_body::TyId,
    is_extract_word: bool,
) -> Option<LatticeVal> {
    let kfrc_body::ScalarValidity::Pair {
        first,
        second,
        second_offset,
    } = func.types.scalar_validity(agg_ty)?
    else {
        return None;
    };
    let vr = if byte_offset == 0 {
        // For ExtractWord(_, 0), ensure lane 1 doesn't share word 0 (i.e. second_offset >= 8).
        if is_extract_word && second_offset < 8 {
            return None;
        }
        first?
    } else if byte_offset == second_offset {
        second?
    } else {
        return None;
    };
    let lane_bytes = kfrc_cfg_ir::summary::mem_access_bytes(func, lane_ty);
    if lane_bytes == 0 || u64::from(lane_bytes) * 8 != u64::from(vr.bits()) {
        return None;
    }
    lattice_from_valid_range(func, lane_ty, vr)
}

/// Derive a sound initial `LatticeVal` from Rust's static type & producer-certified `ScalarValidRange`.
fn lattice_from_type(func: &Function, ty: kfrc_body::TyId) -> LatticeVal {
    if matches!(func.types.shape(ty), TypeShape::Float { .. }) {
        return LatticeVal::Bottom;
    }
    if matches!(func.types.shape(ty), TypeShape::Reference { .. })
        && func.types.size_align(ty).is_some_and(|sa| sa.size == 8)
    {
        let align_mask = guaranteed_ref_align_mask(func, ty);
        return LatticeVal::Known {
            known_zero: align_mask,
            known_one: 0,
            umin: (align_mask + 1).max(1),
            umax: !align_mask,
            variant_mask: 0,
            non_null: true,
        };
    }
    if let Some(vr) = func.types.scalar_valid_range(ty)
        && vr.bits() <= 64
        && vr.start() <= vr.end()
    {
        if is_unsigned_valid_range_ty(func, ty, 4) {
            return LatticeVal::range(vr.start() as u64, vr.end() as u64);
        }
        // L19: For signed underlying types (e.g. `NonZeroI32`, `#[repr(i8)]` enums),
        // negative values sign-extend in 64-bit regs, so never emit `UnsignedRange`;
        // only emit `NonNull` if 0 is strictly outside `[start, end]`.
        if vr.start() >= 1 {
            return LatticeVal::Known {
                known_zero: 0,
                known_one: 0,
                umin: 0,
                umax: u64::MAX,
                variant_mask: 0,
                non_null: true,
            };
        }
    }
    if crate::util::is_thin_non_null_type(func, ty) {
        return LatticeVal::Known {
            known_zero: 0,
            known_one: 0,
            umin: 1,
            umax: u64::MAX,
            variant_mask: 0,
            non_null: true,
        };
    }
    match func.types.shape(ty) {
        kfrc_body::TypeShape::Bool => LatticeVal::range(0, 1),
        kfrc_body::TypeShape::Char => LatticeVal::range(0, 0x10_FFFF),
        kfrc_body::TypeShape::Int { width, signed: false } => {
            let bits = width.bits(64);
            if bits < 64 {
                LatticeVal::range(0, (1u64 << bits) - 1)
            } else {
                LatticeVal::Bottom
            }
        }
        _ => LatticeVal::Bottom,
    }
}

/// Evaluate `Field(CheckedBinOp, 0|1)` / `ExtractWord(CheckedBinOp, 0|1)` in the SCCP lattice:
/// handles constant folding, algebraic identities (`+0`, `-0`, `x - x`, `*1`, `*0`), and
/// unsigned range-proven overflow / non-overflow (`field 1 -> Const(0|1)`).
fn eval_checked_binop_field_lattice(
    func: &Function,
    cb_rec: kfrc_cfg_ir::ir::InstRec,
    field_idx: u32,
    vals: &[LatticeVal],
) -> Option<LatticeVal> {
    if cb_rec.op != Opcode::CheckedBinOp || field_idx > 1 {
        return None;
    }
    let l = vals[cb_rec.a as usize];
    let r = vals[cb_rec.b as usize];
    if l == LatticeVal::Top || r == LatticeVal::Top {
        return Some(LatticeVal::Top);
    }
    let op = decode_binop(cb_rec.aux);
    let (bits, ty_signed) = func.scalar_int_info(func.ty(ValueId(cb_rec.a)))?;
    if !matches!(bits, 8 | 16 | 32 | 64) {
        return None;
    }
    let signed = cb_rec.is_signed() || ty_signed;

    if let (Some(lc), Some(rc)) = (l.as_const(), r.as_const())
        && let Some((res, ovf)) =
            kfrc_cfg_ir::eval::eval_checked_binop_typed(op, lc, rc, bits, signed)
    {
        return Some(LatticeVal::constant(if field_idx == 0 {
            res
        } else {
            u64::from(ovf)
        }));
    }

    match op {
        BinaryOp::AddWithOverflow => {
            if r.as_const() == Some(0) {
                return Some(if field_idx == 0 { l } else { LatticeVal::constant(0) });
            }
            if l.as_const() == Some(0) {
                return Some(if field_idx == 0 { r } else { LatticeVal::constant(0) });
            }
        }
        BinaryOp::SubWithOverflow => {
            if r.as_const() == Some(0) {
                return Some(if field_idx == 0 { l } else { LatticeVal::constant(0) });
            }
            if cb_rec.a == cb_rec.b {
                return Some(LatticeVal::constant(0));
            }
        }
        BinaryOp::MulWithOverflow => {
            if r.as_const() == Some(1) {
                return Some(if field_idx == 0 { l } else { LatticeVal::constant(0) });
            }
            if l.as_const() == Some(1) {
                return Some(if field_idx == 0 { r } else { LatticeVal::constant(0) });
            }
            if r.as_const() == Some(0) || l.as_const() == Some(0) {
                return Some(LatticeVal::constant(0));
            }
        }
        _ => return None,
    }

    if !signed {
        let max_val = if bits == 64 {
            u64::MAX
        } else {
            (1u64 << bits) - 1
        };
        let (_, _, lmin, lmax_raw) = unpack_bits_range(l);
        let (_, _, rmin, rmax_raw) = unpack_bits_range(r);
        let lmax = lmax_raw.min(max_val);
        let rmax = rmax_raw.min(max_val);
        if lmin <= lmax && rmin <= rmax {
            match op {
                BinaryOp::AddWithOverflow => {
                    let sum_max = u128::from(lmax) + u128::from(rmax);
                    let sum_min = u128::from(lmin) + u128::from(rmin);
                    if sum_max <= u128::from(max_val) {
                        return Some(if field_idx == 1 {
                            LatticeVal::constant(0)
                        } else {
                            LatticeVal::range(sum_min as u64, sum_max as u64)
                        });
                    }
                    if field_idx == 1 && sum_min > u128::from(max_val) {
                        return Some(LatticeVal::constant(1));
                    }
                }
                BinaryOp::SubWithOverflow => {
                    if lmin >= rmax {
                        return Some(if field_idx == 1 {
                            LatticeVal::constant(0)
                        } else {
                            LatticeVal::range(lmin - rmax, lmax - rmin)
                        });
                    }
                    if field_idx == 1 && lmax < rmin {
                        return Some(LatticeVal::constant(1));
                    }
                }
                BinaryOp::MulWithOverflow => {
                    let prod_max = u128::from(lmax) * u128::from(rmax);
                    let prod_min = u128::from(lmin) * u128::from(rmin);
                    if prod_max <= u128::from(max_val) {
                        return Some(if field_idx == 1 {
                            LatticeVal::constant(0)
                        } else {
                            LatticeVal::range(prod_min as u64, prod_max as u64)
                        });
                    }
                    if field_idx == 1 && prod_min > u128::from(max_val) {
                        return Some(LatticeVal::constant(1));
                    }
                }
                _ => {}
            }
        }
    }
    None
}
