//! Local store elimination. Only writes and lifetime markers can disappear
//! between these passes, so the pointer origins stay valid throughout.
use super::*;

pub(super) fn run_dead_slot_write_dse(
    func: &mut Function,
    stats: &mut MemcpyOptStats,
    rpo: &[BlockId],
) {
    if func.slots.is_empty() {
        return;
    }
    let origins = Origins::trace(func, rpo);
    stats.dead_slot_writes_removed += origins.whole_function(func);
    if !kfrc_cfg_ir::PassEnv::get().is_disabled("storage_dead_dse") {
        let removed = origins.cross_block(func, rpo);
        if removed > 0 {
            stats.dead_slot_writes_removed += removed + origins.whole_function(func);
        }
    }
}

/// Remove stores and copies to locals unread anywhere in the function.
pub fn run_dead_slot_dse(func: &mut Function) -> u32 {
    if func.slots.is_empty() {
        return 0;
    }
    let rpo = func.compute_rpo();
    Origins::trace(func, &rpo).whole_function(func)
}

pub(crate) fn run_dead_slot_dse_in(func: &mut Function, rpo: &[BlockId]) -> u32 {
    if func.slots.is_empty() {
        return 0;
    }
    Origins::trace(func, rpo).whole_function(func)
}

struct Origins(Vec<Option<SlotId>>);

fn projection(r: InstRec) -> bool {
    matches!(r.op, Opcode::Copy | Opcode::FieldAddr | Opcode::IndexAddr)
        || (r.op == Opcode::Cast && decode_cast(r.aux) == CastKind::PtrToPtr)
}

impl Origins {
    fn trace(f: &Function, rpo: &[BlockId]) -> Self {
        let mut origins = Self(vec![None; f.num_insts()]);
        for &bb in rpo {
            for &v in &f.blocks[bb.index()].insts {
                let r = f.inst(v);
                if r.is_dead() {
                    continue;
                }
                if r.op == Opcode::SlotAddr && (r.aux as usize) < f.slots.len() {
                    origins.0[v.index()] = Some(SlotId(r.aux));
                } else if projection(r) {
                    origins.0[v.index()] = origins.slot(r.a);
                }
            }
        }
        origins
    }

    fn slot(&self, raw: u32) -> Option<SlotId> {
        self.0.get(raw as usize).copied().flatten()
    }

    /// Every escape is a use. Loads and copy sources also count as reads
    /// for whole-function DSE, but are precise accesses for local liveness.
    fn visit_uses<const ESCAPES_ONLY: bool>(
        &self,
        f: &Function,
        mut visit: impl FnMut(SlotId),
    ) -> bool {
        let mut has_dead = false;
        for block in &f.blocks {
            let mut mark = |slot: Option<SlotId>| {
                if let Some(s) = slot {
                    visit(s);
                }
            };
            f.for_each_term_operand(&block.term, |v| mark(self.slot(v.0)));
            for &v in &block.insts {
                let r = f.inst(v);
                if r.is_dead() || projection(r) {
                    continue;
                }
                match r.op {
                    Opcode::SlotAddr | Opcode::StorageLive => {}
                    Opcode::StorageDead => has_dead = true,
                    Opcode::Load if ESCAPES_ONLY => {}
                    Opcode::Store => mark(self.slot(r.b)),
                    Opcode::CopyBytes => match f.extra_slice(r.a, r.b) {
                        &[_, src, count, ..] => {
                            if !ESCAPES_ONLY {
                                mark(self.slot(src));
                            }
                            mark(self.slot(count));
                        }
                        args => args.iter().for_each(|&x| mark(self.slot(x))),
                    },
                    _ => {
                        f.for_each_rec_operand(r, |v| mark(self.slot(v.0)));
                        if let Some(id) = r.alias.local_index()
                            && (id as usize) < f.slots.len()
                        {
                            mark(Some(SlotId(id as u32)));
                        }
                    }
                }
            }
        }
        has_dead
    }

