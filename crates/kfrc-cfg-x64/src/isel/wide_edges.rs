//! A wide register return is sometimes tested by one word, with a full
//! copy on just one edge. Bind the load to that return register and emit
//! stores at the copy. No address is passed for this ABI's return place.

use super::*;
use kfrc_cfg_ir::ir::BlockData;
use kfrc_cfg_ir::pointer::scalar_const_u64;

#[cfg(test)]
#[path = "wide_edges_tests.rs"]
mod tests;

#[derive(Default)]
pub(super) struct WideEdges {
    pub(super) calls: HashMap<ValueId, Vec<VReg>>,
    pub(super) copies: HashMap<ValueId, ValueId>,
    pub(super) loads: HashSet<ValueId>,
}

struct Projection {
    call: ValueId,
    load: ValueId,
    copy: ValueId,
    lane: usize,
    words: usize,
}

fn projection(
    f: &Function,
    block: &BlockData,
    preds: &[Vec<BlockId>],
    addresses: &[u8],
) -> Option<Projection> {
    let Terminator::Branch {
        cond,
        then_target,
        else_target,
    } = block.term
    else {
        return None;
    };
    let mut it = block
        .insts
        .iter()
        .rev()
        .copied()
        .filter(|&v| !f.inst(v).is_dead() && f.inst(v).op != Opcode::Const);
    let cmp = f.inst(cond);
    if it.next()? != cond
        || cmp.op != Opcode::BinOp
        || !matches!(decode_binop(cmp.aux), BinaryOp::Eq | BinaryOp::Ne)
        || cmp.uses != 1
        || f.inst(ValueId(cmp.b)).op != Opcode::Const
    {
        return None;
    }
    let load = it.next()?;
    let lr = f.inst(load);
    if cmp.a != load.0
        || lr.op != Opcode::Load
        || lr.is_pinned()
        || lr.uses != 1
        || lr.aux % 8 != 0
        || !matches!(f.types.shape(f.ty(load)), TypeShape::Int { width, .. } if width.bits(64)==64)
    {
        return None;
    }
    let call = it.next()?;
    let cr = f.inst(call);
    if cr.op != Opcode::Call || cr.uses != 0 || f.extra_slice(cr.a, cr.b).first() != Some(&lr.a) {
        return None;
    }
    let callee = &f.callees[cr.aux as usize];
    let CallingConv::WideMultiRegReturn {
        gprs: words @ 3..=6,
        xmms: 0,
    } = callee.calling_conv
    else {
        return None;
    };
    let bytes = u32::from(words) * 8;
    if callee.atomic_kind.is_some()
        || callee.symbol.starts_with(crate::asm::X86_ASM_PREFIX)
        || !matches!(callee.abi.ret, PassMode::Indirect | PassMode::Direct)
        || lr.aux >= bytes
    {
        return None;
    }
    let addr = f.inst(ValueId(lr.a));
    if addr.op != Opcode::SlotAddr || addr.uses != 3 || addresses[addr.aux as usize] != 1 {
        return None;
    }
    let slot = &f.slots[addr.aux as usize];
    if slot.is_indirect_ret || slot.size != bytes {
        return None;
    }
    for target in [then_target, else_target] {
        if target.block == BlockId(0) || preds[target.block.index()].len() != 1 {
            continue;
        }
        let Some(copy) = f.blocks[target.block.index()]
            .insts
            .iter()
            .copied()
            .find(|&v| {
                !f.inst(v).is_dead() && !matches!(f.inst(v).op, Opcode::Const | Opcode::SlotAddr)
            })
        else {
            continue;
        };
        let r = f.inst(copy);
        if r.op != Opcode::CopyBytes || r.aux != 1 || r.uses != 0 {
            continue;
        }
        let &[dst, src, n] = f.extra_slice(r.a, r.b) else {
            continue;
        };
        // Return-place forwarding may already have replaced the final
        // local by the caller's output parameter. It cannot alias the
        // callee-private slot whose only uses we counted above.
        let out = ValueId(dst);
        let dest = f.inst(out);
        let local = dest.op == Opcode::SlotAddr
            && dest.aux != addr.aux
            && f.slots[dest.aux as usize].size >= bytes;
        let indirect = f.param_values.first() == Some(&out)
            && f.ty(out) == f.return_ty
            && matches!(f.types.shape(f.ty(out)), TypeShape::PlaceAddress { pointee }
                if f.types.size_align(*pointee).is_some_and(|l| l.size == u64::from(bytes)));
        if src == lr.a
            && scalar_const_u64(f, ValueId(n)) == Some(u64::from(bytes))
            && (local || indirect)
        {
            return Some(Projection {
                call,
                load,
                copy,
                lane: lr.aux as usize / 8,
                words: usize::from(words),
            });
        }
    }
    None
}

impl IselCtx<'_> {
    pub(super) fn prepare_wide_edges(&mut self, rpo: &[BlockId]) {
        let f = self.func;
        if f.has_loops
            || f.slots.is_empty()
            || !f
                .callees
                .iter()
                .any(|c| matches!(c.calling_conv, CallingConv::WideMultiRegReturn { .. }))
            || kfrc_cfg_ir::PassEnv::get().is_disabled("wide_return_edge")
        {
            return;
        }
        let preds = f.predecessors();
        let mut addresses = vec![0u8; f.slots.len()];
        for r in f.insts() {
            if !r.is_dead() && r.op == Opcode::SlotAddr {
                let n = &mut addresses[r.aux as usize];
                *n = n.saturating_add(1);
            }
        }
        // Allocate before block selection: cold ordering can visit a use first.
        for &bb in rpo {
            if let Some(p) = projection(f, &f.blocks[bb.index()], &preds, &addresses) {
                let regs: Vec<_> = (0..p.words).map(|_| self.alloc_vreg()).collect();
                self.val_to_vreg[p.load.index()] = Some(regs[p.lane]);
                self.wide_edges.calls.insert(p.call, regs);
                self.wide_edges.loads.insert(p.load);
                self.wide_edges.copies.insert(p.copy, p.call);
            }
        }
    }
}
