//! Keep local snapshot traffic off paths that only inspect a tag.
//!
//! A join may initialize a residual or read its words before re-testing an
//! incoming variant. When all observations are on one arm, move the entire
//! group, in order, to the start of that arm. Only the pure test is crossed.
//! This also leaves a small join for ordinary variant jump threading.

use super::*;

pub(super) struct Snapshot {
    target: BlockId,
    memory: Vec<ValueId>,
    roots: Vec<ValueId>,
}

impl Snapshot {
    pub(super) fn plan(
        f: &Function,
        join: BlockId,
        live: &[ValueId],
        preds: &[Vec<BlockId>],
        uses: &HashMap<ValueId, Vec<BlockId>>,
    ) -> Option<Self> {
        if live.len() > 24
            || !live
                .iter()
                .any(|&v| matches!(f.inst(v).op, Opcode::Load | Opcode::Store))
        {
            return None;
        }
        let b = &f.blocks[join.index()];
        let Terminator::Branch {
            then_target,
            else_target,
            cond,
        } = b.term
        else {
            return None;
        };
        if !then_target.args.is_empty()
            || !else_target.args.is_empty()
            || then_target.block == else_target.block
        {
            return None;
        }
        let mut target = None;
        let mut choose = |bb: BlockId| {
            if bb == BlockId(0)
                || bb == join
                || ![then_target.block, else_target.block].contains(&bb)
                || preds[bb.index()] != [join]
                || target.is_some_and(|t| t != bb)
            {
                return None;
            }
            target = Some(bb);
            Some(())
        };
        let mut memory = Vec::new();
        let mut roots = Vec::new();
        let mut written = Vec::new();
        for &v in live {
            let r = f.inst(v);
            match r.op {
                Opcode::SlotAddr if !r.is_pinned() => roots.push(v),
                Opcode::Const
                    if !r.is_pinned()
                        && matches!(f.consts[r.aux as usize], ConstData::Scalar(_)) =>
                {
                    roots.push(v)
                }
                Opcode::Load | Opcode::Store => {
                    let addr = ValueId(r.a);
                    let slot = f.inst(addr);
                    if slot.op != Opcode::SlotAddr || f.slots[slot.aux as usize].is_indirect_ret {
                        return None;
                    }
                    if r.op == Opcode::Load {
                        if r.is_pinned() || cond == v {
                            return None;
                        }
                        for &bb in uses.get(&v)? {
                            if bb != join {
                                choose(bb)?;
                            }
                        }
                    } else {
                        let data = ValueId(r.b);
                        if r.uses != 0
                            || b.params.contains(&data)
                            || (live.contains(&data)
                                && !roots.contains(&data)
                                && !memory.contains(&data))
                        {
                            return None;
                        }
                        if !written.contains(&addr) {
                            written.push(addr);
                        }
                    }
                    memory.push(v);
                }
                Opcode::Discriminant | Opcode::BinOp if !r.is_pinned() => {
                    if memory.contains(&ValueId(r.a))
                        || (r.op == Opcode::BinOp && memory.contains(&ValueId(r.b)))
                    {
                        return None;
                    }
                }
                _ => return None,
            }
        }

        // Only sink writes to private locals defined here. Account for all
        // pointer uses; Escape by itself is metadata, never an observation.
        for addr in written {
            let slot = f.inst(addr).aux;
            if !roots.contains(&addr)
                || f.insts()
                    .iter()
                    .filter(|r| !r.is_dead() && r.op == Opcode::SlotAddr && r.aux == slot)
                    .count()
                    != 1
            {
                return None;
            }
            let mut counted = 0usize;
            for &bb in uses.get(&addr)? {
                if bb != join && bb != then_target.block && bb != else_target.block {
                    return None;
                }
                for &v in &f.blocks[bb.index()].insts {
                    let r = f.inst(v);
                    if r.is_dead() {
                        continue;
                    }
                    match r.op {
                        Opcode::Load | Opcode::Store if r.a == addr.0 => {
                            if bb != join {
                                choose(bb)?;
                            }
                            counted += 1;
                        }
                        Opcode::CopyBytes
                            if bb != join && f.extra_slice(r.a, r.b).get(1) == Some(&addr.0) =>
                        {
                            choose(bb)?;
                            counted += 1;
                        }
                        Opcode::Escape if r.a == addr.0 => counted += 1,
                        _ => {}
                    }
                }
            }
            if counted >= u8::MAX as usize || counted != usize::from(f.inst(addr).uses) {
                return None;
            }
        }
        Some(Self {
            target: target?,
            memory,
            roots,
        })
    }

    pub(super) fn retains(&self, v: ValueId) -> bool {
        !self.memory.contains(&v) && !self.roots.contains(&v)
    }

    pub(super) fn commit(self, f: &mut Function, join: BlockId, idom: BlockId) {
        f.blocks[join.index()].insts.retain(|&v| self.retains(v));
        f.blocks[idom.index()].insts.extend(self.roots);
        f.blocks[self.target.index()]
            .insts
            .splice(0..0, self.memory);
        f.bump_mem_epoch();
        f.bump_def_epoch();
    }
}

#[cfg(test)]
#[path = "join_snapshot_tests.rs"]
mod tests;
