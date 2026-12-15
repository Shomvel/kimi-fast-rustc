//! Store a wide register return directly into the following copy's destination.
//! Also expose wide callee stores to register selection after ABI lowering.
use kfrc_body::{PassMode, TypeOracle};
use kfrc_cfg_ir::ir::{BlockId, CallingConv, Function, Opcode, Terminator, ValueId};
use kfrc_cfg_ir::pointer::scalar_const_u64;

/// An empty shared return hides the final stores from block-local register
/// forwarding. Duplicate only the terminator, never its operands or any reads.
pub(super) fn expose_returns(f: &mut Function) -> bool {
    let CallingConv::WideMultiRegReturn {
        gprs: gprs @ 3..=6,
        xmms: 0,
    } = f.calling_conv
    else {
        return false;
    };
    let bytes = u32::from(gprs) * 8;
    if kfrc_cfg_ir::abi::sret_return_size(f) != Some(u64::from(bytes)) {
        return false;
    }
    let dst = f.param_values[0];
    let mut changed = false;
    for i in 0..f.blocks.len() {
        let b = &f.blocks[i];
        let Terminator::Goto(edge) = b.term else {
            continue;
        };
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
        for &v in &b.insts {
            let r = f.inst(v);
            if r.is_dead() || r.op != Opcode::Store || r.a != dst.0 {
                continue;
            }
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

pub(super) fn forward(f: &mut Function) {
    if f.slots.len() < 2
        || !f.callees.iter().any(|c| {
            matches!(
                c.calling_conv,
                CallingConv::WideMultiRegReturn { xmms: 0, .. }
            )
        })
    {
        return;
    }
    let mut addresses = vec![0u8; f.slots.len()];
    for r in f.insts() {
        if r.op == Opcode::SlotAddr && !r.is_dead() {
            let n = &mut addresses[r.aux as usize];
            *n = n.saturating_add(1);
        }
    }
    f.recompute_uses();
    let mut changed = false;
    for bb in f.compute_rpo() {
        let bi = bb.index();
        let mut producer = None;
        for i in 0..f.blocks[bi].insts.len() {
            let v = f.blocks[bi].insts[i];
            let r = f.inst(v);
            if r.is_dead() || (!r.is_pinned() && matches!(r.op, Opcode::Const | Opcode::SlotAddr)) {
                continue;
            }
            let previous = producer.take();
            if r.op == Opcode::Call && r.uses == 0 {
                producer = Some((i, v));
                continue;
            }
            let Some((pos, call)) = previous else {
                continue;
            };
            if r.op != Opcode::CopyBytes || r.aux != 1 || r.uses != 0 {
                continue;
            }
            let [to, from, n] = *f.extra_slice(r.a, r.b) else {
                continue;
            };
            let cr = f.inst(call);
            let callee = &f.callees[cr.aux as usize];
            let CallingConv::WideMultiRegReturn {
                gprs: gprs @ 3..=6,
                xmms: 0,
            } = callee.calling_conv
            else {
                continue;
            };
            let size = u32::from(gprs) * 8;
            // In this ABI the first operand is never passed to the callee.
            // The caller writes all words on return. A SysV sret callee could
            // observe the address, so it cannot use the same transformation.
            if !matches!(callee.abi.ret, PassMode::Indirect | PassMode::Direct)
                || f.extra_slice(cr.a, cr.b).first() != Some(&from)
                || scalar_const_u64(f, ValueId(n)) != Some(u64::from(size))
            {
                continue;
            }
            let (src, dst) = (ValueId(from), ValueId(to));
            let (a, b) = (f.inst(src), f.inst(dst));
            if a.op != Opcode::SlotAddr
                || b.op != Opcode::SlotAddr
                || a.is_pinned()
                || a.aux == b.aux
                || a.uses != 2
                || addresses[a.aux as usize] != 1
                || f.ty(src) != f.ty(dst)
            {
                continue;
            }
            let (old, new) = (&f.slots[a.aux as usize], &f.slots[b.aux as usize]);
            if old.size != size
                || new.size != size
                || old.ty != new.ty
                || old.align != new.align
                || old.is_indirect_ret
                || new.is_indirect_ret
            {
                continue;
            }
            // An argument temporary often gets its address just after the
            // call. Move only the address definition, never a lifetime marker.
            let insts = &mut f.blocks[bi].insts;
            if let Some(offset) = insts[pos + 1..i].iter().position(|&x| x == dst) {
                insts[pos..=pos + 1 + offset].rotate_right(1);
            }
            let mut args = f.extra_slice(cr.a, cr.b).to_vec();
            args[0] = to;
            let (start, _) = f.push_extra(&args);
            f.inst_mut(call).a = start;
            f.mark_dead(v);
            f.mark_dead(src);
            changed = true;
        }
    }
    if changed {
        f.bump_mem_epoch();
        f.recompute_uses();
        f.analyze_cfg_and_escapes();
    }
}

#[cfg(test)]
#[path = "wide_return_tests.rs"]
mod tests;
