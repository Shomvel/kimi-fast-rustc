//! Unified Combined Optimistic Semantic Lattice (Phase U1).
//!
//! Solves SCCP (block reachability + exact constants), unsigned & signed integer ranges
//! (`[umin, umax]` / `[smin, smax]`), bitwise `KnownBits` (`known_zero` / `known_one`),
//! `enum` active variant bitmasks + small niche exclusions (`excluded_small`), and
//! pointer/reference provenance (`non_null`, `align_log2`, `deref_bytes`) in a
//! **single sparse optimistic fixpoint** directly over [`SemanticVal`].

use kfrc_body::{BinaryOp, CastKind, TypeOracle, TypeShape, UnaryOp};

use kfrc_cfg_ir::ir::{
    BlockId, ConstData, Function, Opcode, Terminator, ValueFact, ValueId, decode_binop,
    decode_cast, decode_unop,
};

use crate::semantic::{
    SemanticFacts, SemanticVal, guaranteed_ref_align, is_unsigned_valid_range_ty, seed_from_ty,
    seed_value_facts,
};

/// Single-source-of-truth abstract domain element for one SSA value.
pub type LatticeVal = SemanticVal;

/// Result of running the Unified Combined Optimistic Semantic Lattice pass.
#[derive(Clone, Debug)]
pub struct LatticeResult {
    pub values: Vec<SemanticVal>,
    pub reachable_blocks: Vec<bool>,
    pub iterations: u32,
}

#[inline]
fn val_from_type(func: &Function, ty: kfrc_body::TyId) -> SemanticVal {
    match seed_from_ty(func, ty) {
        Some(f) => SemanticVal::from_facts(f),
        None => SemanticVal::Bottom,
    }
}

#[inline]
fn val_from_fact(func: &Function, ty: kfrc_body::TyId, fact: ValueFact) -> SemanticVal {
    if matches!(func.types.shape(ty), TypeShape::Float { .. }) {
        return SemanticVal::Bottom;
    }
    match fact {
        ValueFact::Const(c) => SemanticVal::constant(c),
        ValueFact::KnownVariant(v) => SemanticVal::variant(v),
        ValueFact::UnsignedRange { min, max } => SemanticVal::range(min, max),
        ValueFact::NonNull => SemanticVal::non_null(),
        ValueFact::Unknown => SemanticVal::Bottom,
    }
}

