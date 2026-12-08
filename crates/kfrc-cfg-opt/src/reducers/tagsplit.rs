use super::*;

/// 5. `tagsplit`: Clone a small non-loop merge block `M` when an incoming edge passes a
///    constant for a block param `p` that controls `M`'s `Branch`/`Switch` (or `Discriminant(p)`),
///    so subsequent forward folding collapses enum `match` / `drop` checks along that path.
pub fn run_tagsplit(func: &mut Function) -> u32 {
    const MAX_CLONES: u32 = 8;
    const MAX_REGION_INSTS: usize = 12;

    let preds = func.predecessors();
    let n_orig = func.blocks.len();
    let mut clones = 0u32;

    // Identify back-edge targets (loop headers) to never split loop headers.
    let rpo = func.compute_rpo();
    let mut rpo_pos = vec![usize::MAX; n_orig];
    for (i, &b) in rpo.iter().enumerate() {
        rpo_pos[b.index()] = i;
    }
    let mut is_loop_header = vec![false; n_orig];
    for (bi, blk) in func.blocks.iter().enumerate() {
        if rpo_pos[bi] == usize::MAX {
            continue;
        }
        blk.term.for_each_target(|t| {
            if rpo_pos[t.block.index()] <= rpo_pos[bi] {
                is_loop_header[t.block.index()] = true;
            }
        });
    }

    for mi in 1..n_orig {
        if clones >= MAX_CLONES {
            break;
        }
        if is_loop_header[mi] || func.blocks[mi].is_cold || preds[mi].len() < 2 {
            continue;
        }
        if func.blocks[mi].params.is_empty() || func.blocks[mi].params.len() > 8 {
            continue;
        }
        let live_insts: Vec<ValueId> = func.blocks[mi]
            .insts
            .iter()
            .copied()
            .filter(|&v| !func.inst(v).is_dead())
            .collect();
        if live_insts.len() > MAX_REGION_INSTS {
            continue;
        }
        // Only split blocks ending in `Branch` or `Switch`.
        let ctrl_v = match func.blocks[mi].term {
            Terminator::Branch { cond, .. } => cond,
            Terminator::Switch { discriminant, .. } => discriminant,
            _ => continue,
        };
        // Check if `ctrl_v` depends on one of `M`'s block params `p_idx` through pure ops inside `M`.
        let params = func.blocks[mi].params.clone();
        let m_set: HashSet<ValueId> = live_insts.iter().copied().chain(params.iter().copied()).collect();

        // Ensure no value defined inside `M` (params or insts) is used OUTSIDE `M`!
        // (Otherwise cloning `M` would break SSA dominance of external uses.)
        let mut has_external_use = false;
        for (bi, blk) in func.blocks.iter().enumerate() {
            if bi == mi {
                continue;
            }
            for &v in &blk.insts {
                if func.inst(v).is_dead() {
                    continue;
                }
                func.for_each_operand(v, |op| {
                    if m_set.contains(&op) {
                        has_external_use = true;
                    }
                });
            }
            blk.term.for_each_target(|t| {
                for &a in func.edge_arg_slice(t.args) {
                    if m_set.contains(&a) {
                        has_external_use = true;
                    }
                }
            });
            match blk.term {
                Terminator::Return(Some(rv)) if m_set.contains(&rv) => has_external_use = true,
                Terminator::Branch { cond, .. } if m_set.contains(&cond) => has_external_use = true,
                Terminator::Switch { discriminant, .. } if m_set.contains(&discriminant) => {
                    has_external_use = true;
                }
                _ => {}
            }
            if has_external_use {
                break;
            }
        }
        if has_external_use {
            continue;
        }

        // Find a param `p_idx` that directly feeds `ctrl_v` (directly, via `Discriminant`,
        // or via a single `BinOp` comparison with a constant).
        let target_param_idx = params.iter().position(|&pv| {
            if ctrl_v == pv {
                return true;
            }
            let crec = func.inst(ctrl_v);
            match crec.op {
                Opcode::Discriminant | Opcode::Copy | Opcode::Cast => ValueId(crec.a) == pv,
                Opcode::BinOp => {
                    let op = decode_binop(crec.aux);
                    matches!(
                        op,
                        BinaryOp::Eq
                            | BinaryOp::Ne
                            | BinaryOp::Lt
                            | BinaryOp::Le
                            | BinaryOp::Gt
                            | BinaryOp::Ge
                    ) && ((ValueId(crec.a) == pv && scalar_const_u64(func, ValueId(crec.b)).is_some())
                        || (ValueId(crec.b) == pv && scalar_const_u64(func, ValueId(crec.a)).is_some()))
                }
                _ => false,
            }
        });
        let Some(p_idx) = target_param_idx else {
            continue;
        };

        // Find predecessors of `M` that pass a scalar constant for `params[p_idx]`.
        let mut const_edges: Vec<(usize, u64)> = Vec::new();
        for &pb in &preds[mi] {
            let mut found_c = None;
            func.blocks[pb.index()].term.for_each_target(|t| {
                if t.block == BlockId(mi as u32) {
                    let args = func.edge_arg_slice(t.args);
                    if let Some(&arg_v) = args.get(p_idx)
                        && let Some(c) = scalar_const_u64(func, arg_v)
                    {
                        found_c = Some(c);
                    }
                }
            });
            if let Some(c) = found_c {
                const_edges.push((pb.index(), c));
            }
        }
        if const_edges.is_empty() {
            continue;
        }

        // Group constant edges by constant value `c`, and clone `M` once per distinct `c`!
        let mut by_const: HashMap<u64, Vec<usize>> = HashMap::default();
        for (pbi, c) in const_edges {
            by_const.entry(c).or_default().push(pbi);
        }
        for (c_val, pbis) in by_const {
            if clones >= MAX_CLONES {
                break;
            }
            let clone_bb = func.new_block();
            func.blocks[clone_bb.index()].loop_depth = func.blocks[mi].loop_depth;
            func.blocks[clone_bb.index()].is_cold = func.blocks[mi].is_cold;

            let mut vmap: HashMap<ValueId, ValueId> = HashMap::default();
            for (k, &orig_p) in params.iter().enumerate() {
                let p_ty = func.ty(orig_p);
                if k == p_idx {
                    let cv = emit_scalar_const(func, clone_bb, c_val, p_ty);
                    vmap.insert(orig_p, cv);
                } else {
                    let np = func.add_block_param(clone_bb, p_ty);
                    vmap.insert(orig_p, np);
                }
            }
            let remap = |v: ValueId, vmap: &HashMap<ValueId, ValueId>| -> ValueId {
                vmap.get(&v).copied().unwrap_or(v)
            };
            for &ov in &live_insts {
                let mut rec = func.inst(ov);
                let ty = func.ty(ov);
                let fact = func.fact(ov);
                match rec.op {
                    Opcode::Param
                    | Opcode::BlockParam
                    | Opcode::Const
                    | Opcode::SymbolAddr
                    | Opcode::TlsAddr
                    | Opcode::SlotAddr
                    | Opcode::StorageLive
                    | Opcode::StorageDead => {}
                    Opcode::Copy
                    | Opcode::Opaque
                    | Opcode::UnaryOp
                    | Opcode::Cast
                    | Opcode::Field
                    | Opcode::Discriminant
                    | Opcode::VariantPayload
                    | Opcode::SlicePtr
                    | Opcode::SliceLen
                    | Opcode::FieldAddr
                    | Opcode::Load
                    | Opcode::Escape
                    | Opcode::Assume
                    | Opcode::ExtractWord
                    | Opcode::VecUnary => {
                        rec.a = remap(ValueId(rec.a), &vmap).0;
                    }
                    Opcode::BinOp
                    | Opcode::CheckedBinOp
                    | Opcode::UpdateField
                    | Opcode::MakeSlice
                    | Opcode::IndexAddr
                    | Opcode::Store
                    | Opcode::BoundsCheck
                    | Opcode::HeapAlloc
                    | Opcode::PackWords
                    | Opcode::VecBinOp => {
                        rec.a = remap(ValueId(rec.a), &vmap).0;
                        rec.b = remap(ValueId(rec.b), &vmap).0;
                    }
                    Opcode::Select => {
                        rec.aux = remap(ValueId(rec.aux), &vmap).0;
                        rec.a = remap(ValueId(rec.a), &vmap).0;
                        rec.b = remap(ValueId(rec.b), &vmap).0;
                    }
                    Opcode::IntIntrinsic
                    | Opcode::FloatIntrinsic
                    | Opcode::VecOp3
                    | Opcode::MakeAggregate
                    | Opcode::MakeVariant
                    | Opcode::CopyBytes
                    | Opcode::HeapFree
                    | Opcode::Call
                    | Opcode::CallIndirect
                    | Opcode::InlineAsm => {
                        let ops: Vec<u32> = func
                            .extra_slice(rec.a, rec.b)
                            .iter()
                            .map(|&x| remap(ValueId(x), &vmap).0)
                            .collect();
                        let (ns, nl) = func.push_extra(&ops);
                        rec.a = ns;
                        rec.b = nl;
                    }
                }
                rec.flags &= !inst_flags::DEAD;
                let nv = func.append_inst(clone_bb, rec, ty, fact);
                vmap.insert(ov, nv);
            }

            // Clone and remap terminator of `M`.
            let orig_term = func.blocks[mi].term.clone();
            let remap_target = |t: JumpTarget, func: &mut Function| -> JumpTarget {
                if t.args.len == 0 {
                    return t;
                }
                let new_args: Vec<ValueId> = func
                    .edge_arg_slice(t.args)
                    .iter()
                    .map(|&a| remap(a, &vmap))
                    .collect();
                JumpTarget {
                    block: t.block,
                    args: func.push_edge_args(&new_args),
                }
            };
            let new_term = match orig_term {
                Terminator::Branch {
                    cond,
                    then_target,
                    else_target,
                } => Terminator::Branch {
                    cond: remap(cond, &vmap),
                    then_target: remap_target(then_target, func),
                    else_target: remap_target(else_target, func),
                },
                Terminator::Switch {
                    discriminant,
                    cases,
                    otherwise,
                } => {
                    let new_cases = cases
                        .into_iter()
                        .map(|(k, t)| (k, remap_target(t, func)))
                        .collect();
                    let new_otherwise = remap_target(otherwise, func);
                    Terminator::Switch {
                        discriminant: remap(discriminant, &vmap),
                        cases: new_cases,
                        otherwise: new_otherwise,
                    }
                }
                other => other,
            };
            func.blocks[clone_bb.index()].term = new_term;

            // Retarget matching edges from `pbis` to `clone_bb` (dropping `p_idx` from edge args).
            for pbi in pbis {
                let mut term = func.blocks[pbi].term.clone();
                term.for_each_target_mut(|t| {
                    if t.block == BlockId(mi as u32) {
                        let args = func.edge_arg_slice(t.args);
                        if args.get(p_idx).and_then(|&a| scalar_const_u64(func, a)) == Some(c_val) {
                            let kept: Vec<ValueId> = args
                                .iter()
                                .enumerate()
                                .filter(|&(k, _)| k != p_idx)
                                .map(|(_, &a)| a)
                                .collect();
                            t.block = clone_bb;
                            t.args = if kept.is_empty() {
                                RangeU32::EMPTY
                            } else {
                                func.push_edge_args(&kept)
                            };
                        }
                    }
                });
                func.blocks[pbi].term = term;
            }
            clones += 1;
        }
    }

    if clones > 0 {
        func.analyze_cfg_and_escapes();
        func.recompute_uses();
    }
    clones
}

