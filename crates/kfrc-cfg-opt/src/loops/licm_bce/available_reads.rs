use super::*;

/// A previous read is evidence only for exactly the same bytes. In
/// particular do not merge unrelated SlotAddr nodes across lifetimes.
fn key(f: &Function, v: ValueId) -> Option<(ValueId, u32, u64)> {
    let r = f.inst(v);
    let mut p = ValueId(r.a);
    let mut off = r.aux;
    loop {
        let addr = f.inst(p);
        match addr.op {
            Opcode::Copy => p = ValueId(addr.a),
            Opcode::Cast
                if kfrc_cfg_ir::ir::decode_cast(addr.aux) == kfrc_body::CastKind::PtrToPtr =>
            {
                p = ValueId(addr.a);
            }
            Opcode::FieldAddr => {
                off = off.checked_add(addr.aux)?;
                p = ValueId(addr.a);
            }
            _ => break,
        }
    }
    Some((p, off, f.types.size_align(f.ty(v))?.size))
}

#[derive(Default)]
pub(super) struct AvailableReads {
    reads: HashSet<(ValueId, u32, u64)>,
}

impl AvailableReads {
    pub(super) fn contains(&self, f: &Function, v: ValueId) -> bool {
        !self.reads.is_empty() && key(f, v).is_some_and(|k| self.reads.contains(&k))
    }

    /// Walk from the insertion point backwards. Only a dominator can
    /// provide a read; *any* path to the insertion point can invalidate it.
    /// Each intervening region ends at its immediate dominator.
    pub(super) fn collect(
        &mut self,
        f: &Function,
        dom: &DomTree,
        preds: &[Vec<BlockId>],
        mut bb: BlockId,
        callees: &dyn CalleeProvider,
    ) {
        let mut visited = HashSet::default();
        let mut work = Vec::new();
        let invalidates = |r: InstRec| match r.op {
            Opcode::HeapFree
            | Opcode::CallIndirect
            | Opcode::InlineAsm
            | Opcode::StorageLive
            | Opcode::StorageDead => true,
            Opcode::Call => {
                let decl = &f.callees[r.aux as usize];
                decl.atomic_kind.is_some()
                    || !callees
                        .get_summary(&decl.symbol)
                        .is_some_and(|s| s.no_write)
            }
            _ => false,
        };
        loop {
            for &v in f.blocks[bb.index()].insts.iter().rev() {
                let r = f.inst(v);
                if r.is_dead() {
                    continue;
                }
                if invalidates(r) {
                    return;
                }
                if r.op == Opcode::Load
                    && !r.is_pinned()
                    && let Some(k) = key(f, v)
                {
                    self.reads.insert(k);
                }
            }
            let parent = dom.idom[bb.index()];
            if !parent.is_valid() || parent == bb {
                return;
            }
            work.extend_from_slice(&preds[bb.index()]);
            while let Some(side) = work.pop() {
                if side == parent || side == bb || !visited.insert(side) {
                    continue;
                }
                if f.blocks[side.index()].insts.iter().any(|&v| {
                    let r = f.inst(v);
                    !r.is_dead() && invalidates(r)
                }) {
                    return;
                }
                work.extend_from_slice(&preds[side.index()]);
            }
            bb = parent;
        }
    }
}