/// Solve SCCP + 5D Rust Semantic Reduced Product in one sparse optimistic fixpoint
/// and commit lightweight `ValueFact` projections back into `func.facts`.
pub fn solve_combined_lattice(func: &mut Function) -> LatticeResult {
    let n_blocks = func.blocks.len();
    let n_vals = func.num_insts();
    let mut vals = vec![SemanticVal::Top; n_vals];
    let mut reachable = vec![false; n_blocks];
    let pass_env = kfrc_cfg_ir::PassEnv::get();
    let semantic_v2 = !pass_env.is_disabled("semantic_sccp_v2");

    // Seed entry parameters from `TypeValiditySeeder` (`ScalarValidRange`, `char`, `bool`,
    // `&T` alignment + `deref_args`) intersected with any existing side-column `ValueFact`.
    for &p in &func.param_values {
        let ty = func.ty(p);
        let type_sv = match seed_value_facts(func, p) {
            Some(f) => SemanticVal::from_facts(f),
            None => SemanticVal::Bottom,
        };
        let fact_sv = val_from_fact(func, ty, func.fact(p));
        vals[p.index()] = match (type_sv, fact_sv) {
            (t, SemanticVal::Bottom) => t,
            (SemanticVal::Bottom, f) => f,
            (SemanticVal::Known(tf), SemanticVal::Known(ff)) => match tf.meet(ff) {
                Some(m) => SemanticVal::from_facts(m),
                None => fact_sv,
            },
            (_, f) => f,
        };
    }

    let rpo = func.compute_rpo();
    if !rpo.is_empty() {
        reachable[rpo[0].index()] = true;
    }

    let mut iterations = 0u32;
    let mut changed = true;
    // Cap fixpoint rounds for worst-case O(N) compile time guarantee.
    // Rounds 1..=3 run exact joins; rounds 4..=9 run validity-bounded widening (preserving
    // `bool`/`char`/`Ordering`/`NonNull` invariants); rounds 10..=11 fall back to `Bottom`
    // for any remaining oscillating value so round 12 always converges cleanly.
    const MAX_ROUNDS: u32 = 12;

    let mut scoped_inputs = Vec::new();
    while changed && iterations < MAX_ROUNDS {
        changed = false;
        iterations += 1;
        let widen_to_type = iterations >= 4;
        let widen_to_bottom = iterations >= MAX_ROUNDS - 2;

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
                    if let Some((x, narrower)) =
                        assumed_integer_range(func, cond, &vals, semantic_v2)
                    {
                        scoped_inputs.push((x, std::mem::replace(&mut vals[x.index()], narrower)));
                    }
                }
                let next = eval_inst_lattice(func, v, &vals, semantic_v2);
                let cur = vals[v.index()];
                let joined = cur.join(next);
                let merged = if joined == cur {
                    cur
                } else if cur == SemanticVal::Top {
                    next
                } else if widen_to_bottom {
                    SemanticVal::Bottom
                } else if widen_to_type && semantic_v2 {
                    cur.widen(next, seed_from_ty(func, func.ty(v)))
                } else {
                    joined
                };
                if merged != cur {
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

            // Propagate reachability and block-argument values along feasible outgoing edges only.
            let propagate_edge = |target_bb: BlockId,
                                  args: &[ValueId],
                                  reachable: &mut [bool],
                                  vals: &mut [SemanticVal],
                                  changed: &mut bool| {
                if !reachable[target_bb.index()] {
                    reachable[target_bb.index()] = true;
                    *changed = true;
                }
                let dst_params = &func.blocks[target_bb.index()].params;
                for (&pid, &aid) in dst_params.iter().zip(args.iter()) {
                    let incoming = vals[aid.index()];
                    let cur = vals[pid.index()];
                    let joined = cur.join(incoming);
                    let merged = if joined == cur {
                        cur
                    } else if cur == SemanticVal::Top {
                        incoming
                    } else if widen_to_bottom {
                        SemanticVal::Bottom
                    } else if widen_to_type && semantic_v2 {
                        cur.widen(incoming, seed_from_ty(func, func.ty(pid)))
                    } else {
                        joined
                    };
                    if merged != cur {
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
                        None if cv != SemanticVal::Top => {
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
                    } else if dv != SemanticVal::Top {
                        // Prune unreachable enum `Switch` arms using producer-certified
                        // `inhabited_variants` (e.g. `Result<T, Infallible>`).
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
                        let disc_ty = func.ty(*discriminant);
                        let disc_int_info = func.scalar_int_info(disc_ty);
                        let disc_is_signed_int = matches!(
                            func.types.shape(disc_ty),
                            TypeShape::Int { signed: true, .. }
                        );
                        let key_feasible = |k: u64| -> bool {
                            if let Some(ref inh) = inhabited_discs
                                && !inh.contains(&k)
                            {
                                return false;
                            }
                            match dv {
                                SemanticVal::Known(f) => {
                                    if disc_is_signed_int {
                                        if !semantic_v2 {
                                            return true;
                                        }
                                        let Some((bits, _)) = disc_int_info else {
                                            return true;
                                        };
                                        let (smin, smax) = f.signed_bounds(bits);
                                        let shift = 64 - bits;
                                        let sk = ((k << shift) as i64) >> shift;
                                        if sk < smin || sk > smax {
                                            return false;
                                        }
                                        if k < 8 && (f.excluded_small & (1u8 << (k as u8))) != 0 {
                                            return false;
                                        }
                                        true
                                    } else {
                                        !f.excludes_const(k)
                                    }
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
                                SemanticVal::Known(f)
                                    if f.umax >= f.umin && f.umax - f.umin <= 64 =>
                                {
                                    (f.umin..=f.umax).any(|v| {
                                        !f.excludes_const(v)
                                            && !cases.iter().any(|&(k, _)| k == v)
                                    })
                                }
                                _ => true,
                            },
                            None if semantic_v2 => match (dv, disc_int_info) {
                                (SemanticVal::Known(f), Some((bits, true))) => {
                                    let (smin, smax) = f.signed_bounds(bits);
                                    if smax >= smin && (smax as i128 - smin as i128) <= 64 {
                                        let mask = if bits == 64 {
                                            u64::MAX
                                        } else {
                                            (1u64 << bits) - 1
                                        };
                                        (smin..=smax).any(|sv| {
                                            let k = (sv as u64) & mask;
                                            key_feasible(k)
                                                && !cases.iter().any(|&(ck, _)| ck == k)
                                        })
                                    } else {
                                        true
                                    }
                                }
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
        vals.fill(SemanticVal::Bottom);
        reachable.fill(true);
    }

    // Write lightweight `ValueFact` projections back to `func.facts` side column (for
    // `kfrc-cfg-x64` and legacy passes), verifying 5D self-consistency under `KFRC_VERIFY=1`.
    let verify = pass_env.verify;
    for (i, &sv) in vals.iter().enumerate() {
        let v = ValueId(i as u32);
        let ty = func.ty(v);
        let shape = func.types.shape(ty);
        if verify
            && let SemanticVal::Known(f) = sv
        {
            debug_assert!(
                f.is_consistent_for_shape(shape),
                "SemanticFacts inconsistent for {:?} ({:?}): {:?}",
                v,
                shape,
                f
            );
        }
        let signed_nonneg_proj = !pass_env.is_disabled("signed_nonneg_fact_proj");
        let strictly_nonneg = matches!(
            (func.scalar_int_info(ty), sv),
            (Some((bits, true)), SemanticVal::Known(f))
                if (2..=64).contains(&bits)
                    && f.smin >= 0
                    && f.smax >= f.smin
                    && f.umin == f.smin as u64
                    && f.umax == f.smax as u64
                    && f.umax <= ((1u64 << (bits - 1)) - 1)
        );
        let allow_u = !matches!(shape, TypeShape::Float { .. })
            && ((!matches!(shape, TypeShape::Int { signed: true, .. })
                && (is_unsigned_valid_range_ty(func, ty, 4)
                    || matches!(shape, TypeShape::PlaceAddress { .. })
                    || matches!(sv, SemanticVal::Known(f) if f.smin >= 0 && f.umax <= i64::MAX as u64)))
                || (signed_nonneg_proj && strictly_nonneg));
        let fact = sv.to_value_fact(allow_u);
        if fact != ValueFact::Unknown {
            func.facts_mut()[i] = fact;
        }
    }

    LatticeResult {
        values: vals,
        reachable_blocks: reachable,
        iterations,
    }
}

/// Intersect a scalar operand with an explicit comparison in `Assume`. Only a literal RHS
/// is accepted, so optimistic values from a partial loop iteration cannot become a permanent
/// restriction.
fn assumed_integer_range(
    func: &Function,
    cond: ValueId,
    vals: &[SemanticVal],
    semantic_v2: bool,
) -> Option<(ValueId, SemanticVal)> {
    let cmp = func.inst(cond);
    if cmp.op != Opcode::BinOp {
        return None;
    }
    let (x, rhs) = (ValueId(cmp.a), ValueId(cmp.b));
    let (bits, signed) = func.scalar_int_info(func.ty(x))?;
    if !(1..=64).contains(&bits) || func.ty(rhs) != func.ty(x) {
        return None;
    }
    let literal = func.inst(rhs);
    if literal.op != Opcode::Const {
        return None;
    }
    let ConstData::Scalar(c) = func.consts[literal.aux as usize] else {
        return None;
    };
    let old = vals[x.index()];
    if old == SemanticVal::Top {
        return None;
    }
    let mask = u64::MAX >> (64 - bits);
    let bound = c as u64 & mask;
    let op = decode_binop(cmp.aux);

    if cmp.is_signed() || signed {
        if !semantic_v2 {
            return None;
        }
        let shift = 64 - bits;
        let sb = ((bound << shift) as i64) >> shift;
        let ty_min = if bits == 64 {
            i64::MIN
        } else {
            -(1i64 << (bits - 1))
        };
        let ty_max = if bits == 64 {
            i64::MAX
        } else {
            (1i64 << (bits - 1)) - 1
        };
        let refined = match op {
            BinaryOp::Lt => SemanticFacts::signed_range(ty_min, sb.checked_sub(1)?, bits),
            BinaryOp::Le => SemanticFacts::signed_range(ty_min, sb, bits),
            BinaryOp::Gt => SemanticFacts::signed_range(sb.checked_add(1)?, ty_max, bits),
            BinaryOp::Ge => SemanticFacts::signed_range(sb, ty_max, bits),
            BinaryOp::Eq => SemanticFacts::constant(bound),
            BinaryOp::Ne if bound < 8 => {
                let mut f = SemanticFacts::UNCONSTRAINED;
                f.excluded_small = 1u8 << (bound as u8);
                f.normalize()
            }
            _ => return None,
        };
        let new = SemanticVal::from_facts(old.facts().meet(refined)?);
        return (new != old).then_some((x, new));
    }

    let refined = match op {
        BinaryOp::Lt => SemanticFacts::unsigned_range(0, bound.checked_sub(1)?),
        BinaryOp::Le => SemanticFacts::unsigned_range(0, bound),
        BinaryOp::Gt => SemanticFacts::unsigned_range(bound.checked_add(1)?, mask),
        BinaryOp::Ge => SemanticFacts::unsigned_range(bound, mask),
        BinaryOp::Eq => SemanticFacts::constant(bound),
        BinaryOp::Ne if bound == 0 => SemanticFacts::unsigned_range(1, mask),
        BinaryOp::Ne if semantic_v2 && bound < 8 => {
            let mut f = SemanticFacts::unsigned_range(0, mask);
            f.excluded_small |= 1u8 << (bound as u8);
            f.normalize()
        }
        _ => return None,
    };
    let new = SemanticVal::from_facts(old.facts().meet(refined)?);
    (new != old).then_some((x, new))
}

fn eval_inst_lattice(
    func: &Function,
    v: ValueId,
    vals: &[SemanticVal],
    semantic_v2: bool,
) -> SemanticVal {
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
                    SemanticVal::Bottom
                } else {
                    SemanticVal::constant(*c as u64)
                }
            }
            ConstData::ZeroSized => SemanticVal::constant(0),
            ConstData::VecZero => SemanticVal::Bottom,
            ConstData::SymbolAddress { symbol, addend } => {
                // L51: An unresolved weak extern symbol with zero addend may be null!
                if *addend == 0 && func.is_weak_extern_symbol(*symbol) {
                    SemanticVal::Bottom
                } else {
                    SemanticVal::non_null()
                }
            }
        },
        Opcode::Copy => vals[rec.a as usize],
        Opcode::MakeVariant => SemanticVal::variant(rec.aux),
        Opcode::Discriminant => {
            // A2 (`rust-semantics.md`): Fold `Discriminant` immediately when `inhabited_variants`
            // has <= 1 inhabited variant (e.g. `Result<T, Infallible>`, `Option<Infallible>`).
            let base_ty = func.ty(ValueId(rec.a));
            let dst_ty = func.ty(v);
            if let Some(inh) = func.types.semantic().inhabited_variants(base_ty) {
                if inh.is_empty() {
                    return SemanticVal::Top;
                }
                if inh.len() == 1 {
                    let only_v = inh[0];
                    let disc = func
                        .types
                        .semantic()
                        .discriminant(base_ty, only_v)
                        .unwrap_or(u128::from(only_v));
                    return SemanticVal::constant(kfrc_cfg_ir::abi::normalize_disc_for_ty(
                        func, dst_ty, disc,
                    ));
                }
            }
            let src = vals[rec.a as usize];
            if let Some(var) = src.as_single_variant() {
                let disc = func
                    .types
                    .semantic()
                    .discriminant(base_ty, var)
                    .unwrap_or(u128::from(var));
                SemanticVal::constant(kfrc_cfg_ir::abi::normalize_disc_for_ty(func, dst_ty, disc))
            } else if let Some(c) = src.as_const() {
                if let Some(el) = func.types.enum_layout(base_ty) {
                    match &el.encoding {
                        kfrc_body::TagEncoding::Single { discriminant, .. } => {
                            SemanticVal::constant(kfrc_cfg_ir::abi::normalize_disc_for_ty(
                                func,
                                dst_ty,
                                *discriminant,
                            ))
                        }
                        kfrc_body::TagEncoding::Direct { .. } => {
                            SemanticVal::constant(kfrc_cfg_ir::abi::normalize_disc_for_ty(
                                func,
                                dst_ty,
                                u128::from(c),
                            ))
                        }
                        kfrc_body::TagEncoding::Niche { .. } => {
                            if let Some((_, disc)) = kfrc_cfg_ir::abi::decode_niche_variant(
                                &func.types,
                                base_ty,
                                u128::from(c),
                            ) {
                                SemanticVal::constant(kfrc_cfg_ir::abi::normalize_disc_for_ty(
                                    func,
                                    dst_ty,
                                    u128::from(disc),
                                ))
                            } else {
                                SemanticVal::Bottom
                            }
                        }
                        kfrc_body::TagEncoding::Empty => SemanticVal::Bottom,
                    }
                } else {
                    SemanticVal::constant(c)
                }
            } else if src.is_non_null() {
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
                    SemanticVal::constant(kfrc_cfg_ir::abi::normalize_disc_for_ty(
                        func, dst_ty, disc,
                    ))
                } else {
                    val_from_type(func, dst_ty)
                }
            } else if !kfrc_cfg_ir::PassEnv::get().is_disabled("rust_validity_facts") {
                let base_v = ValueId(rec.a);
                if kfrc_cfg_ir::summary::mem_access_bytes(func, base_ty) == 1
                    && let Some(el) = func.types.enum_layout(base_ty)
                    && let kfrc_body::TagEncoding::Niche {
                        untagged_variant,
                        niche_variants,
                        niche_start,
                    } = &el.encoding
                {
                    let n_niches = (*niche_variants.end() - *niche_variants.start()) as u128;
                    // Phase U1: Check 5D `SemanticFacts::excludes_const` first (handles
                    // `BinaryOp::Cmp` / `Ordering` transmuted into `Option<Ordering>` where
                    // niche byte `2` is already excluded in `src.facts().excluded_small`!).
                    if semantic_v2
                        && let SemanticVal::Known(sf) = src
                        && (0..=n_niches).all(|i| {
                            let niche_byte = (niche_start.wrapping_add(i) & 0xff) as u64;
                            sf.excludes_const(niche_byte)
                        })
                    {
                        let disc = func
                            .types
                            .semantic()
                            .discriminant(base_ty, *untagged_variant)
                            .unwrap_or(u128::from(*untagged_variant));
                        return SemanticVal::constant(kfrc_cfg_ir::abi::normalize_disc_for_ty(
                            func, dst_ty, disc,
                        ));
                    }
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
                            return SemanticVal::constant(kfrc_cfg_ir::abi::normalize_disc_for_ty(
                                func, dst_ty, disc,
                            ));
                        }
                    }
                }
                val_from_type(func, dst_ty)
            } else {
                val_from_type(func, dst_ty)
            }
        }
        Opcode::SliceLen => {
            let mut base = ValueId(rec.a);
            for _ in 0..6 {
                let brec = func.inst(base);
                if brec.op == Opcode::Copy
                    || (brec.op == Opcode::Cast
                        && matches!(
                            decode_cast(brec.aux),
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
                // Static array length from type shape (`[T; N]` or `&[T; N]`), or non-ZST
                // Rust slice upper bound `0..=isize::MAX / elem_size` (excluding ZST `&[()]`).
                let slice_shape = match func.types.shape(func.ty(ValueId(rec.a))) {
                    TypeShape::Array { length, .. } => return SemanticVal::constant(*length),
                    TypeShape::Reference { pointee, .. }
                    | TypeShape::RawPointer { pointee, .. } => func.types.shape(*pointee),
                    other => other,
                };
                match slice_shape {
                    TypeShape::Array { length, .. } => SemanticVal::constant(*length),
                    TypeShape::Str => SemanticVal::range(0, i64::MAX as u64),
                    TypeShape::Slice { element } => {
                        if let Some(sa) = func.types.size_align(*element)
                            && sa.size > 0
                        {
                            SemanticVal::range(0, (i64::MAX as u64) / sa.size)
                        } else {
                            SemanticVal::Bottom
                        }
                    }
                    _ => SemanticVal::Bottom,
                }
            }
        }
        Opcode::SlicePtr => {
            let src_ty = func.ty(ValueId(rec.a));
            if matches!(func.types.shape(src_ty), TypeShape::Reference { .. }) {
                let align = guaranteed_ref_align(func, src_ty);
                SemanticVal::non_null_ref(align, 0)
            } else {
                SemanticVal::Bottom
            }
        }
        Opcode::BinOp => {
            let l = vals[rec.a as usize];
            let r = vals[rec.b as usize];
            if l == SemanticVal::Top || r == SemanticVal::Top {
                return SemanticVal::Top;
            }
            let op = decode_binop(rec.aux);
            if op == BinaryOp::Offset {
                return if l.is_non_null() {
                    SemanticVal::non_null()
                } else {
                    SemanticVal::Bottom
                };
            }
            let lhs_ty = func.ty(ValueId(rec.a));
            let Some((bits, ty_signed)) = func.scalar_int_info(lhs_ty) else {
                return SemanticVal::Bottom;
            };
            if bits == 0 || bits > 64 {
                return SemanticVal::Bottom;
            }
            let signed = rec.is_signed() || ty_signed;
            if let (Some(lc), Some(rc)) = (l.as_const(), r.as_const())
                && let Ok(res) = kfrc_cfg_ir::eval::eval_binop_typed(op, lc, rc, bits, signed)
            {
                return SemanticVal::constant(res);
            }
            if op == BinaryOp::Cmp {
                return if semantic_v2 {
                    SemanticVal::ordering()
                } else {
                    SemanticVal::Bottom
                };
            }
            if matches!(op, BinaryOp::Eq | BinaryOp::Ne)
                && !kfrc_cfg_ir::PassEnv::get().is_disabled("rust_validity_facts")
            {
                let check_vr = |val_v: ValueId, c: u64| -> Option<SemanticVal> {
                    let vr = func.types.scalar_valid_range(func.ty(val_v))?;
                    if vr.bits() == bits && !vr.is_full() {
                        let mask = if bits == 64 {
                            u64::MAX
                        } else {
                            (1u64 << bits) - 1
                        };
                        if !vr.contains(u128::from(c & mask)) {
                            return Some(SemanticVal::constant(u64::from(op == BinaryOp::Ne)));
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
            // x - x % k is floor(x / k) * k.
            if op == BinaryOp::Sub && !signed {
                let rem = func.inst(ValueId(rec.b));
                if rem.op == Opcode::BinOp
                    && decode_binop(rem.aux) == BinaryOp::Rem
                    && rem.a == rec.a
                    && !rem.is_signed()
                    && func.ty(ValueId(rec.b)) == lhs_ty
                    && let Some(k) = vals[rem.b as usize].as_const().filter(|&k| k != 0)
                {
                    let lf = l.facts();
                    let hi = lf.umax.min(u64::MAX >> (64 - bits));
                    return SemanticVal::range(lf.umin - lf.umin % k, hi - hi % k);
                }
            }
            eval_binop_abstract(op, l, r, bits, signed, semantic_v2)
        }
        Opcode::UnaryOp => {
            let x = vals[rec.a as usize];
            if x == SemanticVal::Top {
                return SemanticVal::Top;
            }
            let dst_ty = func.ty(v);
            let shape = func.types.shape(dst_ty);
            if let Some(xc) = x.as_const() {
                return match kfrc_cfg_ir::eval::eval_unop_typed(decode_unop(rec.aux), xc, shape) {
                    Some(res) => SemanticVal::constant(res),
                    None => SemanticVal::Bottom,
                };
            }
            if decode_unop(rec.aux) == UnaryOp::Not {
                if matches!(shape, TypeShape::Bool) {
                    return SemanticVal::range(0, 1);
                }
                if let Some((bits, false)) = func.scalar_int_info(dst_ty)
                    && bits <= 64
                    && let SemanticVal::Known(xf) = x
                {
                    let mask = if bits == 64 {
                        u64::MAX
                    } else {
                        (1u64 << bits) - 1
                    };
                    let mut f = SemanticFacts::UNCONSTRAINED;
                    f.known_zero = (xf.known_one & mask) | !mask;
                    f.known_one = xf.known_zero & mask;
                    f.umin = f.known_one;
                    f.umax = (!f.known_zero) & mask;
                    return SemanticVal::from_facts(f);
                }
            }
            val_from_type(func, dst_ty)
        }
        Opcode::Cast => {
            let x = vals[rec.a as usize];
            if x == SemanticVal::Top {
                return SemanticVal::Top;
            }
            let ckind = decode_cast(rec.aux);
            let dst_ty = func.ty(v);
            if ckind == CastKind::IntToInt
                && let Some((bits, dst_signed)) = func.scalar_int_info(dst_ty)
                && bits <= 64
            {
                let src_info = func.scalar_int_info(func.ty(ValueId(rec.a)));
                let is_signed_widen = src_info.is_some_and(|(sb, ss)| ss && bits > sb);
                let mask = if bits >= 64 {
                    u64::MAX
                } else {
                    (1u64 << bits) - 1
                };
                if !dst_signed && !is_signed_widen {
                    if let Some(xc) = x.as_const() {
                        return SemanticVal::constant(xc & mask);
                    }
                    let xf = x.facts();
                    let kz = (xf.known_zero & mask) | !mask;
                    let ko = xf.known_one & mask;
                    let mut f = SemanticFacts::UNCONSTRAINED;
                    f.known_zero = kz;
                    f.known_one = ko;
                    if xf.umax <= mask {
                        f.umin = xf.umin.max(ko);
                        f.umax = xf.umax.min(!kz);
                        f.excluded_small = xf.excluded_small;
                        f.non_null = xf.non_null || f.umin > 0;
                    } else {
                        f.umin = ko;
                        f.umax = mask & !kz;
                    }
                    return SemanticVal::from_facts(f);
                }
                if semantic_v2 && dst_signed {
                    if let Some(xc) = x.as_const() {
                        let res = if let Some((sb, true)) = src_info
                            && bits > sb
                        {
                            let sh = 64 - sb;
                            let sext = ((xc << sh) as i64) >> sh;
                            (sext as u64) & mask
                        } else {
                            xc & mask
                        };
                        return SemanticVal::constant(res);
                    }
                    if let Some((sb, true)) = src_info
                        && bits >= sb
                        && let SemanticVal::Known(xf) = x
                    {
                        let (smin, smax) = xf.signed_bounds(sb);
                        return SemanticVal::signed_range(smin, smax, bits);
                    }
                    if let Some((sb, false)) = src_info
                        && let SemanticVal::Known(xf) = x
                    {
                        if bits > sb {
                            // Zero-extending unsigned narrow int into wider signed int is non-negative!
                            let hi = xf.umax.min((1u64 << sb) - 1);
                            let lo = xf.umin.min(hi);
                            return SemanticVal::signed_range(lo as i64, hi as i64, bits);
                        }
                        if bits == sb && bits >= 2 {
                            let pos_max = (1u64 << (bits - 1)) - 1;
                            if xf.umax <= pos_max {
                                let lo = xf.umin.min(xf.umax);
                                return SemanticVal::signed_range(lo as i64, xf.umax as i64, bits);
                            }
                        }
                    }
                }
            }
            if matches!(ckind, CastKind::PtrToPtr | CastKind::Transmute)
                && !matches!(func.types.shape(dst_ty), TypeShape::Float { .. })
                && func.types.size_align(func.ty(ValueId(rec.a))).map(|s| s.size)
                    == func.types.size_align(dst_ty).map(|s| s.size)
            {
                if semantic_v2
                    && ckind == CastKind::Transmute
                    && let Some((bits, dst_signed)) = func.scalar_int_info(dst_ty)
                    && let Some((sb, src_signed)) = func.scalar_int_info(func.ty(ValueId(rec.a)))
                    && bits == sb
                    && bits >= 2
                    && bits <= 64
                    && let SemanticVal::Known(xf) = x
                {
                    if let Some(xc) = x.as_const() {
                        let mask = if bits >= 64 {
                            u64::MAX
                        } else {
                            (1u64 << bits) - 1
                        };
                        return SemanticVal::constant(xc & mask);
                    }
                    if !src_signed && !dst_signed {
                        let mask = if bits >= 64 {
                            u64::MAX
                        } else {
                            (1u64 << bits) - 1
                        };
                        let mut f = SemanticFacts::UNCONSTRAINED;
                        f.known_zero = (xf.known_zero & mask) | !mask;
                        f.known_one = xf.known_one & mask;
                        f.umin = xf.umin.min(mask).max(f.known_one);
                        f.umax = xf.umax.min(mask).min(!f.known_zero);
                        f.excluded_small = xf.excluded_small;
                        f.non_null = xf.non_null || f.umin > 0;
                        return SemanticVal::from_facts(f);
                    }
                    let pos_max = (1u64 << (bits - 1)) - 1;
                    if !src_signed && dst_signed && xf.umax <= pos_max {
                        let lo = xf.umin.min(xf.umax);
                        return SemanticVal::signed_range(lo as i64, xf.umax as i64, bits);
                    }
                    if src_signed && !dst_signed && xf.smin >= 0 && xf.smax >= xf.smin {
                        let mut f = SemanticFacts::UNCONSTRAINED;
                        f.umin = xf.smin as u64;
                        f.umax = (xf.smax as u64).min(pos_max);
                        f.known_zero = xf.known_zero;
                        f.known_one = xf.known_one;
                        f.excluded_small = xf.excluded_small;
                        f.non_null = f.umin > 0;
                        return SemanticVal::from_facts(f);
                    }
                }
                let ty_sv = val_from_type(func, dst_ty);
                let is_unsigned_dst = is_unsigned_valid_range_ty(func, dst_ty, 4);
                let xf = x.facts();
                let src_non_null = x.is_non_null();
                if !matches!(ty_sv, SemanticVal::Bottom) {
                    if semantic_v2
                        && let SemanticVal::Known(mut tf) = ty_sv
                    {
                        if src_non_null {
                            tf.non_null = true;
                        }
                        if xf.align_log2 > tf.align_log2 {
                            tf.align_log2 = xf.align_log2;
                        }
                        if xf.deref_bytes > tf.deref_bytes {
                            tf.deref_bytes = xf.deref_bytes;
                        }
                        if matches!(ckind, CastKind::Transmute) {
                            tf.excluded_small |= xf.excluded_small;
                        }
                        return SemanticVal::from_facts(tf);
                    }
                    return ty_sv;
                }
                if src_non_null
                    || (is_unsigned_dst && (xf.known_zero != 0 || xf.known_one != 0))
                    || (semantic_v2 && xf.excluded_small != 0)
                {
                    let mut f = SemanticFacts::UNCONSTRAINED;
                    if is_unsigned_dst {
                        f.known_zero = xf.known_zero;
                        f.known_one = xf.known_one;
                        f.umin = if src_non_null {
                            1u64.max(xf.known_one)
                        } else {
                            xf.known_one
                        };
                        f.umax = !xf.known_zero;
                    }
                    f.non_null = src_non_null;
                    f.align_log2 = xf.align_log2;
                    f.deref_bytes = xf.deref_bytes;
                    if semantic_v2 {
                        f.excluded_small = xf.excluded_small;
                        if !is_unsigned_dst {
                            f.smin = xf.smin;
                            f.smax = xf.smax;
                        }
                    }
                    return SemanticVal::from_facts(f);
                }
            }
            val_from_type(func, dst_ty)
        }
        Opcode::MakeAggregate if rec.b == 1 => {
            let f0 = ValueId(func.extra_slice(rec.a, rec.b)[0]);
            if func.types.size_align(func.ty(v)).map(|s| s.size)
                == func.types.size_align(func.ty(f0)).map(|s| s.size)
            {
                let ty_sv = val_from_type(func, func.ty(v));
                if !matches!(ty_sv, SemanticVal::Bottom) {
                    ty_sv
                } else {
                    vals[f0.index()]
                }
            } else {
                val_from_type(func, func.ty(v))
            }
        }
        Opcode::FieldAddr | Opcode::IndexAddr => {
            let base = vals[rec.a as usize];
            if base.is_non_null() {
                SemanticVal::non_null()
            } else {
                SemanticVal::Bottom
            }
        }
        Opcode::Field => {
            let brec = func.inst(ValueId(rec.a));
            let base_sv = if brec.op == Opcode::CheckedBinOp && rec.aux <= 1 {
                eval_checked_binop_field_lattice(func, brec, rec.aux, vals)
                    .unwrap_or_else(|| val_from_type(func, func.ty(v)))
            } else if (brec.op == Opcode::PackWords || brec.op == Opcode::MakeSlice)
                && rec.aux <= 1
            {
                vals[if rec.aux == 0 { brec.a } else { brec.b } as usize]
            } else if brec.op == Opcode::MakeAggregate {
                let fields = func.extra_slice(brec.a, brec.b);
                if let Some(&raw) = fields.get(rec.aux as usize) {
                    vals[raw as usize]
                } else {
                    val_from_type(func, func.ty(v))
                }
            } else {
                val_from_type(func, func.ty(v))
            };
            let agg_ty = func.ty(ValueId(rec.a));
            let base_sv = if !kfrc_cfg_ir::PassEnv::get().is_disabled("rust_validity_facts")
                && let Some(agg) = func.types.aggregate(agg_ty)
                && let Some(field) = agg.fields.get(rec.aux as usize)
                && let Some(pair_sv) =
                    pair_lane_lattice(func, agg_ty, field.offset, func.ty(v), false)
            {
                base_sv.meet(pair_sv)
            } else {
                base_sv
            };
            if rec.aux == 0 && matches!(func.types.shape(agg_ty), TypeShape::Reference { .. }) {
                let align = if !kfrc_cfg_ir::PassEnv::get().is_disabled("rust_validity_facts") {
                    guaranteed_ref_align(func, agg_ty)
                } else {
                    1
                };
                base_sv.meet(SemanticVal::non_null_ref(align, 0))
            } else {
                base_sv
            }
        }
        Opcode::VecUnary => {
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
                kfrc_body::Simd128Op::Bitmask8 => SemanticVal::range(0, mask_max(8)),
                kfrc_body::Simd128Op::Bitmask16 => SemanticVal::range(0, mask_max(16)),
                kfrc_body::Simd128Op::Bitmask32 => SemanticVal::range(0, mask_max(32)),
                kfrc_body::Simd128Op::Bitmask64 => SemanticVal::range(0, mask_max(64)),
                _ => SemanticVal::Bottom,
            }
        }
        Opcode::ExtractWord => {
            let brec = func.inst(ValueId(rec.a));
            if brec.op == Opcode::CheckedBinOp
                && rec.aux <= 1
                && let Some(sv) = eval_checked_binop_field_lattice(func, brec, rec.aux, vals)
            {
                return sv;
            }
            let agg_ty = func.ty(ValueId(rec.a));
            let mut sv = val_from_type(func, func.ty(v));
            if !kfrc_cfg_ir::PassEnv::get().is_disabled("rust_validity_facts")
                && rec.aux <= 1
                && let Some(pair_sv) =
                    pair_lane_lattice(func, agg_ty, u64::from(rec.aux) * 8, func.ty(v), true)
            {
                sv = sv.meet(pair_sv);
            }
            if rec.aux == 0 && matches!(func.types.shape(agg_ty), TypeShape::Reference { .. }) {
                let align = if !kfrc_cfg_ir::PassEnv::get().is_disabled("rust_validity_facts") {
                    guaranteed_ref_align(func, agg_ty)
                } else {
                    1
                };
                sv.meet(SemanticVal::non_null_ref(align, 0))
            } else {
                sv
            }
        }
        Opcode::Call => {
            // Skip Rust bool/enum narrowing for unmangled `extern "C"` FFI calls, while still
            // respecting any side-column `return_fact` stamped from interprocedural summaries.
            let ty = func.ty(v);
            let type_sv = match seed_value_facts(func, v) {
                Some(f) => SemanticVal::from_facts(f),
                None => SemanticVal::Bottom,
            };
            let fact_sv = val_from_fact(func, ty, func.fact(v));
            type_sv.meet(fact_sv)
        }
        Opcode::Load
        | Opcode::CallIndirect
        | Opcode::InlineAsm
        | Opcode::HeapAlloc
        | Opcode::VariantPayload => {
            // L46: `HeapAlloc` (`GlobalAlloc`) is fallible and may return null; `seed_from_ty`
            // never fabricates `NonNull` for raw pointers.
            val_from_type(func, func.ty(v))
        }
        Opcode::Select => {
            let c = vals[rec.aux as usize];
            if let Some(0) = c.as_const() {
                vals[rec.b as usize]
            } else if c.as_const().is_some() {
                vals[rec.a as usize]
            } else if matches!(
                func.types.shape(func.ty(v)),
                TypeShape::Int { signed: false, .. }
            ) && let Some((x, bounded)) =
                assumed_integer_range(func, ValueId(rec.aux), vals, semantic_v2)
                && x.0 == rec.a
            {
                bounded.join(vals[rec.b as usize])
            } else {
                vals[rec.a as usize].join(vals[rec.b as usize])
            }
        }
        Opcode::SlotAddr => {
            let align = func
                .slots
                .get(rec.aux as usize)
                .map_or(1u64, |s| u64::from(s.align));
            let size = func.slots.get(rec.aux as usize).map_or(0u32, |s| s.size);
            SemanticVal::non_null_ref(align, size)
        }
        Opcode::TlsAddr => SemanticVal::non_null(),
        Opcode::IntIntrinsic => {
            if let Some(intr) = func.intrinsics.get(rec.aux as usize)
                && matches!(
                    intr,
                    kfrc_body::IntegerIntrinsic::SaturatingAdd
                        | kfrc_body::IntegerIntrinsic::SaturatingSub
                )
                && let Some((bits, false)) = func.scalar_int_info(func.ty(v))
                && bits > 0
                && bits <= 64
            {
                let args = func.extra_slice(rec.a, rec.b);
                if args.len() == 2 {
                    let l = vals[args[0] as usize];
                    let r = vals[args[1] as usize];
                    if l == SemanticVal::Top || r == SemanticVal::Top {
                        return SemanticVal::Top;
                    }
                    let mask = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
                    let lf = l.facts();
                    let rf = r.facts();
                    let lmin = lf.umin.min(mask);
                    let lmax = lf.umax.min(mask);
                    let rmin = rf.umin.min(mask);
                    let rmax = rf.umax.min(mask);
                    if lmin <= lmax && rmin <= rmax {
                        return match intr {
                            kfrc_body::IntegerIntrinsic::SaturatingAdd => {
                                let lo = (u128::from(lmin) + u128::from(rmin)).min(u128::from(mask)) as u64;
                                let hi = (u128::from(lmax) + u128::from(rmax)).min(u128::from(mask)) as u64;
                                if lo == hi {
                                    SemanticVal::constant(lo)
                                } else {
                                    SemanticVal::range(lo, hi)
                                }
                            }
                            kfrc_body::IntegerIntrinsic::SaturatingSub => {
                                let lo = lmin.saturating_sub(rmax);
                                let hi = lmax.saturating_sub(rmin);
                                if lo == hi {
                                    SemanticVal::constant(lo)
                                } else {
                                    SemanticVal::range(lo, hi)
                                }
                            }
                            _ => val_from_type(func, func.ty(v)),
                        };
                    }
                }
            }
            val_from_type(func, func.ty(v))
        }
        Opcode::SymbolAddr => {
            if func.is_weak_extern_symbol(kfrc_cfg_ir::ir::SymbolId(rec.aux)) {
                SemanticVal::Bottom
            } else {
                SemanticVal::non_null()
            }
        }
        _ => SemanticVal::Bottom,
    }
}

fn eval_binop_abstract(
    op: BinaryOp,
    l: SemanticVal,
    r: SemanticVal,
    bits: u8,
    signed: bool,
    semantic_v2: bool,
) -> SemanticVal {
    if matches!(l, SemanticVal::Bottom) && matches!(r, SemanticVal::Bottom) {
        return SemanticVal::Bottom;
    }
    let type_max = if bits >= 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    let narrow_default = || {
        if !signed && bits < 64 {
            SemanticVal::range(0, type_max)
        } else if signed && bits < 64 {
            let ty_min = -(1i64 << (bits - 1));
            let ty_max = (1i64 << (bits - 1)) - 1;
            SemanticVal::signed_range(ty_min, ty_max, bits)
        } else {
            SemanticVal::Bottom
        }
    };
    let lf = l.facts();
    let rf = r.facts();
    let (lz, lo, lmin, lmax) = (lf.known_zero, lf.known_one, lf.umin, lf.umax);
    let (rz, ro, rmin, rmax) = (rf.known_zero, rf.known_one, rf.umin, rf.umax);

    match op {
        BinaryOp::BitAnd => {
            let mut f = SemanticFacts::UNCONSTRAINED;
            f.known_zero = lz | rz | (!type_max & if !signed { u64::MAX } else { 0 });
            f.known_one = lo & ro;
            f.umin = f.known_one;
            f.umax = lmax.min(rmax).min(!f.known_zero);
            SemanticVal::from_facts(f)
        }
        BinaryOp::BitOr | BinaryOp::BitOrDisjoint => {
            let mut f = SemanticFacts::UNCONSTRAINED;
            f.known_zero = lz & rz;
            f.known_one = lo | ro;
            f.umin = lmin.max(rmin).max(f.known_one);
            f.umax = !f.known_zero;
            SemanticVal::from_facts(f)
        }
        BinaryOp::BitXor => {
            let mut f = SemanticFacts::UNCONSTRAINED;
            f.known_zero = (lz & rz) | (lo & ro);
            f.known_one = (lz & ro) | (lo & rz);
            f.umin = f.known_one;
            f.umax = !f.known_zero;
            SemanticVal::from_facts(f)
        }
        BinaryOp::Add if !signed => {
            if let (Some(min), Some(max)) = (lmin.checked_add(rmin), lmax.checked_add(rmax))
                && max <= type_max
            {
                SemanticVal::range(min, max)
            } else {
                narrow_default()
            }
        }
        BinaryOp::AddUnchecked if !signed => {
            let min = lmin.saturating_add(rmin).min(type_max);
            let max = lmax.saturating_add(rmax).min(type_max);
            if min <= max {
                SemanticVal::range(min, max)
            } else {
                narrow_default()
            }
        }
        BinaryOp::AddUnchecked if signed && semantic_v2 => {
            let (lsmin, lsmax) = lf.signed_bounds(bits);
            let (rsmin, rsmax) = rf.signed_bounds(bits);
            let ty_min = if bits == 64 {
                i64::MIN
            } else {
                -(1i64 << (bits - 1))
            };
            let ty_max = if bits == 64 {
                i64::MAX
            } else {
                (1i64 << (bits - 1)) - 1
            };
            let min = lsmin.saturating_add(rsmin).clamp(ty_min, ty_max);
            let max = lsmax.saturating_add(rsmax).clamp(ty_min, ty_max);
            if min <= max {
                SemanticVal::signed_range(min, max, bits)
            } else {
                narrow_default()
            }
        }
        BinaryOp::Sub if !signed && lmin >= rmax && lmax <= type_max => {
            SemanticVal::range(lmin - rmax, lmax - rmin)
        }
        BinaryOp::SubUnchecked if !signed => {
            let max = lmax.min(type_max).saturating_sub(rmin);
            let min = lmin.saturating_sub(rmax).min(max);
            SemanticVal::range(min, max)
        }
        BinaryOp::SubUnchecked if signed && semantic_v2 => {
            let (lsmin, lsmax) = lf.signed_bounds(bits);
            let (rsmin, rsmax) = rf.signed_bounds(bits);
            let ty_min = if bits == 64 {
                i64::MIN
            } else {
                -(1i64 << (bits - 1))
            };
            let ty_max = if bits == 64 {
                i64::MAX
            } else {
                (1i64 << (bits - 1)) - 1
            };
            let min = lsmin.saturating_sub(rsmax).clamp(ty_min, ty_max);
            let max = lsmax.saturating_sub(rsmin).clamp(ty_min, ty_max);
            if min <= max {
                SemanticVal::signed_range(min, max, bits)
            } else {
                narrow_default()
            }
        }
        BinaryOp::Mul if !signed => {
            if let (Some(min), Some(max)) = (lmin.checked_mul(rmin), lmax.checked_mul(rmax))
                && max <= type_max
            {
                SemanticVal::range(min, max)
            } else {
                narrow_default()
            }
        }
        BinaryOp::MulUnchecked if !signed => {
            let min = lmin.saturating_mul(rmin).min(type_max);
            let max = lmax.saturating_mul(rmax).min(type_max);
            if min <= max {
                SemanticVal::range(min, max)
            } else {
                narrow_default()
            }
        }
        BinaryOp::Shr if !signed && rmax < u64::from(bits) && lmax <= type_max => {
            SemanticVal::range(lmin >> rmax, lmax >> rmin)
        }
        BinaryOp::ShrUnchecked if !signed => {
            let max_shift = u64::from(bits).saturating_sub(1);
            let eff_rmax = rmax.min(max_shift);
            let eff_rmin = rmin.min(eff_rmax);
            SemanticVal::range(
                lmin.min(type_max) >> eff_rmax,
                lmax.min(type_max) >> eff_rmin,
            )
        }
        BinaryOp::Shl if !signed && rmax < u64::from(bits) => {
            if rmin == rmax && lmax <= (type_max >> rmin) {
                SemanticVal::range(lmin << rmin, lmax << rmin)
            } else {
                narrow_default()
            }
        }
        BinaryOp::ShlUnchecked if !signed => {
            let max_shift = u64::from(bits).saturating_sub(1);
            if rmin == rmax && rmin <= max_shift {
                let shift = rmin as u32;
                let low_zero = if shift == 0 { 0 } else { (1u64 << shift) - 1 };
                let mut f = SemanticFacts::UNCONSTRAINED;
                f.known_zero = low_zero | (!type_max);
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
                f.umin = umin.min(umax);
                f.umax = umax;
                if f.umin == f.umax {
                    f.known_one = f.umin;
                }
                SemanticVal::from_facts(f)
            } else {
                narrow_default()
            }
        }
        BinaryOp::Div | BinaryOp::DivExact if !signed && rmin > 0 && lmax <= type_max => {
            SemanticVal::range(lmin / rmax, lmax / rmin)
        }
        BinaryOp::Rem if !signed && rmin > 0 && lmax <= type_max => {
            SemanticVal::range(0, lmax.min(rmax - 1))
        }
        BinaryOp::Lt if !signed => {
            if lmax < rmin {
                SemanticVal::constant(1)
            } else if lmin >= rmax {
                SemanticVal::constant(0)
            } else {
                SemanticVal::range(0, 1)
            }
        }
        BinaryOp::Le if !signed => {
            if lmax <= rmin {
                SemanticVal::constant(1)
            } else if lmin > rmax {
                SemanticVal::constant(0)
            } else {
                SemanticVal::range(0, 1)
            }
        }
        BinaryOp::Gt if !signed => {
            if lmin > rmax {
                SemanticVal::constant(1)
            } else if lmax <= rmin {
                SemanticVal::constant(0)
            } else {
                SemanticVal::range(0, 1)
            }
        }
        BinaryOp::Ge if !signed => {
            if lmin >= rmax {
                SemanticVal::constant(1)
            } else if lmax < rmin {
                SemanticVal::constant(0)
            } else {
                SemanticVal::range(0, 1)
            }
        }
        BinaryOp::Lt if signed && semantic_v2 => {
            let (lsmin, lsmax) = lf.signed_bounds(bits);
            let (rsmin, rsmax) = rf.signed_bounds(bits);
            if lsmax < rsmin {
                SemanticVal::constant(1)
            } else if lsmin >= rsmax {
                SemanticVal::constant(0)
            } else {
                SemanticVal::range(0, 1)
            }
        }
        BinaryOp::Le if signed && semantic_v2 => {
            let (lsmin, lsmax) = lf.signed_bounds(bits);
            let (rsmin, rsmax) = rf.signed_bounds(bits);
            if lsmax <= rsmin {
                SemanticVal::constant(1)
            } else if lsmin > rsmax {
                SemanticVal::constant(0)
            } else {
                SemanticVal::range(0, 1)
            }
        }
        BinaryOp::Gt if signed && semantic_v2 => {
            let (lsmin, lsmax) = lf.signed_bounds(bits);
            let (rsmin, rsmax) = rf.signed_bounds(bits);
            if lsmin > rsmax {
                SemanticVal::constant(1)
            } else if lsmax <= rsmin {
                SemanticVal::constant(0)
            } else {
                SemanticVal::range(0, 1)
            }
        }
        BinaryOp::Ge if signed && semantic_v2 => {
            let (lsmin, lsmax) = lf.signed_bounds(bits);
            let (rsmin, rsmax) = rf.signed_bounds(bits);
            if lsmin >= rsmax {
                SemanticVal::constant(1)
            } else if lsmax < rsmin {
                SemanticVal::constant(0)
            } else {
                SemanticVal::range(0, 1)
            }
        }
        BinaryOp::Eq | BinaryOp::Ne => {
            let eq_disjoint = if !signed || bits == 64 {
                ((lo & rz) | (lz & ro)) != 0
                    || lmax < rmin
                    || rmax < lmin
                    || (semantic_v2
                        && (r.as_const().is_some_and(|rc| lf.excludes_const(rc))
                            || l.as_const().is_some_and(|lc| rf.excludes_const(lc))))
            } else if semantic_v2 {
                let (lsmin, lsmax) = lf.signed_bounds(bits);
                let (rsmin, rsmax) = rf.signed_bounds(bits);
                lsmax < rsmin
                    || rsmax < lsmin
                    || r.as_const()
                        .is_some_and(|rc| rc < 8 && (lf.excluded_small & (1u8 << (rc as u8))) != 0)
                    || l.as_const()
                        .is_some_and(|lc| lc < 8 && (rf.excluded_small & (1u8 << (lc as u8))) != 0)
            } else {
                false
            };
            if eq_disjoint {
                SemanticVal::constant(u64::from(op == BinaryOp::Ne))
            } else {
                SemanticVal::range(0, 1)
            }
        }
        _ => SemanticVal::Bottom,
    }
}

fn lattice_from_valid_range(
    func: &Function,
    val_ty: kfrc_body::TyId,
    vr: kfrc_body::ScalarValidRange,
) -> Option<SemanticVal> {
    if vr.bits() == 0 || vr.bits() > 64 || vr.is_full() {
        return None;
    }
    let is_signed = !is_unsigned_valid_range_ty(func, val_ty, 4);
    Some(SemanticVal::from_facts(
        SemanticFacts::from_valid_range_typed(vr, is_signed),
    ))
}

fn pair_lane_lattice(
    func: &Function,
    agg_ty: kfrc_body::TyId,
    byte_offset: u64,
    lane_ty: kfrc_body::TyId,
    is_extract_word: bool,
) -> Option<SemanticVal> {
    let kfrc_body::ScalarValidity::Pair {
        first,
        second,
        second_offset,
    } = func.types.scalar_validity(agg_ty)?
    else {
        return None;
    };
    let vr = if byte_offset == 0 {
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

/// Evaluate `Field(CheckedBinOp, 0|1)` / `ExtractWord(CheckedBinOp, 0|1)` in the SCCP lattice:
/// handles constant folding, algebraic identities (`+0`, `-0`, `x - x`, `*1`, `*0`), and
/// unsigned range-proven overflow / non-overflow (`field 1 -> Const(0|1)`).
fn eval_checked_binop_field_lattice(
    func: &Function,
    cb_rec: kfrc_cfg_ir::ir::InstRec,
    field_idx: u32,
    vals: &[SemanticVal],
) -> Option<SemanticVal> {
    if cb_rec.op != Opcode::CheckedBinOp || field_idx > 1 {
        return None;
    }
    let l = vals[cb_rec.a as usize];
    let r = vals[cb_rec.b as usize];
    if l == SemanticVal::Top || r == SemanticVal::Top {
        return Some(SemanticVal::Top);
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
        return Some(SemanticVal::constant(if field_idx == 0 {
            res
        } else {
            u64::from(ovf)
        }));
    }

    match op {
        BinaryOp::AddWithOverflow => {
            if r.as_const() == Some(0) {
                return Some(if field_idx == 0 {
                    l
                } else {
                    SemanticVal::constant(0)
                });
            }
            if l.as_const() == Some(0) {
                return Some(if field_idx == 0 {
                    r
                } else {
                    SemanticVal::constant(0)
                });
            }
        }
        BinaryOp::SubWithOverflow => {
            if r.as_const() == Some(0) {
                return Some(if field_idx == 0 {
                    l
                } else {
                    SemanticVal::constant(0)
                });
            }
            if cb_rec.a == cb_rec.b {
                return Some(SemanticVal::constant(0));
            }
        }
        BinaryOp::MulWithOverflow => {
            if r.as_const() == Some(1) {
                return Some(if field_idx == 0 {
                    l
                } else {
                    SemanticVal::constant(0)
                });
            }
            if l.as_const() == Some(1) {
                return Some(if field_idx == 0 {
                    r
                } else {
                    SemanticVal::constant(0)
                });
            }
            if r.as_const() == Some(0) || l.as_const() == Some(0) {
                return Some(SemanticVal::constant(0));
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
        let lf = l.facts();
        let rf = r.facts();
        let lmin = lf.umin;
        let lmax = lf.umax.min(max_val);
        let rmin = rf.umin;
        let rmax = rf.umax.min(max_val);
        if lmin <= lmax && rmin <= rmax {
            match op {
                BinaryOp::AddWithOverflow => {
                    let sum_max = u128::from(lmax) + u128::from(rmax);
                    let sum_min = u128::from(lmin) + u128::from(rmin);
                    if sum_max <= u128::from(max_val) {
                        return Some(if field_idx == 1 {
                            SemanticVal::constant(0)
                        } else {
                            SemanticVal::range(sum_min as u64, sum_max as u64)
                        });
                    }
                    if field_idx == 1 && sum_min > u128::from(max_val) {
                        return Some(SemanticVal::constant(1));
                    }
                }
                BinaryOp::SubWithOverflow => {
                    if lmin >= rmax {
                        return Some(if field_idx == 1 {
                            SemanticVal::constant(0)
                        } else {
                            SemanticVal::range(lmin - rmax, lmax - rmin)
                        });
                    }
                    if field_idx == 1 && lmax < rmin {
                        return Some(SemanticVal::constant(1));
                    }
                }
                BinaryOp::MulWithOverflow => {
                    let prod_max = u128::from(lmax) * u128::from(rmax);
                    let prod_min = u128::from(lmin) * u128::from(rmin);
                    if prod_max <= u128::from(max_val) {
                        return Some(if field_idx == 1 {
                            SemanticVal::constant(0)
                        } else {
                            SemanticVal::range(prod_min as u64, prod_max as u64)
                        });
                    }
                    if field_idx == 1 && prod_min > u128::from(max_val) {
                        return Some(SemanticVal::constant(1));
                    }
                }
                _ => {}
            }
        }
    }
    None
}