    fn whole_function(&self, f: &mut Function) -> u32 {
        let mut removed = 0;
        let mut used = vec![false; f.slots.len()];
        // A dead copy can be the last use of its source. Preserve the
        // six-round budget and retire only slots proved unused in that round.
        for _ in 0..6 {
            for (flag, slot) in used.iter_mut().zip(&f.slots) {
                *flag = slot.is_indirect_ret;
            }
            self.visit_uses::<false>(f, |slot| used[slot.index()] = true);
            if used.iter().all(|&u| u) {
                return removed;
            }
            let before = removed;
            for block in &f.blocks {
                for &v in &block.insts {
                    let r = f.inst(v);
                    if !r.is_dead() && self.destination(f, r).is_some_and(|s| !used[s.index()]) {
                        f.inst_table.get_mut(v).mark_dead();
                        removed += 1;
                    }
                }
            }
            if before == removed {
                break;
            }
        }
        f.retire_unused_slots(&used);
        removed
    }

    fn destination(&self, f: &Function, r: InstRec) -> Option<SlotId> {
        match r.op {
            Opcode::Store => self.slot(r.a),
            Opcode::CopyBytes if r.b >= 3 => self.slot(f.extra_slice(r.a, r.b)[0]),
            _ => None,
        }
    }

    /// Reads make a slot live; either lifetime boundary ends the preceding
    /// range. Partial stores do not kill liveness of the other bytes.
    fn transfer(&self, f: &Function, r: InstRec, live: &mut u64, killed: &mut u64) {
        let source = match r.op {
            Opcode::StorageDead | Opcode::StorageLive => {
                let mask = bit(SlotId(r.aux));
                *live &= !mask;
                *killed |= mask;
                return;
            }
            Opcode::Load => r.a,
            Opcode::CopyBytes if r.b >= 3 => f.extra_slice(r.a, r.b)[1],
            _ => return,
        };
        *live |= self.slot(source).map_or(0, bit);
    }

    fn cross_block(&self, f: &mut Function, rpo: &[BlockId]) -> u32 {
        let n = f.blocks.len();
        if n == 0 || n > 512 {
            return 0;
        }

        let mut eligible = 0u64;
        for (i, slot) in f.slots.iter().take(64).enumerate() {
            if !slot.is_indirect_ret && !f.is_slot_retired(SlotId(i as u32)) {
                eligible |= 1u64 << i;
            }
        }
        if eligible == 0 {
            return 0;
        }
        let has_dead = self.visit_uses::<true>(f, |s| eligible &= !bit(s));
        if eligible == 0 || (!has_dead && n == 1) {
            return 0;
        }

        let mut blocks = vec![Liveness::default(); n];
        for &bb in rpo {
            let state = &mut blocks[bb.index()];
            for &v in f.blocks[bb.index()].insts.iter().rev() {
                let r = f.inst(v);
                if !r.is_dead() {
                    self.transfer(f, r, &mut state.read, &mut state.kill);
                }
            }
        }
        for _ in 0..16 {
            let mut changed = false;
            for &bb in rpo.iter().rev() {
                let mut out = 0;
                f.blocks[bb.index()]
                    .term
                    .for_each_target(|t| out |= blocks[t.block.index()].input);
                let state = &mut blocks[bb.index()];
                let input = (state.read | (out & !state.kill)) & eligible;
                changed |= input != state.input || out != state.output;
                state.input = input;
                state.output = out;
            }
            if !changed {
                break;
            }
        }

        let mut removed = 0;
        for &bb in rpo {
            let mut live = blocks[bb.index()].output;
            let mut kills = 0;
            for &v in f.blocks[bb.index()].insts.iter().rev() {
                let r = f.inst(v);
                if r.is_dead() {
                    continue;
                }
                if self.destination(f, r).map_or(0, bit) & eligible & !live != 0 {
                    f.inst_table.get_mut(v).mark_dead();
                    removed += 1;
                    // A removed copy does not read its source.
                    continue;
                }
                self.transfer(f, r, &mut live, &mut kills);
            }
        }
        removed
    }
}

fn bit(slot: SlotId) -> u64 {
    1u64.checked_shl(slot.0).unwrap_or(0)
}

#[derive(Clone, Copy, Default)]
struct Liveness {
    read: u64,
    kill: u64,
    input: u64,
    output: u64,
}
