//! Expose wide callee stores to register selection after ABI lowering.
use kfrc_body::TypeOracle;
use kfrc_cfg_ir::ir::{BlockId, Function, Opcode, Terminator, ValueId};

/// An empty shared return hides the final stores from block-local register
/// forwarding. Duplicate only the terminator, never its operands or any reads.
pub(super) fn expose_returns(f: &mut Function) -> bool {
    let Some(gprs) = f.wide_return_gprs() else { return false };
    let bytes = u32::from(gprs) * 8;
    let dst = f.param_values[0];
    let mut changed = false;
    for i in 0..f.blocks.len() {
        let b = &f.blocks[i];
        let Terminator::Goto(edge) = b.term else { continue; };
        let join = &f.blocks[edge.block.index()];
        if edge.args.len != 0
            || !join.params.is_empty()
            || b.is_feature_guard
            || join.is_feature_guard
            || join.required_features != b.required_features
            || join.term != Terminator::Return(Some(dst))
            || join.insts.iter().any(|&v| !f.inst(v).is_dead())
        {
            continue;
        }
        let mut writes = false;
        for (_, r) in f.live_insts(&b.insts) {
            if r.op != Opcode::Store || r.a != dst.0 { continue; }
            if r.aux >= bytes
                || r.aux % 8 != 0
                || !matches!(f.types.size_align(f.ty(ValueId(r.b))), Some(sa) if sa.size == 8)
            {
                writes = false;
                break;
            }
            writes = true;
        }
        if writes {
            f.set_term(BlockId(i as u32), Terminator::Return(Some(dst)));
            changed = true;
        }
    }
    if changed {
        f.recompute_uses();
    }
    changed
}
