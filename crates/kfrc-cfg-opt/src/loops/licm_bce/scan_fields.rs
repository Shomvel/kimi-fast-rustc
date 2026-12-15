use super::*;

/// A recovered loop can still have dead PHI inputs or nested latches. Only
/// move a direct, fixed-offset read from a frozen argument, its address and
/// register conversions. Never infer dereferenceability from the backedge.
pub(super) fn hoist_scan_fields(
    f: &mut Function,
    pre: BlockId,
    blocks: &[BlockId],
    defs: &mut [BlockId],
    sem_vals: &[crate::semantic::SemanticVal],
    stats: &mut LoopOptStats,
) {
    if blocks.len() > 48 || f.blocks[pre.index()].is_feature_guard {
        return;
    }
    let query = crate::semantic::SemanticQuery::new(f, sem_vals, None);
    let mut fields = Vec::new();
    for &bb in blocks {
        let block = &f.blocks[bb.index()];
        if block.required_features != f.blocks[pre.index()].required_features
            || block.is_feature_guard
        {
            return;
        }
        for &v in &block.insts {
            let r = f.inst(v);
            if r.is_dead() {
                continue;
            }
            if r.is_pinned() || r.op.has_side_effects() {
                return;
            }
            if r.op != Opcode::Load || !r.alias.is_frozen_or_const() {
                continue;
            }
            let p = ValueId(r.a);
            let addr = f.inst(p);
            let base = if addr.op == Opcode::FieldAddr {
                ValueId(addr.a)
            } else {
                p
            };
            let arg = f.inst(base);
            if arg.op != Opcode::Param
                || r.alias != AliasDomain::frozen(arg.aux)
                || !query.is_speculatable_load(
                    bb,
                    v,
                    crate::semantic::SpecLoadMode::ReadOnlyLoop {
                        loop_is_read_only: true,
                    },
                )
            {
                continue;
            }
            if base != p && blocks.contains(&defs[p.index()]) && !fields.contains(&p) {
                fields.push(p);
            }
            fields.push(v);
            if fields.len() > 12 {
                return;
            }
        }
    }
    if fields.is_empty() {
        return;
    }
    for &bb in blocks {
        let mut remove = Vec::new();
        for &v in &f.blocks[bb.index()].insts {
            let r = f.inst(v);
            if fields.contains(&v)
                || (!r.is_dead()
                    && r.op == Opcode::Cast
                    && fields.contains(&ValueId(r.a))
                    && matches!(
                        kfrc_cfg_ir::ir::decode_cast(r.aux),
                        kfrc_body::CastKind::IntToInt | kfrc_body::CastKind::Transmute
                    ))
            {
                remove.push(v);
            }
        }
        if !remove.is_empty() {
            f.blocks[bb.index()].insts.retain(|v| !remove.contains(v));
            for v in remove {
                f.blocks[pre.index()].insts.push(v);
                defs[v.index()] = pre;
                stats.licm_hoisted += 1;
            }
        }
    }
}
