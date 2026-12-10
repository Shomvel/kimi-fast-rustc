use super::*;

// [MaybeUninit::uninit(); N] lowers to a memset with the byte read from
// an unwritten stack slot, then a copy out of the array temporary. Zeroed,
// caller-supplied and type-punned byte values must retain their writes.
pub(super) fn elide_uninit_splats(f: &mut Function) -> u32 {
    if !f.callees.iter().any(|c| c.symbol == "memset") {
        return 0;
    }
    f.recompute_uses();
    let mut defs = vec![0u32; f.slots.len()];
    for r in f.insts() {
        if !r.is_dead() && r.op == Opcode::SlotAddr {
            defs[r.aux as usize] += 1;
        }
    }
    let private = |v: ValueId, uses| {
        let r = f.inst(v);
        if r.op != Opcode::SlotAddr || r.uses != uses {
            return None;
        }
        let i = r.aux as usize;
        (defs[i] == 1 && !f.slots[i].is_indirect_ret).then_some(i)
    };
    let mut dead = vec![];
    for b in &f.blocks {
        let mut live = b
            .insts
            .iter()
            .copied()
            .filter(|&v| !f.inst(v).is_dead())
            .peekable();
        while let Some(v) = live.next() {
            let r = f.inst(v);
            if r.op != Opcode::Call || r.uses != 0 || f.callees[r.aux as usize].symbol != "memset" {
                continue;
            }
            let [arr, byte, len] = f.extra_slice(r.a, r.b) else {
                continue;
            };
            let arr = ValueId(*arr);
            let byte = ValueId(*byte);
            let Some(tmp) = private(arr, 2) else { continue };
            let load = f.inst(byte);
            if load.op != Opcode::Load || load.aux != 0 || load.uses != 1 || load.is_pinned() {
                continue;
            }
            let Some(seed) = private(ValueId(load.a), 1) else {
                continue;
            };
            let ty = f.slots[seed].ty;
            if f.slots[seed].size != 1
                || f.ty(byte) != ty
                || f.types.semantic().maybe_uninit_inner(ty).is_none()
            {
                continue;
            }
            let TypeShape::Array { element, length } = f.types.shape(f.slots[tmp].ty) else {
                continue;
            };
            if *element != ty
                || *length != u64::from(f.slots[tmp].size)
                || f.fact(ValueId(*len)) != ValueFact::Const(*length)
            {
                continue;
            }
            let Some(&copy) = live.peek() else { continue };
            let c = f.inst(copy);
            if c.op != Opcode::CopyBytes || const_copy_bytes(f, c) != Some(*length) {
                continue;
            }
            let [dst, src, _] = f.extra_slice(c.a, c.b) else {
                continue;
            };
            let dst = f.inst(ValueId(*dst));
            if ValueId(*src) != arr
                || dst.op != Opcode::SlotAddr
                || dst.aux as usize == tmp
                || u64::from(f.slots[dst.aux as usize].size) < *length
            {
                continue;
            }
            dead.extend([v, copy, byte, ValueId(load.a), arr]);
        }
    }
    let n = dead.len() / 5;
    for v in dead {
        f.inst_mut(v).mark_dead();
    }
    n as u32
}
